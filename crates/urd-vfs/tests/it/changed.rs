//! Which inodes changed, as a backend asks to let the kernel keep the base's entries
//! longer than the changed ones.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use crate::support;

use support::{BaseItem, Place, build_base, runtime};
use urd_vfs::{MemSource, OpenFlags, Options, ROOT, RequestFs, SetAttr};

#[test]
fn an_inode_is_changed_once_the_overlay_owns_it_and_the_base_s_are_not() {
    let source = MemSource::new();
    let items = vec![
        (
            "a/b.txt".to_owned(),
            BaseItem::File {
                exec: false,
                data: b"b".to_vec(),
            },
        ),
        (
            "c.txt".to_owned(),
            BaseItem::File {
                exec: false,
                data: b"c".to_vec(),
            },
        ),
    ];
    let (base, _) = build_base(&source, &items);
    let place = Place::new("changed", source, base, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let a = vfs.lookup(ROOT, b"a").await.unwrap().attr.ino;
        let b = vfs.lookup(a, b"b.txt").await.unwrap().attr.ino;
        let c = vfs.lookup(ROOT, b"c.txt").await.unwrap().attr.ino;
        for ino in [a, b, c] {
            assert!(!vfs.is_changed(ino), "{ino} before any change");
        }
        // The overlay holds the top directory from the start.
        assert!(vfs.is_changed(ROOT));
        // An inode the core never gave holds no change.
        assert!(!vfs.is_changed(u64::MAX / 2));
        let opened = vfs.open(b, OpenFlags::read_write()).await.unwrap();
        vfs.write(b, opened.fh, 0, b"B").await.unwrap();
        vfs.release(b, opened.fh).await.unwrap();
        // The file, and every directory above it.
        for ino in [b, a, ROOT] {
            assert!(vfs.is_changed(ino), "{ino} after a write below");
        }
        assert!(!vfs.is_changed(c), "a file beside");
        vfs.setattr(
            c,
            None,
            SetAttr {
                perm: Some(0o600),
                ..SetAttr::default()
            },
        )
        .await
        .unwrap();
        assert!(vfs.is_changed(c), "a file whose mode changed");
        drop(vfs);
        // After a reopen, from the overlay's records.
        let vfs = place.open().await;
        let a = vfs.lookup(ROOT, b"a").await.unwrap().attr.ino;
        let b = vfs.lookup(a, b"b.txt").await.unwrap().attr.ino;
        assert!(vfs.is_changed(b) && vfs.is_changed(a));
        drop(vfs);
    });
    place.remove();
}
