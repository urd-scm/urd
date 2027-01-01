//! The network of a group: openraft's calls to the other nodes of the membership, over the
//! node's links ([`crate::links`]), each message marked with the group's id.
//!
//! A group with no links, as a server alone, has no peer: openraft asks a network for a
//! connection only to the other members of a group, and a group of one never asks; should
//! it, every call answers that the peer is unreachable.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{Either, select};
use openraft::error::{NetworkError, RPCError, ReplicationClosed, StreamingError, Unreachable};
use openraft::network::RPCOption;
use openraft::raft::{
    AppendEntriesRequest, AppendResult, SnapshotResponse, VoteRequest, VoteResponse,
};
use openraft::{AnyError, RaftNetworkFactory, RaftNetworkV2};
use urd_env::Env;

use crate::links::{GroupId, LinkError, Links};
use crate::machine::GroupSnapshot;
use crate::node::NodeInfo;
use crate::snapshot::SnapshotFile;
use crate::transfer::{self, Sending};
use crate::types::{GroupTypes, Vote};
use crate::wire::{self, Reply, Request};

/// How a group's snapshots are sent: see [`crate::transfer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotSending {
    /// The most bytes of one chunk.
    pub chunk: usize,
    /// The most chunks sent and not answered: `chunk × window` bounds the bytes in flight.
    pub window: usize,
    /// How long the receiver may take to install a whole snapshot, once it has it: the
    /// sender asks it whether it did, until this runs out.
    pub install: Duration,
}

impl Default for SnapshotSending {
    /// Chunks of 256 KiB, four in flight (1 MiB), ten minutes to install.
    fn default() -> Self {
        Self {
            chunk: 256 << 10,
            window: 4,
            install: Duration::from_secs(600),
        }
    }
}

/// The network of a group: openraft's [`RaftNetworkFactory`].
pub struct Peers<E: Env> {
    env: E,
    links: Option<Arc<dyn Links>>,
    group: GroupId,
    sending: SnapshotSending,
}

impl<E: Env> Peers<E> {
    /// The network of the group `group` over `links`, or of a group with no peer.
    pub(crate) fn new(
        env: E,
        links: Option<Arc<dyn Links>>,
        group: GroupId,
        sending: SnapshotSending,
    ) -> Self {
        Self {
            env,
            links,
            group,
            sending,
        }
    }
}

/// A connection of a group to one peer, over the link to its node.
pub struct PeerLink<E: Env> {
    env: E,
    links: Option<Arc<dyn Links>>,
    group: GroupId,
    target: u64,
    addr: String,
    sending: SnapshotSending,
}

impl<E: Env> RaftNetworkFactory<GroupTypes> for Peers<E> {
    type Network = PeerLink<E>;

    fn new_client(&mut self, target: u64, node: &NodeInfo) -> impl Future<Output = Self::Network> {
        std::future::ready(PeerLink {
            env: self.env.clone(),
            links: self.links.clone(),
            group: self.group,
            target,
            addr: node.addr.clone(),
            sending: self.sending,
        })
    }
}

fn unreachable(why: &str) -> Unreachable<GroupTypes> {
    Unreachable::new(&AnyError::error(why))
}

/// openraft's error for a failed call: an unreachable peer waits before the next try, as
/// does one whose replies don't decode, which will not change soon; a timeout is tried
/// again at once, a few times. openraft assumes nothing of what the peer did either way.
fn rpc_error(error: LinkError) -> RPCError<GroupTypes> {
    match error {
        LinkError::Unreachable(why) | LinkError::Refused(why) | LinkError::BadReply(why) => {
            RPCError::Unreachable(unreachable(&why))
        }
        LinkError::Timeout => RPCError::Network(NetworkError::from_string("no reply in time")),
    }
}

fn unexpected(reply: &Reply) -> RPCError<GroupTypes> {
    RPCError::Network(NetworkError::from_string(format!(
        "an unexpected reply: {reply:?}"
    )))
}

impl<E: Env> PeerLink<E> {
    /// Calls the peer with `request`, and decodes its reply.
    async fn call(&self, request: &Request, timeout: Duration) -> Result<Reply, LinkError> {
        let Some(links) = &self.links else {
            return Err(LinkError::Unreachable(
                "a group with no links has no peer to reach".to_owned(),
            ));
        };
        let bytes = wire::encode_request(request);
        let answer = links
            .call(self.target, &self.addr, self.group, bytes, timeout)
            .await?;
        wire::decode_reply(&answer).map_err(|error| LinkError::BadReply(error.to_string()))
    }

    async fn vote_call(
        &self,
        request: Request,
        option: &RPCOption,
    ) -> Result<VoteResponse<GroupTypes>, RPCError<GroupTypes>> {
        match self.call(&request, option.hard_ttl()).await {
            Ok(Reply::Vote(response)) => Ok(response),
            Ok(Reply::Failed(why)) => Err(RPCError::Unreachable(unreachable(&why))),
            Ok(other) => Err(unexpected(&other)),
            Err(error) => Err(rpc_error(error)),
        }
    }
}

impl<E: Env> RaftNetworkV2<GroupTypes> for PeerLink<E> {
    type SnapshotData = SnapshotFile;

    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<GroupTypes>,
        option: RPCOption,
    ) -> Result<AppendResult<GroupTypes>, RPCError<GroupTypes>> {
        match self.call(&Request::Append(rpc), option.hard_ttl()).await {
            Ok(Reply::Append(result)) => Ok(result),
            Ok(Reply::Failed(why)) => Err(RPCError::Unreachable(unreachable(&why))),
            Ok(other) => Err(unexpected(&other)),
            Err(error) => Err(rpc_error(error)),
        }
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<GroupTypes>,
        option: RPCOption,
    ) -> Result<VoteResponse<GroupTypes>, RPCError<GroupTypes>> {
        self.vote_call(Request::Vote(rpc), &option).await
    }

    async fn pre_vote(
        &mut self,
        rpc: VoteRequest<GroupTypes>,
        option: RPCOption,
    ) -> Result<VoteResponse<GroupTypes>, RPCError<GroupTypes>> {
        self.vote_call(Request::PreVote(rpc), &option).await
    }

    /// Sends the snapshot in chunks, resuming from what the peer holds, and answers once
    /// the peer installed it: see [`crate::transfer`].
    async fn full_snapshot(
        &mut self,
        vote: Vote,
        snapshot: GroupSnapshot,
        cancel: impl Future<Output = ReplicationClosed> + Send + 'static,
        option: RPCOption,
    ) -> Result<SnapshotResponse<GroupTypes>, StreamingError<GroupTypes>> {
        let Some(links) = self.links.clone() else {
            return Err(StreamingError::Unreachable(unreachable(
                "a group with no links has no peer to reach",
            )));
        };
        let sending = Sending {
            links,
            group: self.group,
            target: self.target,
            addr: self.addr.clone(),
            settings: self.sending,
            timeout: option.hard_ttl(),
        };
        let send = Box::pin(transfer::send(self.env.clone(), sending, vote, snapshot));
        match select(Box::pin(cancel), send).await {
            Either::Left((closed, _)) => Err(StreamingError::Closed(closed)),
            Either::Right((Ok(vote), _)) => Ok(SnapshotResponse::new(vote)),
            Either::Right((Err(error), _)) => Err(match error {
                LinkError::Timeout => {
                    StreamingError::Network(NetworkError::from_string("no reply in time"))
                }
                LinkError::Unreachable(why)
                | LinkError::Refused(why)
                | LinkError::BadReply(why) => StreamingError::Unreachable(unreachable(&why)),
            }),
        }
    }
}
