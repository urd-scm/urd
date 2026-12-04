//! Specification of `urd_env::sim::SimEnv`: the contract every environment meets, inside a
//! simulation.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

mod contract;

use std::path::Path;

use urd_env::sim::Sim;
use urd_env::{Env, Fs};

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
fn the_clock_randomness_and_blocking_meet_the_contract() {
    let mut sim = Sim::new(3);
    sim.client("me", |env| async move {
        contract::the_rest(&env).await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}
