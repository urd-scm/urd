//! A conflict a changeset holds, as a virtual working copy shows it: one file holding both
//! sides between markers where they are text, the sides beside the path where they are not,
//! the bytes every working copy writes; taken for the base, so that a status finds no change
//! there until one is made, and a commit of a change there is refused. A move of the base
//! shows the conflicts of the tree it moves to, and takes away what it showed of those it
//! leaves.

#![allow(clippy::unwrap_used, reason = "a test, which panics on a failure")]

use crate::support;

use std::collections::BTreeMap;

use support::{MemVfs, Place, runtime};
use urd_types::changeset::FileKind;
use urd_types::conflict::{Conflict, Kind as Clash};
use urd_types::object::Object as _;
use urd_types::path::Name;
use urd_types::tree::{Entry, File, Tree};
use urd_vfs::{MemSource, MoveLabels, OpenFlags, Options, ROOT, RequestFs};

/// The file of `bytes`, regular, put in `source`.
fn put(source: &MemSource, bytes: &[u8]) -> File {
    File {
        content: source.put_content(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
    }
}

/// What the file `name` at the top holds.
async fn read(vfs: &MemVfs, name: &str) -> Vec<u8> {
    let ino = vfs.lookup(ROOT, name.as_bytes()).await.unwrap().attr.ino;
    let opened = vfs.open(ino, OpenFlags::read_only()).await.unwrap();
    let bytes = vfs.read(ino, opened.fh, 0, 4096).await.unwrap();
    vfs.release(ino, opened.fh).await.unwrap();
    bytes
}

#[test]
fn a_conflict_shows_as_markers_or_as_its_sides_and_is_no_change() {
    let source = MemSource::new();
    let (base, ours, theirs) = (
        &b"1\n2\n3\n"[..],
        &b"1\nours\n3\n"[..],
        &b"1\ntheirs\n3\n"[..],
    );
    let text = Conflict::new(
        Clash::BothChanged,
        Some(put(&source, base)),
        Some(put(&source, ours)),
        Some(put(&source, theirs)),
    );
    let binary = Conflict::new(
        Clash::Binary,
        None,
        Some(put(&source, b"\0ours")),
        Some(put(&source, b"\0theirs")),
    );
    source.put_conflict(&text);
    source.put_conflict(&binary);
    let kept = put(&source, b"kept\n");
    let entries: BTreeMap<Name, Entry> = [
        (
            "a",
            Entry::Conflict {
                conflict: text.id(),
            },
        ),
        (
            "bin",
            Entry::Conflict {
                conflict: binary.id(),
            },
        ),
        (
            "kept",
            Entry::File {
                content: kept.content,
                size: kept.size,
                kind: kept.kind,
            },
        ),
    ]
    .into_iter()
    .map(|(name, entry)| (Name::new(name).unwrap(), entry))
    .collect();
    let tree = Tree { entries }.build(|object| source.put_node(object));
    let place = Place::new("conflicts", source, tree, Options::default());
    runtime().block_on(async {
        let vfs: MemVfs = place.open().await;
        let fh = vfs.opendir(ROOT).await.unwrap();
        let mut names = Vec::new();
        vfs.readdir(ROOT, fh, 0, false, &mut |entry| {
            names.push(entry.name.to_owned());
            true
        })
        .await
        .unwrap();
        vfs.releasedir(ROOT, fh).await.unwrap();
        let names: Vec<&str> = names
            .iter()
            .map(String::as_str)
            .filter(|name| !name.starts_with('.'))
            .collect();
        assert_eq!(names, ["a", "bin.~ours", "bin.~theirs", "kept"]);
        let markers = urd_text::held_markers(base, ours, theirs).unwrap();
        assert_eq!(read(&vfs, "a").await, markers);
        assert_eq!(read(&vfs, "bin.~ours").await, b"\0ours");
        assert_eq!(read(&vfs, "bin.~theirs").await, b"\0theirs");
        assert_eq!(vfs.status().await.unwrap().changes, []);
        let ino = vfs.lookup(ROOT, b"a").await.unwrap().attr.ino;
        assert_eq!(vfs.getattr(ino).await.unwrap().size, markers.len() as u64);
        assert!(vfs.lookup(ROOT, b"bin").await.is_err());
    });
    place.remove();
}

/// The tree of `entries`, each a name and an entry, built into `source`; a name with a `/`
/// is a file of a directory, its entries gathered.
fn tree(source: &MemSource, entries: &[(&str, Entry)]) -> urd_types::id::TreeId {
    let mut top: BTreeMap<Name, Entry> = BTreeMap::new();
    let mut dirs: BTreeMap<&str, Vec<(&str, Entry)>> = BTreeMap::new();
    for (name, entry) in entries {
        match name.split_once('/') {
            Some((dir, rest)) => dirs.entry(dir).or_default().push((rest, *entry)),
            None => {
                top.insert(Name::new(*name).unwrap(), *entry);
            }
        }
    }
    for (dir, below) in dirs {
        let sub = tree(source, &below);
        let rollup = Tree::read(sub, |hash| {
            use urd_vfs::Source as _;
            support::now(source.tree_node(hash)).unwrap()
        })
        .unwrap()
        .rollup();
        top.insert(Name::new(dir).unwrap(), Entry::Dir { tree: sub, rollup });
    }
    Tree { entries: top }.build(|object| source.put_node(object))
}

/// The entry of the conflict `conflict`, kept in `source`.
fn held(source: &MemSource, conflict: &Conflict) -> Entry {
    source.put_conflict(conflict);
    Entry::Conflict {
        conflict: conflict.id(),
    }
}

/// The entry of `file`.
fn plain(file: File) -> Entry {
    Entry::File {
        content: file.content,
        size: file.size,
        kind: file.kind,
    }
}

/// The names the directory `ino` lists, but `.` and `..`.
async fn names(vfs: &MemVfs, ino: u64) -> Vec<String> {
    let fh = vfs.opendir(ino).await.unwrap();
    let mut names = Vec::new();
    vfs.readdir(ino, fh, 0, false, &mut |entry| {
        names.push(entry.name.to_owned());
        true
    })
    .await
    .unwrap();
    vfs.releasedir(ino, fh).await.unwrap();
    names.retain(|name| name != "." && name != "..");
    names
}

/// The inode at `path`, looked up name by name.
async fn walk(vfs: &MemVfs, path: &str) -> u64 {
    let mut ino = ROOT;
    for name in path.split('/') {
        ino = vfs.lookup(ino, name.as_bytes()).await.unwrap().attr.ino;
    }
    ino
}

/// What the entry at `path` shows: its kind of file and its bytes, a link's target.
async fn shown(vfs: &MemVfs, path: &str) -> (FileKind, Vec<u8>) {
    let ino = walk(vfs, path).await;
    let attr = vfs.getattr(ino).await.unwrap();
    if attr.kind == urd_vfs::Kind::Symlink {
        return (FileKind::Symlink, vfs.readlink(ino).await.unwrap());
    }
    let opened = vfs.open(ino, OpenFlags::read_only()).await.unwrap();
    let bytes = vfs.read(ino, opened.fh, 0, 1 << 20).await.unwrap();
    vfs.release(ino, opened.fh).await.unwrap();
    let kind = if attr.perm & 0o100 != 0 {
        FileKind::Executable
    } else {
        FileKind::Regular
    };
    (kind, bytes)
}

/// What a working copy shows for `conflict`, named `name`, by the function every working
/// copy goes by: each name with its kind and bytes.
fn expected(
    source: &MemSource,
    name: &str,
    conflict: &Conflict,
) -> Vec<(String, FileKind, Vec<u8>)> {
    let read = |file: File| {
        use urd_vfs::Source as _;
        let bytes = support::now(source.content(file.content)).unwrap().unwrap();
        std::future::ready(Ok::<_, std::convert::Infallible>(bytes))
    };
    let rendered = support::now(urd_wc::conflict::render(conflict, read)).unwrap();
    rendered
        .form
        .named(name)
        .into_iter()
        .map(|(shown, file)| {
            let bytes = rendered.bytes.clone().unwrap_or_else(|| {
                use urd_vfs::Source as _;
                support::now(source.content(file.content)).unwrap().unwrap()
            });
            (shown, file.kind, bytes)
        })
        .collect()
}

#[test]
fn every_kind_of_conflict_shows_the_bytes_every_working_copy_writes_for_it() {
    let source = MemSource::new();
    let file = |bytes: &[u8], kind| File {
        content: source.put_content(bytes),
        size: bytes.len() as u64,
        kind,
    };
    let base = file(b"1\n2\n3\n", FileKind::Regular);
    let ours = file(b"1\nours\n3\n", FileKind::Executable);
    let theirs = file(b"1\ntheirs\n3\n", FileKind::Regular);
    let link = file(b"elsewhere", FileKind::Symlink);
    let binary = file(b"\0theirs", FileKind::Regular);
    let conflicts = [
        (
            "both",
            Conflict::new(Clash::BothChanged, Some(base), Some(ours), Some(theirs)),
        ),
        (
            "twice",
            Conflict::new(Clash::AddedTwice, None, Some(ours), Some(theirs)),
        ),
        (
            "removed",
            Conflict::new(Clash::ChangedAndRemoved, Some(base), None, Some(theirs)),
        ),
        (
            "kind",
            Conflict::new(Clash::KindChanged, Some(base), Some(ours), Some(link)),
        ),
        (
            "binary",
            Conflict::new(Clash::Binary, Some(base), Some(ours), Some(binary)),
        ),
        (
            "large",
            Conflict::new(Clash::TooLarge, Some(base), Some(ours), Some(theirs)),
        ),
        (
            "time",
            Conflict::new(Clash::TimeLimit, Some(base), Some(ours), Some(theirs)),
        ),
        (
            "command",
            Conflict::new(Clash::NeedsCommand, Some(base), Some(ours), Some(theirs)),
        ),
        (
            "linked",
            Conflict::new(Clash::BothChanged, Some(base), Some(link), Some(theirs)),
        ),
        (
            "nomerge",
            Conflict::new(Clash::BothChanged, Some(base), Some(ours), Some(binary)),
        ),
    ];
    let entries: Vec<(String, Entry)> = conflicts
        .iter()
        .map(|(name, conflict)| (format!("d/{name}"), held(&source, conflict)))
        .collect();
    let entries: Vec<(&str, Entry)> = entries
        .iter()
        .map(|(name, entry)| (name.as_str(), *entry))
        .collect();
    let top = tree(&source, &entries);
    let place = Place::new("conflict-kinds", source.clone(), top, Options::default());
    runtime().block_on(async {
        let vfs: MemVfs = place.open().await;
        let mut wanted = Vec::new();
        for (name, conflict) in &conflicts {
            wanted.extend(expected(&source, name, conflict));
        }
        wanted.sort_by(|a, b| a.0.cmp(&b.0));
        let listed = names(&vfs, walk(&vfs, "d").await).await;
        let names: Vec<&str> = wanted.iter().map(|(name, _, _)| name.as_str()).collect();
        assert_eq!(listed, names);
        for (name, kind, bytes) in &wanted {
            assert_eq!(
                &shown(&vfs, &format!("d/{name}")).await,
                &(*kind, bytes.clone()),
                "{name}"
            );
        }
        assert_eq!(vfs.status().await.unwrap().changes, []);
    });
    place.remove();
}

/// The changes of the core's status, as a working copy's status gives them.
fn wc_changes(changes: &[urd_vfs::Change]) -> Vec<urd_wc::Change> {
    let state = |info: &urd_vfs::FileInfo| urd_wc::FileState {
        content: info.content,
        size: info.size,
        kind: info.kind,
    };
    changes
        .iter()
        .filter_map(|change| {
            let path = change.path.clone();
            Some(match (&change.before, &change.after) {
                (None, Some(now)) => urd_wc::Change::Added {
                    path,
                    now: state(now),
                },
                (Some(was), None) => urd_wc::Change::Removed {
                    path,
                    was: state(was),
                },
                (Some(was), Some(now)) => urd_wc::Change::Modified {
                    path,
                    was: state(was),
                    now: state(now),
                },
                (None, None) => return None,
            })
        })
        .collect()
}

/// How each conflict of `record` stands in `vfs`, and the conflicted paths its changes
/// touch: what a status lists apart, and what a commit refuses.
async fn standing(
    vfs: &MemVfs,
    record: &urd_wc::conflict::Record,
) -> (Vec<(String, &'static str)>, Vec<String>) {
    let status = vfs.status().await.unwrap();
    let changes = wc_changes(&status.changes);
    let read = |path: &urd_types::path::RepoPath, _| {
        let path = path.as_str().to_owned();
        async move { Ok::<_, std::convert::Infallible>(shown(vfs, &path).await.1) }
    };
    let held = urd_wc::conflict::states(record, &changes, read)
        .await
        .unwrap();
    let words = held
        .iter()
        .map(|held| (held.path.as_str().to_owned(), held.state.word()))
        .collect();
    let touched = record
        .touched(&changes)
        .iter()
        .map(|path| path.as_str().to_owned())
        .collect();
    (words, touched)
}

/// Writes `bytes` over the file `name` at the top of `vfs`, or makes it.
async fn write_top(vfs: &MemVfs, name: &str, bytes: &[u8]) {
    let ino = if let Ok(entry) = vfs.lookup(ROOT, name.as_bytes()).await {
        entry.attr.ino
    } else {
        let (entry, opened) = vfs
            .create(ROOT, name.as_bytes(), 0o644, OpenFlags::read_write())
            .await
            .unwrap();
        vfs.release(entry.attr.ino, opened.fh).await.unwrap();
        entry.attr.ino
    };
    let flags = OpenFlags {
        truncate: true,
        ..OpenFlags::read_write()
    };
    let opened = vfs.open(ino, flags).await.unwrap();
    vfs.write(ino, opened.fh, 0, bytes).await.unwrap();
    vfs.release(ino, opened.fh).await.unwrap();
}

#[test]
fn a_held_conflict_is_listed_unresolved_until_edited_and_a_commit_of_it_is_refused() {
    let source = MemSource::new();
    let text = Conflict::new(
        Clash::BothChanged,
        Some(put(&source, b"1\n2\n3\n")),
        Some(put(&source, b"uno\n2\n3\n")),
        Some(put(&source, b"ONE\n2\n3\n")),
    );
    let binary = Conflict::new(
        Clash::Binary,
        Some(put(&source, b"\0base")),
        Some(put(&source, b"\0ours")),
        Some(put(&source, b"\0theirs")),
    );
    let top = tree(
        &source,
        &[
            ("data.bin", held(&source, &binary)),
            ("kept", plain(put(&source, b"kept\n"))),
            ("notes.txt", held(&source, &text)),
        ],
    );
    let place = Place::new("conflict-held", source, top, Options::default());
    runtime().block_on(async {
        let vfs: MemVfs = place.open().await;
        // What the daemon records: each conflict as the listing shows it.
        let mut record = urd_wc::conflict::Record::default();
        for (path, conflict) in [("data.bin", &binary), ("notes.txt", &text)] {
            let (object, rendered) = vfs.render_conflict(conflict.id()).await.unwrap().unwrap();
            assert_eq!(&object, conflict);
            let shown = urd_wc::conflict::Shown {
                conflict: conflict.id(),
                kind: object.kind,
                form: rendered.form,
                why: Vec::new(),
            };
            record
                .held
                .insert(urd_types::path::RepoPath::new(path).unwrap(), shown);
        }
        let markers = urd_text::held_markers(b"1\n2\n3\n", b"uno\n2\n3\n", b"ONE\n2\n3\n").unwrap();
        assert_eq!(read(&vfs, "notes.txt").await, markers);
        let unresolved = vec![
            ("data.bin".to_owned(), "unresolved"),
            ("notes.txt".to_owned(), "unresolved"),
        ];
        assert_eq!(
            standing(&vfs, &record).await,
            (unresolved.clone(), Vec::new())
        );

        // Edited, markers kept: still unresolved, and a commit of it refused.
        let mut kept = markers.clone();
        kept.extend_from_slice(b"more\n");
        write_top(&vfs, "notes.txt", &kept).await;
        let touched = vec!["notes.txt".to_owned()];
        assert_eq!(standing(&vfs, &record).await, (unresolved, touched.clone()));

        // Settled in the file: resolved, still refused.
        write_top(&vfs, "notes.txt", b"uno ONE\n2\n3\n").await;
        let (states, refused) = standing(&vfs, &record).await;
        assert_eq!(states[1], ("notes.txt".to_owned(), "resolved"));
        assert_eq!(refused, touched);

        // A side file gone: a change at its conflict, unresolved while the other is there.
        vfs.unlink(ROOT, b"data.bin.~ours").await.unwrap();
        let (states, refused) = standing(&vfs, &record).await;
        assert_eq!(states[0], ("data.bin".to_owned(), "unresolved"));
        assert_eq!(refused, ["data.bin", "notes.txt"]);
        vfs.unlink(ROOT, b"data.bin.~theirs").await.unwrap();
        let (states, _) = standing(&vfs, &record).await;
        assert_eq!(states[0], ("data.bin".to_owned(), "resolved"));
        // A change elsewhere touches none.
        write_top(&vfs, "kept", b"changed\n").await;
        let found = vfs.status().await.unwrap();
        let elsewhere: Vec<urd_wc::Change> = wc_changes(&found.changes)
            .into_iter()
            .filter(|change| change.path().as_str() == "kept")
            .collect();
        assert_eq!(record.touched(&elsewhere), Vec::new());
    });
    place.remove();
}

#[test]
fn a_move_shows_the_conflicts_of_the_tree_it_moves_to_and_takes_away_those_it_leaves() {
    let source = MemSource::new();
    let conflict = |clash, base: &[u8], ours: &[u8], theirs: &[u8]| {
        Conflict::new(
            clash,
            Some(put(&source, base)),
            Some(put(&source, ours)),
            Some(put(&source, theirs)),
        )
    };
    let bin = conflict(Clash::Binary, b"\0b", b"\0bo", b"\0bt");
    let pic = conflict(Clash::Binary, b"\0p", b"\0po", b"\0pt");
    let text = conflict(Clash::BothChanged, b"1\n2\n", b"uno\n2\n", b"ONE\n2\n");
    let f = plain(put(&source, b"f\n"));
    let held_tree = tree(
        &source,
        &[
            ("d/bin", held(&source, &bin)),
            ("d/f", f),
            ("d/pic", held(&source, &pic)),
            ("m", held(&source, &text)),
        ],
    );
    // Resolved: `bin` by the workspace's own file, `pic` by their side, `m` by an edit.
    let settled = tree(
        &source,
        &[
            ("d/bin", plain(put(&source, b"\0mine"))),
            ("d/f", f),
            ("d/pic", plain(put(&source, b"\0pt"))),
            ("m", plain(put(&source, b"uno ONE\n2\n"))),
        ],
    );
    let place = Place::new("conflict-moves", source, held_tree, Options::default());
    runtime().block_on(async {
        let vfs: MemVfs = place.open().await;
        let d = walk(&vfs, "d").await;
        assert_eq!(
            names(&vfs, d).await,
            ["bin.~ours", "bin.~theirs", "f", "pic.~ours", "pic.~theirs"]
        );
        // Settled in the workspace: the sides of `bin` gone, its file made; `m` edited.
        vfs.unlink(d, b"bin.~ours").await.unwrap();
        vfs.unlink(d, b"bin.~theirs").await.unwrap();
        let (entry, opened) = vfs
            .create(d, b"bin", 0o644, OpenFlags::read_write())
            .await
            .unwrap();
        vfs.write(entry.attr.ino, opened.fh, 0, b"\0mine")
            .await
            .unwrap();
        vfs.release(entry.attr.ino, opened.fh).await.unwrap();
        write_top(&vfs, "m", b"uno ONE\n2\n").await;

        vfs.move_base(settled, &MoveLabels::default())
            .await
            .unwrap();
        assert_eq!(names(&vfs, d).await, ["bin", "f", "pic"]);
        assert_eq!(shown(&vfs, "d/pic").await.1, b"\0pt");
        assert_eq!(shown(&vfs, "d/bin").await.1, b"\0mine");
        assert_eq!(read(&vfs, "m").await, b"uno ONE\n2\n");
        assert_eq!(vfs.status().await.unwrap().changes, []);

        // Back onto the conflicts, nothing changed: shown again, and still no change.
        let report = vfs
            .move_base(held_tree, &MoveLabels::default())
            .await
            .unwrap();
        assert_eq!(report.conflicts, []);
        assert_eq!(
            names(&vfs, d).await,
            ["bin.~ours", "bin.~theirs", "f", "pic.~ours", "pic.~theirs"]
        );
        assert!(vfs.lookup(d, b"pic").await.is_err());
        let markers = urd_text::held_markers(b"1\n2\n", b"uno\n2\n", b"ONE\n2\n").unwrap();
        assert_eq!(read(&vfs, "m").await, markers);
        assert_eq!(vfs.status().await.unwrap().changes, []);
    });
    place.remove();
}
