//! The recent read latencies of each node, for the delay of a hedged read.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use crate::map::NodeId;

/// How many of its last reads each node keeps.
const KEPT: usize = 64;

/// The last read latencies of each node.
#[derive(Default)]
pub(crate) struct Latencies {
    nodes: Mutex<BTreeMap<NodeId, Ring>>,
}

/// The last [`KEPT`] latencies of a node, the oldest replaced first.
#[derive(Default)]
struct Ring {
    times: Vec<Duration>,
    next: usize,
}

impl Latencies {
    /// Notes a read of `node` that took `took`.
    pub(crate) fn note(&self, node: NodeId, took: Duration) {
        let mut nodes = self.nodes.lock().unwrap_or_else(PoisonError::into_inner);
        let ring = nodes.entry(node).or_default();
        if ring.times.len() < KEPT {
            ring.times.push(took);
        } else {
            ring.times[ring.next] = took;
        }
        ring.next = (ring.next + 1) % KEPT;
    }

    /// How long to wait for `node` before asking the next node too: the 95th percentile of
    /// its last reads, within `low` and `high`; `high` for a node with no read yet, which may
    /// be slow. But no wait at all for a node whose median read took longer than `high`: it
    /// is slow now, and waiting for it would only make every read it is first for wait
    /// `high` for nothing. It is still asked, so its answers are still noted, and the wait
    /// comes back once it answers in time again.
    pub(crate) fn hedge_delay(&self, node: NodeId, low: Duration, high: Duration) -> Duration {
        let nodes = self.nodes.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(ring) = nodes.get(&node).filter(|ring| !ring.times.is_empty()) else {
            return high;
        };
        let mut times = ring.times.clone();
        times.sort_unstable();
        if times[times.len() / 2] > high {
            return Duration::ZERO;
        }
        let at = (times.len() * 95).div_ceil(100).saturating_sub(1);
        times[at].clamp(low, high)
    }
}
