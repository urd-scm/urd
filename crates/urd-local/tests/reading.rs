//! A repository opened for reading: after a clean close it writes nothing and syncs
//! nothing, and refuses every write; after a crash it is repaired first, so that it still
//! answers with everything acknowledged.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

use support::{Machine, Object, init, mark, open, repo};
use urd_env::sim::SimEnv;
use urd_local::{CallError, Local, OpenError, Options};
use urd_meta::{MetaBackend, MetaError, Txn, Write};
use urd_store::{ObjectBackend, Put, StoreError, Stored};

async fn open_reading(env: &SimEnv) -> Result<Local<SimEnv>, OpenError> {
    Local::open_reading(env.clone(), &repo(), Options::default()).await
}

/// The cause of a failure of a call, which must be one.
fn cause(error: &StoreError) -> &CallError {
    match error {
        StoreError::Failed(cause) => cause.downcast_ref::<CallError>().unwrap(),
        other => panic!("not a failure: {other:?}"),
    }
}

/// The disk events between the marks `from` and `to` that change the disk or wait on it.
fn writes_between(machine: &Machine, from: &str, to: &str) -> Vec<String> {
    let events = machine.disk_events(0);
    let at = |name: &str| support::find(&events, 0, &format!("create_dir_all {name}")).unwrap();
    events[at(from)..at(to)]
        .iter()
        .filter(|event| {
            [
                "write ",
                "set_len ",
                "sync ",
                "sync_dir ",
                "rename ",
                "remove_",
            ]
            .iter()
            .any(|word| event.starts_with(word))
        })
        .cloned()
        .collect()
}

/// Makes the repository with one object and one record, and closes it.
async fn made(env: &SimEnv, object: &Object) {
    let local = init(env).await.unwrap();
    local
        .put(object.ty, object.id, object.bytes.clone())
        .await
        .unwrap();
    local
        .set_record(b"k".to_vec(), b"v".to_vec())
        .await
        .unwrap();
    local.close().await.unwrap();
}

/// What the repository answers of the object and the record.
async fn read(local: &Local<SimEnv>, object: &Object) -> (Option<Stored>, Option<Vec<u8>>) {
    (
        local.get(object.id).await.unwrap(),
        local.record(b"k").await.unwrap(),
    )
}

#[test]
fn a_repository_closed_cleanly_opens_for_reading_without_a_write_or_a_sync() {
    let mut machine = Machine::new(1);
    let (object, other) = (Object::numbered(1, 100), Object::numbered(2, 100));
    let expected = (
        Some(Stored {
            ty: object.ty,
            bytes: object.bytes.clone(),
        }),
        Some(b"v".to_vec()),
    );
    let (found, other_put) = machine.run(move |env| async move {
        made(&env, &object).await;
        mark(&env, "/before");
        let local = open_reading(&env).await.unwrap();
        let found = read(&local, &object).await;
        assert!(local.has(object.id).await.unwrap());
        let (ty, id, bytes) = (other.ty, other.id, other.bytes.clone());
        let refused = [
            local.put(ty, id, bytes.clone()).await.unwrap_err(),
            local
                .set_record(b"j".to_vec(), b"w".to_vec())
                .await
                .unwrap_err(),
        ];
        for error in &refused {
            assert!(matches!(cause(error), CallError::ReadOnly), "{error:?}");
        }
        let txn = Txn::new(Vec::new(), vec![Write::Put(b"x".to_vec(), Vec::new())]);
        let refused = local.meta().txn(txn).await;
        assert!(matches!(refused, Err(MetaError::ReadOnly)), "{refused:?}");
        local.close().await.unwrap();
        mark(&env, "/after");
        // The repository opens for writing after, as it was.
        let local = open(&env).await.unwrap();
        let put = local.put(ty, id, bytes).await.unwrap();
        local.close().await.unwrap();
        (found, put)
    });
    assert_eq!(found, expected);
    assert_eq!(other_put, Put::Stored);
    assert_eq!(
        writes_between(&machine, "/before", "/after"),
        Vec::<String>::new()
    );
}

#[test]
fn a_repository_left_by_a_crash_is_repaired_before_it_is_read() {
    let mut machine = Machine::new(2);
    let object = Object::numbered(1, 100);
    let left = object.clone();
    machine.run(move |env| async move {
        let local = init(&env).await.unwrap();
        local
            .put(left.ty, left.id, left.bytes.clone())
            .await
            .unwrap();
        local
            .set_record(b"k".to_vec(), b"v".to_vec())
            .await
            .unwrap();
        // Held open when the power goes.
        std::mem::forget(local);
    });
    machine.crash();
    let read_first = object.clone();
    let (found, again) = machine.run(move |env| async move {
        mark(&env, "/first");
        let local = open_reading(&env).await.unwrap();
        let found = read(&local, &read_first).await;
        local.close().await.unwrap();
        mark(&env, "/second");
        let local = open_reading(&env).await.unwrap();
        let again = read(&local, &read_first).await;
        local.close().await.unwrap();
        mark(&env, "/end");
        (found, again)
    });
    let expected = (
        Some(Stored {
            ty: object.ty,
            bytes: object.bytes.clone(),
        }),
        Some(b"v".to_vec()),
    );
    assert_eq!((&found, &again), (&expected, &expected));
    // The first opening repaired what the crash left; the second found nothing to repair.
    let repair = writes_between(&machine, "/first", "/second");
    assert!(!repair.is_empty(), "nothing was repaired");
    assert_eq!(
        writes_between(&machine, "/second", "/end"),
        Vec::<String>::new()
    );
}

#[test]
fn an_opening_for_reading_takes_the_lock() {
    let mut machine = Machine::new(3);
    let object = Object::numbered(1, 100);
    machine.run(move |env| async move {
        made(&env, &object).await;
        let reading = open_reading(&env).await.unwrap();
        assert!(matches!(open(&env).await, Err(OpenError::Busy { .. })));
        assert!(matches!(
            open_reading(&env).await,
            Err(OpenError::Busy { .. })
        ));
        reading.close().await.unwrap();
        open(&env).await.unwrap().close().await.unwrap();
    });
}

#[test]
fn an_opening_for_reading_finds_no_repository_where_there_is_none() {
    let mut machine = Machine::new(4);
    machine.run(|env| async move {
        let found = open_reading(&env).await;
        assert!(
            matches!(found, Err(OpenError::NotARepository { .. })),
            "{found:?}"
        );
    });
}
