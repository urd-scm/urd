//! A land out of a workspace's bubble cut by a power loss, at moments spread over the whole
//! land, its promotion first: on a repository of `urd-local` in the simulation, the host
//! lands, loses its power, boots and opens the repository. Whatever the moment, every
//! object the ref names is in the permanent store, read with no workspace's context; so too
//! once a land the cut stopped is sent again, which trusts what the cut left in the
//! permanent store; and it still is once the workspaces are dropped and their bubbles
//! swept. So too for a round of
//! lands out of three bubbles, whose promotions and writes share their steps, in a
//! repository with every write durable and in one that defers durability to a barrier at
//! the end of each call, as a server's does.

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
use urd_derive::{GraphRecord, RootTree, blob_content, content_info, derived};
use urd_engine::{
    CommitFiles, Contents, Edit, Engine, LandMember, LandRequest, RefName, RefRules, RepoApi,
    WorkspaceName,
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
    /// With the stacks of two other workspaces, each in its bubble, in one round.
    Round,
}

/// The workspaces of the stacks of a round, after `w`.
const OTHERS: [&str; 2] = ["x", "y"];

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
    /// The workspaces landing, each with its version.
    landing: Mutex<Vec<(WorkspaceName, u64)>>,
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

/// Lands the workspaces `landing`, each at its version, onto main in one round.
async fn land_round<M: MetaBackend>(engine: &SimEngine<M>, landing: &[(WorkspaceName, u64)]) {
    let members = landing
        .iter()
        .map(|(name, expected)| {
            let request = LandRequest {
                workspace: name.clone(),
                expected: *expected,
                onto: main_ref(),
                squash: false,
                message: None,
                agent: None,
            };
            LandMember::new(engine.in_workspace(name), request)
        })
        .collect();
    for outcome in engine.land_batch(&main_ref(), members).await {
        outcome.answer().expect("answered in the round").unwrap();
    }
}

/// Makes the repository, the ref, and the workspace `w` with its stack in its bubble;
/// another's land first if the stack is to be rebased; two other workspaces with their
/// stacks in their bubbles if they land in one round. Gives the workspaces to land, each
/// with its version.
async fn prepare<M: MetaBackend>(engine: &SimEngine<M>, shape: Shape) -> Vec<(WorkspaceName, u64)> {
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
    let mut landing = vec![(ws("w"), second.version)];
    if let Shape::Round = shape {
        for name in OTHERS {
            let other = engine
                .make_workspace(&ws(name), Some(start.head), Some(&main_ref()))
                .await
                .unwrap();
            let other_in = engine.in_workspace(&ws(name));
            let done = commit(&other_in, &ws(name), other.version, &files(name, 4)).await;
            landing.push((ws(name), done.version));
        }
    }
    landing
}

/// The simulation of a land of `shape` in a repository that defers durability if `defer`
/// says so: then each call ends with a barrier.
fn simulation(shared: &Arc<Shared>, shape: Shape, defer: bool) -> Sim<'static> {
    let mut sim = SimBuilder::new(17)
        .duration(Duration::from_hours(1))
        .build();
    let host = Arc::clone(shared);
    sim.host(HOST, move |env| {
        let shared = Arc::clone(&host);
        async move {
            let dir = Path::new("/repo");
            let options = Options::default().with_defer(defer);
            if shared.boots.fetch_add(1, Ordering::SeqCst) == 0 {
                let local = Local::init(env.clone(), dir, options).await.unwrap();
                let meta = local.meta().clone();
                let (engine, _) = Engine::init(env.clone(), local.clone(), meta)
                    .await
                    .unwrap();
                let landing = prepare(&engine, shape).await;
                local.barrier().await.unwrap();
                let head = engine.reference(&main_ref()).await.unwrap().unwrap().head;
                *shared.before.lock().unwrap() = Some(head);
                shared.landing.lock().unwrap().clone_from(&landing);
                shared.phase.store(1, Ordering::SeqCst);
                while shared.go.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                land_all(&engine, &landing).await;
                local.barrier().await.unwrap();
                shared.phase.store(2, Ordering::SeqCst);
            } else {
                let local = Local::open(env.clone(), dir, options).await.unwrap();
                let meta = local.meta().clone();
                let engine = Engine::open(env.clone(), local.clone(), meta)
                    .await
                    .unwrap()
                    .with_trash_days(0);
                let before = shared.before.lock().unwrap().unwrap();
                let landing = shared.landing.lock().unwrap().clone();
                let verdict = check_then_sweep(&engine, &local, before, &landing).await;
                *shared.verdict.lock().unwrap() = Some(verdict);
                local.close().await.unwrap();
            }
            std::future::pending::<std::io::Result<()>>().await
        }
    })
    .unwrap();
    sim
}

/// Lands `landing`, the workspaces each at its version: one alone, or several in a round.
async fn land_all<M: MetaBackend>(engine: &SimEngine<M>, landing: &[(WorkspaceName, u64)]) {
    if let [(name, version)] = landing {
        land(&engine.in_workspace(name), name, *version).await;
    } else {
        land_round(engine, landing).await;
    }
}

/// Checks the ref; if it is still at `before`, lands `landing` again and checks the ref;
/// then drops every workspace, sweeps the trash, and checks the ref again: whether the ref
/// had moved past `before` when the power came back.
async fn check_then_sweep<M: MetaBackend>(
    engine: &SimEngine<M>,
    local: &Local<SimEnv>,
    before: ChangesetId,
    landing: &[(WorkspaceName, u64)],
) -> Result<bool, String> {
    let read_head = async || {
        let read = engine.reference(&main_ref()).await;
        Ok::<_, String>(read.map_err(|e| e.to_string())?.ok_or("no ref")?.head)
    };
    let found = read_head().await?;
    check_permanent(engine, local, found).await?;
    let head = if found == before {
        land_all(engine, landing).await;
        let head = read_head().await?;
        check_permanent(engine, local, head)
            .await
            .map_err(|why| format!("once landed again: {why}"))?;
        head
    } else {
        found
    };
    for name in ["w", "other", "start"].into_iter().chain(OTHERS) {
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
    Ok(found != before)
}

/// Whether every changeset of the history of `head`, its records, its tree and its
/// contents, each with its info and the alias of its git id, are in the permanent store of
/// `local`.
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
        let graph = derived::<GraphRecord, _>(local, id).await;
        if graph.map_err(|e| e.to_string())?.is_none() {
            return Err(format!(
                "the permanent store lacks the graph record of {id}"
            ));
        }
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
            let info = content_info(local, file.content).await;
            let Some(info) = info.map_err(|e| e.to_string())? else {
                return Err(format!("the permanent store lacks the info of {at}"));
            };
            if let Some(blob) = info.git {
                let alias = blob_content(local, blob).await.map_err(|e| e.to_string())?;
                if alias != Some(file.content) {
                    return Err(format!("the permanent store lacks the git alias of {at}"));
                }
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
fn cut_everywhere(shape: Shape, defer: bool) {
    let shared = Arc::new(Shared::default());
    let mut sim = simulation(&shared, shape, defer);
    until(&mut sim, &shared, 1);
    let start = sim.trace().len();
    shared.go.store(1, Ordering::SeqCst);
    until(&mut sim, &shared, 2);
    let length = sim.trace().len() - start;
    assert!(length > 20, "{length} events");
    drop(sim);

    let points = 60;
    let (mut before, mut after) = (0, 0);
    for point in 0..=points {
        for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
            let shared = Arc::new(Shared::default());
            let mut sim = simulation(&shared, shape, defer);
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
                Err(why) => {
                    panic!("{shape:?}, defer {defer}, cut at {point}/{points} ({mode:?}): {why}");
                }
            }
        }
    }
    assert!(before > 0 && after > 0, "{before} before, {after} after");
}

#[test]
fn a_land_as_it_is_cut_at_any_moment_leaves_no_ref_naming_what_the_permanent_store_lacks() {
    cut_everywhere(Shape::AsItIs, false);
}

#[test]
fn a_rebased_land_cut_at_any_moment_leaves_no_ref_naming_what_the_permanent_store_lacks() {
    cut_everywhere(Shape::Rebased, false);
}

#[test]
fn a_round_of_lands_cut_at_any_moment_leaves_no_ref_naming_what_the_permanent_store_lacks() {
    cut_everywhere(Shape::Round, false);
}

#[test]
fn a_round_of_lands_in_a_repository_that_defers_cut_at_any_moment_leaves_no_ref_lacking() {
    cut_everywhere(Shape::Round, true);
}
