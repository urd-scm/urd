//! The simulation of a cluster: meta nodes on hosts of `urd-env`'s simulation, linked by
//! the simulated links, clients that move refs and update workspaces, and faults drawn
//! from the seed. After the faults, the cluster is healed and left quiet, and the checks
//! run: the history of the clients is linearizable (so no answered write was lost), one
//! leader per leader id (no vote goes back), a node removed never counted as a voter
//! again, the replicas of each group agree, and the memberships are the directory's.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod checks;
mod determinism;
mod faults;
mod front;
mod membership;
mod planted;
mod sending;
mod sweep;
mod workload;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder, SimEnv, SimRng};
use urd_raft::check::Call;
use urd_raft::sim::{LinkFaults, SimNetwork};
use urd_raft::{
    Bug, ClusterMap, GroupOptions, GroupStatus, Member, MetaNode, NodeInfo, NodeOptions, Roles,
    Skew, SnapshotSending, Timing,
};

use self::front::{Ask, address};

/// What a run simulates.
#[derive(Clone, Debug)]
pub(crate) struct Setup {
    pub(crate) seed: u64,
    /// The meta nodes that found the cluster: ids `1..=founders`.
    pub(crate) founders: u64,
    /// The nodes that may join later: the ids after the founders'.
    pub(crate) spares: u64,
    /// The failure domain of each node, by id, in turn.
    pub(crate) domains: Vec<&'static str>,
    pub(crate) clients: u64,
    /// The calls each client makes.
    pub(crate) calls: u64,
    pub(crate) faults: Faults,
    pub(crate) bug: Bug,
    pub(crate) snapshot_every: u64,
    pub(crate) keep_logs: u64,
    pub(crate) sending: SnapshotSending,
    /// The bytes of a value written once into the repository's group when it is made, so
    /// that its snapshots are that large.
    pub(crate) ballast: usize,
    /// What happens at given times after the clients start, in ms, besides the faults.
    pub(crate) script: Vec<(u64, Scripted)>,
    /// How often each node listed applies the directory, in ms, by id; 50 ms for the others.
    pub(crate) ticks: BTreeMap<u64, u64>,
    /// How many entries of the directory's registry the clients change, beside the
    /// repository's keys.
    pub(crate) registry: u64,
}

/// What a script does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scripted {
    /// The node joins the cluster: its host starts, and the admin asks for it.
    Join(u64),
    /// The node is asked to leave.
    Leave(u64),
    /// The node's process restarts: its disk keeps everything.
    Restart(u64),
    /// The node's power is cut.
    PowerCut(u64),
    /// The node starts again after a power cut.
    Revive(u64),
    /// The power of the leader of the group is cut.
    PowerCutLeader(u64),
    /// The node's syncs take 20 to 60 ms from now on.
    SlowSyncs(u64),
    /// The node's power is cut while it receives a snapshot: 4 to 400 ms after it began to
    /// take in chunks of data, at a moment it takes one in (so inside the write or the sync
    /// of one), and it starts again 150 ms later; given up if no chunk comes within 10 s.
    /// The actions after it wait.
    PowerCutReceiving(u64),
    /// Cuts the power of the node once it takes in the last chunk of a snapshot, which it
    /// installs before it answers, 0 to 20 ms after; it starts again 150 ms later. Given
    /// up as [`Self::PowerCutReceiving`] is.
    PowerCutInstalling(u64),
}

impl Setup {
    /// Three founders, three clients of 30 calls, every fault.
    pub(crate) fn new(seed: u64) -> Self {
        Self {
            seed,
            founders: 3,
            spares: 0,
            domains: vec!["a", "b", "c"],
            clients: 3,
            calls: 30,
            faults: Faults::all(),
            bug: Bug::None,
            snapshot_every: 50,
            keep_logs: 10,
            sending: SnapshotSending {
                chunk: 2048,
                window: 3,
                install: Duration::from_secs(60),
            },
            ballast: 0,
            script: Vec::new(),
            ticks: BTreeMap::new(),
            registry: 2,
        }
    }
}

/// The faults of a run, each on or off.
#[derive(Clone, Copy, Debug)]
#[allow(clippy::struct_excessive_bools, reason = "each fault is on or off")]
pub(crate) struct Faults {
    /// Power cuts of nodes: what they did not sync is lost, in part or whole.
    pub(crate) crashes: bool,
    /// Pairs of nodes cut apart.
    pub(crate) partitions: bool,
    /// The leader of a group cut off from every other node.
    pub(crate) isolated_leader: bool,
    /// Each node's clock runs up to 10% fast or slow: within the lease's margin.
    pub(crate) skew: bool,
    /// Disks whose operations take up to tens of milliseconds.
    pub(crate) slow_disks: bool,
    /// Messages lost, delayed, and so reordered.
    pub(crate) lossy_links: bool,
    /// Nodes that join and leave while the clients run.
    pub(crate) membership: bool,
}

impl Faults {
    pub(crate) fn all() -> Self {
        Self {
            crashes: true,
            partitions: true,
            isolated_leader: true,
            skew: true,
            slow_disks: true,
            lossy_links: true,
            membership: true,
        }
    }

    pub(crate) fn none() -> Self {
        Self {
            crashes: false,
            partitions: false,
            isolated_leader: false,
            skew: false,
            slow_disks: false,
            lossy_links: false,
            membership: false,
        }
    }
}

/// What a node last told of itself.
#[derive(Clone, Debug)]
pub(crate) struct NodeReport {
    /// The report's number in this boot of the node: 0 at each boot.
    pub(crate) round: u64,
    /// The number of the report of this boot that read the directory, `map`.
    pub(crate) map_round: u64,
    /// Its replicas' status, the directory's (group 0) included.
    pub(crate) groups: BTreeMap<u64, GroupStatus>,
    /// The directory, as its replica applied it.
    pub(crate) map: Option<ClusterMap>,
}

/// The state shared by the hosts, the clients and the driver of a run.
#[derive(Default)]
pub(crate) struct Shared {
    /// Each running node's last report.
    pub(crate) reports: BTreeMap<u64, NodeReport>,
    /// The calls of the clients, in the order they ended.
    pub(crate) history: Vec<Call>,
    /// What the admin client is to ask, in order.
    pub(crate) admin: VecDeque<Ask>,
    /// Set once the admin client should stop once its queue is empty.
    pub(crate) admin_done: bool,
    /// The nodes asked to leave.
    pub(crate) leaving: BTreeSet<u64>,
    /// The nodes started at least once.
    pub(crate) started: BTreeSet<u64>,
    /// What the checks found wrong.
    pub(crate) violations: Vec<String>,
    /// A clock skew for each boot, drawn in order.
    pub(crate) skews: Option<SimRng>,
    /// What the checks remember between reports.
    pub(crate) memory: checks::Memory,
    /// The clients still running.
    pub(crate) clients_left: u64,
    /// Whether the admin is at work on a question.
    pub(crate) admin_busy: bool,
    /// The power cuts that fell while a node took in a chunk, and those of them while it
    /// took in a last chunk.
    pub(crate) cuts_receiving: (u64, u64),
}

pub(crate) type SharedRef = Rc<RefCell<Shared>>;

/// What a node's audit says of one of its replicas: group, last applied, revision, and
/// the hash of all it holds.
pub(crate) type Audited = (u64, u64, u64, [u8; 32]);

/// What a run gives: what the checks look at, and what two runs of a seed compare.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Run {
    pub(crate) history: Vec<Call>,
    pub(crate) trace: [u8; 32],
    pub(crate) messages: (u64, u64),
    pub(crate) violations: Vec<String>,
    /// Each node's audit at the end.
    pub(crate) audits: BTreeMap<u64, Vec<Audited>>,
    pub(crate) end: BTreeMap<u64, NodeReport>,
    /// As [`Shared::cuts_receiving`].
    pub(crate) cuts_receiving: (u64, u64),
    /// The fewest voters each group had in a membership committed during the run.
    pub(crate) fewest_voters: BTreeMap<u64, usize>,
    /// As [`checks::Memory::relisted`].
    pub(crate) relisted: u64,
    /// As [`checks::Memory::deleted_voting`].
    pub(crate) deleted_voting: Vec<(u64, String)>,
}

impl PartialEq for NodeReport {
    fn eq(&self, other: &Self) -> bool {
        format!("{self:?}") == format!("{other:?}")
    }
}

impl Eq for NodeReport {}

pub(crate) fn host(node: u64) -> String {
    format!("node-{node}")
}

fn data() -> PathBuf {
    PathBuf::from("/data")
}

/// The member the node `node` is, in its failure domain.
pub(crate) fn member(setup: &Setup, node: u64) -> Member {
    let domain = setup.domains[(usize::try_from(node).unwrap() - 1) % setup.domains.len()];
    Member::new(NodeInfo::new(address(node), Roles::ALL), domain)
}

/// The options of the node `node`: fast timers and snapshots, small chunks, the bug.
fn options(setup: &Setup, node: u64, links: Arc<urd_raft::sim::SimLinks>) -> NodeOptions {
    let founders: BTreeMap<u64, Member> = if node <= setup.founders {
        (1..=setup.founders)
            .map(|id| (id, member(setup, id)))
            .collect()
    } else {
        BTreeMap::new()
    };
    NodeOptions {
        founders,
        group: GroupOptions {
            snapshot_every: setup.snapshot_every,
            keep_logs: setup.keep_logs,
            timing: Timing::default(),
            sending: setup.sending,
            bug: setup.bug,
            ..GroupOptions::new(node)
        },
        tick: Duration::from_millis(setup.ticks.get(&node).copied().unwrap_or(50)),
        catch_up: 20,
        ..NodeOptions::new(node, member(setup, node), data(), links)
    }
}

/// Adds the host of the node `node`: at each boot, with a clock skew of its own, it opens
/// the node, serves it, and reports its replicas every few milliseconds.
fn add_node(sim: &mut Sim<'_>, setup: &Setup, network: &SimNetwork, shared: &SharedRef, node: u64) {
    let (setup, network, shared) = (setup.clone(), network.clone(), shared.clone());
    sim.host(&host(node), move |env: SimEnv| {
        let (setup, network, shared) = (setup.clone(), network.clone(), shared.clone());
        let ppm = if setup.faults.skew {
            let mut borrowed = shared.borrow_mut();
            let rng = borrowed.skews.as_mut().unwrap();
            i32::try_from(rng.below(200_001)).unwrap() - 100_000
        } else {
            0
        };
        Skew::ppm(ppm).scope(async move {
            let links = Arc::new(network.links(node, Roles::ALL));
            let meta = MetaNode::open(env, options(&setup, node, links.clone()))
                .await
                .map_err(std::io::Error::other)?;
            front::serve(&links, meta.clone());
            report_forever(&meta, &shared).await;
            Ok(())
        })
    })
    .unwrap();
}

/// Writes the node's report into `shared` every 5 ms, for the checks.
async fn report_forever(node: &MetaNode<SimEnv>, shared: &SharedRef) {
    let mut map = None;
    let (mut round, mut map_round) = (0_u64, 0_u64);
    loop {
        let mut groups = BTreeMap::from([(0, node.directory().status())]);
        for (id, group) in node.groups() {
            groups.insert(id, group.status());
        }
        // The directory is read less often: only the end's checks look at it.
        if round % 20 == 0 {
            map = node.map().await.ok();
            map_round = round;
        }
        let report = NodeReport {
            round,
            map_round,
            groups,
            map: map.clone(),
        };
        shared.borrow_mut().reports.insert(node.node(), report);
        checks::sample(shared, node.node());
        tokio::time::sleep(Duration::from_millis(5)).await;
        round += 1;
    }
}

/// Builds the simulation of `setup`: its hosts, founders started, the network.
fn build(setup: &Setup) -> (Sim<'static>, SimNetwork, SharedRef) {
    let mut sim = SimBuilder::new(setup.seed)
        .duration(Duration::from_secs(3600))
        .build();
    let faults = if setup.faults.lossy_links {
        LinkFaults {
            min_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(12),
            loss: 0.02,
        }
    } else {
        LinkFaults::default()
    };
    let network = SimNetwork::new(sim.rng("links"), faults);
    let shared = Rc::new(RefCell::new(Shared {
        skews: Some(sim.rng("skews")),
        ..Shared::default()
    }));
    let crash_mode = DiskFaults {
        crash_mode: CrashMode::AnySubset,
        ..DiskFaults::default()
    };
    for node in 1..=setup.founders + setup.spares {
        add_node(&mut sim, setup, &network, &shared, node);
        sim.set_disk_faults(&host(node), crash_mode.clone())
            .unwrap();
        if node > setup.founders {
            // A spare waits, down, until it joins.
            sim.crash(&host(node)).unwrap();
        } else {
            shared.borrow_mut().started.insert(node);
        }
    }
    (sim, network, shared)
}

/// A run under way.
pub(crate) struct World {
    pub(crate) setup: Setup,
    pub(crate) sim: Sim<'static>,
    pub(crate) network: SimNetwork,
    pub(crate) shared: SharedRef,
}

impl World {
    /// The cluster of `setup`, founded, with the repository's group made.
    pub(crate) fn start(setup: &Setup) -> Self {
        let (mut sim, network, shared) = build(setup);
        workload::admin(&mut sim, setup, &network, &shared);
        shared
            .borrow_mut()
            .admin
            .push_back(Ask::MakeGroup(setup.ballast as u64));
        sim.run_for(Duration::from_secs(3)).unwrap();
        Self {
            setup: setup.clone(),
            sim,
            network,
            shared,
        }
    }

    /// Runs the clients to their end, under the faults and the script.
    pub(crate) fn run_clients(&mut self) {
        let setup = &self.setup;
        self.shared.borrow_mut().clients_left = setup.clients;
        for client in 0..setup.clients {
            workload::client(&mut self.sim, setup, &self.network, &self.shared, client);
        }
        let mut chaos = workload::Chaos::new(&self.sim, setup, &self.network);
        while self.shared.borrow().clients_left > 0 || !chaos.script_done() {
            self.sim.step().unwrap();
            chaos.step(&mut self.sim, &self.shared);
        }
        chaos.heal(&mut self.sim, &self.shared);
    }

    /// Runs until the admin has done every change asked of it, at most a minute: the
    /// changes asked late in the faults are then under way before the cluster settles.
    pub(crate) fn drain_admin(&mut self) {
        let deadline = self.sim.elapsed() + Duration::from_secs(60);
        while self.sim.elapsed() < deadline {
            {
                let shared = self.shared.borrow();
                if shared.admin.is_empty() && !shared.admin_busy {
                    return;
                }
            }
            self.sim.step().unwrap();
        }
    }

    /// Lets the cluster settle for `duration`.
    pub(crate) fn settle(&mut self, duration: Duration) {
        self.sim.run_for(duration).unwrap();
    }

    /// Stops the admin, reads every key and audits every node.
    pub(crate) fn finish(mut self) -> Run {
        self.shared.borrow_mut().admin_done = true;
        workload::final_reads(&mut self.sim, &self.setup, &self.network, &self.shared);
        let audits = workload::audit(&mut self.sim, &self.setup, &self.network, &self.shared);
        let trace = self.sim.trace().digest();
        let borrowed = self.shared.borrow();
        Run {
            history: borrowed.history.clone(),
            trace,
            messages: self.network.counts(),
            violations: borrowed.violations.clone(),
            audits,
            cuts_receiving: borrowed.cuts_receiving,
            end: borrowed.reports.clone(),
            fewest_voters: borrowed.memory.fewest_voters.clone(),
            relisted: borrowed.memory.relisted,
            deleted_voting: borrowed.memory.deleted_voting.clone(),
        }
    }
}

/// Runs `setup`: the cluster founded and its repository's group made, then the clients
/// under the faults, then the cluster healed, the admin's changes done, quiet, read whole
/// and audited.
pub(crate) fn run(setup: &Setup) -> Run {
    let mut world = World::start(setup);
    world.run_clients();
    world.drain_admin();
    world.settle(Duration::from_secs(10));
    world.finish()
}

/// Runs `setup` and the checks, and fails with what they found.
pub(crate) fn run_and_check(setup: &Setup) -> Run {
    let run = run(setup);
    let unknown = run
        .history
        .iter()
        .filter(|call| call.answered.is_none())
        .count();
    eprintln!(
        "seed {}: {} calls ({unknown} unknown), {} messages ({} lost)",
        setup.seed,
        run.history.len(),
        run.messages.0,
        run.messages.1
    );
    let problems = checks::problems(setup, &run);
    assert!(
        problems.is_empty(),
        "seed {}: {}\nat the end:\n{}",
        setup.seed,
        problems.join("\n"),
        summary(&run)
    );
    run
}

/// What each node said of its replicas at the end, one line each.
pub(crate) fn summary(run: &Run) -> String {
    let mut lines = Vec::new();
    for (node, report) in &run.end {
        for (group, status) in &report.groups {
            let matched: BTreeMap<u64, Option<u64>> = status
                .matched
                .iter()
                .map(|(&id, log_id)| (id, log_id.map(|log_id| log_id.index)))
                .collect();
            lines.push(format!(
                "node {node} group {group}: term {} leading {} leader {:?} voters {:?} \
                 nodes {:?} applied {:?} last {:?} matched {matched:?} stopped {}",
                status.term,
                status.leading,
                status.leader,
                status.voters(),
                status
                    .membership
                    .nodes()
                    .map(|(id, _)| *id)
                    .collect::<Vec<_>>(),
                status.applied.map(|id| id.index),
                status.last_log_index,
                status.stopped
            ));
        }
        if let Some(map) = &report.map {
            lines.push(format!(
                "node {node} directory: epoch {} members {:?} groups {:?}",
                map.epoch,
                map.members
                    .iter()
                    .map(|(id, member)| (*id, member.leaving))
                    .collect::<Vec<_>>(),
                map.groups.keys().collect::<Vec<_>>()
            ));
        }
    }
    lines.join("\n")
}

/// The seeds of a test: `URD_CLUSTER_SEEDS` of them (a sweep), else `default`.
pub(crate) fn seeds(default: u64) -> std::ops::Range<u64> {
    let count = std::env::var("URD_CLUSTER_SEEDS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(default);
    let first = std::env::var("URD_CLUSTER_FIRST_SEED")
        .ok()
        .and_then(|first| first.parse().ok())
        .unwrap_or(0);
    first..first + count
}
