//! A store made before groups is converted in place by its first opening as a group: the
//! same entries, revision and versions answered, no data moved; a later opening converts
//! nothing. A power cut anywhere in the conversion leaves the plain store as it was, or the
//! group with the same state.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::cell::{Cell, RefCell};
use std::io;
use std::rc::Rc;
use std::time::Duration;

use urd_env::Env;
use urd_env::sim::{CrashMode, DiskFaults, SimBuilder};
use urd_meta::{Entry, Key, LocalMeta, LocalOptions, MemMeta, MetaBackend, Outcome, Read};
use urd_raft::{GroupOptions, RaftMeta};

use crate::crash::{block_on, dir, model, txn};
use crate::support::{everything, in_sim};

/// Writes the transactions `1..=n` to a plain store in `dir`, and closes it.
async fn plain_store<E: Env>(env: &E, n: u64) -> Result<(), String> {
    let plain = LocalMeta::open(env.clone(), &dir(), LocalOptions::default())
        .await
        .map_err(|e| e.to_string())?;
    for i in 1..=n {
        plain.txn(txn(i)).await.map_err(|e| e.to_string())?;
    }
    plain.close().await.map_err(|e| e.to_string())
}

#[test]
fn a_plain_store_is_converted_once_and_answers_the_same() {
    let result = in_sim(21, |env| async move {
        plain_store(&env, 12).await?;
        assert!(!RaftMeta::is_group(&env, &dir()).unwrap());
        let group = RaftMeta::open(env.clone(), &dir(), GroupOptions::new(9))
            .await
            .map_err(|e| e.to_string())?;
        assert!(group.converted());
        assert!(RaftMeta::is_group(&env, &dir()).unwrap());
        assert_eq!(group.node(), 9);
        assert_eq!(everything(&group).await.unwrap(), model(12).await);
        // The revisions go on from the store's.
        let memory = MemMeta::new();
        for i in 1..=13 {
            memory.txn(txn(i)).await.unwrap();
        }
        assert_eq!(
            group.txn(txn(13)).await.unwrap(),
            Outcome::Committed { revision: 13 }
        );
        group.close().await.map_err(|e| e.to_string())?;
        // Opened again, with another node: the group keeps its own, and converts nothing.
        let again = RaftMeta::open(env.clone(), &dir(), GroupOptions::new(4))
            .await
            .map_err(|e| e.to_string())?;
        assert!(!again.converted());
        assert_eq!(again.node(), 9);
        assert_eq!(
            everything(&again).await.unwrap(),
            everything(&memory).await.unwrap()
        );
        again.close().await.map_err(|e| e.to_string())
    });
    assert_eq!(result, Ok(()));
}

#[test]
fn a_new_store_is_made_as_a_group_and_is_not_a_conversion() {
    let result = in_sim(22, |env| async move {
        let group = RaftMeta::open(env.clone(), &dir(), GroupOptions::new(1))
            .await
            .map_err(|e| e.to_string())?;
        assert!(!group.converted());
        assert_eq!(
            group.txn(txn(1)).await.unwrap(),
            Outcome::Committed { revision: 1 }
        );
        group.close().await.map_err(|e| e.to_string())
    });
    assert_eq!(result, Ok(()));
}

/// What a boot found: whether the store had a group before it opened, and the state.
type Found = (bool, Read<Vec<(Key, Entry)>>);

/// A server whose first boot writes ten transactions to a plain store, then opens it as a
/// group; the power goes `steps` steps after the plain store is written. The next boot must
/// find the plain store as it was, or the group, with the same state. Returns whether the
/// store was a group before that boot.
fn cut_during_conversion(seed: u64, mode: CrashMode, steps: u64) -> bool {
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_secs(3600))
        .build();
    let boots: Rc<RefCell<Vec<Result<Found, String>>>> = Rc::default();
    let written = Rc::new(Cell::new(false));
    let (booted, wrote) = (boots.clone(), written.clone());
    sim.host("server", move |env| {
        let (booted, wrote) = (booted.clone(), wrote.clone());
        async move {
            if !wrote.get() {
                plain_store(&env, 10).await.map_err(io::Error::other)?;
                wrote.set(true);
            }
            let was_group = RaftMeta::is_group(&env, &dir()).map_err(io::Error::other)?;
            let group = RaftMeta::open(env, &dir(), GroupOptions::new(2))
                .await
                .map_err(io::Error::other)?;
            let all = everything(&group).await.map_err(|e| e.to_string());
            booted.borrow_mut().push(all.map(|all| (was_group, all)));
            std::future::pending().await
        }
    })
    .unwrap();
    while !written.get() {
        sim.step().unwrap();
    }
    for _ in 0..steps {
        sim.step().unwrap();
    }
    let before = boots.borrow().len();
    let faults = DiskFaults {
        crash_mode: mode,
        ..DiskFaults::default()
    };
    sim.set_disk_faults("server", faults).unwrap();
    sim.crash("server").unwrap();
    sim.restart("server").unwrap();
    let deadline = sim.elapsed() + Duration::from_secs(600);
    while boots.borrow().len() <= before {
        assert!(sim.elapsed() < deadline, "the server never opened again");
        sim.step().unwrap();
    }
    let (was_group, all) = boots.borrow().last().unwrap().clone().unwrap();
    assert_eq!(all, block_on(model(10)), "{mode:?}, {steps} steps");
    was_group
}

#[test]
fn a_power_cut_during_a_conversion_leaves_the_plain_store_or_the_group() {
    for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
        let mut seen = Vec::new();
        for steps in (0..120).step_by(3) {
            seen.push(cut_during_conversion(4, mode, steps));
        }
        assert!(
            seen.contains(&true),
            "{mode:?}: never converted before a cut"
        );
        assert!(
            seen.contains(&false),
            "{mode:?}: always converted before a cut"
        );
    }
}
