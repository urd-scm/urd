//! The cluster under every fault: three and five meta nodes, clients that move refs and
//! update workspaces, and crashes, partitions, an isolated leader, skewed clocks, slow
//! disks, lossy links and membership changes, all drawn from the seed.

use super::{Faults, Setup, run_and_check, seeds};

#[test]
fn three_nodes_without_faults_agree_and_answer_linearizably() {
    for seed in seeds(2) {
        run_and_check(&Setup {
            faults: Faults::none(),
            ..Setup::new(seed)
        });
    }
}

#[test]
fn three_nodes_under_every_fault_agree_and_answer_linearizably() {
    for seed in seeds(4) {
        run_and_check(&Setup {
            spares: 2,
            ..Setup::new(seed)
        });
    }
}

#[test]
fn five_nodes_under_every_fault_agree_and_answer_linearizably() {
    for seed in seeds(2) {
        run_and_check(&Setup {
            founders: 5,
            spares: 2,
            domains: vec!["a", "a", "b", "b", "c"],
            ..Setup::new(seed)
        });
    }
}
