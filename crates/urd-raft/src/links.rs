//! The links between the nodes of a cluster: how the messages of every group reach the
//! other nodes of its membership ([`Links`]), and how a node serves those that reach it
//! ([`Inbound`]).
//!
//! # One link per pair of nodes
//!
//! A node keeps **one link to each other node**, whatever the number of groups they share,
//! and every group's messages go over it, each marked with its group's id ([`GroupId`]).
//! Never a connection per group: a cluster holds one group per repository, and thousands of
//! repositories would make thousands of connections per pair.
//!
//! A message is a call: a request, then its reply. Calls on one link are independent: a
//! link may carry many at once, and their replies may come back in any order.
//!
//! # Who is at the other end
//!
//! The link itself tells who sent a message ([`Peer`]): the node's id and roles, as the
//! link proved them (over the real links, from the peer's certificate). A node serves
//! messages of the consensus only to nodes with the `meta` role. Nothing in a message's
//! bytes can claim another identity.
//!
//! # The bytes
//!
//! A request and its reply are bytes (see the crate's module `wire`): a link carries them
//! without reading them. An implementation keeps what it needs to tell calls apart on its
//! link (a number per call, for one): it is not part of this interface.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;

use crate::node::Roles;

/// The id of a group in a cluster: the directory's is 0, each repository's group has its
/// own (see the crate's module `directory`).
pub type GroupId = u64;

/// The node at the other end of a link, as the link proves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    /// Its node id.
    pub id: u64,
    /// Its roles.
    pub roles: Roles,
}

/// Why a call over a link failed.
///
/// [`Self::Unreachable`] and [`Self::Refused`] say that **nothing was handled**: a caller
/// takes a write so failed as never made, and tries it again. A [`Links`] implementation
/// returns them only when the request never reached the peer's group; a call that may have
/// reached it, whatever became of its reply, fails as [`Self::Timeout`] or
/// [`Self::BadReply`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// The peer could not be reached (down, refused the connection, cut off): the request
    /// never reached it, and nothing was handled there.
    Unreachable(String),
    /// No reply came in time: the request may or may not have been handled.
    Timeout,
    /// The peer refused the request before handling it: it serves no such group, or not to
    /// this node. Nothing was handled there.
    Refused(String),
    /// A reply came and does not decode (a peer of another version, or damage): the
    /// request was handled, and may have been applied.
    BadReply(String),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable(why) => write!(f, "the peer could not be reached: {why}"),
            Self::Timeout => f.write_str("no reply in time"),
            Self::Refused(why) => write!(f, "the peer refused: {why}"),
            Self::BadReply(why) => write!(f, "the peer's reply does not decode: {why}"),
        }
    }
}

impl std::error::Error for LinkError {}

/// The reply to a call, to come.
pub type Reply = BoxFuture<'static, Result<Vec<u8>, LinkError>>;

/// The links of one node to the others: see the [module documentation](self).
pub trait Links: Send + Sync + 'static {
    /// Calls the node `to`, which its membership says is at `addr`, with `request`, a
    /// message of the group `group`, over the one link between this node and it; answers
    /// the reply, or fails once `timeout` has passed without one.
    fn call(
        &self,
        to: u64,
        addr: &str,
        group: GroupId,
        request: Vec<u8>,
        timeout: Duration,
    ) -> Reply;

    /// Serves the calls that reach this node with `inbound`, from now on, in place of what
    /// served them before.
    fn serve(&self, inbound: Arc<dyn Inbound>);
}

/// What serves the calls that reach a node: its groups.
pub trait Inbound: Send + Sync + 'static {
    /// Handles `request`, a message of the group `group` from `from`, and answers the reply
    /// to send back.
    fn handle(&self, from: Peer, group: GroupId, request: Vec<u8>) -> Reply;
}

/// The links of a node alone, as a server alone is: it reaches no other node, and none
/// reaches it.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoLinks;

impl Links for NoLinks {
    fn call(
        &self,
        to: u64,
        _addr: &str,
        _group: GroupId,
        _request: Vec<u8>,
        _timeout: Duration,
    ) -> Reply {
        Box::pin(std::future::ready(Err(LinkError::Unreachable(format!(
            "node {to}: this node is alone"
        )))))
    }

    fn serve(&self, _inbound: Arc<dyn Inbound>) {}
}
