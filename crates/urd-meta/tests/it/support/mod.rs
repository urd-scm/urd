//! What the tests share: generators of transactions and operations, the comparison of
//! answers, a scratch directory on the real disk, and runs inside the simulation.

#![allow(dead_code, reason = "each test crate uses a part of the support")]
#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::cell::RefCell;
use std::fmt::Write as _;
use std::future::Future;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::{select, subsequence};
use urd_env::sim::{SimBuilder, SimEnv};
use urd_env::{EntryKind, Env, Fs, RealEnv};
use urd_meta::{
    Cond, Entry, InvalidTxn, Key, KeyRange, MetaBackend, MetaError, Outcome, Read, Txn, Write,
};

/// The keys transactions use: few, so that conditions often fail.
pub(crate) const KEYS: [&[u8]; 5] = [b"a", b"b", b"c", b"d", b"e"];
/// The prefixes appends use.
pub(crate) const PREFIXES: [&[u8]; 2] = [b"l/", b"m/"];

// ----- generators -----

pub(crate) fn key() -> impl Strategy<Value = Vec<u8>> {
    select(KEYS.to_vec()).prop_map(<[u8]>::to_vec)
}

/// Empty, short, or long enough to fill pages of the store.
pub(crate) fn value() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        1 => Just(Vec::new()),
        6 => vec(any::<u8>(), 1..16),
        1 => vec(any::<u8>(), 3000..5000),
    ]
}

/// A condition, on a version small enough that it sometimes holds.
pub(crate) fn cond() -> impl Strategy<Value = Cond> {
    prop_oneof![
        key().prop_map(Cond::Absent),
        (key(), 0..12_u64).prop_map(|(key, version)| Cond::VersionEq(key, version)),
    ]
}

fn append() -> impl Strategy<Value = Write> {
    (select(PREFIXES.to_vec()), value()).prop_map(|(prefix, value)| Write::Append {
        prefix: prefix.to_vec(),
        value,
    })
}

/// A write of any kind, on any key: two of them may write the same key.
fn any_write() -> impl Strategy<Value = Write> {
    prop_oneof![
        (key(), value()).prop_map(|(key, value)| Write::Put(key, value)),
        key().prop_map(Write::Delete),
        append(),
    ]
}

/// Writes of distinct keys, and maybe one append.
fn distinct_writes() -> impl Strategy<Value = Vec<Write>> {
    (
        subsequence(KEYS.to_vec(), 0..4),
        vec((any::<bool>(), value()), 4),
        proptest::option::of(append()),
    )
        .prop_map(|(keys, kinds, append)| {
            let mut writes: Vec<Write> = keys
                .into_iter()
                .zip(kinds)
                .map(|(key, (put, value))| {
                    if put {
                        Write::Put(key.to_vec(), value)
                    } else {
                        Write::Delete(key.to_vec())
                    }
                })
                .collect();
            writes.extend(append);
            writes
        })
}

/// A transaction: usually valid, sometimes writing a key twice.
pub(crate) fn txn() -> impl Strategy<Value = Txn> {
    prop_oneof![
        9 => (vec(cond(), 0..3), distinct_writes()).prop_map(|(c, w)| Txn::new(c, w)),
        1 => (vec(cond(), 0..3), vec(any_write(), 0..4)).prop_map(|(c, w)| Txn::new(c, w)),
    ]
}

fn bound() -> impl Strategy<Value = Bound<Key>> {
    let keys: Vec<Vec<u8>> = KEYS
        .iter()
        .chain(&PREFIXES)
        .chain(&[&b"c\0"[..], b"l/\xff"])
        .map(|key| key.to_vec())
        .collect();
    prop_oneof![
        Just(Bound::Unbounded),
        select(keys.clone()).prop_map(Bound::Included),
        select(keys).prop_map(Bound::Excluded),
    ]
}

pub(crate) fn range() -> impl Strategy<Value = KeyRange> {
    prop_oneof![
        3 => (bound(), bound()).prop_map(|(start, end)| KeyRange::new(start, end)),
        1 => select(PREFIXES.to_vec()).prop_map(KeyRange::prefix),
        1 => Just(KeyRange::all()),
    ]
}

/// What a test does to a store.
#[derive(Clone, Debug)]
pub(crate) enum Op {
    /// Transactions submitted together, then awaited.
    Batch(Vec<Txn>),
    Get(Vec<u8>),
    /// A read of many keys at once: none, a key twice, keys out of order, keys never written.
    GetMany(Vec<Vec<u8>>),
    Scan(KeyRange, usize),
    /// Closes the store and opens it again.
    Reopen,
}

/// The keys of a read of many: the keys transactions use, and others no transaction writes.
fn read_key() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        4 => key(),
        1 => select(vec![&b"c\0"[..], b"f", b"l/"]).prop_map(<[u8]>::to_vec),
    ]
}

pub(crate) fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => vec(txn(), 1..6).prop_map(Op::Batch),
        2 => key().prop_map(Op::Get),
        2 => vec(read_key(), 0..8).prop_map(Op::GetMany),
        2 => (range(), 0..8_usize).prop_map(|(range, limit)| Op::Scan(range, limit)),
        1 => Just(Op::Reopen),
    ]
}

// ----- answers -----

/// An answer to a transaction, in a form two stores can be compared by: only an invalid
/// transaction may fail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Outcome(Outcome),
    Invalid(InvalidTxn),
}

pub(crate) fn answer(result: Result<Outcome, MetaError>) -> Result<Answer, String> {
    match result {
        Ok(outcome) => Ok(Answer::Outcome(outcome)),
        Err(MetaError::Invalid(why)) => Ok(Answer::Invalid(why)),
        Err(error) => Err(format!("unexpected error: {error}")),
    }
}

/// What a read returned, as plain data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Seen {
    Get(Read<Option<Entry>>),
    GetMany(Read<Vec<Option<Entry>>>),
    Scan(Read<Vec<(Key, Entry)>>),
}

/// Reads `keys` at once from `store`, and checks the answer against a get of each key, one
/// after the other, which nothing written meanwhile can tell apart: the same entries, in
/// the order of the keys, from the same revision.
pub(crate) async fn get_many_checked<M: MetaBackend>(
    store: &M,
    keys: &[Vec<u8>],
) -> Result<Read<Vec<Option<Entry>>>, String> {
    let read = store
        .get_many(keys.to_vec())
        .await
        .map_err(|e| e.to_string())?;
    let mut one_by_one = Vec::with_capacity(keys.len());
    let mut revision = None;
    for key in keys {
        let one = store.get(key).await.map_err(|e| e.to_string())?;
        revision = Some(one.revision);
        one_by_one.push(one.value);
    }
    let revision = match revision {
        Some(revision) => revision,
        None => everything(store).await.map_err(|e| e.to_string())?.revision,
    };
    if read.value != one_by_one || read.revision != revision {
        return Err(format!(
            "get_many({keys:?}) answered {read:?}; one key after another, at revision \
             {revision}: {one_by_one:?}"
        ));
    }
    Ok(read)
}

/// Runs the operation on `store` (a reopen is the caller's), and says what it answered.
pub(crate) async fn run_op<M: MetaBackend>(store: &M, op: &Op) -> Result<Vec<String>, String> {
    Ok(match op {
        Op::Batch(txns) => {
            // Submitted in order before any is awaited, so that a store that groups them
            // still applies them in this order.
            let pending: Vec<_> = txns.iter().map(|txn| store.txn(txn.clone())).collect();
            let mut answers = Vec::new();
            for answer_of in pending {
                answers.push(format!("{:?}", answer(answer_of.await)?));
            }
            answers
        }
        Op::Get(key) => {
            let read = store.get(key).await.map_err(|e| e.to_string())?;
            vec![format!("{:?}", Seen::Get(read))]
        }
        Op::GetMany(keys) => {
            let read = get_many_checked(store, keys).await?;
            vec![format!("{:?}", Seen::GetMany(read))]
        }
        Op::Scan(range, limit) => {
            let read = store
                .scan(range.clone(), *limit)
                .await
                .map_err(|e| e.to_string())?;
            vec![format!("{:?}", Seen::Scan(read))]
        }
        Op::Reopen => Vec::new(),
    })
}

/// Everything the store holds, and its revision.
pub(crate) async fn everything<M: MetaBackend>(
    store: &M,
) -> Result<Read<Vec<(Key, Entry)>>, MetaError> {
    store.scan(KeyRange::all(), usize::MAX).await
}

// ----- the simulation -----

/// Runs `test` as the one client of a simulation of `seed`, without faults, and returns
/// what it returned, or why the simulation failed.
pub(crate) fn in_sim<T, F, Fut>(seed: u64, test: F) -> Result<T, String>
where
    T: 'static,
    F: FnOnce(SimEnv) -> Fut,
    Fut: Future<Output = Result<T, String>> + 'static,
{
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_secs(3600))
        .build();
    let out = Rc::new(RefCell::new(None));
    let result = out.clone();
    sim.client("test", move |env| {
        let run = test(env);
        async move {
            let value = run.await;
            let failed = value.as_ref().err().cloned();
            *result.borrow_mut() = Some(value);
            match failed {
                Some(why) => Err(io::Error::other(why)),
                None => Ok(()),
            }
        }
    })
    .map_err(|e| e.to_string())?;
    let run = sim.run().map_err(|e| e.to_string());
    let value = out.borrow_mut().take();
    match (run, value) {
        (_, Some(value)) => value,
        (Err(why), None) => Err(why),
        (Ok(()), None) => Err("the test never finished".to_owned()),
    }
}

// ----- the real disk -----

/// A runtime of several threads, as in production.
pub(crate) fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// A new, empty directory under the system's temporary directory, with a short name.
pub(crate) fn scratch_dir(env: &RealEnv) -> PathBuf {
    let mut name = String::from("urd-meta-");
    for byte in &env.random_u64().unwrap().to_le_bytes()[..6] {
        write!(name, "{byte:02x}").unwrap();
    }
    let dir = std::env::temp_dir().join(name);
    env.fs().create_dir_all(&dir).unwrap();
    dir
}

/// Removes `dir` and everything in it.
pub(crate) fn remove_tree(env: &RealEnv, dir: &Path) {
    for entry in env.fs().read_dir(dir).unwrap() {
        let path = dir.join(&entry.name);
        match entry.kind {
            EntryKind::Dir => remove_tree(env, &path),
            // A link is removed, not followed.
            EntryKind::File | EntryKind::Symlink | EntryKind::Other => {
                env.fs().remove_file(&path).unwrap();
            }
        }
    }
    env.fs().remove_dir(dir).unwrap();
}
