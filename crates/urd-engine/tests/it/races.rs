//! Two callers at once, through two engines over the same stores: no lock, no retry, and
//! exactly one winner on one workspace.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;

use common::rules::check_rules;
use common::stores::Gated;
use common::{Clock, changes, changeset, content, encoded, run, write, ws};
use urd_engine::{Created, Engine, Error, RepoApi, Workspace};
use urd_meta::MemMeta;
use urd_store::MemObjects;
use urd_types::changeset::Changeset;
use urd_types::object::Object;

type GatedEngine = Engine<Clock, MemObjects, Gated>;

/// Two engines over the same stores, whose moves of a head wait for each other.
async fn two() -> (GatedEngine, GatedEngine, MemObjects, Gated) {
    let (objects, meta) = (MemObjects::new(), MemMeta::new());
    Engine::init(Clock::new(), objects.clone(), meta.clone())
        .await
        .unwrap();
    let gated = Gated::new(meta);
    let one = Engine::open(Clock::new(), objects.clone(), gated.clone())
        .await
        .unwrap();
    let other = Engine::open(Clock::new(), objects.clone(), gated.clone())
        .await
        .unwrap();
    (one, other, objects, gated)
}

/// Creates `batch` on the workspace `name` through `engine`, expecting `expected`.
fn create<'a>(
    engine: &'a GatedEngine,
    name: &str,
    batch: &[&Changeset],
    expected: u64,
) -> impl Future<Output = Result<Created, Error>> + 'a {
    let workspace = ws(name);
    let batch = batch.iter().map(|c| c.to_bytes()).collect();
    async move { engine.create_changesets(&workspace, batch, expected).await }
}

#[test]
fn on_one_workspace_exactly_one_wins_and_the_other_sees_its_head() {
    run(async {
        let (one, other, objects, gated) = two().await;
        one.put_contents(vec![content(1), content(2)])
            .await
            .unwrap();
        let a = changeset(&[], changes([("f", write(&content(1)))]), 1);
        let b = changeset(&[], changes([("f", write(&content(2)))]), 2);
        let (first, second) = tokio::join!(
            create(&one, "default", &[&a], 1),
            create(&other, "default", &[&b], 1)
        );
        let (won, lost) = match (first, second) {
            (Ok(won), Err(lost)) | (Err(lost), Ok(won)) => (won, lost),
            other => panic!("not one winner: {other:?}"),
        };
        assert!(won.head == encoded(&a).1 || won.head == encoded(&b).1);
        match lost {
            Error::Moved { now } => assert_eq!(
                now,
                Some(Workspace {
                    head: Some(won.head),
                    version: won.version
                })
            ),
            other => panic!("not a lost race: {other:?}"),
        }
        // Both batches are known; the log holds one move after the first.
        let found = one
            .changesets(&[encoded(&a).1, encoded(&b).1])
            .await
            .unwrap();
        assert_eq!(found, [Some(a), Some(b)]);
        let state = check_rules(&objects, &gated.inner).await.unwrap();
        assert_eq!(state.logs["default"].len(), 2);
        assert_eq!(state.logs["default"][1].1.after, Some(won.head));
    });
}

#[test]
fn the_same_batch_sent_by_two_callers_at_once_succeeds_for_both() {
    run(async {
        let (one, other, objects, gated) = two().await;
        let a = changeset(&[], BTreeMap::new(), 1);
        let (first, second) = tokio::join!(
            create(&one, "default", &[&a], 1),
            create(&other, "default", &[&a], 1)
        );
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_eq!(first, second);
        let state = check_rules(&objects, &gated.inner).await.unwrap();
        assert_eq!(state.logs["default"].len(), 2);
    });
}

#[test]
fn on_two_workspaces_both_win() {
    run(async {
        let (one, other, objects, gated) = two().await;
        let a = changeset(&[], BTreeMap::new(), 1);
        let b = changeset(&[], BTreeMap::new(), 2);
        let (first, second) = tokio::join!(
            create(&one, "default", &[&a], 1),
            create(&other, "other", &[&b], 0)
        );
        assert_eq!(first.unwrap().head, encoded(&a).1);
        assert_eq!(second.unwrap().head, encoded(&b).1);
        let state = check_rules(&objects, &gated.inner).await.unwrap();
        assert_eq!(state.workspaces.len(), 2);
    });
}

#[test]
fn two_callers_making_one_workspace_one_wins() {
    run(async {
        let (one, other, _, _) = two().await;
        let a = changeset(&[], BTreeMap::new(), 1);
        let b = changeset(&[], BTreeMap::new(), 2);
        let (first, second) = tokio::join!(
            create(&one, "other", &[&a], 0),
            create(&other, "other", &[&b], 0)
        );
        let (won, lost) = match (first, second) {
            (Ok(won), Err(lost)) | (Err(lost), Ok(won)) => (won, lost),
            other => panic!("not one winner: {other:?}"),
        };
        assert!(matches!(
            lost,
            Error::Moved { now: Some(Workspace { head: Some(head), version }) }
                if head == won.head && version == won.version
        ));
    });
}
