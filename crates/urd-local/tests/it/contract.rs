//! The contract of every store of objects, on a repository: in the simulation, and on the
//! real disk.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use crate::support;

use std::cell::Cell;
use std::path::{Path, PathBuf};

use support::{in_sim, remove_tree, runtime, scratch_dir};
use urd_env::{Env, RealEnv};
use urd_local::{Local, Options};
use urd_store::contract::{self, Coverage};

/// The seeds of the runs compared with the model, and the steps of each.
const SEEDS: [u64; 3] = [1, 2, 3];
const STEPS: usize = 300;

/// A new repository in a new directory under `root`.
async fn new_repository<E: Env>(env: &E, root: &Path, made: &Cell<u32>) -> Local<E> {
    made.set(made.get() + 1);
    let dir = root.join(format!("r{}", made.get()));
    Local::init(env.clone(), &dir, Options::default())
        .await
        .unwrap()
}

/// Runs the whole contract on new repositories under `root`: `check`, then a comparison
/// with the model for each seed. Returns the coverage of the comparisons.
async fn contract_under<E: Env>(env: E, root: PathBuf) -> Coverage {
    let made = Cell::new(0);
    contract::check(async || new_repository(&env, &root, &made).await)
        .await
        .unwrap();
    let mut coverage = Coverage::default();
    for seed in SEEDS {
        let local = new_repository(&env, &root, &made).await;
        let run = contract::agrees_with_model(local.clone(), seed, STEPS).await;
        coverage.add(&run.unwrap());
        local.close().await.unwrap();
    }
    coverage
}

#[test]
fn a_repository_keeps_the_contract_in_the_simulation() {
    let coverage = in_sim(1, |env| contract_under(env, PathBuf::from("/")));
    assert_eq!(coverage.missing(), []);
}

#[test]
fn a_repository_keeps_the_contract_on_a_real_disk() {
    let env = RealEnv::new();
    let scratch = scratch_dir(&env);
    let coverage = runtime().block_on(contract_under(env.clone(), scratch.clone()));
    remove_tree(&env, &scratch);
    assert_eq!(coverage.missing(), []);
}
