//! What the attachments cost on the server: the set of an attachment of 100 KiB, its
//! contents put first, and the list of a subject with sixty-four, each asked of the engine
//! over a repository on the disk (the server's own time) and of the server over the
//! loopback. Run by hand, built for release:
//!
//! ```text
//! cargo test --release -p urdd --test attach_speed -- --ignored --nocapture
//! ```
//!
//! It prints each measure against its budget: a set of 100 KiB under 20 ms, the list of
//! sixty-four under 5 ms. It measures, and fails only if a call fails or answers wrong:
//! timings on a shared machine vary too much for a verdict.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

mod common;

use std::time::Duration;

use common::{Running, Scratch, folder_with, run};
use tokio::time::Instant;
use urd_engine::{AttachSubject, AttachmentKind, AttachmentName, Engine, MAX_ATTACHMENTS, RepoApi};
use urd_env::RealEnv;
use urd_local::{Local, Options as LocalOptions};
use urd_types::id::ChangeId;
use urdd::Config;

/// The size of an attachment set.
const SIZE: usize = 100 * 1024;

/// How many sets are timed, after as many to warm up.
const SETS: usize = 200;

/// How many lists are timed, after as many to warm up.
const LISTS: usize = 2000;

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

/// Bytes of `SIZE` numbered `n`, unlike those of any other `n`.
fn bytes(n: usize) -> Vec<u8> {
    let mut bytes = format!("# plan {n}\n").into_bytes();
    let mut state = u64::try_from(n)
        .unwrap()
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        | 1;
    while bytes.len() < SIZE {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.push(b'a' + u8::try_from(state % 26).unwrap());
    }
    bytes
}

/// The durations of [`SETS`] sets of a new version of one attachment of `subject` in `repo`,
/// each its contents of 100 KiB put first, then set at the version before, sorted.
async fn sets<A: RepoApi>(repo: &A, subject: &AttachSubject) -> Vec<Duration> {
    let kind = AttachmentKind::plan();
    let name = AttachmentName::new("plan.md").unwrap();
    let mut version = None;
    let mut durations = Vec::with_capacity(SETS);
    for round in 0..2 * SETS {
        let contents = bytes(round);
        let begun = Instant::now();
        let put = repo.put_contents(vec![contents]).await.unwrap();
        let set = repo
            .set_attachment(subject, &kind, &name, put[0], version)
            .await
            .unwrap();
        let took = begun.elapsed();
        assert_eq!(set.size, SIZE as u64);
        version = Some(set.version);
        if round >= SETS {
            durations.push(took);
        }
    }
    durations.sort();
    durations
}

/// Fills `subject` of `repo` with as many attachments as a subject holds.
async fn filled<A: RepoApi>(repo: &A, subject: &AttachSubject) {
    let put = repo
        .put_contents(vec![bytes(0)[..1024].to_vec()])
        .await
        .unwrap();
    let kind = AttachmentKind::new("notes").unwrap();
    for n in 0..MAX_ATTACHMENTS {
        let name = AttachmentName::new(format!("notes/{n:02}.md")).unwrap();
        repo.set_attachment(subject, &kind, &name, put[0], None)
            .await
            .unwrap();
    }
}

/// The durations of [`LISTS`] lists of the attachments of `subject` in `repo`, sorted.
async fn lists<A: RepoApi>(repo: &A, subject: &AttachSubject) -> Vec<Duration> {
    let mut durations = Vec::with_capacity(LISTS);
    for round in 0..2 * LISTS {
        let begun = Instant::now();
        let listed = repo.attachments(subject, None).await.unwrap();
        let took = begun.elapsed();
        assert_eq!(listed.len(), MAX_ATTACHMENTS);
        if round >= LISTS {
            durations.push(took);
        }
    }
    durations.sort();
    durations
}

/// Prints the measure `what` of `durations` against `budget`.
fn report(what: &str, durations: &[Duration], budget: Duration) {
    let (p50, p99) = (at(durations, 0.5), at(durations, 0.99));
    println!(
        "{what:<52} p50 {:>7.3} ms   p99 {:>7.3} ms   budget {:>2} ms: {}",
        millis(p50),
        millis(p99),
        budget.as_millis(),
        if p99 < budget { "within" } else { "OVER" }
    );
}

/// Measures the sets and the lists of `repo`.
async fn measure<A: RepoApi>(repo: &A, on: &str) {
    let change = AttachSubject::Change(ChangeId::from_bytes([7; 16]));
    report(
        &format!("set of 100 KiB, {on}"),
        &sets(repo, &change).await,
        Duration::from_millis(20),
    );
    let full = AttachSubject::Change(ChangeId::from_bytes([8; 16]));
    filled(repo, &full).await;
    report(
        &format!("list of 64, {on}"),
        &lists(repo, &full).await,
        Duration::from_millis(5),
    );
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn the_set_of_an_attachment_of_100_kib_and_the_list_of_sixty_four() {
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
        measure(&engine, "engine, repository on the disk").await;

        // The server, over the loopback, its author the token's user.
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let client = server.client("mono");
        measure(&client, "server, over the loopback").await;
        server.stop().await;
    });
}
