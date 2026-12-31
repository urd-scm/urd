//! A store that fails at any call of a land, before the call or after it, losing its
//! answer: the rules of the state hold, the ref did not move unless the transaction that
//! moved it lost its answer, what the land made is unknown until the ref names it, and the
//! same land sent again lands, or answers what landed.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use common::rules::check_rules;
use common::stores::{FaultyMeta, MetaFault};
use common::{Clock, EPOCH_MILLIS, changes, changeset, content, default_ws, encoded, run, write};
use urd_engine::state::index_key;
use urd_engine::{
    Engine, Error, Failure, LandRequest, Landed, RefName, RefRules, RepoApi, WorkspaceName,
};
use urd_meta::{MemMeta, MetaBackend};
use urd_store::{Fault, Faulty, MemObjects};
use urd_types::changeset::Person;
use urd_types::id::ChangesetId;

type FaultyEngine = Engine<Clock, Faulty<MemObjects>, FaultyMeta>;

/// When the land happens.
const LAND_MILLIS: i64 = EPOCH_MILLIS + 86_400_000;

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// A repository whose `main` moved past the base of the workspace `w`, whose stack of two
/// changesets writes other files: its land rebases, and is what each failure falls on.
struct Setup {
    engine: FaultyEngine,
    objects: Faulty<MemObjects>,
    meta: FaultyMeta,
    request: LandRequest,
    /// The head of `main` before the land.
    head: ChangesetId,
}

impl Setup {
    async fn new() -> Self {
        let objects = Faulty::new(MemObjects::new());
        let meta = FaultyMeta::new(MemMeta::new());
        let clock = Clock::new();
        let (engine, _) = Engine::init(clock.clone(), objects.clone(), meta.clone())
            .await
            .unwrap();
        let engine = engine.with_committer(Person {
            name: "Land Server".to_owned(),
            email: "land@example.com".to_owned(),
        });
        engine
            .put_contents((1..=6).map(content).collect())
            .await
            .unwrap();
        let root = changeset(&[], changes([("a", write(&content(1)))]), EPOCH_MILLIS);
        let (bytes, root_id) = encoded(&root);
        let version = engine
            .workspace(&default_ws())
            .await
            .unwrap()
            .unwrap()
            .version;
        engine
            .create_changesets(&default_ws(), vec![bytes], version)
            .await
            .unwrap();
        engine
            .make_ref(&main_ref(), root_id, RefRules::default())
            .await
            .unwrap();
        // The workspace's stack.
        let w = WorkspaceName::new("w").unwrap();
        let info = engine
            .make_workspace(&w, Some(root_id), None)
            .await
            .unwrap();
        let one = changeset(
            &[root_id],
            changes([("w1", write(&content(2)))]),
            EPOCH_MILLIS + 1,
        );
        let (one_bytes, one_id) = encoded(&one);
        let two = changeset(
            &[one_id],
            changes([("w2", write(&content(3)))]),
            EPOCH_MILLIS + 2,
        );
        let created = engine
            .create_changesets(&w, vec![one_bytes, encoded(&two).0], info.version)
            .await
            .unwrap();
        // What landed meanwhile.
        let other = changeset(
            &[root_id],
            changes([("other", write(&content(4)))]),
            EPOCH_MILLIS + 3,
        );
        let (bytes, head) = encoded(&other);
        engine.put_changesets(vec![bytes]).await.unwrap();
        let now = engine.reference(&main_ref()).await.unwrap().unwrap();
        engine
            .move_ref(&main_ref(), head, now.version)
            .await
            .unwrap();
        clock.set(LAND_MILLIS);
        Self {
            engine,
            objects,
            meta,
            request: LandRequest {
                workspace: w,
                expected: created.version,
                onto: main_ref(),
                squash: false,
                message: None,
                agent: None,
            },
            head,
        }
    }

    async fn land(&self) -> Result<Landed, Error> {
        self.engine.land(self.request.clone()).await
    }

    async fn main(&self) -> ChangesetId {
        self.engine
            .reference(&main_ref())
            .await
            .unwrap()
            .unwrap()
            .head
    }

    /// Whether the index holds `id`.
    async fn indexed(&self, id: ChangesetId) -> bool {
        self.meta
            .inner
            .get(&index_key(id))
            .await
            .unwrap()
            .value
            .is_some()
    }
}

/// What a land without failure gives, and the calls it makes of each store.
async fn clean() -> (Landed, u64, u64) {
    let setup = Setup::new().await;
    let (objects, meta) = (setup.objects.calls(), setup.meta.calls());
    let landed = setup.land().await.unwrap();
    (
        landed,
        setup.objects.calls() - objects,
        setup.meta.calls() - meta,
    )
}

/// Checks what follows a land that failed with `error` at call `n`: the rules, the ref
/// unmoved unless `may_move` (the answer of its move lost), what it made unknown while the
/// ref does not name it, and the land sent again giving what a clean land gives.
async fn after_failure(setup: &Setup, error: &Error, expected: &Landed, what: &str) {
    assert!(error.is_retry(), "{what}: {error:?}");
    check_rules(setup.objects.inner(), &setup.meta.inner)
        .await
        .unwrap_or_else(|e| panic!("{what}: {e}"));
    let tip = expected.tip().unwrap();
    let now = setup.main().await;
    if now == setup.head {
        for &(_, made) in &expected.landed {
            assert!(
                !setup.indexed(made).await,
                "{what}: {made} known, not landed"
            );
        }
    } else {
        assert_eq!(now, tip, "{what}");
    }
    let again = setup
        .land()
        .await
        .unwrap_or_else(|e| panic!("{what}: {e:?}"));
    assert_eq!(again.landed, expected.landed, "{what}");
    assert_eq!(again.after.head, tip, "{what}");
    for &(_, made) in &expected.landed {
        assert!(
            setup.indexed(made).await,
            "{what}: {made} landed, not known"
        );
    }
    check_rules(setup.objects.inner(), &setup.meta.inner)
        .await
        .unwrap_or_else(|e| panic!("{what}: {e}"));
}

#[test]
fn a_failure_of_the_store_of_objects_at_any_call_of_a_land_leaves_the_rules_and_it_lands_again() {
    run(async {
        let (expected, count, _) = clean().await;
        assert!(count > 5, "{count} calls");
        for n in 0..count {
            for fault in [Fault::Before, Fault::After] {
                let setup = Setup::new().await;
                setup.objects.fail_nth(n, fault);
                let what = format!("call {n} of the store of objects, {fault:?}");
                let error = setup.land().await.unwrap_err();
                assert!(
                    matches!(error, Error::Failed(Failure::Objects(_))),
                    "{what}: {error:?}"
                );
                after_failure(&setup, &error, &expected, &what).await;
            }
        }
    });
}

#[test]
fn a_failure_of_the_metadata_store_at_any_call_of_a_land_leaves_the_rules_and_it_lands_again() {
    run(async {
        let (expected, _, count) = clean().await;
        assert!(count > 3, "{count} calls");
        let mut moved = 0;
        for n in 0..count {
            for fault in [MetaFault::Before, MetaFault::After] {
                let setup = Setup::new().await;
                setup.meta.fail_nth(n, fault);
                let what = format!("call {n} of the metadata store, {fault:?}");
                let error = setup.land().await.unwrap_err();
                assert!(
                    matches!(error, Error::Failed(Failure::Meta(_))),
                    "{what}: {error:?}"
                );
                if setup.main().await != setup.head {
                    // Only the transaction of the land, its answer lost.
                    assert_eq!(fault, MetaFault::After, "{what}");
                    moved += 1;
                }
                after_failure(&setup, &error, &expected, &what).await;
            }
        }
        assert_eq!(moved, 1, "one transaction moves the ref");
    });
}
