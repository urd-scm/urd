//! An undeletion and a sweep of the trash at once, at the end of a bubble's days there: the
//! sweep removes the bubble, or the workspace comes back with it, never both. A store runs
//! the undeletion inside the sweep's own calls to the store, where another call could come
//! between two of its steps.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::expect_used,
    reason = "tests, which panic on a failure"
)]

use crate::common;

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use common::{Clock, EPOCH_MILLIS, path, ws};
use urd_engine::{CommitFiles, Contents, Edit, Engine, Error, RepoApi, WorkspaceInfo};
use urd_meta::MemMeta;
use urd_store::{
    BubbleId, MemObjects, Namespace, ObjectBackend, Put, RegionId, SetOnce, StoreError, Stored,
};
use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::object::ObjectType;

/// A day, in milliseconds.
const DAY: i64 = 24 * 60 * 60 * 1000;

/// A call of the test, run once.
type Hook = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The steps of a sweep a hook may run before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// The move of the bubbles found into the trash, for a drop whose last step failed.
    Drop,
    /// Their removal.
    Remove,
}

/// A store in memory that runs a call of the test once, before the step of a sweep it is
/// told.
#[derive(Clone)]
struct Between {
    inner: MemObjects,
    hook: Arc<Mutex<Option<(Step, Hook)>>>,
}

impl Between {
    /// The hook, if it is for `step`: taken, so that it runs once.
    fn take(&self, step: Step) -> Option<Hook> {
        let mut hook = self.hook.lock().unwrap();
        match hook.take() {
            Some((at, run)) if at == step => Some(run),
            other => {
                *hook = other;
                None
            }
        }
    }
}

impl ObjectBackend for Between {
    fn put(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        self.inner.put(ty, id, bytes)
    }

    fn get(&self, id: Hash) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send {
        self.inner.get(id)
    }

    fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.has(id)
    }

    fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<SetOnce, StoreError>> + Send {
        self.inner.set_record(key, value)
    }

    fn record(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        self.inner.record(key)
    }

    fn set_records(
        &self,
        records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> impl Future<Output = Result<Vec<SetOnce>, StoreError>> + Send {
        self.inner.set_records(records)
    }

    fn records(
        &self,
        keys: &[Vec<u8>],
    ) -> impl Future<Output = Result<Vec<Option<Vec<u8>>>, StoreError>> + Send {
        self.inner.records(keys)
    }

    fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        self.inner.put_in(ns, ty, id, bytes)
    }

    fn get_in(
        &self,
        ns: &Namespace,
        id: Hash,
    ) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send {
        self.inner.get_in(ns, id)
    }

    fn has_in(
        &self,
        ns: &Namespace,
        id: Hash,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.has_in(ns, id)
    }

    fn regions_held(&self) -> impl Future<Output = Result<Vec<RegionId>, StoreError>> + Send {
        self.inner.regions_held()
    }

    fn drop_region(
        &self,
        region: &RegionId,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        self.inner.drop_region(region)
    }

    async fn drop_bubbles(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        if let Some(hook) = self.take(Step::Drop) {
            hook.await;
        }
        self.inner.drop_bubbles(bubbles).await
    }

    fn restore_bubble(
        &self,
        bubble: &BubbleId,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.restore_bubble(bubble)
    }

    async fn remove_bubbles(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        if let Some(hook) = self.take(Step::Remove) {
            hook.await;
        }
        self.inner.remove_bubbles(bubbles).await
    }

    fn bubbles_in_trash(&self) -> impl Future<Output = Result<Vec<BubbleId>, StoreError>> + Send {
        self.inner.bubbles_in_trash()
    }

    fn bubble_bytes(
        &self,
        bubble: &BubbleId,
    ) -> impl Future<Output = Result<u64, StoreError>> + Send {
        self.inner.bubble_bytes(bubble)
    }
}

/// A workspace `w` with a changeset in its bubble, deleted at the epoch; then, a moment
/// before its days in the trash are over, an undeletion run before the step `step` of a
/// sweep a moment after: what the undeletion answered, and the changeset.
async fn race(
    step: Step,
) -> (
    Result<WorkspaceInfo, Error>,
    Hash,
    BubbleId,
    MemObjects,
    MemMeta,
) {
    let (objects, meta) = (MemObjects::new(), MemMeta::new());
    let between = Between {
        inner: objects.clone(),
        hook: Arc::new(Mutex::new(None)),
    };
    let (early, late) = (Clock::new(), Clock::new());
    let (engine, _) = Engine::init(early.clone(), objects.clone(), meta.clone())
        .await
        .unwrap();
    let made = engine.make_workspace(&ws("w"), None, None).await.unwrap();
    let bubble = made.bubble.unwrap();
    let edits = [(
        path("unlanded"),
        Edit::Put {
            contents: Contents::Bytes(b"a day's work\n".to_vec()),
            kind: FileKind::Regular,
        },
    )]
    .into_iter()
    .collect();
    let done = engine
        .in_workspace(&ws("w"))
        .commit_files(CommitFiles {
            workspace: ws("w"),
            expected: made.version,
            base: None,
            edits,
            message: "work".to_owned(),
            author: None,
            land: None,
            agent: None,
        })
        .await
        .unwrap();
    engine
        .delete_workspace(&ws("w"), done.version)
        .await
        .unwrap();
    // The undeletion reads its clock a moment before the end, the sweep a moment after.
    early.set(EPOCH_MILLIS + 7 * DAY - 1);
    late.set(EPOCH_MILLIS + 7 * DAY + 1);
    let answer = Arc::new(Mutex::new(None));
    let (undeleting, told) = (engine.clone(), Arc::clone(&answer));
    let hook: Hook = Box::pin(async move {
        let undeleted = undeleting.undelete_workspace(&ws("w")).await;
        *told.lock().unwrap() = Some(undeleted);
    });
    *between.hook.lock().unwrap() = Some((step, hook));
    let sweeper = Engine::open(late, between, meta.clone()).await.unwrap();
    sweeper.sweep_trash().await.unwrap();
    let undeleted = answer.lock().unwrap().take().expect("the undeletion ran");
    (undeleted, done.head.hash(), bubble, objects, meta)
}

/// Checks the end of a race: a workspace back has its work, or none is back.
async fn check(step: Step) {
    let (undeleted, head, bubble, objects, _) = race(step).await;
    let kept = objects
        .has_in(&Namespace::Bubble(bubble), head)
        .await
        .unwrap();
    match undeleted {
        Ok(info) => {
            assert_eq!(info.bubble, Some(bubble));
            assert!(
                kept,
                "{step:?}: the workspace came back, and its work was removed"
            );
        }
        Err(error) => assert!(
            !kept,
            "{step:?}: the undeletion failed ({error}), and the bubble was kept"
        ),
    }
}

#[test]
fn an_undeletion_before_the_sweep_moves_bubbles_to_the_trash_keeps_its_work() {
    common::run(check(Step::Drop));
}

#[test]
fn an_undeletion_before_the_sweep_removes_bubbles_keeps_its_work() {
    common::run(check(Step::Remove));
}
