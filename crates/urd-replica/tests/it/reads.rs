//! Reads: hedged after the delay, falling through on absence, repairing an owner that lacked
//! a copy, and refusing a copy that does not hash to its id.

use std::sync::Arc;
use std::time::Duration;

use crate::support::{Cluster, Object, in_sim, repo, settle};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_replica::Config;
use urd_store::{Namespace, ObjectBackend};

/// Stores `object` on the nodes `on` alone, directly.
async fn put_on(cluster: &Cluster, on: &[urd_replica::NodeId], object: &Object) {
    let frame: Arc<[u8]> = whole(object).into();
    for &n in on {
        let answers = cluster
            .node(n)
            .put(
                &repo(),
                Namespace::PUBLIC,
                std::slice::from_ref(&frame),
                None,
            )
            .await
            .unwrap();
        answers[0].clone().unwrap();
    }
}

/// A frame of `object`, whole.
fn whole(object: &Object) -> Vec<u8> {
    let frame = urd_types::frame::Frame {
        id: object.id,
        tag: object.ty.tag(),
        codec: urd_types::frame::Codec::None,
        raw_len: u32::try_from(object.bytes.len()).unwrap(),
        payload: &object.bytes,
    };
    let mut out = Vec::new();
    urd_types::frame::encode(&frame, &mut out).unwrap();
    out
}

#[test]
fn a_read_of_a_slow_owner_is_hedged_to_the_next_after_the_delay() {
    in_sim(11, |env| async move {
        let cluster = Cluster::start(&env, 3, 3).await;
        let store = cluster.store(Config::default());
        let object = Object::numbered(11, 4096);
        store
            .put(object.ty, object.id, object.bytes.clone())
            .await
            .unwrap();
        let placed = Cluster::placed(&store, object.id);
        cluster
            .board
            .slow(placed.owners[0], Duration::from_millis(50));
        for _ in 0..20 {
            let start = tokio::time::Instant::now();
            let got = store.get(object.id).await.unwrap().unwrap();
            assert_eq!(got.bytes, object.bytes);
            let took = start.elapsed();
            assert!(took <= Duration::from_millis(5), "a read took {took:?}");
        }
    });
}

#[test]
fn an_owner_known_to_be_slow_is_gone_around_at_once() {
    in_sim(12, |env| async move {
        let cluster = Cluster::start(&env, 3, 3).await;
        let store = cluster.store(Config::default());
        let object = Object::numbered(12, 4096);
        store
            .put(object.ty, object.id, object.bytes.clone())
            .await
            .unwrap();
        let placed = Cluster::placed(&store, object.id);
        cluster
            .board
            .slow(placed.owners[0], Duration::from_millis(50));
        // Long enough for the late answers of the slow owner to be noted.
        for _ in 0..40 {
            store.get(object.id).await.unwrap().unwrap();
        }
        settle().await;
        for _ in 0..20 {
            let start = tokio::time::Instant::now();
            let got = store.get(object.id).await.unwrap().unwrap();
            assert_eq!(got.bytes, object.bytes);
            // Less than the longest wait for the slow owner: the simulation's clock moves
            // by a millisecond at a time, and a read takes one.
            let took = start.elapsed();
            assert!(took < Config::default().hedge_high, "a read took {took:?}");
        }
    });
}

#[test]
fn a_read_falls_through_an_owner_that_lacks_the_object_and_repairs_it() {
    in_sim(12, |env| async move {
        let cluster = Cluster::start(&env, 3, 3).await;
        let store = cluster.store(Config::default());
        let object = Object::numbered(12, 300);
        let placed = Cluster::placed(&store, object.id);
        put_on(&cluster, &placed.owners[1..], &object).await;
        assert!(store.has(object.id).await.unwrap());
        let got = store.get(object.id).await.unwrap().unwrap();
        assert_eq!((got.ty, got.bytes), (object.ty, object.bytes.clone()));
        settle().await;
        let holders = cluster.holders(Namespace::PUBLIC, object.id).await;
        assert!(
            holders.contains(&placed.owners[0]),
            "not repaired: {holders:?}"
        );
    });
}

#[test]
fn a_read_asks_the_fallbacks_when_no_owner_holds_the_object() {
    in_sim(13, |env| async move {
        let cluster = Cluster::start(&env, 5, 5).await;
        let store = cluster.store(Config::default());
        let object = Object::numbered(13, 300);
        let placed = Cluster::placed(&store, object.id);
        put_on(&cluster, &placed.fallbacks[1..], &object).await;
        let got = store.get(object.id).await.unwrap().unwrap();
        assert_eq!(got.bytes, object.bytes);
        assert_eq!(
            store
                .has_many_in(Namespace::PUBLIC, &[object.id])
                .await
                .unwrap(),
            [true]
        );
    });
}

#[test]
fn an_object_nowhere_is_absent_unless_too_many_nodes_do_not_answer() {
    in_sim(14, |env| async move {
        let cluster = Cluster::start(&env, 3, 3).await;
        let store = cluster.store(Config::default());
        let object = Object::numbered(14, 300);
        assert_eq!(store.get(object.id).await.unwrap(), None);
        assert!(!store.has(object.id).await.unwrap());
        let placed = Cluster::placed(&store, object.id);
        // One node not answering: the two others would hold an acknowledged object.
        cluster.down(placed.owners[0]);
        assert_eq!(store.get(object.id).await.unwrap(), None);
        // Two: it may be on them.
        cluster.down(placed.owners[1]);
        assert!(store.get(object.id).await.is_err());
        assert!(store.has(object.id).await.is_err());
        assert!(
            store
                .has_many_in(Namespace::PUBLIC, &[object.id])
                .await
                .is_err()
        );
    });
}

#[test]
fn a_damaged_copy_is_refused_and_the_read_answered_from_another() {
    in_sim(15, |env| async move {
        let cluster = Cluster::start(&env, 3, 3).await;
        let store = cluster.store(Config::default());
        let object = Object::numbered(15, 300);
        store
            .put(object.ty, object.id, object.bytes.clone())
            .await
            .unwrap();
        settle().await;
        let placed = Cluster::placed(&store, object.id);
        cluster.board.damage(placed.owners[0], 1);
        let got = store.get(object.id).await.unwrap().unwrap();
        assert_eq!(got.bytes, object.bytes);
        let frame = store.frame(object.id).await.unwrap().unwrap();
        assert_eq!(frame, whole(&object));
    });
}

#[test]
fn a_copy_damaged_on_disk_is_refused_and_repaired_from_another() {
    in_sim(16, |env| async move {
        let cluster = Cluster::start(&env, 3, 3).await;
        let store = cluster.store(Config::default());
        // Random bytes: stored as they are, not compressed, so that the damage is in them.
        let object = Object::numbered(16, 3000);
        store
            .put(object.ty, object.id, object.bytes.clone())
            .await
            .unwrap();
        settle().await;
        let first = Cluster::placed(&store, object.id).owners[0];
        // Closed, so that the node knows its copy from its index alone, and checks it.
        cluster.node(first).close().await;
        damage_segments(&env, first.get(), &object.bytes);
        let mine = cluster
            .node(first)
            .get(&repo(), Namespace::PUBLIC, &[object.id])
            .await
            .unwrap();
        assert!(
            mine[0].is_err(),
            "the damage went unseen: {:?}",
            mine[0].as_ref().map(|f| f.as_ref().map(Vec::len))
        );

        let got = store.get(object.id).await.unwrap().unwrap();
        assert_eq!(got.bytes, object.bytes);
        settle().await;
        let mine = cluster
            .node(first)
            .get(&repo(), Namespace::PUBLIC, &[object.id])
            .await
            .unwrap();
        assert!(
            matches!(mine[0], Ok(Some(_))),
            "not repaired: {:?}",
            mine[0].as_ref().map(|f| f.as_ref().map(Vec::len))
        );
    });
}

/// Changes a byte of `bytes` where the segments of node `n` hold them.
fn damage_segments<E: Env>(env: &E, n: u64, bytes: &[u8]) {
    let dir = std::path::PathBuf::from(format!("/nodes/n{n}/repos/{}/objects", repo()));
    let needle = &bytes[100..132];
    for entry in env.fs().read_dir(&dir).unwrap() {
        let path = dir.join(&entry.name);
        let file = env.fs().open(&path, &OpenOptions::read_write()).unwrap();
        let len = usize::try_from(file.len().unwrap()).unwrap();
        let mut content = vec![0; len];
        file.read_exact_at(&mut content, 0).unwrap();
        if let Some(at) = content.windows(needle.len()).position(|w| w == needle) {
            file.write_all_at(&[content[at] ^ 0xff], u64::try_from(at).unwrap())
                .unwrap();
            file.sync_data().unwrap();
            return;
        }
    }
    panic!("the object is in no segment of node {n}");
}

/// An object of a type this version does not know, as nodes of a newer version send it
/// during a rolling upgrade: not damage. A read says what it is, and writes nothing back.
#[test]
fn a_frame_of_a_newer_type_is_not_damage() {
    in_sim(16, |env| async move {
        let cluster = Cluster::start(&env, 3, 3).await;
        let store = cluster.store(Config::default());
        let object = Object::numbered(16, 300);
        store
            .put(object.ty, object.id, object.bytes.clone())
            .await
            .unwrap();
        settle().await;
        let placed = Cluster::placed(&store, object.id);
        for &owner in &placed.owners {
            cluster.board.newer(owner, true);
        }
        let read = store.get(object.id).await;
        let said = format!("{read:?}");
        assert!(said.contains("does not know"), "{said}");
        // Nothing was written back: each owner holds the copy it held.
        for &owner in &placed.owners {
            cluster.board.newer(owner, false);
        }
        assert_eq!(cluster.holders(Namespace::PUBLIC, object.id).await.len(), 3);
    });
}
