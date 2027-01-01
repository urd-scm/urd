//! Writes to a quorum: answered once `W` copies are durable, failed with fewer, sent to a
//! fallback with a hint when an owner can't take them, and the hints handed back.

use std::time::Duration;

use crate::support::{Cluster, Object, in_sim, node, settle};
use urd_replica::Config;
use urd_store::{Namespace, ObjectBackend, Put, SetOnce, StoreError};

#[test]
fn an_acknowledged_write_with_one_owner_down_is_on_w_nodes() {
    in_sim(1, |env| async move {
        let cluster = Cluster::start(&env, 3, 3).await;
        let store = cluster.store(Config::default());
        for n in 0..12 {
            let object = Object::numbered(n, 100);
            let placed = Cluster::placed(&store, object.id);
            let down = placed.owners[usize::try_from(n % 3).unwrap()];
            cluster.down(down);
            let put = store.put(object.ty, object.id, object.bytes.clone()).await;
            assert_eq!(put.unwrap(), Put::Stored, "object {n}, {down} down");
            let holders = cluster.holders(Namespace::PUBLIC, object.id).await;
            assert!(
                holders.len() >= 2,
                "object {n}, {down} down: held by {holders:?}"
            );
            assert!(!holders.contains(&down));
            cluster.up(down);
        }
    });
}

#[test]
fn a_write_with_two_owners_down_and_no_other_node_fails() {
    in_sim(2, |env| async move {
        let cluster = Cluster::start(&env, 3, 3).await;
        let store = cluster.store(Config::default());
        let object = Object::numbered(1, 100);
        let placed = Cluster::placed(&store, object.id);
        // The first owner up, the two others down: one copy is not enough.
        cluster.down(placed.owners[1]);
        cluster.down(placed.owners[2]);
        let put = store.put(object.ty, object.id, object.bytes.clone()).await;
        assert!(matches!(put, Err(StoreError::Failed(_))), "{put:?}");
        let set = store.set_record(b"key".to_vec(), b"value".to_vec()).await;
        assert!(matches!(set, Err(StoreError::Failed(_))), "{set:?}");
    });
}

#[test]
fn a_write_an_owner_cannot_take_goes_to_a_fallback_and_is_handed_back() {
    in_sim(3, |env| async move {
        let cluster = Cluster::start(&env, 5, 5).await;
        let store = cluster.store(Config::default());
        let object = Object::numbered(3, 100);
        let placed = Cluster::placed(&store, object.id);
        let (down, fallback) = (placed.owners[1], placed.fallbacks[0]);
        cluster.down(down);
        let written = store
            .write(
                Namespace::PUBLIC,
                object.ty,
                object.id,
                object.bytes.clone(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(written.put, Put::Stored);
        // Every copy made lands, the hinted one included, with the calls left running.
        settle().await;
        let holders = cluster.holders(Namespace::PUBLIC, object.id).await;
        let mut expected = vec![placed.owners[0], placed.owners[2], fallback];
        expected.sort();
        assert_eq!(holders, expected);
        assert_eq!(cluster.hints().await, 1);
        assert_eq!(
            cluster
                .node(fallback)
                .hints()
                .await
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            [(down, 1)]
        );

        // The owner back, the handoff gives the object back, and deletes the hint.
        cluster.up(down);
        cluster.hand_off().await;
        assert!(
            cluster
                .holders(Namespace::PUBLIC, object.id)
                .await
                .contains(&down)
        );
        assert_eq!(cluster.hints().await, 0);
    });
}

#[test]
fn records_an_owner_cannot_take_stay_on_the_other_owners_until_a_read_repairs_it() {
    in_sim(4, |env| async move {
        let cluster = Cluster::start(&env, 5, 5).await;
        let store = cluster.store(Config::default());
        let key = b"record".to_vec();
        let owners = store.placement().place(
            &crate::support::repo(),
            urd_replica::Key::Record(&key),
            3,
            2,
        );
        cluster.down(owners.owners[0]);
        let set = store.set_records(vec![(key.clone(), b"v".to_vec())]).await;
        assert_eq!(set.unwrap(), [SetOnce::Stored]);
        settle().await;
        // On the two owners that answered, and on no fallback, with no hint.
        let mut holders: Vec<_> = cluster
            .record_holders(&key)
            .await
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        holders.sort();
        let mut up = owners.owners[1..].to_vec();
        up.sort();
        assert_eq!(holders, up, "{owners:?}");
        assert_eq!(cluster.hints().await, 0);
        // Back, the owner lacks it until a read finds it on the two others.
        cluster.up(owners.owners[0]);
        assert_eq!(store.record(&key).await.unwrap(), Some(b"v".to_vec()));
        settle().await;
        let holders = cluster.record_holders(&key).await;
        assert!(
            holders.iter().any(|(n, _)| *n == owners.owners[0]),
            "{holders:?}"
        );
    });
}

#[test]
fn a_write_answers_once_w_copies_are_durable_without_waiting_for_a_silent_owner() {
    in_sim(5, |env| async move {
        let cluster = Cluster::start(&env, 3, 3).await;
        let config = Config {
            timeout: Duration::from_secs(10),
            ..Config::default()
        };
        let store = cluster.store(config);
        let object = Object::numbered(5, 100);
        let placed = Cluster::placed(&store, object.id);
        cluster.silence(placed.owners[2]);
        let start = tokio::time::Instant::now();
        let put = store.put(object.ty, object.id, object.bytes.clone()).await;
        assert_eq!(put.unwrap(), Put::Stored);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
    });
}

#[test]
fn a_second_write_of_an_object_says_it_was_there() {
    in_sim(6, |env| async move {
        let cluster = Cluster::start(&env, 5, 3).await;
        let store = cluster.store(Config::default());
        for n in 0..8 {
            let object = Object::numbered(n, 64);
            let first = store.put(object.ty, object.id, object.bytes.clone()).await;
            let again = store.put(object.ty, object.id, object.bytes.clone()).await;
            assert_eq!(
                (first.unwrap(), again.unwrap()),
                (Put::Stored, Put::AlreadyThere)
            );
        }
    });
}

#[test]
fn a_write_to_a_single_node_is_durable_there() {
    in_sim(7, |env| async move {
        let cluster = Cluster::start(&env, 1, 1).await;
        let store = cluster.store(Config::default());
        let object = Object::numbered(7, 64);
        let put = store.put(object.ty, object.id, object.bytes.clone()).await;
        assert_eq!(put.unwrap(), Put::Stored);
        assert_eq!(
            cluster.holders(Namespace::PUBLIC, object.id).await,
            [node(1)]
        );
        cluster.down(node(1));
        let put = store.put(object.ty, object.id, object.bytes.clone()).await;
        assert!(put.is_err(), "{put:?}");
    });
}
