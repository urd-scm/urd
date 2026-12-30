//! A workspace whose lookups are not counted ([`Lookups::Uncounted`]), for a backend whose
//! kernel never says it forgot an inode, as an NFS client: an inode stays in memory while
//! it is in the tree or open, and one taken out of the tree, by a removal or a move of the
//! base, answers `ESTALE` where a counted one answers its last attributes until forgotten.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use crate::support;

use support::{BaseItem, MemVfs, Place, build_base, runtime};
use urd_types::id::TreeId;
use urd_vfs::{
    Errno, Lookups, MemSource, MoveLabels, OpenFlags, Options, ROOT, RenameFlags, RequestFs,
    SetAttr,
};

/// The files of `wide/`.
const WIDE: usize = 600;

/// The files of `wide/` removed.
const REMOVED: usize = 400;

fn file(data: &[u8]) -> BaseItem {
    BaseItem::File {
        exec: false,
        data: data.to_vec(),
    }
}

/// The base, and the one a move goes to: the same without `a/` and `gone.txt`.
fn bases(source: &MemSource) -> (TreeId, TreeId) {
    let mut items = vec![
        ("keep.txt".to_owned(), file(b"keep")),
        ("other.txt".to_owned(), file(b"other")),
        ("link".to_owned(), BaseItem::Link(b"keep.txt".to_vec())),
    ];
    for n in 0..WIDE {
        items.push((format!("wide/f{n:04}"), file(b"w")));
    }
    let (to, _) = build_base(source, &items);
    items.extend([
        ("a/b/c.txt".to_owned(), file(b"c")),
        ("a/d.txt".to_owned(), file(b"d")),
        ("gone.txt".to_owned(), file(b"gone")),
    ]);
    let (from, _) = build_base(source, &items);
    (from, to)
}

async fn walk(vfs: &MemVfs, path: &str) -> u64 {
    let mut ino = ROOT;
    for name in path.split('/') {
        ino = vfs.lookup(ino, name.as_bytes()).await.unwrap().attr.ino;
    }
    ino
}

fn place(what: &str, lookups: Lookups) -> Place {
    let source = MemSource::new();
    let (from, _) = bases(&source);
    let options = Options {
        lookups,
        ..Options::default()
    };
    Place::new(what, source, from, options)
}

/// Every call that names the inode `ino`, removed, answers `ESTALE`; but those that end a
/// handle.
async fn all_stale(vfs: &MemVfs, ino: u64, dir: bool, what: &str) {
    let stale = |result: Result<(), Errno>, call: &str| {
        assert_eq!(result, Err(Errno::Stale), "{what}: {call}");
    };
    stale(vfs.getattr(ino).await.map(|_| ()), "getattr");
    stale(
        vfs.setattr(
            ino,
            None,
            SetAttr {
                perm: Some(0o600),
                ..SetAttr::default()
            },
        )
        .await
        .map(|_| ()),
        "setattr",
    );
    stale(vfs.statfs(ino).await.map(|_| ()), "statfs");
    if dir {
        stale(vfs.lookup(ino, b"x").await.map(|_| ()), "lookup in it");
        stale(vfs.opendir(ino).await.map(|_| ()), "opendir");
        stale(
            vfs.mkdir(ino, b"new", 0o755).await.map(|_| ()),
            "mkdir in it",
        );
        stale(
            vfs.create(ino, b"new", 0o644, OpenFlags::read_write())
                .await
                .map(|_| ()),
            "create in it",
        );
        stale(
            vfs.symlink(ino, b"new", b"t").await.map(|_| ()),
            "symlink in it",
        );
        stale(vfs.unlink(ino, b"x").await, "unlink in it");
        stale(vfs.rmdir(ino, b"x").await, "rmdir in it");
        stale(
            vfs.rename(ino, b"x", ROOT, b"y", RenameFlags::default())
                .await,
            "rename from it",
        );
        stale(
            vfs.rename(ROOT, b"other.txt", ino, b"y", RenameFlags::default())
                .await,
            "rename into it",
        );
    } else {
        stale(
            vfs.open(ino, OpenFlags::read_only()).await.map(|_| ()),
            "open",
        );
    }
}

#[test]
fn a_node_taken_out_of_the_tree_answers_estale_when_lookups_are_not_counted() {
    for lookups in [Lookups::Counted, Lookups::Uncounted] {
        let place = place("uncounted-stale", lookups);
        let counted = lookups == Lookups::Counted;
        let what = format!("{lookups:?}");
        runtime().block_on(async {
            let vfs = place.open().await;
            let (a, b, c, d) = (
                walk(&vfs, "a").await,
                walk(&vfs, "a/b").await,
                walk(&vfs, "a/b/c.txt").await,
                walk(&vfs, "a/d.txt").await,
            );
            let (keep, gone, link) = (
                walk(&vfs, "keep.txt").await,
                walk(&vfs, "gone.txt").await,
                walk(&vfs, "link").await,
            );
            // A handle open on a file removed after.
            let held = walk(&vfs, "other.txt").await;
            let opened = vfs.open(held, OpenFlags::read_only()).await.unwrap();

            // A rename keeps the number, which still answers.
            vfs.rename(ROOT, b"keep.txt", ROOT, b"kept.txt", RenameFlags::default())
                .await
                .unwrap();
            assert_eq!(walk(&vfs, "kept.txt").await, keep, "{what}");
            assert_eq!(vfs.getattr(keep).await.unwrap().ino, keep, "{what}");
            assert_eq!(vfs.readlink(link).await.unwrap(), b"keep.txt", "{what}");

            // A removal.
            vfs.unlink(ROOT, b"gone.txt").await.unwrap();
            vfs.unlink(ROOT, b"other.txt").await.unwrap();
            vfs.unlink(ROOT, b"link").await.unwrap();
            if counted {
                assert_eq!(vfs.getattr(gone).await.unwrap().ino, gone, "{what}");
                assert_eq!(vfs.readlink(link).await.unwrap(), b"keep.txt", "{what}");
                assert_eq!(
                    vfs.read(held, opened.fh, 0, 100).await.unwrap(),
                    b"other",
                    "{what}"
                );
            } else {
                all_stale(&vfs, gone, false, &format!("{what}, gone.txt")).await;
                assert_eq!(vfs.readlink(link).await, Err(Errno::Stale), "{what}");
                assert_eq!(
                    vfs.read(held, opened.fh, 0, 100).await,
                    Err(Errno::Stale),
                    "{what}: a read through a handle on a removed file"
                );
                assert_eq!(
                    vfs.fsync(held, opened.fh, false).await,
                    Err(Errno::Stale),
                    "{what}: an fsync through it"
                );
            }
            // Ending the handle works either way.
            vfs.flush(held, opened.fh).await.unwrap();
            vfs.release(held, opened.fh).await.unwrap();

            // A move of the base that takes `a/`.
            let (_, to) = bases(&place.source);
            vfs.move_base(to, &MoveLabels::default()).await.unwrap();
            for (ino, dir, path) in [
                (a, true, "a"),
                (b, true, "a/b"),
                (c, false, "a/b/c.txt"),
                (d, false, "a/d.txt"),
            ] {
                if counted {
                    assert_eq!(vfs.getattr(ino).await.unwrap().ino, ino, "{what}: {path}");
                } else {
                    all_stale(&vfs, ino, dir, &format!("{what}, {path}")).await;
                }
            }
            assert_eq!(vfs.getattr(keep).await.unwrap().ino, keep, "{what}");
        });
        place.remove();
    }
}

#[test]
fn a_node_below_a_directory_taken_out_answers_estale_and_a_handle_on_it_too() {
    let place = place("uncounted-below", Lookups::Uncounted);
    runtime().block_on(async {
        let vfs = place.open().await;
        let a = walk(&vfs, "a").await;
        let b = walk(&vfs, "a/b").await;
        let c = walk(&vfs, "a/b/c.txt").await;
        // A directory made in the overlay, with a file in it, moved under `a/b`.
        let made = vfs.mkdir(ROOT, b"made", 0o755).await.unwrap().attr.ino;
        let (entry, opened) = vfs
            .create(made, b"f", 0o644, OpenFlags::read_write())
            .await
            .unwrap();
        let f = entry.attr.ino;
        vfs.rename(ROOT, b"made", b, b"made", RenameFlags::default())
            .await
            .unwrap();
        let dh = vfs.opendir(b).await.unwrap();
        // `a/` goes: by a removal of everything below it, then of it.
        vfs.unlink(b, b"c.txt").await.unwrap();
        vfs.unlink(made, b"f").await.unwrap();
        vfs.rmdir(b, b"made").await.unwrap();
        vfs.unlink(a, b"d.txt").await.unwrap();
        // `a/b` is empty now; the handle on it still answers.
        let mut names = Vec::new();
        vfs.readdir(b, dh, 0, false, &mut |entry| {
            names.push(entry.name.to_owned());
            true
        })
        .await
        .unwrap();
        assert!(names.is_empty(), "{names:?}");
        vfs.rmdir(a, b"b").await.unwrap();
        vfs.rmdir(ROOT, b"a").await.unwrap();
        for (ino, dir, path) in [
            (a, true, "a"),
            (b, true, "a/b"),
            (c, false, "a/b/c.txt"),
            (made, true, "a/b/made"),
            (f, false, "a/b/made/f"),
        ] {
            all_stale(&vfs, ino, dir, path).await;
        }
        assert_eq!(
            vfs.readdir(b, dh, 0, false, &mut |_| true).await,
            Err(Errno::Stale),
            "a listing through a handle on a removed directory"
        );
        assert_eq!(
            vfs.fsyncdir(b, dh, false).await,
            Err(Errno::Stale),
            "an fsyncdir through it"
        );
        assert_eq!(
            vfs.write(f, opened.fh, 0, b"x").await,
            Err(Errno::Stale),
            "a write through a handle on a removed file"
        );
        vfs.releasedir(b, dh).await.unwrap();
        vfs.release(f, opened.fh).await.unwrap();
    });
    place.remove();
}

#[test]
fn nodes_taken_out_of_the_tree_leave_memory_when_lookups_are_not_counted() {
    for lookups in [Lookups::Counted, Lookups::Uncounted] {
        let place = place("uncounted-memory", lookups);
        let what = format!("{lookups:?}");
        runtime().block_on(async {
            let vfs = place.open().await;
            let wide = walk(&vfs, "wide").await;
            // Looked up twice, by a lookup and a listing with attributes, and never
            // forgotten.
            for n in 0..WIDE {
                vfs.lookup(wide, format!("f{n:04}").as_bytes())
                    .await
                    .unwrap();
            }
            let fh = vfs.opendir(wide).await.unwrap();
            vfs.readdir(wide, fh, 0, true, &mut |_| true).await.unwrap();
            vfs.releasedir(wide, fh).await.unwrap();
            for path in ["a/b/c.txt", "a/d.txt"] {
                walk(&vfs, path).await;
            }
            let loaded = vfs.loaded_inodes();
            for n in 0..REMOVED {
                vfs.unlink(wide, format!("f{n:04}").as_bytes())
                    .await
                    .unwrap();
            }
            let (_, to) = bases(&place.source);
            // The move takes `a/`, `a/b/`, `a/b/c.txt` and `a/d.txt`.
            vfs.move_base(to, &MoveLabels::default()).await.unwrap();
            let left = vfs.loaded_inodes();
            if lookups == Lookups::Counted {
                assert!(
                    left >= loaded,
                    "{what}: the removed inodes stay until forgotten: {loaded} then {left}"
                );
            } else {
                assert!(
                    left + REMOVED + 4 <= loaded,
                    "{what}: the removed inodes went: {loaded} then {left}"
                );
            }
            // Forgetting changes nothing when lookups are not counted, and is harmless.
            vfs.forget(walk(&vfs, "keep.txt").await, 1_000_000);
            vfs.forget(wide, 1_000_000);
            let after = walk(&vfs, "wide/f0599").await;
            assert_eq!(vfs.getattr(after).await.unwrap().ino, after, "{what}");
        });
        place.remove();
    }
}
