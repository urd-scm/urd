//! The table of passthrough, against a fake helper: what each open is answered, which
//! requests the helper gets, and when.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests write the backing files on the disk, and race a release on a thread"
)]

use std::path::PathBuf;
use std::sync::atomic::AtomicU32;

use urd_privhelper::fake::{Fake, Got, Step};
use urd_privhelper::protocol::{Refusal, Request, Response};

use super::*;

/// A file of `len` bytes, of its own, removed when dropped.
struct File(PathBuf);

impl File {
    fn new(len: usize) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "urd-passthrough-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, vec![7u8; len]).unwrap();
        Self(path)
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A helper that registers every file, ids from 1, and gives each back.
fn helper() -> (Arc<HelperLink>, Fake) {
    let mut next = 0;
    let (client, fake) = Fake::serve(move |request| match request {
        Request::BackingOpen { .. } => {
            next += 1;
            Step::answer(Response::BackingOpened { id: next })
        }
        _ => Step::answer(Response::Done),
    });
    (HelperLink::from_client(client), fake)
}

/// What the helper was asked: `open` for a registration, `close <id>` for one given back.
fn asked(fake: &Fake) -> Vec<String> {
    fake.got()
        .into_iter()
        .map(|Got { request, fds }| match request {
            Request::BackingOpen { handle: 9 } => {
                assert_eq!(fds, 1, "the file goes with a registration");
                "open".to_owned()
            }
            Request::BackingClose { handle: 9, id } => format!("close {id}"),
            other => panic!("{other:?}"),
        })
        .collect()
}

fn table(link: Arc<HelperLink>) -> Passthrough {
    Passthrough::new(link, 9, 1000).with_wait(Duration::from_millis(20))
}

#[test]
fn a_large_file_opened_to_read_is_passed_through_once_per_inode() {
    let (link, fake) = helper();
    let pt = table(link);
    let big = File::new(4000);
    assert_eq!(
        pt.opened(5, 1, false, Some(&big.0), Some(4000)),
        Decision::Through(1)
    );
    assert_eq!(
        pt.opened(5, 2, false, Some(&big.0), Some(4000)),
        Decision::Through(1)
    );
    assert_eq!(asked(&fake), ["open"]);
    pt.released(1);
    pt.released(2);
    // Kept for the next open, which needs no registration.
    assert_eq!(asked(&fake), ["open"]);
    assert_eq!(
        pt.opened(5, 3, false, Some(&big.0), Some(4000)),
        Decision::Through(1)
    );
    pt.released(3);
    // Given back once the kernel forgets the inode.
    pt.forgotten(5);
    assert_eq!(asked(&fake), ["open", "close 1"]);
    assert_eq!(pt.stats().opens.load(Ordering::Relaxed), 3);
    assert_eq!(pt.stats().registered.load(Ordering::Relaxed), 1);
    assert_eq!(pt.stats().closed.load(Ordering::Relaxed), 1);
}

#[test]
fn small_files_and_files_without_a_backing_file_are_the_daemon_s() {
    let (link, fake) = helper();
    let pt = table(link);
    let small = File::new(10);
    assert_eq!(
        pt.opened(5, 1, false, Some(&small.0), Some(999)),
        Decision::Plain
    );
    assert_eq!(pt.opened(6, 2, false, None, Some(5000)), Decision::Plain);
    assert_eq!(
        pt.opened(7, 3, false, Some(&small.0), None),
        Decision::Plain
    );
    assert_eq!(asked(&fake), Vec::<String>::new());
}

#[test]
fn the_least_recently_used_backing_files_without_opens_are_given_back() {
    let (link, fake) = helper();
    let pt = table(link).with_idle(1);
    let (a, b) = (File::new(2000), File::new(2000));
    assert_eq!(
        pt.opened(5, 1, false, Some(&a.0), Some(2000)),
        Decision::Through(1)
    );
    assert_eq!(
        pt.opened(6, 2, false, Some(&b.0), Some(2000)),
        Decision::Through(2)
    );
    pt.released(1);
    assert_eq!(asked(&fake), ["open", "open"]);
    pt.released(2);
    assert_eq!(asked(&fake), ["open", "open", "close 1"]);
    // The inode whose file was given back registers it again.
    assert_eq!(
        pt.opened(5, 3, false, Some(&a.0), Some(2000)),
        Decision::Through(3)
    );
}

#[test]
fn a_write_waits_for_the_opens_passed_through_then_is_refused() {
    let (link, fake) = helper();
    let pt = table(link);
    let big = File::new(4000);
    assert_eq!(
        pt.opened(5, 1, false, Some(&big.0), Some(4000)),
        Decision::Through(1)
    );
    assert!(!pt.begin_write(5));
    assert_eq!(pt.stats().busy.load(Ordering::Relaxed), 1);
    // Another inode is no matter.
    assert!(pt.begin_write(6));
    assert_eq!(pt.opened(6, 2, true, None, None), Decision::Plain);
    // Once the reader is released, the write opens, and the backing file goes: the write
    // moves the content to another file.
    pt.released(1);
    assert!(pt.begin_write(5));
    assert_eq!(asked(&fake), ["open", "close 1"]);
    assert_eq!(pt.opened(5, 3, true, None, None), Decision::Plain);
    // While it is open, reads are the daemon's, whatever their size.
    assert_eq!(
        pt.opened(5, 4, false, Some(&big.0), Some(4000)),
        Decision::Plain
    );
    pt.released(3);
    pt.released(4);
    // Then passed through again.
    assert_eq!(
        pt.opened(5, 5, false, Some(&big.0), Some(4000)),
        Decision::Through(2)
    );
}

#[test]
fn a_release_that_comes_while_a_write_waits_lets_it_open() {
    let (link, _fake) = helper();
    let pt = Arc::new(table(link).with_wait(Duration::from_secs(30)));
    let big = File::new(4000);
    assert_eq!(
        pt.opened(5, 1, false, Some(&big.0), Some(4000)),
        Decision::Through(1)
    );
    let releasing = Arc::clone(&pt);
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        releasing.released(1);
    });
    // Waits for the release, not for the whole wait.
    assert!(pt.begin_write(5));
    thread.join().unwrap();
}

#[test]
fn a_write_under_way_keeps_reads_with_the_daemon_until_it_ends() {
    let (link, fake) = helper();
    let pt = table(link);
    let big = File::new(4000);
    assert!(pt.begin_write(5));
    assert_eq!(
        pt.opened(5, 1, false, Some(&big.0), Some(4000)),
        Decision::Plain
    );
    pt.released(1);
    // A truncation ended: reads are passed through again.
    pt.write_ended(5);
    assert_eq!(
        pt.opened(5, 2, false, Some(&big.0), Some(4000)),
        Decision::Through(1)
    );
    assert_eq!(asked(&fake), ["open"]);
    // A file made is the daemon's.
    pt.created(8, 3);
    assert_eq!(
        pt.opened(8, 4, false, Some(&big.0), Some(4000)),
        Decision::Plain
    );
}

#[test]
fn a_content_moved_under_opens_passed_through_is_refused_to_new_ones() {
    let (link, fake) = helper();
    let pt = table(link);
    let (old, new) = (File::new(4000), File::new(4000));
    assert_eq!(
        pt.opened(5, 1, false, Some(&old.0), Some(4000)),
        Decision::Through(1)
    );
    assert_eq!(
        pt.opened(5, 2, false, Some(&new.0), Some(4000)),
        Decision::Busy
    );
    pt.released(1);
    // Without opens, the old file goes and the new one is registered.
    assert_eq!(
        pt.opened(5, 3, false, Some(&new.0), Some(4000)),
        Decision::Through(2)
    );
    assert_eq!(asked(&fake), ["open", "close 1", "open"]);
}

#[test]
fn a_kernel_without_passthrough_turns_it_off() {
    let (client, fake) = Fake::scripted(vec![Step::answer(Response::Unsupported {
        detail: "no passthrough".to_owned(),
    })]);
    let pt = table(HelperLink::from_client(client));
    let big = File::new(4000);
    assert_eq!(
        pt.opened(5, 1, false, Some(&big.0), Some(4000)),
        Decision::Plain
    );
    assert!(!pt.is_on());
    assert_eq!(
        pt.opened(6, 2, false, Some(&big.0), Some(4000)),
        Decision::Plain
    );
    assert_eq!(fake.got().len(), 1);
    assert_eq!(pt.stats().failed.load(Ordering::Relaxed), 1);
}

#[test]
fn a_refused_file_is_the_daemon_s_and_passthrough_stays_on() {
    let (client, _fake) = Fake::scripted(vec![
        Step::answer(Response::Refused {
            reason: Refusal::FileSystem,
            detail: "on nfs".to_owned(),
        }),
        Step::answer(Response::BackingOpened { id: 4 }),
    ]);
    let pt = table(HelperLink::from_client(client));
    let big = File::new(4000);
    assert_eq!(
        pt.opened(5, 1, false, Some(&big.0), Some(4000)),
        Decision::Plain
    );
    assert!(pt.is_on());
    assert_eq!(
        pt.opened(6, 2, false, Some(&big.0), Some(4000)),
        Decision::Through(4)
    );
}

#[test]
fn a_helper_that_dies_turns_passthrough_off() {
    let (client, _fake) = Fake::scripted(vec![Step::Die]);
    let link = HelperLink::from_client(client);
    let pt = table(Arc::clone(&link));
    let big = File::new(4000);
    assert_eq!(
        pt.opened(5, 1, false, Some(&big.0), Some(4000)),
        Decision::Plain
    );
    assert!(!pt.is_on());
    assert!(!link.is_open());
    // The open it served is released as any other.
    pt.released(1);
    assert!(pt.begin_write(5));
}

#[test]
fn a_file_that_does_not_open_is_the_daemon_s() {
    let (link, fake) = helper();
    let pt = table(link);
    let gone = std::env::temp_dir().join("urd-passthrough-never-made");
    assert_eq!(
        pt.opened(5, 1, false, Some(&gone), Some(4000)),
        Decision::Plain
    );
    assert_eq!(asked(&fake), Vec::<String>::new());
    assert!(pt.is_on());
}
