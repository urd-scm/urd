//! The simulation: store nodes on hosts of their own, whose disks lose what they did not
//! sync when their power is cut; a writer, which may crash too, and a reader, both through
//! a [`ReplicatedObjects`]; and a nemesis that crashes hosts, splits the network, slows and
//! fills disks, keeps a node away for long, and damages the frames nodes send.
//!
//! What must hold, whatever the seed:
//! - every read answers the bytes written, or fails: never other bytes, and never "absent"
//!   for an acknowledged object or record while the faults leave `W` of its nodes;
//! - every acknowledged write was answered durable by `W` nodes, and each still holds it
//!   after the crashes;
//! - the hints drain once every node is back, and each owner then holds what its hints
//!   named;
//! - no record holds two values, and the records of each call found anywhere are a prefix
//!   of the call's;
//! - with any one node down, and after any one node is lost with its disk, every
//!   acknowledged object and record is read back;
//! - once the faults stop and a few rounds of anti-entropy pass, every acknowledged object
//!   and record is on all `R` of its owners, not only `W`; again after a node is lost with
//!   its disk, which rounds alone fill back;
//! - at the end, each digest a node keeps equals one computed again by a scan, and no pull
//!   handed the store a frame it had not checked;
//! - the same seed gives the same run: the same trace, and the same log of what the
//!   writer and the reader saw.
//!
//! The map changes during the chaos: two store nodes join at once, so that both new
//! owners of some keys held none of them, and on even seeds another node then drains. The nodes of the old maps move what they hold to the new owners, and the old
//! maps are dropped once each did; all the while, every acknowledged object and record is
//! found, and once the chaos ends each is on all the owners of the last map.

mod check;
mod nemesis;
mod workload;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use urd_env::sim::{CrashMode, EventKind, SimBuilder, SimEnv, SimRng};
use urd_local::Options;
use urd_replica::{
    BoardTransport, Bug, ClusterMap, Config, Entropy, Map, Member, NodeId, StoreNode, StoreService,
    Switchboard,
};

use crate::support::Object;

/// The number the writer calls from.
const WRITER: u64 = 900;
/// The number the reader calls from.
const READER: u64 = 901;
/// The number the checks call from.
const CHECKER: u64 = 902;

/// How long the nemesis runs, in simulated time.
const CHAOS: Duration = Duration::from_secs(20);
/// How often the nemesis may strike.
const TICK: Duration = Duration::from_millis(50);
/// How often a node gives back its hints.
const HANDOFF_EVERY: Duration = Duration::from_millis(300);
/// How often a node runs a round with each peer.
const ROUNDS_EVERY: Duration = Duration::from_secs(2);
/// How often a node looks whether it has something to move.
const MOVE_EVERY: Duration = Duration::from_millis(500);
/// How long a node waits after the map changed before it moves: longer than a write.
const MOVE_GRACE: Duration = Duration::from_secs(3);

/// One run of the simulation.
#[derive(Clone, Debug)]
pub(crate) struct Setup {
    pub(crate) seed: u64,
    pub(crate) nodes: u64,
    pub(crate) domains: u64,
    /// The writes the writer tries.
    pub(crate) writes: usize,
    /// A deliberate bug of the writer's and reader's store.
    pub(crate) bug: Option<Bug>,
    /// A deliberate bug of the store nodes.
    pub(crate) node_bug: Option<Bug>,
    pub(crate) crash_mode: CrashMode,
    /// Whether the store nodes run anti-entropy.
    pub(crate) entropy: bool,
    /// Whether the map changes during the chaos.
    pub(crate) change: bool,
}

impl Setup {
    /// A run of `nodes` store nodes in `domains` failure domains, with the seed `seed`.
    pub(crate) fn new(seed: u64, nodes: u64, domains: u64) -> Self {
        Self {
            seed,
            nodes,
            domains,
            writes: 250,
            bug: None,
            node_bug: None,
            entropy: true,
            change: true,
            crash_mode: if seed % 2 == 0 {
                CrashMode::Prefix
            } else {
                CrashMode::AnySubset
            },
        }
    }
}

/// What a run saw: the invariants broken, the log of what the writer and the reader saw,
/// and the digest of the simulation's trace.
#[derive(Debug)]
pub(crate) struct Outcome {
    pub(crate) violations: Vec<String>,
    /// What happened, in numbers, for the eyes of people.
    pub(crate) summary: String,
    pub(crate) log: Vec<String>,
    pub(crate) digest: [u8; 32],
}

/// An acknowledged write of an object, with the copies it said it had.
#[derive(Clone)]
pub(crate) struct Acked {
    pub(crate) object: Object,
    pub(crate) copies: Vec<(NodeId, Option<NodeId>)>,
}

/// The records of one call of `set_records`.
pub(crate) type Records = Vec<(Vec<u8>, Vec<u8>)>;

/// What the hosts and the checks share, in the one thread of the simulation.
pub(crate) struct Shared {
    pub(crate) setup: Setup,
    pub(crate) objects: Vec<Acked>,
    /// Every call of `set_records` tried, with whether it was acknowledged.
    pub(crate) batches: Vec<(Records, bool)>,
    pub(crate) next_write: usize,
    pub(crate) writer_done: bool,
    pub(crate) stop_reading: bool,
    /// The folder of each node's disk: a node lost with its disk starts over in another.
    pub(crate) roots: BTreeMap<NodeId, PathBuf>,
    pub(crate) workload: SimRng,
    pub(crate) reads: SimRng,
    pub(crate) log: Vec<String>,
    pub(crate) violations: Vec<String>,
    /// Every store node started, in the map or not.
    pub(crate) nodes: Vec<NodeId>,
    /// The last map each node moved what it holds to, as the directory would record it.
    pub(crate) moved: BTreeMap<NodeId, u64>,
}

impl Shared {
    /// Notes that the invariant `what` broke.
    pub(crate) fn broke(&mut self, what: String) {
        self.log.push(format!("VIOLATION {what}"));
        self.violations.push(what);
    }
}

pub(crate) type World = Rc<RefCell<Shared>>;

/// The host of store node `n`.
pub(crate) fn host(n: NodeId) -> String {
    format!("store-{}", n.get())
}

pub(crate) fn node(n: u64) -> NodeId {
    NodeId::new(n).unwrap()
}

/// The map of the run, which changes as a directory would change it: cheap to clone,
/// clones share it.
#[derive(Clone, Debug)]
pub(crate) struct SimMap(Arc<Mutex<Arc<Map>>>);

impl SimMap {
    fn set(&self, map: Map) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(map);
    }
}

impl ClusterMap for SimMap {
    fn current(&self) -> Arc<Map> {
        Arc::clone(&self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// The store node `n` of a map of `setup`: in domain `d{n % domains}`.
fn member(setup: &Setup, n: NodeId) -> Member {
    Member::store(n, 100, format!("d{}", n.get() % setup.domains))
}

/// The map of the run: `nodes` store nodes.
fn map(setup: &Setup) -> SimMap {
    let members = (1..=setup.nodes).map(|n| member(setup, node(n))).collect();
    SimMap(Arc::new(Mutex::new(Arc::new(
        Map::new(1, members).unwrap(),
    ))))
}

/// Changes the map: `joins` join it, `drains` leaves it, and the maps before are kept
/// while their nodes move what they hold.
fn change_map(world: &World, map: &SimMap, joins: &[NodeId], drains: Option<NodeId>) {
    let now = map.current();
    let setup = world.borrow().setup.clone();
    let mut members: Vec<Member> = now
        .stores()
        .filter(|m| Some(m.node) != drains)
        .cloned()
        .collect();
    members.extend(joins.iter().map(|&n| member(&setup, n)));
    let mut before = now.before.clone();
    before.push(Map {
        before: Vec::new(),
        ..(*now).clone()
    });
    let next = Map::new(now.epoch + 1, members)
        .unwrap()
        .with_before(before);
    world.borrow_mut().log.push(format!(
        "map {}: {joins:?} joins, {drains:?} drains",
        next.epoch
    ));
    map.set(next);
}

/// Drops the maps before the last once every node of theirs moved to it, as the
/// directory's leader does: whether none are left.
fn retire(world: &World, map: &SimMap) -> bool {
    let now = map.current();
    if now.before.is_empty() {
        return true;
    }
    let moved = world.borrow().moved.clone();
    let all = now
        .before
        .iter()
        .flat_map(Map::stores)
        .all(|m| moved.get(&m.node).is_some_and(|&at| at >= now.epoch));
    if all {
        world
            .borrow_mut()
            .log
            .push(format!("map {}: the maps before dropped", now.epoch));
        map.set(Map {
            before: Vec::new(),
            ..(*now).clone()
        });
    }
    all
}

/// Moves what `store` holds to the owners of each new map, once it waited
/// [`MOVE_GRACE`] after the change, and records each move done, for as long as it runs.
async fn mover(world: World, store: StoreNode<SimEnv>, map: SimMap, transport: BoardTransport) {
    let id = store.id();
    let mut seen: Option<(u64, tokio::time::Instant)> = None;
    loop {
        tokio::time::sleep(MOVE_EVERY).await;
        let now = map.current();
        if seen.is_none_or(|(epoch, _)| epoch != now.epoch) {
            seen = Some((now.epoch, tokio::time::Instant::now()));
        }
        let was_in = now.before.iter().any(|m| m.stores().any(|s| s.node == id));
        let done = world
            .borrow()
            .moved
            .get(&id)
            .is_some_and(|&at| at >= now.epoch);
        let waited = seen.is_some_and(|(_, at)| at.elapsed() >= MOVE_GRACE);
        if !was_in || done || !waited {
            continue;
        }
        let moved = store
            .move_to(&now, &transport, (3, Duration::from_secs(2)))
            .await;
        let mut shared = world.borrow_mut();
        match moved {
            Ok(moved) => {
                shared.log.push(format!(
                    "{id} moved to map {}: {} objects, {} records given",
                    moved.epoch, moved.objects, moved.records
                ));
                shared.moved.insert(id, moved.epoch);
            }
            Err(error) => shared.log.push(format!("{id} move failed: {error}")),
        }
    }
}

/// How the writer, the reader and the checks use the store.
pub(crate) fn config() -> Config {
    Config {
        timeout: Duration::from_secs(2),
        ..Config::default()
    }
}

/// The anti-entropy of the store nodes: rounds every two seconds, and a scrubber that reads
/// 200 objects a second.
pub(crate) fn entropy() -> Entropy {
    Entropy {
        every: ROUNDS_EVERY,
        timeout: Duration::from_secs(2),
        scrub: true,
        scrub_objects: 200,
        scrub_rest: Duration::from_secs(5),
        ..crate::support::entropy()
    }
}

/// The software of store node `id`, at each boot: its node, on the folder the world gives
/// it, answering calls, giving back its hints, and running its anti-entropy.
fn store_software(
    world: World,
    board: Switchboard,
    map: SimMap,
    id: NodeId,
) -> impl Fn(SimEnv) -> StoreBoot {
    move |env| {
        let (world, board, map) = (world.clone(), board.clone(), map.clone());
        Box::pin(async move {
            let (root, bug, rounds) = {
                let shared = world.borrow();
                let setup = &shared.setup;
                (shared.roots[&id].clone(), setup.node_bug, setup.entropy)
            };
            let node = loop {
                match StoreNode::open(env.clone(), id, &root, Options::default()).await {
                    Ok(node) => break node,
                    // A full or failing disk: tried again.
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            };
            let node = if rounds {
                node.with_entropy(map.clone(), board.transport(id), entropy())
            } else {
                node
            };
            let node = match bug {
                Some(bug) => node.with_bug(bug),
                None => node,
            };
            let line = board.attach(id);
            tokio::spawn(urd_replica::serve(line, StoreService::new(node.clone())));
            tokio::spawn(node.clone().run_entropy());
            // The mover shares the world with the simulation's one thread: beside the
            // handoffs, on the host's own task.
            let moves = mover(world, node.clone(), map, board.transport(id));
            let handoffs = urd_replica::hand_off_every(node, board.transport(id), HANDOFF_EVERY);
            tokio::join!(moves, handoffs);
            Ok(())
        })
    }
}

type StoreBoot = std::pin::Pin<Box<dyn Future<Output = std::io::Result<()>>>>;

/// Starts the store node `n` on a host of its own, on a disk that loses what it did not
/// sync when its power is cut.
fn start_node(
    sim: &mut urd_env::sim::Sim<'_>,
    world: &World,
    board: &Switchboard,
    map: &SimMap,
    n: NodeId,
) {
    let setup = world.borrow().setup.clone();
    world.borrow_mut().nodes.push(n);
    world
        .borrow_mut()
        .roots
        .entry(n)
        .or_insert_with(|| PathBuf::from("/store"));
    let name = host(n);
    let software = store_software(world.clone(), board.clone(), map.clone(), n);
    sim.host(&name, software).unwrap();
    let faults = urd_env::sim::DiskFaults {
        crash_mode: setup.crash_mode,
        ..Default::default()
    };
    sim.set_disk_faults(&name, faults).unwrap();
}

/// Runs the simulation of `setup`.
pub(crate) fn run(setup: &Setup) -> Outcome {
    let mut sim = SimBuilder::new(setup.seed)
        .duration(Duration::from_hours(4))
        .build();
    let board = Switchboard::new();
    let world: World = Rc::new(RefCell::new(Shared {
        setup: setup.clone(),
        objects: Vec::new(),
        batches: Vec::new(),
        next_write: 0,
        writer_done: false,
        stop_reading: false,
        roots: (1..=setup.nodes)
            .map(|n| (node(n), PathBuf::from("/store")))
            .collect(),
        workload: sim.rng("workload"),
        reads: sim.rng("reads"),
        log: Vec::new(),
        violations: Vec::new(),
        nodes: Vec::new(),
        moved: BTreeMap::new(),
    }));
    let map = map(setup);
    for n in 1..=setup.nodes {
        start_node(&mut sim, &world, &board, &map, node(n));
    }
    sim.host(
        "writer",
        workload::writer(world.clone(), board.clone(), map.clone()),
    )
    .unwrap();
    sim.client(
        "reader",
        workload::reader(world.clone(), board.clone(), map.clone()),
    )
    .unwrap();
    let mut nemesis = nemesis::Nemesis::new(&sim, setup, board.clone());
    if setup.change {
        let joining = [node(setup.nodes + 1), node(setup.nodes + 2)];
        nemesis.strike_for(&mut sim, CHAOS / 3);
        for n in joining {
            start_node(&mut sim, &world, &board, &map, n);
            nemesis.add_node();
        }
        change_map(&world, &map, &joining, None);
        nemesis.strike_for(&mut sim, CHAOS / 3);
        if setup.seed % 2 == 0 {
            change_map(&world, &map, &[], Some(node(1)));
        }
        nemesis.strike_for(&mut sim, CHAOS / 3);
    } else {
        nemesis.strike_for(&mut sim, CHAOS);
    }
    nemesis.heal(&mut sim);
    world.borrow_mut().stop_reading = true;
    check::after_chaos(&mut sim, &world, &board, &map);
    let violations = world.borrow().violations.clone();
    let log = world.borrow().log.clone();
    let summary = summary(&world.borrow(), &sim.trace());
    Outcome {
        violations,
        summary,
        log,
        digest: sim.trace().digest(),
    }
}

/// What a run did, in numbers.
fn summary(shared: &Shared, trace: &urd_env::sim::Trace) -> String {
    let lines = |start: &str, has: &str| {
        let matching = shared
            .log
            .iter()
            .filter(|line| line.starts_with(start) && line.contains(has));
        matching.count()
    };
    let faults = trace
        .events()
        .iter()
        .filter(|e| e.kind == EventKind::Fault)
        .count();
    format!(
        "{} objects and {} of {} batches acknowledged; {} writes failed; {} reads, {} failed; \
         {} conflicts refused; {faults} faults",
        shared.objects.len(),
        shared.batches.iter().filter(|(_, acked)| *acked).count(),
        shared.batches.len(),
        lines("write ", "failed"),
        lines("read ", ""),
        lines("read ", "failed"),
        lines("write ", "conflict refused"),
    )
}

/// The seeds of a sweep: `URD_REPLICA_SEEDS` of them, or `default`, from
/// `URD_REPLICA_FIRST_SEED`, or 1.
fn seeds(default: u64) -> std::ops::Range<u64> {
    let number = |name: &str| std::env::var(name).ok().and_then(|n| n.parse().ok());
    let first = number("URD_REPLICA_FIRST_SEED").unwrap_or(1);
    first..first + number("URD_REPLICA_SEEDS").unwrap_or(default)
}

/// Runs `setup` for each seed of a sweep, and fails on the first that breaks an invariant.
fn sweep(nodes: u64, domains: u64) {
    for seed in seeds(2) {
        let outcome = run(&Setup::new(seed, nodes, domains));
        eprintln!(
            "seed {seed} ({nodes} nodes, {domains} domains): {}",
            outcome.summary
        );
        assert!(
            outcome.violations.is_empty(),
            "seed {seed} ({nodes} nodes, {domains} domains) broke: {:#?}",
            outcome.violations
        );
    }
}

#[test]
fn three_nodes_in_two_domains_lose_nothing_acknowledged() {
    sweep(3, 2);
}

#[test]
fn five_nodes_in_three_domains_lose_nothing_acknowledged() {
    sweep(5, 3);
}

#[test]
fn the_same_seed_gives_the_same_run() {
    let setup = Setup::new(7, 5, 3);
    let (one, two) = (run(&setup), run(&setup));
    assert_eq!(one.log, two.log);
    assert_eq!(one.digest, two.digest);
    assert!(one.log.len() > 100, "{}", one.log.len());
}

/// Runs seeds with `bug` planted until one breaks an invariant: the seed, and what broke.
fn caught(bug: Bug, on_nodes: bool) -> (u64, Vec<String>) {
    caught_with(bug, on_nodes, true)
}

/// [`caught`], with the store nodes running anti-entropy if `entropy`.
fn caught_with(bug: Bug, on_nodes: bool, entropy: bool) -> (u64, Vec<String>) {
    for seed in 1..=8 {
        let mut setup = Setup::new(seed, 5, 3);
        setup.writes = 150;
        setup.entropy = entropy;
        if on_nodes {
            setup.node_bug = Some(bug);
        } else {
            setup.bug = Some(bug);
        }
        let outcome = run(&setup);
        if !outcome.violations.is_empty() {
            eprintln!(
                "{bug:?} caught by seed {seed}, {} violations, the first: {}",
                outcome.violations.len(),
                outcome.violations[0]
            );
            return (seed, outcome.violations);
        }
    }
    panic!("{bug:?} went unseen in 8 seeds");
}

#[test]
fn a_write_acknowledged_at_one_copy_is_caught() {
    let (seed, broke) = caught(Bug::AckAtOne, false);
    assert!(
        broke.iter().any(|v| v.contains("copies")),
        "seed {seed}: {broke:#?}"
    );
}

#[test]
fn a_hint_dropped_before_it_is_handed_back_is_caught() {
    // Rounds would bring the owner what a dropped hint named: the hints alone are checked.
    let (seed, broke) = caught_with(Bug::HintDroppedEarly, true, false);
    assert!(
        broke.iter().any(|v| v.contains("owner")),
        "seed {seed}: {broke:#?}"
    );
}

#[test]
fn a_write_that_leaves_the_digests_as_they_were_is_caught() {
    let (seed, broke) = caught(Bug::DigestNotUpdated, true);
    assert!(
        broke
            .iter()
            .any(|v| v.contains("differs from a scan") || v.contains("owners")),
        "seed {seed}: {broke:#?}"
    );
}

#[test]
fn a_read_of_unverified_bytes_is_caught() {
    let (seed, broke) = caught(Bug::Unverified, false);
    assert!(
        broke.iter().any(|v| v.contains("bytes")),
        "seed {seed}: {broke:#?}"
    );
}

#[test]
fn a_read_that_forgets_the_old_owners_as_the_map_changes_is_caught() {
    let (seed, broke) = caught(Bug::OldOwnersForgotten, false);
    assert!(
        broke
            .iter()
            .any(|v| v.contains("absent") || v.contains("read as")),
        "seed {seed}: {broke:#?}"
    );
}
