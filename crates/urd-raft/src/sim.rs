//! Links between the nodes of a simulated cluster (feature `sim`): [`SimNetwork`], a switch
//! that every node's [`SimLinks`] goes through, with delays, losses, partitions and a node
//! cut off, all drawn from one seeded stream.
//!
//! Each node of a simulation is a host of `urd-env`'s simulation, on a runtime of its own.
//! A call is carried as the real links would carry it, as bytes, and handled by a task on
//! the receiving node's runtime:
//!
//! - **Delays**: the request and the reply each take a delay drawn between
//!   [`LinkFaults::min_delay`] and [`LinkFaults::max_delay`], so that calls on one link
//!   overtake each other: **reordering**.
//! - **Losses**: a request or a reply is lost with [`LinkFaults::loss`]; its caller waits
//!   until its timeout.
//! - **Partitions**: a pair of nodes cut apart loses every message between them, those in
//!   flight included (a message is checked when it is sent and again when it arrives).
//!   [`SimNetwork::isolate`] cuts a node off from all others.
//! - **Crashes**: a node whose host is down refuses calls at once, as a machine whose
//!   sockets closed; its replies in flight are lost. Each boot of a node serves anew
//!   ([`SimNetwork::links`]).
//!
//! Every draw happens on the simulation's one thread, in the order the simulation runs, so
//! that a seed gives the same messages the same fates.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use urd_env::sim::SimRng;

use crate::clock;
use crate::links::{GroupId, Inbound, LinkError, Links, Peer, Reply};
use crate::node::Roles;
use crate::wire;

/// What the links of a simulation do to messages.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinkFaults {
    /// The shortest delay of a message.
    pub min_delay: Duration,
    /// The longest.
    pub max_delay: Duration,
    /// The chance that a message is lost.
    pub loss: f64,
}

impl Default for LinkFaults {
    /// Delays of 1 to 5 ms, nothing lost.
    fn default() -> Self {
        Self {
            min_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
            loss: 0.0,
        }
    }
}

/// A call delivered to a node.
struct Delivery {
    from: Peer,
    group: GroupId,
    request: Vec<u8>,
    reply: oneshot::Sender<Result<Vec<u8>, LinkError>>,
}

/// A node's boot, as the switch knows it.
struct Endpoint {
    roles: Roles,
    mailbox: mpsc::UnboundedSender<Delivery>,
}

struct Switch {
    rng: SimRng,
    faults: LinkFaults,
    nodes: BTreeMap<u64, Endpoint>,
    /// The pairs cut apart, the smaller id first.
    cut: BTreeSet<(u64, u64)>,
    boots: u64,
    /// Messages sent, and lost to faults or partitions.
    sent: u64,
    lost: u64,
    /// The bytes of snapshots' chunks sent and not answered, by pair of nodes (sender
    /// first), and the most there ever were.
    chunks_in_flight: BTreeMap<(u64, u64), u64>,
    /// The bytes of data of the chunks each node is taking in.
    taking: BTreeMap<u64, u64>,
    /// The last chunks of snapshots each node is taking in: it installs the snapshot
    /// before it answers them.
    taking_last: BTreeMap<u64, u64>,
    most_chunk_bytes: u64,
}

impl Switch {
    fn is_cut(&self, a: u64, b: u64) -> bool {
        self.cut.contains(&(a.min(b), a.max(b)))
    }

    /// The fate of a message from `a` to `b`, sent now: its delay, or `None` if lost.
    fn send(&mut self, a: u64, b: u64) -> Option<Duration> {
        self.sent += 1;
        let lost = self.is_cut(a, b) || self.rng.chance(self.faults.loss);
        let delay = self
            .rng
            .duration(self.faults.min_delay, self.faults.max_delay);
        if lost {
            self.lost += 1;
            return None;
        }
        Some(delay)
    }
}

/// The switch of a simulated cluster: see the [module documentation](self). Cheap to clone:
/// clones share one switch.
#[derive(Clone)]
pub struct SimNetwork {
    switch: Arc<Mutex<Switch>>,
}

impl std::fmt::Debug for SimNetwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let switch = self.lock();
        f.debug_struct("SimNetwork")
            .field("faults", &switch.faults)
            .field("cut", &switch.cut)
            .finish_non_exhaustive()
    }
}

impl SimNetwork {
    /// A switch whose draws come from `rng`, with `faults`.
    pub fn new(rng: SimRng, faults: LinkFaults) -> Self {
        Self {
            switch: Arc::new(Mutex::new(Switch {
                rng,
                faults,
                nodes: BTreeMap::new(),
                cut: BTreeSet::new(),
                boots: 0,
                sent: 0,
                lost: 0,
                chunks_in_flight: BTreeMap::new(),
                taking: BTreeMap::new(),
                taking_last: BTreeMap::new(),
                most_chunk_bytes: 0,
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Switch> {
        self.switch.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The links of the node `node`, with `roles`, for one boot of it: call it at each
    /// boot, inside its host. Calls to it are refused until it serves.
    pub fn links(&self, node: u64, roles: Roles) -> SimLinks {
        let (mailbox, deliveries) = mpsc::unbounded_channel();
        let mut switch = self.lock();
        switch.boots += 1;
        let boot = switch.boots;
        switch.nodes.insert(node, Endpoint { roles, mailbox });
        SimLinks {
            network: self.clone(),
            me: Peer { id: node, roles },
            boot,
            deliveries: Mutex::new(Some(deliveries)),
        }
    }

    /// Sets what the links do to messages from now on.
    pub fn set_faults(&self, faults: LinkFaults) {
        self.lock().faults = faults;
    }

    /// Cuts `a` and `b` apart: every message between them is lost, those in flight too.
    pub fn partition(&self, a: u64, b: u64) {
        if a != b {
            self.lock().cut.insert((a.min(b), a.max(b)));
        }
    }

    /// Joins `a` and `b` again.
    pub fn heal(&self, a: u64, b: u64) {
        self.lock().cut.remove(&(a.min(b), a.max(b)));
    }

    /// Cuts `node` off from every node of `others`.
    pub fn isolate(&self, node: u64, others: impl IntoIterator<Item = u64>) {
        for other in others {
            self.partition(node, other);
        }
    }

    /// Joins every pair again.
    pub fn heal_all(&self) {
        self.lock().cut.clear();
    }

    /// Whether `a` and `b` are cut apart.
    pub fn is_cut(&self, a: u64, b: u64) -> bool {
        self.lock().is_cut(a, b)
    }

    /// Messages sent so far, and those lost.
    pub fn counts(&self) -> (u64, u64) {
        let switch = self.lock();
        (switch.sent, switch.lost)
    }

    /// The most bytes of snapshots' chunks that were ever sent by one node to another and
    /// not answered: what the window of the sending bounds.
    pub fn most_chunk_bytes_in_flight(&self) -> u64 {
        self.lock().most_chunk_bytes
    }

    /// The bytes of data of the chunks of snapshots that `node` is taking in now: written,
    /// synced, or waiting for the ones before. The probes, which carry none, do not count.
    pub fn chunk_data_taken_by(&self, node: u64) -> u64 {
        self.lock().taking.get(&node).copied().unwrap_or(0)
    }

    /// Whether `node` is taking in the last chunk of a snapshot now: writing it, or
    /// installing the snapshot it completes, before it answers.
    pub fn last_chunk_taken_by(&self, node: u64) -> bool {
        self.lock()
            .taking_last
            .get(&node)
            .is_some_and(|&count| count > 0)
    }

    /// The mailbox of `node`'s current boot, if it has one, with the roles it serves as.
    fn endpoint(&self, node: u64) -> Option<(mpsc::UnboundedSender<Delivery>, Roles)> {
        let switch = self.lock();
        let endpoint = switch.nodes.get(&node)?;
        Some((endpoint.mailbox.clone(), endpoint.roles))
    }
}

/// The links of one boot of one node of a simulated cluster: see the
/// [module documentation](self).
pub struct SimLinks {
    network: SimNetwork,
    me: Peer,
    boot: u64,
    /// The calls to this node, until it serves them.
    deliveries: Mutex<Option<mpsc::UnboundedReceiver<Delivery>>>,
}

impl std::fmt::Debug for SimLinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimLinks")
            .field("me", &self.me)
            .field("boot", &self.boot)
            .finish_non_exhaustive()
    }
}

impl SimLinks {
    /// The network this node's links go through.
    pub fn network(&self) -> &SimNetwork {
        &self.network
    }
}

/// Carries `request` from `from` to `to`, and its reply back: the delivery of a call.
async fn carry(
    network: SimNetwork,
    from: Peer,
    to: u64,
    group: GroupId,
    request: Vec<u8>,
) -> Result<Vec<u8>, LinkError> {
    let _in_flight = ChunkInFlight::new(&network, (from.id, to), &request);
    let Some(delay) = network.lock().send(from.id, to) else {
        return std::future::pending().await;
    };
    tokio::time::sleep(delay).await;
    if network.is_cut(from.id, to) {
        return std::future::pending().await;
    }
    let Some((mailbox, _)) = network.endpoint(to) else {
        return Err(LinkError::Unreachable(format!("node {to} is unknown")));
    };
    let (reply, replied) = oneshot::channel();
    let delivery = Delivery {
        from,
        group,
        request,
        reply,
    };
    if mailbox.send(delivery).is_err() {
        return Err(LinkError::Unreachable(format!("node {to} is down")));
    }
    match replied.await {
        Ok(answer) => answer,
        // The node went down with the call: its reply is lost.
        Err(_) => std::future::pending().await,
    }
}

/// A chunk of a snapshot in flight, counted until its call ends, answered or not.
struct ChunkInFlight {
    network: SimNetwork,
    pair: (u64, u64),
    bytes: u64,
}

impl ChunkInFlight {
    fn new(network: &SimNetwork, pair: (u64, u64), request: &[u8]) -> Option<Self> {
        if request.first() != Some(&wire::CHUNK_TAG) {
            return None;
        }
        let bytes = request.len() as u64;
        let mut switch = network.lock();
        let in_flight = switch.chunks_in_flight.entry(pair).or_default();
        *in_flight += bytes;
        let most = *in_flight;
        switch.most_chunk_bytes = switch.most_chunk_bytes.max(most);
        Some(Self {
            network: network.clone(),
            pair,
            bytes,
        })
    }
}

impl Drop for ChunkInFlight {
    fn drop(&mut self) {
        let mut switch = self.network.lock();
        if let Some(in_flight) = switch.chunks_in_flight.get_mut(&self.pair) {
            *in_flight = in_flight.saturating_sub(self.bytes);
        }
    }
}

/// The data of a chunk of a snapshot that the node it was sent to is taking in, counted
/// while its handler runs: until it answers, or the node goes down.
struct ChunkTaken {
    network: SimNetwork,
    node: u64,
    data: u64,
    last: bool,
}

impl ChunkTaken {
    fn new(network: &SimNetwork, node: u64, request: &[u8]) -> Option<Self> {
        if request.first() != Some(&wire::CHUNK_TAG) {
            return None;
        }
        let Ok(wire::Request::Chunk(chunk)) = wire::decode_request(request) else {
            return None;
        };
        let data = chunk.data.len() as u64;
        let last = data > 0 && chunk.offset + data == chunk.total;
        let mut switch = network.lock();
        *switch.taking.entry(node).or_default() += data;
        if last {
            *switch.taking_last.entry(node).or_default() += 1;
        }
        drop(switch);
        Some(Self {
            network: network.clone(),
            node,
            data,
            last,
        })
    }
}

impl Drop for ChunkTaken {
    fn drop(&mut self) {
        let mut switch = self.network.lock();
        if let Some(taking) = switch.taking.get_mut(&self.node) {
            *taking = taking.saturating_sub(self.data);
        }
        if self.last
            && let Some(count) = switch.taking_last.get_mut(&self.node)
        {
            *count = count.saturating_sub(1);
        }
    }
}

impl Links for SimLinks {
    fn call(
        &self,
        to: u64,
        _addr: &str,
        group: GroupId,
        request: Vec<u8>,
        timeout: Duration,
    ) -> Reply {
        let (network, from) = (self.network.clone(), self.me);
        Box::pin(async move {
            let carried = carry(network, from, to, group, request);
            tokio::time::timeout(timeout, carried)
                .await
                .unwrap_or(Err(LinkError::Timeout))
        })
    }

    /// Serves the calls to this boot of the node with `inbound`, each on a task of its own,
    /// on the runtime of the caller: the node's host.
    fn serve(&self, inbound: Arc<dyn Inbound>) {
        let taken = self
            .deliveries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(mut deliveries) = taken else {
            return;
        };
        let (network, me) = (self.network.clone(), self.me.id);
        clock::spawn(async move {
            while let Some(delivery) = deliveries.recv().await {
                let (inbound, network) = (inbound.clone(), network.clone());
                clock::spawn(answer(inbound, network, me, delivery));
            }
        });
    }
}

/// Handles one call delivered to `me`, and sends its reply back, through the switch.
async fn answer(inbound: Arc<dyn Inbound>, network: SimNetwork, me: u64, delivery: Delivery) {
    let Delivery {
        from,
        group,
        request,
        reply,
    } = delivery;
    let taken = ChunkTaken::new(&network, me, &request);
    let answer = inbound.handle(from, group, request).await;
    drop(taken);
    let Some(delay) = network.lock().send(me, from.id) else {
        return;
    };
    tokio::time::sleep(delay).await;
    if !network.is_cut(me, from.id) {
        let _ = reply.send(answer);
    }
}
