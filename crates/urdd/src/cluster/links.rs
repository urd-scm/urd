//! The links of a meta node's groups, over the links of the cluster: each message of a
//! group's consensus is a call `Message` of the cluster's service, on the one connection
//! of HTTP/2 this node keeps to each other node, over TLS both ways with the nodes'
//! certificates. The node at the other end is the one the certificate names, with its
//! roles: a node serves the messages of the groups only to a node with the role `meta`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use connectrpc::client::{CallOptions, SharedHttp2Connection};
use connectrpc::{ConnectError, ErrorCode};
use urd_ca::{NodeId, Role};
use urd_env::Env;
use urd_raft::links::Reply;
use urd_raft::{GroupId, Inbound, LinkError, Links, Roles};

use super::{Node, pb};

/// What a call's time is given past its own, for the answer to travel back: a reply that
/// comes within it is taken.
const SLACK: Duration = Duration::from_millis(50);

/// The start of the message of a reply that came back and does not decode, as the client
/// of Connect says it.
const UNDECODED: &str = "failed to decode response";

/// The links of the groups of the node `node`.
///
/// # What a failure says
///
/// A caller takes a failure as [`LinkError::Unreachable`] or [`LinkError::Refused`] as a
/// message that no group saw, and a write so failed as never made: the links say so only
/// when the message never reached the other node's groups. No link could be opened for it
/// (the node is down, refused the connection, or its certificate is refused): unreachable.
/// The node refused the call before any group saw it (the caller has no role `meta`, its
/// certificate is revoked, the node runs no groups yet): refused. A reply that came back
/// and does not decode is [`LinkError::BadReply`]: the message was handled. Anything else
/// after the call was sent (the connection broke, no reply in time, the node failed) is
/// [`LinkError::Timeout`]: the message may have been handled.
pub struct RaftLinks<E: Env> {
    node: Arc<Node<E>>,
    /// The client of each other node, at the address it was opened for.
    peers: Mutex<BTreeMap<u64, (String, pb::ClusterClient<SharedHttp2Connection>)>>,
}

impl<E: Env> std::fmt::Debug for RaftLinks<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RaftLinks")
            .field("node", &self.node.id())
            .finish_non_exhaustive()
    }
}

impl<E: Env> RaftLinks<E> {
    /// The links of the groups of `node`.
    pub fn new(node: Arc<Node<E>>) -> Self {
        Self {
            node,
            peers: Mutex::new(BTreeMap::new()),
        }
    }

    /// The client of the node `to` at `addr`: the one open, unless it was opened for
    /// another address.
    fn client(
        &self,
        to: u64,
        addr: &str,
    ) -> Result<pb::ClusterClient<SharedHttp2Connection>, LinkError> {
        let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, client)) = peers.get(&to)
            && at == addr
        {
            return Ok(client.clone());
        }
        if addr.is_empty() {
            return Err(LinkError::Unreachable(format!(
                "node {to:016x} has no address"
            )));
        }
        let expect = NodeId::new(to)
            .ok_or_else(|| LinkError::Unreachable("node 0 is no node".to_owned()))?;
        let client = self
            .node
            .client(addr, Some(expect))
            .map_err(|error| LinkError::Unreachable(error.to_string()))?;
        peers.insert(to, (addr.to_owned(), client.clone()));
        Ok(client)
    }
}

impl<E: Env> Links for RaftLinks<E> {
    fn call(
        &self,
        to: u64,
        addr: &str,
        group: GroupId,
        request: Vec<u8>,
        timeout: Duration,
    ) -> Reply {
        let client = self.client(to, addr);
        Box::pin(async move {
            let client = client?;
            let message = pb::MessageRequest {
                group,
                message: request,
                ..Default::default()
            };
            let options = CallOptions::default().with_timeout(timeout);
            let call = client.message_with_options(message, options);
            match tokio::time::timeout(timeout + SLACK, call).await {
                Ok(Ok(answer)) => Ok(answer.into_owned().reply),
                Ok(Err(error)) => Err(classify(&error)),
                Err(_) => Err(LinkError::Timeout),
            }
        })
    }

    fn serve(&self, inbound: Arc<dyn Inbound>) {
        self.node.serve_groups(inbound);
    }
}

/// What the failure `error` of a call says of its message: see the
/// [module documentation](self#what-a-failure-says).
pub(crate) fn classify(error: &ConnectError) -> LinkError {
    let message = error
        .message
        .clone()
        .unwrap_or_else(|| error.code.as_str().to_owned());
    if super::never_sent(error) {
        return LinkError::Unreachable(message);
    }
    match error.code {
        ErrorCode::PermissionDenied
        | ErrorCode::FailedPrecondition
        | ErrorCode::Unauthenticated
        | ErrorCode::Unimplemented => LinkError::Refused(message),
        ErrorCode::Internal if message.starts_with(UNDECODED) => LinkError::BadReply(message),
        _ => LinkError::Timeout,
    }
}

/// The roles of the groups that a certificate's `roles` give.
pub fn raft_roles(roles: urd_ca::Roles) -> Roles {
    roles
        .iter()
        .map(|role| match role {
            Role::Api => Roles::API,
            Role::Store => Roles::STORE,
            Role::Meta => Roles::META,
            Role::Cache => Roles::CACHE,
            Role::Derive => Roles::DERIVE,
        })
        .fold(Roles::NONE, Roles::with)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use super::*;

    #[test]
    fn a_failure_says_whether_the_message_reached_the_groups() {
        let cases = [
            (
                super::super::node::not_sent(&urd_ca::LinkError::TimedOut),
                "unreachable",
            ),
            (ConnectError::permission_denied("no meta"), "refused"),
            (ConnectError::failed_precondition("no groups"), "refused"),
            (
                ConnectError::internal("failed to decode response: a truncated message"),
                "bad reply",
            ),
            (ConnectError::internal("the node failed"), "timeout"),
            (
                ConnectError::unavailable("h2 send failed: reset"),
                "timeout",
            ),
            (ConnectError::deadline_exceeded("too long"), "timeout"),
        ];
        for (error, said) in cases {
            let kind = match classify(&error) {
                LinkError::Unreachable(_) => "unreachable",
                LinkError::Refused(_) => "refused",
                LinkError::BadReply(_) => "bad reply",
                LinkError::Timeout => "timeout",
            };
            assert_eq!(kind, said, "{error}");
        }
    }

    #[test]
    fn the_roles_of_a_certificate_are_those_of_the_groups() {
        let all = urd_ca::Roles::all();
        assert_eq!(raft_roles(all), Roles::ALL);
        let meta: urd_ca::Roles = "meta".parse().unwrap();
        assert_eq!(raft_roles(meta), Roles::META);
    }
}
