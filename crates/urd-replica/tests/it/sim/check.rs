//! The checks of the simulation once the chaos ends: the hints drain, every acknowledged
//! copy is where its write said, the owners hold what their hints named, no record holds
//! two values and each call's records are a prefix; then every acknowledged object and
//! record is read back with each node down in turn, and after a node is lost with its disk.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use urd_env::sim::{Sim, SimEnv};
use urd_replica::{
    BoardTransport, Cut, FixedMap, NodeId, ReplicatedObjects, Request, Response, Switchboard,
    Transport,
};
use urd_store::{Namespace, ObjectBackend};
use urd_types::Hash;

use super::{CHECKER, World, config, host, node};
use crate::support::repo;

type Boot = Pin<Box<dyn Future<Output = std::io::Result<()>>>>;

/// The copies a write needs.
const W: usize = 2;

/// Runs the checks: lets the writer finish, then the first checks in a client, then loses
/// a node with its disk, and reads everything back.
pub(super) fn after_chaos(sim: &mut Sim<'_>, world: &World, board: &Switchboard, map: &FixedMap) {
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
    sim.client("check", checks(world.clone(), board.clone(), map.clone()))
        .unwrap();
    sim.run().unwrap();
    let nodes = world.borrow().setup.nodes;
    let lost = node(1 + sim.rng("lost").below(nodes));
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
            let store =
                ReplicatedObjects::new(repo(), board.transport(node(CHECKER)), map, config());
            read_back(&world, &store, &format!("after {lost} was lost")).await;
            Ok(())
        })
    })
    .unwrap();
    sim.run().unwrap();
}

/// The checks of a healed cluster.
fn checks(world: World, board: Switchboard, map: FixedMap) -> impl FnOnce(SimEnv) -> Boot {
    move |_env| {
        Box::pin(async move {
            let transport = board.transport(node(CHECKER));
            drain(&world, &transport).await;
            copies(&world, &transport).await;
            records(&world, &transport).await;
            let nodes = world.borrow().setup.nodes;
            for n in (1..=nodes).map(node) {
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

/// The nodes.
fn nodes(world: &World) -> Vec<NodeId> {
    (1..=world.borrow().setup.nodes).map(node).collect()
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

/// Checks the records of every call tried, on every node: one value for each, the found
/// ones a prefix of the call's, and each record of an acknowledged call on `W` nodes.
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
            for (at, value) in values.into_iter().enumerate() {
                match value {
                    Some(value) if value == records[at].1 => holders[at] += 1,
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
async fn read_back(world: &World, store: &ReplicatedObjects<BoardTransport, FixedMap>, when: &str) {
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
