//! What the attestations cost on the server: the list of a changeset with twenty, asked of
//! the engine over a repository on the disk (the server's own time), and of the server over
//! the loopback. Run by hand, built for release:
//!
//! ```text
//! cargo test --release -p urdd --test it -- --ignored --nocapture attest_speed::
//! ```
//!
//! It prints each measure against its budget: the list of a changeset with twenty
//! attestations, under 5 ms of the server's time. It measures, and fails only if a call
//! fails or answers wrong: timings on a shared machine vary too much for a verdict.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::time::Duration;

use common::{Running, Scratch, commit, folder_with, run};
use tokio::time::Instant;
use urd_engine::{About, AttestationKind, Engine, RepoApi};
use urd_env::RealEnv;
use urd_local::{Local, Options as LocalOptions};
use urd_types::id::ChangesetId;
use urdd::Config;

/// How many attestations the changeset has.
const ATTESTATIONS: usize = 20;

/// How many lists are timed, after as many to warm up.
const ROUNDS: usize = 2000;

/// The duration at `quantile` of sorted `durations`.
fn at(durations: &[Duration], quantile: f64) -> Duration {
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "an index of a few thousand"
    )]
    let index = ((durations.len() - 1) as f64 * quantile).round() as usize;
    durations[index]
}

/// `duration` in milliseconds, for a person.
fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

/// The kinds of the attestations: `approval`, then `ci/1` and on.
fn kinds() -> Vec<AttestationKind> {
    std::iter::once(AttestationKind::approval())
        .chain((1..ATTESTATIONS).map(|n| AttestationKind::new(format!("ci/{n}")).unwrap()))
        .collect()
}

/// Attests the change of `head` in `repo` with each kind of [`kinds`], and checks that the
/// list holds them.
async fn attested<A: RepoApi>(repo: &A, head: ChangesetId, by: &str) {
    for kind in kinds() {
        let made = repo
            .attest(head, About::Change, &kind, Some("passed"), None, None)
            .await
            .unwrap();
        assert_eq!(made.by, by);
    }
    let listed = repo.attestations(head).await.unwrap();
    assert_eq!(listed.of_change.len(), ATTESTATIONS);
}

/// The durations of [`ROUNDS`] lists of the attestations of `head` in `repo`, sorted.
async fn lists<A: RepoApi>(repo: &A, head: ChangesetId) -> Vec<Duration> {
    let mut durations = Vec::with_capacity(ROUNDS);
    for round in 0..2 * ROUNDS {
        let begun = Instant::now();
        let listed = repo.attestations(head).await.unwrap();
        let took = begun.elapsed();
        assert_eq!(listed.of_change.len(), ATTESTATIONS);
        if round >= ROUNDS {
            durations.push(took);
        }
    }
    durations.sort();
    durations
}

/// Prints the measure `what` of `durations` against the budget.
fn report(what: &str, durations: &[Duration]) {
    let (p50, p99) = (at(durations, 0.5), at(durations, 0.99));
    println!(
        "{what:<44} p50 {:>6.3} ms   p99 {:>6.3} ms   budget 5 ms: {}",
        millis(p50),
        millis(p99),
        if p99 < Duration::from_millis(5) {
            "within"
        } else {
            "OVER"
        }
    );
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn the_list_of_a_changeset_with_twenty_attestations() {
    run(async {
        // The engine over a repository on the disk, as the server holds it.
        let scratch = Scratch::new();
        let env = RealEnv::new();
        let local = Local::init(
            env.clone(),
            &scratch.dir.join("on-disk"),
            LocalOptions::default(),
        )
        .await
        .unwrap();
        let meta = local.meta().clone();
        let (engine, _) = Engine::init(env.clone(), local, meta).await.unwrap();
        let engine = engine.acting_for("ada");
        let (head, _) = commit(&engine, None, 1, "f", b"x\n", 1).await;
        attested(&engine, head, "ada").await;
        report(
            "engine, repository on the disk",
            &lists(&engine, head).await,
        );

        // The server, over the loopback, its author the token's user.
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let client = server.client("mono");
        let (head, _) = commit(&client, None, 1, "f", b"x\n", 1).await;
        attested(&client, head, "test").await;
        report("server, over the loopback", &lists(&client, head).await);
        server.stop().await;
    });
}
