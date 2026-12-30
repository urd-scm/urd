//! What the readable views cost through the loopback, timed. Run by hand, built for
//! release:
//!
//! ```text
//! cargo test --release -p urd-rpc --test it -- --ignored --nocapture view_speed::
//! ```
//!
//! It prints the median of each view against its budget: a changeset decoded 0.5 ms, a
//! page of 100 changesets of history 10 ms, the diff of a changeset that changes 50 text
//! files of 1,000 lines 30 ms; a page of history by path, which reads ten times as many
//! changesets as it gives, for information; and what the same work costs in process, for
//! comparison. It measures, and fails only if a call fails: timings on a shared machine vary
//! too much for a verdict.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "timings in microseconds, for a person to read"
)]

use crate::common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use common::{MemEngine, Repo, Server, changeset, encoded, path, write};
use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use tokio::time::Instant;
use urd_engine::{RepoApi, WorkspaceName};
use urd_env::RealEnv;
use urd_proto::view::v1 as pv;
use urd_types::changeset::FileChange;
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;
use urd_view::diff::{Asked, LIMITS, Old};

/// The times `measure` makes a call before it times it.
const WARM: usize = 10;

/// Times `call` `times` times, after a warm-up: each duration, sorted.
async fn measure<F, Fut>(times: usize, mut call: F) -> Vec<Duration>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    for _ in 0..WARM {
        call().await;
    }
    let mut durations = Vec::with_capacity(times);
    for _ in 0..times {
        let start = Instant::now();
        call().await;
        durations.push(start.elapsed());
    }
    durations.sort();
    durations
}

/// The duration at `quantile` of sorted `durations`.
fn at(durations: &[Duration], quantile: f64) -> Duration {
    let index = ((durations.len() - 1) as f64 * quantile).round() as usize;
    durations[index]
}

fn micros(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e6
}

/// Prints a view's median and 99th percentile through the loopback against `budget`, if
/// it has one, and its median in process.
fn report(what: &str, local: &[Duration], remote: &[Duration], budget: Option<Duration>) {
    let (p50, p99) = (at(remote, 0.5), at(remote, 0.99));
    let verdict = match budget {
        Some(budget) => format!(
            "budget {:>8.1} µs  {}",
            micros(budget),
            if p50 <= budget { "ok" } else { "OVER" }
        ),
        None => format!("{:<20}", "no budget"),
    };
    println!(
        "{what:<44} loopback p50 {:>9.1} µs  p99 {:>9.1} µs   {verdict}   (in process p50 {:.1} µs)",
        micros(p50),
        micros(p99),
        micros(at(local, 0.5)),
    );
}

/// A text of 1,000 lines, the `n`th file's: changed every 100 lines if `changed`.
fn text(n: usize, changed: bool) -> Vec<u8> {
    let mut text = String::new();
    for line in 0..1_000 {
        if changed && line % 100 == 50 {
            writeln!(text, "file {n} line {line} changed in the second changeset").unwrap();
        } else {
            writeln!(text, "file {n} line {line}: some code, as long as code is").unwrap();
        }
    }
    text.into_bytes()
}

/// Makes `changesets` in `repo`, in one batch.
async fn create(repo: &MemEngine<RealEnv>, changesets: Vec<Vec<u8>>) {
    let workspace = WorkspaceName::default_workspace();
    for chunk in changesets.chunks(100) {
        let version = repo
            .workspace(&workspace)
            .await
            .unwrap()
            .map_or(0, |workspace| workspace.version);
        repo.create_changesets(&workspace, chunk.to_vec(), version)
            .await
            .unwrap();
    }
}

/// Fills `repo`: a line of 1,000 changesets, each changing a file, then a changeset that
/// changes 50 text files of 1,000 lines. Gives the head of the line and the last changeset.
async fn fill(repo: &MemEngine<RealEnv>) -> (ChangesetId, ChangesetId) {
    let small: Vec<Vec<u8>> = (0..1_000).map(|n| format!("{n}\n").into_bytes()).collect();
    repo.put_contents(small.clone()).await.unwrap();
    let mut batch = Vec::new();
    let mut parent: Option<ChangesetId> = None;
    for (n, bytes) in small.iter().enumerate() {
        let at = path(&format!("dir{}/file{}", n % 10, n % 37));
        let made = changeset(
            &parent.into_iter().collect::<Vec<_>>(),
            [(at, write(bytes))].into(),
            i64::try_from(n).unwrap(),
        );
        let (bytes, id) = encoded(&made);
        batch.push(bytes);
        parent = Some(id);
    }
    create(repo, batch).await;
    let line_head = parent.unwrap();
    let before: Vec<Vec<u8>> = (0..50).map(|n| text(n, false)).collect();
    let after: Vec<Vec<u8>> = (0..50).map(|n| text(n, true)).collect();
    repo.put_contents(before.clone()).await.unwrap();
    repo.put_contents(after.clone()).await.unwrap();
    let files = |texts: &[Vec<u8>]| -> BTreeMap<RepoPath, FileChange> {
        texts
            .iter()
            .enumerate()
            .map(|(n, bytes)| (path(&format!("src/file{n:02}.rs")), write(bytes)))
            .collect()
    };
    let base = changeset(&[line_head], files(&before), 2_000);
    let (base_bytes, base_id) = encoded(&base);
    let changed = changeset(&[base_id], files(&after), 2_001);
    let (changed_bytes, changed_id) = encoded(&changed);
    create(repo, vec![base_bytes, changed_bytes]).await;
    (line_head, changed_id)
}

/// The client of the views of the tests.
type Client = pv::ViewClient<SharedHttp2Connection>;

/// The bytes of `id`, as a request carries them.
fn bytes(id: ChangesetId) -> Vec<u8> {
    id.hash().as_bytes().to_vec()
}

/// Times a changeset decoded: `head`, which changes one file.
async fn changesets_timings(api: &MemEngine<RealEnv>, client: &Client, head: ChangesetId) {
    let local = measure(2_000, || async {
        let found = urd_view::changeset::changesets(api, &[head]).await.unwrap();
        assert!(found[0].is_some());
    })
    .await;
    let remote = measure(2_000, || async {
        let request = pv::ChangesetsRequest {
            ids: vec![bytes(head)],
            ..Default::default()
        };
        let answer = client.changesets(request).await.unwrap().into_owned();
        assert_eq!(answer.changesets.len(), 1);
    })
    .await;
    report(
        "Changesets of one id",
        &local,
        &remote,
        Some(Duration::from_micros(500)),
    );
}

/// Times a page of 100 changesets of history from `head`, then one by path.
async fn history_timings(api: &MemEngine<RealEnv>, client: &Client, head: ChangesetId) {
    let local = measure(200, || async {
        let page = urd_view::history::page(api, &[head], &[], 100, None)
            .await
            .unwrap();
        assert_eq!(page.changesets.len(), 100);
    })
    .await;
    let remote = measure(200, || async {
        let request = pv::HistoryRequest {
            include: vec![bytes(head)],
            limit: 100,
            ..Default::default()
        };
        let answer = client.history(request).await.unwrap().into_owned();
        assert_eq!(answer.changesets.len(), 100);
    })
    .await;
    report(
        "History, a page of 100",
        &local,
        &remote,
        Some(Duration::from_millis(10)),
    );

    // A page of 100 changesets of history that change a directory, one in ten.
    let at = path("dir3");
    let local = measure(50, || async {
        let page = urd_view::history::page(api, &[head], &[], 100, Some(&at))
            .await
            .unwrap();
        assert_eq!(page.changesets.len(), 100);
    })
    .await;
    let remote = measure(50, || async {
        let request = pv::HistoryRequest {
            include: vec![bytes(head)],
            limit: 100,
            path: Some("dir3".to_owned()),
            ..Default::default()
        };
        let answer = client.history(request).await.unwrap().into_owned();
        assert_eq!(answer.changesets.len(), 100);
    })
    .await;
    report(
        "History by path, a page of 100 of 1,000",
        &local,
        &remote,
        None,
    );
}

/// Times the diff of `changed`, which changes 50 text files of 1,000 lines.
async fn diff_timings(api: &MemEngine<RealEnv>, client: &Client, changed: ChangesetId) {
    let asked = Asked {
        old: Old::FirstParent,
        new: changed,
        after: None,
        limit: 100,
        context: 3,
        limits: LIMITS,
    };
    let local = measure(50, || async {
        let page = urd_view::diff::page(api, &asked).await.unwrap();
        assert_eq!(page.files.len(), 50);
        assert!(page.files.iter().all(|file| file.omitted.is_none()));
    })
    .await;
    let remote = measure(50, || async {
        let request = pv::DiffRequest {
            to: bytes(changed),
            ..Default::default()
        };
        let answer = client.diff(request).await.unwrap().into_owned();
        assert_eq!(answer.files.len(), 50);
        assert!(answer.files.iter().all(|file| file.hunks.len() == 10));
    })
    .await;
    report(
        "Diff of 50 text files of 1,000 lines",
        &local,
        &remote,
        Some(Duration::from_millis(30)),
    );
}

#[test]
#[ignore = "timings: run by hand, built for release"]
fn the_cost_of_the_views_through_the_loopback() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let (head, changed) = fill(&repo.engine).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let connection = Http2Connection::lazy_plaintext(
            format!("http://127.0.0.1:{}", server.port).parse().unwrap(),
        )
        .shared(16);
        let client: pv::ViewClient<SharedHttp2Connection> = pv::ViewClient::new(
            connection,
            ClientConfig::new(server.url("mono").parse().unwrap()),
        );
        let api = &*repo.engine;
        changesets_timings(api, &client, head).await;
        history_timings(api, &client, head).await;
        diff_timings(api, &client, changed).await;
        server.stop().await;
    });
}
