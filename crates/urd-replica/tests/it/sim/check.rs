//! The checks of the simulation once the chaos ends: the hints drain, every acknowledged
//! copy is where its write said, the owners hold what their hints named, no record holds
//! two values and each call's records are a prefix; a few rounds bring every acknowledged
//! object and record to all its owners, and each digest equals a scan; then every
//! acknowledged object and record is read back with each node down in turn, and after a
//! node is lost with its disk, which rounds fill back.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use urd_env::sim::{Sim, SimEnv};
use urd_replica::{
    BoardTransport, ClusterMap, Cut, Key, NodeId, Placement, ReplicatedObjects, Request, Response,
    Switchboard, Transport,
};
use urd_store::{Namespace, ObjectBackend};
use urd_types::Hash;

use super::{CHECKER, SimMap, World, config, host, node, retire};
use crate::support::repo;

type Boot = Pin<Box<dyn Future<Output = std::io::Result<()>>>>;

/// The copies a write needs.
const W: usize = 2;
/// The owners of each key.
const R: usize = 3;
/// How long the rounds have to bring every owner to the full set: five rounds.
const ROUNDS_WAIT: Duration = Duration::from_secs(10);

/// Runs the checks: lets the writer finish, then the first checks in a client, then loses
/// a node with its disk, and reads everything back.
pub(super) fn after_chaos(sim: &mut Sim<'_>, world: &World, board: &Switchboard, map: &SimMap) {
    let limit = sim.elapsed() + Duration::from_secs(600);
    while !world.borrow().writer_done && sim.elapsed() < limit {
        sim.run_for(Duration::from_millis(100)).unwrap();
    }
    if !world.borrow().writer_done {
        world
            .borrow_mut()
            .broke("the writer did not finish once healed".to_owned());
        return;
    }
    let limit = sim.elapsed() + Duration::from_secs(120);
    while !retire(world, map) && sim.elapsed() < limit {
        sim.run_for(Duration::from_millis(100)).unwrap();
    }
    if !map.current().before.is_empty() {
        let moved = world.borrow().moved.clone();
        world.borrow_mut().broke(format!(
            "the nodes did not all move to map {} once healed: {moved:?}",
            map.current().epoch
        ));
        return;
    }
    sim.client("check", checks(world.clone(), board.clone(), map.clone()))
        .unwrap();
    sim.run().unwrap();
    let nodes = world.borrow().nodes.clone();
    let lost = nodes[sim.rng("lost").index(nodes.len())];
    world
        .borrow_mut()
        .log
        .push(format!("lose {lost} with its disk"));
    world
        .borrow_mut()
        .roots
        .insert(lost, PathBuf::from("/store-after-loss"));
    sim.crash(&host(lost)).unwrap();
    board.detach(lost);
    sim.restart(&host(lost)).unwrap();
    let (world, board, map) = (world.clone(), board.clone(), map.clone());
    sim.client("check-after-loss", move |_env: SimEnv| -> Boot {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let store = ReplicatedObjects::new(
                repo(),
                board.transport(node(CHECKER)),
                map.clone(),
                config(),
            );
            let when = format!("after {lost} was lost");
            read_back(&world, &store, &when).await;
            if world.borrow().setup.entropy {
                let transport = board.transport(node(CHECKER));
                on_all_owners(&world, &transport, &map, &when).await;
                audit(&world, &transport).await;
            }
            Ok(())
        })
    })
    .unwrap();
    sim.run().unwrap();
}

/// The checks of a healed cluster.
fn checks(world: World, board: Switchboard, map: SimMap) -> impl FnOnce(SimEnv) -> Boot {
    move |_env| {
        Box::pin(async move {
            let transport = board.transport(node(CHECKER));
            drain(&world, &transport).await;
            copies(&world, &transport).await;
            records(&world, &transport).await;
            if world.borrow().setup.entropy {
                on_all_owners(&world, &transport, &map, "once healed").await;
                audit(&world, &transport).await;
            }
            let nodes = world.borrow().nodes.clone();
            for n in nodes {
                board.cut(node(CHECKER), n, Cut::Refused);
                let store = ReplicatedObjects::new(
                    repo(),
                    board.transport(node(CHECKER)),
                    map.clone(),
                    config(),
                );
                read_back(&world, &store, &format!("with {n} down")).await;
                board.mend(node(CHECKER), n);
            }
            Ok(())
        })
    }
}

/// The nodes, in the map or not.
fn nodes(world: &World) -> Vec<NodeId> {
    world.borrow().nodes.clone()
}

/// Waits until no node holds a hint, for up to two minutes.
async fn drain(world: &World, transport: &BoardTransport) {
    let mut counts = BTreeMap::new();
    for _ in 0..240 {
        counts.clear();
        for n in nodes(world) {
            let answer =
                tokio::time::timeout(Duration::from_secs(2), transport.call(n, Request::Hints))
                    .await;
            let held = match answer {
                Ok(Ok(Response::Hints(hints))) => hints.iter().map(|(_, count)| count).sum::<u64>(),
                _ => u64::MAX,
            };
            counts.insert(n, held);
        }
        if counts.values().all(|&held| held == 0) {
            world.borrow_mut().log.push("hints drained".to_owned());
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    world
        .borrow_mut()
        .broke(format!("the hints did not drain: {counts:?}"));
}

/// Checks that each acknowledged object had `W` copies, that each holder still holds it,
/// and that each owner a hint named holds it.
async fn copies(world: &World, transport: &BoardTransport) {
    let acked = world.borrow().objects.clone();
    let mut asks: BTreeMap<NodeId, Vec<Hash>> = BTreeMap::new();
    for write in &acked {
        if write.copies.len() < W {
            world.borrow_mut().broke(format!(
                "{} was acknowledged with {} copies",
                write.object.id,
                write.copies.len()
            ));
        }
        for (holder, hinted) in &write.copies {
            asks.entry(*holder).or_default().push(write.object.id);
            if let Some(named) = hinted {
                asks.entry(*named).or_default().push(write.object.id);
            }
        }
    }
    for (n, ids) in asks {
        let held = has(transport, n, &ids).await;
        for (id, yes) in ids.iter().zip(held) {
            if !yes {
                let hinted = acked
                    .iter()
                    .any(|w| w.object.id == *id && w.copies.iter().any(|c| c.1 == Some(n)));
                let role = if hinted {
                    "the owner a hint named"
                } else {
                    "a holder"
                };
                world
                    .borrow_mut()
                    .broke(format!("{role}, {n}, lacks the acknowledged {id}"));
            }
        }
    }
}

/// Whether node `n` holds each of `ids`, asked directly.
async fn has(transport: &BoardTransport, n: NodeId, ids: &[Hash]) -> Vec<bool> {
    let mut held = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(256) {
        let request = Request::Has {
            repo: repo(),
            ns: Namespace::PUBLIC.clone(),
            ids: chunk.to_vec(),
        };
        match transport.call(n, request).await {
            Ok(Response::Held(found)) => held.extend(found),
            other => panic!("node {n} did not answer a check: {other:?}"),
        }
    }
    held
}

/// Checks the records of every call tried, on every node: one value committed for each,
/// the committed ones a prefix of the call's, and each record of an acknowledged call
/// committed on `W` nodes. A value provisional is a write under way or one that failed.
async fn records(world: &World, transport: &BoardTransport) {
    let batches = world.borrow().batches.clone();
    for (b, (records, acked)) in batches.iter().enumerate() {
        let keys: Vec<Vec<u8>> = records.iter().map(|(k, _)| k.clone()).collect();
        let mut holders = vec![0usize; keys.len()];
        for n in nodes(world) {
            let request = Request::GetRecords {
                repo: repo(),
                keys: keys.clone(),
            };
            let Ok(Response::Records(values)) = transport.call(n, request).await else {
                panic!("node {n} did not answer a check");
            };
            for (at, held) in values.into_iter().enumerate() {
                match held {
                    Some(held) if held.provisional => {}
                    Some(held) if held.value == records[at].1 => holders[at] += 1,
                    Some(_) => world
                        .borrow_mut()
                        .broke(format!("batch {b}: record {at} holds two values")),
                    None => {}
                }
            }
        }
        let found: Vec<bool> = holders.iter().map(|&h| h > 0).collect();
        if found.windows(2).any(|pair| !pair[0] && pair[1]) {
            world.borrow_mut().broke(format!(
                "batch {b}: records found out of order: {holders:?}"
            ));
        }
        if *acked && holders.iter().any(|&h| h < W) {
            world.borrow_mut().broke(format!(
                "batch {b}: acknowledged records on too few nodes: {holders:?}"
            ));
        }
    }
}

/// Reads back every acknowledged object and record through `store`, as `when` says.
async fn read_back(world: &World, store: &ReplicatedObjects<BoardTransport, SimMap>, when: &str) {
    let acked = world.borrow().objects.clone();
    for write in &acked {
        let object = &write.object;
        match store.get(object.id).await {
            Ok(Some(found)) if found.bytes == object.bytes => {}
            other => {
                let other = other.map(|found| found.map(|f| f.bytes.len()));
                world.borrow_mut().broke(format!(
                    "{when}, the acknowledged {} read as {other:?}",
                    object.id
                ));
            }
        }
    }
    let batches = world.borrow().batches.clone();
    for (b, (records, _)) in batches.iter().enumerate().filter(|(_, (_, acked))| *acked) {
        let keys: Vec<Vec<u8>> = records.iter().map(|(k, _)| k.clone()).collect();
        let expected: Vec<Option<Vec<u8>>> = records.iter().map(|(_, v)| Some(v.clone())).collect();
        match store.records(&keys).await {
            Ok(values) if values == expected => {}
            other => world.borrow_mut().broke(format!(
                "{when}, the records of batch {b} read as {other:?}"
            )),
        }
    }
    world.borrow_mut().log.push(format!("read back {when}"));
}

/// What of the acknowledged objects and records some owner lacks: for the eyes of people,
/// the first few, and how many in all.
async fn short(world: &World, transport: &BoardTransport, map: &SimMap) -> Vec<String> {
    let placement = Placement::new(&map.current());
    let mut asks: BTreeMap<NodeId, Vec<Hash>> = BTreeMap::new();
    for write in &world.borrow().objects {
        let id = write.object.id;
        for n in placement.place(&repo(), Key::Object(id), R, 0).owners {
            asks.entry(n).or_default().push(id);
        }
    }
    let mut lacks = Vec::new();
    for (n, ids) in asks {
        let held = has(transport, n, &ids).await;
        for (id, yes) in ids.iter().zip(held) {
            if !yes {
                lacks.push(format!("the owner {n} lacks the acknowledged {id}"));
            }
        }
    }
    let batches = world.borrow().batches.clone();
    let mut keys: BTreeMap<NodeId, Vec<Vec<u8>>> = BTreeMap::new();
    for (records, _) in batches.iter().filter(|(_, acked)| *acked) {
        for (key, _) in records {
            for n in placement.place(&repo(), Key::Record(key), R, 0).owners {
                keys.entry(n).or_default().push(key.clone());
            }
        }
    }
    for (n, keys) in keys {
        for chunk in keys.chunks(1024) {
            let request = Request::GetRecords {
                repo: repo(),
                keys: chunk.to_vec(),
            };
            let Ok(Response::Records(values)) = transport.call(n, request).await else {
                panic!("node {n} did not answer a check");
            };
            for (key, value) in chunk.iter().zip(values) {
                if value.is_none() {
                    let key = String::from_utf8_lossy(key);
                    lacks.push(format!("the owner {n} lacks the acknowledged record {key}"));
                }
            }
        }
    }
    lacks
}

/// Checks that rounds bring every acknowledged object and record to all its `R` owners,
/// within [`ROUNDS_WAIT`], as `when` says.
async fn on_all_owners(world: &World, transport: &BoardTransport, map: &SimMap, when: &str) {
    let start = tokio::time::Instant::now();
    loop {
        let lacks = short(world, transport, map).await;
        if lacks.is_empty() {
            let took = start.elapsed();
            world
                .borrow_mut()
                .log
                .push(format!("{when}, every owner holds all within {took:?}"));
            return;
        }
        if start.elapsed() > ROUNDS_WAIT {
            world.borrow_mut().broke(format!(
                "{when}, rounds left owners short: {} of {:?}",
                lacks.len(),
                &lacks[..lacks.len().min(3)]
            ));
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Checks that each node's digests equal a scan, and that no pull handed its store a frame
/// it had not checked.
async fn audit(world: &World, transport: &BoardTransport) {
    for n in nodes(world) {
        let answer =
            tokio::time::timeout(Duration::from_secs(30), transport.call(n, Request::Audit));
        match answer.await {
            Ok(Ok(Response::Audit(differ))) => {
                for what in differ {
                    world.borrow_mut().broke(what);
                }
            }
            other => world
                .borrow_mut()
                .broke(format!("node {n} answered an audit with {other:?}")),
        }
        let answer = transport.call(n, Request::Entropy).await;
        match answer {
            Ok(Response::Entropy(metrics)) if metrics.store_refused > 0 => {
                world.borrow_mut().broke(format!(
                    "node {n} pulled {} frames the store refused: not checked first",
                    metrics.store_refused
                ));
            }
            Ok(Response::Entropy(metrics)) => world.borrow_mut().log.push(format!(
                "node {n}: {} rounds, {} clean, {} pulled, {} damaged",
                metrics.rounds, metrics.clean_rounds, metrics.objects_pulled, metrics.damaged_found
            )),
            other => world
                .borrow_mut()
                .broke(format!("node {n} answered for its metrics with {other:?}")),
        }
    }
}
