//! The writer and the reader of the simulation.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use urd_env::sim::SimEnv;
use urd_replica::{BoardTransport, FixedMap, ReplicatedObjects, Switchboard};
use urd_store::{Namespace, ObjectBackend, StoreError};

use super::{Acked, READER, WRITER, World, config, node};
use crate::support::{Object, repo};

type Boot = Pin<Box<dyn Future<Output = std::io::Result<()>>>>;
type Store = ReplicatedObjects<BoardTransport, FixedMap>;

/// What the writer does next.
enum Write {
    /// Puts object `n`, of `len` bytes.
    Object(u64, usize),
    /// Sets a new batch of `len` records.
    Records(usize),
    /// Sets another value on a record of an acknowledged batch: a conflict.
    Conflict,
}

/// The store of a host that calls from `from`, with the run's deliberate bug.
fn store(world: &World, board: &Switchboard, map: &FixedMap, from: u64) -> Store {
    let store = ReplicatedObjects::new(repo(), board.transport(node(from)), map.clone(), config());
    match world.borrow().setup.bug {
        Some(bug) => store.with_bug(bug),
        None => store,
    }
}

/// The writer's software, at each boot: the writes left, one after the other. A crash
/// loses the write under way, and the writer goes on with the next when it is back.
pub(super) fn writer(world: World, board: Switchboard, map: FixedMap) -> impl Fn(SimEnv) -> Boot {
    move |_env| {
        let (world, board, map) = (world.clone(), board.clone(), map.clone());
        Box::pin(async move {
            let store = store(&world, &board, &map, WRITER);
            loop {
                let Some((n, write)) = next_write(&world) else {
                    world.borrow_mut().writer_done = true;
                    return Ok(());
                };
                match write {
                    Write::Object(id, len) => {
                        put(&world, &store, n, Object::numbered(id, len)).await;
                    }
                    Write::Records(len) => set(&world, &store, n, len).await,
                    Write::Conflict => conflict(&world, &store, n).await,
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
    }
}

/// The next write, with its number; `None` once all are done.
fn next_write(world: &World) -> Option<(usize, Write)> {
    let mut shared = world.borrow_mut();
    let n = shared.next_write;
    if n >= shared.setup.writes {
        return None;
    }
    shared.next_write += 1;
    let roll = shared.workload.below(100);
    let write = match roll {
        0..65 => {
            let len = 16 + shared.workload.index(6000);
            Write::Object(shared.setup.seed << 32 | n as u64, len)
        }
        65..95 => Write::Records(1 + shared.workload.index(12)),
        _ => Write::Conflict,
    };
    Some((n, write))
}

/// Puts `object`, and keeps it with its copies if acknowledged.
async fn put(world: &World, store: &Store, n: usize, object: Object) {
    let written = store
        .write(
            Namespace::PUBLIC,
            object.ty,
            object.id,
            object.bytes.clone(),
            None,
        )
        .await;
    let mut shared = world.borrow_mut();
    match written {
        Ok(written) => {
            let copies: Vec<String> = written
                .copies
                .iter()
                .map(|(n, h)| format!("{n}/{h:?}"))
                .collect();
            shared.log.push(format!(
                "write {n}: put {} {:?} on {copies:?}",
                object.id, written.put
            ));
            shared.objects.push(Acked {
                object,
                copies: written.copies,
            });
        }
        Err(error) => shared
            .log
            .push(format!("write {n}: put {} failed: {error}", object.id)),
    }
}

/// Sets a new batch of `len` records, and notes whether it was acknowledged.
async fn set(world: &World, store: &Store, n: usize, len: usize) {
    let records: Vec<(Vec<u8>, Vec<u8>)> = (0..len)
        .map(|i| {
            (
                format!("write {n} record {i}").into_bytes(),
                format!("{n}.{i}").into_bytes(),
            )
        })
        .collect();
    let at = {
        let mut shared = world.borrow_mut();
        shared.batches.push((records.clone(), false));
        shared.batches.len() - 1
    };
    let set = store.set_records(records).await;
    let mut shared = world.borrow_mut();
    match set {
        Ok(_) => {
            shared.batches[at].1 = true;
            shared.log.push(format!("write {n}: {len} records set"));
        }
        Err(error) => shared
            .log
            .push(format!("write {n}: {len} records failed: {error}")),
    }
}

/// Sets another value on a record of an acknowledged batch: must be refused with the value
/// it holds.
async fn conflict(world: &World, store: &Store, n: usize) {
    let target = {
        let mut shared = world.borrow_mut();
        let acked: Vec<usize> = (0..shared.batches.len())
            .filter(|&b| shared.batches[b].1)
            .collect();
        if acked.is_empty() {
            return;
        }
        let b = acked[shared.workload.index(acked.len())];
        let len = shared.batches[b].0.len();
        let at = shared.workload.index(len);
        shared.batches[b].0[at].clone()
    };
    let (key, value) = target;
    let set = store
        .set_record(key.clone(), b"another value".to_vec())
        .await;
    let mut shared = world.borrow_mut();
    match set {
        Err(StoreError::RecordConflict { existing, .. }) if existing == value => {
            shared.log.push(format!("write {n}: conflict refused"));
        }
        Err(StoreError::Failed(why)) => shared
            .log
            .push(format!("write {n}: conflict failed: {why}")),
        other => shared.broke(format!(
            "a second value for a record was answered {other:?}"
        )),
    }
}

/// The reader's software: reads acknowledged objects and records until the chaos ends,
/// and checks each answer.
pub(super) fn reader(
    world: World,
    board: Switchboard,
    map: FixedMap,
) -> impl FnOnce(SimEnv) -> Boot {
    move |_env| {
        Box::pin(async move {
            let store = store(&world, &board, &map, READER);
            while !world.borrow().stop_reading {
                tokio::time::sleep(Duration::from_millis(5)).await;
                read_object(&world, &store).await;
                read_record(&world, &store).await;
            }
            Ok(())
        })
    }
}

/// Reads an acknowledged object, and checks the answer.
async fn read_object(world: &World, store: &Store) {
    let acked = {
        let mut shared = world.borrow_mut();
        if shared.objects.is_empty() {
            return;
        }
        let len = shared.objects.len();
        let at = shared.reads.index(len);
        shared.objects[at].object.clone()
    };
    let got = store.get(acked.id).await;
    let mut shared = world.borrow_mut();
    match got {
        Ok(Some(stored)) if stored.bytes == acked.bytes && stored.ty == acked.ty => {
            shared.log.push(format!("read {}", acked.id));
        }
        Ok(Some(_)) => shared.broke(format!("a read of {} answered other bytes", acked.id)),
        Ok(None) => shared.broke(format!(
            "a read of the acknowledged {} found it absent",
            acked.id
        )),
        Err(error) => shared
            .log
            .push(format!("read {} failed: {error}", acked.id)),
    }
}

/// Reads a record of an acknowledged batch, and checks the answer.
async fn read_record(world: &World, store: &Store) {
    let (key, value) = {
        let mut shared = world.borrow_mut();
        let acked: Vec<usize> = (0..shared.batches.len())
            .filter(|&b| shared.batches[b].1)
            .collect();
        if acked.is_empty() {
            return;
        }
        let b = acked[shared.reads.index(acked.len())];
        let len = shared.batches[b].0.len();
        let at = shared.reads.index(len);
        shared.batches[b].0[at].clone()
    };
    let got = store.record(&key).await;
    let mut shared = world.borrow_mut();
    let name = String::from_utf8_lossy(&key).into_owned();
    match got {
        Ok(Some(found)) if found == value => shared.log.push(format!("read {name}")),
        Ok(Some(_)) => shared.broke(format!(
            "a read of the record {name} answered another value"
        )),
        Ok(None) => shared.broke(format!(
            "a read of the acknowledged record {name} found it absent"
        )),
        Err(error) => shared.log.push(format!("read {name} failed: {error}")),
    }
}
