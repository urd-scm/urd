//! The law, by property: whatever the history, the tree derived for a changeset is the tree
//! a build from nothing gives for its files, and a walk of it gives exactly those files.
//! Names come from a small alphabet, so that paths collide, files become directories and
//! back; some histories have a directory near the size where it is cut into shards; some
//! merge histories whose trees are unrelated.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::BTreeSet;

use common::{Changes, Files, History, file, model, path, put, run, tree_id, walk, writes};
use proptest::collection::vec;
use proptest::prelude::*;
use urd_derive::{DeriveError, RootTree, apply, derive, derived};
use urd_store::MemObjects;
use urd_types::changeset::{FileChange, FileChanges};
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;

/// The names of paths: `a-` sorts before `a/…` by its text, after it by components.
const NAMES: [&str; 4] = ["a", "b", "a-", "c.d"];

/// Every path of one to three names.
fn pool() -> Vec<RepoPath> {
    let mut paths = Vec::new();
    let mut level: Vec<String> = vec![String::new()];
    for _ in 0..3 {
        let mut next = Vec::new();
        for prefix in &level {
            for name in NAMES {
                let text = if prefix.is_empty() {
                    name.to_owned()
                } else {
                    format!("{prefix}/{name}")
                };
                paths.push(path(&text));
                next.push(text);
            }
        }
        level = next;
    }
    paths
}

/// The size of the directory `big`, when there is one: about where it is cut into shards.
const BIG: u64 = 1_400;

fn big_path(i: u64) -> RepoPath {
    path(&format!("big/f{i:05}"))
}

/// What a step does, before it is made valid.
#[derive(Clone, Debug)]
enum Op {
    /// A file at a path of the pool.
    Put { at: usize, n: u64 },
    /// A deletion of one of the files there are.
    Delete { at: usize },
    /// A deletion at a path of the pool, a file or not.
    DeleteAnywhere { at: usize },
    /// Every file of one of the directories there are deleted.
    Empty { at: usize },
    /// One of the files there are deleted, and files written below its path.
    FileToDir { at: usize, name: usize, n: u64 },
    /// One of the files there are written again, the same.
    Same { at: usize },
    /// A file at one of the directories there are.
    DirToFile { at: usize, n: u64 },
    /// A run of files of `big` written or deleted.
    Big {
        start: u64,
        count: u64,
        delete: bool,
    },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (any::<usize>(), 0..50_u64).prop_map(|(at, n)| Op::Put { at, n }),
        3 => any::<usize>().prop_map(|at| Op::Delete { at }),
        1 => any::<usize>().prop_map(|at| Op::DeleteAnywhere { at }),
        1 => any::<usize>().prop_map(|at| Op::Empty { at }),
        1 => (any::<usize>(), 0..NAMES.len(), 0..50_u64)
            .prop_map(|(at, name, n)| Op::FileToDir { at, name, n }),
        1 => any::<usize>().prop_map(|at| Op::Same { at }),
        1 => (any::<usize>(), 0..50_u64).prop_map(|(at, n)| Op::DirToFile { at, n }),
        1 => (0..BIG + 100, 1..40_u64, any::<bool>())
            .prop_map(|(start, count, delete)| Op::Big { start, count, delete }),
    ]
}

/// The directories of `files`.
fn directories(files: &Files) -> Vec<RepoPath> {
    let all: BTreeSet<RepoPath> = files.keys().flat_map(common::ancestors).collect();
    all.into_iter().collect()
}

/// The candidates that `ops` give on `files`, in no order, some invalid.
fn candidates(files: &Files, ops: &[Op]) -> Vec<(RepoPath, FileChange)> {
    let pool = pool();
    let existing: Vec<&RepoPath> = files.keys().collect();
    let dirs = directories(files);
    let pick = |at: usize| (!existing.is_empty()).then(|| existing[at % existing.len()].clone());
    let mut out = Vec::new();
    for op in ops {
        match *op {
            Op::Put { at, n } => out.push((pool[at % pool.len()].clone(), put(file(n)))),
            Op::Delete { at } => out.extend(pick(at).map(|path| (path, FileChange::Delete))),
            Op::DeleteAnywhere { at } => {
                out.push((pool[at % pool.len()].clone(), FileChange::Delete));
            }
            Op::Empty { at } => {
                if !dirs.is_empty() {
                    let dir = &dirs[at % dirs.len()];
                    for path in files.keys().filter(|path| dir.is_ancestor_of(path)) {
                        out.push((path.clone(), FileChange::Delete));
                    }
                }
            }
            Op::FileToDir { at, name, n } => {
                if let Some(old) = pick(at) {
                    let below = path(&format!("{old}/{}", NAMES[name]));
                    out.push((old, FileChange::Delete));
                    out.push((below, put(file(n))));
                }
            }
            Op::Same { at } => {
                if let Some(path) = pick(at) {
                    let same = files[&path];
                    out.push((path, put(same)));
                }
            }
            Op::DirToFile { at, n } => {
                if !dirs.is_empty() {
                    out.push((dirs[at % dirs.len()].clone(), put(file(n))));
                }
            }
            Op::Big {
                start,
                count,
                delete,
            } => {
                for i in start..start + count {
                    let change = if delete {
                        FileChange::Delete
                    } else {
                        put(file(i + 7))
                    };
                    out.push((big_path(i), change));
                }
            }
        }
    }
    out
}

/// The valid changes among `candidates` on `files`: the first of each path, in order, each
/// kept if the model accepts it after the ones kept before it.
fn valid(files: &Files, candidates: Vec<(RepoPath, FileChange)>) -> Changes {
    let mut sorted = Changes::new();
    for (path, change) in candidates {
        sorted.entry(path).or_insert(change);
    }
    let mut kept = Changes::new();
    for (path, change) in sorted {
        if fits(files, &kept, &path, &change) {
            kept.insert(path, change);
        }
    }
    kept
}

/// Whether the model accepts `change` at `path` after `kept`, which it accepts and which all
/// come before `path`. Whether it does depends only on the last of them and on those at the
/// ancestors of `path`: the model is asked on those alone, which costs much less than on all
/// of them when there are many.
fn fits(files: &Files, kept: &Changes, path: &RepoPath, change: &FileChange) -> bool {
    let mut some: Changes = common::ancestors(path)
        .into_iter()
        .filter_map(|ancestor| kept.get(&ancestor).map(|change| (ancestor, change.clone())))
        .collect();
    if let Some((last, change)) = kept.last_key_value() {
        some.insert(last.clone(), change.clone());
    }
    some.insert(path.clone(), change.clone());
    model(files, &some).is_ok()
}

/// The files written by `(at, n)` pairs on nothing, those that the model accepts, and the
/// directory `big` of `BIG` files and `extra` more if there is one.
fn first_files(pairs: &[(usize, u64)], big: Option<u64>) -> Files {
    let pool = pool();
    let candidates: Vec<(RepoPath, FileChange)> = pairs
        .iter()
        .map(|&(at, n)| (pool[at % pool.len()].clone(), put(file(n))))
        .collect();
    let mut files = model(&Files::new(), &valid(&Files::new(), candidates)).unwrap();
    // No name of the pool is `big`: its files are valid with any others.
    if let Some(extra) = big {
        files.extend((0..BIG + extra).map(|i| (big_path(i), file(i))));
    }
    files
}

/// How a step meets the rest of history.
#[derive(Clone, Debug)]
enum Merge {
    /// A changeset with one parent.
    None,
    /// A merge with a changeset without parents, of these files.
    Unrelated(Vec<(usize, u64)>),
    /// A merge with a branch off a changeset this many steps back, which makes these
    /// changes.
    Branch(usize, Vec<Op>),
}

fn merge() -> impl Strategy<Value = Merge> {
    prop_oneof![
        4 => Just(Merge::None),
        1 => vec((any::<usize>(), 0..50_u64), 0..8).prop_map(Merge::Unrelated),
        1 => (0..4_usize, vec(op(), 0..6)).prop_map(|(back, ops)| Merge::Branch(back, ops)),
    ]
}

#[derive(Clone, Debug)]
struct Story {
    first: Vec<(usize, u64)>,
    big: Option<u64>,
    steps: Vec<(Vec<Op>, Merge)>,
    /// Whether the last changeset is derived first, which derives every other on the way.
    last_first: bool,
}

fn story() -> impl Strategy<Value = Story> {
    (
        vec((any::<usize>(), 0..50_u64), 0..24),
        prop::option::weighted(0.25, 0..100_u64),
        vec((vec(op(), 0..12), merge()), 1..7),
        any::<bool>(),
    )
        .prop_map(|(first, big, steps, last_first)| Story {
            first,
            big,
            steps,
            last_first,
        })
}

/// Makes the history of `story`: every changeset, with its files.
async fn make(story: &Story) -> (MemObjects, Vec<(ChangesetId, Files)>) {
    let mut history = History::new(MemObjects::new());
    let first = first_files(&story.first, story.big);
    let id = history.commit(&[], &writes(&first)).await;
    let mut main = vec![(id, first)];
    let mut others = Vec::new();
    for (ops, merge) in &story.steps {
        let (parent, files) = main.last().unwrap().clone();
        let changes = valid(&files, candidates(&files, ops));
        let after = model(&files, &changes).unwrap();
        let mut parents = vec![parent];
        match merge {
            Merge::None => {}
            Merge::Unrelated(pairs) => {
                let side = first_files(pairs, None);
                let id = history.commit(&[], &writes(&side)).await;
                parents.push(id);
                others.push((id, side));
            }
            Merge::Branch(back, ops) => {
                let (base, base_files) = main[main.len() - 1 - back % main.len()].clone();
                let changes = valid(&base_files, candidates(&base_files, ops));
                let branch_files = model(&base_files, &changes).unwrap();
                let id = history.commit(&[base], &changes).await;
                if id != parent {
                    parents.push(id);
                }
                others.push((id, branch_files));
            }
        }
        let id = history.commit(&parents, &changes).await;
        main.push((id, after));
    }
    main.extend(others);
    (history.store, main)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn the_derived_tree_is_the_tree_built_from_nothing(story in story()) {
        run(async {
            let (store, made) = make(&story).await;
            let main_count = story.steps.len() + 1;
            if story.last_first {
                let (last, _) = &made[main_count - 1];
                derive::<RootTree, _>(&store, *last).await.unwrap();
            }
            for (i, (id, files)) in made.iter().enumerate() {
                let RootTree(tree) = if story.last_first || i >= main_count {
                    // Derived on the way to the last one.
                    derived::<RootTree, _>(&store, *id).await.unwrap().unwrap()
                } else {
                    derive::<RootTree, _>(&store, *id).await.unwrap()
                };
                prop_assert_eq!(tree, tree_id(files));
                prop_assert_eq!(&walk(&store, tree).await, files);
            }
            Ok(())
        })?;
    }

    #[test]
    fn a_refusal_is_the_models(
        first in vec((any::<usize>(), 0..50_u64), 0..24),
        raw in vec((any::<usize>(), prop::option::of(0..50_u64)), 0..10),
        ops in vec(op(), 0..8),
    ) {
        let base = first_files(&first, None);
        let pool = pool();
        let mut changes = Changes::new();
        for (path, change) in candidates(&base, &ops) {
            changes.insert(path, change);
        }
        for (at, n) in raw {
            let change = n.map_or(FileChange::Delete, |n| put(file(n)));
            changes.insert(pool[at % pool.len()].clone(), change);
        }
        run(async {
            let store = MemObjects::new();
            let (base_id, objects) = common::build(&base);
            common::put_all(&store, objects).await;
            let result = apply(&store, Some(base_id), &FileChanges::Inline(changes.clone())).await;
            match (model(&base, &changes), result) {
                (Ok(files), Ok(id)) => {
                    prop_assert_eq!(id, tree_id(&files));
                    prop_assert_eq!(&walk(&store, id).await, &files);
                }
                (Err(expected), Err(DeriveError::Refused(refusal))) => {
                    prop_assert_eq!(refusal, expected);
                }
                (expected, result) => {
                    prop_assert!(false, "the model gives {expected:?}, the derivation {result:?}");
                }
            }
            Ok(())
        })?;
    }
}
