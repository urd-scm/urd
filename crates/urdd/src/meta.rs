//! The metadata of the cluster's groups, served by each meta node to the other nodes of
//! the cluster (`urd.meta.v1.Meta`, on the cluster listener, behind the same checks as
//! every call on a link), and read from them by [`RemoteMeta`].
//!
//! # What a node serves
//!
//! A meta node answers for the groups it runs a replica of: a transaction goes to its
//! replica, which forwards it once to the group's leader if it does not lead; a read is
//! linearizable (under the leader's lease, or at a follower once it applied the leader's
//! read index) or stale, at the consistency the call asks; a watch follows a range of keys
//! as the replica applies the group's entries. Every call made before the node's directory
//! is open waits for it (see [`Directory`]), within its time.
//!
//! # Why a crash at any point is safe
//!
//! The service keeps nothing of its own: a transaction is the group's, durable in its log
//! before it is answered, and a crash of the node that took the call before its answer
//! leaves the caller with an unknown outcome, which [`RemoteMeta`] gives back as an error,
//! never as a transaction applied or not. A read keeps nothing. A watch ends with the
//! connection, and its caller reads the range again.

mod convert;
mod remote;
mod service;

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use connectrpc::ConnectError;
use tokio::sync::Notify;
use urd_env::Env;
use urd_raft::MetaNode;

pub use remote::RemoteMeta;
pub use service::Service;
pub(crate) use service::statuses;

/// The package `urd.meta.v1`: the metadata's service and its messages, generated from
/// `proto/urd/meta/v1/meta.proto`. A test generates it again, and fails if it differs:
/// after a change to the definition, run `URD_PROTO_WRITE=1 cargo test -p urdd --test it
/// generated`.
#[allow(
    missing_docs,
    unreachable_pub,
    unused_qualifications,
    non_camel_case_types,
    clippy::all,
    clippy::pedantic,
    reason = "generated code"
)]
pub mod pb {
    include!("generated/meta.rs");
}

/// The name of the service, in the paths of its calls.
pub const SERVICE: &str = "urd.meta.v1.Meta";

/// The node's replica of the cluster's directory, as the calls that need it see it: it
/// opens while the server starts serving (its first opening syncs the disk some thirty
/// times, which would hold back the address the commands wait for), and a call that comes
/// before waits until it is open.
pub struct Directory<E: Env> {
    slot: Mutex<Slot<E>>,
    /// Told at each change of the slot.
    changed: Notify,
}

/// Where the directory is.
#[derive(Clone)]
enum Slot<E: Env> {
    /// It opens.
    Opening,
    /// It is open.
    Open(MetaNode<E>),
    /// It failed to open, for this reason, or the server stops.
    Gone(String),
}

impl<E: Env> Default for Directory<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E: Env> std::fmt::Debug for Directory<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = match self.slot() {
            Slot::Opening => "opening",
            Slot::Open(_) => "open",
            Slot::Gone(_) => "gone",
        };
        f.debug_struct("Directory").field("state", &state).finish()
    }
}

impl<E: Env> Directory<E> {
    /// A directory that opens.
    pub fn new() -> Self {
        Self {
            slot: Mutex::new(Slot::Opening),
            changed: Notify::new(),
        }
    }

    fn slot(&self) -> Slot<E> {
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set(&self, slot: Slot<E>) {
        *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = slot;
        self.changed.notify_waiters();
    }

    /// Says that the directory is open, as `node`: the calls waiting go on.
    pub fn opened(&self, node: MetaNode<E>) {
        self.set(Slot::Open(node));
    }

    /// Says that the directory failed to open, or is closed, for `why`: the calls waiting
    /// fail.
    pub fn gone(&self, why: impl Into<String>) {
        self.set(Slot::Gone(why.into()));
    }

    /// Whether the directory is still opening.
    pub fn opening(&self) -> bool {
        matches!(self.slot(), Slot::Opening)
    }

    /// The directory, if it is open.
    pub fn get(&self) -> Option<MetaNode<E>> {
        match self.slot() {
            Slot::Open(node) => Some(node),
            Slot::Opening | Slot::Gone(_) => None,
        }
    }

    /// The directory, once it is open, waiting for it `within` at most.
    ///
    /// # Errors
    ///
    /// `unavailable` if it did not open in time, failed to open, or is closed.
    pub async fn wait(&self, within: Duration) -> Result<MetaNode<E>, ConnectError> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            // Enabled before the slot is read, so that a change after the reading wakes it.
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            match self.slot() {
                Slot::Open(node) => return Ok(node),
                Slot::Gone(why) => {
                    return Err(ConnectError::unavailable(format!(
                        "this node's directory of the cluster is not open: {why}"
                    )));
                }
                Slot::Opening => {}
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return Err(ConnectError::unavailable(
                    "this node's directory of the cluster is still opening: try again",
                ));
            }
        }
    }
}
