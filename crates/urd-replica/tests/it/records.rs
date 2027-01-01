//! Records: set once on `W` owners, a conflict raised whoever holds the other value, and
//! the records of one call durable in their order across owners, wherever the writer stops.

use std::time::Duration;

use crate::support::{Cluster, in_sim, repo, settle};
use urd_replica::{Bug, Config, Key, NodeId, Placement};
use urd_store::{ObjectBackend, SetOnce, StoreError};

/// The owners of the record `key`, in their order.
fn owners(placement: &Placement, key: &[u8]) -> Vec<NodeId> {
    placement.place(&repo(), Key::Record(key), 3, 2).owners
}

#[test]
fn a_record_is_set_once_on_w_owners() {
    in_sim(31, |env| async move {
        let cluster = Cluster::start(&env, 5, 3).await;
        let store = cluster.store(Config::default());
        let key = b"set once".to_vec();
        let set = store.set_record(key.clone(), b"one".to_vec()).await;
        assert_eq!(set.unwrap(), SetOnce::Stored);
        let holders = cluster.record_holders(&key).await;
        assert!(holders.len() >= 2, "{holders:?}");
        let again = store.set_record(key.clone(), b"one".to_vec()).await;
        assert_eq!(again.unwrap(), SetOnce::Same);
        let other = store.set_record(key.clone(), b"two".to_vec()).await;
        assert!(
            matches!(&other, Err(StoreError::RecordConflict { key: k, existing }) if *k == key && existing == b"one"),
            "{other:?}"
        );
        settle().await;
        let holders = cluster.record_holders(&key).await;
        assert_eq!(holders.len(), 3, "{holders:?}");
        assert!(holders.iter().all(|(_, value)| value == b"one"));
    });
}

#[test]
fn another_value_held_by_the_decider_is_a_conflict() {
    in_sim(32, |env| async move {
        let cluster = Cluster::start(&env, 3, 3).await;
        let store = cluster.store(Config::default());
        let key = b"planted".to_vec();
        let mut owners = owners(&store.placement(), &key);
        owners.sort();
        // Another value, set on the decider alone, as a writer that stopped left it.
        let planted = vec![(key.clone(), b"theirs".to_vec())];
        let on = cluster.node(owners[0]);
        on.set_records(&repo(), planted, None).await.unwrap();
        let records = vec![
            (b"before".to_vec(), b"b".to_vec()),
            (key.clone(), b"mine".to_vec()),
        ];
        let set = store.set_records(records).await;
        assert!(
            matches!(&set, Err(StoreError::RecordConflict { key: k, existing }) if *k == key && existing == b"theirs"),
            "{set:?}"
        );
        // The record before the conflict is set, on `W` nodes.
        assert!(cluster.record_holders(b"before").await.len() >= 2);
        assert_eq!(store.record(&key).await.unwrap(), Some(b"theirs".to_vec()));
    });
}

#[test]
fn a_record_the_decider_missed_still_refuses_another_value() {
    in_sim(37, |env| async move {
        let cluster = Cluster::start(&env, 3, 3).await;
        let store = cluster.store(Config::default());
        let key = b"missed".to_vec();
        let mut owners = owners(&store.placement(), &key);
        owners.sort();
        // Set while the decider was down: on the two other owners.
        cluster.down(owners[0]);
        let first = store.set_record(key.clone(), b"one".to_vec()).await;
        assert_eq!(first.unwrap(), SetOnce::Stored);
        cluster.up(owners[0]);
        // Another value, while one of the two that hold the first is down.
        cluster.down(owners[1]);
        let second = store.set_record(key.clone(), b"two".to_vec()).await;
        assert!(
            matches!(&second, Err(StoreError::RecordConflict { key: k, existing }) if *k == key && existing == b"one"),
            "{second:?}"
        );
        cluster.up(owners[1]);
        settle().await;
        let holders = cluster.record_holders(&key).await;
        assert!(
            holders.iter().all(|(_, value)| value == b"one"),
            "{holders:?}"
        );
        assert_eq!(store.record(&key).await.unwrap(), Some(b"one".to_vec()));
    });
}

#[test]
fn a_record_is_acknowledged_only_on_w_owners() {
    in_sim(38, |env| async move {
        let cluster = Cluster::start(&env, 5, 3).await;
        let store = cluster.store(Config::default());
        let key = b"sloppy".to_vec();
        let owners = owners(&store.placement(), &key);
        // Two owners down: the record could reach only the third and fallbacks, where a
        // writer of another value, reading the owners, would not see it.
        cluster.down(owners[0]);
        cluster.down(owners[2]);
        let set = store.set_record(key.clone(), b"one".to_vec()).await;
        assert!(matches!(set, Err(StoreError::Failed(_))), "{set:?}");
    });
}

#[test]
fn two_values_for_one_record_fail_a_read_that_meets_both() {
    in_sim(33, |env| async move {
        let cluster = Cluster::start(&env, 3, 3).await;
        let store = cluster.store(Config::default());
        let key = b"split".to_vec();
        let owners = owners(&store.placement(), &key);
        let one = vec![(key.clone(), b"one".to_vec())];
        let two = vec![(key.clone(), b"two".to_vec())];
        cluster
            .node(owners[1])
            .set_records(&repo(), one, None)
            .await
            .unwrap();
        cluster
            .node(owners[2])
            .set_records(&repo(), two, None)
            .await
            .unwrap();
        let read = store.record(&key).await;
        assert!(matches!(read, Err(StoreError::Failed(_))), "{read:?}");
    });
}

#[test]
fn a_record_is_read_from_the_next_owner_when_the_first_lacks_it() {
    in_sim(34, |env| async move {
        let cluster = Cluster::start(&env, 5, 5).await;
        let store = cluster.store(Config::default());
        let key = b"last owner".to_vec();
        let placed = store.placement().place(&repo(), Key::Record(&key), 3, 2);
        let record = vec![(key.clone(), b"v".to_vec())];
        let last = cluster.node(placed.owners[2]);
        last.set_records(&repo(), record, None).await.unwrap();
        assert_eq!(store.record(&key).await.unwrap(), Some(b"v".to_vec()));
        assert_eq!(
            store
                .records(&[key.clone(), b"nowhere".to_vec()])
                .await
                .unwrap(),
            [Some(b"v".to_vec()), None]
        );
        cluster.down(placed.owners[0]);
        assert_eq!(store.record(&key).await.unwrap(), Some(b"v".to_vec()));
        cluster.up(placed.owners[0]);
        // One owner down: a record found on none of the others is nowhere.
        let nowhere = store
            .placement()
            .place(&repo(), Key::Record(b"nowhere"), 3, 2);
        cluster.down(nowhere.owners[0]);
        assert_eq!(store.record(b"nowhere").await.unwrap(), None);
        // Two: a record found nowhere may be on them.
        cluster.down(nowhere.owners[1]);
        assert!(store.record(b"nowhere").await.is_err());
    });
}

#[test]
fn a_record_found_on_w_nodes_is_repaired_on_the_owner_that_lacked_it() {
    in_sim(35, |env| async move {
        let cluster = Cluster::start(&env, 3, 3).await;
        let store = cluster.store(Config::default());
        let key = b"repair".to_vec();
        let owners = owners(&store.placement(), &key);
        for owner in &owners[1..] {
            let record = vec![(key.clone(), b"v".to_vec())];
            cluster
                .node(*owner)
                .set_records(&repo(), record, None)
                .await
                .unwrap();
        }
        assert_eq!(store.record(&key).await.unwrap(), Some(b"v".to_vec()));
        settle().await;
        assert_eq!(cluster.record_holders(&key).await.len(), 3);
    });
}

/// The records of batch `b`: 24 of them, whose keys have owners of all kinds.
fn batch(b: u32) -> Vec<(Vec<u8>, Vec<u8>)> {
    (0..24u32)
        .map(|n| {
            (
                format!("batch {b} record {n:02}").into_bytes(),
                vec![u8::try_from(n).unwrap()],
            )
        })
        .collect()
}

/// Whether the records of `records` found on the nodes are durable in their order: each
/// found record has, before it, records on `W` nodes, or on each node it is on.
async fn in_order(
    cluster: &Cluster,
    placement: &Placement,
    records: &[(Vec<u8>, Vec<u8>)],
) -> Result<(), String> {
    let mut holders = Vec::new();
    for (key, _) in records {
        let on: Vec<NodeId> = cluster
            .record_holders(key)
            .await
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        holders.push(on);
    }
    let mut run_of = Vec::new();
    let mut last = Vec::new();
    for (key, _) in records {
        let mut set = owners(placement, key);
        set.sort();
        let run =
            run_of.last().copied().unwrap_or(0) + usize::from(set != last && !run_of.is_empty());
        run_of.push(run);
        last = set;
    }
    for (j, on) in holders.iter().enumerate().filter(|(_, on)| !on.is_empty()) {
        for i in 0..j {
            if run_of[i] < run_of[j] && holders[i].len() < 2 {
                return Err(format!(
                    "record {j} on {on:?} before record {i} is on W nodes: {holders:?}"
                ));
            }
            if run_of[i] == run_of[j] && !on.iter().all(|n| holders[i].contains(n)) {
                return Err(format!(
                    "record {j} on {on:?} without record {i}: {holders:?}"
                ));
            }
        }
    }
    Ok(())
}

/// Stops a writer of batch after batch at a later point each time: whether the records of
/// each are durable in their order.
async fn stop_writers(cluster: &Cluster, store: &Replicated) -> Vec<Result<(), String>> {
    let placement = store.placement();
    let mut checks = Vec::new();
    for b in 0..40u32 {
        let records = batch(b);
        let stop = Duration::from_micros(u64::from(b) * 150);
        // The writer stops there: the calls it sent may still land.
        let _ = tokio::time::timeout(stop, store.set_records(records.clone())).await;
        settle().await;
        checks.push(in_order(cluster, &placement, &records).await);
    }
    checks
}

type Replicated =
    urd_replica::ReplicatedObjects<urd_replica::BoardTransport, urd_replica::FixedMap>;

#[test]
fn the_records_of_one_call_are_durable_in_their_order_wherever_the_writer_stops() {
    in_sim(36, |env| async move {
        let cluster = Cluster::start(&env, 5, 5).await;
        let store = cluster.store(Config::default());
        for (b, check) in stop_writers(&cluster, &store).await.into_iter().enumerate() {
            assert_eq!(check, Ok(()), "batch {b}");
        }
        // And a writer that does not stop sets them all.
        let records = batch(99);
        let set = store.set_records(records.clone()).await.unwrap();
        assert!(set.iter().all(|s| *s == SetOnce::Stored));
        assert_eq!(
            in_order(&cluster, &store.placement(), &records).await,
            Ok(())
        );
    });
}

#[test]
fn runs_written_at_once_are_caught_out_of_order() {
    in_sim(36, |env| async move {
        let cluster = Cluster::start(&env, 5, 5).await;
        let store = cluster.store(Config::default()).with_bug(Bug::RunsAtOnce);
        let checks = stop_writers(&cluster, &store).await;
        assert!(checks.iter().any(Result::is_err), "the bug went unseen");
    });
}
