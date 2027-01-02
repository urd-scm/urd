//! A round of anti-entropy between two nodes, as the node that runs it goes through it,
//! and as its peer answers (see [`crate::entropy`] for the whole).
//!
//! Nothing here writes but through the node's own writes: each object a pull takes is
//! checked, by its frame and its hash, then stored as a put stores it, and counts once
//! durable; each record is checked against the hash of its value the peer listed, then set
//! once, as any record. So a crash at any point of a round leaves what was kept whole, and
//! the next round takes the rest. A pull stores nothing in a namespace that is not live on
//! its node: it checks behind the repository's gate, which a drop of a namespace passes
//! alone, so no drop is undone between the check and the put.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;

use urd_env::Env;
use urd_local::Local;
use urd_store::{MAX_RECORDS_READ, Namespace, StoreError};
use urd_types::Hash;

use crate::RepoKey;
use crate::digest::{self, FANOUT, Node, Short, Sum};
use crate::entropy::{Keeper, Round};
use crate::held::{self, Held};
use crate::map::NodeId;
use crate::message::{Listing, Pulled, Request, Response, Set, SetRoot, Wanted};
use crate::node::{Kept, StoreNode};
use crate::place::Key;
use crate::sets::{Owning, PAGE, id_bounds, ranges, record_namespace, sets_of};

/// The most nodes of the tree whose children one [`Request::Digest`] asks for.
const PARENTS_AT_ONCE: usize = 1024;

/// The most leaves one [`Request::Ids`] asks for.
const LEAVES_AT_ONCE: usize = 512;

/// The most objects one read of a pull asks for.
const GETS_AT_ONCE: usize = 64;

/// The most objects or records one [`Request::Pull`] asks for.
const WANTED_AT_ONCE: usize = 4096;

/// The digest of an empty set, as it travels.
const EMPTY: Short = [0; digest::SHORT];

/// Whether `set` is live on every node: the objects and the records of the public
/// namespace of any repository, which is never dropped.
fn always_live(set: &Set) -> bool {
    set.namespace() == &Namespace::Public
}

/// The sets to compare, with both roots: those both nodes hold live, and the public ones
/// of any repository either holds (all those either holds, with `all`).
fn pair_up(
    ours: Vec<SetRoot>,
    theirs: Vec<SetRoot>,
    all: bool,
) -> Vec<(RepoKey, Set, Short, Short)> {
    let mine: BTreeMap<(RepoKey, Set), Short> = ours
        .into_iter()
        .map(|s| ((s.repo, s.set), s.root))
        .collect();
    let their: BTreeMap<(RepoKey, Set), Short> = theirs
        .into_iter()
        .map(|s| ((s.repo, s.set), s.root))
        .collect();
    let keys: BTreeSet<&(RepoKey, Set)> = mine.keys().chain(their.keys()).collect();
    keys.into_iter()
        .filter(|key| {
            all || always_live(&key.1) || (mine.contains_key(key) && their.contains_key(key))
        })
        .map(|key| {
            let one = mine.get(key).copied().unwrap_or(EMPTY);
            let other = their.get(key).copied().unwrap_or(EMPTY);
            (key.0, key.1.clone(), one, other)
        })
        .collect()
}

/// An answer of `peer` that is not the one its request calls for.
fn unexpected(peer: NodeId, answer: &Response) -> StoreError {
    let kind = format!("{answer:?}");
    let kind = kind.split(['(', ' ', '{']).next().unwrap_or_default();
    StoreError::failed(format!("store node {peer} answered a round with {kind}"))
}

/// What one side lacks of the other's, in the leaves of one listing.
#[derive(Default)]
struct Lacks {
    here: Vec<Hash>,
    there: Vec<Hash>,
    records_here: Vec<(Vec<u8>, Hash)>,
    records_there: Vec<(Vec<u8>, Hash)>,
    /// Keys that hold two values.
    two_values: Vec<Vec<u8>>,
}

/// The differences of two sorted lists, as what each lacks: `here` what `ours` lacks of
/// `theirs`, `there` the other way.
fn lacks<T: Ord + Clone>(ours: &[T], theirs: &[T], here: &mut Vec<T>, there: &mut Vec<T>) {
    let (mut i, mut j) = (0, 0);
    loop {
        match (ours.get(i), theirs.get(j)) {
            (Some(x), Some(y)) if x == y => {
                i += 1;
                j += 1;
            }
            (Some(x), Some(y)) if x < y => {
                there.push(x.clone());
                i += 1;
            }
            (Some(x), None) => {
                there.push(x.clone());
                i += 1;
            }
            (_, Some(y)) => {
                here.push(y.clone());
                j += 1;
            }
            (None, None) => return,
        }
    }
}

/// What each side lacks of `ours` and `theirs`, the listings of the same leaves.
fn compare(ours: &Listing, theirs: &Listing) -> Option<Lacks> {
    let mut found = Lacks::default();
    match (ours, theirs) {
        (Listing::Objects(ours), Listing::Objects(theirs)) if ours.len() == theirs.len() => {
            for (one, other) in ours.iter().zip(theirs) {
                lacks(one, other, &mut found.here, &mut found.there);
            }
        }
        (Listing::Records(ours), Listing::Records(theirs)) if ours.len() == theirs.len() => {
            for (one, other) in ours.iter().zip(theirs) {
                let mine: BTreeMap<&[u8], Hash> =
                    one.iter().map(|(k, h)| (k.as_slice(), *h)).collect();
                let their: BTreeMap<&[u8], Hash> =
                    other.iter().map(|(k, h)| (k.as_slice(), *h)).collect();
                for (key, hash) in &their {
                    match mine.get(key) {
                        None => found.records_here.push((key.to_vec(), *hash)),
                        Some(held) if held != hash => found.two_values.push(key.to_vec()),
                        Some(_) => {}
                    }
                }
                let only_mine = mine.iter().filter(|(key, _)| !their.contains_key(*key));
                found
                    .records_there
                    .extend(only_mine.map(|(key, hash)| (key.to_vec(), *hash)));
            }
        }
        _ => return None,
    }
    Some(found)
}

impl<E: Env> StoreNode<E> {
    /// The keeper of the node's anti-entropy, or a failure on a node without it.
    fn entropy_keeper(&self) -> Result<Arc<Keeper>, StoreError> {
        self.keeper()
            .cloned()
            .ok_or_else(|| StoreError::failed("the node runs no anti-entropy"))
    }

    /// Runs one round with `peer`: compares the sets both hold live, pulls what the node
    /// lacks, and has the peer pull what it lacks (see [`crate::entropy`]).
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the node runs no anti-entropy, the peer does not answer,
    /// or a store fails. What was kept before stays.
    pub async fn round(&self, peer: NodeId) -> Result<Round, StoreError> {
        let keeper = self.entropy_keeper()?;
        let mut round = Round::default();
        let ran = self.run_round(&keeper, peer, &mut round).await;
        keeper.note_round(peer, ran.as_ref().ok().map(|()| &round));
        ran.map(|()| round)
    }

    async fn run_round(
        &self,
        keeper: &Keeper,
        peer: NodeId,
        round: &mut Round,
    ) -> Result<(), StoreError> {
        let epoch = keeper.map().epoch;
        let request = Request::Sets {
            peer: self.id(),
            epoch,
        };
        let theirs = match self.ask(keeper, peer, request, round).await? {
            Response::Sets(sets) => sets,
            other => return Err(unexpected(peer, &other)),
        };
        let ours = self.set_roots(keeper, peer).await?;
        for (repo, set, mine, their) in pair_up(ours, theirs, self.resurrects()) {
            round.sets += 1;
            if mine == their {
                continue;
            }
            round.sets_differing += 1;
            self.reconcile(keeper, peer, &repo, &set, round).await?;
        }
        Ok(())
    }

    /// Sends `request` to `peer`, and counts its bytes and its answer's: a failure for an
    /// answer that says the request failed.
    async fn ask(
        &self,
        keeper: &Keeper,
        peer: NodeId,
        request: Request,
        round: &mut Round,
    ) -> Result<Response, StoreError> {
        let size = request.wire_size();
        let answer = keeper
            .call(peer, request)
            .await
            .map_err(StoreError::failed)?;
        round.exchanged += (size + answer.wire_size()) as u64;
        match answer {
            Response::Failed(error) => Err(error),
            answer => Ok(answer),
        }
    }

    /// The roots of the sets the node holds live, for `peer`, each brought up to date.
    pub(crate) async fn set_roots(
        &self,
        keeper: &Keeper,
        peer: NodeId,
    ) -> Result<Vec<SetRoot>, StoreError> {
        let mut roots = Vec::new();
        for repo in self.repositories().await? {
            let Some((local, held)) = self.opened(&repo, false).await? else {
                continue;
            };
            self.refresh(keeper, &repo, (&local, &held)).await?;
            let spaces = local.namespaces().await?;
            for set in sets_of(&spaces) {
                let root = keeper
                    .sets
                    .with_built(&repo, |built| {
                        built.tree(&set, peer).map(digest::Tree::root)
                    })
                    .flatten()
                    .unwrap_or(Sum::ZERO);
                roots.push(SetRoot {
                    repo,
                    set,
                    root: root.short(),
                });
            }
        }
        Ok(roots)
    }

    /// Brings `set` of `repo` together with `peer`: finds the leaves that differ, lists
    /// them on both sides, pulls what the node lacks, and has the peer pull the rest.
    async fn reconcile(
        &self,
        keeper: &Keeper,
        peer: NodeId,
        repo: &RepoKey,
        set: &Set,
        round: &mut Round,
    ) -> Result<(), StoreError> {
        let leaves = self
            .differing_leaves(keeper, peer, repo, set, round)
            .await?;
        round.leaves_differing += leaves.len() as u64;
        for chunk in leaves.chunks(LEAVES_AT_ONCE) {
            let request = Request::Ids {
                repo: *repo,
                set: set.clone(),
                peer: self.id(),
                leaves: chunk.to_vec(),
            };
            let theirs = match self.ask(keeper, peer, request, round).await? {
                Response::Ids(listing) => listing,
                other => return Err(unexpected(peer, &other)),
            };
            let ours = self.listing(keeper, repo, set, peer, chunk).await?;
            let Some(found) = compare(&ours, &theirs) else {
                return Err(StoreError::failed(format!(
                    "store node {peer} listed other leaves than asked"
                )));
            };
            for key in &found.two_values {
                let what = format!(
                    "repository {repo}: the record {} holds other values on {} and {peer}",
                    String::from_utf8_lossy(key),
                    self.id()
                );
                if keeper.disagreement(repo, key, what) {
                    round.pulled.disagreements += 1;
                }
            }
            let (here, there) = match set {
                Set::Objects(_) => (Wanted::Objects(found.here), Wanted::Objects(found.there)),
                Set::Records(_) => (
                    Wanted::Records(found.records_here),
                    Wanted::Records(found.records_there),
                ),
            };
            let pulled = self.pull(keeper, peer, repo, set, here).await?;
            round.exchanged += pulled.exchanged;
            round.pulled += pulled;
            self.have_pulled(keeper, peer, repo, set, there, round)
                .await?;
        }
        Ok(())
    }

    /// Asks `peer` to pull `wanted` of `set` of `repo` from the node.
    async fn have_pulled(
        &self,
        keeper: &Keeper,
        peer: NodeId,
        repo: &RepoKey,
        set: &Set,
        wanted: Wanted,
        round: &mut Round,
    ) -> Result<(), StoreError> {
        let parts: Vec<Wanted> = match wanted {
            Wanted::Objects(ids) => ids
                .chunks(WANTED_AT_ONCE)
                .map(|c| Wanted::Objects(c.to_vec()))
                .collect(),
            Wanted::Records(keys) => keys
                .chunks(WANTED_AT_ONCE)
                .map(|c| Wanted::Records(c.to_vec()))
                .collect(),
        };
        for wanted in parts {
            let request = Request::Pull {
                repo: *repo,
                set: set.clone(),
                from: self.id(),
                wanted,
            };
            match self.ask(keeper, peer, request, round).await? {
                Response::Pulled(pulled) => {
                    round.exchanged += pulled.exchanged;
                    round.pushed += pulled;
                }
                other => return Err(unexpected(peer, &other)),
            }
        }
        Ok(())
    }

    /// The leaves of `set` of `repo` whose digests differ between the node and `peer`: from
    /// the root down, asking for the children of the nodes that differ, level after level.
    async fn differing_leaves(
        &self,
        keeper: &Keeper,
        peer: NodeId,
        repo: &RepoKey,
        set: &Set,
        round: &mut Round,
    ) -> Result<Vec<u16>, StoreError> {
        let mut frontier = vec![Node::ROOT];
        while frontier.first().is_some_and(|node| !node.is_leaf()) {
            let mut next = Vec::new();
            for chunk in frontier.chunks(PARENTS_AT_ONCE) {
                let request = Request::Digest {
                    repo: *repo,
                    set: set.clone(),
                    peer: self.id(),
                    nodes: chunk.to_vec(),
                };
                let theirs = match self.ask(keeper, peer, request, round).await? {
                    Response::Digests(digests) if digests.len() == chunk.len() * FANOUT => digests,
                    other => return Err(unexpected(peer, &other)),
                };
                let ours = child_digests(keeper, repo, set, peer, chunk);
                let children = chunk.iter().flat_map(|node| node.children());
                for ((child, mine), their) in children.zip(ours).zip(theirs) {
                    if mine != their {
                        next.push(child);
                    }
                }
            }
            frontier = next;
        }
        Ok(frontier
            .into_iter()
            .filter_map(|leaf| u16::try_from(leaf.index).ok())
            .collect())
    }

    /// Answers a [`Request::Digest`]: the digests of the children of `nodes`.
    pub(crate) async fn digests(
        &self,
        keeper: &Keeper,
        repo: &RepoKey,
        set: &Set,
        peer: NodeId,
        nodes: &[Node],
    ) -> Result<Vec<Short>, StoreError> {
        if nodes.iter().any(|node| !node.is_valid() || node.is_leaf()) {
            return Err(StoreError::failed("the digests of the children of a leaf"));
        }
        if let Some((local, held)) = self.opened(repo, false).await?
            && keeper.sets.with_built(repo, |_| ()).is_none()
        {
            self.refresh(keeper, repo, (&local, &held)).await?;
        }
        Ok(child_digests(keeper, repo, set, peer, nodes))
    }

    /// What the node holds of `set` of `repo` in `leaves`, that `peer` owns too: for each
    /// leaf, in the order given.
    pub(crate) async fn listing(
        &self,
        keeper: &Keeper,
        repo: &RepoKey,
        set: &Set,
        peer: NodeId,
        leaves: &[u16],
    ) -> Result<Listing, StoreError> {
        let at: BTreeMap<u16, usize> = leaves
            .iter()
            .enumerate()
            .map(|(i, leaf)| (*leaf, i))
            .collect();
        let opened = self.opened(repo, false).await?;
        let (own, _) = Owning::new(keeper, repo, self.id());
        match set {
            Set::Objects(ns) => {
                let mut out = vec![Vec::new(); leaves.len()];
                if let Some((local, _)) = opened {
                    self.load_damaged(keeper, repo, &local).await?;
                    let damaged = keeper.sets.damaged_in(repo, ns);
                    let shared =
                        |id: &Hash| !damaged.contains(id) && own.shares(Key::Object(*id), peer);
                    let listed = self
                        .list_leaves(&local, ns, &at, |leaf, id| {
                            if shared(&id) {
                                out[leaf].push(id);
                            }
                        })
                        .await;
                    match listed {
                        // A namespace put in the trash meanwhile lists nothing.
                        Err(error) if error.is_refusal() => out.iter_mut().for_each(Vec::clear),
                        listed => listed?,
                    }
                }
                Ok(Listing::Objects(out))
            }
            Set::Records(ns) => {
                let mut out = vec![Vec::new(); leaves.len()];
                if let Some((local, held)) = opened {
                    let ranges = ranges(at.keys().copied());
                    for (leaf, records) in held::in_leaves(&local, &held, &ranges).await? {
                        let Some(&place) = at.get(&leaf) else {
                            continue;
                        };
                        for (key, value) in records {
                            if record_namespace(&key) == *ns && own.shares(Key::Record(&key), peer)
                            {
                                out[place].push((key, digest::value_hash(&value)));
                            }
                        }
                    }
                }
                Ok(Listing::Records(out))
            }
        }
    }

    /// Calls `each` with the place in `at` of the leaf of each object of `ns` in the leaves
    /// of `at`, and its id, in the order of the ids.
    async fn list_leaves(
        &self,
        local: &Local<E>,
        ns: &Namespace,
        at: &BTreeMap<u16, usize>,
        mut each: impl FnMut(usize, Hash),
    ) -> Result<(), StoreError> {
        for (first, last) in ranges(at.keys().copied()) {
            let (mut start, end) = id_bounds(first, last);
            loop {
                let listed = local.ids_in(ns, start, end, PAGE).await?;
                for id in &listed.ids {
                    if let Some(&leaf) = at.get(&digest::object_leaf(id)) {
                        each(leaf, *id);
                    }
                }
                match listed.next {
                    Some(next) => start = Bound::Excluded(next),
                    None => break,
                }
            }
        }
        Ok(())
    }

    /// Takes `wanted` of `set` of `repo` from `from`: each object or record checked, then
    /// kept once durable, if its namespace is live on the node.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if a store of the node fails. What the other node did not
    /// give is counted as missed, not failed.
    pub(crate) async fn pull(
        &self,
        keeper: &Keeper,
        from: NodeId,
        repo: &RepoKey,
        set: &Set,
        wanted: Wanted,
    ) -> Result<Pulled, StoreError> {
        let pulled = match (set, wanted) {
            (Set::Objects(ns), Wanted::Objects(ids)) => {
                self.pull_objects(keeper, from, repo, ns, &ids).await?
            }
            (Set::Records(ns), Wanted::Records(keys)) => {
                self.pull_records(keeper, from, repo, ns, &keys).await?
            }
            _ => {
                return Err(StoreError::failed(
                    "a pull of other things than its set holds",
                ));
            }
        };
        keeper.count(|m| {
            match set {
                Set::Objects(_) => {
                    m.objects_pulled += pulled.kept;
                    m.bytes_pulled += pulled.bytes;
                }
                Set::Records(_) => m.records_copied += pulled.kept,
            }
            m.pulls_refused += pulled.refused;
            m.pulls_foreign += pulled.foreign;
        });
        Ok(pulled)
    }

    async fn pull_objects(
        &self,
        keeper: &Keeper,
        from: NodeId,
        repo: &RepoKey,
        ns: &Namespace,
        ids: &[Hash],
    ) -> Result<Pulled, StoreError> {
        let mut pulled = Pulled::default();
        for chunk in ids.chunks(GETS_AT_ONCE) {
            keeper.pulls.take(chunk.len() as u64, 0).await;
            let request = Request::Get {
                repo: *repo,
                ns: ns.clone(),
                ids: chunk.to_vec(),
            };
            pulled.exchanged += request.wire_size() as u64;
            let frames = match keeper.call(from, request).await {
                Ok(Response::Frames(frames)) if frames.len() == chunk.len() => frames,
                _ => {
                    pulled.missed += chunk.len() as u64;
                    continue;
                }
            };
            pulled.exchanged += 2 * frames.len() as u64;
            let mut good: Vec<Arc<[u8]>> = Vec::new();
            for (id, frame) in chunk.iter().zip(frames) {
                let Ok(Some(bytes)) = frame else {
                    pulled.missed += 1;
                    continue;
                };
                keeper.pulls.spend(bytes.len() as u64);
                if planted!(self.bug(), PullUnverified) {
                    good.push(bytes.into());
                    continue;
                }
                if crate::node::foreign(&bytes, *id).is_some() {
                    // Of a newer version: not damage, and not for this one to keep.
                    pulled.foreign += 1;
                    continue;
                }
                match crate::read::verify(bytes, *id, false) {
                    Some(found) => good.push(found.frame.into()),
                    None => pulled.refused += 1,
                }
            }
            pulled += self.keep_pulled(keeper, repo, ns, &good).await?;
        }
        Ok(pulled)
    }

    /// Stores `frames`, pulled and checked, in `ns` of `repo`, behind the repository's
    /// gate, if `ns` is live on the node.
    async fn keep_pulled(
        &self,
        keeper: &Keeper,
        repo: &RepoKey,
        ns: &Namespace,
        frames: &[Arc<[u8]>],
    ) -> Result<Pulled, StoreError> {
        let mut pulled = Pulled::default();
        if frames.is_empty() {
            return Ok(pulled);
        }
        let gate = keeper.gate(repo);
        let _shared = gate.read().await;
        let local = self
            .repository(repo, true)
            .await?
            .ok_or_else(|| StoreError::failed("the repository was not made"))?;
        if !self.resurrects() && !is_live(&local, ns).await? {
            pulled.missed += frames.len() as u64;
            return Ok(pulled);
        }
        let kept = self.store_frames(&local, repo, ns, frames).await;
        let mut failure = None;
        for (frame, kept) in frames.iter().zip(kept) {
            match kept {
                Kept::Put(_) => {
                    pulled.kept += 1;
                    pulled.bytes += frame.len() as u64;
                }
                Kept::Bad(_) => {
                    keeper.count(|m| m.store_refused += 1);
                    pulled.refused += 1;
                }
                Kept::Failed(error) => failure = Some(error),
            }
        }
        self.after(repo, failure.is_some()).await;
        match failure {
            Some(error) => Err(error),
            None => Ok(pulled),
        }
    }

    async fn pull_records(
        &self,
        keeper: &Keeper,
        from: NodeId,
        repo: &RepoKey,
        ns: &Namespace,
        keys: &[(Vec<u8>, Hash)],
    ) -> Result<Pulled, StoreError> {
        let mut pulled = Pulled::default();
        for chunk in keys.chunks(MAX_RECORDS_READ) {
            keeper.pulls.take(chunk.len() as u64, 0).await;
            let request = Request::GetRecords {
                repo: *repo,
                keys: chunk.iter().map(|(key, _)| key.clone()).collect(),
            };
            pulled.exchanged += request.wire_size() as u64;
            let values = match keeper.call(from, request).await {
                Ok(Response::Records(values)) if values.len() == chunk.len() => values,
                _ => {
                    pulled.missed += chunk.len() as u64;
                    continue;
                }
            };
            let mut good = Vec::new();
            for ((key, hash), held) in chunk.iter().zip(values) {
                match held {
                    // Committed values alone are copied: a provisional one may be a write
                    // that failed (see `crate::held`).
                    Some(Held {
                        value,
                        provisional: false,
                    }) if digest::value_hash(&value) == *hash && record_namespace(key) == *ns => {
                        pulled.exchanged += (key.len() + value.len() + 6) as u64;
                        good.push((key.clone(), value));
                    }
                    Some(Held {
                        provisional: false, ..
                    }) => pulled.refused += 1,
                    Some(_) | None => pulled.missed += 1,
                }
            }
            pulled += self.keep_records(keeper, repo, ns, good).await?;
        }
        Ok(pulled)
    }

    /// Sets `records`, pulled and checked, in `repo`, behind the repository's gate, if
    /// their namespace `ns` is live on the node: a key that holds another value keeps it.
    async fn keep_records(
        &self,
        keeper: &Keeper,
        repo: &RepoKey,
        ns: &Namespace,
        mut records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Pulled, StoreError> {
        let mut pulled = Pulled::default();
        if records.is_empty() {
            return Ok(pulled);
        }
        let gate = keeper.gate(repo);
        let _shared = gate.read().await;
        let (local, held) = self
            .opened(repo, true)
            .await?
            .ok_or_else(|| StoreError::failed("the repository was not made"))?;
        if !self.resurrects() && !is_live(&local, ns).await? {
            pulled.missed += records.len() as u64;
            return Ok(pulled);
        }
        while !records.is_empty() {
            let set = self
                .store_records(&local, &held, repo, records.clone(), false)
                .await;
            match set {
                Ok(answers) => {
                    pulled.kept += answers.len() as u64;
                    break;
                }
                Err(StoreError::RecordConflict { key, .. }) => {
                    let what = format!(
                        "repository {repo}: the record {} holds another value on {}",
                        String::from_utf8_lossy(&key),
                        self.id()
                    );
                    if keeper.disagreement(repo, &key, what) {
                        pulled.disagreements += 1;
                    }
                    // The records before it are set; those after it are not.
                    let at = records
                        .iter()
                        .position(|(k, _)| *k == key)
                        .unwrap_or(records.len());
                    pulled.kept += at as u64;
                    records.drain(..=at.min(records.len() - 1));
                }
                Err(error) => {
                    self.after(repo, !error.is_refusal()).await;
                    return Err(error);
                }
            }
        }
        Ok(pulled)
    }
}

/// The digests of the children of `nodes` in the tree of `set` of `repo` for `peer`, as
/// kept: zero for a tree not built.
fn child_digests(
    keeper: &Keeper,
    repo: &RepoKey,
    set: &Set,
    peer: NodeId,
    nodes: &[Node],
) -> Vec<Short> {
    let children = |tree: Option<&digest::Tree>| -> Vec<Short> {
        nodes
            .iter()
            .flat_map(|node| node.children())
            .map(|child| tree.map_or(Sum::ZERO, |t| t.node(child)).short())
            .collect()
    };
    keeper
        .sets
        .with_built(repo, |built| children(built.tree(set, peer)))
        .unwrap_or_else(|| children(None))
}

/// Whether `ns` is live in `local`: the public namespace always; a region or a bubble if
/// its store is there and neither dropped nor in the trash.
async fn is_live<E: Env>(local: &Local<E>, ns: &Namespace) -> Result<bool, StoreError> {
    match ns {
        Namespace::Public => Ok(true),
        _ => Ok(local.namespaces().await?.contains(ns)),
    }
}
