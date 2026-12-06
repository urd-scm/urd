//! Comparisons of stored trees, against comparisons of their lists of entries and of their
//! sets of files.
//!
//! The input describes a tree, then edits that make a second tree from it. Both ways, the
//! comparison of the two top directories must give what comparing their lists of entries
//! gives, and read exactly the nodes of each layout that the other does not hold, each once,
//! as its form with a function does; the comparison of the two trees file by file must give
//! what comparing their sets of files gives.
//!
//! The input: two bytes for the number of files (modulo 2,049), one for the length of a
//! suffix of their names (modulo 201: long names make large directories from few files; as a
//! suffix, they leave paths that differ early, cheap to compare), then edits of four bytes
//! `[op, a, b, c]`. `a` and `b` choose a file of the first tree; `op % 6` removes it, changes
//! its contents, puts a file next to it, puts a file below it (it becomes a directory), puts a
//! file in place of the directory that holds it (the directory becomes a file), or puts a file
//! at a new path made of `a`, `b` and `c`. A file `i` is at the top when `i % 4` is 0, else in
//! one of three directories, and one level deeper when it is 3.

#![no_main]

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::{self, Future};
use std::ops::Bound::{Excluded, Unbounded};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use libfuzzer_sys::fuzz_target;
use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::object::Object;
use urd_types::path::{Name, RepoPath};
use urd_types::shard::{Change, Fetch};
use urd_types::tree::{self, Entry, File, Tree, TreeRoot, TreeShard};

type Objects = BTreeMap<Hash, Vec<u8>>;
type Files = BTreeMap<RepoPath, File>;

/// A store that is always ready, and keeps the hashes it was asked for.
struct Store<'a> {
    objects: &'a Objects,
    asked: Vec<Hash>,
}

impl Fetch for Store<'_> {
    type Error = Infallible;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Infallible>> + Send {
        self.asked.push(hash);
        future::ready(Ok(self.objects.get(&hash).cloned()))
    }
}

/// Runs a future that never waits.
fn now<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("a comparison waited on a store that is always ready"),
    }
}

fn file(k: u64) -> File {
    File {
        content: ContentId::of(&k.to_le_bytes()),
        size: k,
        kind: FileKind::Regular,
    }
}

/// Puts `file` at `path`, as a tree holds it: a file at a directory above `path` goes, and
/// so does a directory at `path`.
fn put(files: &mut Files, path: RepoPath, file: File) {
    let mut above = path.parent();
    while let Some(directory) = above {
        files.remove(&directory);
        above = directory.parent();
    }
    let below: Vec<RepoPath> = files
        .range((Excluded(&path), Unbounded))
        .map(|(below, _)| below)
        .take_while(|below| path.is_ancestor_of(below))
        .cloned()
        .collect();
    for below in below {
        files.remove(&below);
    }
    files.insert(path, file);
}

/// Stores the tree of `files`, and returns its id and its top directory.
fn store(files: &Files, objects: &mut Objects) -> (TreeId, Tree) {
    let mut below: BTreeMap<Name, Files> = BTreeMap::new();
    let mut tree = Tree::default();
    for (path, file) in files {
        match path.as_str().split_once('/') {
            None => {
                let entry = Entry::File {
                    content: file.content,
                    size: file.size,
                    kind: file.kind,
                };
                tree.entries
                    .insert(Name::new(path.as_str()).unwrap(), entry);
            }
            Some((first, rest)) => {
                let files = below.entry(Name::new(first).unwrap()).or_default();
                files.insert(RepoPath::new(rest).unwrap(), *file);
            }
        }
    }
    for (name, files) in below {
        let (id, inside) = store(&files, objects);
        let rollup = inside.rollup();
        tree.entries.insert(name, Entry::Dir { tree: id, rollup });
    }
    let id = tree.build(|object| {
        objects.insert(object.hash, object.bytes);
    });
    (id, tree)
}

/// The nodes of a stored directory, its root included.
fn nodes(id: TreeId, objects: &Objects) -> BTreeSet<Hash> {
    let mut nodes = BTreeSet::from([id.hash()]);
    let mut level = match TreeRoot::from_bytes(&objects[&id.hash()]).unwrap() {
        TreeRoot::Flat(_) => return nodes,
        TreeRoot::Sharded { pointers, .. } => pointers,
    };
    while !level.is_empty() {
        let mut below = Vec::new();
        for pointer in &level {
            nodes.insert(pointer.shard.hash());
            if let TreeShard::Pointers { pointers, .. } =
                TreeShard::from_bytes(&objects[&pointer.shard.hash()]).unwrap()
            {
                below.extend(pointers);
            }
        }
        level = below;
    }
    nodes
}

/// What comparing two maps gives.
fn compare<K: Ord + Clone, V: Copy + Eq>(
    before: &BTreeMap<K, V>,
    after: &BTreeMap<K, V>,
) -> Vec<(K, Change<V>)> {
    let keys: BTreeSet<&K> = before.keys().chain(after.keys()).collect();
    keys.into_iter()
        .filter_map(|key| {
            let change = match (before.get(key), after.get(key)) {
                (Some(a), Some(b)) if a == b => return None,
                (Some(&a), Some(&b)) => Change::Changed {
                    before: a,
                    after: b,
                },
                (Some(&a), None) => Change::Removed(a),
                (None, Some(&b)) => Change::Added(b),
                (None, None) => return None,
            };
            Some((key.clone(), change))
        })
        .collect()
}

/// Checks both comparisons of `before` and `after`, one way.
fn check(
    (id_a, top_a, files_a): (TreeId, &Tree, &Files),
    (id_b, top_b, files_b): (TreeId, &Tree, &Files),
    objects: &Objects,
) {
    let mut store = Store {
        objects,
        asked: Vec::new(),
    };
    let mut diff = tree::diff_async(Some(id_a), Some(id_b), &mut store);
    let mut items = Vec::new();
    while let Some(item) = now(diff.next()) {
        items.push(item.unwrap());
    }
    assert_eq!(items, compare(&top_a.entries, &top_b.entries));
    let read: BTreeSet<Hash> = store.asked.iter().copied().collect();
    assert_eq!(read.len(), store.asked.len(), "an object read twice");
    let expected: BTreeSet<Hash> = if id_a == id_b {
        BTreeSet::new()
    } else {
        let (a, b) = (nodes(id_a, objects), nodes(id_b, objects));
        a.symmetric_difference(&b).copied().collect()
    };
    assert_eq!(read, expected, "not the nodes one layout holds alone");
    let function: Vec<_> = tree::diff(Some(id_a), Some(id_b), |hash| objects.get(&hash).cloned())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(function, items);

    let files: Vec<_> =
        tree::diff_files(Some(id_a), Some(id_b), |hash| objects.get(&hash).cloned())
            .collect::<Result<_, _>>()
            .unwrap();
    assert_eq!(files, compare(files_a, files_b));
}

fuzz_target!(|bytes: &[u8]| {
    let [n0, n1, pad, rest @ ..] = bytes else {
        return;
    };
    let n = u32::from(u16::from_le_bytes([*n0, *n1])) % 2_049;
    let suffix = "x".repeat(usize::from(*pad) % 201);
    let paths: Vec<RepoPath> = (0..n)
        .map(|i| {
            let name = format!("{i}{suffix}");
            let path = match i % 4 {
                0 => name,
                3 => format!("d{}/e/{name}", i % 3),
                _ => format!("d{}/{name}", i % 3),
            };
            RepoPath::new(path).unwrap()
        })
        .collect();
    let before: Files = paths
        .iter()
        .zip(0u64..)
        .map(|(path, i)| (path.clone(), file(i)))
        .collect();
    let mut after = before.clone();
    for record in rest.chunks_exact(4) {
        let &[op, a, b, c] = record else {
            continue;
        };
        let new = || RepoPath::new(format!("{a}.{b}{suffix}/{c}")).unwrap();
        let at = (usize::from(a) << 8 | usize::from(b)) % paths.len().max(1);
        let Some(base) = paths.get(at) else {
            put(&mut after, new(), file(u64::from(c)));
            continue;
        };
        match op % 6 {
            0 => {
                after.remove(base);
            }
            1 => {
                let content = file(u64::from(c) << 32);
                if after.contains_key(base) {
                    after.insert(base.clone(), content);
                }
            }
            2 => {
                let next = RepoPath::new(format!("{base}!{c}")).unwrap();
                put(&mut after, next, file(u64::from(c)));
            }
            3 => {
                let below = base.join(&Name::new(format!("{c}")).unwrap()).unwrap();
                put(&mut after, below, file(u64::from(c)));
            }
            4 => {
                if let Some(directory) = base.parent() {
                    put(&mut after, directory, file(u64::from(c)));
                }
            }
            _ => put(&mut after, new(), file(u64::from(op))),
        }
    }

    let mut objects = Objects::new();
    let (id_a, top_a) = store(&before, &mut objects);
    let (id_b, top_b) = store(&after, &mut objects);
    let a = (id_a, &top_a, &before);
    let b = (id_b, &top_b, &after);
    check(a, b, &objects);
    check(b, a, &objects);
});
