//! Many records read at once from a repository: the answers of a read of each, in the order
//! given; a repository open for reading only serves them, a closed one refuses them, and so
//! does one whose metadata store its disk stopped.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use support::{Machine, in_sim, init, open_reading};
use urd_env::sim::DiskFaults;
use urd_local::{CallError, RECORD_PREFIX};
use urd_meta::{MetaBackend, MetaError, Txn, Write};
use urd_store::{MAX_RECORDS_READ, ObjectBackend, StoreError};

/// The cause of a failure of a call, which must be one.
fn cause(error: &StoreError) -> &CallError {
    match error {
        StoreError::Failed(cause) => cause.downcast_ref::<CallError>().unwrap(),
        other => panic!("not a failure: {other:?}"),
    }
}

fn keys() -> Vec<Vec<u8>> {
    [&b"b"[..], b"x", b"a", b"b", b"empty", b"meta-only"]
        .map(<[u8]>::to_vec)
        .to_vec()
}

fn expected() -> Vec<Option<Vec<u8>>> {
    vec![
        Some(b"2".to_vec()),
        None,
        Some(b"1".to_vec()),
        Some(b"2".to_vec()),
        Some(Vec::new()),
        Some(b"w".to_vec()),
    ]
}

/// Sets the records the tests read: two, one empty, and one the metadata store holds under
/// the prefix of records, whoever wrote it.
async fn fill<B: ObjectBackend>(local: &B, meta: &impl MetaBackend) {
    for (key, value) in [(&b"a"[..], &b"1"[..]), (b"b", b"2"), (b"empty", b"")] {
        local
            .set_record(key.to_vec(), value.to_vec())
            .await
            .unwrap();
    }
    let key = [RECORD_PREFIX, b"meta-only"].concat();
    let put = Txn::new(Vec::new(), vec![Write::Put(key, b"w".to_vec())]);
    meta.txn(put).await.unwrap();
}

#[test]
fn many_records_are_read_as_each_one_after_another() {
    in_sim(1, |env| async move {
        let local = init(&env).await.unwrap();
        fill(&local, local.meta()).await;
        assert_eq!(local.records(&keys()).await.unwrap(), expected());
        assert_eq!(
            local.records(&[]).await.unwrap(),
            Vec::<Option<Vec<u8>>>::new()
        );
        let longest: Vec<Vec<u8>> = (0..MAX_RECORDS_READ)
            .map(|i| keys()[i % keys().len()].clone())
            .collect();
        let found = local.records(&longest).await.unwrap();
        for (i, value) in found.iter().enumerate() {
            assert_eq!(*value, expected()[i % keys().len()], "key {i}");
        }
        let too_many = local.records(&[longest, keys()].concat()).await;
        assert!(
            matches!(too_many, Err(StoreError::TooManyKeys { .. })),
            "{too_many:?}"
        );
        local.close().await.unwrap();
    });
}

#[test]
fn a_repository_open_for_reading_reads_many_records() {
    in_sim(2, |env| async move {
        let local = init(&env).await.unwrap();
        fill(&local, local.meta()).await;
        local.close().await.unwrap();
        let reader = open_reading(&env).await.unwrap();
        assert_eq!(reader.records(&keys()).await.unwrap(), expected());
        reader.close().await.unwrap();
    });
}

#[test]
fn a_closed_repository_refuses_a_read_of_many_records() {
    in_sim(3, |env| async move {
        let local = init(&env).await.unwrap();
        fill(&local, local.meta()).await;
        let other = local.clone();
        local.close().await.unwrap();
        for keys in [Vec::new(), keys()] {
            let error = other.records(&keys).await.unwrap_err();
            assert!(matches!(cause(&error), CallError::Closed), "{error:?}");
        }
    });
}

#[test]
fn a_repository_whose_disk_stopped_its_metadata_store_fails_a_read_of_many_records() {
    let mut machine = Machine::new(4);
    let local = machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        fill(&local, local.meta()).await;
        local
    });
    let failing = DiskFaults {
        write_error: 1.0,
        ..DiskFaults::default()
    };
    machine.sim.set_disk_faults(support::HOST, failing).unwrap();
    let (set, read) = machine.run(move |_| async move {
        let set = local.set_record(b"c".to_vec(), b"3".to_vec()).await;
        let read = local.records(&keys()).await;
        std::mem::forget(local);
        (set, read)
    });
    assert!(set.is_err(), "{set:?}");
    let error = read.unwrap_err();
    assert!(
        matches!(
            cause(&error),
            CallError::Meta(MetaError::Poisoned | MetaError::Io(_))
        ),
        "{error:?}"
    );
}
