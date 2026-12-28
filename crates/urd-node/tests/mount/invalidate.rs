//! What the kernel keeps of a mount, and what it is told to drop: a file changed without the
//! kernel seeing it shows its new attributes and bytes once the core's word reaches the
//! kernel, though the kernel would keep the old ones an hour.

use std::collections::BTreeMap;
use std::fs;
use std::sync::atomic::Ordering;

use urd_node::mount::{LONG_TTL, ServeOptions};
use urd_types::path::RepoPath;
use urd_vfs::{MemSource, OpenFlags, ROOT, RequestFs};

use crate::support::{BaseItem, Place, Scratch, build, can_mount, one_at_a_time, runtime};

#[test]
fn a_file_changed_behind_the_kernel_shows_its_new_bytes_once_the_kernel_is_told() {
    if !can_mount() {
        return;
    }
    assert!(
        LONG_TTL.as_secs() >= 60,
        "the test relies on the kernel keeping the base's"
    );
    let _one = one_at_a_time();
    let scratch = Scratch::new("inval");
    let source = MemSource::new();
    let kept = BTreeMap::from([(
        "notes.txt".to_owned(),
        BaseItem::File {
            exec: false,
            data: b"hello".to_vec(),
        },
    )]);
    let base = build(&source, &kept);
    let place = Place::new(&scratch.path("state"), source, base);
    let top = scratch.path("mount");
    let rt = runtime();
    let served = rt.block_on(place.serve(&top, ServeOptions::default()));
    let file = top.join("notes.txt");
    // The kernel holds the file's attributes and its pages: the base's, kept long.
    assert_eq!(fs::read(&file).unwrap(), b"hello");
    assert_eq!(fs::metadata(&file).unwrap().len(), 5);

    // A write the kernel doesn't see, as a write to a file passed through to the kernel's
    // own would be.
    let vfs = served.vfs();
    rt.block_on(async {
        let ino = vfs.lookup(ROOT, b"notes.txt").await.unwrap().attr.ino;
        let opened = vfs.open(ino, OpenFlags::read_write()).await.unwrap();
        vfs.write(ino, opened.fh, 5, b", world").await.unwrap();
        vfs.release(ino, opened.fh).await.unwrap();
        vfs.forget(ino, 1);
    });
    assert_eq!(
        fs::metadata(&file).unwrap().len(),
        5,
        "the kernel keeps what it was given"
    );

    rt.block_on(async {
        vfs.notify_changed(&RepoPath::new("notes.txt").unwrap())
            .await
            .unwrap();
        let sent = served.invalidate().await.unwrap();
        assert!(sent > 0, "the core names what is stale");
    });
    assert_eq!(fs::metadata(&file).unwrap().len(), 12);
    assert_eq!(fs::read(&file).unwrap(), b"hello, world");
    assert!(served.stats().invalidations.load(Ordering::Relaxed) > 0);

    // A move raises the kernel's epoch, where it has one, though the core names nothing
    // stale: as it does after what is stale.
    let notifier = served.notifier();
    let counted = || served.stats().invalidations.load(Ordering::Relaxed);
    let before = counted();
    assert_eq!(rt.block_on(notifier.tell(true)).unwrap(), 0);
    let raised = counted() - before;
    assert!(raised <= 1, "{raised}");
    rt.block_on(async {
        vfs.notify_changed(&RepoPath::new("notes.txt").unwrap())
            .await
            .unwrap();
    });
    let before = counted();
    let sent = rt.block_on(notifier.tell(true)).unwrap();
    assert!(sent > 0, "the core names what is stale");
    assert_eq!(counted() - before, sent as u64 + raised);
    rt.block_on(served.unmount()).unwrap();
}
