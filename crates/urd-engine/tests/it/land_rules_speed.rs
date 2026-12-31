//! What the rules of lands cost a land on a server, over `urd-local` with every write
//! durable: a history of 2,000 files, then 100 changesets that each write 10 of them; two
//! refs at its head, one with no rules, one with every rule on (a tested tree, one
//! approval, strict, squash), and a third with every rule on and every option of who
//! approves too (the changeset's own people refused, who approves for everyone and for one
//! user with lists of models, counted per person). Each run makes a stack of 10
//! changesets, each writing one file of its own, at a base 100 behind or more, in four
//! workspaces: the same changes in each, by changesets of their own, since a changeset
//! lands once; every changeset of the ruled workspaces approved by another user, and for
//! the third ref by that user's agents as well. Each stack first lands once where it is not
//! measured, so that the measured lands find their rebased objects stored: onto a fourth
//! ref, first moved to the head of the ref without rules, for that ref; refused for want of
//! an attestation of its tree, which is then attested, for the refs with them (the two land
//! the same tree). Then each lands, squashed, onto its ref, timed.
//! A measurement, run by hand in release:
//!
//! ```text
//! cargo test --release -p urd-engine --test it -- --ignored --nocapture land_rules_speed::
//! ```
//!
//! The repository is made under `URD_LAND_DIR` if it is set, else under the build's folder
//! for tests (`CARGO_TARGET_TMPDIR`), and removed after the run. `URD_LAND_RUNS` sets the
//! runs (9 by default).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a measurement, which may panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "a measurement on the real disk, in a folder the environment may name"
)]

use crate::common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use tokio::time::Instant;

use common::{build_changes, changeset, encoded, path};
use urd_engine::{
    About, Approvals, ApproveBy, Approver, AttestationKind, Counting, Engine, Error, LandRefusal,
    LandRequest, Moves, RefName, RefRules, Refusal, RepoApi, Tested, WorkspaceName,
};
use urd_env::RealEnv;
use urd_local::{Local, Options};
use urd_meta::MetaBackend;
use urd_store::ObjectBackend;
use urd_types::agent::{Agent, AgentId, Model, ModelPattern};
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId};

const FILES: usize = 2_000;
const WRITTEN: usize = 10;
const BEHIND: usize = 100;
const STACK: usize = 10;

fn write(bytes: &[u8]) -> FileChange {
    FileChange::Change {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
        copy_from: None,
    }
}

fn name(text: &str) -> RefName {
    RefName::new(text).unwrap()
}

fn kind(text: &str) -> AttestationKind {
    AttestationKind::new(text).unwrap()
}

/// Puts a line of `count` changesets on `head` (a first of [`FILES`] files if none), each
/// after the first writing [`WRITTEN`] files drawn at random: the last.
async fn grow<E, O, M>(
    engine: &Engine<E, O, M>,
    mut head: Option<ChangesetId>,
    count: usize,
    seed: &mut u64,
) -> ChangesetId
where
    E: urd_env::Env,
    O: ObjectBackend,
    M: MetaBackend,
{
    let (mut contents, mut nodes, mut changesets) = (Vec::new(), Vec::new(), Vec::new());
    for version in 0..count {
        let files: Vec<usize> = if head.is_none() {
            (0..FILES).collect()
        } else {
            (0..WRITTEN)
                .map(|_| {
                    *seed ^= *seed << 13;
                    *seed ^= *seed >> 7;
                    *seed ^= *seed << 17;
                    usize::try_from(*seed % FILES as u64).unwrap()
                })
                .collect()
        };
        let mut changes = BTreeMap::new();
        for n in files {
            let bytes = format!("file {n}, version {version} {seed}\n").into_bytes();
            changes.insert(path(&format!("d{:02}/f{n:05}.txt", n % 100)), write(&bytes));
            contents.push(bytes);
        }
        let parents: Vec<ChangesetId> = head.into_iter().collect();
        let (file_changes, made) = build_changes(&parents, &changes);
        nodes.extend(made.into_iter().map(|node| node.bytes));
        let mut made = changeset(&parents, BTreeMap::new(), i64::try_from(version).unwrap());
        made.file_changes = file_changes;
        let (bytes, id) = encoded(&made);
        changesets.push(bytes);
        head = Some(id);
    }
    for chunk in contents.chunks(1_000) {
        engine.put_contents(chunk.to_vec()).await.unwrap();
    }
    for chunk in nodes.chunks(1_000) {
        engine.put_change_lists(chunk.to_vec()).await.unwrap();
    }
    for wave in changesets.chunks(128) {
        engine.put_changesets(wave.to_vec()).await.unwrap();
    }
    head.unwrap()
}

/// Makes the workspaces `names` at `base`, each with a stack of [`STACK`] changesets of
/// its own, each writing one file of the run's own: the same changes in each, by
/// changesets made at different times. The changesets of each workspace, and its version.
async fn stack<E, O, M>(
    engine: &Engine<E, O, M>,
    run: usize,
    names: [&str; 4],
    base: ChangesetId,
) -> (Vec<Vec<ChangesetId>>, Vec<u64>)
where
    E: urd_env::Env,
    O: ObjectBackend,
    M: MetaBackend,
{
    let contents: Vec<Vec<u8>> = (0..STACK)
        .map(|n| format!("run {run} changeset {n}\n").into_bytes())
        .collect();
    engine.put_contents(contents.clone()).await.unwrap();
    let (mut ids, mut versions) = (Vec::new(), Vec::new());
    for (time, name) in (1_000_000..).zip(names) {
        let mut parent = base;
        let (mut made, mut changesets) = (Vec::new(), Vec::new());
        for (n, bytes) in contents.iter().enumerate() {
            let changes = BTreeMap::from([(path(&format!("new/r{run}/c{n}.txt")), write(bytes))]);
            let (bytes, id) = encoded(&changeset(&[parent], changes, time));
            changesets.push(bytes);
            made.push(id);
            parent = id;
        }
        let workspace = WorkspaceName::new(name).unwrap();
        let info = engine
            .make_workspace(&workspace, Some(base), None)
            .await
            .unwrap();
        let created = engine
            .create_changesets(&workspace, changesets, info.version)
            .await
            .unwrap();
        ids.push(made);
        versions.push(created.version);
    }
    (ids, versions)
}

fn request(workspace: &str, expected: u64, onto: &str) -> LandRequest {
    LandRequest {
        workspace: WorkspaceName::new(workspace).unwrap(),
        expected,
        onto: name(onto),
        squash: true,
        message: None,
        agent: None,
    }
}

/// The rule of approvals with every option of who approves on: one approval, the
/// changeset's own people refused, agents alone for everyone, of two models, and for `bob`
/// the person or an agent of one model or later, counted once per person.
fn every_option() -> Approvals {
    Approvals {
        refuse_self: true,
        by: vec![
            ApproveBy {
                user: None,
                approver: Approver::Agent,
                models: vec![
                    ModelPattern::new("acme,large,2.0+").unwrap(),
                    ModelPattern::new("example,base,1.0").unwrap(),
                ],
            },
            ApproveBy {
                user: Some("bob".to_owned()),
                approver: Approver::Either,
                models: vec![ModelPattern::new("acme,large,2.1+").unwrap()],
            },
        ],
        counting: Counting::PerPerson,
        ..Approvals::new(1, kind("approval"))
    }
}

/// An agent of the model `model`, with the id `id` if given.
fn agent(model: &str, id: Option<&str>) -> Agent {
    Agent {
        model: Model::new(model).unwrap(),
        id: id.map(|id| AgentId::new(id).unwrap()),
        program: None,
    }
}

fn folder() -> PathBuf {
    std::env::var_os("URD_LAND_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("land-rules-speed"),
        |dir| PathBuf::from(dir).join("urd-land-rules-speed"),
    )
}

fn runs() -> usize {
    std::env::var("URD_LAND_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(9)
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

/// Lands, unmeasured, the stack of the workspaces `names` at `versions` through `lander`:
/// the fourth onto the ref `scratch`, first moved to the head of `plain`, and the second
/// onto `ruled`, refused for want of an attestation of its tree, which `ci` then attests.
async fn probe<E, O, M>(
    engine: &Engine<E, O, M>,
    lander: &Engine<E, O, M>,
    ci: &Engine<E, O, M>,
    names: [&str; 4],
    versions: &[u64],
) where
    E: urd_env::Env,
    O: ObjectBackend,
    M: MetaBackend,
{
    let plain = engine.reference(&name("plain")).await.unwrap().unwrap();
    let scratch = engine.reference(&name("scratch")).await.unwrap().unwrap();
    engine
        .move_ref(&name("scratch"), plain.head, scratch.version)
        .await
        .unwrap();
    lander
        .land(request(names[3], versions[3], "scratch"))
        .await
        .unwrap();
    match lander.land(request(names[1], versions[1], "ruled")).await {
        Err(Error::Refused(Refusal::Land(why))) => match *why {
            LandRefusal::Untested { tree, .. } => {
                ci.attest_tree(tree, &kind("ci"), None, None, None)
                    .await
                    .unwrap();
            }
            other => panic!("not untested: {other:?}"),
        },
        other => panic!("not refused: {other:?}"),
    }
}

/// Makes the refs of the trial at `head`: `plain` with no rules, `ruled` with every rule,
/// `agents` with every rule and every option of who approves, and `scratch`, which moves
/// anywhere.
async fn make_refs<E, O, M>(engine: &Engine<E, O, M>, head: ChangesetId)
where
    E: urd_env::Env,
    O: ObjectBackend,
    M: MetaBackend,
{
    let every = RefRules {
        moves: Moves::Forward,
        tested: Some(Box::new(Tested {
            kind: kind("ci"),
            by: vec!["ci".to_owned()],
        })),
        approvals: Some(Box::new(Approvals::new(1, kind("approval")))),
        strict: true,
        squash: true,
    };
    let anywhere = RefRules {
        moves: Moves::Anywhere,
        ..RefRules::default()
    };
    engine
        .make_ref(&name("plain"), head, RefRules::default())
        .await
        .unwrap();
    let agents = RefRules {
        approvals: Some(Box::new(every_option())),
        ..every.clone()
    };
    engine.make_ref(&name("ruled"), head, every).await.unwrap();
    engine
        .make_ref(&name("agents"), head, agents)
        .await
        .unwrap();
    engine
        .make_ref(&name("scratch"), head, anywhere)
        .await
        .unwrap();
}

/// Approves the stacks of `ids`: the second's by `bob`, a person; the third's by `bob`, by
/// two agents of his, and by an agent of `lander`, whose own the rule refuses.
async fn approve<E, O, M>(bob: &Engine<E, O, M>, lander: &Engine<E, O, M>, ids: &[Vec<ChangesetId>])
where
    E: urd_env::Env,
    O: ObjectBackend,
    M: MetaBackend,
{
    let (large, base_model) = (
        agent("acme,large,2.1", None),
        agent("example,base,1.0", Some("7")),
    );
    for id in &ids[1] {
        bob.attest(*id, About::Change, &kind("approval"), None, None, None)
            .await
            .unwrap();
    }
    for id in &ids[2] {
        for by in [None, Some(&large), Some(&base_model)] {
            bob.attest(*id, About::Change, &kind("approval"), None, None, by)
                .await
                .unwrap();
        }
        lander
            .attest(
                *id,
                About::Change,
                &kind("approval"),
                None,
                None,
                Some(&large),
            )
            .await
            .unwrap();
    }
}

/// Prints the medians of the lands onto each ref, and what the rules cost.
fn report(plain: &[Duration], ruled: &[Duration], agents: &[Duration], head: ChangesetId) {
    let (plain_median, ruled_median) = (median(plain.to_vec()), median(ruled.to_vec()));
    let agents_median = median(agents.to_vec());
    println!("no rules: median {plain_median:?} of {plain:?}");
    println!("every rule: median {ruled_median:?} of {ruled:?}");
    println!("every rule and every option of who approves: median {agents_median:?} of {agents:?}");
    println!(
        "summary: every option of who approves costs {:?} more a land of {STACK} \
         changesets ({agents_median:?} against {ruled_median:?})",
        agents_median.saturating_sub(ruled_median)
    );
    println!(
        "summary: every rule costs {:?} more a land of {STACK} changesets ({ruled_median:?} \
         against {plain_median:?}), the ref at {head}",
        ruled_median.saturating_sub(plain_median)
    );
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn every_rule_on_costs_a_land_of_ten_changesets_little() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let dir = folder();
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    runtime.block_on(async {
        let env = RealEnv::new();
        let local = Local::init(env.clone(), &dir, Options::default())
            .await
            .unwrap();
        let (engine, _) = Engine::init(env, local.clone(), local.meta().clone())
            .await
            .unwrap();
        let lander = engine.clone().acting_for("ada");
        let bob = engine.clone().acting_for("bob");
        let ci = engine.clone().acting_for("ci");
        let mut seed = 0x2545_f491_4f6c_dd1d;
        let base = grow(&engine, None, 1, &mut seed).await;
        let mut head = grow(&engine, Some(base), BEHIND, &mut seed).await;
        make_refs(&engine, head).await;
        let (mut plain, mut ruled, mut agents) = (Vec::new(), Vec::new(), Vec::new());
        for run in 0..runs() {
            let names = [
                format!("p{run}"),
                format!("r{run}"),
                format!("a{run}"),
                format!("s{run}"),
            ];
            let names = [
                names[0].as_str(),
                names[1].as_str(),
                names[2].as_str(),
                names[3].as_str(),
            ];
            let (ids, versions) = stack(&engine, run, names, base).await;
            approve(&bob, &lander, &ids).await;
            probe(&engine, &lander, &ci, names, &versions).await;
            let start = Instant::now();
            lander
                .land(request(names[0], versions[0], "plain"))
                .await
                .unwrap();
            plain.push(start.elapsed());
            let start = Instant::now();
            lander
                .land(request(names[1], versions[1], "ruled"))
                .await
                .unwrap();
            ruled.push(start.elapsed());
            let start = Instant::now();
            lander
                .land(request(names[2], versions[2], "agents"))
                .await
                .unwrap();
            agents.push(start.elapsed());
            head = engine
                .reference(&name("plain"))
                .await
                .unwrap()
                .unwrap()
                .head;
        }
        report(&plain, &ruled, &agents, head);
    });
    std::fs::remove_dir_all(&dir).unwrap();
}
