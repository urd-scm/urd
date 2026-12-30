//! A store that fails at any call of a creation, before the call or after it, losing its
//! answer: the rules of the state hold, the head did not move unless the call that moved
//! it lost its answer, and the same call again finishes the work.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;

use common::rules::check_rules;
use common::stores::{FaultyMeta, MetaFault};
use common::{
    Clock, build_changes, changes, changeset, content, copy, default_ws, encoded, path, run, write,
};
use urd_engine::{Created, Engine, Error, Failure, RepoApi, Workspace};
use urd_meta::MemMeta;
use urd_store::{Fault, Faulty, MemObjects};
use urd_types::changeset::{FileChange, FileChanges};
use urd_types::id::ChangesetId;
use urd_types::object::Object;

type FaultyEngine = Engine<Clock, Faulty<MemObjects>, FaultyMeta>;

/// A repository at a first changeset, and a batch to create on it.
struct Setup {
    engine: FaultyEngine,
    objects: Faulty<MemObjects>,
    meta: FaultyMeta,
    batch: Vec<Vec<u8>>,
    expected: u64,
    last: ChangesetId,
}

impl Setup {
    /// A batch of two inline changesets: a copy, a deletion, writes.
    async fn inline() -> Self {
        let (engine, objects, meta) = Self::engine().await;
        engine
            .put_contents((1..=4).map(content).collect())
            .await
            .unwrap();
        let base = changeset(
            &[],
            changes([("dir/f", write(&content(1))), ("g", write(&content(2)))]),
            1,
        );
        let base_id = encoded(&base).1;
        let created = engine
            .create_changesets(&default_ws(), vec![base.to_bytes()], 1)
            .await
            .unwrap();
        let b1 = changeset(
            &[base_id],
            changes([
                ("dir/k", write(&content(3))),
                ("g", FileChange::Delete),
                ("h", copy(&content(1), "dir/f", base_id)),
            ]),
            2,
        );
        let b2 = changeset(
            &[encoded(&b1).1],
            changes([("dir/f", write(&content(4)))]),
            3,
        );
        Self {
            engine,
            objects,
            meta,
            last: encoded(&b2).1,
            batch: vec![b1.to_bytes(), b2.to_bytes()],
            expected: created.version,
        }
    }

    /// A batch of one sharded changeset of 1,500 changes.
    async fn sharded() -> Self {
        let (engine, objects, meta) = Self::engine().await;
        let contents: Vec<_> = (0..1500).map(content).collect();
        for chunk in contents.chunks(1000) {
            engine.put_contents(chunk.to_vec()).await.unwrap();
        }
        let changes: BTreeMap<_, _> = contents
            .iter()
            .enumerate()
            .map(|(i, bytes)| (path(&format!("d{}/f{i:04}", i % 5)), write(bytes)))
            .collect();
        let (file_changes, nodes) = build_changes(&[], &changes);
        assert!(matches!(file_changes, FileChanges::Sharded(_)));
        engine
            .put_change_lists(nodes.into_iter().map(|n| n.bytes).collect())
            .await
            .unwrap();
        let mut big = changeset(&[], BTreeMap::new(), 1);
        big.file_changes = file_changes;
        Self {
            engine,
            objects,
            meta,
            last: encoded(&big).1,
            batch: vec![big.to_bytes()],
            expected: 1,
        }
    }

    async fn engine() -> (FaultyEngine, Faulty<MemObjects>, FaultyMeta) {
        let objects = Faulty::new(MemObjects::new());
        let meta = FaultyMeta::new(MemMeta::new());
        let (engine, _) = Engine::init(Clock::new(), objects.clone(), meta.clone())
            .await
            .unwrap();
        (engine, objects, meta)
    }

    async fn create(&self) -> Result<Created, Error> {
        self.engine
            .create_changesets(&default_ws(), self.batch.clone(), self.expected)
            .await
    }

    async fn head(&self) -> Option<Workspace> {
        self.engine.workspace(&default_ws()).await.unwrap()
    }
}

/// The calls of the store of objects, and of the metadata store, that a creation makes.
async fn calls(setup: Setup) -> (u64, u64) {
    let (objects, meta) = (setup.objects.calls(), setup.meta.calls());
    setup.create().await.unwrap();
    (setup.objects.calls() - objects, setup.meta.calls() - meta)
}

/// Fails the creation of `setup` at call `n` of the store of objects, as `fault` says, and
/// checks what follows.
async fn objects_fail(setup: Setup, n: u64, fault: Fault) {
    let before = setup.head().await;
    setup.objects.fail_nth(n, fault);
    let error = setup.create().await.unwrap_err();
    assert!(
        matches!(error, Error::Failed(Failure::Objects(_))),
        "call {n}, {fault:?}: {error:?}"
    );
    assert!(error.is_retry());
    assert_eq!(setup.objects.faults(), 1);
    check_rules(setup.objects.inner(), &setup.meta.inner)
        .await
        .unwrap_or_else(|e| panic!("call {n}, {fault:?}: {e}"));
    assert_eq!(setup.head().await, before, "call {n}, {fault:?}");
    let created = setup.create().await.unwrap();
    assert_eq!(created.head, setup.last);
    check_rules(setup.objects.inner(), &setup.meta.inner)
        .await
        .unwrap();
}

/// Fails the creation of `setup` at call `n` of the metadata store, as `fault` says, and
/// checks what follows.
async fn meta_fails(setup: Setup, n: u64, fault: MetaFault) {
    let before = setup.head().await;
    setup.meta.fail_nth(n, fault);
    let error = setup.create().await.unwrap_err();
    assert!(
        matches!(error, Error::Failed(Failure::Meta(_))),
        "call {n}, {fault:?}: {error:?}"
    );
    assert!(error.is_retry());
    check_rules(setup.objects.inner(), &setup.meta.inner)
        .await
        .unwrap_or_else(|e| panic!("call {n}, {fault:?}: {e}"));
    let now = setup.head().await;
    // Only the transaction that moves the head, its answer lost, may have moved it.
    if now != before {
        assert_eq!(fault, MetaFault::After, "call {n}");
        assert_eq!(now.unwrap().head, Some(setup.last), "call {n}");
    }
    let created = setup.create().await.unwrap();
    assert_eq!(created.head, setup.last);
    assert_eq!(
        setup.head().await,
        Some(Workspace {
            head: Some(setup.last),
            version: created.version
        })
    );
    check_rules(setup.objects.inner(), &setup.meta.inner)
        .await
        .unwrap();
}

#[test]
fn a_failure_of_the_store_of_objects_at_any_call_leaves_the_rules_and_a_retry_finishes() {
    run(async {
        let (count, _) = calls(Setup::inline().await).await;
        eprintln!("a creation of two changesets: {count} calls of the store of objects");
        assert!(count > 10, "{count} calls");
        for n in 0..count {
            for fault in [Fault::Before, Fault::After] {
                objects_fail(Setup::inline().await, n, fault).await;
            }
        }
    });
}

#[test]
fn a_failure_of_the_metadata_store_at_any_call_leaves_the_rules_and_a_retry_finishes() {
    run(async {
        let (_, count) = calls(Setup::inline().await).await;
        eprintln!("a creation of two changesets: {count} calls of the metadata store");
        assert!(count > 3, "{count} calls");
        for n in 0..count {
            for fault in [MetaFault::Before, MetaFault::After] {
                meta_fails(Setup::inline().await, n, fault).await;
            }
        }
    });
}

#[test]
fn the_answer_of_the_move_lost_the_same_call_succeeds_with_the_head() {
    run(async {
        let (_, count) = calls(Setup::inline().await).await;
        // The last call of a creation is the transaction that moves the head.
        let setup = Setup::inline().await;
        setup.meta.fail_nth(count - 1, MetaFault::After);
        setup.create().await.unwrap_err();
        let moved = setup.head().await.unwrap();
        assert_eq!(moved.head, Some(setup.last));
        assert_eq!(
            setup.create().await.unwrap(),
            Created {
                head: setup.last,
                version: moved.version
            }
        );
    });
}

#[test]
fn a_failure_while_a_sharded_list_is_checked_or_walked_leaves_the_rules() {
    run(async {
        let (objects, meta) = calls(Setup::sharded().await).await;
        eprintln!(
            "a sharded creation: {objects} calls of the store of objects, {meta} of the metadata store"
        );
        assert!(objects > 1500, "{objects} calls");
        // Every 61st call, and the last ones.
        let some = |count: u64| (0..count).step_by(61).chain(count.saturating_sub(4)..count);
        for n in some(objects) {
            objects_fail(Setup::sharded().await, n, Fault::After).await;
        }
        for n in 0..meta {
            meta_fails(Setup::sharded().await, n, MetaFault::Before).await;
        }
    });
}
