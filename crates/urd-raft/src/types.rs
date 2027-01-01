//! The types of a group: what its log holds, what applying an entry answers, and the
//! runtime the consensus runs on.

use std::fmt;

use urd_meta::{MetaError, Outcome, Txn};

pub use crate::clock::Runtime;
use crate::node::NodeInfo;

openraft::declare_raft_types!(
    /// The types of a group: a transaction in each entry, its outcome as the answer, and
    /// nodes named by their address and roles.
    pub GroupTypes:
        D = Request,
        R = Response,
        Node = NodeInfo,
        AsyncRuntime = Runtime,
);

/// The leader of a term, as entries and votes name it.
pub type LeaderId = openraft::impls::leader_id_adv::LeaderId<u64, u64>;
/// The position of an entry in the log.
pub type LogId = openraft::LogId<LeaderId>;
/// A vote.
pub type Vote = openraft::Vote<LeaderId>;
/// The members of a group.
pub type Membership = openraft::Membership<u64, NodeInfo>;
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
