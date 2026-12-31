//! A land out of a workspace's bubble cut by a power loss, at moments spread over the whole
//! land, its promotion first: on a repository of `urd-local` in the simulation, the host
//! lands, loses its power, boots and opens the repository. Whatever the moment, every
//! object the ref names is in the permanent store, read with no workspace's context; and
//! it still is once the workspace is dropped and its bubble swept.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::files::walk;
use common::{path, ws};
use urd_derive::{RootTree, derived};
use urd_engine::{
    CommitFiles, Contents, Edit, Engine, LandRequest, RefName, RefRules, RepoApi, WorkspaceName,
};
use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder, SimEnv};
use urd_local::{Local, Options};
use urd_meta::MetaBackend;
use urd_store::ObjectBackend;
use urd_types::changeset::FileKind;
use urd_types::id::ChangesetId;

const HOST: &str = "repo";

/// How the stack lands.
#[derive(Clone, Copy, Debug)]
enum Shape {
    /// On the ref's head: as it is.
    AsItIs,
    /// After another's land: rebased.
    Rebased,
}

/// What the host and the test share.
#[derive(Default)]
struct Shared {
    /// 1 once the stack is ready, 2 once the land is answered.
    phase: AtomicUsize,
    /// 1 once the test lets the land start.
    go: AtomicUsize,
    /// The boots of the host so far.
    boots: AtomicUsize,
    /// The head of the ref before the land.
    before: Mutex<Option<ChangesetId>>,
    /// What the check after the power loss found: whether the ref moved, or what is wrong.
    verdict: Mutex<Option<Result<bool, String>>>,
}

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

type SimEngine<M> = Engine<SimEnv, Local<SimEnv>, M>;

/// Commits `files` in the workspace `name` at version `expected`, through `engine`.
async fn commit<M: MetaBackend>(
    engine: &SimEngine<M>,
    name: &WorkspaceName,
    expected: u64,
    files: &[(String, String)],
) -> urd_engine::Committed {
    let edits = files
        .iter()
        .map(|(at, text)| {
            let edit = Edit::Put {
                contents: Contents::Bytes(text.as_bytes().to_vec()),
                kind: FileKind::Regular,
            };
            (path(at), edit)
        })
        .collect();
    engine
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
        .unwrap()
}

fn files(prefix: &str, count: usize) -> Vec<(String, String)> {
    (0..count)
        .map(|n| (format!("{prefix}{}/f{n}", n % 3), format!("{prefix} {n}\n")))
        .collect()
}

/// Lands the workspace `name` at version `expected` onto main.
async fn land<M: MetaBackend>(engine: &SimEngine<M>, name: &WorkspaceName, expected: u64) {
    engine
        .land(LandRequest {
            workspace: name.clone(),
            expected,
            onto: main_ref(),
            squash: false,
            message: None,
            agent: None,
        })
        .await
        .unwrap();
}

/// Makes the repository, the ref, and the workspace `w` with its stack in its bubble;
/// another's land first if the stack is to be rebased. Gives the stack's workspace version.
async fn prepare<M: MetaBackend>(engine: &SimEngine<M>, shape: Shape) -> u64 {
    let start = commit(engine, &ws("start"), 0, &files("base", 6)).await;
    engine
        .make_ref(&main_ref(), start.head, RefRules::default())
        .await
        .unwrap();
    let made = engine
        .make_workspace(&ws("w"), Some(start.head), Some(&main_ref()))
        .await
        .unwrap();
    assert!(made.bubble.is_some());
    if let Shape::Rebased = shape {
        let other = engine
            .make_workspace(&ws("other"), Some(start.head), Some(&main_ref()))
            .await
            .unwrap();
        let other_in = engine.in_workspace(&ws("other"));
        let done = commit(&other_in, &ws("other"), other.version, &files("other", 4)).await;
        land(&other_in, &ws("other"), done.version).await;
    }
    let inside = engine.in_workspace(&ws("w"));
    let first = commit(&inside, &ws("w"), made.version, &files("mine", 5)).await;
    let second = commit(&inside, &ws("w"), first.version, &files("deep/er", 5)).await;
    second.version
}

fn simulation(shared: &Arc<Shared>, shape: Shape) -> Sim<'static> {
    let mut sim = SimBuilder::new(17)
        .duration(Duration::from_hours(1))
        .build();
    let host = Arc::clone(shared);
    sim.host(HOST, move |env| {
        let shared = Arc::clone(&host);
        async move {
            let dir = Path::new("/repo");
            if shared.boots.fetch_add(1, Ordering::SeqCst) == 0 {
                let local = Local::init(env.clone(), dir, Options::default())
                    .await
                    .unwrap();
                let meta = local.meta().clone();
                let (engine, _) = Engine::init(env.clone(), local.clone(), meta)
                    .await
                    .unwrap();
                let version = prepare(&engine, shape).await;
                let head = engine.reference(&main_ref()).await.unwrap().unwrap().head;
                *shared.before.lock().unwrap() = Some(head);
                shared.phase.store(1, Ordering::SeqCst);
                while shared.go.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                land(&engine.in_workspace(&ws("w")), &ws("w"), version).await;
                shared.phase.store(2, Ordering::SeqCst);
            } else {
                let local = Local::open(env.clone(), dir, Options::default())
                    .await
                    .unwrap();
                let meta = local.meta().clone();
                let engine = Engine::open(env.clone(), local.clone(), meta)
                    .await
                    .unwrap()
                    .with_trash_days(0);
                let before = shared.before.lock().unwrap().unwrap();
                let verdict = check_then_sweep(&engine, &local, before).await;
                *shared.verdict.lock().unwrap() = Some(verdict);
                local.close().await.unwrap();
            }
            std::future::pending::<std::io::Result<()>>().await
        }
    })
    .unwrap();
    sim
}

/// Checks the ref, drops every workspace and sweeps the trash, and checks the ref again:
/// whether the ref moved past `before`.
async fn check_then_sweep<M: MetaBackend>(
    engine: &SimEngine<M>,
    local: &Local<SimEnv>,
    before: ChangesetId,
) -> Result<bool, String> {
    let head = engine
        .reference(&main_ref())
        .await
        .map_err(|e| e.to_string())?
        .ok_or("no ref")?
        .head;
    check_permanent(engine, local, head).await?;
    for name in ["w", "other", "start"] {
        if let Some(info) = engine
            .workspace_info(&ws(name))
            .await
            .map_err(|e| e.to_string())?
        {
            engine
                .delete_workspace(&ws(name), info.version)
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    tokio::time::sleep(Duration::from_millis(5)).await;
    engine.sweep_trash().await.map_err(|e| e.to_string())?;
    if !local
        .bubbles_in_trash()
        .await
        .map_err(|e| e.to_string())?
        .is_empty()
    {
        return Err("bubbles left in the trash after a sweep".to_owned());
    }
    check_permanent(engine, local, head).await?;
    Ok(head != before)
}

/// Whether every changeset of the history of `head`, its tree and its contents are in the
/// permanent store of `local`.
async fn check_permanent<M: MetaBackend>(
    engine: &SimEngine<M>,
    local: &Local<SimEnv>,
    head: ChangesetId,
) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    let mut next = vec![head];
    while let Some(id) = next.pop() {
        if !seen.insert(id) {
            continue;
        }
        if !local.has(id.hash()).await.map_err(|e| e.to_string())? {
            return Err(format!("the permanent store lacks changeset {id}"));
        }
        let Some(RootTree(tree)) = derived::<RootTree, _>(local, id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Err(format!("the permanent store lacks the tree record of {id}"));
        };
        let tree_files = walk(local, tree)
            .await
            .map_err(|problem| format!("the tree of {id}: {problem:?}"))?;
        for (at, file) in tree_files {
            if !local
                .has(file.content.hash())
                .await
                .map_err(|e| e.to_string())?
            {
                return Err(format!("the permanent store lacks the contents of {at}"));
            }
        }
        let read = engine.changesets(&[id]).await.map_err(|e| e.to_string())?;
        let changeset = read.into_iter().next().flatten().ok_or("unreadable")?;
        next.extend(changeset.parents);
    }
    Ok(())
}

/// Steps `sim` until the host is at `phase`.
fn until(sim: &mut Sim<'_>, shared: &Shared, phase: usize) {
    while shared.phase.load(Ordering::SeqCst) < phase {
        assert!(
            sim.step().unwrap(),
            "the simulation ended before phase {phase}"
        );
    }
}

/// Cuts the land at moments spread over it, and checks the repository after each.
fn cut_everywhere(shape: Shape) {
    let shared = Arc::new(Shared::default());
    let mut sim = simulation(&shared, shape);
    until(&mut sim, &shared, 1);
    let start = sim.trace().len();
    shared.go.store(1, Ordering::SeqCst);
    until(&mut sim, &shared, 2);
    let length = sim.trace().len() - start;
    assert!(length > 20, "{length} events");
    drop(sim);

    let points = 24;
    let (mut before, mut after) = (0, 0);
    for point in 0..=points {
        for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
            let shared = Arc::new(Shared::default());
            let mut sim = simulation(&shared, shape);
            until(&mut sim, &shared, 1);
            shared.go.store(1, Ordering::SeqCst);
            let at = start + length * point / points;
            while sim.trace().len() < at && shared.phase.load(Ordering::SeqCst) < 2 {
                assert!(sim.step().unwrap());
            }
            let faults = DiskFaults {
                crash_mode: mode,
                ..DiskFaults::default()
            };
            sim.set_disk_faults(HOST, faults).unwrap();
            sim.crash(HOST).unwrap();
            sim.restart(HOST).unwrap();
            let verdict = loop {
                if let Some(verdict) = shared.verdict.lock().unwrap().take() {
                    break verdict;
                }
                assert!(sim.step().unwrap(), "the check never ran");
            };
            match verdict {
                Ok(false) => before += 1,
                Ok(true) => after += 1,
                Err(why) => panic!("{shape:?} cut at {point}/{points} ({mode:?}): {why}"),
            }
        }
    }
    assert!(before > 0 && after > 0, "{before} before, {after} after");
}

#[test]
fn a_land_as_it_is_cut_at_any_moment_leaves_no_ref_naming_what_the_permanent_store_lacks() {
    cut_everywhere(Shape::AsItIs);
}

#[test]
fn a_rebased_land_cut_at_any_moment_leaves_no_ref_naming_what_the_permanent_store_lacks() {
    cut_everywhere(Shape::Rebased);
}
