//! Two runs of one seed are the same run.

use super::{Setup, run};

#[test]
fn the_same_seed_runs_the_cluster_the_same_way_twice() {
    let setup = Setup {
        spares: 1,
        ..Setup::new(7)
    };
    let first = run(&setup);
    let second = run(&setup);
    assert_eq!(first.trace, second.trace);
    assert_eq!(first.messages, second.messages);
    assert_eq!(first.history, second.history);
    assert_eq!(first, second);
}
