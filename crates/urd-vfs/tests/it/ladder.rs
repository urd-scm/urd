//! A move's merges settle conflicts by the ladder of `urd-text`: the rules of the
//! attributes file of the tree moved to, the client's commands, the syntax-tree merge and
//! the resolutions kept; it reports each file settled and by what, names the files to make
//! again by a command, and learns from a file committed after a move left it with
//! conflicts.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use crate::support;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use support::{BaseItem, MemVfs, Place, build_base, remove_tree, runtime, scratch_dir};
use urd_env::RealEnv;
use urd_text::{Command, Commands, Known, Learned, Settled, Sides, Step};
use urd_types::path::RepoPath;
use urd_vfs::{
    ConflictKind, Errno, MemSource, Merging, MoveLabels, OpenFlags, Options, ROOT, Refused,
    Regenerate, RequestFs, ResolutionStore, Resolutions, Resolved,
};

fn file(data: &str) -> BaseItem {
    BaseItem::File {
        exec: false,
        data: data.as_bytes().to_vec(),
    }
}

fn items(list: &[(&str, &str)]) -> Vec<(String, BaseItem)> {
    list.iter()
        .map(|(path, data)| ((*path).to_owned(), file(data)))
        .collect()
}

fn path(text: &str) -> RepoPath {
    RepoPath::new(text).unwrap()
}

async fn walk(vfs: &MemVfs, path: &str) -> Result<u64, Errno> {
    let mut ino = ROOT;
    for name in path.split('/') {
        ino = vfs.lookup(ino, name.as_bytes()).await?.attr.ino;
    }
    Ok(ino)
}

async fn read(vfs: &MemVfs, path: &str) -> String {
    let ino = walk(vfs, path).await.unwrap();
    let opened = vfs.open(ino, OpenFlags::read_only()).await.unwrap();
    let mut data = Vec::new();
    loop {
        let piece = vfs
            .read(ino, opened.fh, data.len() as u64, 1 << 16)
            .await
            .unwrap();
        if piece.is_empty() {
            break;
        }
        data.extend(piece);
    }
    vfs.release(ino, opened.fh).await.unwrap();
    String::from_utf8(data).unwrap()
}

async fn rewrite(vfs: &MemVfs, path: &str, data: &str) {
    let ino = walk(vfs, path).await.unwrap();
    let flags = OpenFlags {
        truncate: true,
        ..OpenFlags::read_write()
    };
    let opened = vfs.open(ino, flags).await.unwrap();
    vfs.write(ino, opened.fh, 0, data.as_bytes()).await.unwrap();
    vfs.release(ino, opened.fh).await.unwrap();
}

fn settled(step: Step, hunks: usize) -> Settled {
    Settled { step, hunks }
}

/// Commands in memory: every program is allowed but `deny`; a formatter turns each tab
/// into four spaces.
#[derive(Default)]
struct Tabs {
    formatted: Mutex<usize>,
}

impl Commands for Tabs {
    fn allows(&self, command: &Command) -> bool {
        command.program != "deny"
    }

    fn format(&self, _path: &str, _command: &Command, input: &[u8]) -> Option<Vec<u8>> {
        *self.formatted.lock().unwrap() += 1;
        let text = std::str::from_utf8(input).ok()?;
        Some(text.replace('\t', "    ").into_bytes())
    }
}

/// A conflict's three sides, owned.
type Key = (Vec<u8>, Vec<u8>, Vec<u8>);

/// Known resolutions in memory.
#[derive(Default)]
struct Memory {
    kept: Mutex<BTreeMap<Key, Vec<u8>>>,
}

impl Known for Memory {
    fn get(&self, _path: &str, sides: Sides<'_>) -> Option<Vec<u8>> {
        let key = |s: Sides<'_>| (s.base.to_vec(), s.ours.to_vec(), s.theirs.to_vec());
        let kept = self.kept.lock().unwrap();
        kept.get(&key(sides))
            .or_else(|| kept.get(&key(sides.swapped())))
            .cloned()
    }
}

impl Resolutions for Memory {
    fn keep(&self, _path: &str, learned: &[Learned]) {
        let mut kept = self.kept.lock().unwrap();
        for one in learned {
            kept.insert(
                (one.base.clone(), one.ours.clone(), one.theirs.clone()),
                one.resolution.clone(),
            );
        }
    }
}

#[test]
fn a_move_settles_conflicts_by_the_ladder_and_reports_each_file() {
    let source = MemSource::new();
    let (a, _) = build_base(
        &source,
        &items(&[
            ("imports.rs", "use a;\nfn main() {}\n"),
            ("list.txt", "a\nc\n"),
            ("keep.gen", "a\nb\nc\nd\ne\n"),
            ("plain.txt", "x\n"),
        ]),
    );
    let (b, _) = build_base(
        &source,
        &items(&[
            (".urdattributes", "list.txt union\n*.gen ours\n"),
            ("imports.rs", "use a;\nuse b;\nuse c;\nfn main() {}\n"),
            ("list.txt", "a\nb2\nc\n"),
            ("keep.gen", "a\nb\nC\nd\nE2\n"),
            ("plain.txt", "z\n"),
        ]),
    );
    let place = Place::new("ladder-rules", source, a, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        rewrite(&vfs, "imports.rs", "use a;\nuse b;\nfn main() {}\n").await;
        rewrite(&vfs, "list.txt", "a\nb1\nc\n").await;
        rewrite(&vfs, "keep.gen", "A\nb\nc\nd\nE1\n").await;
        rewrite(&vfs, "plain.txt", "y\n").await;
        let report = vfs
            .move_base_with(b, &MoveLabels::default(), &Merging::default())
            .await
            .unwrap();
        assert_eq!(
            report.merged,
            [path("imports.rs"), path("keep.gen"), path("list.txt")]
        );
        assert_eq!(
            report.resolved,
            [
                Resolved {
                    path: path("imports.rs"),
                    settled: vec![settled(Step::Realign, 1)],
                },
                Resolved {
                    path: path("keep.gen"),
                    settled: vec![settled(Step::Ours, 1)],
                },
                Resolved {
                    path: path("list.txt"),
                    settled: vec![settled(Step::Union, 1)],
                },
            ]
        );
        let kinds: Vec<_> = report
            .conflicts
            .iter()
            .map(|c| (c.path.as_str(), c.kind))
            .collect();
        assert_eq!(kinds, [("plain.txt", ConflictKind::Markers)]);
        assert_eq!(report.regenerate, []);
        assert_eq!(report.learned, 0);
        assert_eq!(
            read(&vfs, "imports.rs").await,
            "use a;\nuse b;\nuse c;\nfn main() {}\n"
        );
        assert_eq!(read(&vfs, "list.txt").await, "a\nb1\nb2\nc\n");
        assert_eq!(read(&vfs, "keep.gen").await, "A\nb\nc\nd\nE1\n");
        // `move_base` takes the same steps, with nothing from a caller.
        drop(vfs);
    });
    place.remove();
}

#[test]
fn a_formatter_the_client_allows_settles_a_change_of_layout() {
    let source = MemSource::new();
    let (a, _) = build_base(&source, &items(&[("a.rs", "{\n\tx;\n\ty;\n}\n")]));
    let (b, _) = build_base(
        &source,
        &items(&[
            (".urdattributes", "*.rs format tabs-to-spaces\n"),
            ("a.rs", "{\n\tx;\n\ty2;\n}\n"),
        ]),
    );
    let place = Place::new("ladder-format", source, a, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        rewrite(&vfs, "a.rs", "{\n    x;\n    y;\n}\n").await;
        let tabs = Arc::new(Tabs::default());
        let merging = Merging {
            commands: Some(tabs.clone()),
            ..Merging::default()
        };
        let report = vfs
            .move_base_with(b, &MoveLabels::default(), &merging)
            .await
            .unwrap();
        assert_eq!(report.conflicts, []);
        assert_eq!(
            report.resolved,
            [Resolved {
                path: path("a.rs"),
                settled: vec![settled(Step::Format, 1)],
            }]
        );
        assert_eq!(read(&vfs, "a.rs").await, "{\n    x;\n    y2;\n}\n");
        assert_eq!(*tabs.formatted.lock().unwrap(), 3);
    });
    place.remove();
}

#[test]
fn a_file_to_regenerate_holds_the_incoming_side_when_its_command_may_run() {
    let source = MemSource::new();
    let (a, _) = build_base(&source, &items(&[("Cargo.lock", "a\nb\n")]));
    let tree = |program: &str| {
        let attributes = format!("Cargo.lock regenerate {program} generate-lockfile\n");
        build_base(
            &source,
            &items(&[(".urdattributes", &attributes), ("Cargo.lock", "a\nb2\n")]),
        )
        .0
    };
    for (allowed, b) in [(true, tree("cargo")), (false, tree("deny"))] {
        let place = Place::new("ladder-regenerate", source.clone(), a, Options::default());
        runtime().block_on(async {
            let vfs = place.open().await;
            rewrite(&vfs, "Cargo.lock", "a\nb1\n").await;
            let merging = Merging {
                commands: Some(Arc::new(Tabs::default())),
                ..Merging::default()
            };
            let report = vfs
                .move_base_with(b, &MoveLabels::default(), &merging)
                .await
                .unwrap();
            let kinds: Vec<_> = report.conflicts.iter().map(|c| c.kind).collect();
            if allowed {
                assert_eq!(kinds, [ConflictKind::Regenerate]);
                assert_eq!(
                    report.regenerate,
                    [Regenerate {
                        path: path("Cargo.lock"),
                        command: Command {
                            program: "cargo".to_owned(),
                            args: vec!["generate-lockfile".to_owned()],
                        },
                    }]
                );
                assert_eq!(read(&vfs, "Cargo.lock").await, "a\nb2\n");
                assert_eq!(report.refused, []);
            } else {
                assert_eq!(kinds, [ConflictKind::Markers]);
                assert_eq!(report.regenerate, []);
                assert!(read(&vfs, "Cargo.lock").await.contains("<<<<<<<"));
                assert_eq!(
                    report.refused,
                    [Refused {
                        path: path("Cargo.lock"),
                        command: Command {
                            program: "deny".to_owned(),
                            args: vec!["generate-lockfile".to_owned()],
                        },
                    }]
                );
            }
        });
        place.remove();
    }
}

#[test]
fn a_command_the_client_does_not_allow_is_skipped_and_reported() {
    let source = MemSource::new();
    let (a, _) = build_base(
        &source,
        &items(&[
            ("a.rs", "{\n\tx;\n\ty;\n}\n"),
            ("logo.bin", "b\0"),
            ("clean.rs", "a\nm\nb\n"),
        ]),
    );
    let (b, _) = build_base(
        &source,
        &items(&[
            (
                ".urdattributes",
                "*.rs format deny --tabs\n*.bin regenerate deny logo\n",
            ),
            ("a.rs", "{\n\tx;\n\ty2;\n}\n"),
            ("logo.bin", "t\0"),
            ("clean.rs", "a\nm\nb2\n"),
        ]),
    );
    let place = Place::new("ladder-refused", source, a, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        rewrite(&vfs, "a.rs", "{\n    x;\n    y;\n}\n").await;
        rewrite(&vfs, "logo.bin", "o\0").await;
        rewrite(&vfs, "clean.rs", "a0\nm\nb\n").await;
        let tabs = Arc::new(Tabs::default());
        let merging = Merging {
            commands: Some(tabs.clone()),
            ..Merging::default()
        };
        let report = vfs
            .move_base_with(b, &MoveLabels::default(), &merging)
            .await
            .unwrap();
        let kinds: Vec<_> = report
            .conflicts
            .iter()
            .map(|c| (c.path.as_str(), c.kind))
            .collect();
        assert_eq!(
            kinds,
            [
                ("a.rs", ConflictKind::Markers),
                ("logo.bin", ConflictKind::Binary)
            ]
        );
        let deny = |args: &[&str]| Command {
            program: "deny".to_owned(),
            args: args.iter().map(|&arg| arg.to_owned()).collect(),
        };
        // A clean merge reached no command: it refused none.
        assert_eq!(
            report.refused,
            [
                Refused {
                    path: path("a.rs"),
                    command: deny(&["--tabs"]),
                },
                Refused {
                    path: path("logo.bin"),
                    command: deny(&["logo"]),
                },
            ]
        );
        assert_eq!(*tabs.formatted.lock().unwrap(), 0);
        assert_eq!(read(&vfs, "clean.rs").await, "a0\nm\nb2\n");
    });
    place.remove();
}

#[test]
fn a_resolution_committed_after_a_move_is_learned_and_settles_the_same_conflict_again() {
    let source = MemSource::new();
    let (a, _) = build_base(
        &source,
        &items(&[("f.txt", "x\nb\ny\n"), ("g.txt", "p\nb\nq\n")]),
    );
    let (b, _) = build_base(
        &source,
        &items(&[("f.txt", "x\nB2\ny\n"), ("g.txt", "p\nb\nq\n")]),
    );
    // The commit of the person's resolution.
    let (c, _) = build_base(
        &source,
        &items(&[("f.txt", "x\nB1\nB2\ny\n"), ("g.txt", "p\nb\nq\n")]),
    );
    // Then the same conflict in another file.
    let (d, _) = build_base(
        &source,
        &items(&[("f.txt", "x\nB1\nB2\ny\n"), ("g.txt", "p\nB2\nq\n")]),
    );
    let place = Place::new("ladder-learn", source, a, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let memory = Arc::new(Memory::default());
        let merging = Merging {
            resolutions: Some(memory.clone()),
            ..Merging::default()
        };
        rewrite(&vfs, "f.txt", "x\nB1\ny\n").await;
        let report = vfs
            .move_base_with(b, &MoveLabels::default(), &merging)
            .await
            .unwrap();
        assert_eq!(report.conflicts.len(), 1);
        assert_eq!(report.learned, 0);
        // The person settles it, and the commit moves the workspace to their file.
        rewrite(&vfs, "f.txt", "x\nB1\nB2\ny\n").await;
        let report = vfs
            .move_base_with(c, &MoveLabels::default(), &merging)
            .await
            .unwrap();
        assert_eq!(report.learned, 1);
        assert_eq!(memory.kept.lock().unwrap().len(), 1);
        // The same conflict, met again: settled as before.
        rewrite(&vfs, "g.txt", "p\nB1\nq\n").await;
        let report = vfs
            .move_base_with(d, &MoveLabels::default(), &merging)
            .await
            .unwrap();
        assert_eq!(report.conflicts, []);
        assert_eq!(
            report.resolved,
            [Resolved {
                path: path("g.txt"),
                settled: vec![settled(Step::Known, 1)],
            }]
        );
        assert_eq!(read(&vfs, "g.txt").await, "p\nB1\nB2\nq\n");
    });
    place.remove();
}

fn learned(base: &str, ours: &str, theirs: &str, resolution: &str) -> Learned {
    Learned {
        base: base.as_bytes().to_vec(),
        ours: ours.as_bytes().to_vec(),
        theirs: theirs.as_bytes().to_vec(),
        resolution: resolution.as_bytes().to_vec(),
    }
}

fn sides<'a>(base: &'a str, ours: &'a str, theirs: &'a str) -> Sides<'a> {
    Sides {
        base: base.as_bytes(),
        ours: ours.as_bytes(),
        theirs: theirs.as_bytes(),
    }
}

#[test]
fn the_store_of_resolutions_keeps_them_across_opens_within_its_bound() {
    let env = RealEnv::new();
    let dir = scratch_dir(&env, "resolutions");
    let store = ResolutionStore::with_limit(env.clone(), &dir.join("known"), 2).unwrap();
    assert!(store.is_empty());
    store.keep("f", &[learned("b\n", "o\n", "t\n", "o\nt\n")]);
    assert_eq!(
        store.get("f", sides("b\n", "o\n", "t\n")),
        Some(b"o\nt\n".to_vec())
    );
    // Met from the other side, in the same file.
    assert_eq!(
        store.get("f", sides("b\n", "t\n", "o\n")),
        Some(b"o\nt\n".to_vec())
    );
    // The same sides in another file are another conflict: a file of translations, or
    // of other code, may settle them otherwise.
    assert_eq!(store.get("other/path", sides("b\n", "o\n", "t\n")), None);
    assert_eq!(store.get("other/path", sides("b\n", "t\n", "o\n")), None);
    assert_eq!(store.get("f/g", sides("b\n", "o\n", "t\n")), None);
    assert_eq!(store.get("f", sides("b\n", "o\n", "x\n")), None);
    // Kept again, a resolution replaces the one before.
    store.keep("f", &[learned("b\n", "o\n", "t\n", "t\n")]);
    assert_eq!(store.len(), 1);
    // Opened again, it holds what it kept.
    let again = ResolutionStore::with_limit(env.clone(), &dir.join("known"), 2).unwrap();
    assert_eq!(
        again.get("f", sides("b\n", "o\n", "t\n")),
        Some(b"t\n".to_vec())
    );
    // Past the bound, the oldest go.
    again.keep(
        "f",
        &[
            learned("1\n", "o\n", "t\n", "one\n"),
            learned("2\n", "o\n", "t\n", "two\n"),
        ],
    );
    assert_eq!(again.len(), 2);
    assert_eq!(again.get("f", sides("b\n", "o\n", "t\n")), None);
    assert_eq!(
        again.get("f", sides("2\n", "o\n", "t\n")),
        Some(b"two\n".to_vec())
    );
    // A resolution too large is not kept.
    let large = "x\n".repeat(urd_vfs::MAX_RESOLUTION_BYTES);
    again.keep("f", &[learned("3\n", "o\n", "t\n", &large)]);
    assert_eq!(again.get("f", sides("3\n", "o\n", "t\n")), None);
    remove_tree(&env, &dir);
}

#[test]
fn a_store_whose_file_does_not_read_starts_empty() {
    let env = RealEnv::new();
    let dir = scratch_dir(&env, "resolutions-bad");
    {
        use urd_env::{Env as _, File as _, Fs as _, OpenOptions};
        let file = env
            .fs()
            .open(
                &dir.join(urd_vfs::RESOLUTIONS_FILE),
                &OpenOptions {
                    write: true,
                    create: true,
                    ..OpenOptions::read_only()
                },
            )
            .unwrap();
        file.write_all_at(b"not a store of resolutions", 0).unwrap();
    }
    let store = ResolutionStore::open(env.clone(), &dir).unwrap();
    assert!(store.is_empty());
    store.keep("f", &[learned("b\n", "o\n", "t\n", "r\n")]);
    let again = ResolutionStore::open(env.clone(), &dir).unwrap();
    assert_eq!(again.len(), 1);
    remove_tree(&env, &dir);
}

#[test]
fn a_store_of_an_older_format_starts_empty_and_is_written_again_in_the_new_one() {
    use urd_env::{Env as _, File as _, Fs as _, OpenOptions};

    let env = RealEnv::new();
    let dir = scratch_dir(&env, "resolutions-older");
    // The first format: its magic line, then each resolution under the hash of its
    // conflict's three sides alone, each after its length, the resolution after its own.
    let mut hasher = blake3::Hasher::new();
    for side in [&b"b\n"[..], b"o\n", b"t\n"] {
        hasher.update(&(side.len() as u64).to_le_bytes());
        hasher.update(side);
    }
    let mut older = b"urd.resolutions.v1\n".to_vec();
    older.extend_from_slice(hasher.finalize().as_bytes());
    older.extend_from_slice(&2u32.to_le_bytes());
    older.extend_from_slice(b"r\n");
    let at = dir.join(urd_vfs::RESOLUTIONS_FILE);
    let write = |bytes: &[u8]| {
        let file = env
            .fs()
            .open(
                &at,
                &OpenOptions {
                    write: true,
                    create: true,
                    truncate: true,
                    ..OpenOptions::read_only()
                },
            )
            .unwrap();
        file.write_all_at(bytes, 0).unwrap();
    };
    write(&older);
    let store = ResolutionStore::open(env.clone(), &dir).unwrap();
    assert!(store.is_empty());
    assert_eq!(store.get("f", sides("b\n", "o\n", "t\n")), None);
    // The next resolution kept writes the file again, in the new format, alone.
    store.keep("f", &[learned("b\n", "o\n", "t\n", "o\nt\n")]);
    let read = || {
        let file = env.fs().open(&at, &OpenOptions::read_only()).unwrap();
        let mut bytes = vec![0; usize::try_from(file.len().unwrap()).unwrap()];
        file.read_exact_at(&mut bytes, 0).unwrap();
        bytes
    };
    assert!(!read().starts_with(b"urd.resolutions.v1\n"));
    let again = ResolutionStore::open(env.clone(), &dir).unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(
        again.get("f", sides("b\n", "o\n", "t\n")),
        Some(b"o\nt\n".to_vec())
    );
    remove_tree(&env, &dir);
}
