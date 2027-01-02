//! The clients of the simulation, and the faults.
//!
//! Each client makes calls on random nodes: linearizable reads, conditional ref moves (a
//! write conditional on the version it last saw) and workspace updates (writes with no
//! condition), each writing a value of its own; and conditional writes of entries of the
//! directory's registry, as a server's users and repositories are, beside the map that
//! the membership changes write. A write whose answer was lost is recorded
//! with no answer, and a conditional one is tried again with the same condition, as a
//! caller does after a leader change.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use urd_env::Env as _;
use urd_env::sim::{CrashMode, DiskFaults, Sim, SimEnv, SimRng};
use urd_raft::Roles;
use urd_raft::check::{Call, Op};
use urd_raft::links::{LinkError, Links as _};
use urd_raft::sim::{LinkFaults, SimLinks, SimNetwork};

use super::front::{Answer, Ask, CLIENT, decode_answer, encode_ask};
use super::{Scripted, Setup, SharedRef, host};

/// The keys of refs, moved by conditional writes, and of workspaces, updated without; then
/// the keys of the directory's registry, changed by conditional writes, as many as the
/// setup says.
const REFS: u64 = 4;
const WORKSPACES: u64 = 2;

/// How long a client waits for an answer.
const CALL_TIMEOUT: Duration = Duration::from_secs(3);

/// The ids of the clients' links: after every node's.
const CLIENT_IDS: u64 = 1_000;

fn key_name(key: u64) -> Vec<u8> {
    if key < REFS {
        format!("ref/{key}").into_bytes()
    } else if key < REFS + WORKSPACES {
        format!("ws/{key}").into_bytes()
    } else {
        let mut name = urd_raft::directory::REGISTRY.to_vec();
        name.extend_from_slice(format!("u/sim{key}").as_bytes());
        name
    }
}

fn now(env: &SimEnv) -> Duration {
    env.now().duration_since(SystemTime::UNIX_EPOCH).unwrap()
}

/// Asks `node` over `links`; `None` if no answer came.
async fn ask(links: &SimLinks, node: u64, question: &Ask) -> Result<Answer, LinkError> {
    let reply = links
        .call(node, "", CLIENT, encode_ask(question), CALL_TIMEOUT)
        .await?;
    decode_answer(&reply).map_err(|error| LinkError::BadReply(error.to_string()))
}

/// Adds the admin client: it asks what the driver queues, each until done, and stops once
/// told to and its queue is empty.
pub(crate) fn admin(sim: &mut Sim<'_>, setup: &Setup, network: &SimNetwork, shared: &SharedRef) {
    let (network, shared) = (network.clone(), shared.clone());
    let nodes = setup.founders + setup.spares;
    let mut rng = sim.rng("admin");
    sim.client("admin", move |_env| async move {
        let links = network.links(CLIENT_IDS, Roles::API);
        loop {
            let next = shared.borrow_mut().admin.pop_front();
            let Some(question) = next else {
                if shared.borrow().admin_done {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            };
            shared.borrow_mut().admin_busy = true;
            let mut tries = 0;
            loop {
                let node = pick(&shared, &mut rng, nodes);
                if let Ok(Answer::Done) = ask(&links, node, &question).await {
                    break;
                }
                tries += 1;
                if tries == 400 {
                    let why = format!("the admin's {question:?} was never done");
                    shared.borrow_mut().violations.push(why);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            shared.borrow_mut().admin_busy = false;
        }
    })
    .unwrap();
}

/// The node the admin asks: one that runs and whose replica of the directory is in its
/// membership and knows a leader, as a real caller would ask a member it knows; any node if
/// none does, such as before the cluster is founded.
fn pick(shared: &SharedRef, rng: &mut SimRng, nodes: u64) -> u64 {
    let members: Vec<u64> = shared
        .borrow()
        .reports
        .iter()
        .filter(|&(&id, report)| {
            report.groups.get(&0).is_some_and(|directory| {
                directory.leader.is_some() && directory.membership.get_node(&id).is_some()
            })
        })
        .map(|(&id, _)| id)
        .collect();
    if members.is_empty() {
        1 + rng.below(nodes)
    } else {
        members[rng.index(members.len())]
    }
}

/// What a client knows of a key: the value it last saw and its version.
type Known = BTreeMap<u64, (u64, u64)>;

/// Adds the client `client`, which makes `setup.calls` calls.
pub(crate) fn client(
    sim: &mut Sim<'_>,
    setup: &Setup,
    network: &SimNetwork,
    shared: &SharedRef,
    client: u64,
) {
    let (network, shared) = (network.clone(), shared.clone());
    let (nodes, calls) = (setup.founders + setup.spares, setup.calls);
    let keys = REFS + WORKSPACES + setup.registry;
    let mut rng = sim.rng(&format!("client {client}"));
    sim.client(&format!("client-{client}"), move |env| async move {
        let links = network.links(CLIENT_IDS + 1 + client, Roles::API);
        let mut known = Known::new();
        for call in 0..calls {
            let key = rng.below(keys);
            let value = ((client + 1) << 40) | (call + 1);
            let node = 1 + rng.below(nodes);
            if rng.chance(0.4) {
                read(&env, &links, &shared, &mut known, node, key).await;
            } else {
                let mut tries = Tries {
                    env: &env,
                    links: &links,
                    shared: &shared,
                    rng: &mut rng,
                    nodes,
                };
                tries.write(&mut known, key, value).await;
            }
            tokio::time::sleep(Duration::from_millis(rng.below(40))).await;
        }
        shared.borrow_mut().clients_left -= 1;
        Ok(())
    })
    .unwrap();
}

/// A linearizable read of `key` on `node`, recorded if answered.
async fn read(
    env: &SimEnv,
    links: &SimLinks,
    shared: &SharedRef,
    known: &mut Known,
    node: u64,
    key: u64,
) -> Option<Option<u64>> {
    let invoked = now(env);
    let answer = ask(links, node, &Ask::Read(key_name(key))).await;
    let Ok(Answer::Read(found)) = answer else {
        return None;
    };
    if let Some(seen) = found {
        known.insert(key, seen);
    } else {
        known.remove(&key);
    }
    shared.borrow_mut().history.push(Call {
        key,
        op: Op::Read(found.map(|(value, _)| value)),
        invoked,
        answered: Some(now(env)),
    });
    Some(found.map(|(value, _)| value))
}

/// The tries of one write.
struct Tries<'a> {
    env: &'a SimEnv,
    links: &'a SimLinks,
    shared: &'a SharedRef,
    rng: &'a mut SimRng,
    nodes: u64,
}

impl Tries<'_> {
    /// Writes `value` to `key`: conditional on what the client knows for a ref or an entry
    /// of the registry, with no condition for a workspace. Tried again on another node
    /// while not applied, and once more, with the same condition, after an unknown outcome
    /// for a conditional write.
    async fn write(&mut self, known: &mut Known, key: u64, value: u64) {
        let cas = !(REFS..REFS + WORKSPACES).contains(&key);
        let expected = known.get(&key).copied();
        let question = Ask::Write {
            key: key_name(key),
            cas,
            version: expected.map(|(_, version)| version),
            value,
        };
        let op = if cas {
            Op::Cas {
                expected: expected.map(|(value, _)| value),
                new: value,
                done: true,
            }
        } else {
            Op::Write(value)
        };
        let mut unknown_tries = 0;
        for _ in 0..6 {
            let node = 1 + self.rng.below(self.nodes);
            let invoked = now(self.env);
            let answer = ask(self.links, node, &question).await;
            let answered = Some(now(self.env));
            let record = |op: Op, answered: Option<Duration>| Call {
                key,
                op,
                invoked,
                answered,
            };
            let call = match answer {
                Ok(Answer::Committed(revision)) => {
                    known.insert(key, (value, revision));
                    record(op, answered)
                }
                Ok(Answer::Conflict) => {
                    known.remove(&key);
                    record(conflict(op), answered)
                }
                Ok(Answer::NotApplied(_)) | Err(LinkError::Unreachable(_)) => continue,
                _ => {
                    // No answer, or one that says the outcome is unknown.
                    self.shared.borrow_mut().history.push(record(op, None));
                    unknown_tries += 1;
                    if cas && unknown_tries < 2 {
                        continue;
                    }
                    known.remove(&key);
                    return;
                }
            };
            self.shared.borrow_mut().history.push(call);
            return;
        }
    }
}

fn conflict(op: Op) -> Op {
    match op {
        Op::Cas { expected, new, .. } => Op::Cas {
            expected,
            new,
            done: false,
        },
        other => other,
    }
}

/// After the run: a linearizable read of every key, on every node in turn, each recorded,
/// until one answers for each key.
pub(crate) fn final_reads(
    sim: &mut Sim<'_>,
    setup: &Setup,
    network: &SimNetwork,
    shared: &SharedRef,
) {
    let (network, shared) = (network.clone(), shared.clone());
    let nodes = setup.founders + setup.spares;
    let keys = REFS + WORKSPACES + setup.registry;
    sim.client("final reads", move |env| async move {
        let links = network.links(CLIENT_IDS - 1, Roles::API);
        let mut known = Known::new();
        for key in 0..keys {
            let mut answered = false;
            for round in 0..20 {
                let node = 1 + (key + round) % nodes;
                if read(&env, &links, &shared, &mut known, node, key)
                    .await
                    .is_some()
                {
                    answered = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if !answered {
                let why = format!("no node answered the final read of key {key}");
                shared.borrow_mut().violations.push(why);
            }
        }
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

/// After the run: each running node's replicas, audited.
pub(crate) fn audit(
    sim: &mut Sim<'_>,
    setup: &Setup,
    network: &SimNetwork,
    shared: &SharedRef,
) -> BTreeMap<u64, Vec<super::Audited>> {
    let audits = std::rc::Rc::new(std::cell::RefCell::new(BTreeMap::new()));
    let (network, shared, out) = (network.clone(), shared.clone(), audits.clone());
    let nodes: Vec<u64> = (1..=setup.founders + setup.spares).collect();
    sim.client("audit", move |_env| async move {
        let links = network.links(CLIENT_IDS - 2, Roles::API);
        for node in nodes {
            let running = shared.borrow().reports.contains_key(&node);
            if !running {
                continue;
            }
            match ask(&links, node, &Ask::Audit).await {
                Ok(Answer::Audit(replicas)) => {
                    out.borrow_mut().insert(node, replicas);
                }
                other => {
                    let why = format!("node {node} did not answer its audit: {other:?}");
                    shared.borrow_mut().violations.push(why);
                }
            }
        }
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    audits.take()
}

/// A fault under way, and when it ends.
#[derive(Clone, Copy, Debug)]
enum Undo {
    Restart(u64),
    Heal(u64, u64),
    HealAll(u64),
    Disk(u64),
}

/// The faults of a run, drawn from the seed: one every 150 to 600 ms, each undone after
/// 100 ms to 2 s.
pub(crate) struct Chaos {
    rng: SimRng,
    setup: Setup,
    network: SimNetwork,
    /// When the clients started.
    began: Duration,
    /// The script's actions not done yet, in order.
    script: std::collections::VecDeque<(u64, Scripted)>,
    next: Duration,
    undo: Vec<(Duration, Undo)>,
    down: Vec<u64>,
    joined: u64,
    left: u64,
    /// For a cut while a snapshot is received: when the node began to take in chunks, and
    /// how long after that the power goes, at a moment it takes one in.
    receiving: Option<(Duration, Duration)>,
}

impl Chaos {
    pub(crate) fn new(sim: &Sim<'_>, setup: &Setup, network: &SimNetwork) -> Self {
        Self {
            rng: sim.rng("chaos"),
            setup: setup.clone(),
            network: network.clone(),
            began: sim.elapsed(),
            script: {
                let mut script = setup.script.clone();
                script.sort_by_key(|&(at, _)| at);
                script.into()
            },
            next: sim.elapsed() + Duration::from_millis(300),
            undo: Vec::new(),
            down: Vec::new(),
            joined: 0,
            left: 0,
            receiving: None,
        }
    }

    /// The nodes that run: the founders and the spares that joined, less those down.
    fn up(&self, shared: &SharedRef) -> Vec<u64> {
        let started = shared.borrow().started.clone();
        let leaving = shared.borrow().leaving.clone();
        started
            .into_iter()
            .filter(|node| !self.down.contains(node) && !leaving.contains(node))
            .collect()
    }

    /// Whether the script is played out.
    pub(crate) fn script_done(&self) -> bool {
        self.script.is_empty()
    }

    /// Plays the script's actions due.
    fn play(&mut self, sim: &mut Sim<'_>, shared: &SharedRef) {
        let now = sim.elapsed();
        while let Some(&(at, action)) = self.script.front() {
            let due = self.began + Duration::from_millis(at);
            if due > now {
                return;
            }
            if let Scripted::PowerCutReceiving(node) | Scripted::PowerCutInstalling(node) = action {
                let installing = matches!(action, Scripted::PowerCutInstalling(_));
                if !self.cut_while_receiving(sim, shared, (node, installing), due) {
                    return;
                }
            } else {
                self.act(sim, shared, action);
            }
            self.script.pop_front();
        }
    }

    /// Whether the cut of `node` while it receives a snapshot, due at `due`, is done or
    /// given up.
    /// Cuts the power of `node` while it takes in a chunk, or the last one if `installing`.
    fn cut_while_receiving(
        &mut self,
        sim: &mut Sim<'_>,
        shared: &SharedRef,
        (node, installing): (u64, bool),
        due: Duration,
    ) -> bool {
        let now = sim.elapsed();
        if now > due + Duration::from_secs(10) {
            self.receiving = None;
            return true;
        }
        if self.down.contains(&node) {
            self.receiving = None;
            return false;
        }
        let taking = if installing {
            self.network.last_chunk_taken_by(node)
        } else {
            self.network.chunk_data_taken_by(node) > 0
        };
        let (since, after) = match self.receiving {
            Some(armed) => armed,
            None if taking => {
                let (least, most) = if installing { (0, 20) } else { (4, 400) };
                let after =
                    (self.rng).duration(Duration::from_millis(least), Duration::from_millis(most));
                *self.receiving.insert((now, after))
            }
            None => return false,
        };
        if now < since + after || !taking {
            return false;
        }
        self.receiving = None;
        let last = self.network.last_chunk_taken_by(node);
        let mut borrowed = shared.borrow_mut();
        borrowed.cuts_receiving.0 += 1;
        borrowed.cuts_receiving.1 += u64::from(last);
        drop(borrowed);
        self.power_cut(sim, shared, node);
        self.undo
            .push((now + Duration::from_millis(150), Undo::Restart(node)));
        true
    }

    fn act(&mut self, sim: &mut Sim<'_>, shared: &SharedRef, action: Scripted) {
        match action {
            Scripted::Join(node) => {
                let domain = super::member(&self.setup, node).domain;
                let mut borrowed = shared.borrow_mut();
                borrowed.admin.push_back(Ask::Join { node, domain });
                borrowed.started.insert(node);
                drop(borrowed);
                sim.restart(&host(node)).unwrap();
            }
            Scripted::Leave(node) => {
                let mut borrowed = shared.borrow_mut();
                borrowed.leaving.insert(node);
                borrowed.admin.push_back(Ask::Leave(node));
            }
            Scripted::Restart(node) => {
                shared.borrow_mut().reports.remove(&node);
                sim.restart(&host(node)).unwrap();
            }
            Scripted::PowerCut(node)
            | Scripted::PowerCutReceiving(node)
            | Scripted::PowerCutInstalling(node) => {
                self.power_cut(sim, shared, node);
            }
            Scripted::PowerCutLeader(group) => {
                if let Some(leader) = leader_of(shared, group) {
                    self.power_cut(sim, shared, leader);
                }
            }
            Scripted::Revive(node) => {
                if self.down.contains(&node) {
                    self.down.retain(|&down| down != node);
                    sim.restart(&host(node)).unwrap();
                }
            }
            Scripted::SlowSyncs(node) => {
                let slow = DiskFaults {
                    crash_mode: CrashMode::AnySubset,
                    min_sync_latency: Duration::from_millis(20),
                    max_sync_latency: Duration::from_millis(60),
                    ..DiskFaults::default()
                };
                sim.set_disk_faults(&host(node), slow).unwrap();
            }
        }
    }

    fn power_cut(&mut self, sim: &mut Sim<'_>, shared: &SharedRef, node: u64) {
        if self.down.contains(&node) {
            return;
        }
        shared.borrow_mut().reports.remove(&node);
        sim.crash(&host(node)).unwrap();
        self.down.push(node);
    }

    /// After each step: plays the script, undoes the faults due, and starts the next one
    /// if due.
    pub(crate) fn step(&mut self, sim: &mut Sim<'_>, shared: &SharedRef) {
        self.play(sim, shared);
        let now = sim.elapsed();
        let due: Vec<Undo> = {
            let (due, later) = std::mem::take(&mut self.undo)
                .into_iter()
                .partition(|(at, _)| *at <= now);
            self.undo = later;
            due.into_iter().map(|(_, undo)| undo).collect()
        };
        for undo in due {
            self.undo(sim, shared, undo);
        }
        if now < self.next {
            return;
        }
        self.next = now
            + self
                .rng
                .duration(Duration::from_millis(150), Duration::from_millis(600));
        let until = now
            + self
                .rng
                .duration(Duration::from_millis(100), Duration::from_secs(2));
        if let Some(undo) = self.start(sim, shared) {
            self.undo.push((until, undo));
        }
    }

    fn undo(&mut self, sim: &mut Sim<'_>, shared: &SharedRef, undo: Undo) {
        match undo {
            Undo::Restart(node) => {
                if self.down.contains(&node) {
                    self.down.retain(|&down| down != node);
                    sim.restart(&host(node)).unwrap();
                }
            }
            Undo::Heal(a, b) => self.network.heal(a, b),
            Undo::HealAll(node) => {
                for other in 1..=self.setup.founders + self.setup.spares {
                    self.network.heal(node, other);
                }
            }
            Undo::Disk(node) => {
                let faults = DiskFaults {
                    crash_mode: CrashMode::AnySubset,
                    ..DiskFaults::default()
                };
                sim.set_disk_faults(&host(node), faults).unwrap();
            }
        }
        let _ = shared;
    }

    /// Starts a fault of a kind the setup allows, drawn from the seed.
    fn start(&mut self, sim: &mut Sim<'_>, shared: &SharedRef) -> Option<Undo> {
        let faults = self.setup.faults;
        let up = self.up(shared);
        if up.is_empty() {
            return None;
        }
        let node = up[self.rng.index(up.len())];
        let other = up[self.rng.index(up.len())];
        match self.rng.below(5) {
            0 if faults.crashes && self.down.is_empty() => {
                self.power_cut(sim, shared, node);
                Some(Undo::Restart(node))
            }
            1 if faults.partitions && node != other => {
                self.network.partition(node, other);
                Some(Undo::Heal(node, other))
            }
            2 if faults.isolated_leader => {
                let leader = leader_of(shared, 1).or_else(|| leader_of(shared, 0))?;
                let all = 1..=self.setup.founders + self.setup.spares;
                self.network.isolate(leader, all);
                Some(Undo::HealAll(leader))
            }
            3 if faults.slow_disks => {
                let slow = DiskFaults {
                    crash_mode: CrashMode::AnySubset,
                    min_latency: Duration::from_millis(1),
                    max_latency: Duration::from_millis(20),
                    min_sync_latency: Duration::from_millis(5),
                    max_sync_latency: Duration::from_millis(60),
                    ..DiskFaults::default()
                };
                sim.set_disk_faults(&host(node), slow).unwrap();
                Some(Undo::Disk(node))
            }
            4 if faults.membership => {
                self.change_membership(sim, shared);
                None
            }
            _ => None,
        }
    }

    /// A spare joins, or, once one joined, a node leaves: never below three members.
    fn change_membership(&mut self, sim: &mut Sim<'_>, shared: &SharedRef) {
        if self.joined < self.setup.spares && (self.rng.chance(0.6) || self.joined == self.left) {
            self.joined += 1;
            let node = self.setup.founders + self.joined;
            let domain = super::member(&self.setup, node).domain;
            let mut borrowed = shared.borrow_mut();
            borrowed.admin.push_back(Ask::Join { node, domain });
            borrowed.started.insert(node);
            drop(borrowed);
            sim.restart(&host(node)).unwrap();
            return;
        }
        let members = self.up(shared);
        if self.left < self.joined && members.len() > 3 {
            let node = members[self.rng.index(members.len())];
            self.left += 1;
            let mut borrowed = shared.borrow_mut();
            borrowed.leaving.insert(node);
            borrowed.admin.push_back(Ask::Leave(node));
        }
    }

    /// Undoes every fault: restarts the nodes down, joins every pair, fast disks, links
    /// that lose nothing.
    pub(crate) fn heal(&mut self, sim: &mut Sim<'_>, shared: &SharedRef) {
        for (_, undo) in std::mem::take(&mut self.undo) {
            self.undo(sim, shared, undo);
        }
        for node in std::mem::take(&mut self.down) {
            sim.restart(&host(node)).unwrap();
        }
        for node in 1..=self.setup.founders + self.setup.spares {
            let faults = DiskFaults {
                crash_mode: CrashMode::AnySubset,
                ..DiskFaults::default()
            };
            sim.set_disk_faults(&host(node), faults).unwrap();
        }
        self.network.heal_all();
        self.network.set_faults(LinkFaults::default());
    }
}

/// The leader of `group`, as the reports say.
fn leader_of(shared: &SharedRef, group: u64) -> Option<u64> {
    let borrowed = shared.borrow();
    borrowed.reports.iter().find_map(|(&node, report)| {
        report
            .groups
            .get(&group)
            .filter(|status| status.leading)
            .map(|_| node)
    })
}
