//! What the attachments cost on the server: the set of an attachment of 100 KiB, its
//! contents put first; the list of a subject with sixty-four; a page of fifty of the history
//! of an attachment with a thousand versions; and the read of an old version of 100 KiB
//! beside that of the current one; each asked of the engine over a repository on the disk
//! (the server's own time) and of the server over the loopback. Run by hand, built for
//! release:
//!
//! ```text
//! cargo test --release -p urdd --test it -- --ignored --nocapture attach_speed::
//! ```
//!
//! It prints each measure against its budget: a set of 100 KiB under 20 ms, the list of
//! sixty-four under 5 ms, a page of history under 2 ms at the median and 5 ms at the 99th
//! percentile, an old version read within 1 ms of the current one at the median. It
//! measures, and fails only if a call fails or answers wrong: timings on a shared machine
//! vary too much for a verdict.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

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

/// How many versions the attachment whose history is read has.
const VERSIONS: usize = 1000;

/// How many versions a page of history holds.
const PAGE: usize = 50;

/// How many pages of history are timed, after as many to warm up.
const PAGES: usize = 2000;

/// How many reads of each version are timed, after as many to warm up.
const READS: usize = 1000;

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

/// Gives an attachment of `subject` in `repo` [`VERSIONS`] versions, and their numbers,
/// oldest first.
async fn versioned<A: RepoApi>(repo: &A, subject: &AttachSubject) -> Vec<u64> {
    let kind = AttachmentKind::plan();
    let name = AttachmentName::new("plan.md").unwrap();
    let put = repo
        .put_contents(vec![bytes(1)[..1024].to_vec(), bytes(2)[..1024].to_vec()])
        .await
        .unwrap();
    let mut versions: Vec<u64> = Vec::with_capacity(VERSIONS);
    for n in 0..VERSIONS {
        let set = repo
            .set_attachment(subject, &kind, &name, put[n % 2], versions.last().copied())
            .await
            .unwrap();
        versions.push(set.version);
    }
    versions
}

/// The durations of [`PAGES`] pages of [`PAGE`] of the history of the attachment of
/// `subject` in `repo` whose versions are `versions`, from its newest and from versions
/// spread over the rest, sorted.
async fn pages<A: RepoApi>(repo: &A, subject: &AttachSubject, versions: &[u64]) -> Vec<Duration> {
    let kind = AttachmentKind::plan();
    let name = AttachmentName::new("plan.md").unwrap();
    let mut durations = Vec::with_capacity(PAGES);
    for round in 0..2 * PAGES {
        // From the newest one round in two; else before a version past the first page.
        let before = (round % 2 == 1).then(|| versions[PAGE + (round * 37) % (VERSIONS - PAGE)]);
        let begun = Instant::now();
        let page = repo
            .attachment_history(subject, &kind, &name, before, PAGE)
            .await
            .unwrap();
        let took = begun.elapsed();
        assert_eq!(page.versions.len(), PAGE);
        if round >= PAGES {
            durations.push(took);
        }
    }
    durations.sort();
    durations
}

/// The durations of [`READS`] reads, each of an attachment of `subject` in `repo` and of its
/// bytes, of its current version and of its oldest, after it was set ten times with 100 KiB,
/// sorted: the current ones, then the old ones.
async fn reads<A: RepoApi>(repo: &A, subject: &AttachSubject) -> (Vec<Duration>, Vec<Duration>) {
    let kind = AttachmentKind::plan();
    let name = AttachmentName::new("plan.md").unwrap();
    let mut versions: Vec<u64> = Vec::new();
    for n in 0..10 {
        let put = repo.put_contents(vec![bytes(10_000 + n)]).await.unwrap();
        let set = repo
            .set_attachment(subject, &kind, &name, put[0], versions.last().copied())
            .await
            .unwrap();
        versions.push(set.version);
    }
    let (mut current, mut old) = (Vec::with_capacity(READS), Vec::with_capacity(READS));
    for round in 0..2 * READS {
        let begun = Instant::now();
        let now = repo
            .attachment(subject, &kind, &name)
            .await
            .unwrap()
            .unwrap();
        let held = repo.read_content(now.content).await.unwrap().unwrap();
        let took_now = begun.elapsed();
        assert_eq!(held.len(), SIZE);
        let begun = Instant::now();
        let then = repo
            .attachment_version(subject, &kind, &name, versions[0])
            .await
            .unwrap();
        let held = repo.read_content(then.content).await.unwrap().unwrap();
        let took_then = begun.elapsed();
        assert_eq!(held, bytes(10_000));
        if round >= READS {
            current.push(took_now);
            old.push(took_then);
        }
    }
    current.sort();
    old.sort();
    (current, old)
}

/// Prints the measure `what` of `durations` against the budgets of its median and of its
/// 99th percentile.
fn report_both(what: &str, durations: &[Duration], p50_budget: Duration, p99_budget: Duration) {
    let (p50, p99) = (at(durations, 0.5), at(durations, 0.99));
    println!(
        "{what:<52} p50 {:>7.3} ms   p99 {:>7.3} ms   budget {:>2} ms, {:>2} ms: {}",
        millis(p50),
        millis(p99),
        p50_budget.as_millis(),
        p99_budget.as_millis(),
        if p50 <= p50_budget && p99 <= p99_budget {
            "within"
        } else {
            "OVER"
        }
    );
}

/// Prints the reads of an old version, `old`, beside those of the current one, `current`,
/// against the budget of their medians' difference.
fn report_old(on: &str, current: &[Duration], old: &[Duration]) {
    let (now, then) = (at(current, 0.5), at(old, 0.5));
    println!(
        "{:<52} p50 {:>7.3} ms   p99 {:>7.3} ms",
        format!("read of the current 100 KiB, {on}"),
        millis(now),
        millis(at(current, 0.99))
    );
    let over = then.saturating_sub(now);
    println!(
        "{:<52} p50 {:>7.3} ms   p99 {:>7.3} ms   {:+.3} ms, budget +1 ms: {}",
        format!("read of an old 100 KiB, {on}"),
        millis(then),
        millis(at(old, 0.99)),
        millis(then) - millis(now),
        if over <= Duration::from_millis(1) {
            "within"
        } else {
            "OVER"
        }
    );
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
    let long = AttachSubject::Change(ChangeId::from_bytes([9; 16]));
    let versions = versioned(repo, &long).await;
    report_both(
        &format!("page of 50 of 1,000 versions, {on}"),
        &pages(repo, &long, &versions).await,
        Duration::from_millis(2),
        Duration::from_millis(5),
    );
    let (current, old) = reads(repo, &AttachSubject::Change(ChangeId::from_bytes([10; 16]))).await;
    report_old(on, &current, &old);
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn the_set_the_list_the_history_and_an_old_version_of_attachments() {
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
