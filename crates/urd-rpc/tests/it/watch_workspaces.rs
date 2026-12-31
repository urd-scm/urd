//! The watch of workspaces: for each workspace named, its moves after the version the
//! watcher held it at, from its log, or the workspace as it is; then every move, each
//! workspace's in the order of its versions, none left out and none twice, through
//! deletions and makings again. Random commits, undos, restores, deletions and makings on
//! one to four workspaces, with watchers opened at random versions, against the log; a watch
//! cut by the server's stop, opened again where it was; a watcher too slow to keep up ended
//! with `resource_exhausted`, and caught up from the log by the next; the rights of a
//! token; a beat while nothing moves; the requests refused.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use common::{MemEngine, Repo, Server, Stores, changeset, encoded, run};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};
use tokio::sync::mpsc;
use urd_auth::{Grant, Narrowing, Op, Repos, RootKey, Verifier};
use urd_engine::state::Cause;
use urd_engine::{
    Amend, Error, LogEntry, MAX_PAGE, RepoApi, Transport, TransportKind, WorkspaceName,
};
use urd_env::{Env, RealEnv};
use urd_rpc::{
    Guard, MAX_WATCHED, MOVES_BEHIND, RemoteClient, ServiceOptions, WorkspaceEvent, WorkspaceFeed,
    WorkspacePart, WorkspaceWatch,
};
use urd_store::MemObjects;
use urd_types::id::ChangesetId;

fn ws(text: &str) -> WorkspaceName {
    WorkspaceName::new(text).unwrap()
}

/// The engine of `repo`, telling `feed` of each move of a workspace.
fn telling(repo: &Repo<RealEnv>, feed: &WorkspaceFeed) -> Arc<MemEngine<RealEnv>> {
    let feed = feed.clone();
    Arc::new((*repo.engine).clone().on_workspace_move(
        move |name: &WorkspaceName, entry: &LogEntry| {
            feed.moved(name, entry);
        },
    ))
}

/// A repository `mono` served with the feed of its workspaces.
struct Watched {
    env: RealEnv,
    repo: Repo<RealEnv>,
    engine: Arc<MemEngine<RealEnv>>,
    feed: WorkspaceFeed,
    server: Server,
    client: RemoteClient,
}

impl Watched {
    async fn start() -> Self {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        Self::serve(env, repo, &ServiceOptions::default()).await
    }

    /// Serves `repo` with `options`, its engine telling a new feed.
    async fn serve(env: RealEnv, repo: Repo<RealEnv>, options: &ServiceOptions) -> Self {
        let feed = WorkspaceFeed::new();
        let engine = telling(&repo, &feed);
        let stores = Stores::new(vec![("mono", Arc::clone(&engine), MemObjects::new())])
            .with_workspace_feed("mono", feed.clone());
        let server = Server::with_router(&env, urd_rpc::router_with(stores, options)).await;
        let client = server.client(&env, "mono");
        Self {
            env,
            repo,
            engine,
            feed,
            server,
            client,
        }
    }

    /// Every move of the name `name`, oldest first, as the log holds them.
    async fn log(&self, name: &WorkspaceName) -> Vec<LogEntry> {
        all_moves(&*self.engine, name).await
    }
}

/// Every move of the name `name` in the log of `repo`, oldest first.
async fn all_moves<A: RepoApi>(repo: &A, name: &WorkspaceName) -> Vec<LogEntry> {
    let mut entries = Vec::new();
    let mut after = 0;
    loop {
        let page = repo
            .workspace_moves(name, after, MAX_PAGE)
            .await
            .unwrap()
            .unwrap();
        entries.extend(page.entries.iter().cloned());
        match page.entries.last() {
            Some(last) if page.more => after = last.version,
            _ => return entries,
        }
    }
}

/// Commits one changeset on the workspace `name` of `repo`, which holds it at `head` and
/// `version` (0 to make it): the head and version after.
async fn commit<A: RepoApi>(
    repo: &A,
    name: &WorkspaceName,
    head: Option<ChangesetId>,
    version: u64,
    n: i64,
) -> (ChangesetId, u64) {
    let (bytes, id) = encoded(&changeset(
        &head.into_iter().collect::<Vec<_>>(),
        BTreeMap::new(),
        n,
    ));
    let created = repo
        .create_changesets(name, vec![bytes], version)
        .await
        .unwrap();
    assert_eq!(created.head, id);
    (id, created.version)
}

/// What a watcher saw of each workspace: the workspace as it was, if given, and the moves
/// after it.
#[derive(Clone, Debug, Default)]
struct Seen {
    /// The workspaces as they were, in the order they came: `(version, exists, reset)`.
    now: Vec<(u64, bool, bool)>,
    moves: Vec<LogEntry>,
}

impl Seen {
    /// The version the watcher holds the workspace at, if it was given any.
    fn version(&self) -> Option<u64> {
        self.moves
            .last()
            .map(|entry| entry.version)
            .or_else(|| self.now.last().map(|now| now.0))
    }
}

/// What gives the parts of a watch: the watch, or a task that reads it.
trait Parts {
    /// The next part; `None` once the watch ended.
    async fn part(&mut self) -> Option<WorkspacePart>;
}

impl Parts for WorkspaceWatch {
    async fn part(&mut self) -> Option<WorkspacePart> {
        self.next().await.unwrap()
    }
}

/// A watch read on a task of its own as the workspaces move, as a watcher reads it: the
/// server is never held back by a watcher that does not read.
struct Reading(mpsc::UnboundedReceiver<WorkspacePart>);

impl Reading {
    fn new(mut watch: WorkspaceWatch) -> Self {
        let (parts, read) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(part) = watch.next().await.unwrap() {
                if parts.send(part).is_err() {
                    return;
                }
            }
        });
        Self(read)
    }
}

impl Parts for Reading {
    async fn part(&mut self) -> Option<WorkspacePart> {
        self.0.recv().await
    }
}

/// Reads `watch` until every workspace of `last` is held at its version there, from the
/// version `held` says it held it at first (0 if it does not say), and the part marked
/// `current` came: what was seen of each.
async fn read_until(
    watch: &mut impl Parts,
    held: &BTreeMap<WorkspaceName, u64>,
    last: &BTreeMap<WorkspaceName, u64>,
) -> BTreeMap<WorkspaceName, Seen> {
    let mut seen: BTreeMap<WorkspaceName, Seen> = BTreeMap::new();
    let mut current = 0;
    let done = |seen: &BTreeMap<WorkspaceName, Seen>, current: usize| {
        current == 1
            && last.iter().all(|(name, version)| {
                let first = held.get(name).copied().unwrap_or(0);
                seen.get(name).and_then(Seen::version).unwrap_or(first) == *version
            })
    };
    let read = async {
        while !done(&seen, current) {
            let part = watch.part().await.expect("the watch ended");
            if part.current {
                current += 1;
            }
            for event in part.events {
                match event {
                    WorkspaceEvent::Now {
                        name,
                        version,
                        exists,
                        reset,
                        ..
                    } => seen
                        .entry(name)
                        .or_default()
                        .now
                        .push((version, exists, reset)),
                    WorkspaceEvent::Moved { name, entry } => {
                        seen.entry(name).or_default().moves.push(entry);
                    }
                }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), read)
        .await
        .unwrap_or_else(|_| panic!("the watch never caught up with {last:?}: {seen:#?}"));
    assert_eq!(current, 1, "current more than once");
    seen
}

/// The version of the newest move of `log`, or 0.
fn newest(log: &[LogEntry]) -> u64 {
    log.last().map_or(0, |entry| entry.version)
}

// ---------------------------------------------------------------------------------------
// The model.

/// What a step of the model does.
#[derive(Clone, Debug)]
enum Step {
    /// A commit on a workspace; it makes it if there is none.
    Commit(usize),
    /// An undo of a workspace: a restore of the version before its last.
    Undo(usize),
    /// A restore of a version of a workspace's log, counted from its oldest.
    Restore(usize, usize),
    /// A deletion of a workspace.
    Delete(usize),
    /// A making of a workspace, with no head.
    Make(usize),
    /// A watcher opened on some workspaces, each from where `Since` says.
    Watch(Vec<(usize, Since)>),
}

/// Where a watcher starts a workspace.
#[derive(Clone, Copy, Debug)]
enum Since {
    /// From the workspace as it is.
    Now,
    /// From the version at this place of its log, counted from its oldest.
    Logged(usize),
    /// From 0, before any version.
    Zero,
    /// From a version its log does not hold.
    Unknown,
}

fn since() -> impl Strategy<Value = Since> {
    prop_oneof![
        3 => Just(Since::Now),
        4 => (0..40_usize).prop_map(Since::Logged),
        1 => Just(Since::Zero),
        1 => Just(Since::Unknown),
    ]
}

fn step(count: usize) -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => (0..count).prop_map(Step::Commit),
        2 => (0..count).prop_map(Step::Undo),
        2 => (0..count, 0..40_usize).prop_map(|(at, place)| Step::Restore(at, place)),
        1 => (0..count).prop_map(Step::Delete),
        1 => (0..count).prop_map(Step::Make),
        3 => prop::collection::vec((0..count, since()), 1..=count).prop_map(Step::Watch),
    ]
}

fn case() -> impl Strategy<Value = (usize, Vec<Step>)> {
    (1..=4_usize).prop_flat_map(|count| (Just(count), prop::collection::vec(step(count), 1..40)))
}

/// A workspace as a watcher is given it: `(version, exists, reset)`.
type Now = (u64, bool, bool);

/// A watcher of the model: its watch, and for each workspace where it started and what it
/// expects first.
struct Watcher {
    watch: Reading,
    /// For each workspace: the version after which its moves come, and the workspace as
    /// it was, if it comes first.
    starts: BTreeMap<WorkspaceName, (u64, Option<Now>)>,
}

#[allow(clippy::too_many_lines, reason = "one arm per step, in order")]
async fn check(count: usize, steps: Vec<Step>) {
    let watched = Watched::start().await;
    let client = &watched.client;
    let names: Vec<WorkspaceName> = (0..count).map(|n| ws(&format!("w{n}"))).collect();
    for name in &names {
        client.make_workspace(name, None, None).await.unwrap();
    }
    let mut watchers = Vec::new();
    let mut n = 0;
    for step in steps {
        n += 1;
        match step {
            Step::Commit(at) => {
                let now = client.workspace(&names[at]).await.unwrap();
                let (head, version) = now.map_or((None, 0), |now| (now.head, now.version));
                commit(client, &names[at], head, version, n).await;
            }
            Step::Undo(at) => {
                let Ok(page) = client.workspace_log(&names[at], None, 2).await else {
                    continue;
                };
                if let [newest, previous] = page.entries.as_slice() {
                    client
                        .restore_workspace(&names[at], previous.version, newest.version)
                        .await
                        .unwrap();
                }
            }
            Step::Restore(at, place) => {
                let Ok(page) = client.workspace_log(&names[at], None, MAX_PAGE).await else {
                    continue;
                };
                let target = page.entries[place % page.entries.len()].version;
                let now = page.entries[0].version;
                client
                    .restore_workspace(&names[at], target, now)
                    .await
                    .unwrap();
            }
            Step::Delete(at) => {
                if let Some(now) = client.workspace(&names[at]).await.unwrap() {
                    client
                        .delete_workspace(&names[at], now.version)
                        .await
                        .unwrap();
                }
            }
            Step::Make(at) => {
                if client.workspace(&names[at]).await.unwrap().is_none() {
                    client.make_workspace(&names[at], None, None).await.unwrap();
                }
            }
            Step::Watch(asked) => {
                let mut request = Vec::new();
                let mut starts = BTreeMap::new();
                for (at, since) in asked {
                    let name = names[at].clone();
                    if starts.contains_key(&name) {
                        continue;
                    }
                    let log = watched.log(&name).await;
                    let now = client.workspace(&name).await.unwrap();
                    let state = (newest(&log), now.is_some());
                    let (since, start) = match since {
                        Since::Now => (None, (state.0, Some((state.0, state.1, false)))),
                        Since::Logged(place) if !log.is_empty() => {
                            let version = log[place % log.len()].version;
                            (Some(version), (version, None))
                        }
                        Since::Logged(_) | Since::Zero => (Some(0), (0, None)),
                        Since::Unknown => (
                            Some(newest(&log) + 1_000_000),
                            (state.0, Some((state.0, state.1, true))),
                        ),
                    };
                    request.push((name.clone(), since));
                    starts.insert(name, start);
                }
                let watch = Reading::new(client.watch_workspaces(&request).await.unwrap());
                watchers.push(Watcher { watch, starts });
            }
        }
    }
    let mut logs = BTreeMap::new();
    for name in &names {
        logs.insert(name.clone(), watched.log(name).await);
    }
    for (place, mut watcher) in watchers.into_iter().enumerate() {
        let last: BTreeMap<WorkspaceName, u64> = watcher
            .starts
            .keys()
            .map(|name| (name.clone(), newest(&logs[name])))
            .collect();
        let held: BTreeMap<WorkspaceName, u64> = watcher
            .starts
            .iter()
            .map(|(name, (after, _))| (name.clone(), *after))
            .collect();
        let seen = read_until(&mut watcher.watch, &held, &last).await;
        for (name, (after, first)) in &watcher.starts {
            let seen = seen.get(name).cloned().unwrap_or_default();
            let expected: Vec<LogEntry> = logs[name]
                .iter()
                .filter(|entry| entry.version > *after)
                .cloned()
                .collect();
            assert_eq!(
                seen.now,
                first.iter().copied().collect::<Vec<_>>(),
                "watcher {place}, {name}: the workspace as it was"
            );
            assert_eq!(
                seen.moves, expected,
                "watcher {place}, {name}: every move after {after}, in order, once"
            );
        }
    }
    // The stop ends the watches, as a server's does, and with them the tasks that read them.
    watched.feed.close();
    watched.server.stop().await;
}

#[test]
fn every_watcher_sees_each_version_after_its_start_in_order_once_through_deletions() {
    let mut runner = TestRunner::new(Config {
        cases: 24,
        ..Config::default()
    });
    runner
        .run(&case(), |(count, steps)| {
            run(check(count, steps));
            Ok(())
        })
        .unwrap();
}

// ---------------------------------------------------------------------------------------
// Each rule alone.

#[test]
fn a_watch_gives_the_workspace_as_it_is_then_each_move_with_its_cause() {
    run(async {
        let watched = Watched::start().await;
        let client = &watched.client;
        let made = client.make_workspace(&ws("w"), None, None).await.unwrap();
        let mut watch = client
            .watch_workspaces(&[(ws("w"), None), (ws("gone"), None)])
            .await
            .unwrap();
        let first = watch.next().await.unwrap().unwrap();
        assert!(first.current);
        assert_eq!(
            first.events,
            [
                WorkspaceEvent::Now {
                    name: ws("w"),
                    version: made.version,
                    head: None,
                    exists: true,
                    reset: false,
                },
                WorkspaceEvent::Now {
                    name: ws("gone"),
                    version: 0,
                    head: None,
                    exists: false,
                    reset: false,
                },
            ]
        );
        let (one, v1) = commit(client, &ws("w"), None, made.version, 1).await;
        amend_undo_restore_delete(client, one, v1, made.version).await;
        let (_, again) = commit(client, &ws("gone"), None, 0, 2).await;
        let last = BTreeMap::from([
            (ws("w"), newest(&watched.log(&ws("w")).await)),
            (ws("gone"), again),
        ]);
        let mut seen: BTreeMap<WorkspaceName, Vec<LogEntry>> = BTreeMap::new();
        while last.iter().any(|(name, version)| {
            seen.get(name)
                .and_then(|moves| moves.last())
                .map(|entry| entry.version)
                != Some(*version)
        }) {
            let part = watch.next().await.unwrap().unwrap();
            assert!(!part.current);
            for event in part.events {
                match event {
                    WorkspaceEvent::Moved { name, entry } => {
                        seen.entry(name).or_default().push(entry);
                    }
                    other @ WorkspaceEvent::Now { .. } => panic!("not a move: {other:?}"),
                }
            }
        }
        assert_eq!(seen[&ws("w")], watched.log(&ws("w")).await[1..]);
        let causes: Vec<Cause> = seen[&ws("w")]
            .iter()
            .map(|entry| entry.moved.cause)
            .collect();
        assert_eq!(
            causes,
            [
                Cause::Created,
                Cause::Amended,
                Cause::Undone { version: v1 },
                Cause::Restored {
                    version: made.version
                },
                Cause::Deleted
            ]
        );
        assert_eq!(seen[&ws("w")][0].moved.after, Some(one));
        assert_eq!(seen[&ws("gone")], watched.log(&ws("gone")).await);
        // A deleted workspace, watched now: none, at the version of its deletion.
        let deleted = newest(&watched.log(&ws("w")).await);
        let mut late = client.watch_workspaces(&[(ws("w"), None)]).await.unwrap();
        assert_eq!(
            late.next().await.unwrap().unwrap().events,
            [WorkspaceEvent::Now {
                name: ws("w"),
                version: deleted,
                head: None,
                exists: false,
                reset: false,
            }]
        );
        assert_eq!(watched.feed.watchers(), 2);
        drop((watch, late));
        watched.server.stop().await;
    });
}

/// Moves the workspace `w`, its head `head` at version `version`, by an amend of its head,
/// the undo of the amend, a restore of version `made`, and its deletion.
async fn amend_undo_restore_delete(
    client: &RemoteClient,
    head: ChangesetId,
    version: u64,
    made: u64,
) {
    let amended = client
        .amend(Amend {
            workspace: ws("w"),
            expected: version,
            onto: None,
            target: head,
            edits: BTreeMap::new(),
            message: Some("again".to_owned()),
            committer: None,
            agent: None,
        })
        .await
        .unwrap();
    let undone = client
        .restore_workspace(&ws("w"), version, amended.workspace.version)
        .await
        .unwrap();
    let restored = client
        .restore_workspace(&ws("w"), made, undone.version)
        .await
        .unwrap();
    client
        .delete_workspace(&ws("w"), restored.version)
        .await
        .unwrap();
}

/// The versions of the moves of `part`.
fn versions(part: &WorkspacePart) -> Vec<u64> {
    part.events
        .iter()
        .map(|event| match event {
            WorkspaceEvent::Moved { entry, .. } => entry.version,
            other @ WorkspaceEvent::Now { .. } => panic!("not a move: {other:?}"),
        })
        .collect()
}

#[test]
fn a_move_told_late_out_of_order_or_twice_is_given_once_in_order_from_the_log() {
    run(async {
        // The feed is told by hand: the engine tells it of nothing.
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let feed = WorkspaceFeed::new();
        let stores = Stores::new(vec![("mono", Arc::clone(&repo.engine), MemObjects::new())])
            .with_workspace_feed("mono", feed.clone());
        let server = Server::with_router(
            &env,
            urd_rpc::router_with(stores, &ServiceOptions::default()),
        )
        .await;
        let client = server.client(&env, "mono");
        let made = client.make_workspace(&ws("w"), None, None).await.unwrap();
        let other = client
            .make_workspace(&ws("other"), None, None)
            .await
            .unwrap();
        let mut watch = client.watch_workspaces(&[(ws("w"), None)]).await.unwrap();
        assert!(watch.next().await.unwrap().unwrap().current);
        let (mut head, mut version) = (None, made.version);
        for n in 0..3 {
            let (id, next) = commit(&client, &ws("w"), head, version, n).await;
            (head, version) = (Some(id), next);
        }
        let log = all_moves(&*repo.engine, &ws("w")).await;
        let [_, first, second, third] = log.as_slice() else {
            panic!("{log:?}");
        };
        // Told the second before the first: both, in order.
        feed.moved(&ws("w"), second);
        assert_eq!(
            versions(&watch.next().await.unwrap().unwrap()),
            [first.version, second.version]
        );
        // Told the first late, the second again, a move of another workspace: nothing;
        // then the third.
        feed.moved(&ws("w"), first);
        feed.moved(&ws("w"), second);
        let (_, moved) = commit(&client, &ws("other"), None, other.version, 9).await;
        let others = all_moves(&*repo.engine, &ws("other")).await;
        assert_eq!(newest(&others), moved);
        feed.moved(&ws("other"), others.last().unwrap());
        feed.moved(&ws("w"), third);
        assert_eq!(
            versions(&watch.next().await.unwrap().unwrap()),
            [third.version]
        );
        drop(watch);
        server.stop().await;
    });
}

#[test]
fn a_watch_cut_by_the_servers_stop_opens_again_where_it_was_and_misses_nothing() {
    run(async {
        let watched = Watched::start().await;
        let client = &watched.client;
        let made = client.make_workspace(&ws("w"), None, None).await.unwrap();
        let mut watch = client
            .watch_workspaces(&[(ws("w"), Some(made.version))])
            .await
            .unwrap();
        let (mut head, mut version) = (None, made.version);
        for n in 0..5 {
            (head, version) = {
                let (id, version) = commit(client, &ws("w"), head, version, n).await;
                (Some(id), version)
            };
        }
        let last = BTreeMap::from([(ws("w"), version)]);
        let seen = read_until(&mut watch, &BTreeMap::new(), &last).await;
        assert_eq!(seen[&ws("w")].moves, watched.log(&ws("w")).await[1..]);
        // The server stops, ending its watches first, as it does: the watch ends.
        // Meanwhile, the workspace moves.
        let Watched {
            env,
            repo,
            server,
            feed,
            ..
        } = watched;
        feed.close();
        server.stop().await;
        assert!(!matches!(watch.next().await, Ok(Some(_))));
        let engine = Arc::clone(&repo.engine);
        for n in 5..9 {
            (head, version) = {
                let (id, version) = commit(&*engine, &ws("w"), head, version, n).await;
                (Some(id), version)
            };
        }
        engine.delete_workspace(&ws("w"), version).await.unwrap();
        engine.make_workspace(&ws("w"), head, None).await.unwrap();
        // Served again: from the last version it saw, every move since, once.
        let again = Watched::serve(env, repo, &ServiceOptions::default()).await;
        let seen_at = seen[&ws("w")].version().unwrap();
        let mut watch = again
            .client
            .watch_workspaces(&[(ws("w"), Some(seen_at))])
            .await
            .unwrap();
        let log = again.log(&ws("w")).await;
        let seen = read_until(
            &mut watch,
            &BTreeMap::from([(ws("w"), seen_at)]),
            &BTreeMap::from([(ws("w"), newest(&log))]),
        )
        .await;
        let expected: Vec<LogEntry> = log
            .into_iter()
            .filter(|entry| entry.version > seen_at)
            .collect();
        assert_eq!(expected.len(), 6);
        assert_eq!(seen[&ws("w")].now, []);
        assert_eq!(seen[&ws("w")].moves, expected);
        drop(watch);
        again.server.stop().await;
    });
}

#[test]
fn a_watcher_too_slow_to_keep_up_is_ended_and_the_next_watch_catches_up_from_the_log() {
    // On one thread, the server takes no move while the engine makes them, with no pause
    // between: the watcher is behind by all of them, whatever the speed of the machine.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let watched = Watched::start().await;
        let made = watched
            .client
            .make_workspace(&ws("w"), None, None)
            .await
            .unwrap();
        let mut watch = watched
            .client
            .watch_workspaces(&[(ws("w"), None)])
            .await
            .unwrap();
        let first = watch.next().await.unwrap().unwrap();
        assert!(first.current);
        let (mut head, mut version) = (None, made.version);
        for n in 0..(MOVES_BEHIND * 2 + 100) {
            let (id, next) = commit(
                &*watched.engine,
                &ws("w"),
                head,
                version,
                i64::try_from(n).unwrap(),
            )
            .await;
            (head, version) = (Some(id), next);
        }
        let mut seen_at = made.version;
        let ended = loop {
            match watch.next().await {
                Ok(Some(part)) => {
                    for event in part.events {
                        if let WorkspaceEvent::Moved { entry, .. } = event {
                            seen_at = entry.version;
                        }
                    }
                }
                Ok(None) => panic!("the watch ended without saying why"),
                Err(error) => break error,
            }
        };
        assert!(
            matches!(&ended, Error::Transport(Transport { detail, .. }) if detail.contains("resource_exhausted")),
            "{ended:?}"
        );
        assert!(seen_at < version, "the watcher kept up");
        // The next watch, from the last version seen, gives every move since from the log.
        let mut again = watched
            .client
            .watch_workspaces(&[(ws("w"), Some(seen_at))])
            .await
            .unwrap();
        let seen = read_until(
            &mut again,
            &BTreeMap::from([(ws("w"), seen_at)]),
            &BTreeMap::from([(ws("w"), version)]),
        )
        .await;
        let expected: Vec<LogEntry> = watched
            .log(&ws("w"))
            .await
            .into_iter()
            .filter(|entry| entry.version > seen_at)
            .collect();
        assert_eq!(seen[&ws("w")].moves, expected);
        drop(again);
        watched.server.stop().await;
    });
}

#[test]
fn a_watch_needs_a_token_that_reads_the_repository_as_reading_a_workspace_does() {
    run(async {
        let env = RealEnv::new();
        let key = RootKey::generate(&env).unwrap();
        let verifier = Arc::new(Verifier::new(key.public()));
        let options = ServiceOptions::default()
            .with_interceptor(Arc::new(Guard::repositories(env.clone(), verifier)));
        let repo = Repo::new(env.clone()).await;
        let watched = Watched::serve(env.clone(), repo, &options).await;
        let made = watched
            .engine
            .make_workspace(&ws("w"), None, None)
            .await
            .unwrap();
        let mint = |repos: Repos, op: Op| {
            key.mint(
                &env,
                &Grant {
                    user: "ada".to_owned(),
                    repos,
                    op,
                    expires: env.now() + Duration::from_hours(1),
                },
            )
            .unwrap()
        };
        let mono = Repos::One("mono".to_owned());
        let asked = [(ws("w"), None)];
        let kind_of = |result: Result<WorkspaceWatch, Error>| async move {
            let error = match result {
                Ok(mut watch) => watch.next().await.unwrap_err(),
                Err(error) => error,
            };
            match error {
                Error::Transport(Transport { kind, .. }) => kind,
                other => panic!("not refused on the way: {other:?}"),
            }
        };
        // No token; a token of another repository, told none is there.
        assert_eq!(
            kind_of(watched.client.watch_workspaces(&asked).await).await,
            TransportKind::Unauthenticated
        );
        let web = watched
            .client
            .clone()
            .with_token(&mint(Repos::One("web".to_owned()), Op::Admin));
        assert_eq!(
            kind_of(web.watch_workspaces(&asked).await).await,
            TransportKind::NoRepository
        );
        // A token that reads it, and one narrowed to reading it alone: as for reading the
        // workspace, which any reader does.
        let reader = mint(mono.clone(), Op::Read);
        let narrowed = mint(Repos::All, Op::Admin)
            .narrow(
                &env,
                &[
                    Narrowing::AtMost(Op::Read),
                    Narrowing::Repo("mono".to_owned()),
                ],
            )
            .unwrap();
        for token in [reader, narrowed] {
            let client = watched.client.clone().with_token(&token);
            assert!(client.workspace_info(&ws("w")).await.unwrap().is_some());
            let mut watch = client.watch_workspaces(&asked).await.unwrap();
            let part = watch.next().await.unwrap().unwrap();
            assert_eq!(
                part.events,
                [WorkspaceEvent::Now {
                    name: ws("w"),
                    version: made.version,
                    head: None,
                    exists: true,
                    reset: false,
                }]
            );
        }
        watched.server.stop().await;
    });
}

#[test]
fn a_silent_watch_of_workspaces_gets_a_beat() {
    run(async {
        let watched = Watched::start().await;
        let mut watch = watched
            .client
            .watch_workspaces(&[(ws("w"), None)])
            .await
            .unwrap()
            .with_silence(urd_rpc::WATCH_BEAT + Duration::from_secs(10));
        assert!(watch.next().await.unwrap().unwrap().current);
        let start = tokio::time::Instant::now();
        let beat = watch.next().await.unwrap().unwrap();
        assert!(beat.events.is_empty() && !beat.current);
        assert!(start.elapsed() + Duration::from_secs(1) >= urd_rpc::WATCH_BEAT);
        drop(watch);
        watched.server.stop().await;
    });
}

#[test]
fn a_bad_watch_of_workspaces_is_refused_and_a_server_without_a_feed_serves_none() {
    run(async {
        let watched = Watched::start().await;
        let refused = |result: Result<WorkspaceWatch, Error>| async move {
            match result {
                Ok(mut watch) => watch.next().await.unwrap_err(),
                Err(error) => error,
            }
        };
        let too_many: Vec<(WorkspaceName, Option<u64>)> = (0..=MAX_WATCHED)
            .map(|n| (ws(&format!("w{n}")), None))
            .collect();
        for asked in [
            Vec::new(),
            too_many,
            vec![(ws("w"), None), (ws("w"), Some(3))],
        ] {
            let error = refused(watched.client.watch_workspaces(&asked).await).await;
            assert!(
                matches!(
                    &error,
                    Error::Refused(_)
                        | Error::Transport(Transport {
                            kind: TransportKind::Rejected,
                            ..
                        })
                ),
                "{asked:?}: {error:?}"
            );
        }
        // As many as a watch may name: served.
        let most: Vec<(WorkspaceName, Option<u64>)> = (0..MAX_WATCHED)
            .map(|n| (ws(&format!("w{n}")), None))
            .collect();
        let mut watch = watched.client.watch_workspaces(&most).await.unwrap();
        let mut names = BTreeSet::new();
        loop {
            let part = watch.next().await.unwrap().unwrap();
            names.extend(part.events.iter().map(|event| event.name().clone()));
            if part.current {
                break;
            }
        }
        assert_eq!(names.len(), MAX_WATCHED);
        drop(watch);
        watched.server.stop().await;

        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let error = refused(
            server
                .client(&env, "mono")
                .watch_workspaces(&[(ws("w"), None)])
                .await,
        )
        .await;
        assert!(
            matches!(
                &error,
                Error::Transport(Transport {
                    kind: TransportKind::Rejected,
                    detail,
                }) if detail.contains("unimplemented")
            ),
            "{error:?}"
        );
        let error = refused(
            server
                .client(&env, "none")
                .watch_workspaces(&[(ws("w"), None)])
                .await,
        )
        .await;
        assert!(
            matches!(
                error,
                Error::Transport(Transport {
                    kind: TransportKind::NoRepository,
                    ..
                })
            ),
            "{error:?}"
        );
        server.stop().await;
    });
}
