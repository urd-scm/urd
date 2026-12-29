//! What git's tree of a changeset reads and writes, counted on a tree of 10,000 files in
//! 100 directories of 100 files (`t0/s0/f00` to `t9/s9/f99`), its first parent's derived:
//!
//! - ten files touched in five directories read only those five directories, the
//!   directories above them up to the root, the info of each file in the five, and the
//!   record of each directory in the directories read; they write the record of each of
//!   those directories and the mapping, and no object;
//! - a directory on the way to a submodule is read again for each changeset, its
//!   neighbours are not;
//! - a history that keeps nothing outside Urd's tree writes nothing for it.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};

use common::{Changes, Counting, History, kept_extra, oid, path, run};
use urd_derive::{
    GIT_TREE_PREFIX, GitTree, INFO_PREFIX, RootTree, derive, info_key, mapping_key, put_content,
};
use urd_store::{MemObjects, ObjectBackend, StoreFetch};
use urd_types::Hash;
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::object::Object;
use urd_types::path::RepoPath;
use urd_types::shard::Fetch;
use urd_types::tree::{Entry, Tree, TreeRoot, TreeShard};

const SUBMODULE: &str = "0123456789abcdef0123456789abcdef01234567";

fn file_path(t: u64, s: u64, f: u64) -> RepoPath {
    path(&format!("t{t}/s{s}/f{f:02}"))
}

/// Puts the contents `n`, with their records; gives the change that writes them.
async fn contents<B: ObjectBackend>(store: &B, n: u64) -> (FileChange, ContentId) {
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

/// Every node of the stored tree `id`: its root, and the shards below it.
async fn nodes<B: ObjectBackend>(store: &B, id: TreeId) -> Vec<Hash> {
    let mut fetch = StoreFetch::new(store);
    let mut nodes = vec![id.hash()];
    let root = fetch.fetch(id.hash()).await.unwrap().unwrap();
    let mut pointers = match TreeRoot::from_bytes(&root).unwrap() {
        TreeRoot::Flat(_) => Vec::new(),
        TreeRoot::Sharded { pointers, .. } => pointers,
    };
    while let Some(pointer) = pointers.pop() {
        let hash = pointer.shard.hash();
        nodes.push(hash);
        let bytes = fetch.fetch(hash).await.unwrap().unwrap();
        if let TreeShard::Pointers {
            pointers: below, ..
        } = TreeShard::from_bytes(&bytes).unwrap()
        {
            pointers.extend(below);
        }
    }
    nodes
}

/// Every directory of the stored tree `root`, by the hash of each of its nodes: a directory
/// of 100 files is sharded.
async fn directories<B: ObjectBackend>(store: &B, root: TreeId) -> BTreeMap<Hash, String> {
    let mut found = BTreeMap::new();
    let mut stack = vec![(String::new(), root)];
    while let Some((dir, id)) = stack.pop() {
        let tree = Tree::read_async(id, StoreFetch::new(store)).await.unwrap();
        for (name, entry) in &tree.entries {
            if let Entry::Dir { tree, .. } = entry {
                let below = if dir.is_empty() {
                    name.to_string()
                } else {
                    format!("{dir}/{name}")
                };
                stack.push((below, *tree));
            }
        }
        for node in nodes(store, id).await {
            found.insert(node, dir.clone());
        }
    }
    found
}

/// The tree of 10,000 files, and a store that counts.
struct Base {
    store: Counting<MemObjects>,
    history: History<Counting<MemObjects>>,
    /// The contents of each file.
    files: BTreeMap<RepoPath, ContentId>,
    first: ChangesetId,
}

async fn base(extra: BTreeMap<String, Vec<u8>>) -> Base {
    let store = Counting::new(MemObjects::new());
    let mut history = History::new(store.clone());
    let mut changes = Changes::new();
    let mut files = BTreeMap::new();
    for t in 0..10 {
        for s in 0..10 {
            for f in 0..100 {
                let (change, content) = contents(&store, t * 1_000 + s * 100 + f).await;
                changes.insert(file_path(t, s, f), change);
                files.insert(file_path(t, s, f), content);
            }
        }
    }
    let first = history.commit_with(&[], &changes, extra).await;
    derive::<GitTree, _>(&store, first).await.unwrap();
    Base {
        store,
        history,
        files,
        first,
    }
}

impl Base {
    /// Makes the child of `parent` with `changes`, derives its tree (not counted), then its
    /// git tree, counted: what it read and wrote, with the directories of its tree.
    async fn count(
        &mut self,
        parent: ChangesetId,
        changes: &Changes,
    ) -> (ChangesetId, common::Log, BTreeMap<Hash, String>) {
        let child = self.history.commit(&[parent], changes).await;
        let RootTree(root) = derive::<RootTree, _>(&self.store, child).await.unwrap();
        let dirs = directories(&self.store.inner, root).await;
        self.store.take();
        let value = derive::<GitTree, _>(&self.store, child).await.unwrap();
        assert!(value.id.is_ok(), "{value:?}");
        (child, self.store.take(), dirs)
    }
}

/// The directories `paths`, once for each of their nodes, sorted.
fn nodes_of(dirs: &BTreeMap<Hash, String>, paths: &[&str]) -> Vec<String> {
    let mut nodes: Vec<String> = dirs
        .values()
        .filter(|dir| paths.contains(&dir.as_str()))
        .cloned()
        .collect();
    nodes.sort();
    nodes
}

/// The directories whose nodes `log` read, by path, once for each node read.
fn read_dirs(log: &common::Log, dirs: &BTreeMap<Hash, String>, skip: ChangesetId) -> Vec<String> {
    let mut read: Vec<String> = log
        .gets
        .iter()
        .filter(|hash| **hash != skip.hash())
        .map(|hash| {
            dirs.get(hash)
                .cloned()
                .unwrap_or_else(|| panic!("an object read that is no directory: {hash}"))
        })
        .collect();
    read.sort();
    read
}

#[test]
fn ten_files_in_five_directories_read_those_directories_and_the_ones_above() {
    run(async {
        let mut base = base(BTreeMap::new()).await;
        let mut changes = Changes::new();
        let touched = [(0, 0), (2, 3), (4, 5), (6, 7), (8, 9)];
        for (i, (t, s)) in touched.into_iter().enumerate() {
            for f in [10, 11] {
                let (change, content) = contents(&base.store, 100_000 + i as u64 * 10 + f).await;
                changes.insert(file_path(t, s, f), change);
                base.files.insert(file_path(t, s, f), content);
            }
        }
        let first = base.first;
        let (child, log, dirs) = base.count(first, &changes).await;

        // The nodes of the five directories, of those above them and of the root, each once.
        let read = read_dirs(&log, &dirs, child);
        let paths: Vec<String> = touched
            .iter()
            .flat_map(|(t, s)| [format!("t{t}"), format!("t{t}/s{s}")])
            .chain([String::new()])
            .collect();
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        let expected = nodes_of(&dirs, &paths);
        assert!(
            expected.len() > paths.len(),
            "the directories of files are sharded"
        );
        assert_eq!(read, expected);

        // The info of each file in the five directories, and of no other.
        let infos: BTreeSet<&[u8]> = log.read_under(INFO_PREFIX).into_iter().collect();
        let expected: BTreeSet<Vec<u8>> = base
            .files
            .iter()
            .filter(|(path, _)| {
                touched
                    .iter()
                    .any(|(t, s)| path.as_str().starts_with(&format!("t{t}/s{s}/")))
            })
            .map(|(_, content)| info_key(*content))
            .collect();
        assert_eq!(infos.len(), 500);
        assert_eq!(
            infos,
            expected.iter().map(Vec::as_slice).collect::<BTreeSet<_>>()
        );
        assert_eq!(log.read_under(INFO_PREFIX).len(), 500, "an info read twice");

        // The record of the root, and of each directory in the directories read: 10 at the
        // top, 10 in each of the five above a change.
        assert_eq!(log.read_under(GIT_TREE_PREFIX).len(), 1 + 10 + 5 * 10);

        // Written: the record of each directory computed, and the mapping; no object.
        assert_eq!(log.written_under(GIT_TREE_PREFIX).len(), 1 + 5 + 5);
        assert_eq!(
            log.set_record_keys.len(),
            1 + 5 + 5 + 1,
            "{:?}",
            log.set_record_keys
        );
        assert!(log.set_record_keys.contains(&mapping_key::<GitTree>(child)));
        assert_eq!(
            log.puts,
            [],
            "a history that keeps nothing writes no object"
        );
        eprintln!(
            "ten files in five directories: {} nodes, {} infos and {} records of directories \
             read; {} records written",
            read.len(),
            infos.len(),
            log.read_under(GIT_TREE_PREFIX).len(),
            log.set_record_keys.len()
        );
    });
}

#[test]
fn a_directory_on_the_way_to_a_submodule_is_read_again_and_its_neighbours_are_not() {
    run(async {
        let kept = kept_extra(&[(b"t3/s4/sub", Some(("160000", oid(SUBMODULE))))], &[]);
        let mut base = base(kept).await;
        let first = base.first;

        // A change elsewhere: the way to the submodule is read again.
        let (change, _) = contents(&base.store, 200_000).await;
        let changes: Changes = [(file_path(7, 1, 0), change)].into();
        let (child, log, dirs) = base.count(first, &changes).await;
        assert_eq!(
            read_dirs(&log, &dirs, child),
            nodes_of(&dirs, &["", "t3", "t3/s4", "t7", "t7/s1"])
        );
        // Its files' infos are read again too: 100 there, 100 in the directory touched.
        assert_eq!(log.read_under(INFO_PREFIX).len(), 200);
        // The records of the plain directories in the root, in `t7` and in `t3`.
        assert_eq!(log.read_under(GIT_TREE_PREFIX).len(), 9 + 10 + 9);
        // Nothing is recorded on the way to the submodule.
        assert_eq!(log.written_under(GIT_TREE_PREFIX).len(), 2);

        // No change at all: the way to the submodule, and nothing else.
        let (grandchild, log, dirs) = base.count(child, &Changes::new()).await;
        assert_eq!(
            read_dirs(&log, &dirs, grandchild),
            nodes_of(&dirs, &["", "t3", "t3/s4"])
        );
        assert_eq!(log.read_under(INFO_PREFIX).len(), 100);
        assert_eq!(log.read_under(GIT_TREE_PREFIX).len(), 9 + 9);
        assert_eq!(log.written_under(GIT_TREE_PREFIX).len(), 0);
    });
}

#[test]
fn a_history_that_keeps_nothing_writes_a_mapping_and_the_records_of_what_differs() {
    run(async {
        let mut base = base(BTreeMap::new()).await;
        let mut parent = base.first;
        for i in 0..20_u64 {
            let (change, _) = contents(&base.store, 300_000 + i).await;
            let changes: Changes = [(file_path(i % 10, (i * 3) % 10, i % 100), change)].into();
            let (child, log, _) = base.count(parent, &changes).await;
            assert_eq!(log.puts, []);
            // The mapping, and the records of the root, a directory and the one in it.
            let mut written = log.set_record_keys.clone();
            written.sort();
            let mut expected: Vec<Vec<u8>> = log
                .written_under(GIT_TREE_PREFIX)
                .into_iter()
                .map(<[u8]>::to_vec)
                .collect();
            assert_eq!(expected.len(), 3);
            expected.push(mapping_key::<GitTree>(child));
            expected.sort();
            assert_eq!(written, expected);
            parent = child;
        }
    });
}
