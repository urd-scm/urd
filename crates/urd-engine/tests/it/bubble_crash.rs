//! A land out of a workspace's bubble cut by a power loss, at moments spread over the whole
//! land, its promotion first: on a repository of `urd-local` in the simulation, the host
//! lands, loses its power, boots and opens the repository. Whatever the moment, every
//! object the ref names is in the permanent store, read with no workspace's context; so too
//! once a land the cut stopped is sent again, which trusts what the cut left in the
//! permanent store; and it still is once the workspaces are dropped and their bubbles
//! swept. So too for a round of
//! lands out of three bubbles, whose promotions and writes share their steps, in a
//! repository with every write durable, in one that defers durability to a barrier at
//! the end of each call, and in one whose metadata is a group too, as a server's is.
//!
//! And whatever the moment, no record of the permanent store names what it lacks: the info
//! of a content is there only with the content, the alias of its git id only with its info,
//! and a changeset known by the records of its tree and its graph, which a reader with no
//! workspace's context may name by a ref once no index entry says otherwise, is there
//! whole. Two deliberate bugs that break the promotion's order are caught so.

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
use urd_derive::{
    ALIAS_PREFIX, GraphRecord, INFO_PREFIX, RootTree, blob_content, content_info, decode_alias,
    derived, mapping_key,
};
use urd_engine::{
    Bug, CommitFiles, Contents, Edit, Engine, LandMember, LandRequest, RefName, RefRules, RepoApi,
    WorkspaceName,
};
use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder, SimEnv};
use urd_local::{Local, Options};
use urd_meta::{KeyRange, MetaBackend};
use urd_store::ObjectBackend;
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileKind};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::Object;

pub(crate) const HOST: &str = "repo";

/// How the stack lands.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Shape {
    /// On the ref's head: as it is.
    AsItIs,
    /// After another's land: rebased.
    Rebased,
    /// With the stacks of two other workspaces, each in its bubble, in one round.
    Round,
}

/// The workspaces of the stacks of a round, after `w`.
const OTHERS: [&str; 2] = ["x", "y"];

/// How the repository keeps its writes.
#[derive(Clone, Copy, Debug)]
enum Kept {
    /// Each write durable once answered.
    Durable,
    /// Durable at a barrier at the end of each call.
    Defers,
    /// Durable at a barrier at the end of each call, the metadata a group of one voter:
    /// each transaction an entry of its log, durable once answered, as a server keeps it.
    Group,
}

impl Kept {
    fn options(self) -> Options {
        match self {
            Self::Durable => Options::default(),
            Self::Defers => Options::default().with_defer(true),
            Self::Group => Options::default().with_defer(true).with_group(1),
        }
    }
}

/// What the host and the test share.
#[derive(Default)]
pub(crate) struct Shared {
    /// 1 once the stack is ready, 2 once the land is answered.
    pub(crate) phase: AtomicUsize,
    /// 1 once the test lets the land start.
    pub(crate) go: AtomicUsize,
    /// The boots of the host so far.
    pub(crate) boots: AtomicUsize,
    /// The head of the ref before the land.
    pub(crate) before: Mutex<Option<ChangesetId>>,
    /// The workspaces landing, each with its version.
    pub(crate) landing: Mutex<Vec<(WorkspaceName, u64)>>,
    /// What the check after the power loss found: whether the ref moved, or what is wrong.
    pub(crate) verdict: Mutex<Option<Result<bool, String>>>,
}

pub(crate) fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

pub(crate) type SimEngine<O, M> = Engine<SimEnv, O, M>;

/// Commits `files` in the workspace `name` at version `expected`, through `engine`.
async fn commit<O: ObjectBackend, M: MetaBackend>(
    engine: &SimEngine<O, M>,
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
async fn land<O: ObjectBackend, M: MetaBackend>(
    engine: &SimEngine<O, M>,
    name: &WorkspaceName,
    expected: u64,
) -> Result<(), String> {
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
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Lands the workspaces `landing`, each at its version, onto main in one round.
async fn land_round<O: ObjectBackend, M: MetaBackend>(
    engine: &SimEngine<O, M>,
    landing: &[(WorkspaceName, u64)],
) -> Result<(), String> {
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
        let answer = outcome.answer().expect("answered in the round");
        answer.map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Makes the repository, the ref, and the workspace `w` with its stack in its bubble;
/// another's land first if the stack is to be rebased; two other workspaces with their
/// stacks in their bubbles if they land in one round. Gives the workspaces to land, each
/// with its version.
pub(crate) async fn prepare<O: ObjectBackend, M: MetaBackend>(
    engine: &SimEngine<O, M>,
    shape: Shape,
) -> Vec<(WorkspaceName, u64)> {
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
        land(&other_in, &ws("other"), done.version).await.unwrap();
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

/// The simulation of a land of `shape` in a repository that keeps its writes as `kept`
/// says: each call ends with a barrier if it defers durability. The engine that lands has
/// the deliberate bug `bug`, if any.
fn simulation(shared: &Arc<Shared>, shape: Shape, kept: Kept, bug: Option<Bug>) -> Sim<'static> {
    let mut sim = SimBuilder::new(17)
        .duration(Duration::from_hours(1))
        .build();
    let host = Arc::clone(shared);
    sim.host(HOST, move |env| {
        let shared = Arc::clone(&host);
        async move {
            let dir = Path::new("/repo");
            let options = kept.options();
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
                let engine = match bug {
                    Some(bug) => engine.with_bug(bug),
                    None => engine,
                };
                land_all(&engine, &landing).await.unwrap();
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
                let verdict =
                    check_then_sweep(&engine, (&local, &local), before, &landing, || {}).await;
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
pub(crate) async fn land_all<O: ObjectBackend, M: MetaBackend>(
    engine: &SimEngine<O, M>,
    landing: &[(WorkspaceName, u64)],
) -> Result<(), String> {
    if let [(name, version)] = landing {
        land(&engine.in_workspace(name), name, *version).await
    } else {
        land_round(engine, landing).await
    }
}

/// Checks the ref; if it is still at `before`, lands `landing` again and checks the ref;
/// then, once `bring_back` has run, drops every workspace, sweeps the trash, and checks the ref
/// again: whether the ref had moved past `before` when the power came back. `local` is the
/// permanent store, and `scan` lists its records.
pub(crate) async fn check_then_sweep<O: ObjectBackend, M: MetaBackend>(
    engine: &SimEngine<O, M>,
    (local, scan): (&O, &impl Scan),
    before: ChangesetId,
    landing: &[(WorkspaceName, u64)],
    bring_back: impl FnOnce(),
) -> Result<bool, String> {
    let read_head = async || {
        let read = engine.reference(&main_ref()).await;
        Ok::<_, String>(read.map_err(|e| e.to_string())?.ok_or("no ref")?.head)
    };
    let found = read_head().await?;
    check_known(engine, local, scan).await?;
    check_permanent(engine, local, found, Through::NoContext).await?;
    let head = if found == before {
        land_all(engine, landing)
            .await
            .map_err(|why| format!("landing again failed: {why}"))?;
        let head = read_head().await?;
        check_permanent(engine, local, head, Through::NoContext)
            .await
            .map_err(|why| format!("once landed again: {why}"))?;
        head
    } else {
        found
    };
    bring_back();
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
    check_permanent(engine, local, head, Through::NoContext).await?;
    Ok(found != before)
}

/// How a check reads the changesets of a history.
#[derive(Clone, Copy, Debug)]
enum Through {
    /// As a caller in no workspace does: each must be known so.
    NoContext,
    /// From the permanent store as it is: each must be there.
    Store,
}

/// Whether every changeset of the history of `head`, its records, its tree and its
/// contents, each with its info and the alias of its git id, are in the permanent store of
/// `local`; each read `through` the engine or the store.
async fn check_permanent<O: ObjectBackend, M: MetaBackend>(
    engine: &SimEngine<O, M>,
    local: &O,
    head: ChangesetId,
    through: Through,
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
        let changeset = match through {
            Through::NoContext => {
                let read = engine.changesets(&[id]).await.map_err(|e| e.to_string())?;
                read.into_iter().next().flatten().ok_or("unreadable")?
            }
            Through::Store => {
                let stored = local.get(id.hash()).await.map_err(|e| e.to_string())?;
                let stored = stored.ok_or("missing")?;
                Changeset::from_bytes(&stored.bytes).map_err(|e| e.to_string())?
            }
        };
        next.extend(changeset.parents);
    }
    Ok(())
}

/// Whether no record of the permanent store of `local` names what it lacks: each info of a
/// content with the content, each alias of a git id with the info of its content, and each
/// changeset with the records of its tree and its graph, which make it known to a caller in
/// no workspace if no index entry says otherwise, whole, with its history, as
/// [`check_permanent`] says.
async fn check_known<O: ObjectBackend, M: MetaBackend>(
    engine: &SimEngine<O, M>,
    local: &O,
    scan: &impl Scan,
) -> Result<(), String> {
    for (key, _) in scan.records_under(INFO_PREFIX).await? {
        let content = content_at_end(&key);
        if !local.has(content.hash()).await.map_err(|e| e.to_string())? {
            return Err(format!("the info of {content} is set, but not the content"));
        }
    }
    for (key, value) in scan.records_under(ALIAS_PREFIX).await? {
        let content = decode_alias(&key, &value).map_err(|e| format!("{e:?}"))?;
        let info = content_info(local, content)
            .await
            .map_err(|e| e.to_string())?;
        if info.is_none() {
            return Err(format!("a git id names {content}, which has no info"));
        }
    }
    let sample = mapping_key::<RootTree>(ChangesetId::from_hash(Hash::from_bytes([0; 32])));
    for (key, _) in scan.records_under(&sample[..sample.len() - 32]).await? {
        let id = ChangesetId::from_hash(content_at_end(&key).hash());
        let graph = derived::<GraphRecord, _>(local, id).await;
        if graph.map_err(|e| e.to_string())?.is_none() {
            continue;
        }
        check_permanent(engine, local, id, Through::Store)
            .await
            .map_err(|why| format!("{id} is known by its records, but {why}"))?;
    }
    Ok(())
}

/// How a check lists the records of a permanent store.
pub(crate) trait Scan {
    /// The records a reader of the permanent store finds whose keys start with `prefix`,
    /// each with its key as the store keeps it.
    async fn records_under(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String>;
}

impl Scan for Local<SimEnv> {
    async fn records_under(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
        let prefix = [urd_local::RECORD_PREFIX, prefix].concat();
        let found = self.meta().scan(KeyRange::prefix(&prefix), 10_000).await;
        let found = found.map_err(|e| e.to_string())?.value;
        let records = found.into_iter().map(|(key, entry)| (key, entry.value));
        Ok(records.collect())
    }
}

/// The id whose 32 bytes end `key`.
fn content_at_end(key: &[u8]) -> ContentId {
    let id: [u8; 32] = key[key.len() - 32..].try_into().unwrap();
    ContentId::from_hash(Hash::from_bytes(id))
}

/// Steps `sim` until the host is at `phase`.
pub(crate) fn until(sim: &mut Sim<'_>, shared: &Shared, phase: usize) {
    while shared.phase.load(Ordering::SeqCst) < phase {
        assert!(
            sim.step().unwrap(),
            "the simulation ended before phase {phase}"
        );
    }
}

/// Cuts the land at moments spread over it, and checks the repository after each: the
/// first violation found, if any.
fn cut_everywhere(shape: Shape, kept: Kept, bug: Option<Bug>) -> Result<(), String> {
    let label = format!("{shape:?}, {kept:?}");
    cut_everywhere_in(&label, |shared, _| simulation(shared, shape, kept, bug))
}

/// Cuts the land of the simulations `simulation` makes, at moments spread over it, and
/// checks the repository after each: the first violation found, if any. `simulation` is
/// given the point of the cut, from 0 to 60; the land's length is measured with point 0.
pub(crate) fn cut_everywhere_in(
    label: &str,
    simulation: impl Fn(&Arc<Shared>, usize) -> Sim<'static>,
) -> Result<(), String> {
    let shared = Arc::new(Shared::default());
    let mut sim = simulation(&shared, 0);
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
            let mut sim = simulation(&shared, point);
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
                    return Err(format!(
                        "{label}, cut at {point}/{points} ({mode:?}): {why}"
                    ));
                }
            }
        }
    }
    assert!(before > 0 && after > 0, "{before} before, {after} after");
    Ok(())
}

#[test]
fn a_land_as_it_is_cut_at_any_moment_leaves_no_ref_naming_what_the_permanent_store_lacks() {
    cut_everywhere(Shape::AsItIs, Kept::Durable, None).unwrap();
}

#[test]
fn a_rebased_land_cut_at_any_moment_leaves_no_ref_naming_what_the_permanent_store_lacks() {
    cut_everywhere(Shape::Rebased, Kept::Durable, None).unwrap();
}

#[test]
fn a_round_of_lands_cut_at_any_moment_leaves_no_ref_naming_what_the_permanent_store_lacks() {
    cut_everywhere(Shape::Round, Kept::Durable, None).unwrap();
}

#[test]
fn a_round_of_lands_in_a_repository_that_defers_cut_at_any_moment_leaves_no_ref_lacking() {
    cut_everywhere(Shape::Round, Kept::Defers, None).unwrap();
}

#[test]
fn a_land_as_it_is_over_a_group_cut_at_any_moment_leaves_no_ref_lacking() {
    cut_everywhere(Shape::AsItIs, Kept::Group, None).unwrap();
}

#[test]
fn a_rebased_land_over_a_group_cut_at_any_moment_leaves_no_ref_lacking() {
    cut_everywhere(Shape::Rebased, Kept::Group, None).unwrap();
}

#[test]
fn a_round_of_lands_over_a_group_cut_at_any_moment_leaves_no_ref_lacking() {
    cut_everywhere(Shape::Round, Kept::Group, None).unwrap();
}

#[test]
fn promoted_records_written_before_the_objects_are_caught() {
    let found = cut_everywhere(Shape::Round, Kept::Group, Some(Bug::PromotedRecordsFirst));
    let why = found.expect_err("the bug went unseen");
    assert!(why.contains("is set, but not the content"), "{why}");
}

#[test]
fn promoted_changesets_written_after_their_records_are_caught() {
    let found = cut_everywhere(Shape::Round, Kept::Group, Some(Bug::PromotedChangesetsLast));
    let why = found.expect_err("the bug went unseen");
    assert!(why.contains("is known by its records"), "{why}");
}
