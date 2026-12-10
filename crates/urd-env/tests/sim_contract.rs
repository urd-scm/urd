//! Specification of `urd_env::sim::SimEnv`: the contract every environment meets, inside a
//! simulation.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

mod contract;

use std::path::Path;
use std::time::Duration;

use urd_env::sim::{Sim, SimBuilder, SimEnv, SimFile, SimLock, SimStream};
use urd_env::{Env, FileOf, Fs, LockOf, StreamOf};

#[test]
fn the_type_aliases_name_the_simulated_types() {
    let _: fn(FileOf<SimEnv>) -> SimFile = std::convert::identity;
    let _: fn(StreamOf<SimEnv>) -> SimStream = std::convert::identity;
    let _: fn(LockOf<SimEnv>) -> SimLock = std::convert::identity;
}

#[test]
fn the_file_system_meets_the_contract() {
    let mut sim = Sim::new(1);
    sim.client("me", |env| async move {
        env.fs().create_dir_all(Path::new("/scratch"))?;
        contract::file_system(&env, Path::new("/scratch")).await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn the_file_system_meets_the_contract_without_an_executable_bit_and_with_coarse_times() {
    let mut sim = SimBuilder::new(4)
        .executable_bit(false)
        .mtime_granularity(Duration::from_secs(1))
        .build();
    sim.client("me", |env| async move {
        env.fs().create_dir_all(Path::new("/scratch"))?;
        contract::file_system(&env, Path::new("/scratch")).await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn file_ids_meet_the_contract() {
    let mut sim = Sim::new(8);
    sim.client("me", |env| async move {
        env.fs().create_dir_all(Path::new("/scratch"))?;
        let given = contract::file_ids(&env, Path::new("/scratch")).await;
        assert!(given, "ids by default");
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn file_ids_meet_the_contract_on_disks_that_give_none() {
    let mut sim = SimBuilder::new(9).file_ids(false).build();
    sim.client("me", |env| async move {
        env.fs().create_dir_all(Path::new("/scratch"))?;
        assert!(!contract::file_ids(&env, Path::new("/scratch")).await);
        contract::file_system(&env, Path::new("/scratch")).await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn file_systems_meet_the_contract() {
    for ids in [true, false] {
        let mut sim = SimBuilder::new(10).file_ids(ids).build();
        sim.client("me", |env| async move {
            env.fs().create_dir_all(Path::new("/scratch"))?;
            let told = contract::file_systems(&env, Path::new("/scratch")).await;
            assert!(told, "told, with ids or without");
            Ok(())
        })
        .unwrap();
        sim.run().unwrap();
    }
}

#[test]
fn a_sync_of_a_file_system_meets_the_contract_both_ways() {
    for on in [true, false] {
        let mut sim = SimBuilder::new(11).sync_fs(on).build();
        sim.client("me", move |env| async move {
            env.fs().create_dir_all(Path::new("/scratch"))?;
            let supported = contract::sync_fs(&env, Path::new("/scratch")).await;
            assert_eq!(
                supported, on,
                "supported by default, and not with the option"
            );
            Ok(())
        })
        .unwrap();
        sim.run().unwrap();
    }
}

#[test]
fn file_locks_meet_the_contract() {
    let mut sim = Sim::new(5);
    sim.client("me", |env| async move {
        env.fs().create_dir_all(Path::new("/scratch"))?;
        contract::locks(&env, Path::new("/scratch")).await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn the_network_meets_the_contract() {
    let mut sim = Sim::new(2);
    sim.client("me", |env| async move {
        contract::network(&env, "me").await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn the_boot_meets_the_contract() {
    let mut sim = Sim::new(6);
    sim.client("me", |env| async move {
        assert!(contract::boot(&env).await.is_some(), "a boot by default");
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn the_boot_meets_the_contract_on_a_system_that_cannot_tell_it() {
    let mut sim = SimBuilder::new(7).boot_ids(false).build();
    sim.client("me", |env| async move {
        assert_eq!(contract::boot(&env).await, None);
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn the_clock_randomness_and_blocking_meet_the_contract() {
    let mut sim = Sim::new(3);
    sim.client("me", |env| async move {
        contract::the_rest(&env).await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}
