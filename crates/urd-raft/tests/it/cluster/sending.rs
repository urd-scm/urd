//! Snapshots sent to a node far behind: in chunks, a bounded number in flight, resumed
//! after the receiver loses its power in the middle, installed only once whole.

use urd_raft::{Bug, SnapshotSending};

use super::{Faults, Scripted, Setup, run, run_and_check};

/// A node that loses its power while the clients write, so that the others purge their
/// log past it, then comes back and loses its power again and again while it receives
/// the snapshot, on a disk whose syncs are slow: each cut falls while a chunk is written
/// or synced.
pub(crate) fn far_behind(seed: u64, bug: Bug) -> Setup {
    let mut script = vec![
        (0, Scripted::PowerCut(3)),
        (0, Scripted::SlowSyncs(3)),
        (2_500, Scripted::Revive(3)),
    ];
    for round in 0..5 {
        script.push((2_500 + round, Scripted::PowerCutReceiving(3)));
    }
    Setup {
        faults: Faults::none(),
        clients: 2,
        calls: 60,
        snapshot_every: 10,
        keep_logs: 0,
        ballast: 24 << 10,
        sending: SnapshotSending {
            chunk: 1024,
            window: 2,
            ..Setup::new(seed).sending
        },
        bug,
        script,
        ..Setup::new(seed)
    }
}

#[test]
fn a_node_far_behind_gets_a_snapshot_in_chunks_resumed_after_power_cuts() {
    for seed in 0..3 {
        let setup = far_behind(seed, Bug::None);
        run_and_check(&setup);
    }
}

/// A node far behind, as [`far_behind`], whose power is cut while it takes in the last
/// chunk, which it answers once it installed the snapshot: the reply never comes, no
/// other chunk is in flight, and the node, restarted, must still get the snapshot long
/// before the wait for an install runs out.
#[test]
fn a_node_cut_while_it_installs_a_snapshot_gets_it_after_it_restarts() {
    for seed in 0..3 {
        let mut setup = far_behind(seed, Bug::None);
        setup.sending.window = 1;
        setup.script.truncate(3);
        setup.script.push((2_500, Scripted::PowerCutInstalling(3)));
        let run = run_and_check(&setup);
        assert_eq!(
            run.cuts_receiving,
            (1, 1),
            "seed {seed}: no cut fell in an install"
        );
    }
}

#[test]
fn the_bytes_of_chunks_in_flight_stay_within_the_window() {
    let setup = far_behind(0, Bug::None);
    let mut world = super::World::start(&setup);
    world.run_clients();
    world.settle(std::time::Duration::from_secs(5));
    let most = world.network.most_chunk_bytes_in_flight();
    let window = (setup.sending.chunk * setup.sending.window) as u64;
    // Each chunk carries its header besides its data.
    assert!(most > 0, "no snapshot was sent");
    assert!(
        most <= window + 256,
        "{most} bytes of chunks in flight, window {window}"
    );
    let _ = run;
}
