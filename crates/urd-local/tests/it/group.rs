//! A repository whose metadata store is a group of one voter: opened so, it converts in
//! place once, moving no data, and a later opening, even without asking, finds the group.
//! It keeps the contract of a store of objects. In one that defers durability, no entry of
//! the group's log becomes durable before the objects written before it: after a power cut,
//! every transaction answered is there, and every object it names.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use support::{Machine, Object, in_sim, repo};
use urd_env::sim::{CrashMode, DiskFaults};
use urd_env::{Env, Net};
use urd_local::{Local, Options};
use urd_meta::{KeyRange, MetaBackend, Txn, Write};
use urd_store::contract;
use urd_store::{ObjectBackend, Stored};

/// The options of a repository whose metadata is a group, the node `node` if converted
/// now, deferring durability if `defer`.
fn grouped(node: u64, defer: bool) -> Options {
    Options::default().with_group(node).with_defer(defer)
}

/// A new repository as a group, in a new directory under `root`.
async fn new_group<E: Env>(env: &E, root: &Path, made: &Cell<u32>) -> Local<E> {
    made.set(made.get() + 1);
    let dir = root.join(format!("r{}", made.get()));
    Local::init(env.clone(), &dir, grouped(1, true))
        .await
        .unwrap()
}

#[test]
fn a_repository_whose_metadata_is_a_group_keeps_the_contract() {
    in_sim(1, |env| async move {
        let (root, made) = (PathBuf::from("/"), Cell::new(0));
        contract::check(async || new_group(&env, &root, &made).await)
            .await
            .unwrap();
        let local = new_group(&env, &root, &made).await;
        assert!(local.is_group());
        contract::agrees_with_model(local.clone(), 1, 200)
            .await
            .unwrap();
        local.close().await.unwrap();
    });
}

fn stored_of(object: &Object) -> Stored {
    Stored {
        ty: object.ty,
        bytes: object.bytes.clone(),
    }
}

fn put_ref(name: &str, object: &Object) -> Txn {
    Txn::new(
        Vec::new(),
        vec![Write::Put(
            name.as_bytes().to_vec(),
            object.id.as_bytes().to_vec(),
        )],
    )
}

#[test]
fn a_plain_repository_converts_in_place_once_and_answers_the_same() {
    in_sim(2, |env| async move {
        let objects: Vec<Object> = (0..6).map(|n| Object::numbered(n, 500)).collect();
        let plain = Local::init(env.clone(), &repo(), Options::default())
            .await
            .unwrap();
        for object in &objects {
            plain
                .put(object.ty, object.id, object.bytes.clone())
                .await
                .unwrap();
            plain.meta().txn(put_ref("ref", object)).await.unwrap();
        }
        assert!(!plain.is_group());
        plain.close().await.unwrap();
        // What the plain repository holds once closed, its index written.
        let plain = Local::open(env.clone(), &repo(), Options::default())
            .await
            .unwrap();
        let before = plain
            .meta()
            .scan(KeyRange::all(), usize::MAX)
            .await
            .unwrap();
        plain.close().await.unwrap();

        let local = Local::open(env.clone(), &repo(), grouped(3, true))
            .await
            .unwrap();
        assert!(local.is_group());
        assert!(local.converted());
        assert_eq!(
            local
                .meta()
                .scan(KeyRange::all(), usize::MAX)
                .await
                .unwrap(),
            before
        );
        for object in &objects {
            let stored = local.get(object.id).await.unwrap().unwrap();
            assert_eq!(stored, stored_of(object));
        }
        local.close().await.unwrap();

        // Opened again without asking: the group is found, and nothing is converted.
        let again = Local::open(env.clone(), &repo(), Options::default())
            .await
            .unwrap();
        assert!(again.is_group());
        assert!(!again.converted());
        assert_eq!(
            again
                .meta()
                .scan(KeyRange::all(), usize::MAX)
                .await
                .unwrap(),
            before
        );
        again.close().await.unwrap();
    });
}

/// A repository as a group, deferring durability, puts object `n` then points the ref at
/// it, for `n` in `1..=30`, counting the transactions answered. The power goes `steps`
/// steps after the first answer; the next opening must find the ref at an object at least
/// as late as the last answered, and that object.
fn cut_after(seed: u64, mode: CrashMode, steps: u64) -> (u64, u64) {
    let mut machine = Machine::new(seed);
    machine.run(|env| async move {
        let local = Local::init(env, &repo(), grouped(2, true)).await.unwrap();
        local.close().await.unwrap();
    });
    let answered = Rc::new(Cell::new(0));
    let reached = answered.clone();
    let started: Rc<RefCell<Option<Local<_>>>> = Rc::default();
    let keep = started.clone();
    // The script returns once the work is spawned: the machine runs it on while the test
    // steps the simulation.
    machine.run(move |env| async move {
        let local = Local::open(env, &repo(), grouped(2, true)).await.unwrap();
        *keep.borrow_mut() = Some(local.clone());
        tokio::task::spawn_local(async move {
            for n in 1..=30_u64 {
                let object = Object::numbered(n, 3000);
                local
                    .put(object.ty, object.id, object.bytes.clone())
                    .await
                    .unwrap();
                local.meta().txn(put_ref("ref", &object)).await.unwrap();
                reached.set(n);
            }
        });
    });
    while answered.get() < 1 {
        machine.sim.step().unwrap();
    }
    for _ in 0..steps {
        machine.sim.step().unwrap();
    }
    let before = answered.get();
    machine
        .sim
        .set_disk_faults(
            support::HOST,
            DiskFaults {
                crash_mode: mode,
                ..DiskFaults::default()
            },
        )
        .unwrap();
    drop(started.borrow_mut().take());
    machine.crash();
    let found = machine.run(|env| async move {
        let local = Local::open(env, &repo(), grouped(2, true)).await.unwrap();
        let read = local.meta().get(b"ref").await.unwrap();
        let id = read.value.unwrap().value;
        let n = (1..=30_u64)
            .find(|n| Object::numbered(*n, 3000).id.as_bytes()[..] == id[..])
            .unwrap();
        let object = Object::numbered(n, 3000);
        let stored = local.get(object.id).await.unwrap();
        assert_eq!(
            stored,
            Some(stored_of(&object)),
            "the ref names object {n}, which the cut lost"
        );
        local.close().await.unwrap();
        n
    });
    (found, before)
}

#[test]
fn no_entry_of_the_log_is_durable_before_the_objects_it_names() {
    for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
        let mut seen = Vec::new();
        for steps in (0..400).step_by(7) {
            let (found, answered) = cut_after(6, mode, steps);
            assert!(
                found >= answered,
                "{mode:?}: {answered} answered, {found} found"
            );
            seen.push(found);
        }
        seen.dedup();
        assert!(seen.len() > 3, "{mode:?}: always {seen:?}");
    }
}

/// What the machine's past life left held: a port bound then stays bound, as the
/// environment that holds its sockets does, until every handle of that life is gone.
const PORT: u16 = 7700;

#[test]
fn a_crash_leaves_nothing_of_a_group_held() {
    for defer in [false, true] {
        let mut machine = Machine::new(11);
        machine.run(move |env| async move {
            let local = Local::init(env.clone(), &repo(), grouped(1, defer))
                .await
                .unwrap();
            let object = Object::numbered(1, 3000);
            local
                .put(object.ty, object.id, object.bytes.clone())
                .await
                .unwrap();
            local.meta().txn(put_ref("ref", &object)).await.unwrap();
            let listener = env.net().bind(PORT).await.unwrap();
            // Held open until the power is cut.
            tokio::task::spawn_local(async move {
                let _held = (local, listener);
                std::future::pending::<()>().await;
            });
        });
        machine.crash();
        let bound = machine.run(|env| async move { env.net().bind(PORT).await.map(drop) });
        assert!(
            bound.is_ok(),
            "defer {defer}: the past life is still held: {bound:?}"
        );
        machine.run(|env| async move {
            let local = Local::open(env, &repo(), Options::default()).await.unwrap();
            assert!(local.is_group());
            local.close().await.unwrap();
        });
    }
}

/// A repository cut short while its group held back what it applied: an opening for
/// reading repairs it first, which opens the group and applies its log again, and reads
/// every transaction answered.
#[test]
fn an_opening_for_reading_after_a_crash_sees_every_transaction_answered() {
    for defer in [false, true] {
        let mut machine = Machine::new(13);
        machine.run(move |env| async move {
            let local = Local::init(env, &repo(), grouped(1, defer)).await.unwrap();
            for n in 1..=20_u64 {
                let object = Object::numbered(n, 100);
                local
                    .put(object.ty, object.id, object.bytes.clone())
                    .await
                    .unwrap();
                local
                    .meta()
                    .txn(put_ref(&format!("ref {n}"), &object))
                    .await
                    .unwrap();
            }
            // Held open until the power is cut.
            tokio::task::spawn_local(async move {
                let _held = local;
                std::future::pending::<()>().await;
            });
        });
        machine.crash();
        let found = machine.run(|env| async move {
            let local = Local::open_reading(env, &repo(), Options::default())
                .await
                .unwrap();
            let read = local
                .meta()
                .scan(KeyRange::prefix(b"ref "), usize::MAX)
                .await
                .unwrap();
            local.close().await.unwrap();
            read.value.len()
        });
        assert_eq!(found, 20, "defer {defer}");
    }
}

/// Gives the disk of `machine` the faults `faults`.
fn set_faults(machine: &mut Machine, faults: DiskFaults) {
    machine.sim.set_disk_faults(support::HOST, faults).unwrap();
}

/// A group whose log could not sync an entry stops, as a plain repository stops once a
/// sync failed: its barrier fails from then on, though the disk is well again and no object
/// waits for a sync, until the repository is opened again. The objects were synced first, so
/// the only sync that fails is the log's.
#[test]
fn a_failed_sync_of_the_log_fails_every_later_barrier_until_the_repository_opens_again() {
    let (first, second) = (Object::numbered(1, 400), Object::numbered(2, 400));
    let mut machine = Machine::new(17);
    let (one, two) = (first.clone(), second.clone());
    let local = machine.run(move |env| async move {
        let local = Local::init(env, &repo(), grouped(1, true)).await.unwrap();
        for object in [&one, &two] {
            local
                .put(object.ty, object.id, object.bytes.clone())
                .await
                .unwrap();
        }
        local.meta().txn(put_ref("first", &one)).await.unwrap();
        local.barrier().await.unwrap();
        local
    });
    let failing = DiskFaults {
        sync_error: 1.0,
        ..DiskFaults::default()
    };
    set_faults(&mut machine, failing);
    let (writer, two) = (local.clone(), second.clone());
    let written = machine
        .run(move |_env| async move { writer.meta().txn(put_ref("second", &two)).await.map(drop) });
    assert!(written.is_err(), "the log synced nothing, yet {written:?}");
    set_faults(&mut machine, DiskFaults::default());
    for _ in 0..3 {
        let barrier = local.clone();
        let made = machine.run(move |_env| async move { barrier.barrier().await });
        assert!(made.is_err(), "a barrier after the failed sync: {made:?}");
        machine.idle(Duration::from_millis(50));
    }
    drop(local);
    machine.crash();
    let (one, two) = (first.clone(), second.clone());
    machine.run(move |env| async move {
        let local = Local::open(env, &repo(), Options::default()).await.unwrap();
        assert!(local.is_group());
        let read = local.meta().get(b"first").await.unwrap();
        assert_eq!(read.value.unwrap().value, one.id.as_bytes().to_vec());
        local.meta().txn(put_ref("third", &two)).await.unwrap();
        local.barrier().await.unwrap();
        local.close().await.unwrap();
    });
}
