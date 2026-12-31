//! The types of a group: what its log holds, what applying an entry answers, and the
//! runtime the consensus runs on.

use std::fmt;

use openraft::rt::deterministic_rng::DeterministicRng;
use urd_meta::{MetaError, Outcome, Txn};

/// Tokio's runtime as openraft wraps it: tasks, timers and channels of tokio, which the
/// environment of `urd-env` uses as they are and its simulation drives. Named through the
/// re-export of `openraft` itself, so that the runtime comes with the one dependency.
#[allow(
    deprecated,
    reason = "the re-export saves a second dependency on the same crate"
)]
type Tokio = openraft::impls::TokioRuntime;

/// The runtime of a group: tokio's, with the randomness of the consensus (its election
/// timeouts) drawn from a seed that the environment gives (see [`crate::RaftMeta`]). In the
/// simulation, the same seed runs the group the same way.
pub type Runtime = DeterministicRng<Tokio>;

openraft::declare_raft_types!(
    /// The types of a group: a transaction in each entry, its outcome as the answer, and
    /// nodes that need no address while a group is one server.
    pub GroupTypes:
        D = Request,
        R = Response,
        Node = openraft::EmptyNode,
        AsyncRuntime = Runtime,
);

/// The leader of a term, as entries and votes name it.
pub type LeaderId = openraft::impls::leader_id_adv::LeaderId<u64, u64>;
/// The position of an entry in the log.
pub type LogId = openraft::LogId<LeaderId>;
/// A vote.
pub type Vote = openraft::Vote<LeaderId>;
/// The members of a group.
pub type Membership = openraft::Membership<u64, openraft::EmptyNode>;
/// A membership and the entry that brought it.
pub type StoredMembership = openraft::StoredMembership<LeaderId, Membership>;
/// An entry of the log.
pub type Entry = openraft::Entry<LeaderId, openraft::EntryPayload<Request, Membership>>;
/// What a snapshot holds of the log.
pub type SnapshotMeta = openraft::SnapshotMeta<LeaderId, Membership>;

/// The transaction of an entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request(pub Txn);

impl fmt::Display for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "a transaction of {} conditions and {} writes",
            self.0.conditions.len(),
            self.0.writes.len()
        )
    }
}

/// What applying an entry's transaction answered: what
/// [`MetaBackend::txn`](urd_meta::MetaBackend::txn) answers, an invalid transaction
/// included.
#[derive(Clone, Debug)]
pub struct Response(pub Result<Outcome, MetaError>);
