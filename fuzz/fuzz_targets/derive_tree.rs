//! The tree that changes make of a stored tree, against a model of the definition.
//!
//! The input describes a set of files and a list of changes, valid or not. The changes are
//! applied to the stored tree of the files with `urd_derive::apply`. When the model accepts
//! them, the result is the id that a build from nothing gives for the files the model
//! holds, and every object of that build is in the store. When the model refuses them,
//! `apply` refuses them too, with the same refusal: the same kind, the same path. It never
//! panics, and never fails otherwise.
//!
//! The input: one byte `n` for the size of a directory `big`: `n % 32` files below `0xf0`,
//! else `1,350 + 8 × (n - 0xf0)`, about where a directory is cut into shards (rare, as these
//! inputs are slow). Then records of three bytes `[op, a, b]`. Up to the first record whose
//! `op` is `0xff`, each record is a file of the base, at the path `a` of a pool of 84 paths
//! made of the names `a`, `b`, `a-` and `c.d`, one to three deep; a file at a path taken
//! already, or below or above a file of the base, is left out. After it, each record is a
//! change: by `op % 4`, a deletion at the path `a`, a file `b` at the path `a`, a deletion of
//! the file `a × 256 + b` of `big` (modulo its size and 8 more), or a file there. A path
//! changed twice keeps its first change. An even `n` with no file at all applies the changes
//! to nothing rather than to the empty tree.

#![no_main]

use std::collections::BTreeMap;
use std::future::Future;
use std::ops::Bound;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use libfuzzer_sys::fuzz_target;
use urd_derive::{DeriveError, Refusal, apply};
use urd_store::{MemObjects, ObjectBackend};
use urd_types::changeset::{FileChange, FileChanges, FileKind};
use urd_types::id::{ContentId, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_types::shard::NewObject;
use urd_types::tree::{Entry, Tree};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct File {
    content: ContentId,
    size: u64,
    kind: FileKind,
}

type Files = BTreeMap<RepoPath, File>;
type Changes = BTreeMap<RepoPath, FileChange>;

fn file(n: u64) -> File {
    let kinds = [FileKind::Regular, FileKind::Executable, FileKind::Symlink];
    File {
        content: ContentId::of(&n.to_le_bytes()),
        size: n,
        kind: kinds[(n % 3) as usize],
    }
}

fn put(file: File) -> FileChange {
    FileChange::Change {
        content: file.content,
        size: file.size,
        kind: file.kind,
        copy_from: None,
    }
}

/// Runs a future that never waits: the store in memory answers at once.
fn now<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("a store in memory made a future wait"),
    }
}

/// Every path of one to three of the names.
fn pool() -> Vec<RepoPath> {
    const NAMES: [&str; 4] = ["a", "b", "a-", "c.d"];
    let mut paths = Vec::new();
    let mut level = vec![String::new()];
    for _ in 0..3 {
        let mut next = Vec::new();
        for prefix in &level {
            for name in NAMES {
                let text = if prefix.is_empty() {
                    name.to_owned()
                } else {
                    format!("{prefix}/{name}")
                };
                paths.push(RepoPath::new(text.as_str()).unwrap());
                next.push(text);
            }
        }
        level = next;
    }
    paths
}

fn big(i: u64) -> RepoPath {
    RepoPath::new(format!("big/f{i:05}")).unwrap()
}

/// The ancestors of `path`, from the top.
fn ancestors(path: &RepoPath) -> Vec<RepoPath> {
    let mut ancestors = Vec::new();
    let mut next = path.parent();
    while let Some(ancestor) = next {
        next = ancestor.parent();
        ancestors.push(ancestor);
    }
    ancestors.reverse();
    ancestors
}

/// The model: the files that `changes` make of `base`, change by change, or the first
/// change refused.
fn model(base: &Files, changes: &Changes) -> Result<Files, Refusal> {
    let mut files = base.clone();
    let mut previous: Option<(&RepoPath, bool)> = None;
    for (path, change) in changes {
        if let Some((outer, false)) = previous
            && outer.is_ancestor_of(path)
        {
            return Err(Refusal::Nested {
                path: outer.clone(),
                descendant: path.clone(),
            });
        }
        previous = Some((path, *change == FileChange::Delete));
        match change {
            FileChange::Delete => {
                if base.contains_key(path) {
                    files.remove(path);
                } else if base.keys().any(|file| path.is_ancestor_of(file)) {
                    return Err(Refusal::DeleteDirectory { path: path.clone() });
                } else {
                    return Err(Refusal::DeleteMissing { path: path.clone() });
                }
            }
            FileChange::Change {
                content,
                size,
                kind,
                ..
            } => {
                for ancestor in ancestors(path) {
                    if base.contains_key(&ancestor)
                        && changes.get(&ancestor) != Some(&FileChange::Delete)
                    {
                        return Err(Refusal::BelowFile {
                            path: path.clone(),
                            file: ancestor,
                        });
                    }
                }
                files.retain(|file, _| !path.is_ancestor_of(file));
                let file = File {
                    content: *content,
                    size: *size,
                    kind: *kind,
                };
                files.insert(path.clone(), file);
            }
            FileChange::Conflict { .. } => unreachable!("the input makes no conflict"),
        }
    }
    Ok(files)
}

/// A directory of the model, as nested maps.
enum Node {
    File(File),
    Dir(BTreeMap<String, Node>),
}

/// The tree of `files` built from nothing, each directory with `Tree::build`.
fn build(files: &Files) -> (TreeId, Vec<NewObject>) {
    let mut root = BTreeMap::new();
    for (path, file) in files {
        let components: Vec<&str> = path.components().collect();
        let (last, dirs) = components.split_last().unwrap();
        let mut dir = &mut root;
        for component in dirs {
            let node = dir
                .entry((*component).to_owned())
                .or_insert_with(|| Node::Dir(BTreeMap::new()));
            let Node::Dir(inner) = node else {
                panic!("a file above another one in the model");
            };
            dir = inner;
        }
        dir.insert((*last).to_owned(), Node::File(*file));
    }
    let mut objects = Vec::new();
    let tree = build_dir(&root, &mut objects);
    let id = tree.build(|object| objects.push(object));
    (id, objects)
}

fn build_dir(dir: &BTreeMap<String, Node>, objects: &mut Vec<NewObject>) -> Tree {
    let mut tree = Tree::default();
    for (name, node) in dir {
        let entry = match node {
            Node::File(file) => Entry::File {
                content: file.content,
                size: file.size,
                kind: file.kind,
            },
            Node::Dir(inner) => {
                let inner = build_dir(inner, objects);
                Entry::Dir {
                    tree: inner.build(|object| objects.push(object)),
                    rollup: inner.rollup(),
                }
            }
        };
        tree.entries
            .insert(Name::new(name.as_str()).unwrap(), entry);
    }
    tree
}

fuzz_target!(|bytes: &[u8]| {
    let [n, records @ ..] = bytes else {
        return;
    };
    let pool = pool();
    let size = if *n < 0xf0 {
        u64::from(*n % 32)
    } else {
        1_350 + 8 * u64::from(*n - 0xf0)
    };
    let mut base: Files = (0..size).map(|i| (big(i), file(i))).collect();
    let mut changes = Changes::new();
    let mut in_base = true;
    for record in records.chunks_exact(3) {
        let &[op, a, b] = record else {
            continue;
        };
        if in_base {
            if op == 0xff {
                in_base = false;
                continue;
            }
            let path = pool[usize::from(a) % pool.len()].clone();
            // What is below a path comes right after it.
            let below = base
                .range::<RepoPath, _>((Bound::Excluded(&path), Bound::Unbounded))
                .next()
                .is_some_and(|(file, _)| path.is_ancestor_of(file));
            let above = ancestors(&path).iter().any(|dir| base.contains_key(dir));
            if !below && !above {
                base.entry(path).or_insert(file(u64::from(b)));
            }
            continue;
        }
        let at = u64::from(a) << 8 | u64::from(b);
        let (path, change) = match op % 4 {
            0 => (
                pool[usize::from(a) % pool.len()].clone(),
                FileChange::Delete,
            ),
            1 => (
                pool[usize::from(a) % pool.len()].clone(),
                put(file(u64::from(b))),
            ),
            2 => (big(at % (size + 8).max(1)), FileChange::Delete),
            _ => (big(at % (size + 8).max(1)), put(file(at + 1))),
        };
        changes.entry(path).or_insert(change);
    }

    let store = MemObjects::new();
    let base_id = if base.is_empty() && n % 2 == 0 {
        None
    } else {
        let (id, objects) = build(&base);
        for object in objects {
            now(store.put(object.ty, object.hash, object.bytes)).unwrap();
        }
        Some(id)
    };
    let result = now(apply(
        &store,
        base_id,
        &FileChanges::Inline(changes.clone()),
    ));
    match (model(&base, &changes), result) {
        (Ok(files), Ok(id)) => {
            let (expected, objects) = build(&files);
            assert_eq!(id, expected, "another id than a build from nothing");
            for object in objects {
                assert!(now(store.has(object.hash)).unwrap(), "an object not stored");
            }
        }
        (Err(expected), Err(DeriveError::Refused(refusal))) => assert_eq!(refusal, expected),
        (expected, result) => panic!("the model gives {expected:?}, apply {result:?}"),
    }
});
