//! Git's tree of a changeset with a cache of git's ids ([`GitIdCache`], through
//! [`derive_with`]):
//!
//! - **the same values**: random histories (files of every kind, contents of one size,
//!   contents with no git blob id and contents met without their info, files that become
//!   directories and the reverse, entries and modes kept outside Urd's tree, put and taken
//!   away, merges, new roots) derived without a cache, with one cache over the whole
//!   history, with a new cache for each changeset, with a cache too small to hold anything,
//!   and with one that holds a few facts: every value and every record the same;
//! - **what is read**, on a tree of 10,000 files in 100 directories of 100: with the cache
//!   warm, a changeset reads the infos of the files it changed and no other, and the record
//!   of each directory it changed once; with a new cache, what a derivation without one
//!   reads, in fewer calls;
//! - **the bound**: more facts than it holds come through a small cache, which holds at
//!   most its bound, and keeps those in use.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::{Changes, Counting, Files, History, kept_extra, model, oid, path, run};
use proptest::prelude::*;
use urd_derive::{
    ContentInfo, GIT_TREE_PREFIX, GitIdCache, GitTree, INFO_PREFIX, NoGitTree, RootTree, derive,
    derive_with, derived, git_tree_key, info_key, mapping_key, put_content,
};
use urd_store::{Call, Fault, Faulty, MemObjects, ObjectBackend, ObjectBackendExt, StoreFetch};
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::path::RepoPath;
use urd_types::tree::{Entry, Tree};

/// A small generator of numbers (`SplitMix64`).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).unwrap()
    }

    fn percent(&mut self, p: u64) -> bool {
        self.next() % 100 < p
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }
}

/// The names paths are made of: `a.b` and `a-b` sort around a directory `a` otherwise in
/// git than in Urd.
const NAMES: [&str; 7] = ["a", "b", "c", "d d", "a.b", "a-b", "x"];

/// The contents of the histories: eight of one size, two without a git blob id (their
/// info says so, as SHA-1's detection of collision attacks would), and two put without
/// their info, healed where they are met.
fn contents() -> Vec<Vec<u8>> {
    (0..12)
        .map(|n| format!("content {n:02}").into_bytes())
        .collect()
}

const NO_GIT_ID: [usize; 2] = [8, 9];
const BARE: [usize; 2] = [10, 11];

/// One changeset of a history: its parents, by their places, its changes, and its `extra`.
#[derive(Clone, Debug)]
struct Step {
    parents: Vec<usize>,
    changes: Changes,
    extra: BTreeMap<String, Vec<u8>>,
}

/// What a changeset keeps, as the generator tracks it: entries kept outside by path, and
/// modes by path.
#[derive(Clone, Debug, Default)]
struct Kept {
    outside: BTreeSet<String>,
    modes: BTreeSet<String>,
}

/// A random history of 6 to 25 changesets, from `seed`.
fn history(seed: u64) -> Vec<Step> {
    let mut rng = Rng(seed);
    let ids: Vec<ContentId> = contents().iter().map(|b| ContentId::of(b)).collect();
    let kinds = [FileKind::Regular, FileKind::Executable, FileKind::Symlink];
    let mut states: Vec<(Files, Kept)> = Vec::new();
    let mut steps = Vec::new();
    let count = 6 + rng.below(20);
    while steps.len() < count {
        let mut parents = Vec::new();
        if !states.is_empty() && !rng.percent(5) {
            parents.push(states.len() - 1 - rng.below(states.len().min(3)));
            if rng.percent(15) {
                let other = rng.below(states.len());
                if !parents.contains(&other) {
                    parents.push(other);
                }
            }
        }
        let (files, kept) = parents
            .first()
            .map_or_else(Default::default, |&p| states[p].clone());
        let mut changes = Changes::new();
        for _ in 0..=rng.below(3) {
            let existing: Vec<&RepoPath> = files.keys().collect();
            if !existing.is_empty() && rng.percent(25) {
                let gone = existing[rng.below(existing.len())].clone();
                changes.insert(gone, FileChange::Delete);
                continue;
            }
            let depth = 1 + rng.below(3);
            let text: Vec<&str> = (0..depth).map(|_| rng.pick(&NAMES)).collect();
            let at = path(&text.join("/"));
            let n = rng.below(ids.len());
            changes.insert(
                at.clone(),
                FileChange::Change {
                    content: ids[n],
                    size: contents()[n].len() as u64,
                    kind: rng.pick(&kinds),
                    copy_from: None,
                },
            );
            // A file above is deleted with it, as the rules want.
            for above in common::ancestors(&at) {
                if files.contains_key(&above) {
                    changes.insert(above, FileChange::Delete);
                }
            }
        }
        let Ok(after) = model(&files, &changes) else {
            continue;
        };
        let (extra, kept) = kept_changes(&mut rng, &after, &kept);
        states.push((after, kept));
        steps.push(Step {
            parents,
            changes,
            extra,
        });
    }
    steps
}

/// The paths of the directories of `files`.
fn dirs(files: &Files) -> BTreeSet<String> {
    files
        .keys()
        .flat_map(common::ancestors)
        .map(|dir| dir.as_str().to_owned())
        .collect()
}

/// Now and then a change of what is kept: an entry kept outside put where nothing is kept
/// at, above or below it (it may clash with Urd's tree, which is a value too), or taken
/// away; a mode put on a file or a directory, or taken away.
fn kept_changes(rng: &mut Rng, files: &Files, kept: &Kept) -> (BTreeMap<String, Vec<u8>>, Kept) {
    /// An entry kept outside put, with its mode and id, or none for a removal.
    type Put = Option<(&'static str, urd_git::oid::Oid)>;
    let mut after = kept.clone();
    let mut outside: Vec<(Vec<u8>, Put)> = Vec::new();
    let mut modes: Vec<(String, Option<&str>)> = Vec::new();
    if rng.percent(30) {
        if !kept.outside.is_empty() && rng.percent(40) {
            let all: Vec<&String> = kept.outside.iter().collect();
            let gone = all[rng.below(all.len())].clone();
            after.outside.remove(&gone);
            outside.push((gone.into_bytes(), None));
        } else {
            let depth = 1 + rng.below(3);
            let text: Vec<&str> = (0..depth)
                .map(|_| rng.pick(&["s", "a", "b", "e"]))
                .collect();
            let at = text.join("/");
            let nests = kept.outside.iter().any(|other| {
                *other == at
                    || other.starts_with(&format!("{at}/"))
                    || at.starts_with(&format!("{other}/"))
            });
            if !nests {
                let (mode, id) = if rng.percent(70) {
                    ("160000", oid("0123456789abcdef0123456789abcdef01234567"))
                } else {
                    ("40000", oid(common::EMPTY_TREE))
                };
                after.outside.insert(at.clone());
                outside.push((at.into_bytes(), Some((mode, id))));
            }
        }
    }
    if rng.percent(30) {
        if !kept.modes.is_empty() && rng.percent(40) {
            let all: Vec<&String> = kept.modes.iter().collect();
            let gone = all[rng.below(all.len())].clone();
            after.modes.remove(&gone);
            modes.push((gone, None));
        } else {
            let dirs: Vec<String> = dirs(files).into_iter().collect();
            let files: Vec<String> = files.keys().map(|p| p.as_str().to_owned()).collect();
            let target = if !dirs.is_empty() && rng.percent(40) {
                Some((dirs[rng.below(dirs.len())].clone(), "040000"))
            } else if !files.is_empty() {
                Some((files[rng.below(files.len())].clone(), "100664"))
            } else {
                None
            };
            if let Some((at, mode)) = target
                && !kept.modes.contains(&at)
            {
                after.modes.insert(at.clone());
                modes.push((at, Some(mode)));
            }
        }
    }
    let outside: Vec<common::OutsideChange<'_>> = outside
        .iter()
        .map(|(p, put)| (p.as_slice(), *put))
        .collect();
    let modes: Vec<(&str, Option<&str>)> =
        modes.iter().map(|(p, put)| (p.as_str(), *put)).collect();
    (kept_extra(&outside, &modes), after)
}

/// Puts the contents of the histories in `store`: most with their records, two with an
/// info that says they have no git blob id, two with no record.
async fn put_contents<B: ObjectBackend>(store: &B) {
    for (n, bytes) in contents().into_iter().enumerate() {
        if BARE.contains(&n) {
            store.put_content(bytes).await.unwrap();
        } else if NO_GIT_ID.contains(&n) {
            let content = store.put_content(bytes.clone()).await.unwrap();
            let info = ContentInfo {
                size: bytes.len() as u64,
                git: None,
            };
            store
                .set_record(info_key(content), info.to_bytes())
                .await
                .unwrap();
        } else {
            put_content(store, bytes).await.unwrap();
        }
    }
}

/// Makes `steps` in `store`: their ids, in order.
async fn make<B: ObjectBackend>(store: &B, steps: &[Step]) -> Vec<ChangesetId> {
    put_contents(store).await;
    let mut history = History::new(store.clone());
    let mut ids: Vec<ChangesetId> = Vec::new();
    for step in steps {
        let parents: Vec<ChangesetId> = step.parents.iter().map(|&p| ids[p]).collect();
        ids.push(
            history
                .commit_with(&parents, &step.changes, step.extra.clone())
                .await,
        );
    }
    ids
}

/// How a history is derived.
#[derive(Clone, Copy, Debug)]
enum Way {
    /// Without a cache, in one call at the last changeset, then one at each of the others
    /// not derived on the way.
    Alone,
    /// One cache of 64 MiB over the whole history, one call per changeset, in order.
    Warm,
    /// A new cache for each changeset, one call each, in order.
    Cold,
    /// A cache too small to hold anything, as `Alone` goes.
    Tiny,
    /// One cache of one chunk, which holds a few facts, one call each.
    Small,
}

/// Every value and record that `ways` of deriving give, on their own stores.
async fn derive_all(steps: &[Step], way: Way) -> (Vec<GitTree>, BTreeMap<Vec<u8>, Vec<u8>>) {
    let store = MemObjects::new();
    let ids = make(&store, steps).await;
    let last = *ids.last().unwrap();
    match way {
        Way::Alone => {
            for id in std::iter::once(last).chain(ids.iter().copied()) {
                derive::<GitTree, _>(&store, id).await.unwrap();
            }
        }
        Way::Tiny => {
            let cache = GitIdCache::new(0);
            for id in std::iter::once(last).chain(ids.iter().copied()) {
                derive_with::<GitTree, _, _>(&store, id, &cache)
                    .await
                    .unwrap();
            }
            assert!(cache.is_empty());
        }
        Way::Warm | Way::Small => {
            let bound = if matches!(way, Way::Warm) {
                64 << 20
            } else {
                20 << 10
            };
            let cache = GitIdCache::new(bound);
            for &id in &ids {
                derive_with::<GitTree, _, _>(&store, id, &cache)
                    .await
                    .unwrap();
            }
            assert!(cache.bytes() <= bound);
        }
        Way::Cold => {
            for &id in &ids {
                let cache = GitIdCache::new(64 << 20);
                derive_with::<GitTree, _, _>(&store, id, &cache)
                    .await
                    .unwrap();
            }
        }
    }
    let mut values = Vec::new();
    let mut records = BTreeMap::new();
    for &id in &ids {
        values.push(derived::<GitTree, _>(&store, id).await.unwrap().unwrap());
        let key = mapping_key::<GitTree>(id);
        records.insert(key.clone(), store.record(&key).await.unwrap().unwrap());
        let RootTree(root) = derived::<RootTree, _>(&store, id).await.unwrap().unwrap();
        for tree in directories(&store, root).await {
            let key = git_tree_key(tree);
            if let Some(value) = store.record(&key).await.unwrap() {
                records.insert(key, value);
            }
        }
    }
    for bytes in contents() {
        let key = info_key(ContentId::of(&bytes));
        if let Some(value) = store.record(&key).await.unwrap() {
            records.insert(key, value);
        }
    }
    // What the store holds in all: no record more or less than those named.
    let counts = store.counts();
    records.insert(b"counts".to_vec(), format!("{counts:?}").into_bytes());
    (values, records)
}

/// Every directory of the stored tree `root`, the root among them.
async fn directories<B: ObjectBackend>(store: &B, root: TreeId) -> Vec<TreeId> {
    let mut found = Vec::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        let tree = Tree::read_async(id, StoreFetch::new(store)).await.unwrap();
        for entry in tree.entries.values() {
            if let Entry::Dir { tree, .. } = entry {
                stack.push(*tree);
            }
        }
        found.push(id);
    }
    found
}

/// Derives the history of `seed` every way: the same values and records.
fn same_every_way(seed: u64) -> Result<(), String> {
    let steps = history(seed);
    let (values, records) = run(derive_all(&steps, Way::Alone));
    for way in [Way::Warm, Way::Cold, Way::Tiny, Way::Small] {
        let (other, other_records) = run(derive_all(&steps, way));
        if other != values {
            return Err(format!("{way:?}: {other:?}\nwithout a cache: {values:?}"));
        }
        if other_records != records {
            return Err(format!("{way:?}: other records than without a cache"));
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn a_cache_changes_no_value_and_no_record(seed in any::<u64>()) {
        prop_assert_eq!(same_every_way(seed), Ok(()));
    }
}

/// The histories cover what the cache must not get wrong.
#[test]
fn the_histories_meet_every_case() {
    let mut seen = BTreeMap::<&str, usize>::new();
    for seed in 0..48 {
        let steps = history(seed);
        let values = run(async {
            let store = MemObjects::new();
            let ids = make(&store, &steps).await;
            let mut values = Vec::new();
            for id in ids {
                values.push(derive::<GitTree, _>(&store, id).await.unwrap());
            }
            values
        });
        for (step, value) in steps.iter().zip(&values) {
            let mut note = |what| *seen.entry(what).or_default() += 1;
            match &value.id {
                Ok(_) => note("an id"),
                Err(NoGitTree::NoBlobId { .. }) => note("no blob id"),
                Err(NoGitTree::Clash { .. }) => note("a clash"),
                Err(_) => note("another"),
            }
            if step.parents.len() > 1 {
                note("a merge");
            }
            if step.parents.is_empty() {
                note("a root");
            }
            if step.extra.contains_key("import.git.outside") {
                note("kept outside");
            }
            if step.extra.contains_key("import.git.modes") {
                note("a mode");
            }
            if step.changes.values().any(|c| *c == FileChange::Delete) {
                note("a deletion");
            }
        }
    }
    for case in [
        "an id",
        "no blob id",
        "a clash",
        "a merge",
        "a root",
        "kept outside",
        "a mode",
        "a deletion",
    ] {
        assert!(
            seen.get(case).copied().unwrap_or(0) > 0,
            "{case} never met: {seen:?}"
        );
    }
}

/// A directory that holds an entry kept outside, then no longer: its tree did not change,
/// and its git id did. A warm cache gives the id without the entry.
#[test]
fn a_directory_whose_kept_entry_went_has_another_git_id_with_a_warm_cache() {
    run(async {
        let reference = {
            let store = MemObjects::new();
            (store.clone(), steps_kept_then_gone(&store).await)
        };
        let alone = {
            let (store, ids) = &reference;
            let mut values = Vec::new();
            for &id in ids {
                values.push(derive::<GitTree, _>(store, id).await.unwrap().id);
            }
            values
        };
        let store = MemObjects::new();
        let ids = steps_kept_then_gone(&store).await;
        let cache = GitIdCache::new(1 << 20);
        let mut warm = Vec::new();
        for &id in &ids {
            warm.push(
                derive_with::<GitTree, _, _>(&store, id, &cache)
                    .await
                    .unwrap()
                    .id,
            );
        }
        assert_eq!(warm, alone);
        assert_ne!(alone[1], alone[2], "the entry kept changes the id");
        assert_eq!(alone[0], alone[2], "and its going gives the first back");
    });
}

/// A file in `d`, then a submodule kept in `d` and in a mode on the file, then neither.
async fn steps_kept_then_gone<B: ObjectBackend>(store: &B) -> Vec<ChangesetId> {
    let (file, _) = common::stored(store, b"file\n", FileKind::Regular).await;
    let mut history = History::new(store.clone());
    let sub = oid("0123456789abcdef0123456789abcdef01234567");
    let first = history
        .commit(
            &[],
            &common::changes([("d/f", file.clone()), ("e/g", file)]),
        )
        .await;
    let put = kept_extra(
        &[(b"d/sub", Some(("160000", sub)))],
        &[("e/g", Some("100664"))],
    );
    let second = history.commit_with(&[first], &Changes::new(), put).await;
    let gone = kept_extra(&[(b"d/sub", None)], &[("e/g", None)]);
    let third = history.commit_with(&[second], &Changes::new(), gone).await;
    vec![first, second, third]
}

/// A content whose info has no git blob id leaves the tree without one, cache or not, and
/// again for the next changeset that holds it.
#[test]
fn a_content_without_a_git_blob_id_is_never_given_one_by_the_cache() {
    run(async {
        let store = MemObjects::new();
        put_contents(&store).await;
        let bytes = &contents()[NO_GIT_ID[0]];
        let none = FileChange::Change {
            content: ContentId::of(bytes),
            size: bytes.len() as u64,
            kind: FileKind::Regular,
            copy_from: None,
        };
        let (other, _) = common::stored(&store, b"other\n", FileKind::Regular).await;
        let mut history = History::new(store.clone());
        let first = history
            .commit(
                &[],
                &common::changes([("d/n", none), ("d/o", other.clone())]),
            )
            .await;
        let second = history
            .commit(&[first], &common::changes([("e", other)]))
            .await;
        let cache = GitIdCache::new(1 << 20);
        for id in [first, second] {
            let value = derive_with::<GitTree, _, _>(&store, id, &cache)
                .await
                .unwrap();
            assert!(
                matches!(value.id, Err(NoGitTree::NoBlobId { .. })),
                "{value:?}"
            );
        }
        assert_eq!(cache.blob(ContentId::of(bytes)), None);
    });
}

/// The cache learns a directory once its record is written: a derivation that failed to
/// write it leaves the next one to compute it, and write it.
#[test]
fn a_directory_whose_record_was_not_written_is_written_by_the_next_derivation() {
    run(async {
        let store = Faulty::new(MemObjects::new());
        let (a, _) = common::stored(&store, b"a\n", FileKind::Regular).await;
        let mut history = History::new(store.clone());
        let first = history
            .commit(&[], &common::changes([("d/a", a.clone()), ("e/a", a)]))
            .await;
        let RootTree(root) = derive::<RootTree, _>(&store, first).await.unwrap();
        let failing = git_tree_key(root);
        store.fail_when(
            Fault::Before,
            1,
            move |call| matches!(call, Call::SetRecord { key, .. } if *key == failing),
        );
        let cache = GitIdCache::new(1 << 20);
        let failed = derive_with::<GitTree, _, _>(&store, first, &cache).await;
        assert!(failed.is_err(), "{failed:?}");
        assert_eq!(
            cache.tree(root),
            None,
            "learned before its record was written"
        );
        let value = derive_with::<GitTree, _, _>(&store, first, &cache)
            .await
            .unwrap();
        let written = store.inner().record(&git_tree_key(root)).await.unwrap();
        assert_eq!(written, Some(value.id.unwrap().as_bytes().to_vec()));
    });
}

/// A directory of 3,000 files needs more records than one read gives: they are read in
/// several, and the tree is git's, with a cache and without.
#[test]
fn a_directory_larger_than_one_read_of_records_is_read_in_several() {
    run(async {
        let store = Counting::new(MemObjects::new());
        let mut history = History::new(store.clone());
        let mut changes = Changes::new();
        let mut leaves = common::GitLeaves::new();
        for n in 0..3_000_u64 {
            let (change, _) = numbered(&store, n).await;
            let at = format!("big/f{n:04}");
            changes.insert(path(&at), change);
            let blob = ContentInfo::of(format!("contents {n}\n").as_bytes()).1.git;
            leaves.insert(at.into_bytes(), ("100644".to_owned(), blob.unwrap()));
        }
        let first = history.commit(&[], &changes).await;
        derive::<RootTree, _>(&store, first).await.unwrap();
        store.take();
        let cache = GitIdCache::new(1 << 20);
        let value = derive_with::<GitTree, _, _>(&store, first, &cache)
            .await
            .unwrap();
        assert_eq!(value.id, Ok(common::git_model(&leaves, &BTreeMap::new())));
        let log = store.take();
        assert_eq!(log.read_under(INFO_PREFIX).len(), 3_000);
        // Three reads of the infos of `big`, beside two of mappings (its own, its tree's),
        // the root's record and the read of `big`'s.
        assert_eq!(log.record_calls, 2 + 1 + 1 + 3, "calls to read records");
    });
}

const SIDE: u64 = 10;

fn file_path(t: u64, s: u64, f: u64) -> RepoPath {
    path(&format!("t{t}/s{s}/f{f:02}"))
}

/// Puts the contents `n`, with their records; gives the change that writes them.
async fn numbered<B: ObjectBackend>(store: &B, n: u64) -> (FileChange, ContentId) {
    let bytes = format!("contents {n}\n").into_bytes();
    let size = bytes.len() as u64;
    let content = put_content(store, bytes).await.unwrap();
    let change = FileChange::Change {
        content,
        size,
        kind: FileKind::Regular,
        copy_from: None,
    };
    (change, content)
}

/// The tree of 10,000 files in a counting store, its git tree derived with `cache`.
async fn base(
    cache: &GitIdCache,
) -> (
    Counting<MemObjects>,
    History<Counting<MemObjects>>,
    ChangesetId,
) {
    let store = Counting::new(MemObjects::new());
    let mut history = History::new(store.clone());
    let mut changes = Changes::new();
    for t in 0..SIDE {
        for s in 0..SIDE {
            for f in 0..100 {
                let (change, _) = numbered(&store, t * 1_000 + s * 100 + f).await;
                changes.insert(file_path(t, s, f), change);
            }
        }
    }
    let first = history.commit(&[], &changes).await;
    derive_with::<GitTree, _, _>(&store, first, cache)
        .await
        .unwrap();
    (store, history, first)
}

/// The directories whose trees differ between the trees of `a` and `b`, by tree id: those
/// of `b` that `a` does not hold.
async fn new_directories<B: ObjectBackend>(
    store: &B,
    a: ChangesetId,
    b: ChangesetId,
) -> BTreeSet<TreeId> {
    let RootTree(a) = derived::<RootTree, _>(store, a).await.unwrap().unwrap();
    let RootTree(b) = derived::<RootTree, _>(store, b).await.unwrap().unwrap();
    let before: BTreeSet<TreeId> = directories(store, a).await.into_iter().collect();
    directories(store, b)
        .await
        .into_iter()
        .filter(|tree| !before.contains(tree))
        .collect()
}

#[test]
fn with_a_warm_cache_a_changeset_reads_the_infos_of_what_it_changed_and_its_directories_once() {
    run(async {
        let cache = GitIdCache::new(64 << 20);
        let (store, mut history, mut parent) = base(&cache).await;
        for i in 0..20_u64 {
            let (change, content) = numbered(&store, 500_000 + i).await;
            let at = file_path(i % SIDE, (i * 3) % SIDE, (i * 7) % 100);
            let child = history.commit(&[parent], &[(at, change)].into()).await;
            derive::<RootTree, _>(&store, child).await.unwrap();
            let changed = new_directories(&store.inner, parent, child).await;
            assert_eq!(changed.len(), 3, "the root, a directory and the one in it");
            store.take();
            let value = derive_with::<GitTree, _, _>(&store, child, &cache)
                .await
                .unwrap();
            assert!(value.id.is_ok());
            let log = store.take();
            // The info of the content it wrote, and no other.
            assert_eq!(log.read_under(INFO_PREFIX), [info_key(content).as_slice()]);
            // The record of each directory it changed, once: none is there yet.
            let records: Vec<&[u8]> = log.read_under(GIT_TREE_PREFIX);
            let expected: BTreeSet<Vec<u8>> =
                changed.iter().map(|tree| git_tree_key(*tree)).collect();
            assert_eq!(records.len(), 3, "{i}: each directory once");
            assert_eq!(
                records
                    .iter()
                    .map(|key| key.to_vec())
                    .collect::<BTreeSet<_>>(),
                expected
            );
            // Four reads of mappings (its own, its parent's twice, its tree's), one call for
            // the root's record, and one per directory read.
            assert_eq!(log.record_calls, 4 + 1 + 3, "{i}: calls to read records");
            parent = child;
        }
    });
}

#[test]
fn with_a_new_cache_a_changeset_reads_what_it_reads_without_one_in_fewer_calls() {
    run(async {
        // The first parent's git tree derived with another cache, as by another engine.
        let (store, mut history, first) = base(&GitIdCache::new(64 << 20)).await;
        let mut changes = Changes::new();
        for (i, (t, s)) in [(0, 0), (2, 3), (4, 5), (6, 7), (8, 9)]
            .into_iter()
            .enumerate()
        {
            for f in [10, 11] {
                let (change, _) = numbered(&store, 100_000 + i as u64 * 10 + f).await;
                changes.insert(file_path(t, s, f), change);
            }
        }
        let child = history.commit(&[first], &changes).await;
        derive::<RootTree, _>(&store, child).await.unwrap();
        store.take();
        let cache = GitIdCache::new(64 << 20);
        derive_with::<GitTree, _, _>(&store, child, &cache)
            .await
            .unwrap();
        let log = store.take();
        // What the derivation without a cache reads: the infos of the five directories,
        // and the records of the root and of each directory in the directories read.
        assert_eq!(log.read_under(INFO_PREFIX).len(), 500);
        assert_eq!(log.read_under(GIT_TREE_PREFIX).len(), 1 + 10 + 5 * 10);
        // Four reads of mappings (its own, its parent's twice, its tree's), one call for the
        // root's record, and one per directory read: eleven.
        assert_eq!(log.record_calls, 4 + 1 + 11, "calls to read records");
        // The cache learned what was read and written: the 500 contents, the records found
        // (5 at the top, 9 in each of the five directories above a change), and the 11
        // directories computed.
        assert_eq!(cache.len(), 500 + 5 + 5 * 9 + 11);
    });
}

#[test]
fn a_small_cache_holds_its_bound_and_keeps_the_facts_in_use() {
    run(async {
        let bound = 140 << 10;
        let cache = GitIdCache::new(bound);
        assert!(cache.capacity() < 10_000 && cache.capacity() > 1_000);
        // 10,000 contents and 111 directories come through.
        let (store, mut history, mut parent) = base(&cache).await;
        assert!(cache.bytes() <= bound, "{} bytes", cache.bytes());
        assert!(cache.len() <= cache.capacity());
        assert!(cache.len() > cache.capacity() / 2, "{} facts", cache.len());
        // Git's leaves of the tree, to check each value against git's tree of them.
        let blob = |n: u64| {
            ContentInfo::of(format!("contents {n}\n").as_bytes())
                .1
                .git
                .unwrap()
        };
        let mut leaves = common::GitLeaves::new();
        for t in 0..SIDE {
            for s in 0..SIDE {
                for f in 0..100 {
                    let at = file_path(t, s, f).as_str().as_bytes().to_vec();
                    leaves.insert(at, ("100644".to_owned(), blob(t * 1_000 + s * 100 + f)));
                }
            }
        }
        // A line in one directory: after the first changeset, each reads the info of what
        // it wrote and no other.
        for i in 0..30_u64 {
            let (change, content) = numbered(&store, 600_000 + i).await;
            let at = file_path(7, 3, i % 100);
            let child = history
                .commit(&[parent], &[(at.clone(), change)].into())
                .await;
            leaves.insert(
                at.as_str().as_bytes().to_vec(),
                ("100644".to_owned(), blob(600_000 + i)),
            );
            derive::<RootTree, _>(&store, child).await.unwrap();
            store.take();
            let value = derive_with::<GitTree, _, _>(&store, child, &cache)
                .await
                .unwrap();
            assert_eq!(value.id, Ok(common::git_model(&leaves, &BTreeMap::new())));
            let infos = store.take().read_under(INFO_PREFIX).len();
            if i > 0 {
                assert_eq!(infos, 1, "{i}: infos read again");
            }
            assert_eq!(cache.blob(content), Some(blob(600_000 + i)));
            assert!(cache.bytes() <= bound);
            parent = child;
        }
    });
}
