//! The server learning from a land, cut by a power loss at moments spread over the whole
//! learning: on a repository of `urd-local` in the simulation, the host learns what a land
//! settled, loses its power, boots and opens the repository. Whatever the moment, the rules
//! of the state hold, and the resolution is kept whole or not at all: a land that meets the
//! conflict is settled by it if it is there, and refused if not.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::rules::check_rules;
use common::{changes, changeset, encoded, write};
use urd_engine::state::{decode_known_count, known_count_key};
use urd_engine::{
    Engine, Error, LandRefusal, LandRequest, NoSyntax, RefName, RefRules, Refusal, RepoApi, Step,
    WorkspaceName,
};
use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder, SimEnv};
use urd_local::{Local, Options};
use urd_meta::MetaBackend;
use urd_types::id::ChangesetId;

const HOST: &str = "repo";

/// The root's file, the ref's, a stack's, and the one the first workspace settled.
const BASE: &[u8] = b"a\nb\nc\nd\ne\nf\ng\nh\ni\n";
const ON_THE_REF: &[u8] = b"a\nb\nc\nd\ne on the ref\nf\ng\nh\ni\n";
const IN_THE_STACK: &[u8] = b"a\nb\nc\nd\ne in the stack\nf\ng\nh\ni\n";
const SETTLED: &[u8] = b"a\nb\nc\nd\ne on the ref\nf\ng\nh\ni of a\n";

/// What the host and the test share.
#[derive(Default)]
struct Shared {
    /// 1 once the land is answered, 2 once the server learned from it.
    phase: AtomicUsize,
    /// 1 once the test lets the learning start.
    go: AtomicUsize,
    /// The boots of the host so far.
    boots: AtomicUsize,
    /// What the check after the power loss found: whether the resolution is kept, or what
    /// is wrong. `None` until it ran.
    verdict: Mutex<Option<Result<bool, String>>>,
}

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

fn ws(name: &str) -> WorkspaceName {
    WorkspaceName::new(name).unwrap()
}

type SimEngine<M> = Engine<SimEnv, Local<SimEnv>, M>;

/// A changeset on `parent` writing `file` as `f`: its bytes.
fn work(parent: ChangesetId, file: &[u8], millis: i64) -> (Vec<u8>, ChangesetId) {
    encoded(&changeset(&[parent], changes([("f", write(file))]), millis))
}

async fn land<M: MetaBackend>(
    engine: &SimEngine<M>,
    workspace: &str,
    expected: u64,
) -> Result<urd_engine::Landed, Error> {
    engine
        .land(LandRequest {
            workspace: ws(workspace),
            expected,
            onto: main_ref(),
            squash: false,
            message: None,
            agent: None,
        })
        .await
}

/// Makes the repository: `main` moved past the root, the land of `a` refused, `a` synced
/// and settled and landed; and `b`, a stack that meets the same conflict, made. Gives the
/// engine and the version of `b`.
async fn made<M: MetaBackend>(env: SimEnv, local: &Local<SimEnv>, meta: M) -> (SimEngine<M>, u64) {
    let (engine, _) = Engine::init(env, local.clone(), meta).await.unwrap();
    let engine = engine.with_merger(Arc::new(NoSyntax));
    engine
        .put_contents(vec![
            BASE.to_vec(),
            ON_THE_REF.to_vec(),
            IN_THE_STACK.to_vec(),
            SETTLED.to_vec(),
        ])
        .await
        .unwrap();
    let (bytes, root) = encoded(&changeset(&[], changes([("f", write(BASE))]), 0));
    engine.put_changesets(vec![bytes]).await.unwrap();
    engine
        .make_ref(&main_ref(), root, RefRules::default())
        .await
        .unwrap();
    let mut versions = Vec::new();
    for (name, millis) in [("a", 1), ("b", 2)] {
        let info = engine
            .make_workspace(&ws(name), Some(root), None)
            .await
            .unwrap();
        let (bytes, _) = work(root, IN_THE_STACK, millis);
        let created = engine
            .create_changesets(&ws(name), vec![bytes], info.version)
            .await
            .unwrap();
        versions.push(created.version);
    }
    let (bytes, moved) = work(root, ON_THE_REF, 3);
    engine.put_changesets(vec![bytes]).await.unwrap();
    let head = engine.reference(&main_ref()).await.unwrap().unwrap();
    engine
        .move_ref(&main_ref(), moved, head.version)
        .await
        .unwrap();
    assert!(land(&engine, "a", versions[0]).await.is_err());
    let (bytes, _) = work(moved, SETTLED, 4);
    let settled = engine
        .create_changesets(&ws("a"), vec![bytes], versions[0])
        .await
        .unwrap();
    land(&engine, "a", settled.version).await.unwrap();
    (engine, versions[1])
}

/// A simulation of the host: at its first boot, it makes the repository, then learns once
/// the test says so; at each later boot, it opens the repository and checks it.
fn simulation(shared: &Arc<Shared>) -> Sim<'static> {
    let mut sim = SimBuilder::new(7).duration(Duration::from_hours(1)).build();
    let host = Arc::clone(shared);
    sim.host(HOST, move |env| {
        let shared = Arc::clone(&host);
        async move {
            let dir = Path::new("/repo");
            if shared.boots.fetch_add(1, Ordering::SeqCst) == 0 {
                let local = Local::init(env.clone(), dir, Options::default())
                    .await
                    .unwrap();
                let (engine, _) = made(env.clone(), &local, local.meta().clone()).await;
                shared.phase.store(1, Ordering::SeqCst);
                while shared.go.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                assert_eq!(engine.learn().await.unwrap().kept, 1);
                shared.phase.store(2, Ordering::SeqCst);
            } else {
                let local = Local::open(env.clone(), dir, Options::default())
                    .await
                    .unwrap();
                let engine = Engine::open(env.clone(), local.clone(), local.meta().clone())
                    .await
                    .unwrap()
                    .with_merger(Arc::new(NoSyntax));
                let verdict = check(&engine, &local).await;
                *shared.verdict.lock().unwrap() = Some(verdict);
                local.close().await.unwrap();
            }
            std::future::pending::<std::io::Result<()>>().await
        }
    })
    .unwrap();
    sim
}

/// Whether the rules hold and the resolution is whole or absent, as the module says: if
/// so, whether it is kept.
async fn check<M: MetaBackend>(
    engine: &SimEngine<M>,
    local: &Local<SimEnv>,
) -> Result<bool, String> {
    check_rules(local, local.meta()).await?;
    let key = known_count_key(&main_ref());
    let kept = match local
        .meta()
        .get(&key)
        .await
        .map_err(|e| e.to_string())?
        .value
    {
        None => 0,
        Some(entry) => {
            decode_known_count(&key, &entry.value)
                .map_err(|e| e.to_string())?
                .count
        }
    };
    let version = engine
        .workspace(&ws("b"))
        .await
        .map_err(|e| e.to_string())?
        .ok_or("no workspace b")?
        .version;
    match (kept, land(engine, "b", version).await) {
        (1, Ok(landed))
            if landed
                .merged
                .iter()
                .all(|file| file.step == Some(Step::Known)) =>
        {
            Ok(true)
        }
        (0, Err(Error::Refused(Refusal::Land(why))))
            if matches!(*why, LandRefusal::Conflicts(_)) =>
        {
            Ok(false)
        }
        (kept, answer) => Err(format!("{kept} kept, and the land answered {answer:?}")),
    }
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

#[test]
fn learning_cut_by_a_power_loss_at_any_moment_keeps_a_resolution_whole_or_not_at_all() {
    // The learning whole, to know how many events it takes.
    let shared = Arc::new(Shared::default());
    let mut sim = simulation(&shared);
    until(&mut sim, &shared, 1);
    let start = sim.trace().len();
    shared.go.store(1, Ordering::SeqCst);
    until(&mut sim, &shared, 2);
    let length = sim.trace().len() - start;
    assert!(length > 3, "{length} events");
    drop(sim);

    let points = 24;
    let (mut kept, mut lost) = (0, 0);
    for point in 0..=points {
        for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
            let shared = Arc::new(Shared::default());
            let mut sim = simulation(&shared);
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
                Ok(true) => kept += 1,
                Ok(false) => lost += 1,
                Err(why) => panic!("cut at {point}/{points} of the learning ({mode:?}): {why}"),
            }
        }
    }
    // The cuts fall before the resolution was kept, and after.
    assert!(kept > 0 && lost > 0, "{kept} kept, {lost} lost");
}
