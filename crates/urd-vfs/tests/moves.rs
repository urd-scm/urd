//! What a move of the base promises beyond the answers the model test compares: a cost that
//! follows what differs and what the workspace loaded, numbers and times that stay where
//! nothing changed, the rules of the merge as the crate's documentation states them, and
//! the journal across a move.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

mod support;

use std::collections::BTreeSet;

use support::{BaseItem, MemVfs, Place, build_base, runtime};
use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_types::tree::{self, Entry};
use urd_vfs::{
    ConflictKind, Errno, FileInfo, Invalidation, JournalKind, MemSource, MoveLabels, OpenFlags,
    Options, ROOT, RequestFs, SetAttr, Source as _,
};

fn file(data: &[u8]) -> BaseItem {
    BaseItem::File {
        exec: false,
        data: data.to_vec(),
    }
}

fn items(list: &[(&str, BaseItem)]) -> Vec<(String, BaseItem)> {
    list.iter()
        .map(|(path, item)| ((*path).to_owned(), item.clone()))
        .collect()
}

fn node(source: &MemSource, hash: urd_types::Hash) -> Option<Vec<u8>> {
    support::now(source.tree_node(hash)).unwrap()
}

async fn walk(vfs: &MemVfs, path: &str) -> Result<u64, Errno> {
    let mut ino = ROOT;
    for name in path.split('/') {
        ino = vfs.lookup(ino, name.as_bytes()).await?.attr.ino;
    }
    Ok(ino)
}

async fn read(vfs: &MemVfs, path: &str) -> Option<Vec<u8>> {
    let ino = match walk(vfs, path).await {
        Ok(ino) => ino,
        Err(Errno::NoEnt) => return None,
        Err(errno) => panic!("{path}: {errno}"),
    };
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
    Some(data)
}

async fn rewrite(vfs: &MemVfs, path: &str, data: &[u8]) {
    let ino = walk(vfs, path).await.unwrap();
    let flags = OpenFlags {
        truncate: true,
        ..OpenFlags::read_write()
    };
    let opened = vfs.open(ino, flags).await.unwrap();
    vfs.write(ino, opened.fh, 0, data).await.unwrap();
    vfs.release(ino, opened.fh).await.unwrap();
}

async fn list(vfs: &MemVfs, ino: u64) -> Vec<String> {
    let fh = vfs.opendir(ino).await.unwrap();
    let mut names = Vec::new();
    vfs.readdir(ino, fh, 0, false, &mut |entry| {
        names.push(entry.name.to_owned());
        true
    })
    .await
    .unwrap();
    vfs.releasedir(ino, fh).await.unwrap();
    names
}

fn info(kind: FileKind, data: &[u8]) -> FileInfo {
    FileInfo {
        kind,
        content: ContentId::of(data),
        size: data.len() as u64,
    }
}

fn path(text: &str) -> RepoPath {
    RepoPath::new(text).unwrap()
}

/// The number of nodes a comparison of the trees `a` and `b` reads.
fn diff_reads(source: &MemSource, a: TreeId, b: TreeId) -> u64 {
    let mut reads = 0;
    for item in tree::diff(Some(a), Some(b), |hash| {
        reads += 1;
        node(source, hash)
    }) {
        item.unwrap();
    }
    reads
}

fn subtree(source: &MemSource, root: TreeId, name: &str) -> TreeId {
    match tree::lookup(root, name, |hash| node(source, hash)).unwrap() {
        Some(Entry::Dir { tree, .. }) => tree,
        other => panic!("{name} is {other:?}"),
    }
}

#[test]
fn a_move_reads_only_the_nodes_of_the_trees_on_the_paths_that_differ() {
    const DIRS: usize = 100;
    const FILES: usize = 1000;
    let source = MemSource::new();
    let mut old = Vec::with_capacity(DIRS * FILES);
    for dir in 0..DIRS {
        for file_index in 0..FILES {
            let at = format!("dir{dir:03}/file{file_index:04}");
            let data = at.as_bytes().to_vec();
            old.push((at, BaseItem::File { exec: false, data }));
        }
    }
    // Ten files of ten directories change.
    let mut new = old.clone();
    for k in 0..10 {
        new[k * 10 * FILES + k * 37].1 = file(b"changed");
    }
    let (a, _) = build_base(&source, &old);
    let (b, _) = build_base(&source, &new);
    // What a move may read: the roots compared, and the trees of the one directory the
    // workspace loaded, compared.
    let first = "dir000";
    let expected = diff_reads(&source, a, b)
        + diff_reads(
            &source,
            subtree(&source, a, first),
            subtree(&source, b, first),
        );
    let place = Place::new("move-cost", source.clone(), a, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let dir = walk(&vfs, first).await.unwrap();
        assert_eq!(list(&vfs, dir).await.len(), FILES);
        let changed = walk(&vfs, "dir000/file0000").await.unwrap();
        let (nodes, contents) = (source.node_reads(), source.content_reads());

        let report = vfs.move_base(b, &MoveLabels::default()).await.unwrap();
        let reads = source.node_reads() - nodes;
        assert_eq!((report.conflicts.len(), report.merged.len()), (0, 0));
        assert!(
            reads <= expected,
            "the move read {reads} nodes, past the {expected} on the paths that differ"
        );
        assert_eq!(source.content_reads(), contents, "no content is read");

        // The file loaded shows the new content under its number; the others too, once
        // looked at.
        assert_eq!(walk(&vfs, "dir000/file0000").await.unwrap(), changed);
        assert_eq!(read_file(&vfs, changed).await, b"changed");
        assert_eq!(
            read(&vfs, "dir050/file0185").await.unwrap(),
            b"changed".to_vec()
        );
        assert_eq!(
            read(&vfs, "dir050/file0186").await.unwrap(),
            b"dir050/file0186".to_vec()
        );
    });
    place.remove();
}

async fn read_file(vfs: &MemVfs, ino: u64) -> Vec<u8> {
    let opened = vfs.open(ino, OpenFlags::read_only()).await.unwrap();
    let data = vfs.read(ino, opened.fh, 0, 1 << 16).await.unwrap();
    vfs.release(ino, opened.fh).await.unwrap();
    data
}

#[test]
fn a_move_keeps_numbers_and_times_where_nothing_changed_and_shows_its_time_elsewhere() {
    let source = MemSource::new();
    let (a, _) = build_base(
        &source,
        &items(&[
            ("src/main.rs", file(b"fn main() {}\n")),
            ("src/lib.rs", file(b"pub fn f() {}\n")),
            ("notes/a.txt", file(b"a")),
            ("bin/tool", file(b"#!")),
            ("same/x", file(b"x")),
        ]),
    );
    let (b, _) = build_base(
        &source,
        &items(&[
            ("src/main.rs", file(b"fn main() {}\n")),
            ("src/lib.rs", file(b"pub fn g() {}\n")),
            ("notes/b.txt", file(b"b")),
            ("bin/tool/x", file(b"x")),
            ("same/x", file(b"x")),
            ("new.txt", file(b"new")),
        ]),
    );
    let mut place = Place::new("move-numbers", source, a, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let mut numbers = Vec::new();
        for at in ["src", "src/main.rs", "src/lib.rs", "notes", "notes/a.txt"] {
            numbers.push(walk(&vfs, at).await.unwrap());
        }
        let [src, main, lib, notes, a_txt] = numbers[..] else {
            unreachable!()
        };
        let bin = walk(&vfs, "bin").await.unwrap();
        let tool = walk(&vfs, "bin/tool").await.unwrap();
        let same = walk(&vfs, "same/x").await.unwrap();
        assert_eq!(vfs.lookup(ROOT, b"new.txt").await, Err(Errno::NoEnt));
        let main_attr = vfs.getattr(main).await.unwrap();
        let same_attr = vfs.getattr(same).await.unwrap();
        let src_attr = vfs.getattr(src).await.unwrap();
        vfs.take_invalidations();

        let report = vfs.move_base(b, &MoveLabels::default()).await.unwrap();
        assert_eq!((report.conflicts.len(), report.merged.len()), (0, 0));
        assert_eq!(vfs.base(), b);

        // Unchanged: the same number, the same attributes.
        assert_eq!(walk(&vfs, "src/main.rs").await.unwrap(), main);
        assert_eq!(vfs.getattr(main).await.unwrap(), main_attr);
        assert_eq!(vfs.getattr(same).await.unwrap(), same_attr);
        // Changed, of its kind: the same number, the time of the move.
        assert_eq!(walk(&vfs, "src/lib.rs").await.unwrap(), lib);
        let lib_attr = vfs.getattr(lib).await.unwrap();
        assert!(lib_attr.mtime > main_attr.mtime);
        assert_eq!(read_file(&vfs, lib).await, b"pub fn g() {}\n");
        assert_eq!(walk(&vfs, "src").await.unwrap(), src);
        assert!(vfs.getattr(src).await.unwrap().mtime > src_attr.mtime);
        // Gone, or of another kind: the number goes.
        assert_eq!(walk(&vfs, "notes/a.txt").await, Err(Errno::NoEnt));
        let new_tool = walk(&vfs, "bin/tool").await.unwrap();
        assert_ne!(new_tool, tool);
        assert_eq!(read(&vfs, "bin/tool/x").await.unwrap(), b"x".to_vec());
        assert_eq!(read(&vfs, "new.txt").await.unwrap(), b"new".to_vec());

        let invalidations = vfs.take_invalidations();
        let entry = |parent: u64, name: &str| Invalidation::Entry {
            parent,
            name: Name::new(name).unwrap(),
        };
        for wanted in [
            entry(notes, "a.txt"),
            entry(notes, "b.txt"),
            entry(bin, "tool"),
            entry(ROOT, "new.txt"),
            Invalidation::Inode { ino: lib },
            Invalidation::Inode { ino: src },
        ] {
            assert!(
                invalidations.contains(&wanted),
                "{wanted:?} not in {invalidations:?}"
            );
        }
        for unwanted in [main, same, a_txt] {
            assert!(
                !invalidations.contains(&Invalidation::Inode { ino: unwanted }),
                "{unwanted} in {invalidations:?}"
            );
        }
        assert!(!invalidations.contains(&entry(src, "main.rs")));
        vfs.sync().await.unwrap();
        drop(vfs);

        // Opened again on the new base: the same numbers.
        place.base = b;
        let vfs = place.open().await;
        assert_eq!(walk(&vfs, "src/main.rs").await.unwrap(), main);
        assert_eq!(walk(&vfs, "src/lib.rs").await.unwrap(), lib);
        assert_eq!(walk(&vfs, "bin/tool").await.unwrap(), new_tool);
        assert_eq!(walk(&vfs, "notes/a.txt").await, Err(Errno::NoEnt));
        assert_eq!(vfs.getattr(lib).await.unwrap().mtime, lib_attr.mtime);
    });
    place.remove();
}

#[test]
#[allow(clippy::too_many_lines, reason = "one rule after another")]
fn a_move_merges_by_the_rules_and_reports_what_it_could_not() {
    let source = MemSource::new();
    let (a, _) = build_base(
        &source,
        &items(&[
            ("clean.txt", file(b"1\n2\n3\n")),
            ("markers.txt", file(b"x\n")),
            ("binary", file(b"\0a")),
            ("alike.txt", file(b"a")),
            ("removed_here.txt", file(b"r")),
            ("removed_there.txt", file(b"s")),
            ("mode", file(b"old")),
            ("large.txt", file(b"l\n")),
            ("tree/kept", file(b"k")),
            ("tree/gone", file(b"g")),
        ]),
    );
    let (b, _) = build_base(
        &source,
        &items(&[
            ("clean.txt", file(b"1\n2\nthree\n")),
            ("markers.txt", file(b"z\n")),
            ("binary", file(b"\0c")),
            ("alike.txt", file(b"b")),
            ("removed_here.txt", file(b"r2")),
            ("mode", file(b"new")),
            ("large.txt", file(&b"L\n".repeat(64))),
            ("made/x", file(b"x")),
            ("tree/kept", file(b"k")),
        ]),
    );
    let options = Options {
        max_merge_bytes: 100,
        ..Options::default()
    };
    let place = Place::new("move-rules", source, a, options);
    runtime().block_on(async {
        let vfs = place.open().await;
        rewrite(&vfs, "clean.txt", b"one\n2\n3\n").await;
        rewrite(&vfs, "markers.txt", b"y\n").await;
        rewrite(&vfs, "binary", b"\0b").await;
        rewrite(&vfs, "alike.txt", b"b").await;
        vfs.unlink(ROOT, b"removed_here.txt").await.unwrap();
        rewrite(&vfs, "removed_there.txt", b"s2").await;
        let mode = walk(&vfs, "mode").await.unwrap();
        vfs.setattr(
            mode,
            None,
            SetAttr {
                perm: Some(0o755),
                ..SetAttr::default()
            },
        )
        .await
        .unwrap();
        rewrite(&vfs, "large.txt", b"local\n").await;
        let (entry, opened) = vfs
            .create(ROOT, b"made", 0o644, OpenFlags::read_write())
            .await
            .unwrap();
        vfs.write(entry.attr.ino, opened.fh, 0, b"mine")
            .await
            .unwrap();
        vfs.release(entry.attr.ino, opened.fh).await.unwrap();
        // A change in a directory the new tree removes keeps it.
        let tree = walk(&vfs, "tree").await.unwrap();
        let (entry, opened) = vfs
            .create(tree, b"added", 0o644, OpenFlags::read_write())
            .await
            .unwrap();
        vfs.release(entry.attr.ino, opened.fh).await.unwrap();

        let labels = MoveLabels {
            local: "mine".to_owned(),
            base: "old".to_owned(),
            other: "theirs".to_owned(),
        };
        let bad = MoveLabels {
            local: "two\nlines".to_owned(),
            ..MoveLabels::default()
        };
        assert!(vfs.move_base(b, &bad).await.is_err());
        let report = vfs.move_base(b, &labels).await.unwrap();

        assert_eq!(report.merged, vec![path("clean.txt")]);
        let kinds: Vec<(&str, ConflictKind)> = report
            .conflicts
            .iter()
            .map(|conflict| (conflict.path.as_str(), conflict.kind))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("binary", ConflictKind::Binary),
                ("large.txt", ConflictKind::TooLarge),
                ("made", ConflictKind::LocalFileOtherDir),
                ("markers.txt", ConflictKind::Markers),
                ("removed_here.txt", ConflictKind::RemovedLocally),
                ("removed_there.txt", ConflictKind::RemovedInOther),
            ]
        );
        let markers = &report.conflicts[3];
        assert_eq!(markers.base, Some(info(FileKind::Regular, b"x\n")));
        assert_eq!(markers.local, Some(info(FileKind::Regular, b"y\n")));
        assert_eq!(markers.other, Some(info(FileKind::Regular, b"z\n")));

        assert_eq!(read(&vfs, "clean.txt").await.unwrap(), b"one\n2\nthree\n");
        let rendered = urd_text::merge(b"x\n", b"y\n", b"z\n")
            .unwrap()
            .render(&urd_text::Labels {
                left: "mine",
                base: "old",
                right: "theirs",
            })
            .unwrap();
        assert_eq!(read(&vfs, "markers.txt").await.unwrap(), rendered);
        assert_eq!(read(&vfs, "binary").await.unwrap(), b"\0b");
        assert_eq!(read(&vfs, "large.txt").await.unwrap(), b"local\n");
        assert_eq!(read(&vfs, "removed_here.txt").await, None);
        assert_eq!(read(&vfs, "removed_there.txt").await.unwrap(), b"s2");
        assert_eq!(read(&vfs, "made").await.unwrap(), b"mine");
        // The kind of one side, the content of the other.
        assert_eq!(read(&vfs, "mode").await.unwrap(), b"new");
        assert_eq!(vfs.getattr(mode).await.unwrap().perm & 0o111, 0o111);
        assert_eq!(list(&vfs, tree).await, vec!["added", "kept"]);

        // The status compares with the new base: a change alike on both sides is none.
        let status = vfs.status().await.unwrap();
        let changed: BTreeSet<&str> = status
            .changes
            .iter()
            .map(|change| change.path.as_str())
            .collect();
        let expected: BTreeSet<&str> = [
            "binary",
            "clean.txt",
            "large.txt",
            "made",
            "made/x",
            "markers.txt",
            "mode",
            "removed_here.txt",
            "removed_there.txt",
            "tree/added",
        ]
        .into_iter()
        .collect();
        assert_eq!(changed, expected);
        let clean = status
            .changes
            .iter()
            .find(|change| change.path.as_str() == "clean.txt")
            .unwrap();
        assert_eq!(
            clean.before,
            Some(info(FileKind::Regular, b"1\n2\nthree\n"))
        );
    });
    place.remove();
}

#[test]
fn the_entries_below_a_directory_a_move_changed_without_going_into_it_show_its_time() {
    let source = MemSource::new();
    let (a, _) = build_base(
        &source,
        &items(&[
            ("d/x", file(b"1")),
            ("d/y", file(b"y")),
            ("top", file(b"t")),
        ]),
    );
    let (b, _) = build_base(
        &source,
        &items(&[
            ("d/x", file(b"2")),
            ("d/y", file(b"y")),
            ("top", file(b"t")),
        ]),
    );
    let place = Place::new("move-stamp", source, a, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        // In memory, never listed: the move doesn't go into it.
        walk(&vfs, "d").await.unwrap();
        let created = vfs
            .getattr(walk(&vfs, "top").await.unwrap())
            .await
            .unwrap()
            .mtime;
        vfs.move_base(b, &MoveLabels::default()).await.unwrap();
        for at in ["d/x", "d/y"] {
            let attr = vfs.getattr(walk(&vfs, at).await.unwrap()).await.unwrap();
            assert!(attr.mtime > created, "{at}");
        }
        assert_eq!(read(&vfs, "d/x").await.unwrap(), b"2");
    });
    place.remove();
}

#[test]
fn a_token_taken_before_a_move_stays_complete_and_names_what_the_move_changed() {
    let source = MemSource::new();
    let (a, _) = build_base(
        &source,
        &items(&[
            ("loaded/a", file(b"a")),
            ("loaded/b", file(b"b")),
            ("far/deep/c", file(b"c")),
            ("still", file(b"s")),
        ]),
    );
    let (b, _) = build_base(
        &source,
        &items(&[
            ("loaded/a", file(b"A")),
            ("loaded/b", file(b"b")),
            ("far/deep/c", file(b"C")),
            ("still", file(b"s")),
        ]),
    );
    let place = Place::new("move-journal", source, a, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let loaded = walk(&vfs, "loaded").await.unwrap();
        list(&vfs, loaded).await;
        rewrite(&vfs, "still", b"local").await;
        let token = vfs.token();

        let report = vfs.move_base(b, &MoveLabels::default()).await.unwrap();
        let since = vfs.since(token);
        assert!(since.complete);
        assert_eq!(report.token, vfs.token());
        let named: Vec<(JournalKind, &str)> = since
            .entries
            .iter()
            .map(|entry| (entry.kind.clone(), entry.path.as_str()))
            .collect();
        // A file of a directory the move went into, by its path; a directory it didn't go
        // into, for everything below it.
        assert_eq!(
            named,
            vec![
                (JournalKind::Notified, "far"),
                (JournalKind::Notified, "loaded/a")
            ]
        );

        // A status since the token sees the files the move changed against the new base.
        let since = vfs.status_since(token).await.unwrap();
        assert!(since.complete);
        assert!(since.changes.is_empty(), "{:?}", since.changes);
        // Moving again to the same base changes nothing.
        vfs.take_invalidations();
        let again = vfs.move_base(b, &MoveLabels::default()).await.unwrap();
        assert_eq!(again.token, report.token);
        assert_eq!((again.conflicts.len(), again.merged.len()), (0, 0));
        assert_eq!(vfs.take_invalidations(), Vec::new());
    });
    place.remove();
}

/// A move from a base to another that differs in a directory the workspace loaded, in one
/// it didn't, and in files at the top, one of which the workspace changed too: what the
/// report names as changed, and the journal's entries since before it, which tell whether
/// they hold everything.
fn changed_by_a_move(journal_limit: usize) -> (Vec<String>, Vec<String>, bool) {
    let source = MemSource::new();
    let mut a = vec![
        ("far/deep/c".to_owned(), file(b"c")),
        ("gone.txt".to_owned(), file(b"g")),
        ("kept".to_owned(), file(b"k")),
        ("merge.txt".to_owned(), file(b"1\n2\n3\n")),
    ];
    let mut b = vec![
        ("far/deep/c".to_owned(), file(b"C")),
        ("new.txt".to_owned(), file(b"n")),
        ("kept".to_owned(), file(b"k")),
        ("merge.txt".to_owned(), file(b"1\n2\nthree\n")),
    ];
    for n in 0..20 {
        a.push((format!("loaded/f{n:02}"), file(b"x")));
        let data: &[u8] = if n < 10 { b"y" } else { b"x" };
        b.push((format!("loaded/f{n:02}"), file(data)));
    }
    let (a, _) = build_base(&source, &a);
    let (b, _) = build_base(&source, &b);
    let options = Options {
        journal_limit,
        ..Options::default()
    };
    let place = Place::new("move-changed", source, a, options);
    let found = runtime().block_on(async {
        let vfs = place.open().await;
        let loaded = walk(&vfs, "loaded").await.unwrap();
        list(&vfs, loaded).await;
        rewrite(&vfs, "merge.txt", b"one\n2\n3\n").await;
        let token = vfs.token();
        let report = vfs.move_base(b, &MoveLabels::default()).await.unwrap();
        assert_eq!(report.merged.len(), 1);
        let since = vfs.since(token);
        let notified = since
            .entries
            .iter()
            .filter(|entry| entry.kind == JournalKind::Notified)
            .map(|entry| entry.path.as_str().to_owned())
            .collect();
        let changed = report
            .changed
            .iter()
            .map(|path| path.as_str().to_owned())
            .collect();
        (changed, notified, since.complete)
    });
    place.remove();
    found
}

#[test]
fn a_move_names_every_path_it_changed_though_the_journal_lost_them() {
    let (changed, notified, complete) = changed_by_a_move(1 << 16);
    assert!(complete);
    // The paths the journal names, in the order of their paths, each once.
    assert_eq!(changed, notified);
    let mut sorted = changed.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted, changed);
    // A file of a directory the move went into, by its path; a directory it didn't go
    // into, for everything below it.
    for path in [
        "far",
        "gone.txt",
        "loaded/f00",
        "loaded/f09",
        "merge.txt",
        "new.txt",
    ] {
        assert!(
            changed.iter().any(|named| named == path),
            "{path}: {changed:?}"
        );
    }
    for path in ["kept", "loaded/f10", "loaded", "far/deep/c"] {
        assert!(
            !changed.iter().any(|named| named == path),
            "{path}: {changed:?}"
        );
    }
    // A journal too short for them loses them; the report names them all the same.
    let (short, _, complete) = changed_by_a_move(4);
    assert!(!complete);
    assert_eq!(short, changed);
}
