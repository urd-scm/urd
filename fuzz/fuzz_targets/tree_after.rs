//! Readers of stored maps that start after a key, against the plain readers, their items
//! filtered.
//!
//! The input describes a tree, then edits that make a second tree from it, as for
//! `tree_diff`, and keys to start after. For each key, both ways: the walk of a tree's top
//! directory after a name gives the entries after it; the comparison of the two top
//! directories after a name gives the items of the whole comparison after it, reading no node
//! twice and nothing when the two are equal; the comparison of the two trees file by file
//! after a path gives the items of the whole comparison after it. After the first key, the
//! walk of the files of the first tree as a list of changes, when it is long enough to be
//! sharded, gives the changes after it.
//!
//! The input: two bytes for the number of files (modulo 2,049), one for the length of a
//! suffix of their names (modulo 201), one for the number of keys (modulo 5), then four bytes
//! per key, then edits of four bytes `[op, a, b, c]`, as in `tree_diff`. A key `[how, a, b,
//! c]` starts from the path of a file of the first tree chosen by `a` and `b`, or of the
//! second; `how % 7` keeps it, or takes the directory above it, a path below it, a path right
//! after it, a new path made of `a`, `b` and `c`, or a path before or after every other. The
//! name a key gives the readers of one directory is its first. A file `i` is at the top when
//! `i % 4` is 0, else in one of three directories, and one level deeper when it is 3.

#![no_main]

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::{self, Future};
use std::ops::Bound::{Excluded, Unbounded};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use libfuzzer_sys::fuzz_target;
use urd_types::Hash;
use urd_types::changeset::{self, FileChange, FileChanges, FileKind};
use urd_types::id::{ContentId, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_types::shard::{Change, Fetch};
use urd_types::tree::{self, Entry, File, Tree};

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
        Poll::Pending => panic!("a reader waited on a store that is always ready"),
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

/// The items after `key`.
fn after<K: Ord, V>(items: impl IntoIterator<Item = (K, V)>, key: &K) -> Vec<(K, V)> {
    items.into_iter().filter(|(k, _)| k > key).collect()
}

/// The path a key `[how, a, b, c]` makes.
fn key(record: [u8; 4], before: &[RepoPath], after: &[RepoPath], suffix: &str) -> RepoPath {
    let [how, a, b, c] = record;
    let at = usize::from(a) << 8 | usize::from(b);
    let base = if how & 0x80 == 0 {
        before.get(at % before.len().max(1))
    } else {
        after.get(at % after.len().max(1))
    };
    let new = || RepoPath::new(format!("{a}.{b}{suffix}/{c}")).unwrap();
    let Some(base) = base else {
        return new();
    };
    match how % 7 {
        0 => base.clone(),
        1 => base.parent().unwrap_or_else(|| base.clone()),
        2 => base.join(&Name::new(format!("{c}")).unwrap()).unwrap(),
        3 => RepoPath::new(format!("{base}!")).unwrap(),
        4 => new(),
        // Before every path made here, and after every one.
        5 => RepoPath::new("!").unwrap(),
        _ => RepoPath::new("~").unwrap(),
    }
}

/// Checks the readers of the trees `a` and `b`, one way, after `key`.
fn check(
    (id_a, top_a, files_a): (TreeId, &Tree, &Files),
    (id_b, top_b, files_b): (TreeId, &Tree, &Files),
    key: &RepoPath,
    objects: &Objects,
) {
    let read = |hash: Hash| objects.get(&hash).cloned();
    let name = Name::new(key.components().next().unwrap()).unwrap();

    let entries: Vec<(Name, Entry)> = tree::entries_after(id_a, &name, read)
        .collect::<Result<_, _>>()
        .unwrap();
    let all: Vec<_> = top_a.entries.iter().map(|(n, e)| (n.clone(), *e)).collect();
    assert_eq!(entries, after(all, &name));

    let mut store = Store {
        objects,
        asked: Vec::new(),
    };
    let mut diff = tree::diff_after_async(Some(id_a), Some(id_b), &name, &mut store);
    let mut items = Vec::new();
    while let Some(item) = now(diff.next()) {
        items.push(item.unwrap());
    }
    assert_eq!(items, after(compare(&top_a.entries, &top_b.entries), &name));
    let distinct: BTreeSet<Hash> = store.asked.iter().copied().collect();
    assert_eq!(distinct.len(), store.asked.len(), "a node read twice");
    if id_a == id_b {
        assert!(store.asked.is_empty(), "equal roots read");
    }

    let files: Vec<_> = tree::diff_files_after(Some(id_a), Some(id_b), key, read)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(files, after(compare(files_a, files_b), key));
}

fuzz_target!(|bytes: &[u8]| {
    let [n0, n1, pad, count, rest @ ..] = bytes else {
        return;
    };
    let n = u32::from(u16::from_le_bytes([*n0, *n1])) % 2_049;
    let suffix = "x".repeat(usize::from(*pad) % 201);
    let keys = usize::from(*count) % 5;
    let Some((keys, edits)) = rest.split_at_checked(4 * keys) else {
        return;
    };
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
    let mut after_files = before.clone();
    for record in edits.chunks_exact(4) {
        let &[op, a, b, c] = record else {
            continue;
        };
        let new = || RepoPath::new(format!("{a}.{b}{suffix}/{c}")).unwrap();
        let at = (usize::from(a) << 8 | usize::from(b)) % paths.len().max(1);
        let Some(base) = paths.get(at) else {
            put(&mut after_files, new(), file(u64::from(c)));
            continue;
        };
        match op % 6 {
            0 => {
                after_files.remove(base);
            }
            1 => {
                let content = file(u64::from(c) << 32);
                if after_files.contains_key(base) {
                    after_files.insert(base.clone(), content);
                }
            }
            2 => {
                let next = RepoPath::new(format!("{base}!{c}")).unwrap();
                put(&mut after_files, next, file(u64::from(c)));
            }
            3 => {
                let below = base.join(&Name::new(format!("{c}")).unwrap()).unwrap();
                put(&mut after_files, below, file(u64::from(c)));
            }
            4 => {
                if let Some(directory) = base.parent() {
                    put(&mut after_files, directory, file(u64::from(c)));
                }
            }
            _ => put(&mut after_files, new(), file(u64::from(op))),
        }
    }

    let mut objects = Objects::new();
    let (id_a, top_a) = store(&before, &mut objects);
    let (id_b, top_b) = store(&after_files, &mut objects);
    let a = (id_a, &top_a, &before);
    let b = (id_b, &top_b, &after_files);

    // The files of the first tree as the changes of a changeset.
    let changes: BTreeMap<RepoPath, FileChange> = before
        .iter()
        .map(|(path, file)| {
            let change = FileChange::Change {
                content: file.content,
                size: file.size,
                kind: file.kind,
                copy_from: None,
            };
            (path.clone(), change)
        })
        .collect();
    let built = FileChanges::build(&[], &changes, |object| {
        objects.insert(object.hash, object.bytes);
    })
    .unwrap();

    let paths_after: Vec<RepoPath> = after_files.keys().cloned().collect();
    for (i, record) in keys.chunks_exact(4).enumerate() {
        let &[how, x, y, z] = record else {
            continue;
        };
        let key = key([how, x, y, z], &paths, &paths_after, &suffix);
        check(a, b, &key, &objects);
        check(b, a, &key, &objects);
        // Reading a list of changes is slow: after the first key only.
        if i == 0
            && let FileChanges::Sharded(top) = built.file_changes
        {
            let read: Vec<(RepoPath, FileChange)> =
                changeset::file_changes_after(top, &key, |hash| objects.get(&hash).cloned())
                    .collect::<Result<_, _>>()
                    .unwrap();
            assert_eq!(read, after(changes.clone(), &key));
        }
    }
});
