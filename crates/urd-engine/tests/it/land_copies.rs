//! A land sent again: after it landed, it answers what it answered, the files it merged
//! included; while it is still on its way, the copy waits for its answer and answers the
//! same, rather than landing again; and a copy whose first went away unanswered lands
//! itself.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::expect_used,
    reason = "tests, which panic on a failure"
)]

use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::rules::check_rules;
use common::run;
use tokio::sync::{Notify, Semaphore};
use urd_engine::{Landed, RepoApi};

use super::land_contended::{Counted, advance, counted, repository, ten, work};

/// Lets every task that can run, run: what a copy that lands itself would do, it does by
/// then, as the engine's stores here answer at once.
async fn let_run() {
    for _ in 0..1000 {
        tokio::task::yield_now().await;
    }
}

#[test]
fn a_land_sent_again_after_it_merged_and_landed_answers_its_revision_changesets_and_merges() {
    run(async {
        let (repo, root) = repository(&[("f", ten("1", "10"))]).await;
        let (merger, served) = counted(Box::new(|_| Box::pin(async {})));
        let engine = repo.engine.clone().with_merger(merger);
        let request = work(&engine, "w", root, vec![("f", ten("one", "10"))], 10).await;
        advance(&engine, vec![("f", ten("1", "ten"))], 20).await;
        let first = engine.land(request.clone()).await.unwrap();
        assert_eq!(first.merged.len(), 1);
        // Lands after it change nothing of its answer.
        let other = work(&engine, "o", root, vec![("g", b"g\n".to_vec())], 30).await;
        engine.land(other).await.unwrap();
        assert_eq!(engine.land(request).await.unwrap(), first);
        assert_eq!(served.load(Ordering::SeqCst), 1);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

/// A merger whose merges outside each wait for a permit of the gate it gives, telling
/// `merging` as each begins: it, the gate, and how many merges began.
fn gated(merging: &Arc<Notify>) -> (Arc<Counted>, Arc<Semaphore>, Arc<AtomicUsize>) {
    let gate = Arc::new(Semaphore::new(0));
    let (merger, served) = counted(Box::new({
        let (gate, merging) = (Arc::clone(&gate), Arc::clone(merging));
        move |_| {
            let (gate, merging) = (Arc::clone(&gate), Arc::clone(&merging));
            Box::pin(async move {
                merging.notify_one();
                gate.acquire().await.unwrap().forget();
            })
        }
    }));
    (merger, gate, served)
}

#[test]
fn a_copy_sent_while_the_first_merges_waits_for_its_answer_and_answers_the_same() {
    run(async {
        let (repo, root) = repository(&[("f", ten("1", "10"))]).await;
        let merging = Arc::new(Notify::new());
        let (merger, gate, served) = gated(&merging);
        let engine = repo.engine.clone().with_merger(merger);
        let request = work(&engine, "w", root, vec![("f", ten("one", "10"))], 10).await;
        advance(&engine, vec![("f", ten("1", "ten"))], 20).await;
        let land = || {
            let (engine, request) = (engine.clone(), request.clone());
            tokio::spawn(async move { engine.land(request).await })
        };
        let first = land();
        merging.notified().await;
        let copy = land();
        let_run().await;
        // A copy that landed itself would merge too, and wait at the gate.
        assert_eq!(served.load(Ordering::SeqCst), 1, "the copy merged as well");
        assert!(!copy.is_finished());
        gate.add_permits(2);
        let first: Landed = first.await.unwrap().unwrap();
        let copy: Landed = copy.await.unwrap().unwrap();
        assert_eq!(copy, first);
        assert_eq!(first.merged.len(), 1);
        assert_eq!(served.load(Ordering::SeqCst), 1);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_copy_whose_first_went_away_unanswered_lands_itself() {
    run(async {
        let (repo, root) = repository(&[("f", ten("1", "10"))]).await;
        let merging = Arc::new(Notify::new());
        let (merger, gate, served) = gated(&merging);
        let engine = repo.engine.clone().with_merger(merger);
        let request = work(&engine, "w", root, vec![("f", ten("one", "10"))], 10).await;
        advance(&engine, vec![("f", ten("1", "ten"))], 20).await;
        let land = || {
            let (engine, request) = (engine.clone(), request.clone());
            tokio::spawn(async move { engine.land(request).await })
        };
        let first = land();
        merging.notified().await;
        let copy = land();
        let_run().await;
        // Its caller went away: the copy merges and lands itself.
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        merging.notified().await;
        gate.add_permits(1);
        let copy: Landed = copy.await.unwrap().unwrap();
        assert_eq!(copy.merged.len(), 1);
        assert_eq!(served.load(Ordering::SeqCst), 2);
        assert_eq!(
            engine.workspace(&request.workspace).await.unwrap(),
            Some(copy.workspace)
        );
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn copies_of_one_land_for_two_callers_each_land_as_their_own() {
    run(async {
        let (repo, root) = repository(&[("f", ten("1", "10"))]).await;
        let merging = Arc::new(Notify::new());
        let (merger, gate, served) = gated(&merging);
        let engine = repo.engine.clone().with_merger(merger);
        let request = work(&engine, "w", root, vec![("f", ten("one", "10"))], 10).await;
        advance(&engine, vec![("f", ten("1", "ten"))], 20).await;
        let land = |engine: common::MemEngine| {
            let request = request.clone();
            tokio::spawn(async move { engine.land(request).await })
        };
        let first = land(engine.clone().acting_for("ada"));
        merging.notified().await;
        // The same request, for another caller, waits for no one: its engine checks its own
        // rights.
        let other = land(engine.clone().acting_for("bob"));
        let_run().await;
        assert_eq!(
            served.load(Ordering::SeqCst),
            2,
            "the other caller's land waited"
        );
        gate.add_permits(2);
        let first: Landed = first.await.unwrap().unwrap();
        let other: Landed = other.await.unwrap().unwrap();
        // One landed it; the other's land answers it, from the logs.
        assert_eq!(other, first);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}
