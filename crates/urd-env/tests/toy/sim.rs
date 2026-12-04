//! The trial: the toy on three simulated hosts and a client, under a seeded nemesis.
//!
//! For a while, the nemesis crashes and restarts hosts, splits, heals and delays the
//! network, breaks disks for a while, and cuts the power of the whole cluster, which also
//! flips a byte of the primary's log. Hosts that are down come back after a while. Then
//! everything is healed and restarted, the client stops, the cluster settles, and the
//! invariant is checked on what the disks hold.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use urd_env::sim::{DiskFaults, Sim, SimBuilder, SimError, SimRng, Trace};

use super::{BACKUPS, Bug, Config, PRIMARY, Plant, Role, client, log_path, run, scan, violation};

const HOSTS: [&str; 3] = [PRIMARY, BACKUPS[0], BACKUPS[1]];
/// Everything the network connects, for partitions.
const NODES: [&str; 4] = [PRIMARY, BACKUPS[0], BACKUPS[1], "client"];

/// How long the nemesis acts.
pub(crate) const CHAOS: Duration = Duration::from_secs(5);
/// How long the cluster settles once healed, before the check.
const SETTLE: Duration = Duration::from_secs(1);

/// What a trial did.
pub(crate) struct Outcome {
    pub(crate) trace: Trace,
    pub(crate) acknowledged: Vec<u64>,
    pub(crate) primary: Vec<u64>,
    pub(crate) backups: [Vec<u64>; 2],
    /// What breaks the invariant, if anything.
    pub(crate) violation: Option<String>,
    pub(crate) simulated: Duration,
}

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// The disks when nothing is wrong: an operation takes up to a millisecond, a sync 2 to
/// 20 ms.
fn healthy_disk() -> DiskFaults {
    DiskFaults {
        min_latency: Duration::from_micros(100),
        max_latency: ms(1),
        min_sync_latency: ms(2),
        max_sync_latency: ms(20),
        ..DiskFaults::default()
    }
}

/// Runs the trial for `seed`.
pub(crate) fn trial(seed: u64, bug: Bug, plant: Plant) -> Result<Outcome, SimError> {
    let config = Config::simulated(bug, plant);
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_secs(3600))
        .build();
    for (name, role) in HOSTS
        .into_iter()
        .zip([Role::Primary, Role::Backup, Role::Backup])
    {
        let config = config.clone();
        sim.host(name, move |env| run(env, config.clone(), role))?;
        sim.set_disk_faults(name, healthy_disk())?;
    }
    let stop = Rc::new(Cell::new(false));
    let acknowledged = Rc::new(RefCell::new(Vec::new()));
    let (stopped, acks, client_config) = (stop.clone(), acknowledged.clone(), config.clone());
    sim.client("client", move |env| {
        client(
            env,
            client_config,
            move || !stopped.get(),
            move |value| acks.borrow_mut().push(value),
        )
    })?;

    let path = log_path(&config.dir);
    nemesis(&mut sim, &path)?;

    stop.set(true);
    for (i, a) in NODES.iter().enumerate() {
        for b in &NODES[i + 1..] {
            sim.repair(a, b)?;
            sim.release(a, b)?;
        }
    }
    for name in HOSTS {
        sim.set_disk_faults(name, healthy_disk())?;
        sim.restart(name)?;
    }
    sim.run()?;
    sim.run_for(SETTLE)?;

    let read = |name: &str| -> Result<Vec<u64>, SimError> {
        let bytes = sim.read_file(name, &path)?.unwrap_or_default();
        Ok(scan(&bytes).0)
    };
    let primary = read(PRIMARY)?;
    let backups = [read(BACKUPS[0])?, read(BACKUPS[1])?];
    let acknowledged = acknowledged.take();
    let violation = violation(&acknowledged, &primary, &[&backups[0], &backups[1]]);
    Ok(Outcome {
        trace: sim.trace(),
        acknowledged,
        primary,
        backups,
        violation,
        simulated: sim.elapsed(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Undo {
    Restart(&'static str),
    Repair(&'static str, &'static str),
    Release(&'static str, &'static str),
    HealDisk(&'static str),
}

fn pick<T: Copy>(rng: &mut SimRng, items: &[T]) -> T {
    items[rng.index(items.len())]
}

fn pair(rng: &mut SimRng) -> (&'static str, &'static str) {
    let a = rng.index(NODES.len());
    let b = (a + 1 + rng.index(NODES.len() - 1)) % NODES.len();
    (NODES[a], NODES[b])
}

/// Acts for [`CHAOS`], from the seed. `log` is the path of the logs.
fn nemesis(sim: &mut Sim<'_>, log: &Path) -> Result<(), SimError> {
    let mut rng = sim.rng("nemesis");
    let mut undo: Vec<(Duration, Undo)> = Vec::new();
    let end = sim.elapsed() + CHAOS;
    let mut next = sim.elapsed() + rng.duration(ms(50), ms(300));
    while sim.elapsed() < end {
        sim.step()?;
        let now = sim.elapsed();

        // A host that is down, crashed or stopped by a disk error, comes back after a while.
        for name in HOSTS {
            let scheduled = undo
                .iter()
                .any(|&(_, action)| action == Undo::Restart(name));
            if !scheduled && !sim.is_running(name)? {
                undo.push((now + rng.duration(ms(50), ms(500)), Undo::Restart(name)));
            }
        }
        let mut i = 0;
        while i < undo.len() {
            if undo[i].0 <= now {
                let (_, action) = undo.remove(i);
                match action {
                    Undo::Restart(name) => sim.restart(name)?,
                    Undo::Repair(a, b) => sim.repair(a, b)?,
                    Undo::Release(a, b) => sim.release(a, b)?,
                    Undo::HealDisk(name) => sim.set_disk_faults(name, healthy_disk())?,
                }
            } else {
                i += 1;
            }
        }

        if now < next {
            continue;
        }
        next = now + rng.duration(ms(100), ms(500));
        match rng.below(16) {
            // One machine loses its power.
            0..=2 => sim.crash(pick(&mut rng, &HOSTS))?,
            // One process restarts.
            3..=4 => sim.restart(pick(&mut rng, &HOSTS))?,
            // The network splits between two nodes.
            5..=7 => {
                let (a, b) = pair(&mut rng);
                sim.partition(a, b)?;
                undo.push((now + rng.duration(ms(100), ms(2000)), Undo::Repair(a, b)));
            }
            // The network delays the messages between two nodes.
            8 => {
                let (a, b) = pair(&mut rng);
                sim.hold(a, b)?;
                undo.push((now + rng.duration(ms(20), ms(500)), Undo::Release(a, b)));
            }
            // A disk fails some of its operations.
            9..=10 => {
                let name = pick(&mut rng, &HOSTS);
                let faults = DiskFaults {
                    read_error: 0.02,
                    write_error: 0.05,
                    sync_error: 0.05,
                    ..healthy_disk()
                };
                sim.set_disk_faults(name, faults)?;
                undo.push((now + rng.duration(ms(100), ms(1000)), Undo::HealDisk(name)));
            }
            // The whole cluster loses its power.
            11..=12 => {
                for name in HOSTS {
                    sim.crash(name)?;
                }
            }
            // The whole cluster loses its power, and the primary's log a byte.
            _ => {
                for name in HOSTS {
                    sim.crash(name)?;
                }
                sim.corrupt(PRIMARY, log)?;
            }
        }
    }
    Ok(())
}
