//! The trees of digests a node keeps, for each repository, set and peer (see
//! [`crate::entropy`]), how it brings them up to date from its stores, and how it keeps
//! them across a clean close.
//!
//! The listing of a store is the one truth; the trees are a cache of it:
//!
//! - a write that stores an object marks its leaf stale, and one that commits a record
//!   marks its leaf in its namespace's records. Marks are taken whether or not the trees
//!   were built: a build or a refresh takes the marks first, then lists, so a write whose
//!   mark comes after it was taken is listed again next time;
//! - a refresh computes each stale leaf again from the listing of its range of ids, less
//!   the damaged copies, or from the index of committed records ([`crate::held`]), then
//!   puts them in place. One refresh runs at a time on a node. One that fails forgets the
//!   trees, so that the next builds them whole;
//! - a build computes every leaf of every live set from a scan of the stores. Provisional
//!   records are never counted: rounds copy committed records alone.
//!
//! A clean close writes the trees, then the mark that they are whole ([`CLEAN_KEY`]), in
//! that order: transactions each durable before the next. Opening the repository reads
//! them if the mark is there, for the same map, secret and `R`, then deletes the mark,
//! durably, before any write: after a crash, before or after, the mark is absent, and the
//! trees are built again.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::{Mutex, MutexGuard, PoisonError};

use urd_env::Env;
use urd_local::Local;
use urd_meta::{KeyRange, MetaBackend, Txn, Write};
use urd_store::{
    BUBBLE_RECORDS_PREFIX, BubbleId, Namespace, REGION_RECORDS_PREFIX, RegionId, StoreError,
};
use urd_types::Hash;

use crate::RepoKey;
use crate::digest::{self, Sum, Tree};
use crate::entropy::{CLEAN_KEY, DAMAGED_PREFIX, Keeper, TREE_PREFIX};
use crate::held::{self, RepoRecords};
use crate::hints::{decode_namespace, encode_namespace};
use crate::map::NodeId;
use crate::message::Set;
use crate::node::StoreNode;
use crate::place::{Key, Placement};

/// The most ids one listing of a store gives.
pub(crate) const PAGE: usize = 4096;

/// The most records one scan of the metadata store reads.
const RECORDS_PAGE: usize = 1024;

/// The most leaves of one part of a tree written at a clean close: 139,264 bytes.
const PART: usize = 4096;

/// The most writes of one transaction of a clean close.
const WRITES_AT_ONCE: usize = 256;

/// The trees of each repository, with what is stale in them.
#[derive(Default)]
pub(crate) struct Sets {
    repos: Mutex<BTreeMap<RepoKey, RepoSets>>,
    /// Held by the refresh under way, if any: one at a time.
    refreshing: tokio::sync::Mutex<()>,
}

/// The trees of one repository, with what is stale in them, and its damaged copies.
#[derive(Default)]
struct RepoSets {
    /// The trees, once built; `None` until a scan builds them.
    built: Option<Built>,
    /// The leaves of objects written since the marks were last taken, by namespace.
    stale: BTreeMap<Namespace, BTreeSet<u16>>,
    /// The leaves of records committed since, by namespace.
    records_stale: BTreeMap<Namespace, BTreeSet<u16>>,
    /// The damaged copies, once read from the metadata store.
    damaged: Option<BTreeSet<(Namespace, Hash)>>,
}

/// The trees of a repository: for each set, for each peer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Built {
    /// The epoch of the map they were computed in.
    pub(crate) epoch: u64,
    pub(crate) sets: BTreeMap<Set, BTreeMap<NodeId, Tree>>,
}

impl Built {
    /// The tree of `set` for `peer`, if it holds anything.
    pub(crate) fn tree(&self, set: &Set, peer: NodeId) -> Option<&Tree> {
        self.sets.get(set)?.get(&peer)
    }

    /// The bytes its trees take in memory, and the leaves that hold something, over all
    /// sets and peers.
    pub(crate) fn size(&self) -> (usize, usize) {
        let trees = self.sets.values().flat_map(BTreeMap::values);
        trees.fold((0, 0), |(bytes, leaves), tree| {
            (bytes + tree.bytes(), leaves + tree.len())
        })
    }
}

/// What a refresh takes to do.
struct Work {
    stale: BTreeMap<Namespace, BTreeSet<u16>>,
    records: BTreeMap<Namespace, BTreeSet<u16>>,
    build: bool,
}

impl Sets {
    fn repos(&self) -> MutexGuard<'_, BTreeMap<RepoKey, RepoSets>> {
        self.repos.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The bytes the trees of every repository take in memory, and the leaves that hold
    /// something, over all sets and peers.
    pub(crate) fn size(&self) -> (usize, usize) {
        let repos = self.repos();
        let built = repos.values().filter_map(|sets| sets.built.as_ref());
        built
            .map(Built::size)
            .fold((0, 0), |(a, b), (c, d)| (a + c, b + d))
    }

    /// Marks stale the leaves of `ids` in `ns` of `repo`.
    pub(crate) fn mark_objects(&self, repo: &RepoKey, ns: &Namespace, ids: &[Hash]) {
        if ids.is_empty() {
            return;
        }
        let mut repos = self.repos();
        let stale = repos.entry(*repo).or_default().stale.entry(ns.clone());
        stale
            .or_default()
            .extend(ids.iter().map(digest::object_leaf));
    }

    /// Marks stale the leaves of the records `keys` of `repo`, in their namespaces.
    pub(crate) fn mark_records(&self, repo: &RepoKey, keys: &[Vec<u8>]) {
        if keys.is_empty() {
            return;
        }
        let mut repos = self.repos();
        let stale = &mut repos.entry(*repo).or_default().records_stale;
        for key in keys {
            let leaves = stale.entry(record_namespace(key)).or_default();
            leaves.insert(digest::record_leaf(key));
        }
    }

    /// Forgets all of `repo`: its trees, its marks and its damaged copies, as when it
    /// closes.
    pub(crate) fn forget(&self, repo: &RepoKey) {
        self.repos().remove(repo);
    }

    /// Forgets the trees of `repo`, for a build to make them again.
    fn unbuild(&self, repo: &RepoKey) {
        if let Some(sets) = self.repos().get_mut(repo) {
            sets.built = None;
        }
    }

    /// The trees of `repo`, if built.
    pub(crate) fn built(&self, repo: &RepoKey) -> Option<Built> {
        self.repos().get(repo)?.built.clone()
    }

    /// Calls `with` on the trees of `repo`, if built, under the lock.
    pub(crate) fn with_built<T>(
        &self,
        repo: &RepoKey,
        with: impl FnOnce(&Built) -> T,
    ) -> Option<T> {
        self.repos().get(repo)?.built.as_ref().map(with)
    }

    /// Takes the marks of `repo`, and says whether the trees are to be built whole.
    fn take(&self, repo: &RepoKey, epoch: u64) -> Work {
        let mut repos = self.repos();
        let sets = repos.entry(*repo).or_default();
        Work {
            stale: std::mem::take(&mut sets.stale),
            records: std::mem::take(&mut sets.records_stale),
            build: sets.built.as_ref().is_none_or(|built| built.epoch != epoch),
        }
    }

    /// Whether the copy of `id` in `ns` of `repo` is damaged: `None` if the damaged copies
    /// of `repo` were not read yet.
    pub(crate) fn is_damaged(&self, repo: &RepoKey, ns: &Namespace, id: Hash) -> Option<bool> {
        let repos = self.repos();
        let damaged = repos.get(repo)?.damaged.as_ref()?;
        Some(damaged.contains(&(ns.clone(), id)))
    }

    /// Whether the damaged copies of `repo` were read.
    fn damaged_loaded(&self, repo: &RepoKey) -> bool {
        self.repos()
            .get(repo)
            .is_some_and(|sets| sets.damaged.is_some())
    }

    /// The damaged copies of `ns` of `repo`, as read.
    pub(crate) fn damaged_in(&self, repo: &RepoKey, ns: &Namespace) -> BTreeSet<Hash> {
        let repos = self.repos();
        let Some(damaged) = repos.get(repo).and_then(|sets| sets.damaged.as_ref()) else {
            return BTreeSet::new();
        };
        damaged
            .iter()
            .filter(|(at, _)| at == ns)
            .map(|(_, id)| *id)
            .collect()
    }

    /// Notes that the copy of `id` in `ns` of `repo` is damaged, or no longer.
    fn set_damaged(&self, repo: &RepoKey, ns: &Namespace, id: Hash, damaged: bool) {
        let mut repos = self.repos();
        let sets = repos.entry(*repo).or_default();
        let known = sets.damaged.get_or_insert_with(BTreeSet::new);
        if damaged {
            known.insert((ns.clone(), id));
        } else {
            known.remove(&(ns.clone(), id));
        }
        sets.stale
            .entry(ns.clone())
            .or_default()
            .insert(digest::object_leaf(&id));
    }
}

/// Which peers share the keys of a repository with a node, in one version of the map.
pub(crate) struct Owning {
    placement: Placement,
    repo: RepoKey,
    me: NodeId,
    replicas: usize,
}

impl Owning {
    pub(crate) fn new(keeper: &Keeper, repo: &RepoKey, me: NodeId) -> (Self, u64) {
        let map = keeper.map();
        let own = Self {
            placement: Placement::new(&map),
            repo: *repo,
            me,
            replicas: keeper.config.replicas,
        };
        (own, map.epoch)
    }

    /// The other owners of `key`, if the node is one of them; none if not.
    pub(crate) fn peers(&self, key: Key<'_>) -> Vec<NodeId> {
        let owners = self
            .placement
            .place(&self.repo, key, self.replicas, 0)
            .owners;
        if !owners.contains(&self.me) {
            return Vec::new();
        }
        owners.into_iter().filter(|o| *o != self.me).collect()
    }

    /// Whether the node and `peer` are both owners of `key`.
    pub(crate) fn shares(&self, key: Key<'_>, peer: NodeId) -> bool {
        self.peers(key).contains(&peer)
    }
}

/// The namespace of the record `key`: a region's or a bubble's if it starts with their
/// prefix, else the public one.
pub(crate) fn record_namespace(key: &[u8]) -> Namespace {
    let named = |rest: &[u8]| {
        let end = rest.iter().position(|b| *b == b'/')?;
        std::str::from_utf8(&rest[..end]).ok().map(str::to_owned)
    };
    if let Some(rest) = key.strip_prefix(REGION_RECORDS_PREFIX)
        && let Some(region) = named(rest).and_then(|name| RegionId::new(name).ok())
    {
        return Namespace::Region(region);
    }
    if let Some(rest) = key.strip_prefix(BUBBLE_RECORDS_PREFIX)
        && let Some(bubble) = named(rest).and_then(|name| name.parse::<BubbleId>().ok())
    {
        return Namespace::Bubble(bubble);
    }
    Namespace::Public
}

/// The sets of the namespaces `spaces`: the objects of each, and the records of each that
/// holds records of its own (the public namespace, regions, bubbles).
pub(crate) fn sets_of(spaces: &[Namespace]) -> Vec<Set> {
    let mut sets = Vec::new();
    for ns in spaces {
        sets.push(Set::Objects(ns.clone()));
        if !matches!(ns, Namespace::BubbleRegion(..)) {
            sets.push(Set::Records(ns.clone()));
        }
    }
    sets.sort();
    sets
}

/// The leaves of `leaves`, in order, as ranges of neighbours: first and last of each.
pub(crate) fn ranges(leaves: impl IntoIterator<Item = u16>) -> Vec<(u16, u16)> {
    let mut ranges: Vec<(u16, u16)> = Vec::new();
    for leaf in leaves {
        match ranges.last_mut() {
            Some((_, last)) if last.checked_add(1) == Some(leaf) => *last = leaf,
            Some((_, last)) if *last >= leaf => {}
            _ => ranges.push((leaf, leaf)),
        }
    }
    ranges
}

/// The bounds of the ids of the leaves from `first` to `last`.
pub(crate) fn id_bounds(first: u16, last: u16) -> (Bound<Hash>, Bound<Hash>) {
    let start = Bound::Included(digest::leaf_range(first).0);
    let end = digest::leaf_range(last)
        .1
        .map_or(Bound::Unbounded, Bound::Excluded);
    (start, end)
}

impl<E: Env> StoreNode<E> {
    /// Brings the trees of `repo` up to date: builds them whole if they are not, or were
    /// computed in another map; else computes its stale leaves again.
    pub(crate) async fn refresh(
        &self,
        keeper: &Keeper,
        repo: &RepoKey,
        (local, held): (&Local<E>, &RepoRecords),
    ) -> Result<(), StoreError> {
        let _one = keeper.sets.refreshing.lock().await;
        let refreshed = self.refresh_now(keeper, repo, local, held).await;
        if refreshed.is_err() {
            keeper.sets.unbuild(repo);
        }
        refreshed
    }

    async fn refresh_now(
        &self,
        keeper: &Keeper,
        repo: &RepoKey,
        local: &Local<E>,
        held: &RepoRecords,
    ) -> Result<(), StoreError> {
        self.load_damaged(keeper, repo, local).await?;
        let (own, epoch) = Owning::new(keeper, repo, self.id());
        let work = keeper.sets.take(repo, epoch);
        let spaces = local.namespaces().await?;
        if work.build {
            let built = self
                .build(keeper, &own, epoch, repo, (local, held), &spaces)
                .await?;
            keeper.count(|m| m.rebuilds += 1);
            keeper.sets.repos().entry(*repo).or_default().built = Some(built);
            return Ok(());
        }
        let mut fresh = Vec::new();
        for (ns, leaves) in work.stale {
            if !spaces.contains(&ns) {
                continue;
            }
            let damaged = keeper.sets.damaged_in(repo, &ns);
            let leaves: Vec<u16> = leaves.into_iter().collect();
            let trees = self
                .object_trees(
                    keeper,
                    &own,
                    local,
                    &ns,
                    &ranges(leaves.iter().copied()),
                    &damaged,
                )
                .await?;
            fresh.push((Set::Objects(ns), leaves, trees));
        }
        let leaves: BTreeSet<u16> = work
            .records
            .iter()
            .filter(|(ns, _)| spaces.contains(ns))
            .flat_map(|(_, leaves)| leaves.iter().copied())
            .collect();
        if !leaves.is_empty() {
            let ranges = ranges(leaves.iter().copied());
            let (mut trees, read) = self
                .record_trees(keeper, &own, (local, held), &spaces, &ranges)
                .await?;
            keeper.count(|m| m.records_reread += read);
            for (ns, leaves) in work.records {
                if spaces.contains(&ns) {
                    let leaves: Vec<u16> = leaves.into_iter().collect();
                    let set = Set::Records(ns);
                    let trees = trees.remove(&set).unwrap_or_default();
                    fresh.push((set, leaves, trees));
                }
            }
        }
        let mut repos = keeper.sets.repos();
        let Some(built) = repos.get_mut(repo).and_then(|sets| sets.built.as_mut()) else {
            return Ok(());
        };
        let live = sets_of(&spaces);
        built.sets.retain(|set, _| live.contains(set));
        for (set, leaves, trees) in fresh {
            let peers = built.sets.entry(set).or_default();
            let empty = Tree::new();
            let all: BTreeSet<NodeId> = peers.keys().chain(trees.keys()).copied().collect();
            for peer in all {
                let tree = peers.entry(peer).or_default();
                tree.replace(&leaves, trees.get(&peer).unwrap_or(&empty));
            }
            peers.retain(|_, tree| !tree.is_empty());
        }
        built.sets.retain(|_, peers| !peers.is_empty());
        Ok(())
    }

    /// The trees of every live set of `repo`, computed from a scan of its stores.
    pub(crate) async fn build(
        &self,
        keeper: &Keeper,
        own: &Owning,
        epoch: u64,
        repo: &RepoKey,
        (local, held): (&Local<E>, &RepoRecords),
        spaces: &[Namespace],
    ) -> Result<Built, StoreError> {
        let mut built = Built {
            epoch,
            sets: BTreeMap::new(),
        };
        for ns in spaces {
            let damaged = keeper.sets.damaged_in(repo, ns);
            let mut trees = self
                .object_trees(keeper, own, local, ns, &[(0, u16::MAX)], &damaged)
                .await?;
            trees.values_mut().for_each(Tree::shrink);
            if !trees.is_empty() {
                built.sets.insert(Set::Objects(ns.clone()), trees);
            }
        }
        let (mut records, _) = self
            .record_trees(keeper, own, (local, held), spaces, &[(0, u16::MAX)])
            .await?;
        records
            .values_mut()
            .flat_map(BTreeMap::values_mut)
            .for_each(Tree::shrink);
        built.sets.extend(records);
        Ok(built)
    }

    /// The trees, for each peer, of the objects of `ns` in the leaves of `ranges`, less
    /// those of `damaged`.
    async fn object_trees(
        &self,
        keeper: &Keeper,
        own: &Owning,
        local: &Local<E>,
        ns: &Namespace,
        ranges: &[(u16, u16)],
        damaged: &BTreeSet<Hash>,
    ) -> Result<BTreeMap<NodeId, Tree>, StoreError> {
        let mut trees: BTreeMap<NodeId, Tree> = BTreeMap::new();
        for &(first, last) in ranges {
            let (mut start, end) = id_bounds(first, last);
            loop {
                let listed = local.ids_in(ns, start, end, PAGE).await?;
                for id in listed.ids.iter().filter(|id| !damaged.contains(id)) {
                    let peers = own.peers(Key::Object(*id));
                    if peers.is_empty() {
                        continue;
                    }
                    let term = digest::object_term(&keeper.config.secret, id);
                    for peer in peers {
                        trees
                            .entry(peer)
                            .or_default()
                            .add(digest::object_leaf(id), term);
                    }
                }
                match listed.next {
                    Some(next) => start = Bound::Excluded(next),
                    None => break,
                }
            }
        }
        Ok(trees)
    }

    /// The trees, for each set of records of a namespace of `spaces` and each peer, of the
    /// committed records of `local` in the leaves of `ranges`; and how many records it read.
    async fn record_trees(
        &self,
        keeper: &Keeper,
        own: &Owning,
        (local, held): (&Local<E>, &RepoRecords),
        spaces: &[Namespace],
        ranges: &[(u16, u16)],
    ) -> Result<(BTreeMap<Set, BTreeMap<NodeId, Tree>>, u64), StoreError> {
        let mut trees: BTreeMap<Set, BTreeMap<NodeId, Tree>> = BTreeMap::new();
        let mut read = 0;
        for (leaf, records) in held::in_leaves(local, held, ranges).await? {
            let mut sums: BTreeMap<(Namespace, NodeId), Sum> = BTreeMap::new();
            read += records.len() as u64;
            for (key, value) in records {
                let ns = record_namespace(&key);
                if !spaces.contains(&ns) {
                    continue;
                }
                let term = digest::record_term(&keeper.config.secret, &key, &value);
                for peer in own.peers(Key::Record(&key)) {
                    sums.entry((ns.clone(), peer)).or_default().add(term);
                }
            }
            for ((ns, peer), sum) in sums {
                let peers = trees.entry(Set::Records(ns)).or_default();
                peers.entry(peer).or_default().add(leaf, sum);
            }
        }
        Ok((trees, read))
    }

    /// Reads the damaged copies of `repo` from its metadata store, if not read yet.
    pub(crate) async fn load_damaged(
        &self,
        keeper: &Keeper,
        repo: &RepoKey,
        local: &Local<E>,
    ) -> Result<(), StoreError> {
        if keeper.sets.damaged_loaded(repo) {
            return Ok(());
        }
        let mut damaged = BTreeSet::new();
        let mut range = KeyRange::prefix(DAMAGED_PREFIX);
        loop {
            let found = local.meta().scan(range.clone(), RECORDS_PAGE).await;
            let found = found.map_err(StoreError::failed)?.value;
            let Some((last, _)) = found.last() else {
                break;
            };
            for (key, _) in &found {
                let Some((ns, id)) = decode_namespace(&key[DAMAGED_PREFIX.len()..]) else {
                    continue;
                };
                if let Ok(id) = <[u8; 32]>::try_from(id) {
                    damaged.insert((ns, Hash::from_bytes(id)));
                }
            }
            range = KeyRange::new(Bound::Excluded(last.clone()), range.end);
        }
        let mut repos = keeper.sets.repos();
        let sets = repos.entry(*repo).or_default();
        if sets.damaged.is_none() {
            sets.damaged = Some(damaged);
        }
        Ok(())
    }

    /// Marks the copy of `id` in `ns` of `repo` damaged, durably, then takes it out of the
    /// digests: the node no longer serves it, and a round pulls a good copy.
    pub(crate) async fn mark_damaged(
        &self,
        keeper: &Keeper,
        repo: &RepoKey,
        local: &Local<E>,
        ns: &Namespace,
        id: Hash,
    ) -> Result<(), StoreError> {
        self.load_damaged(keeper, repo, local).await?;
        if keeper.sets.is_damaged(repo, ns, id) == Some(true) {
            return Ok(());
        }
        keeper.count(|m| m.damaged_found += 1);
        let write = Write::Put(damaged_key(ns, id), Vec::new());
        local
            .meta()
            .txn(Txn::new(Vec::new(), vec![write]))
            .await
            .map_err(StoreError::failed)?;
        keeper.sets.set_damaged(repo, ns, id, true);
        Ok(())
    }

    /// Notes that the copy of `id` in `ns` of `repo` is good again: deletes its mark,
    /// durably, then counts it in the digests again.
    pub(crate) async fn clear_damaged(
        &self,
        keeper: &Keeper,
        repo: &RepoKey,
        local: &Local<E>,
        ns: &Namespace,
        id: Hash,
    ) -> Result<(), StoreError> {
        self.delete_keys(local, vec![damaged_key(ns, id)]).await?;
        keeper.sets.set_damaged(repo, ns, id, false);
        keeper.count(|m| m.damaged_healed += 1);
        Ok(())
    }

    /// Compares the trees of every repository with trees built again by a scan, each
    /// repository behind its gate, so that no write comes between: each that differs, for
    /// the eyes of people; none if all agree.
    pub(crate) async fn audit(&self, keeper: &Keeper) -> Result<Vec<String>, StoreError> {
        let mut differ = Vec::new();
        for repo in self.repositories().await? {
            let gate = keeper.gate(&repo);
            let _alone = gate.write().await;
            let Some((local, held)) = self.opened(&repo, false).await? else {
                continue;
            };
            self.refresh(keeper, &repo, (&local, &held)).await?;
            let kept = keeper.sets.built(&repo).unwrap_or_default();
            let (own, epoch) = Owning::new(keeper, &repo, self.id());
            let spaces = local.namespaces().await?;
            let scanned = self
                .build(keeper, &own, epoch, &repo, (&local, &held), &spaces)
                .await?;
            let sets: BTreeSet<&Set> = kept.sets.keys().chain(scanned.sets.keys()).collect();
            for set in sets {
                let empty = BTreeMap::new();
                let (one, other) = (
                    kept.sets.get(set).unwrap_or(&empty),
                    scanned.sets.get(set).unwrap_or(&empty),
                );
                let peers: BTreeSet<&NodeId> = one.keys().chain(other.keys()).collect();
                for peer in peers {
                    if one.get(peer) != other.get(peer) {
                        differ.push(format!(
                            "node {}, repository {repo}, {set:?}, peer {peer}: the digest kept differs from a scan",
                            self.id()
                        ));
                    }
                }
            }
        }
        Ok(differ)
    }
}

/// The key of the mark of a damaged copy of `id` in `ns`.
fn damaged_key(ns: &Namespace, id: Hash) -> Vec<u8> {
    let mut key = DAMAGED_PREFIX.to_vec();
    encode_namespace(ns, &mut key);
    key.extend_from_slice(id.as_bytes());
    key
}

impl<E: Env> StoreNode<E> {
    /// Reads the trees of `repo` a clean close wrote, if its mark says they are whole and
    /// were computed with the same map, secret and `R`; then deletes the mark, durably, so
    /// that a crash from now on leaves none.
    pub(crate) async fn load_trees(
        &self,
        keeper: &Keeper,
        repo: &RepoKey,
        local: &Local<E>,
    ) -> Result<(), StoreError> {
        let mark = local
            .meta()
            .get(CLEAN_KEY)
            .await
            .map_err(StoreError::failed)?;
        let Some(mark) = mark.value else {
            return Ok(());
        };
        let epoch = keeper.map().epoch;
        if mark.value == clean_mark(keeper, epoch) {
            let built = read_trees(local, epoch).await?;
            keeper.sets.repos().entry(*repo).or_default().built = built;
        }
        self.delete_keys(local, vec![CLEAN_KEY.to_vec()]).await
    }

    /// Writes the trees of `repo`, brought up to date, then the mark that they are whole:
    /// for a clean close, behind the repository's gate.
    pub(crate) async fn save_trees(
        &self,
        keeper: &Keeper,
        repo: &RepoKey,
        (local, held): (&Local<E>, &RepoRecords),
    ) -> Result<(), StoreError> {
        self.refresh(keeper, repo, (local, held)).await?;
        let Some(built) = keeper.sets.built(repo) else {
            return Ok(());
        };
        let mut writes = Vec::new();
        let mut range = KeyRange::prefix(TREE_PREFIX);
        loop {
            let found = local.meta().scan(range.clone(), RECORDS_PAGE).await;
            let found = found.map_err(StoreError::failed)?.value;
            let Some((last, _)) = found.last() else {
                break;
            };
            range = KeyRange::new(Bound::Excluded(last.clone()), range.end);
            writes.extend(found.into_iter().map(|(key, _)| Write::Delete(key)));
        }
        for (set, peers) in &built.sets {
            for (peer, tree) in peers {
                let leaves: Vec<(u16, Sum)> = tree.leaves().collect();
                for (part, chunk) in (0u16..).zip(leaves.chunks(PART)) {
                    let mut tree = Tree::new();
                    for (leaf, sum) in chunk {
                        tree.add(*leaf, *sum);
                    }
                    writes.push(Write::Put(tree_key(set, *peer, part), tree.encode()));
                }
            }
        }
        for turn in writes.chunks(WRITES_AT_ONCE) {
            let txn = Txn::new(Vec::new(), turn.to_vec());
            local.meta().txn(txn).await.map_err(StoreError::failed)?;
        }
        let mark = Write::Put(CLEAN_KEY.to_vec(), clean_mark(keeper, built.epoch));
        let txn = Txn::new(Vec::new(), vec![mark]);
        local.meta().txn(txn).await.map_err(StoreError::failed)?;
        Ok(())
    }
}

/// The value of the mark that the trees written are whole, computed in the map of `epoch`.
fn clean_mark(keeper: &Keeper, epoch: u64) -> Vec<u8> {
    let replicas = u64::try_from(keeper.config.replicas).unwrap_or(u64::MAX);
    let mut mark = epoch.to_be_bytes().to_vec();
    mark.extend_from_slice(&keeper.config.secret.check());
    mark.extend_from_slice(&replicas.to_be_bytes());
    mark
}

/// The key of part `part` of the tree of `set` for `peer`.
fn tree_key(set: &Set, peer: NodeId, part: u16) -> Vec<u8> {
    let mut key = TREE_PREFIX.to_vec();
    let (kind, ns) = match set {
        Set::Objects(ns) => (0, ns),
        Set::Records(ns) => (1, ns),
    };
    key.push(kind);
    encode_namespace(ns, &mut key);
    key.extend_from_slice(&peer.get().to_be_bytes());
    key.extend_from_slice(&part.to_be_bytes());
    key
}

/// The set, peer and part a key of [`tree_key`] names.
fn read_tree_key(key: &[u8]) -> Option<(Set, NodeId, u16)> {
    let rest = key.strip_prefix(TREE_PREFIX)?;
    let (&kind, rest) = rest.split_first()?;
    let (ns, rest) = decode_namespace(rest)?;
    let set = match kind {
        0 => Set::Objects(ns),
        1 => Set::Records(ns),
        _ => return None,
    };
    let (peer, part) = rest.split_at_checked(8)?;
    let peer = NodeId::new(u64::from_be_bytes(peer.try_into().ok()?))?;
    let part = u16::from_be_bytes(part.try_into().ok()?);
    Some((set, peer, part))
}

/// The trees a clean close wrote in `local`, computed in the map of `epoch`; `None` if any
/// part does not read.
async fn read_trees<E: Env>(local: &Local<E>, epoch: u64) -> Result<Option<Built>, StoreError> {
    let mut built = Built {
        epoch,
        sets: BTreeMap::new(),
    };
    let mut range = KeyRange::prefix(TREE_PREFIX);
    loop {
        let found = local.meta().scan(range.clone(), RECORDS_PAGE).await;
        let found = found.map_err(StoreError::failed)?.value;
        let Some((last, _)) = found.last() else {
            let trees = built.sets.values_mut().flat_map(BTreeMap::values_mut);
            trees.for_each(Tree::shrink);
            return Ok(Some(built));
        };
        range = KeyRange::new(Bound::Excluded(last.clone()), range.end);
        for (key, entry) in &found {
            let Some((set, peer, _)) = read_tree_key(key) else {
                return Ok(None);
            };
            let Some(part) = Tree::decode(&entry.value) else {
                return Ok(None);
            };
            let tree = built.sets.entry(set).or_default().entry(peer).or_default();
            if tree.extend(&part).is_none() {
                return Ok(None);
            }
        }
    }
}
