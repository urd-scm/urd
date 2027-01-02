//! What a group applied, told to the reads that wait for it: [`Applied`].
//!
//! A linearizable read waits until the group applied every entry committed when it was
//! asked. The consensus says what it applied in its metrics, a watch channel of tokio; but
//! that channel wakes its waiters in an order drawn at random, not from the seed of the
//! simulation, so that reads waiting together would be answered in another order from one
//! run to the next. One task alone waits on the metrics ([`relay`]), and tells the reads
//! through a [`Notify`], which wakes its waiters in the order they came.

use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use openraft::RaftMetrics;
use openraft::async_runtime::WatchReceiver as _;
use openraft::type_config::alias::WatchReceiverOf;
use tokio::sync::Notify;

use crate::types::{GroupTypes, LogId};

/// The metrics of a group, as the consensus sends them.
type Metrics = WatchReceiverOf<GroupTypes, RaftMetrics<GroupTypes>>;

/// The last entry a group applied, and whether its consensus stopped.
#[derive(Debug, Default)]
pub(crate) struct Applied {
    state: Mutex<State>,
    /// Woken at each change of `state`.
    changed: Notify,
}

#[derive(Debug, Default)]
struct State {
    last: Option<LogId>,
    stopped: bool,
}

/// The consensus stopped before it applied the entry a read waits for.
#[derive(Debug)]
pub(crate) struct Stopped;

impl Applied {
    /// Waits until the group applied `wanted`, or an entry after it.
    ///
    /// # Errors
    ///
    /// [`Stopped`] if the consensus stopped first.
    pub(crate) async fn wait_for(&self, wanted: &LogId) -> Result<(), Stopped> {
        loop {
            // Registered before the check, so that no change between the two is missed.
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            {
                let state = self.lock();
                if state.last.as_ref() >= Some(wanted) {
                    return Ok(());
                }
                if state.stopped {
                    return Err(Stopped);
                }
            }
            changed.await;
        }
    }

    /// Waits until the group applied an entry after the one of index `index` (any entry,
    /// if `None`); gives the index of the last entry applied then.
    ///
    /// # Errors
    ///
    /// [`Stopped`] if the consensus stopped first.
    pub(crate) async fn wait_past(&self, index: Option<u64>) -> Result<Option<u64>, Stopped> {
        loop {
            // Registered before the check, so that no change between the two is missed.
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            {
                let state = self.lock();
                let last = state.last.map(|id| id.index);
                if last > index {
                    return Ok(last);
                }
                if state.stopped {
                    return Err(Stopped);
                }
            }
            changed.await;
        }
    }

    /// Whether the consensus stopped, as the metrics last said. Reads memory only.
    pub(crate) fn stopped(&self) -> bool {
        self.lock().stopped
    }

    /// Records what the metrics say, and wakes the waiting reads if it changed.
    fn update(&self, last: Option<LogId>, stopped: bool) {
        let mut state = self.lock();
        if state.last == last && state.stopped == stopped {
            return;
        }
        state.last = last;
        state.stopped = stopped;
        drop(state);
        self.changed.notify_waiters();
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Tells `applied` what the consensus applied, at each change of its `metrics`, until it
/// stops: it reports an error, or drops the metrics as its task ends (on a panic too).
pub(crate) async fn relay(mut metrics: Metrics, applied: Arc<Applied>) {
    loop {
        let (last, stopped) = {
            let now = metrics.borrow_watched();
            (now.last_applied, now.running_state.is_err())
        };
        applied.update(last, stopped);
        if stopped || metrics.changed().await.is_err() {
            break;
        }
    }
    let last = applied.lock().last;
    applied.update(last, true);
}
