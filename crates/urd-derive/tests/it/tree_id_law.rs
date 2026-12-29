//! The law against git itself, on a real disk: for random histories of files made with git
//! (merges, executable files, links, files that become directories and the reverse,
//! directories removed whole, names with spaces and letters beyond ASCII, names that git
//! sorts around a directory otherwise than bytewise, empty files, deep paths, a directory
//! large enough that Urd cuts it into shards), each commit's files are also recorded as a
//! changeset of Urd in a store, against its first parent's: **the git tree id of every
//! changeset is the tree id of its commit**, as `git rev-parse <commit>^{tree}` gives it.
//!
//! Git's index, `write-tree` and `commit-tree` make every tree and commit. The histories are
//! drawn from fixed seeds: the same on every run and every system.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;
use crate::scratch;

use std::collections::BTreeMap;
use std::fmt::Write as _;

use common::{Changes, History, ancestors, path, run};
use scratch::{Rng, Scratch};
use urd_derive::{GitTree, derive, derived};
use urd_git::oid::Oid;
use urd_store::MemObjects;
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::ChangesetId;

/// How many histories are drawn.
const SEEDS: u64 = 6;

/// The names paths are made of: spaces, letters beyond ASCII, and names that sort around a
/// directory `a` otherwise in git than bytewise (`a-b` and `a.b` before `a/` in git, after
/// `a` bytewise).
const NAMES: [&str; 10] = [
    "a", "b", "a b", "été", "日本", "a.b", "a-b", "z", "sub", "d",
];

/// The modes of files.
const MODES: [&str; 3] = ["100644", "100755", "120000"];

/// A deep path.
const DEEP: &str = "d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/u/v/w/x/y/z/deep";

/// What the histories did, counted over every seed, so that the test can't stop covering
/// any of it.
#[derive(Default, Debug)]
struct Seen {
    merges: usize,
    roots: usize,
    executables: usize,
    links: usize,
    empty_files: usize,
    file_to_dir: usize,
    dir_to_file: usize,
    dirs_removed: usize,
    deep: usize,
    sharded: usize,
}

/// The files of a commit: path, then mode and blob, by its place.
type State = BTreeMap<String, (&'static str, usize)>;

/// A commit made, and the changeset it became.
struct Made {
    commit: Oid,
    changeset: ChangesetId,
    state: State,
}

/// Makes a history with git, and the same as changesets.
struct Maker<'a> {
    scratch: &'a Scratch,
    rng: Rng,
    /// The blobs: their git ids, and the change that writes each as a file of each kind.
    blobs: Vec<(Oid, [FileChange; 3])>,
    empty: usize,
    history: History<MemObjects>,
    made: Vec<Made>,
    seen: &'a mut Seen,
}

/// The kind of a file of mode `mode`.
fn kind(mode: &str) -> usize {
    MODES.iter().position(|m| *m == mode).unwrap()
}

impl Maker<'_> {
    /// A random path of one to three names, or a deep one.
    fn path(&mut self) -> String {
        if self.rng.percent(5) {
            self.seen.deep += 1;
            return DEEP.to_owned();
        }
        let depth = 1 + self.rng.below(3);
        (0..depth)
            .map(|_| self.rng.pick(&NAMES))
            .collect::<Vec<_>>()
            .join("/")
    }

    /// Puts a file at `path` in `state`, as git's index takes it: a file at a directory
    /// above it, and everything below it, go. Says whether a file became a directory, and
    /// a directory a file.
    fn put(state: &mut State, path: &str, mode: &'static str, blob: usize) -> (bool, bool) {
        let mut file_to_dir = false;
        let mut at = 0;
        while let Some(slash) = path[at..].find('/') {
            file_to_dir |= state.remove(&path[..at + slash]).is_some();
            at += slash + 1;
        }
        let below = format!("{path}/");
        let before = state.len();
        state.retain(|p, _| !p.starts_with(&below));
        let dir_to_file = state.len() != before;
        state.insert(path.to_owned(), (mode, blob));
        (file_to_dir, dir_to_file)
    }

    /// Changes `state` at random, a few times.
    fn change(&mut self, state: &mut State) {
        for _ in 0..=self.rng.below(4) {
            match self.rng.below(10) {
                0..=5 => {
                    let path = self.path();
                    let mode = self.rng.pick(&MODES);
                    let blob = if self.rng.percent(15) {
                        self.empty
                    } else {
                        self.rng.below(self.blobs.len())
                    };
                    let (file_to_dir, dir_to_file) = Self::put(state, &path, mode, blob);
                    self.seen.file_to_dir += usize::from(file_to_dir);
                    self.seen.dir_to_file += usize::from(dir_to_file);
                    self.seen.executables += usize::from(mode == "100755");
                    self.seen.links += usize::from(mode == "120000");
                    self.seen.empty_files += usize::from(blob == self.empty);
                }
                6 => {
                    // A file removed.
                    let paths: Vec<String> = state.keys().cloned().collect();
                    if !paths.is_empty() {
                        state.remove(&paths[self.rng.below(paths.len())]);
                    }
                }
                7 => {
                    // A directory removed whole.
                    let dirs: Vec<String> = state
                        .keys()
                        .filter_map(|p| p.split_once('/').map(|(dir, _)| dir.to_owned()))
                        .collect();
                    if !dirs.is_empty() {
                        let dir = format!("{}/", dirs[self.rng.below(dirs.len())]);
                        state.retain(|p, _| !p.starts_with(&dir));
                        self.seen.dirs_removed += 1;
                    }
                }
                8 => {
                    // A file that becomes a directory.
                    let files: Vec<String> = state.keys().cloned().collect();
                    if !files.is_empty() {
                        let file = &files[self.rng.below(files.len())];
                        let path = format!("{file}/{}", self.rng.pick(&NAMES));
                        let blob = self.rng.below(self.blobs.len());
                        let (file_to_dir, _) = Self::put(state, &path, "100644", blob);
                        self.seen.file_to_dir += usize::from(file_to_dir);
                    }
                }
                _ => {
                    // A directory that becomes a file.
                    let dirs: Vec<String> = state
                        .keys()
                        .filter_map(|p| p.rsplit_once('/').map(|(dir, _)| dir.to_owned()))
                        .collect();
                    if !dirs.is_empty() {
                        let dir = dirs[self.rng.below(dirs.len())].clone();
                        let blob = self.rng.below(self.blobs.len());
                        let (_, dir_to_file) = Self::put(state, &dir, "100755", blob);
                        self.seen.dir_to_file += usize::from(dir_to_file);
                    }
                }
            }
        }
    }

    /// The file changes from `old` to `new`, as a changeset says them: each file written or
    /// changed, and each file gone, unless a file written at a directory above it takes it
    /// away.
    fn changes(&self, old: &State, new: &State) -> Changes {
        let mut changes = Changes::new();
        for (text, &(mode, blob)) in new {
            if old.get(text) != Some(&(mode, blob)) {
                changes.insert(path(text), self.blobs[blob].1[kind(mode)].clone());
            }
        }
        for text in old.keys() {
            let gone = path(text);
            let taken = ancestors(&gone)
                .iter()
                .any(|above| new.contains_key(above.as_str()));
            if !new.contains_key(text) && !taken {
                changes.insert(gone, FileChange::Delete);
            }
        }
        changes
    }

    /// Git's tree of `state`, made by git from an index.
    fn write_tree(&self, state: &State) -> Oid {
        let mut lines = String::new();
        for (path, (mode, blob)) in state {
            writeln!(lines, "{mode} {}\t{path}", self.blobs[*blob].0).unwrap();
        }
        self.scratch.index_info_tree(lines.as_bytes())
    }

    /// Makes the next commit, and its changeset.
    async fn commit(&mut self, i: usize) {
        let made = self.made.len();
        let mut parents: Vec<usize> = Vec::new();
        if made > 0 && !self.rng.percent(8) {
            parents.push(made - 1 - self.rng.below(made.min(3)));
            if self.rng.percent(25) {
                // A merge, now and then an octopus.
                for _ in 0..if self.rng.percent(20) { 2 } else { 1 } {
                    let other = self.rng.below(made);
                    if !parents.contains(&other) {
                        parents.push(other);
                    }
                }
            }
        }
        self.seen.merges += usize::from(parents.len() > 1);
        self.seen.roots += usize::from(parents.is_empty());
        let old = parents
            .first()
            .map_or_else(State::new, |&p| self.made[p].state.clone());
        let mut state = old.clone();
        if i == 3 || self.rng.percent(2) {
            // A directory of many files: Urd cuts it into shards.
            for f in 0..1_500 {
                let blob = self.rng.below(self.blobs.len());
                Self::put(&mut state, &format!("many/file {f:04}"), "100644", blob);
            }
            self.seen.sharded += 1;
        } else {
            self.change(&mut state);
        }
        let tree = self.write_tree(&state);
        let commits: Vec<Oid> = parents.iter().map(|&p| self.made[p].commit).collect();
        let commit = self.scratch.commit(tree, &commits, &format!("commit {i}"));

        let changes = self.changes(&old, &state);
        let ids: Vec<ChangesetId> = parents.iter().map(|&p| self.made[p].changeset).collect();
        let changeset = self.history.commit(&ids, &changes).await;
        self.made.push(Made {
            commit,
            changeset,
            state,
        });
    }
}

/// Makes the history of `seed`, and checks the law on every changeset.
async fn check(scratch: &Scratch, seed: u64, tally: &mut Seen) {
    let mut rng = Rng::new(seed);
    let mut bytes = vec![Vec::new()];
    for b in 0..6 {
        let len = rng.below(200);
        let mut blob = format!("blob {b} of {seed}\n").into_bytes();
        blob.extend(rng.bytes(len));
        bytes.push(blob);
    }
    let ids = scratch.blobs(&bytes);
    let store = MemObjects::new();
    let mut blobs = Vec::new();
    for (blob, id) in bytes.iter().zip(&ids) {
        let mut changes = Vec::new();
        for kind in [FileKind::Regular, FileKind::Executable, FileKind::Symlink] {
            let (change, git) = common::stored(&store, blob, kind).await;
            assert_eq!(git, *id, "the git id of an info is git's");
            changes.push(change);
        }
        blobs.push((*id, changes.try_into().unwrap()));
    }
    let mut maker = Maker {
        scratch,
        rng,
        blobs,
        empty: 0,
        history: History::new(store.clone()),
        made: Vec::new(),
        seen: tally,
    };
    let count = 15 + maker.rng.below(15);
    for i in 0..count {
        maker.commit(i).await;
    }
    let commits: Vec<Oid> = maker.made.iter().map(|made| made.commit).collect();
    let trees = scratch.trees_of(&commits);

    // Every other seed derives the last changeset first, with its ancestors on the way;
    // the others derive each changeset in the order it was made.
    if seed.is_multiple_of(2) {
        derive::<GitTree, _>(&store, maker.made.last().unwrap().changeset)
            .await
            .unwrap();
    }
    for (made, tree) in maker.made.iter().zip(&trees) {
        let value = derive::<GitTree, _>(&store, made.changeset).await.unwrap();
        assert_eq!(value.id, Ok(*tree), "the tree of commit {}", made.commit);
        assert_eq!(
            derived::<GitTree, _>(&store, made.changeset).await.unwrap(),
            Some(value)
        );
    }
}

#[test]
fn the_git_tree_of_every_changeset_is_the_tree_of_its_commit() {
    let mut seen = Seen::default();
    for seed in 0..SEEDS {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        run(check(&scratch, seed, &mut seen));
    }
    // Every case happened at least once.
    let counts = [
        seen.merges,
        seen.roots,
        seen.executables,
        seen.links,
        seen.empty_files,
        seen.file_to_dir,
        seen.dir_to_file,
        seen.dirs_removed,
        seen.deep,
        seen.sharded,
    ];
    assert!(counts.iter().all(|&n| n > 0), "a case never met: {seen:?}");
}
