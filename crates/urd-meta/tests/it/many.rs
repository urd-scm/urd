//! Many keys read at once: the answers of a get per key, in the order given, from one
//! revision, in memory and on disk; a store closed or stopped by its disk refuses the read,
//! and one open for reading only serves it.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use support::{get_many_checked, in_sim};
use urd_env::Env;
use urd_env::sim::{DiskFaults, Sim};
use urd_meta::{LocalMeta, LocalOptions, MemMeta, MetaBackend, MetaError, Txn, Write};

fn dir() -> PathBuf {
    PathBuf::from("/data")
}

async fn open<E: Env>(env: &E) -> Result<LocalMeta<E>, MetaError> {
    LocalMeta::open(env.clone(), &dir(), LocalOptions::default()).await
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn key(n: u64) -> Vec<u8> {
    format!("k{n}").into_bytes()
}

/// Writes the keys `k0` to `k9`, in several transactions, and removes `k3` and `k7`: the
/// versions differ from key to key.
async fn fill<M: MetaBackend>(store: &M) -> Result<(), String> {
    for n in 0..10 {
        let put = Write::Put(key(n), format!("v{n}").into_bytes());
        store
            .txn(Txn::new(Vec::new(), vec![put]))
            .await
            .map_err(text)?;
    }
    let gone = vec![Write::Delete(key(3)), Write::Delete(key(7))];
    store.txn(Txn::new(Vec::new(), gone)).await.map_err(text)?;
    Ok(())
}

/// The lists read at once: none, one key, a key twice among others, keys out of order and
/// never written, every key backwards, and a long list of all of them.
fn lists() -> Vec<Vec<Vec<u8>>> {
    let mut long = Vec::new();
    for n in 0..5_000_u64 {
        long.push(key(n % 23));
    }
    vec![
        Vec::new(),
        vec![key(4)],
        vec![key(1), key(3), key(1), key(0)],
        vec![key(12), key(9), b"".to_vec(), key(2)],
        (0..10).rev().map(key).collect(),
        long,
    ]
}

async fn answers_are_gets<M: MetaBackend>(store: M) -> Result<(), String> {
    fill(&store).await?;
    for keys in lists() {
        let read = get_many_checked(&store, &keys).await?;
        if read.value.len() != keys.len() {
            return Err(format!("{} keys, {} answers", keys.len(), read.value.len()));
        }
    }
    Ok(())
}

#[test]
fn many_keys_are_answered_as_gets_one_after_another_in_memory() {
    in_sim(1, |_| answers_are_gets(MemMeta::new())).unwrap();
}

#[test]
fn many_keys_are_answered_as_gets_one_after_another_on_disk() {
    in_sim(2, |env| async move {
        let store = open(&env).await.map_err(text)?;
        answers_are_gets(store.clone()).await?;
        store.close().await.map_err(text)
    })
    .unwrap();
}

/// A writer moves two keys together, in one transaction each time, while a reader reads
/// both at once: every read sees both at one version, never one moved and not the other.
#[test]
fn a_read_of_many_keys_is_one_picture_of_one_revision() {
    for seed in 0..4 {
        in_sim(seed, |env| async move {
            let store = open(&env).await.map_err(text)?;
            let writer = {
                let store = store.clone();
                tokio::spawn(async move {
                    for i in 0_u64..300 {
                        let value = i.to_be_bytes().to_vec();
                        let writes = vec![
                            Write::Put(b"a".to_vec(), value.clone()),
                            Write::Put(b"b".to_vec(), value),
                        ];
                        store.txn(Txn::new(Vec::new(), writes)).await?;
                    }
                    Ok::<_, MetaError>(())
                })
            };
            let mut reads = 0;
            while !writer.is_finished() {
                let read = store
                    .get_many(vec![b"a".to_vec(), b"b".to_vec()])
                    .await
                    .map_err(text)?;
                let [a, b] = read.value.as_slice() else {
                    return Err(format!("two keys, {} answers", read.value.len()));
                };
                if a != b || a.as_ref().is_some_and(|a| a.version > read.revision) {
                    return Err(format!(
                        "read {reads} at revision {}: {a:?} and {b:?}",
                        read.revision
                    ));
                }
                reads += 1;
            }
            writer.await.map_err(text)?.map_err(text)?;
            if reads < 10 {
                return Err(format!("only {reads} reads while the writer ran"));
            }
            store.close().await.map_err(text)
        })
        .unwrap();
    }
}

#[test]
fn a_closed_store_refuses_a_read_of_many_keys() {
    in_sim(5, |env| async move {
        let store = open(&env).await.map_err(text)?;
        let other = store.clone();
        store.close().await.map_err(text)?;
        for keys in [Vec::new(), vec![key(1), key(2)]] {
            match other.get_many(keys).await {
                Err(MetaError::Closed) => {}
                answer => return Err(format!("a closed store answered {answer:?}")),
            }
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_store_open_for_reading_only_reads_many_keys() {
    in_sim(6, |env| async move {
        let store = open(&env).await.map_err(text)?;
        fill(&store).await?;
        store.close().await.map_err(text)?;
        let reader = LocalMeta::open_reading(env.clone(), &dir(), LocalOptions::default())
            .await
            .map_err(text)?
            .ok_or("a store closed cleanly opens for reading")?;
        for keys in lists() {
            get_many_checked(&reader, &keys).await?;
        }
        reader.close().await.map_err(text)
    })
    .unwrap();
}

#[test]
fn a_store_stopped_by_its_disk_refuses_a_read_of_many_keys() {
    let results = Rc::new(RefCell::new(Vec::new()));
    let mut sim = Sim::new(7);
    let log = results.clone();
    sim.host("store", move |env| {
        let log = log.clone();
        async move {
            let store = open(&env).await.map_err(std::io::Error::other)?;
            for i in 0_u64.. {
                let put = Write::Put(i.to_be_bytes().to_vec(), Vec::new());
                if store.txn(Txn::new(Vec::new(), vec![put])).await.is_err() {
                    break;
                }
            }
            let many = store.get_many(vec![key(1), key(2)]).await;
            let none = store.get_many(Vec::new()).await;
            log.borrow_mut().push(format!("then: {many:?} {none:?}"));
            std::future::pending().await
        }
    })
    .unwrap();
    sim.run_for(Duration::from_millis(20)).unwrap();
    let failing = DiskFaults {
        write_error: 1.0,
        ..DiskFaults::default()
    };
    sim.set_disk_faults("store", failing).unwrap();
    sim.run_for(Duration::from_millis(20)).unwrap();
    assert_eq!(
        results.borrow().as_slice(),
        ["then: Err(Poisoned) Err(Poisoned)"]
    );
}
