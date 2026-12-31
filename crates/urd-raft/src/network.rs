//! The network of a group of one voter: no peer, so nothing to reach.
//!
//! openraft asks for a connection only to the other members of a group. A group of one
//! never asks; should it, every call answers that the peer is unreachable.

use std::future::Future;

use openraft::error::{RPCError, ReplicationClosed, StreamingError, Unreachable};
use openraft::network::RPCOption;
use openraft::raft::{
    AppendEntriesRequest, AppendResult, SnapshotResponse, VoteRequest, VoteResponse,
};
use openraft::{AnyError, EmptyNode, RaftNetworkFactory, RaftNetworkV2};

use crate::machine::GroupSnapshot;
use crate::snapshot::SnapshotFile;
use crate::types::{GroupTypes, Vote};

/// The network of a group with no peer.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoPeers;

fn unreachable() -> Unreachable<GroupTypes> {
    Unreachable::new(&AnyError::error(
        "a group of one voter has no peer to reach",
    ))
}

impl RaftNetworkFactory<GroupTypes> for NoPeers {
    type Network = Self;

    fn new_client(&mut self, _target: u64, _node: &EmptyNode) -> impl Future<Output = Self> + Send {
        std::future::ready(Self)
    }
}

impl RaftNetworkV2<GroupTypes> for NoPeers {
    type SnapshotData = SnapshotFile;

    fn append_entries(
        &mut self,
        _rpc: AppendEntriesRequest<GroupTypes>,
        _option: RPCOption,
    ) -> impl Future<Output = Result<AppendResult<GroupTypes>, RPCError<GroupTypes>>> + Send {
        std::future::ready(Err(RPCError::Unreachable(unreachable())))
    }

    fn vote(
        &mut self,
        _rpc: VoteRequest<GroupTypes>,
        _option: RPCOption,
    ) -> impl Future<Output = Result<VoteResponse<GroupTypes>, RPCError<GroupTypes>>> + Send {
        std::future::ready(Err(RPCError::Unreachable(unreachable())))
    }

    fn full_snapshot(
        &mut self,
        _vote: Vote,
        _snapshot: GroupSnapshot,
        _cancel: impl Future<Output = ReplicationClosed> + Send + 'static,
        _option: RPCOption,
    ) -> impl Future<Output = Result<SnapshotResponse<GroupTypes>, StreamingError<GroupTypes>>> + Send
    {
        std::future::ready(Err(StreamingError::Unreachable(unreachable())))
    }
}
