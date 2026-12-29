//! The law against git itself, for what Urd keeps outside its tree: random histories made
//! with git hold submodules, empty directories, files and directories whose modes git wrote
//! otherwise than canonically (`100664`, `100775`, `040000`), and names that are not UTF-8,
//! as files and as whole directories. Each commit is converted to a changeset by
//! `urd-import`, which writes what is kept in the changeset's `extra`, and recorded in a
//! store with its contents: **the git tree id of every changeset is the tree id of its
//! commit**.
//!
//! Git makes every tree with `git mktree`, but for those that hold a directory written
//! `040000`, which it can't make (it writes the number it reads, `40000`): their bytes are
//! written by hand and stored as they are with `git hash-object --literally`.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;
use crate::scratch;

use std::collections::{BTreeMap, BTreeSet};

use common::{EMPTY_TREE, oid, run};
use scratch::{Rng, Scratch};
use urd_derive::{ContentInfo, GitTree, derive, put_content};
use urd_git::commit::Commit;
use urd_git::oid::Oid;
use urd_git::tree::{self, Entry as GitEntry};
use urd_import::changes::Trees;
use urd_import::config::Config;
use urd_import::convert::{self, MODES, OUTSIDE, Parent};
use urd_import::git::GitRepository;
use urd_import::source::{ObjectReader as _, Repository as _};
use urd_store::{MemObjects, ObjectBackend, ObjectBackendExt};
use urd_types::id::ChangesetId;

/// How many histories are drawn.
const SEEDS: u64 = 6;

/// The names paths are made of: Urd holds all but the last two, which are not UTF-8.
const NAMES: [&[u8]; 9] = [
    b"a",
    b"b",
    b"a b",
    "été".as_bytes(),
    b"a.b",
    b"a-b",
    b"d",
    b"caf\xe9",
    b"\xff",
];

/// The modes of files: canonical, and written otherwise.
const FILE_MODES: [&str; 6] = ["100644", "100755", "120000", "100664", "100775", "100600"];

/// A leaf of git's tree.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Leaf {
    /// A blob, with its mode.
    Blob(&'static str, Oid),
    /// A gitlink.
    Link(Oid),
    /// An empty directory.
    Empty,
}

/// The leaves of a commit's tree, by path, and the directories written `040000`.
#[derive(Clone, Debug, Default)]
struct State {
    leaves: BTreeMap<Vec<u8>, Leaf>,
    odd_dirs: BTreeSet<Vec<u8>>,
}

/// What the histories did, over every seed.
#[derive(Default, Debug)]
struct Seen {
    links: usize,
    empty_dirs: usize,
    odd_files: usize,
    odd_dirs: usize,
    not_utf8: usize,
    removed: usize,
    merges: usize,
    outside: usize,
    modes: usize,
}

/// Whether `path` is `above` or below it.
fn at_or_below(path: &[u8], above: &[u8]) -> bool {
    path == above || (path.starts_with(above) && path.get(above.len()) == Some(&b'/'))
}

impl State {
    /// Puts `leaf` at `path`: a leaf at a directory above it, and everything below it, go.
    fn put(&mut self, path: Vec<u8>, leaf: Leaf) {
        let mut at = 0;
        while let Some(slash) = path[at..].iter().position(|&b| b == b'/') {
            self.leaves.remove(&path[..at + slash]);
            at += slash + 1;
        }
        self.leaves.retain(|p, _| !at_or_below(p, &path));
        self.leaves.insert(path, leaf);
    }

    /// The directories of the tree.
    fn dirs(&self) -> BTreeSet<Vec<u8>> {
        let mut dirs = BTreeSet::new();
        for path in self.leaves.keys() {
            for (i, &b) in path.iter().enumerate() {
                if b == b'/' {
                    dirs.insert(path[..i].to_vec());
                }
            }
        }
        dirs
    }
}

/// A directory of git's tree being written.
#[derive(Default)]
struct Dir {
    entries: BTreeMap<Vec<u8>, Node>,
}

enum Node {
    Leaf(Leaf),
    Dir(Dir),
}

impl Dir {
    fn put(&mut self, path: &[u8], leaf: Leaf) {
        match path.iter().position(|&b| b == b'/') {
            None => {
                self.entries.insert(path.to_vec(), Node::Leaf(leaf));
            }
            Some(at) => {
                let node = self
                    .entries
                    .entry(path[..at].to_vec())
                    .or_insert_with(|| Node::Dir(Dir::default()));
                let Node::Dir(dir) = node else {
                    panic!("{} is below a leaf", path.escape_ascii())
                };
                dir.put(&path[at + 1..], leaf);
            }
        }
    }

    /// Writes the directory at `path` with git, and those below it; gives its id.
    fn write(&self, scratch: &Scratch, path: &[u8], odd: &BTreeSet<Vec<u8>>) -> Oid {
        let mut listed: Vec<(&str, &str, Oid, Vec<u8>)> = Vec::new();
        for (name, node) in &self.entries {
            let mut full = path.to_vec();
            if !full.is_empty() {
                full.push(b'/');
            }
            full.extend_from_slice(name);
            listed.push(match node {
                Node::Leaf(Leaf::Blob(mode, id)) => (*mode, "blob", *id, name.clone()),
                Node::Leaf(Leaf::Link(id)) => ("160000", "commit", *id, name.clone()),
                Node::Leaf(Leaf::Empty) => ("40000", "tree", oid(EMPTY_TREE), name.clone()),
                Node::Dir(dir) => {
                    let id = dir.write(scratch, &full, odd);
                    let mode = if odd.contains(&full) {
                        "040000"
                    } else {
                        "40000"
                    };
                    (mode, "tree", id, name.clone())
                }
            });
        }
        if listed.iter().any(|(mode, ..)| *mode == "040000") {
            // `git mktree` writes `40000`: the bytes by hand, in git's order.
            let mut entries: Vec<GitEntry<'_>> = listed
                .iter()
                .map(|(mode, _, id, name)| GitEntry::new(mode.as_bytes(), name, *id).unwrap())
                .collect();
            entries.sort_by(tree::order);
            return scratch.literal_tree(&tree::write(&entries));
        }
        let entries: Vec<(&str, &str, Oid, &[u8])> = listed
            .iter()
            .map(|(mode, kind, id, name)| (*mode, *kind, *id, name.as_slice()))
            .collect();
        scratch.mktree(&entries)
    }
}

/// A commit made with git.
struct Made {
    commit: Oid,
    tree: Oid,
    parents: Vec<usize>,
    state: State,
}

/// Makes a history with git.
struct Maker<'a> {
    scratch: &'a Scratch,
    rng: Rng,
    blobs: Vec<Oid>,
    made: Vec<Made>,
    seen: &'a mut Seen,
}

impl Maker<'_> {
    fn path(&mut self) -> Vec<u8> {
        let depth = 1 + self.rng.below(3);
        let names: Vec<&[u8]> = (0..depth).map(|_| self.rng.pick(&NAMES)).collect();
        names.join(&b'/')
    }

    fn change(&mut self, state: &mut State) {
        for _ in 0..=self.rng.below(4) {
            match self.rng.below(12) {
                0..=3 => {
                    let mode = self.rng.pick(&FILE_MODES);
                    let blob = self.rng.pick(&self.blobs);
                    let path = self.path();
                    self.seen.odd_files +=
                        usize::from(!["100644", "100755", "120000"].contains(&mode));
                    state.put(path, Leaf::Blob(mode, blob));
                }
                4 | 5 => {
                    let commit = self.rng.absent_id();
                    let path = self.path();
                    state.put(path, Leaf::Link(commit));
                    self.seen.links += 1;
                }
                6 => {
                    let path = self.path();
                    state.put(path, Leaf::Empty);
                    self.seen.empty_dirs += 1;
                }
                7 | 8 => {
                    // A leaf removed.
                    let paths: Vec<Vec<u8>> = state.leaves.keys().cloned().collect();
                    if !paths.is_empty() {
                        state.leaves.remove(&paths[self.rng.below(paths.len())]);
                        self.seen.removed += 1;
                    }
                }
                9 => {
                    // A directory removed whole.
                    let dirs: Vec<Vec<u8>> = state.dirs().into_iter().collect();
                    if !dirs.is_empty() {
                        let dir = dirs[self.rng.below(dirs.len())].clone();
                        state.leaves.retain(|p, _| !at_or_below(p, &dir));
                        self.seen.removed += 1;
                    }
                }
                _ => {
                    // A directory written `040000`, or back to `40000`.
                    let dirs: Vec<Vec<u8>> = state.dirs().into_iter().collect();
                    if !dirs.is_empty() {
                        let dir = dirs[self.rng.below(dirs.len())].clone();
                        if !state.odd_dirs.remove(&dir) {
                            state.odd_dirs.insert(dir);
                            self.seen.odd_dirs += 1;
                        }
                    }
                }
            }
        }
        self.seen.not_utf8 += usize::from(
            state
                .leaves
                .keys()
                .any(|path| std::str::from_utf8(path).is_err()),
        );
    }

    fn commit(&mut self, i: usize) {
        let made = self.made.len();
        let mut parents = Vec::new();
        if made > 0 && !self.rng.percent(5) {
            parents.push(made - 1 - self.rng.below(made.min(3)));
            if self.rng.percent(20) {
                let other = self.rng.below(made);
                if !parents.contains(&other) {
                    parents.push(other);
                }
            }
        }
        self.seen.merges += usize::from(parents.len() > 1);
        let mut state = parents
            .first()
            .map_or_else(State::default, |&p| self.made[p].state.clone());
        self.change(&mut state);
        let mut root = Dir::default();
        for (path, leaf) in &state.leaves {
            root.put(path, leaf.clone());
        }
        let tree = root.write(self.scratch, b"", &state.odd_dirs);
        let commits: Vec<Oid> = parents.iter().map(|&p| self.made[p].commit).collect();
        let commit = self.scratch.commit(tree, &commits, &format!("commit {i}"));
        self.made.push(Made {
            commit,
            tree,
            parents,
            state,
        });
    }
}

/// Converts every commit of the history in `scratch`, parents first, records each in a
/// store, and checks the law on each.
async fn check(scratch: &Scratch, made: &[Made], seen: &mut Seen) {
    let repository = GitRepository::open(scratch.repo()).unwrap();
    let mut reader = repository.reader().unwrap();
    let mut blobs = repository.reader().unwrap();
    let mut trees = Trees::new(64 << 10);
    let store = MemObjects::new();
    let mut changesets: Vec<ChangesetId> = Vec::new();
    for one in made {
        let bytes = reader.read(one.commit, u64::MAX).unwrap().unwrap();
        let bytes = bytes.bytes.unwrap();
        let commit = Commit::parse(&bytes).unwrap();
        let parents: Vec<Parent> = one
            .parents
            .iter()
            .map(|&p| Parent {
                changeset: changesets[p],
                tree: made[p].tree,
            })
            .collect();
        let mut contents: Vec<Vec<u8>> = Vec::new();
        let mut nodes = Vec::new();
        let converted = convert::convert(
            &mut reader,
            &mut trees,
            &commit,
            one.commit,
            &parents,
            |blob| {
                let object = blobs.read(blob, u64::MAX)?.unwrap();
                let bytes = object.bytes.unwrap();
                let (id, info) = ContentInfo::of(&bytes);
                contents.push(bytes);
                Ok::<_, urd_import::error::Error>((id, info.size))
            },
            |node| nodes.push(node),
            Config::keep_going(),
        )
        .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(converted.broken, [], "git made no broken tree");
        for bytes in contents {
            put_content(&store, bytes).await.unwrap();
        }
        for node in nodes {
            store.put(node.ty, node.hash, node.bytes).await.unwrap();
        }
        let changeset = converted.changeset;
        seen.outside += usize::from(changeset.extra.contains_key(OUTSIDE));
        seen.modes += usize::from(changeset.extra.contains_key(MODES));
        changesets.push(store.put_object(&changeset).await.unwrap());
    }
    for (one, &changeset) in made.iter().zip(&changesets) {
        let value = derive::<GitTree, _>(&store, changeset).await.unwrap();
        assert_eq!(value.id, Ok(one.tree), "the tree of commit {}", one.commit);
    }
}

#[test]
fn the_git_tree_of_every_imported_changeset_is_the_tree_of_its_commit() {
    let mut seen = Seen::default();
    for seed in 0..SEEDS {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let mut rng = Rng::new(seed);
        let mut bytes = Vec::new();
        for b in 0..5 {
            let len = rng.below(100);
            let mut blob = format!("blob {b} of {seed}\n").into_bytes();
            blob.extend(rng.bytes(len));
            bytes.push(blob);
        }
        let blobs = scratch.blobs(&bytes);
        let mut maker = Maker {
            scratch: &scratch,
            rng,
            blobs,
            made: Vec::new(),
            seen: &mut seen,
        };
        let count = 12 + maker.rng.below(10);
        for i in 0..count {
            maker.commit(i);
        }
        let made = std::mem::take(&mut maker.made);
        run(check(&scratch, &made, &mut seen));
    }
    let counts = [
        seen.links,
        seen.empty_dirs,
        seen.odd_files,
        seen.odd_dirs,
        seen.not_utf8,
        seen.removed,
        seen.merges,
        seen.outside,
        seen.modes,
    ];
    assert!(counts.iter().all(|&n| n > 0), "a case never met: {seen:?}");
}
