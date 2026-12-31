//! What an amend costs on the server: an amend of the head that folds in ten files beside a
//! commit of the same ten files; an amend five below the head of a stack of ten, the five
//! above rebased, with edits none of them touch; and the versions of a change that has
//! fifty; each asked of the engine over a repository on the disk (the server's own time)
//! and of the server over the loopback. Run by hand, built for release:
//!
//! ```text
//! cargo test --release -p urdd --test it -- --ignored --nocapture amend_speed::
//! ```
//!
//! It prints each measure against its budget: the amend of the head within 10 ms of the
//! commit at the median, the amend below under 50 ms, the versions under 2 ms. It measures,
//! and fails only if a call fails or answers wrong: timings on a shared machine vary too
//! much for a verdict.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;
use std::time::Duration;

use common::{Running, Scratch, changeset_of, folder_with, run};
use tokio::time::Instant;
use urd_engine::{Amend, Contents, Edit, Engine, RepoApi, WorkspaceName};
use urd_env::RealEnv;
use urd_local::{Local, Options as LocalOptions};
use urd_types::changeset::FileKind;
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::path::RepoPath;
use urdd::Config;

/// How many commits and amends of the head are timed, after as many to warm up.
const HEADS: usize = 100;

/// How many amends below the head are timed, after a few to warm up.
const BELOW: usize = 50;

/// How many reads of the versions are timed, after as many to warm up.
const READS: usize = 1000;

/// The files a commit or an amend of the head writes.
const FILES: usize = 10;

/// The changesets of the stack amended below its head.
const STACK: usize = 10;

/// How far below the head that amend is.
const DEPTH: usize = 5;

/// The versions of the change whose versions are read.
const VERSIONS: usize = 50;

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

fn ws(text: &str) -> WorkspaceName {
    WorkspaceName::new(text).unwrap()
}

fn path(text: &str) -> RepoPath {
    RepoPath::new(text).unwrap()
}

/// The bytes of the file `file` of the round `n`.
fn bytes(file: usize, n: usize) -> Vec<u8> {
    format!("file {file}, round {n}\n{}\n", "x".repeat(200)).into_bytes()
}

/// The edits that put each of `files` as `bytes` of the round `n`, their contents put in
/// `repo` first.
async fn edits<A: RepoApi>(repo: &A, files: &[usize], n: usize) -> BTreeMap<RepoPath, Edit> {
    let contents: Vec<Vec<u8>> = files.iter().map(|&file| bytes(file, n)).collect();
    repo.put_contents(contents.clone()).await.unwrap();
    files
        .iter()
        .zip(&contents)
        .map(|(&file, bytes)| {
            let edit = Edit::Put {
                contents: Contents::Id(ContentId::of(bytes)),
                kind: FileKind::Regular,
            };
            (path(&format!("f{file}")), edit)
        })
        .collect()
}

/// An amend of `target` in the workspace `name` at `expected`, folding in `edits`.
fn amend(
    name: &WorkspaceName,
    expected: u64,
    target: ChangesetId,
    edits: BTreeMap<RepoPath, Edit>,
) -> Amend {
    Amend {
        workspace: name.clone(),
        expected,
        onto: None,
        target,
        edits,
        message: None,
        committer: None,
        agent: None,
    }
}

/// Commits ten files and amends the head with ten files, in turns, on the workspace `name`
/// of `repo`: the times of each.
async fn heads<A: RepoApi>(repo: &A, name: &WorkspaceName) -> (Vec<Duration>, Vec<Duration>) {
    let made = repo.make_workspace(name, None, None).await.unwrap();
    let (mut head, mut version) = (None::<ChangesetId>, made.version);
    let files: Vec<usize> = (0..FILES).collect();
    let (mut commits, mut amends) = (Vec::new(), Vec::new());
    for n in 0..HEADS * 2 {
        let contents: Vec<Vec<u8>> = files.iter().map(|&file| bytes(file, 2 * n)).collect();
        repo.put_contents(contents.clone()).await.unwrap();
        let names: Vec<String> = files.iter().map(|file| format!("f{file}")).collect();
        let written: Vec<(&str, &[u8])> = names
            .iter()
            .zip(&contents)
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
            .collect();
        let parents: Vec<ChangesetId> = head.into_iter().collect();
        let millis = i64::try_from(n).unwrap();
        let bytes = changeset_of(&parents, &written, millis);
        let start = Instant::now();
        let created = repo
            .create_changesets(name, vec![bytes], version)
            .await
            .unwrap();
        let commit = start.elapsed();
        version = created.version;
        let edits = edits(repo, &files, 2 * n + 1).await;
        let start = Instant::now();
        let amended = repo
            .amend(amend(name, version, created.head, edits))
            .await
            .unwrap();
        let took = start.elapsed();
        assert!(amended.changed());
        (head, version) = (amended.workspace.head, amended.workspace.version);
        if n >= HEADS {
            commits.push(commit);
            amends.push(took);
        }
    }
    commits.sort();
    amends.sort();
    (commits, amends)
}

/// Amends, again and again, the changeset five below the head of a stack of ten on the
/// workspace `name` of `repo`, each time with a file none above touches: the times.
async fn below<A: RepoApi>(repo: &A, name: &WorkspaceName) -> Vec<Duration> {
    let made = repo.make_workspace(name, None, None).await.unwrap();
    let mut stack: Vec<ChangesetId> = Vec::new();
    let mut version = made.version;
    for n in 0..STACK {
        let contents = bytes(100 + n, 0);
        repo.put_contents(vec![contents.clone()]).await.unwrap();
        let file = format!("s{n}");
        let bytes = changeset_of(
            &stack.last().copied().into_iter().collect::<Vec<_>>(),
            &[(file.as_str(), contents.as_slice())],
            i64::try_from(n).unwrap(),
        );
        let created = repo
            .create_changesets(name, vec![bytes], version)
            .await
            .unwrap();
        stack.push(created.head);
        version = created.version;
    }
    let mut times = Vec::new();
    let place = STACK - 1 - DEPTH;
    for n in 0..BELOW + 5 {
        let edits = edits(repo, &[200 + n], 0).await;
        let start = Instant::now();
        let amended = repo
            .amend(amend(name, version, stack[place], edits))
            .await
            .unwrap();
        let took = start.elapsed();
        assert_eq!(amended.rebased.len(), DEPTH);
        stack[place] = amended.new;
        for (offset, (_, new)) in amended.rebased.iter().enumerate() {
            stack[place + 1 + offset] = *new;
        }
        version = amended.workspace.version;
        if n >= 5 {
            times.push(took);
        }
    }
    times.sort();
    times
}

/// Gives a change fifty versions, by forty-nine amends of the head of the workspace `name`
/// of `repo`, then reads them again and again: the times of the reads.
async fn versions<A: RepoApi>(repo: &A, name: &WorkspaceName) -> Vec<Duration> {
    let made = repo.make_workspace(name, None, None).await.unwrap();
    let contents = bytes(300, 0);
    repo.put_contents(vec![contents.clone()]).await.unwrap();
    let mut changeset = common::changeset(&[], "v", &contents, 0);
    let change = ChangeId::from_bytes([42; 16]);
    changeset.change_id = Some(change);
    let (bytes, _) = common::encoded(&changeset);
    let created = repo
        .create_changesets(name, vec![bytes], made.version)
        .await
        .unwrap();
    let (mut head, mut version) = (created.head, created.version);
    for n in 1..VERSIONS {
        let mut call = amend(name, version, head, BTreeMap::new());
        call.message = Some(format!("version {n}"));
        let amended = repo.amend(call).await.unwrap();
        head = amended.new;
        version = amended.workspace.version;
    }
    let mut times = Vec::new();
    for n in 0..READS * 2 {
        let start = Instant::now();
        let page = repo.change_versions(change, None, 100).await.unwrap();
        let took = start.elapsed();
        assert_eq!(page.versions.len(), VERSIONS);
        if n >= READS {
            times.push(took);
        }
    }
    times.sort();
    times
}

/// Prints the measure `what` of `durations` against `budget`, at the median.
fn report(what: &str, durations: &[Duration], budget: Duration) {
    let (p50, p99) = (at(durations, 0.5), at(durations, 0.99));
    println!(
        "{what:<52} p50 {:>7.3} ms   p99 {:>7.3} ms   budget {:>2} ms: {}",
        millis(p50),
        millis(p99),
        budget.as_millis(),
        if p50 <= budget { "within" } else { "OVER" }
    );
}

/// Measures the amends and the versions of `repo`.
async fn measure<A: RepoApi>(repo: &A, on: &str) {
    let (commits, amends) = heads(repo, &ws("heads")).await;
    println!(
        "{:<52} p50 {:>7.3} ms   p99 {:>7.3} ms",
        format!("commit of 10 files, {on}"),
        millis(at(&commits, 0.5)),
        millis(at(&commits, 0.99))
    );
    let over = at(&amends, 0.5).saturating_sub(at(&commits, 0.5));
    println!(
        "{:<52} p50 {:>7.3} ms   p99 {:>7.3} ms   {:+.3} ms, budget +10 ms: {}",
        format!("amend of the head, 10 files, {on}"),
        millis(at(&amends, 0.5)),
        millis(at(&amends, 0.99)),
        millis(at(&amends, 0.5)) - millis(at(&commits, 0.5)),
        if over <= Duration::from_millis(10) {
            "within"
        } else {
            "OVER"
        }
    );
    report(
        &format!("amend 5 below the head of 10, {on}"),
        &below(repo, &ws("below")).await,
        Duration::from_millis(50),
    );
    report(
        &format!("versions of a change with 50, {on}"),
        &versions(repo, &ws("versions")).await,
        Duration::from_millis(2),
    );
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn an_amend_of_the_head_one_below_and_the_versions_of_a_change() {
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

        // The server, over the loopback.
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let client = server.client("mono");
        measure(&client, "server, over the loopback").await;
        server.stop().await;
    });
}
