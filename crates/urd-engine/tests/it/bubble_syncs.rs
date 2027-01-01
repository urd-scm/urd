//! The syncs of bubbles over a group, as a server opens its repositories: `urd-local`
//! deferring durability to a barrier at the end of each call, its metadata a group of one
//! voter, in the simulation, whose trace names each sync and the file or folder it syncs.
//!
//! - Making a workspace, then its barrier: its bubble's store is made aside, and the make
//!   waits for none of it. Each step starts once the one before is done, aside too.
//! - The land of a changeset of 10 files onto the ref it starts at, then its barrier, out of
//!   a workspace made before bubbles, and out of one with a bubble: what the second adds is
//!   the promotion's.
//! - The first commit in a workspace whose bubble's store was made and never written, once
//!   the repository is opened again, against the next commit there.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{path, ws};
use urd_engine::state::{WorkspaceRecord, decode_workspace, encode_workspace, workspace_key};
use urd_engine::{
    CommitFiles, Contents, Edit, Engine, LandRequest, RefName, RefRules, RepoApi, WorkspaceName,
};
use urd_env::sim::{EventKind, Sim, SimBuilder, SimEnv, Trace};
use urd_local::{Local, Options};
use urd_meta::{MetaBackend, Txn, Write};
use urd_types::changeset::FileKind;

const HOST: &str = "repo";

/// The repository's folder.
const DIR: &str = "/repo";

/// The steps the host takes, each measured between the trace's length before and after.
const STEPS: [&str; 6] = [
    "making a workspace",
    "a land at the ref, no bubble",
    "a land at the ref, out of a bubble",
    "a first commit in a bubble's store never written, opened again",
    "the next commit in that bubble",
    "a land at the ref, out of a bubble, opened again",
];

/// What the host and the test share: the step the host is at, the step it may take next,
/// and where each step began and ended in the trace, as the test noted.
#[derive(Default)]
struct Shared {
    at: AtomicUsize,
    go: AtomicUsize,
}

type SimEngine<M> = Engine<SimEnv, Local<SimEnv>, M>;

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// Where a sync in the trace falls: the log of the group, the metadata store, the
/// permanent store of objects, a bubble's store, or a folder, as named.
fn kind_of(detail: &str) -> Option<String> {
    // The outcome follows the operation.
    let detail = detail.split(" -> ").next().unwrap_or_default();
    let detail = detail.replace('\\', "/");
    let (what, at) = if let Some(at) = detail.strip_prefix("sync_dir ") {
        ("folder", at)
    } else if let Some(at) = detail.strip_prefix("sync ") {
        ("file", at)
    } else {
        return None;
    };
    let at = at.strip_prefix(DIR).unwrap_or(at);
    let place = if at.starts_with("/meta/raft") {
        "the group's log".to_owned()
    } else if at.starts_with("/meta") {
        "the metadata store".to_owned()
    } else if at.starts_with("/objects") {
        "the permanent store".to_owned()
    } else if let Some(rest) = at.strip_prefix("/bubbles/") {
        // A bubble's folder, its store's, or a file of its store.
        let depth = rest.split('/').filter(|part| !part.is_empty()).count();
        match (what, depth) {
            ("folder", 1) => "a bubble's folder".to_owned(),
            ("folder", _) => "a bubble's store's folder".to_owned(),
            _ => "a bubble's segment".to_owned(),
        }
    } else if at == "/bubbles" || at.is_empty() || at == "/" {
        format!("the folder {at}")
    } else {
        format!("{at}")
    };
    Some(format!("{what}: {place}"))
}

/// The syncs of `trace` between events `from` and `to`, by where they fall.
fn syncs(trace: &Trace, from: usize, to: usize) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    for event in &trace.events()[from..to] {
        if event.kind != EventKind::Disk {
            continue;
        }
        if let Some(kind) = kind_of(&event.detail) {
            *found.entry(kind).or_insert(0) += 1;
        }
    }
    found
}

/// Steps `sim` until the host is past step `at`.
fn until(sim: &mut Sim<'_>, shared: &Shared, at: usize) {
    while shared.at.load(Ordering::SeqCst) < at {
        assert!(sim.step().unwrap(), "the simulation ended before step {at}");
    }
}

/// Waits until the test lets step `step` start, then notes it began.
async fn step(shared: &Shared, step: usize) {
    shared.at.store(step * 2 - 1, Ordering::SeqCst);
    while shared.go.load(Ordering::SeqCst) < step {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Notes step `step` ended.
fn done(shared: &Shared, step: usize) {
    shared.at.store(step * 2, Ordering::SeqCst);
}

/// Commits `count` files named after `tag`, in the workspace `name` at version `expected`:
/// its version after.
async fn commit<M: MetaBackend>(
    engine: &SimEngine<M>,
    name: &WorkspaceName,
    expected: u64,
    (tag, count): (&str, usize),
) -> u64 {
    let edits = (0..count)
        .map(|n| {
            let edit = Edit::Put {
                contents: Contents::Bytes(format!("{tag} {n}\n").into_bytes()),
                kind: FileKind::Regular,
            };
            (path(&format!("d{}/{tag}{n}", n % 3)), edit)
        })
        .collect();
    let committed = engine
        .in_workspace(name)
        .commit_files(CommitFiles {
            workspace: name.clone(),
            expected,
            base: None,
            edits,
            message: "work".to_owned(),
            author: None,
            land: None,
            agent: None,
        })
        .await
        .unwrap();
    committed.version
}

/// Makes the workspace `name` at the head of main, as made before bubbles if `old`: its
/// version.
async fn workspace<M: MetaBackend>(
    engine: &SimEngine<M>,
    meta: &M,
    name: &WorkspaceName,
    old: bool,
) -> u64 {
    let head = engine.reference(&main_ref()).await.unwrap().unwrap().head;
    let made = engine
        .make_workspace(name, Some(head), Some(&main_ref()))
        .await
        .unwrap();
    if !old {
        return made.version;
    }
    let key = workspace_key(name);
    let entry = meta.get(&key).await.unwrap().value.unwrap();
    let record = WorkspaceRecord {
        bubble: None,
        ..decode_workspace(&key, &entry.value).unwrap()
    };
    let txn = Txn::new(vec![], vec![Write::Put(key, encode_workspace(&record))]);
    meta.txn(txn).await.unwrap();
    engine.workspace_info(name).await.unwrap().unwrap().version
}

/// Lands the workspace `name` at version `expected` onto main.
async fn land<M: MetaBackend>(engine: &SimEngine<M>, name: &WorkspaceName, expected: u64) {
    let request = LandRequest {
        workspace: name.clone(),
        expected,
        onto: main_ref(),
        squash: false,
        message: None,
        agent: None,
    };
    engine.in_workspace(name).land(request).await.unwrap();
}

/// Opens the repository in `DIR`, or makes it: over a group, deferring durability.
async fn open(env: &SimEnv, make: bool) -> Local<SimEnv> {
    let options = Options::default().with_defer(true).with_group(1);
    if make {
        Local::init(env.clone(), Path::new(DIR), options).await
    } else {
        Local::open(env.clone(), Path::new(DIR), options).await
    }
    .unwrap()
}

/// Commits the first files in a workspace of their own, outside any bubble, and puts main
/// at it.
async fn history<M: MetaBackend>(engine: &SimEngine<M>) {
    let edits = (0..30)
        .map(|n| {
            let edit = Edit::Put {
                contents: Contents::Bytes(format!("base {n}\n").into_bytes()),
                kind: FileKind::Regular,
            };
            (path(&format!("d{}/base{n}", n % 3)), edit)
        })
        .collect();
    let committed = engine
        .commit_files(CommitFiles {
            workspace: ws("start"),
            expected: 0,
            base: None,
            edits,
            message: "base".to_owned(),
            author: None,
            land: None,
            agent: None,
        })
        .await
        .unwrap();
    engine
        .make_ref(&main_ref(), committed.head, RefRules::default())
        .await
        .unwrap();
}

/// The steps before the repository is opened again, each followed by a barrier, as a
/// server ends each call: see [`STEPS`]. Gives the workspace made at the first step, with
/// its version.
async fn first_steps<M: MetaBackend>(
    engine: &SimEngine<M>,
    (local, meta): (&Local<SimEnv>, &M),
    shared: &Shared,
) -> (WorkspaceName, u64) {
    let settle = async || local.barrier().await.unwrap();
    // Whatever is made aside is done after a second.
    let aside = async || tokio::time::sleep(Duration::from_secs(1)).await;
    history(engine).await;
    // The folder of all bubbles, made once.
    workspace(engine, meta, &ws("first"), false).await;
    settle().await;
    aside().await;
    step(shared, 1).await;
    let made = ws("made");
    let version = workspace(engine, meta, &made, false).await;
    settle().await;
    done(shared, 1);
    aside().await;
    for (n, old) in [(2, true), (3, false)] {
        let name = ws(&format!("w{n}"));
        let version = workspace(engine, meta, &name, old).await;
        let version = commit(engine, &name, version, (&format!("w{n}-"), 10)).await;
        settle().await;
        aside().await;
        step(shared, n).await;
        land(engine, &name, version).await;
        settle().await;
        done(shared, n);
    }
    (made, version)
}

/// The steps once the repository is opened again: see [`STEPS`].
async fn last_steps<M: MetaBackend>(
    engine: &SimEngine<M>,
    (local, meta): (&Local<SimEnv>, &M),
    (made, version): (WorkspaceName, u64),
    shared: &Shared,
) {
    let settle = async || local.barrier().await.unwrap();
    step(shared, 4).await;
    let version = commit(engine, &made, version, ("made-", 10)).await;
    settle().await;
    done(shared, 4);
    step(shared, 5).await;
    commit(engine, &made, version, ("again-", 10)).await;
    settle().await;
    done(shared, 5);
    let name = ws("w6");
    let version = workspace(engine, meta, &name, false).await;
    let version = commit(engine, &name, version, ("w6-", 10)).await;
    settle().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    step(shared, 6).await;
    land(engine, &name, version).await;
    settle().await;
    done(shared, 6);
}

/// The simulation: the host makes the repository, takes the first steps, closes it, opens
/// it again and takes the last.
fn simulation(shared: &Arc<Shared>) -> Sim<'static> {
    let mut sim = SimBuilder::new(23)
        .duration(Duration::from_hours(1))
        .build();
    let host = Arc::clone(shared);
    sim.host(HOST, move |env| {
        let shared = Arc::clone(&host);
        async move {
            let local = open(&env, true).await;
            let meta = local.meta().clone();
            let (engine, _) = Engine::init(env.clone(), local.clone(), meta.clone())
                .await
                .unwrap();
            let made = first_steps(&engine, (&local, &meta), &shared).await;
            drop(engine);
            local.close().await.unwrap();
            let local = open(&env, false).await;
            let meta = local.meta().clone();
            let engine = Engine::open(env.clone(), local.clone(), meta.clone())
                .await
                .unwrap();
            last_steps(&engine, (&local, &meta), made, &shared).await;
            local.close().await.unwrap();
            shared.at.store(usize::MAX, Ordering::SeqCst);
            std::future::pending::<std::io::Result<()>>().await
        }
    })
    .unwrap();
    sim
}

/// Runs the steps: the syncs of each, by where they fall.
fn measured() -> Vec<BTreeMap<String, usize>> {
    let shared = Arc::new(Shared::default());
    let mut sim = simulation(&shared);
    let mut found = Vec::new();
    for n in 1..=STEPS.len() {
        until(&mut sim, &shared, n * 2 - 1);
        let start = sim.trace().len();
        shared.go.store(n, Ordering::SeqCst);
        until(&mut sim, &shared, n * 2);
        found.push(syncs(&sim.trace(), start, sim.trace().len()));
    }
    found
}

/// The syncs of `found` that fall in `place`, files and folders.
fn at(found: &BTreeMap<String, usize>, place: &str) -> usize {
    found
        .iter()
        .filter(|(kind, _)| kind.ends_with(place))
        .map(|(_, count)| count)
        .sum()
}

#[test]
fn bubbles_over_a_group_sync_little_to_make_a_workspace_and_to_land() {
    let found = measured();
    let total = |n: usize| -> usize { found[n].values().sum() };
    for (n, what) in STEPS.iter().enumerate() {
        println!("{what}: {} syncs, {:?}", total(n), found[n]);
    }
    let [make, plain, promoted, reopened, next, again] = [0, 1, 2, 3, 4, 5];
    // Making a workspace: the entry of the log of its record, two syncs, and no more.
    assert!(total(make) <= 2, "{:?}", found[make]);
    // A promotion: one more entry of the log, for its records, and one sync of the
    // permanent store's segment before it.
    let log = "the group's log";
    for landed in [promoted, again] {
        assert!(
            at(&found[landed], log) <= at(&found[plain], log) + 2,
            "{:?} against {:?}",
            found[landed],
            found[plain]
        );
        let permanent = at(&found[landed], "the permanent store");
        assert!(permanent <= 1, "{:?}", found[landed]);
    }
    // Opened again, a bubble's store made and never written costs its first commit no sync
    // more than the next one's.
    assert!(total(reopened) <= total(next), "{found:?}");
}
