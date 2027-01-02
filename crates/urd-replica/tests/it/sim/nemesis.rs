//! The nemesis of the simulation: it crashes store nodes and the writer, keeps a node away
//! for long while hints pile up, splits the network, slows and fills disks, and damages the
//! frames a node sends; then heals everything.

use std::collections::BTreeMap;
use std::time::Duration;

use urd_env::sim::{CrashMode, DiskFaults, Sim, SimRng};
use urd_replica::{Cut, NodeId, Switchboard};

use super::{READER, Setup, TICK, WRITER, host, node};

/// What the nemesis undoes, and when.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Undo {
    /// Restarts a store node.
    Restart(NodeId),
    /// Restarts the writer.
    RestartWriter,
    /// Mends the line from a caller to a node.
    Mend(NodeId, NodeId),
    /// Gives a node its disk back, healthy.
    Disk(NodeId),
    /// Makes a node answer at once again.
    Fast(NodeId),
}

/// The nemesis: its random stream, the faults in place with when each ends.
pub(super) struct Nemesis {
    rng: SimRng,
    board: Switchboard,
    nodes: u64,
    crash_mode: CrashMode,
    pending: BTreeMap<Undo, Duration>,
}

impl Nemesis {
    pub(super) fn new(sim: &Sim<'_>, setup: &Setup, board: Switchboard) -> Self {
        Self {
            rng: sim.rng("nemesis"),
            board,
            nodes: setup.nodes,
            crash_mode: setup.crash_mode,
            pending: BTreeMap::new(),
        }
    }

    /// Strikes now and then for `chaos` of simulated time, undoing each fault when its time
    /// comes.
    pub(super) fn strike_for(&mut self, sim: &mut Sim<'_>, chaos: Duration) {
        let end = sim.elapsed() + chaos;
        while sim.elapsed() < end {
            let now = sim.elapsed();
            let due: Vec<Undo> = self
                .pending
                .iter()
                .filter(|(_, at)| **at <= now)
                .map(|(undo, _)| *undo)
                .collect();
            for undo in due {
                self.pending.remove(&undo);
                self.undo(sim, undo);
            }
            if self.rng.chance(0.15) {
                self.strike(sim, now);
            }
            sim.run_for(TICK).unwrap();
        }
    }

    /// Takes the node that joined as a target too.
    pub(super) fn add_node(&mut self) {
        self.nodes += 1;
    }

    /// A node at random.
    fn any_node(&mut self) -> NodeId {
        node(1 + self.rng.below(self.nodes))
    }

    /// Nodes down now.
    fn down(&self) -> usize {
        self.pending
            .keys()
            .filter(|undo| matches!(undo, Undo::Restart(_)))
            .count()
    }

    /// One fault, chosen at random, undone after a while.
    fn strike(&mut self, sim: &mut Sim<'_>, now: Duration) {
        let roll = self.rng.below(100);
        let soon = now + Duration::from_millis(100 + self.rng.below(1500));
        let n = self.any_node();
        match roll {
            // Cut a node's power: what it did not sync may be lost.
            0..20 if self.down() < 2 && !self.pending.contains_key(&Undo::Restart(n)) => {
                sim.crash(&host(n)).unwrap();
                self.board.detach(n);
                self.pending.insert(Undo::Restart(n), soon);
            }
            // A node away for long, while writes go on and hints pile up.
            20..24 if self.down() < 2 && !self.pending.contains_key(&Undo::Restart(n)) => {
                sim.crash(&host(n)).unwrap();
                self.board.detach(n);
                self.pending
                    .insert(Undo::Restart(n), now + Duration::from_secs(8));
            }
            // Cut the writer's power mid-write.
            24..34 if !self.pending.contains_key(&Undo::RestartWriter) => {
                sim.crash("writer").unwrap();
                self.pending.insert(Undo::RestartWriter, soon);
            }
            // Split a caller from a node: at once, or silently.
            34..54 => {
                let from = match self.rng.below(4) {
                    0 => node(WRITER),
                    1 => node(READER),
                    _ => self.any_node(),
                };
                let how = if self.rng.chance(0.5) {
                    Cut::Refused
                } else {
                    Cut::Silent
                };
                if from != n {
                    self.board.cut(from, n, how);
                    self.pending.insert(Undo::Mend(from, n), soon);
                }
            }
            // A slow disk.
            54..66 => {
                let faults = DiskFaults {
                    min_latency: Duration::from_millis(1),
                    max_latency: Duration::from_millis(20),
                    min_sync_latency: Duration::from_millis(5),
                    max_sync_latency: Duration::from_millis(60),
                    crash_mode: self.crash_mode,
                    ..DiskFaults::default()
                };
                sim.set_disk_faults(&host(n), faults).unwrap();
                self.pending.insert(Undo::Disk(n), soon);
            }
            // A full disk.
            66..74 => {
                let faults = DiskFaults {
                    capacity: Some(0),
                    crash_mode: self.crash_mode,
                    ..DiskFaults::default()
                };
                sim.set_disk_faults(&host(n), faults).unwrap();
                self.pending.insert(Undo::Disk(n), soon);
            }
            // A node slow to answer.
            74..86 => {
                let delay = Duration::from_millis(1 + self.rng.below(80));
                self.board.slow(n, delay);
                self.pending.insert(Undo::Fast(n), soon);
            }
            // Damaged frames in a node's next answers.
            86..100 => self.board.damage(n, 1 + self.rng.below(4)),
            _ => {}
        }
    }

    fn undo(&mut self, sim: &mut Sim<'_>, undo: Undo) {
        match undo {
            Undo::Restart(n) => sim.restart(&host(n)).unwrap(),
            Undo::RestartWriter => sim.restart("writer").unwrap(),
            Undo::Mend(from, to) => self.board.mend(from, to),
            Undo::Disk(n) => {
                let faults = DiskFaults {
                    crash_mode: self.crash_mode,
                    ..DiskFaults::default()
                };
                sim.set_disk_faults(&host(n), faults).unwrap();
            }
            Undo::Fast(n) => self.board.slow(n, Duration::ZERO),
        }
    }

    /// Undoes every fault in place.
    pub(super) fn heal(&mut self, sim: &mut Sim<'_>) {
        let all: Vec<Undo> = std::mem::take(&mut self.pending).into_keys().collect();
        for undo in all {
            self.undo(sim, undo);
        }
        self.board.mend_all();
        for n in 1..=self.nodes {
            self.board.damage(node(n), 0);
        }
    }
}
