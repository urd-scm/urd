//! A restart of the server: file handles stay good on the same port, what was answered
//! outlives a crash, and the write verifier names the start.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests and their helpers, which panic on a failure"
)]

use crate::support;

use support::client::{How, Set};
use support::{Place, USER, connect, file, runtime};
use urd_nfs::Options;
use urd_nfs::proto::{NFS_PROGRAM, Status, procs};
use urd_nfs::xdr::Enc;

#[test]
fn handles_stay_good_across_a_restart_on_the_same_port() {
    let place = Place::new("restart", &[file("d/a", b"base"), file("b", b"b")]);
    runtime().block_on(async {
        let running = place.start(1, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();
        let (_, d) = client.walk(&top, "d").await.unwrap();
        let d = d.unwrap();
        let a = client.find(&d, "a").await;
        let (status, made, _) = client
            .create(&d, b"made", How::Guarded { mode: 0o644 })
            .await
            .unwrap();
        assert_eq!(status, 0);
        let made = made.unwrap();
        assert_eq!(client.write(&made, 0, b"new", 2).await.unwrap().0, 0);
        let port = running.stop().await;

        let running = place.start_on(port, 2, Options::new(USER)).await;
        let mut client = connect(&running.env, port).await;
        assert_eq!(client.read_all(&a, 4096).await.unwrap(), b"base");
        assert_eq!(client.read_all(&made, 4096).await.unwrap(), b"new");
        assert_eq!(client.getattr(&d).await.unwrap().0, 0);
        assert_eq!(client.find(&d, "made").await, made);
        assert_eq!(client.mount().await.unwrap(), top);
        running.stop().await;
    });
    place.remove();
}

#[test]
fn a_crash_loses_no_change_that_was_answered() {
    let place = Place::new("crash", &[file("d/a", b"base"), file("b", b"bbbb")]);
    runtime().block_on(async {
        let running = place.start(1, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();
        let d = client.find(&top, "d").await;
        let b = client.find(&top, "b").await;

        // Names and attributes: each answered once it outlives a crash.
        let (status, sub, _) = client.mkdir(&top, b"sub", 0o755).await.unwrap();
        assert_eq!(status, 0);
        let sub = sub.unwrap();
        let (status, made, _) = client
            .create(&sub, b"made", How::Guarded { mode: 0o600 })
            .await
            .unwrap();
        assert_eq!(status, 0);
        let made = made.unwrap();
        assert_eq!(client.rename(&d, b"a", &sub, b"moved").await.unwrap(), 0);
        let (status, link, _) = client.symlink(&top, b"ln", b"sub/made").await.unwrap();
        assert_eq!(status, 0);
        let link = link.unwrap();
        let (status, _) = client
            .setattr(
                &b,
                Set {
                    mode: Some(0o640),
                    size: Some(2),
                    ..Set::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(status, 0);
        assert_eq!(client.remove(&top, b"b").await.unwrap(), 0);

        // Content: durable once committed, or written stable.
        let (status, _, committed, verifier) =
            client.write(&made, 0, b"committed", 0).await.unwrap();
        assert_eq!((status, committed, verifier), (0, 0, 1));
        assert_eq!(client.commit(&made).await.unwrap(), (0, 1));
        let moved = client.find(&sub, "moved").await;
        assert_eq!(client.write(&moved, 4, b"+stable", 2).await.unwrap().2, 2);
        let port = running.crash().await;

        let running = place.start_on(port, 2, Options::new(USER)).await;
        let mut client = connect(&running.env, port).await;
        assert_eq!(client.read_all(&made, 4096).await.unwrap(), b"committed");
        assert_eq!(client.read_all(&moved, 4096).await.unwrap(), b"base+stable");
        assert_eq!(client.find(&sub, "moved").await, moved);
        assert_eq!(
            client.readlink(&link).await.unwrap(),
            (0, b"sub/made".to_vec())
        );
        let (status, attr) = client.getattr(&made).await.unwrap();
        assert_eq!((status, attr.unwrap().mode), (0, 0o600));
        assert_eq!(
            client.lookup(&d, b"a").await.unwrap().0,
            Status::NoEnt.code()
        );
        assert_eq!(client.getattr(&b).await.unwrap().0, Status::Stale.code());
        // A COMMIT after the crash answers the new verifier: a client sends again what it
        // wrote unstable before.
        assert_eq!(client.commit(&made).await.unwrap(), (0, 2));
        running.stop().await;
    });
    place.remove();
}

#[test]
fn many_calls_in_flight_on_one_connection_are_all_answered() {
    let place = Place::new("pipeline", &[file("f", b"")]);
    runtime().block_on(async {
        let running = place.start(1, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();
        let f = client.find(&top, "f").await;
        let chunk = vec![b'x'; 64 << 10];
        // Sent at once, without waiting for an answer: the writes, then GETATTRs.
        let mut xids = std::collections::BTreeSet::new();
        for n in 0..64u64 {
            let mut args = Enc::with_capacity(chunk.len() + 64);
            args.opaque(&f)
                .u64(n * (64 << 10))
                .u32(64 << 10)
                .u32(0)
                .opaque(&chunk);
            let record = client.record(NFS_PROGRAM, 3, procs::WRITE, args.as_bytes());
            xids.insert(record[..4].to_vec());
            client.send(&record).await.unwrap();
            let mut args = Enc::new();
            args.opaque(&top);
            let record = client.record(NFS_PROGRAM, 3, procs::GETATTR, args.as_bytes());
            xids.insert(record[..4].to_vec());
            client.send(&record).await.unwrap();
        }
        while !xids.is_empty() {
            let reply = client.receive().await.unwrap();
            assert!(
                xids.remove(&reply[..4]),
                "an answer to a call not made, or twice"
            );
            assert_eq!(reply[4..8], 1u32.to_be_bytes(), "a reply");
            assert_eq!(reply[20..28], [0; 8], "accepted, and done");
        }
        assert_eq!(client.commit(&f).await.unwrap(), (0, 1));
        let (_, attr) = client.getattr(&f).await.unwrap();
        assert_eq!(attr.unwrap().size, 64 * (64 << 10));
        let all = client.read_all(&f, 1 << 20).await.unwrap();
        assert!(all.len() == 4 << 20 && all.iter().all(|byte| *byte == b'x'));
        running.stop().await;
    });
    place.remove();
}
