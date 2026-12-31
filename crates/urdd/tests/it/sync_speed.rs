//! What a sync costs on the server: a stack of ten changesets rebased onto a ref a hundred
//! changesets ahead, on paths apart; then the same with three files both sides changed,
//! kept as conflicts and answered with their context; each asked of the engine over a
//! repository on the disk (the server's own time) and of the server over the loopback. Run
//! by hand, built for release:
//!
//! ```text
//! cargo test --release -p urdd --test it -- --ignored --nocapture sync_speed::
//! ```
//!
//! It prints each measure against its budget: the sync on paths apart under 50 ms at the
//! median, the sync with three conflicts under 100 ms. It measures, and fails only if a
//! call fails or answers wrong: timings on a shared machine vary too much for a verdict.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use std::time::Duration;

use crate::common::{Running, Scratch, changeset_of, folder_with, run};
use tokio::time::Instant;
use urd_engine::{Engine, RefName, RefRules, RepoApi, SyncOnto, SyncRequest, WorkspaceName};
use urd_env::RealEnv;
use urd_local::{Local, Options as LocalOptions};
use urd_types::id::ChangesetId;
use urd_types::object::ObjectType;
use urdd::Config;

/// How many syncs are timed, after a few to warm up.
const ROUNDS: usize = 30;

/// The syncs to warm up.
const WARM: usize = 3;

/// The changesets of the stack synced.
const STACK: usize = 10;

/// How far ahead of the stack's base the ref is.
const AHEAD: usize = 100;

/// The files both sides change, in the sync with conflicts.
const CONFLICTED: usize = 3;

/// The duration at `quantile` of sorted `durations`.
fn at(durations: &[Duration], quantile: f64) -> Duration {
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "an index of a few dozen"
    )]
    let index = ((durations.len() - 1) as f64 * quantile).round() as usize;
    durations[index]
}

/// `duration` in milliseconds, for a person.
fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

/// The bytes of a file named `name`, as `side` wrote it.
fn bytes(name: &str, side: &str) -> Vec<u8> {
    let lines: Vec<String> = (0..40)
        .map(|line| {
            if line == 20 {
                format!("{name}: {side}\n")
            } else {
                format!("{name}, line {line}\n")
            }
        })
        .collect();
    lines.concat().into_bytes()
}

/// Puts the changesets of `files`, one each, in a line on `head`, and moves `main` from its
/// version `version` to the last: its new head and version.
async fn advance<A: RepoApi>(
    repo: &A,
    main: &RefName,
    (head, version): (ChangesetId, u64),
    files: &[Vec<(String, Vec<u8>)>],
    millis: i64,
) -> (ChangesetId, u64) {
    let contents: Vec<Vec<u8>> = files.iter().flatten().map(|(_, b)| b.clone()).collect();
    repo.put_contents(contents).await.unwrap();
    let mut parent = head;
    let mut batch = Vec::new();
    for (n, changeset) in files.iter().enumerate() {
        let written: Vec<(&str, &[u8])> = changeset
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
            .collect();
        let bytes = changeset_of(&[parent], &written, millis + i64::try_from(n).unwrap());
        let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
        batch.push(bytes);
        parent = id;
    }
    repo.put_changesets(batch).await.unwrap();
    let moved = repo.move_ref(main, parent, version).await.unwrap();
    (moved.head, moved.version)
}

/// Makes the workspace `name` at `base` with a stack of [`STACK`] changesets, each writing
/// a file of its own, the first also the files `shared` as ours: its version.
async fn stack<A: RepoApi>(
    repo: &A,
    name: &WorkspaceName,
    base: ChangesetId,
    round: usize,
    shared: &[String],
) -> u64 {
    let made = repo.make_workspace(name, Some(base), None).await.unwrap();
    let mut parent = base;
    let mut batch = Vec::new();
    for n in 0..STACK {
        let mut files = vec![(format!("r{round}/w/{n}"), bytes("w", "ours"))];
        if n == 0 {
            files.extend(
                shared
                    .iter()
                    .map(|name| (name.clone(), bytes(name, "ours"))),
            );
        }
        let contents: Vec<Vec<u8>> = files.iter().map(|(_, b)| b.clone()).collect();
        repo.put_contents(contents).await.unwrap();
        let written: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
            .collect();
        let bytes = changeset_of(&[parent], &written, i64::try_from(n).unwrap());
        let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
        batch.push(bytes);
        parent = id;
    }
    repo.create_changesets(name, batch, made.version)
        .await
        .unwrap()
        .version
}

/// Syncs, [`ROUNDS`] times after [`WARM`], a stack of [`STACK`] onto `main` moved
/// [`AHEAD`] changesets on: with `conflicts` files both sides change. The times.
async fn syncs<A: RepoApi>(repo: &A, main: &RefName, conflicts: usize) -> Vec<Duration> {
    let mut at = {
        let now = repo.reference(main).await.unwrap().unwrap();
        (now.head, now.version)
    };
    let mut times = Vec::new();
    for round in 0..ROUNDS + WARM {
        let round = round + conflicts * 1000;
        let shared: Vec<String> = (0..conflicts).map(|n| format!("r{round}/c{n}")).collect();
        if !shared.is_empty() {
            let files = vec![
                shared
                    .iter()
                    .map(|name| (name.clone(), bytes(name, "base")))
                    .collect(),
            ];
            at = advance(repo, main, at, &files, 0).await;
        }
        let name = WorkspaceName::new(format!("w{round}")).unwrap();
        let version = stack(repo, &name, at.0, round, &shared).await;
        let mut files: Vec<Vec<(String, Vec<u8>)>> = (0..AHEAD)
            .map(|n| vec![(format!("r{round}/m/{n}"), bytes("m", "theirs"))])
            .collect();
        if let Some(last) = files.last_mut() {
            last.extend(
                shared
                    .iter()
                    .map(|name| (name.clone(), bytes(name, "theirs"))),
            );
        }
        at = advance(repo, main, at, &files, 1000).await;
        let start = Instant::now();
        let synced = repo
            .sync(SyncRequest {
                workspace: name,
                expected: version,
                onto: SyncOnto::Ref(main.clone()),
                committer: None,
            })
            .await
            .unwrap();
        let took = start.elapsed();
        assert_eq!(synced.rebased.len(), STACK);
        assert_eq!(synced.conflicts.len(), conflicts);
        assert!(synced.conflicts.iter().all(|kept| {
            kept.about
                .context
                .as_ref()
                .is_some_and(|c| c.hunks.len() == 1)
        }));
        if round % 1000 >= WARM {
            times.push(took);
        }
    }
    times.sort();
    times
}

fn report(what: &str, durations: &[Duration], budget: Duration) {
    let (p50, p99) = (at(durations, 0.5), at(durations, 0.99));
    println!(
        "{what:<56} p50 {:>7.3} ms   p99 {:>7.3} ms   budget {:>3} ms: {}",
        millis(p50),
        millis(p99),
        budget.as_millis(),
        if p50 <= budget { "within" } else { "OVER" }
    );
}

async fn measure<A: RepoApi>(repo: &A, on: &str) {
    let main = RefName::new("main").unwrap();
    let made = repo
        .make_workspace(&WorkspaceName::new("root").unwrap(), None, None)
        .await
        .unwrap();
    let contents = bytes("root", "base");
    repo.put_contents(vec![contents.clone()]).await.unwrap();
    let bytes = changeset_of(&[], &[("root", contents.as_slice())], 0);
    let created = repo
        .create_changesets(
            &WorkspaceName::new("root").unwrap(),
            vec![bytes],
            made.version,
        )
        .await
        .unwrap();
    repo.make_ref(&main, created.head, RefRules::default())
        .await
        .unwrap();
    report(
        &format!("sync of 10 onto a ref 100 ahead, apart, {on}"),
        &syncs(repo, &main, 0).await,
        Duration::from_millis(50),
    );
    report(
        &format!("the same, 3 files in conflict, {on}"),
        &syncs(repo, &main, CONFLICTED).await,
        Duration::from_millis(100),
    );
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn a_sync_of_a_stack_onto_a_ref_far_ahead_with_and_without_conflicts() {
    run(async {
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

        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let client = server.client("mono");
        measure(&client, "server, over the loopback").await;
        server.stop().await;
    });
}
