//! A repository opened for reading: after a clean close it writes nothing and syncs
//! nothing, and refuses every write; after a crash it is repaired first, so that it still
//! answers with everything acknowledged. Readers share the lock; the one that repairs takes
//! it alone, after it gave up its shared hold, and keeps it until it closes.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::time::Duration;

use support::{
    Machine, Object, check_lock_states, hold, init, lock_events, mark, open, opened_for_writing,
    repo, waiting,
};
use urd_env::sim::{DiskFaults, SimEnv};
use urd_env::{Env, LockKind};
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
        // Another reader shares it.
        let other = open_reading(&env).await.unwrap();
        reading.close().await.unwrap();
        assert!(matches!(open(&env).await, Err(OpenError::Busy { .. })));
        other.close().await.unwrap();
        open(&env).await.unwrap().close().await.unwrap();
    });
}

/// Makes the repository with `object` and the record `k`, and leaves it open when the
/// power goes: what a crash leaves to repair.
fn left_by_a_crash(machine: &mut Machine, object: &Object) {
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
}

/// What a repository holding `object` and the record `k` answers of them.
fn expected(object: &Object) -> (Option<Stored>, Option<Vec<u8>>) {
    (
        Some(Stored {
            ty: object.ty,
            bytes: object.bytes.clone(),
        }),
        Some(b"v".to_vec()),
    )
}

/// The disk events of the machine between the marks `from` and `to`.
fn between(machine: &Machine, from: &str, to: &str) -> Vec<String> {
    let events = machine.disk_events(0);
    let at = |name: &str| support::find(&events, 0, &format!("create_dir_all {name} ")).unwrap();
    events[at(from) + 1..at(to)].to_vec()
}

#[test]
fn after_a_crash_two_readers_at_once_repair_once_and_both_answer() {
    let mut machine = Machine::new(5);
    let object = Object::numbered(1, 100);
    left_by_a_crash(&mut machine, &object);
    let read_both = object.clone();
    let found = machine.run(move |env| async move {
        mark(&env, "/start");
        let reader = |env: SimEnv, object: Object| async move {
            let local = Local::open_reading(env, &repo(), waiting(Duration::from_secs(1)))
                .await
                .unwrap();
            let found = read(&local, &object).await;
            local.close().await.unwrap();
            found
        };
        let found = tokio::join!(
            reader(env.clone(), read_both.clone()),
            reader(env.clone(), read_both)
        );
        mark(&env, "/end");
        found
    });
    assert_eq!(found, (expected(&object), expected(&object)));
    let events = between(&machine, "/start", "/end");
    // One repair, by one of them, under the lock alone; no store open for reading meanwhile.
    assert_eq!(opened_for_writing(&events).len(), 1, "{events:#?}");
    check_lock_states(&events).unwrap();
    // Both found what the crash left under a shared hold, and took the lock alone after it,
    // one after the other.
    let locks: Vec<String> = lock_events(&events)
        .into_iter()
        .map(|(_, said)| said)
        .filter(|said| said.ends_with("taken"))
        .collect();
    assert_eq!(
        locks,
        [
            "lock shared taken",
            "lock shared taken",
            "lock exclusive taken",
            "lock exclusive taken"
        ]
    );
}

#[test]
fn a_reader_that_repairs_holds_the_lock_alone_until_it_closes() {
    let mut machine = Machine::new(6);
    let object = Object::numbered(1, 100);
    left_by_a_crash(&mut machine, &object);
    let read_it = object.clone();
    let found = machine.run(move |env| async move {
        mark(&env, "/start");
        let local = open_reading(&env).await.unwrap();
        // Nobody else gets in, reader or writer, while it reads.
        assert!(matches!(open(&env).await, Err(OpenError::Busy { .. })));
        assert!(matches!(
            open_reading(&env).await,
            Err(OpenError::Busy { .. })
        ));
        let found = read(&local, &read_it).await;
        mark(&env, "/read");
        local.close().await.unwrap();
        mark(&env, "/end");
        found
    });
    assert_eq!(found, expected(&object));
    let events = between(&machine, "/start", "/end");
    let locks = lock_events(&events);
    let said: Vec<&str> = locks.iter().map(|(_, said)| said.as_str()).collect();
    assert_eq!(
        said,
        [
            "lock shared taken",
            "unlock shared",
            "lock exclusive taken",
            "lock exclusive refused",
            "lock shared refused",
            "unlock exclusive"
        ],
        "{events:#?}"
    );
    // The repair, then the reads, under the lock alone.
    let reads_done = support::find(&events, 0, "create_dir_all /read ").unwrap();
    assert_eq!(opened_for_writing(&events).len(), 1, "{events:#?}");
    assert!(locks[2].0 < opened_for_writing(&events)[0]);
    assert!(locks[5].0 > reads_done, "{events:#?}");
    check_lock_states(&events).unwrap();
}

#[test]
fn a_commit_between_a_readers_release_and_its_take_alone_is_in_its_answer() {
    let mut machine = Machine::new(7);
    let (object, later) = (Object::numbered(1, 100), Object::numbered(2, 100));
    left_by_a_crash(&mut machine, &object);
    let (read_it, put_it) = (object.clone(), later.clone());
    let found = machine.run(move |env| async move {
        mark(&env, "/start");
        // Another reader passing the turnstile holds it shared for the first 60 ms: the
        // reader below passes it too, takes the lock shared, finds what the crash left, frees
        // the lock, and can't take the turnstile alone, the first step to the lock alone,
        // until then.
        let held = hold(&env, "intent", LockKind::Shared).await;
        let wait = waiting(Duration::from_secs(1));
        let reader = async {
            let local = Local::open_reading(env.clone(), &repo(), wait.clone())
                .await
                .unwrap();
            let found = (
                read(&local, &read_it).await,
                local.get(put_it.id).await.unwrap(),
                local.record(b"j").await.unwrap(),
            );
            local.close().await.unwrap();
            found
        };
        // A commit, started 20 ms in: it takes the turnstile and the lock alone at 70 ms,
        // before the reader tries again at 100 ms.
        let writer = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let local = Local::open(env.clone(), &repo(), wait.clone())
                .await
                .unwrap();
            let (ty, id, bytes) = (put_it.ty, put_it.id, put_it.bytes.clone());
            local.put(ty, id, bytes).await.unwrap();
            local
                .set_record(b"j".to_vec(), b"w".to_vec())
                .await
                .unwrap();
            local.close().await.unwrap();
        };
        let release = async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            drop(held);
        };
        let (found, (), ()) = tokio::join!(reader, writer, release);
        mark(&env, "/end");
        found
    });
    let (old, record) = expected(&object);
    let new = Some(Stored {
        ty: later.ty,
        bytes: later.bytes.clone(),
    });
    assert_eq!(found, ((old, record), new, Some(b"w".to_vec())));
    let events = between(&machine, "/start", "/end");
    // The commit took the lock alone between the reader's release and its own take, and
    // repaired; the reader, checking again, found nothing left to repair.
    let taken: Vec<usize> = lock_events(&events)
        .into_iter()
        .filter(|(_, said)| said == "lock exclusive taken")
        .map(|(at, _)| at)
        .collect();
    let writing = opened_for_writing(&events);
    assert_eq!(taken.len(), 2, "{events:#?}");
    assert_eq!(writing.len(), 1, "{events:#?}");
    assert!(
        taken[0] < writing[0] && writing[0] < taken[1],
        "{events:#?}"
    );
    check_lock_states(&events).unwrap();
}

/// A repair whose last step the disk refuses: the entries of the objects past the index's
/// mark, written as the store of objects closes, find the disk full. The metadata store
/// stops, and closes as a crash would, still to repair: the opening fails by the disk,
/// never as a damaged repository.
#[test]
fn a_repair_that_the_disk_stops_fails_by_the_disk() {
    let mut machine = Machine::new(8);
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        let first = Object::numbered(1, 100);
        local.put(first.ty, first.id, first.bytes).await.unwrap();
        local.close().await.unwrap();
        let local = open(&env).await.unwrap();
        // Enough objects that their entries outgrow the room the metadata store's file has
        // to spare (the entries of sixty-two still fit): a full disk refuses only a write
        // that makes a file grow.
        for n in 2..200 {
            let object = Object::numbered(n, 300);
            local.put(object.ty, object.id, object.bytes).await.unwrap();
        }
        // Held open when the power goes: the objects are past the index's mark.
        std::mem::forget(local);
    });
    machine.crash();
    let used = machine.run(|env| async move {
        support::listing(env.fs(), &repo())
            .into_iter()
            .filter_map(|(_, _, bytes)| bytes)
            .map(|bytes| bytes.len() as u64)
            .sum::<u64>()
    });
    let full = DiskFaults {
        capacity: Some(used),
        ..DiskFaults::default()
    };
    machine.sim.set_disk_faults(support::HOST, full).unwrap();
    let opened = machine.run(|env| async move { open_reading(&env).await.map(|_| ()) });
    let error = opened.unwrap_err();
    assert!(
        matches!(
            &error,
            OpenError::Meta {
                error: MetaError::Poisoned | MetaError::Io(_),
                ..
            }
        ),
        "{error:?}"
    );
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
