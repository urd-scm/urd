//! The contract of every store of objects, kept by a store over 1, 3 and 5 store nodes.

use std::cell::Cell;

use crate::support::{Cluster, in_sim};
use urd_env::sim::SimEnv;
use urd_replica::{Config, RepoKey};
use urd_store::contract::{self, Coverage};

/// The seeds of the runs compared with the model, and the steps of each.
const SEEDS: [u64; 3] = [1, 2, 3];
const STEPS: usize = 300;

/// Runs the whole contract on new repositories over `nodes` store nodes in `domains`
/// failure domains: `check`, the regions and the bubbles, then a comparison with the model
/// for each seed. Returns the coverage of the comparisons.
async fn contract_over(env: SimEnv, nodes: u64, domains: u64) -> Coverage {
    let cluster = Cluster::start(&env, nodes, domains).await;
    let count = Cell::new(0u8);
    let make = async || {
        count.set(count.get() + 1);
        cluster.store_of(RepoKey::from_bytes([count.get(); 16]), Config::default())
    };
    contract::check(make).await.unwrap();
    contract::check_regions(make).await.unwrap();
    contract::check_bubbles(make).await.unwrap();
    let mut coverage = Coverage::default();
    for seed in SEEDS {
        let run = contract::agrees_with_model(make().await, seed, STEPS).await;
        coverage.add(&run.unwrap());
    }
    coverage
}

#[test]
fn a_store_over_one_node_keeps_the_contract() {
    let coverage = in_sim(21, |env| contract_over(env, 1, 1));
    assert_eq!(coverage.missing(), []);
}

#[test]
fn a_store_over_three_nodes_keeps_the_contract() {
    let coverage = in_sim(23, |env| contract_over(env, 3, 3));
    assert_eq!(coverage.missing(), []);
}

#[test]
fn a_store_over_five_nodes_in_three_domains_keeps_the_contract() {
    let coverage = in_sim(25, |env| contract_over(env, 5, 3));
    assert_eq!(coverage.missing(), []);
}
