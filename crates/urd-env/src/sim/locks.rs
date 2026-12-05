//! The file locks of one host: memory of its running process, not of its disk.
//!
//! A table from a file (the node, not the name) to the locks held on it, each with a number
//! that the host never gives again. A crash, a restart and an exit empty it: see
//! [`Locks::release_all`].

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use crate::LockKind;

/// The word for `kind` in a trace line.
pub(crate) fn word(kind: LockKind) -> &'static str {
    match kind {
        LockKind::Shared => "shared",
        LockKind::Exclusive => "exclusive",
    }
}

/// A lock held: how, and through which path, for the trace.
pub(crate) struct Holder {
    pub(crate) kind: LockKind,
    pub(crate) path: Arc<Path>,
}

/// The locks held on a host.
#[derive(Default)]
pub(crate) struct Locks {
    /// The holders of each locked file, by node, then by the number of their lock.
    held: BTreeMap<u64, BTreeMap<u64, Holder>>,
    /// The number of the next lock.
    next: u64,
}

impl Locks {
    /// Takes the lock of the file `node` as `kind`, and returns its number; `None` if a
    /// holder excludes it.
    pub(crate) fn try_take(&mut self, node: u64, kind: LockKind, path: &Arc<Path>) -> Option<u64> {
        let holders = self.held.entry(node).or_default();
        let excluded = holders
            .values()
            .any(|holder| kind == LockKind::Exclusive || holder.kind == LockKind::Exclusive);
        if excluded {
            return None;
        }
        let number = self.next;
        self.next += 1;
        let path = path.clone();
        holders.insert(number, Holder { kind, path });
        Some(number)
    }

    /// Releases the lock `number` of the file `node`, and returns it; `None` if it is not
    /// held.
    pub(crate) fn release(&mut self, node: u64, number: u64) -> Option<Holder> {
        let holders = self.held.get_mut(&node)?;
        let holder = holders.remove(&number);
        if holders.is_empty() {
            self.held.remove(&node);
        }
        holder
    }

    /// Releases every lock, as the process that held them is gone, and returns them in the
    /// order they were taken.
    pub(crate) fn release_all(&mut self) -> Vec<(u64, Holder)> {
        let mut all: Vec<(u64, Holder)> = std::mem::take(&mut self.held)
            .into_values()
            .flatten()
            .collect();
        all.sort_by_key(|&(number, _)| number);
        all
    }
}
