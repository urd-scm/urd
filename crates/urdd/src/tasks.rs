//! Tasks kept track of: spawned in a set, so that a stop waits for them, or cuts them and
//! waits for them to end, and none of them runs on after it.
//!
//! A repository has a set for the tasks that hold it, as the lands and the moves of its
//! workspaces told to its watches; the repositories have one for their openings, closings and
//! purges, which a call starts and must not cut half way.

use std::future::Future;
use std::sync::{Mutex, PoisonError};

use tokio::task::JoinSet;
use tokio::time::Instant;

/// A set of tasks, open until [`Tasks::end`].
pub(crate) struct Tasks {
    /// The tasks that run, and those that ended since the last spawn; `None` once the set
    /// is ended.
    set: Mutex<Option<JoinSet<()>>>,
}

impl Tasks {
    /// An empty set, open.
    pub(crate) fn new() -> Self {
        Self {
            set: Mutex::new(Some(JoinSet::new())),
        }
    }

    /// Spawns `task` in the set; `false`, and `task` dropped unrun, once the set is ended.
    pub(crate) fn spawn<F>(&self, task: F) -> bool
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut set = self.set.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(set) = set.as_mut() else {
            return false;
        };
        // Those that ended are let go, so that the set holds only those that run.
        while set.try_join_next().is_some() {}
        set.spawn(task);
        true
    }

    /// Ends the set, so that no task is spawned in it after; then waits for its tasks, until
    /// `until` if given, and past it cuts those left, each at its next wait, and waits for
    /// them to end. A task that panicked has ended.
    pub(crate) async fn end(&self, until: Option<Instant>) {
        let Some(mut set) = self
            .set
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return;
        };
        let all = async { while set.join_next().await.is_some() {} };
        let Some(until) = until else {
            return all.await;
        };
        if tokio::time::timeout_at(until, all).await.is_err() {
            set.abort_all();
            while set.join_next().await.is_some() {}
        }
    }
}
