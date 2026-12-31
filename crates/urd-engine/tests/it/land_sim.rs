//! Lands at once in the simulation: random stacks of random agents, landed together on one
//! ref of a repository on the simulated disk, in the order the seed's interleaving gives.
//! Whatever the order: each stack lands whole or is refused for a path another stack that
//! landed changed; each landed changeset is in the ref's log once; the ref's tree holds
//! every landed change; a stack that shares no path with another always lands; and the
//! rules of the state hold.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::time::Duration;

use common::rules::check_rules;
use common::{changes, changeset, content, encoded, path, write};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};
use tokio::task::JoinSet;
use urd_engine::{
    ConflictKind, Engine, Error, LandRefusal, LandRequest, RefName, RefRules, Refusal, RepoApi,
    WorkspaceName,
};
use urd_env::sim::{SimBuilder, SimEnv};
use urd_local::{Local, Options};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::tree::Entry;

/// The paths the agents write: two of them in one directory, and one a directory of none.
const PATHS: &[&str] = &["p0", "p1", "d/p2", "d/p3", "q/r", "s"];

/// An agent's stack: its changesets, each the places in [`PATHS`] it writes.
type Stack = Vec<Vec<usize>>;

fn stacks() -> impl Strategy<Value = Vec<Stack>> {
    let changeset = prop::collection::btree_set(0..PATHS.len(), 1..3)
        .prop_map(|set| set.into_iter().collect::<Vec<_>>());
    prop::collection::vec(prop::collection::vec(changeset, 1..3), 2..6)
}

/// The contents agent `agent` writes in its changeset `n` at path `p`.
fn number(agent: usize, n: usize, p: usize) -> u64 {
    u64::try_from(1000 + agent * 100 + n * 10 + p).unwrap()
}

/// Lands `stacks` at once in the simulation of `seed`; a broken rule is the error.
fn trial(seed: u64, stacks: Vec<Stack>) -> Result<(), String> {
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_secs(3600))
        .build();
    sim.client("test", move |env: SimEnv| async move {
        lands(env, stacks).await.map_err(io::Error::other)
    })
    .map_err(|error| error.to_string())?;
    sim.run().map_err(|error| error.to_string())
}

#[expect(
    clippy::too_many_lines,
    reason = "one simulation: the stacks made, landed at once, then every answer checked"
)]
async fn lands(env: SimEnv, stacks: Vec<Stack>) -> Result<(), String> {
    let local = Local::init(env.clone(), Path::new("/repo"), Options::default())
        .await
        .unwrap();
    let (engine, _) = Engine::init(env.clone(), local.clone(), local.meta().clone())
        .await
        .unwrap();
    let main = RefName::new("main").unwrap();
    let all: Vec<Vec<u8>> = (0..stacks.len())
        .flat_map(|agent| (0..3).flat_map(move |n| (0..PATHS.len()).map(move |p| (agent, n, p))))
        .map(|(agent, n, p)| content(number(agent, n, p)))
        .chain([content(1)])
        .collect();
    for chunk in all.chunks(1000) {
        engine.put_contents(chunk.to_vec()).await.unwrap();
    }
    let root = changeset(&[], changes([("base", write(&content(1)))]), 0);
    let (bytes, root_id) = encoded(&root);
    engine.put_changesets(vec![bytes]).await.unwrap();
    engine
        .make_ref(&main, root_id, RefRules::default())
        .await
        .unwrap();
    // Each agent's stack, on its own workspace.
    let mut prepared = Vec::new();
    for (agent, stack) in stacks.iter().enumerate() {
        let name = WorkspaceName::new(format!("agent{agent}")).unwrap();
        let info = engine
            .make_workspace(&name, Some(root_id), None)
            .await
            .unwrap();
        let mut parent = root_id;
        let mut batch = Vec::new();
        let mut ids = Vec::new();
        for (n, places) in stack.iter().enumerate() {
            let files = places
                .iter()
                .map(|&p| (PATHS[p], write(&content(number(agent, n, p)))));
            let made = changeset(
                &[parent],
                changes(files),
                i64::try_from(agent * 10 + n).unwrap(),
            );
            let (bytes, id) = encoded(&made);
            batch.push(bytes);
            ids.push(id);
            parent = id;
        }
        let created = engine
            .create_changesets(&name, batch, info.version)
            .await
            .unwrap();
        prepared.push((name, created.version, ids));
    }
    let mut tasks = JoinSet::new();
    for (agent, (name, version, _)) in prepared.iter().enumerate() {
        let engine = engine.clone();
        let request = LandRequest {
            workspace: name.clone(),
            expected: *version,
            onto: main.clone(),
            squash: false,
            message: None,
            agent: None,
        };
        tasks.spawn(async move { (agent, engine.land(request).await) });
    }
    let mut answers = BTreeMap::new();
    while let Some(done) = tasks.join_next().await {
        let (agent, answer) = done.unwrap();
        answers.insert(agent, answer);
    }
    // What each path holds, and who wrote it, from the stacks that landed.
    let paths_of =
        |agent: usize| -> BTreeSet<usize> { stacks[agent].iter().flatten().copied().collect() };
    let mut writer: BTreeMap<usize, usize> = BTreeMap::new();
    let mut landed_ids = BTreeSet::new();
    for (&agent, answer) in &answers {
        match answer {
            Ok(landed) => {
                let originals: Vec<ChangesetId> = landed
                    .landed
                    .iter()
                    .map(|(original, _)| *original)
                    .collect();
                if originals != prepared[agent].2 {
                    return Err(format!("agent {agent} landed {originals:?}, not its stack"));
                }
                landed_ids.extend(originals);
                for p in paths_of(agent) {
                    if let Some(other) = writer.insert(p, agent) {
                        return Err(format!(
                            "agents {other} and {agent} both landed {}",
                            PATHS[p]
                        ));
                    }
                }
            }
            Err(Error::Refused(Refusal::Land(why))) => {
                let LandRefusal::Conflicts(conflicts) = &**why else {
                    return Err(format!("agent {agent} refused: {why}"));
                };
                if conflicts.is_empty()
                    || conflicts
                        .iter()
                        .any(|conflict| conflict.kind != ConflictKind::BothChanged)
                {
                    return Err(format!("agent {agent} refused: {why}"));
                }
            }
            Err(error) => return Err(format!("agent {agent} failed: {error}")),
        }
    }
    // A refused stack clashed with a stack that landed; a stack alone on its paths landed.
    for (&agent, answer) in &answers {
        let mine = paths_of(agent);
        if let Err(Error::Refused(Refusal::Land(why))) = answer
            && let LandRefusal::Conflicts(conflicts) = &**why
        {
            for conflict in conflicts {
                let p = PATHS
                    .iter()
                    .position(|known| path(known) == conflict.path)
                    .ok_or_else(|| format!("a conflict at {}", conflict.path))?;
                if !mine.contains(&p) || writer.get(&p).is_none_or(|&other| other == agent) {
                    return Err(format!(
                        "agent {agent} refused at {}, which no other stack landed",
                        conflict.path
                    ));
                }
            }
        }
        let alone = (0..stacks.len())
            .filter(|&other| other != agent)
            .all(|other| paths_of(other).is_disjoint(&mine));
        if alone && answer.is_err() {
            return Err(format!("agent {agent}, alone on its paths, did not land"));
        }
    }
    // The ref holds what landed, and the base.
    let head = engine.reference(&main).await.unwrap().unwrap().head;
    for (p, known) in PATHS.iter().enumerate() {
        let found = engine.entry(head, &path(known)).await.unwrap();
        let expected = writer.get(&p).map(|&agent| {
            let n = stacks[agent]
                .iter()
                .rposition(|places| places.contains(&p))
                .unwrap();
            ContentId::of(&content(number(agent, n, p)))
        });
        let content = match found {
            Some(Entry::File { content, .. }) => Some(content),
            _ => None,
        };
        if content != expected {
            return Err(format!("{known} holds {content:?}, not {expected:?}"));
        }
    }
    let state = check_rules(&local, local.meta()).await?;
    let recorded: BTreeSet<ChangesetId> = state.landed.keys().copied().collect();
    if recorded != landed_ids {
        return Err(format!(
            "the records of lands name {recorded:?}, and {landed_ids:?} landed"
        ));
    }
    local.close().await.unwrap();
    Ok(())
}

#[test]
fn lands_at_once_in_the_simulation_land_each_stack_whole_or_refuse_a_real_clash() {
    let mut runner = TestRunner::new(Config {
        cases: 24,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&(any::<u64>(), stacks()), |(seed, stacks)| {
            let outcome = trial(seed, stacks);
            prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
            Ok(())
        })
        .unwrap();
}
