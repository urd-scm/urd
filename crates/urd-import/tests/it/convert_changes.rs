//! The changes of a tree against its first parent's, exactly: their order, files that
//! become directories and the reverse, directories removed whole, entries kept outside
//! Urd's tree, modes git wrote otherwise, and what is read to find them.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
use crate::support;

use std::collections::BTreeMap;

use urd_git::oid::{Kind, Oid};
use urd_import::changes::{Blob, Change, ChangesError, Outside, Trees, changes};
use urd_import::config::Config;
use urd_import::memory::MemoryRepository;
use urd_import::source::Repository as _;
use urd_types::changeset::FileKind;
use urd_types::path::RepoPath;

use support::model::{Counting, Model, put_model};

const A: Oid = Oid::from_sha1([0xaa; 20]);
const B: Oid = Oid::from_sha1([0xbb; 20]);
const C: Oid = Oid::from_sha1([0xcc; 20]);
const LINK: Oid = Oid::from_sha1([0x11; 20]);
const OTHER_LINK: Oid = Oid::from_sha1([0x22; 20]);

/// A state of files, entries kept outside and modes.
#[derive(Default)]
struct State(Model);

impl State {
    fn file(mut self, path: &str, kind: FileKind, blob: Oid) -> Self {
        self.0
            .files
            .insert(RepoPath::new(path).unwrap(), (kind, blob));
        self
    }

    fn regular(self, path: &str, blob: Oid) -> Self {
        self.file(path, FileKind::Regular, blob)
    }

    fn outside(mut self, path: &str, mode: &str, id: Oid) -> Self {
        self.0
            .outside
            .insert(path.as_bytes().to_vec(), (mode.to_owned(), id));
        self
    }

    fn mode(mut self, path: &str, mode: &str) -> Self {
        self.0.modes.insert(path.to_owned(), mode.to_owned());
        self
    }
}

/// The changes from `old` to `new`, with what was read.
fn between(old: Option<State>, new: State) -> (Vec<Change>, Vec<(Oid, Option<Kind>)>) {
    let mut memory = MemoryRepository::new();
    let old = old.map(|State(old)| put_model(&mut memory, &old));
    let State(new) = new;
    let new = put_model(&mut memory, &new);
    let mut reader = Counting::new(memory.reader().unwrap());
    let found: Vec<Change> = changes(&mut reader, &mut Trees::none(), old, new, Config::default())
        .collect::<Result<_, _>>()
        .unwrap();
    (found, reader.reads)
}

fn path(path: &str) -> RepoPath {
    RepoPath::new(path).unwrap()
}

fn blob(id: Oid, kind: FileKind) -> Blob {
    Blob { id, kind }
}

fn added(p: &str, id: Oid) -> Change {
    Change::File {
        path: path(p),
        old: None,
        new: Some(blob(id, FileKind::Regular)),
    }
}

fn removed(p: &str, id: Oid) -> Change {
    Change::File {
        path: path(p),
        old: Some(blob(id, FileKind::Regular)),
        new: None,
    }
}

fn kept(p: &str, mode: &str, id: Oid) -> Change {
    Change::Outside {
        path: p.as_bytes().to_vec(),
        now: Some(Outside {
            mode: mode.to_owned(),
            id,
        }),
    }
}

fn unkept(p: &str) -> Change {
    Change::Outside {
        path: p.as_bytes().to_vec(),
        now: None,
    }
}

fn moded(p: &str, mode: Option<&str>) -> Change {
    Change::Mode {
        path: path(p),
        now: mode.map(ToOwned::to_owned),
    }
}

#[test]
fn paths_come_in_urds_order_not_gits() {
    // Git sorts `a b`, `a-b` and `a.b` before the directory `a`; Urd sorts everything in
    // `a/` first.
    let new = State::default()
        .regular("a b", A)
        .regular("a-b", A)
        .regular("a.b", A)
        .regular("a/x", A)
        .regular("a/x.y", A)
        .regular("a/x/z", B)
        .outside("a/m", "160000", LINK);
    // `a/x` is both a file and a directory: keep the directory.
    let mut new = new;
    new.0.files.remove(&path("a/x"));
    let (found, _) = between(None, new);
    assert_eq!(
        found,
        [
            kept("a/m", "160000", LINK),
            Change::File {
                path: path("a/x/z"),
                old: None,
                new: Some(blob(B, FileKind::Regular))
            },
            added("a/x.y", A),
            added("a b", A),
            added("a-b", A),
            added("a.b", A),
        ]
    );
}

#[test]
fn an_unchanged_tree_reads_nothing() {
    let state = || State::default().regular("a/b/c", A).regular("d", B);
    let mut memory = MemoryRepository::new();
    let id = put_model(&mut memory, &state().0);
    let mut reader = Counting::new(memory.reader().unwrap());
    let found: Vec<Change> = changes(
        &mut reader,
        &mut Trees::none(),
        Some(id),
        id,
        Config::default(),
    )
    .collect::<Result<_, _>>()
    .unwrap();
    assert_eq!(found, []);
    assert_eq!(reader.reads, []);
}

#[test]
fn a_file_that_becomes_a_directory_is_removed_then_its_files_added() {
    let old = State::default().regular("a", A).regular("b", B);
    let new = State::default()
        .regular("a/x", A)
        .regular("a/y", C)
        .regular("b", B);
    let (found, _) = between(Some(old), new);
    assert_eq!(found, [removed("a", A), added("a/x", A), added("a/y", C)]);
}

#[test]
fn a_directory_that_becomes_a_file_is_the_file_and_what_it_kept_outside_removed() {
    let old = State::default()
        .regular("a/x", A)
        .regular("a/y", B)
        .outside("a/m", "160000", LINK)
        .mode("a/y", "100664")
        .mode("a", "040000");
    let new = State::default().regular("a", C);
    let (found, _) = between(Some(old), new);
    assert_eq!(
        found,
        [
            added("a", C),
            moded("a", None),
            unkept("a/m"),
            moded("a/y", None),
        ]
    );
}

#[test]
fn a_directory_removed_is_each_of_its_files_removed() {
    let old = State::default()
        .regular("d/x", A)
        .regular("d/e/y", B)
        .regular("d/e/f/z", C)
        .outside("d/e/m", "160000", LINK)
        .regular("k", A);
    let new = State::default().regular("k", A);
    let (found, _) = between(Some(old), new);
    assert_eq!(
        found,
        [
            removed("d/e/f/z", C),
            unkept("d/e/m"),
            removed("d/e/y", B),
            removed("d/x", A),
        ]
    );
}

#[test]
fn a_submodule_added_moved_and_removed() {
    let start = || State::default().regular("f", A);
    let (found, _) = between(Some(start()), start().outside("lib/m", "160000", LINK));
    assert_eq!(found, [kept("lib/m", "160000", LINK)]);
    let (found, _) = between(
        Some(start().outside("lib/m", "160000", LINK)),
        start().outside("vendor/m", "160000", LINK),
    );
    assert_eq!(found, [unkept("lib/m"), kept("vendor/m", "160000", LINK)]);
    let (found, _) = between(
        Some(start().outside("lib/m", "160000", LINK)),
        start().outside("lib/m", "160000", OTHER_LINK),
    );
    assert_eq!(found, [kept("lib/m", "160000", OTHER_LINK)]);
    let (found, _) = between(Some(start().outside("lib/m", "160000", LINK)), start());
    assert_eq!(found, [unkept("lib/m")]);
}

#[test]
fn a_file_replaced_by_a_submodule_and_back() {
    let (found, _) = between(
        Some(State::default().regular("m", A)),
        State::default().outside("m", "160000", LINK),
    );
    assert_eq!(found, [removed("m", A), kept("m", "160000", LINK)]);
    let (found, _) = between(
        Some(State::default().outside("m", "160000", LINK)),
        State::default().regular("m", A),
    );
    assert_eq!(found, [added("m", A), unkept("m")]);
}

#[test]
fn a_kind_changed_is_a_change_of_the_file_and_a_mode_written_otherwise_is_not() {
    let old = State::default().regular("f", A).regular("g", A);
    let new = State::default()
        .file("f", FileKind::Executable, A)
        .regular("g", A)
        .mode("g", "100664");
    let (found, _) = between(Some(old), new);
    assert_eq!(
        found,
        [
            Change::File {
                path: path("f"),
                old: Some(blob(A, FileKind::Regular)),
                new: Some(blob(A, FileKind::Executable))
            },
            moded("g", Some("100664")),
        ]
    );
}

#[test]
fn a_directory_whose_mode_alone_changes_is_not_read() {
    let old = State::default().regular("d/e/f", A);
    let new = State::default().regular("d/e/f", A).mode("d", "040000");
    let (found, reads) = between(Some(old), new);
    assert_eq!(found, [moded("d", Some("040000"))]);
    // The two roots, and nothing below.
    assert_eq!(reads.len(), 2, "{reads:?}");
}

#[test]
fn an_empty_directory_is_kept_outside_until_it_holds_a_file() {
    let empty = urd_git::oid::oid(Kind::Tree, b"").unwrap();
    let old = State::default().outside("e", "40000", empty);
    let new = State::default().regular("e/f", A);
    let (found, _) = between(Some(old), new);
    assert_eq!(found, [unkept("e"), added("e/f", A)]);
}

#[test]
fn a_directory_holding_only_a_submodule_is_not_in_urds_tree() {
    let (found, _) = between(
        Some(State::default().regular("d/f", A)),
        State::default().outside("d/m", "160000", LINK),
    );
    assert_eq!(found, [removed("d/f", A), kept("d/m", "160000", LINK)]);
}

#[test]
fn a_tree_that_is_not_there_or_is_not_a_tree_fails() {
    let mut memory = MemoryRepository::new();
    let blob = memory.insert(Kind::Blob, b"x".to_vec()).unwrap();
    let mut reader = memory.reader().unwrap();
    let missing = Oid::from_sha1([9; 20]);
    let mut trees = Trees::none();
    let mut walk = changes(&mut reader, &mut trees, None, missing, Config::default());
    assert!(matches!(
        walk.next(),
        Some(Err(ChangesError::Missing { id, path })) if id == missing && path.is_empty()
    ));
    assert!(walk.next().is_none(), "the walk ends at its first error");
    let mut trees = Trees::none();
    let mut walk = changes(&mut reader, &mut trees, None, blob, Config::default());
    assert!(matches!(
        walk.next(),
        Some(Err(ChangesError::NotATree {
            kind: Kind::Blob,
            ..
        }))
    ));
}

#[test]
fn every_change_of_a_long_history_is_in_order() {
    // Many states drawn at random, each against the one before: each kind of change in
    // Urd's order of paths, each path once.
    let mut rng = support::Rng::new(7);
    let names = ["a", "a.b", "a-b", "b", "c d"];
    let mut previous: Option<Model> = None;
    for _ in 0..200 {
        let mut model = Model::default();
        let mut leaves: BTreeMap<String, u8> = BTreeMap::new();
        for _ in 0..rng.below(12) {
            let depth = 1 + rng.below(3);
            let path: Vec<&str> = (0..depth).map(|_| rng.pick(&names)).collect();
            let path = path.join("/");
            leaves.retain(|p, _| {
                !p.starts_with(&format!("{path}/")) && !path.starts_with(&format!("{p}/"))
            });
            leaves.insert(path, u8::try_from(rng.below(4)).unwrap());
        }
        for (path, what) in leaves {
            match what {
                0 => {
                    model
                        .outside
                        .insert(path.into_bytes(), ("160000".to_owned(), LINK));
                }
                1 => {
                    model.modes.insert(path.clone(), "100664".to_owned());
                    model
                        .files
                        .insert(RepoPath::new(path).unwrap(), (FileKind::Regular, A));
                }
                _ => {
                    model
                        .files
                        .insert(RepoPath::new(path).unwrap(), (FileKind::Regular, B));
                }
            }
        }
        let mut memory = MemoryRepository::new();
        let old = previous.as_ref().map(|old| put_model(&mut memory, old));
        let new = put_model(&mut memory, &model);
        let mut reader = memory.reader().unwrap();
        let found: Vec<Change> =
            changes(&mut reader, &mut Trees::none(), old, new, Config::default())
                .collect::<Result<_, _>>()
                .unwrap();
        let key = |path: &[u8]| -> Vec<u8> {
            path.iter()
                .map(|&b| if b == b'/' { 0 } else { b })
                .collect()
        };
        let mut file_paths = Vec::new();
        let mut outside_paths = Vec::new();
        let mut mode_paths = Vec::new();
        for change in found {
            match change {
                Change::File { path, .. } => file_paths.push(key(path.as_str().as_bytes())),
                Change::Outside { path, .. } => outside_paths.push(key(&path)),
                Change::Mode { path, .. } => mode_paths.push(key(path.as_str().as_bytes())),
                Change::Broken(broken) => panic!("{broken}"),
            }
        }
        for list in [file_paths, outside_paths, mode_paths] {
            assert!(list.windows(2).all(|pair| pair[0] < pair[1]), "{list:?}");
        }
        previous = Some(model);
    }
}
