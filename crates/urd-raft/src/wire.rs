//! The bytes of the messages between the nodes of a group, as a link carries them (see
//! [`crate::links`]): a request, and its reply.
//!
//! The encodings of log ids, votes, entries, memberships and transactions are those of the
//! log (see the module `codec`):
//!
//! ```text
//! request := 1 ‖ append       the consensus: entries to append, or a heartbeat
//!          | 2 ‖ vote-req     a vote asked
//!          | 3 ‖ vote-req     a vote asked before an election (pre-vote)
//!          | 4 ‖ chunk        a piece of a snapshot
//!          | 5                the index a linearizable read must wait for, asked of the leader
//!          | 6 ‖ txn          a write, forwarded to the leader
//! append  := vote ‖ optional log id (prev) ‖ optional log id (commit) ‖ entries (u32) ‖ { entry (bytes) }
//! vote-req:= vote ‖ optional log id (last) ‖ optional vote (transfer from)
//! chunk   := vote ‖ id (32) ‖ total (u64) ‖ bound (u32) ‖ offset (u64) ‖ data (bytes)
//!
//! reply   := 1 ‖ 0 ‖ optional log id      appended, up to the log id
//!          | 1 ‖ 1 ‖ log id ‖ hint        a conflict at the log id; hint := log ids (u32) ‖ { log id }
//!          | 1 ‖ 2 ‖ vote                 a higher vote
//!          | 2 ‖ vote ‖ granted (1) ‖ optional log id (last)
//!          | 3 ‖ have (u64)               the bytes of the snapshot held, from its start
//!          | 4 ‖ vote                     the snapshot installed
//!          | 5 ‖ leader (u64) ‖ log id    the read's index
//!          | 6 ‖ outcome                  the write's answer: 0 ‖ revision (u64) | 1 ‖ failed (u32) ‖ { u32 }
//!          | 7 ‖ optional leader          not the leader; the leader this node knows, if any
//!          | 8 ‖ why (bytes)              the group could not handle it
//! ```
//!
//! A snapshot's id is the hash its file ends with (see the module `snapshot`): two
//! snapshots with the same id are the same bytes.

use std::io;

use openraft::raft::{
    AppendEntriesRequest, AppendError, AppendResult, ConflictHint, VoteRequest, VoteResponse,
};
use urd_meta::{Outcome, Txn};

use crate::codec::{self, Reader};
use crate::types::{GroupTypes, LogId, Vote};

/// A piece of a snapshot, as the leader sends it to a node behind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Chunk {
    /// The leader's vote.
    pub(crate) vote: Vote,
    /// The snapshot's id: the hash its file ends with.
    pub(crate) id: [u8; 32],
    /// The length of the whole file.
    pub(crate) total: u64,
    /// The most bytes the sender puts in one chunk: what a receiver that restarted cuts off
    /// the end of its file (see [`crate::transfer`]).
    pub(crate) bound: u32,
    /// Where `data` starts in the file.
    pub(crate) offset: u64,
    /// The bytes; none to ask what the receiver holds.
    pub(crate) data: Vec<u8>,
}

/// A request of one node of a group to another.
#[derive(Debug)]
pub(crate) enum Request {
    Append(AppendEntriesRequest<GroupTypes>),
    Vote(VoteRequest<GroupTypes>),
    PreVote(VoteRequest<GroupTypes>),
    Chunk(Chunk),
    ReadIndex,
    Write(Txn),
}

/// The reply to a [`Request`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reply {
    Append(AppendResult<GroupTypes>),
    Vote(VoteResponse<GroupTypes>),
    /// The bytes of the snapshot the receiver holds, from the start of its file.
    Have(u64),
    /// The snapshot is installed; the receiver's vote.
    Installed(Vote),
    /// What a linearizable read waits for: the leader, and the log id it must have applied.
    ReadIndex {
        leader: u64,
        read: LogId,
    },
    /// The outcome of a forwarded write, applied on the leader.
    Written(Outcome),
    /// This node does not lead the group; the leader it knows.
    NotLeader(Option<u64>),
    /// The group could not handle the request.
    Failed(String),
}

fn put_vote(out: &mut Vec<u8>, vote: &Vote) {
    out.extend_from_slice(&codec::encode_vote(vote));
}

fn vote(reader: &mut Reader<'_>) -> io::Result<Vote> {
    let mut bytes = Vec::with_capacity(17);
    for _ in 0..17 {
        bytes.push(reader.u8()?);
    }
    codec::decode_vote(&bytes)
}

fn put_vote_request(out: &mut Vec<u8>, request: &VoteRequest<GroupTypes>) {
    put_vote(out, &request.vote);
    codec::put_optional_log_id(out, request.last_log_id.as_ref());
    match &request.leadership_transfer_from {
        None => out.push(0),
        Some(from) => {
            out.push(1);
            put_vote(out, from);
        }
    }
}

fn vote_request(reader: &mut Reader<'_>) -> io::Result<VoteRequest<GroupTypes>> {
    let mut request = VoteRequest::new(vote(reader)?, codec::optional_log_id(reader)?);
    request.leadership_transfer_from = match reader.u8()? {
        0 => None,
        1 => Some(vote(reader)?),
        _ => return Err(codec::corrupt("a vote request")),
    };
    Ok(request)
}

fn put_append(out: &mut Vec<u8>, request: &AppendEntriesRequest<GroupTypes>) {
    put_vote(out, &request.vote);
    codec::put_optional_log_id(out, request.prev_log_id.as_ref());
    codec::put_optional_log_id(out, request.leader_commit.as_ref());
    codec::put_count(out, request.entries.len());
    for entry in &request.entries {
        codec::put_bytes(out, &codec::encode_entry(entry));
    }
}

fn append(reader: &mut Reader<'_>) -> io::Result<AppendEntriesRequest<GroupTypes>> {
    let vote = vote(reader)?;
    let prev_log_id = codec::optional_log_id(reader)?;
    let leader_commit = codec::optional_log_id(reader)?;
    let count = reader.u32()?;
    let mut entries = Vec::with_capacity(count.min(4096) as usize);
    for _ in 0..count {
        entries.push(codec::decode_entry(&reader.bytes()?)?);
    }
    Ok(AppendEntriesRequest {
        vote,
        prev_log_id,
        entries,
        leader_commit,
    })
}

/// The bytes of `request`.
/// The tag of a chunk of a snapshot: the first byte of its request.
pub(crate) const CHUNK_TAG: u8 = 4;

pub(crate) fn encode_request(request: &Request) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    match request {
        Request::Append(append) => {
            out.push(1);
            put_append(&mut out, append);
        }
        Request::Vote(request) => {
            out.push(2);
            put_vote_request(&mut out, request);
        }
        Request::PreVote(request) => {
            out.push(3);
            put_vote_request(&mut out, request);
        }
        Request::Chunk(chunk) => {
            out.push(CHUNK_TAG);
            put_vote(&mut out, &chunk.vote);
            out.extend_from_slice(&chunk.id);
            out.extend_from_slice(&chunk.total.to_le_bytes());
            out.extend_from_slice(&chunk.bound.to_le_bytes());
            out.extend_from_slice(&chunk.offset.to_le_bytes());
            codec::put_bytes(&mut out, &chunk.data);
        }
        Request::ReadIndex => out.push(5),
        Request::Write(txn) => {
            out.push(6);
            codec::put_txn(&mut out, txn);
        }
    }
    out
}

/// The request in `bytes`.
///
/// # Errors
///
/// If they are not a request of this layout.
pub(crate) fn decode_request(bytes: &[u8]) -> io::Result<Request> {
    let mut reader = Reader::new(bytes);
    let request = match reader.u8()? {
        1 => Request::Append(append(&mut reader)?),
        2 => Request::Vote(vote_request(&mut reader)?),
        3 => Request::PreVote(vote_request(&mut reader)?),
        CHUNK_TAG => Request::Chunk(chunk(&mut reader)?),
        5 => Request::ReadIndex,
        6 => Request::Write(codec::txn(&mut reader)?),
        _ => return Err(codec::corrupt("the kind of a request")),
    };
    reader.end()?;
    Ok(request)
}

fn chunk(reader: &mut Reader<'_>) -> io::Result<Chunk> {
    let vote = vote(reader)?;
    let mut id = [0; 32];
    for byte in &mut id {
        *byte = reader.u8()?;
    }
    Ok(Chunk {
        vote,
        id,
        total: reader.u64()?,
        bound: reader.u32()?,
        offset: reader.u64()?,
        data: reader.bytes()?,
    })
}

fn put_append_result(out: &mut Vec<u8>, result: &AppendResult<GroupTypes>) {
    match result {
        Ok(matched) => {
            out.push(0);
            codec::put_optional_log_id(out, matched.as_ref());
        }
        Err(AppendError::Conflict { log_id, hint }) => {
            out.push(1);
            codec::put_log_id(out, log_id);
            let ids = hint.as_ref().map_or(&[][..], |hint| &hint.log_ids[..]);
            codec::put_count(out, ids.len());
            for id in ids {
                codec::put_log_id(out, id);
            }
        }
        Err(AppendError::HigherVote(higher)) => {
            out.push(2);
            put_vote(out, higher);
        }
    }
}

fn append_result(reader: &mut Reader<'_>) -> io::Result<AppendResult<GroupTypes>> {
    match reader.u8()? {
        0 => Ok(Ok(codec::optional_log_id(reader)?)),
        1 => {
            let log_id = codec::log_id(reader)?;
            let mut ids = Vec::new();
            for _ in 0..reader.u32()? {
                ids.push(codec::log_id(reader)?);
            }
            let hint = (!ids.is_empty()).then(|| ConflictHint::new(ids));
            Ok(Err(AppendError::Conflict { log_id, hint }))
        }
        2 => Ok(Err(AppendError::HigherVote(vote(reader)?))),
        _ => Err(codec::corrupt("an answer to an append")),
    }
}

fn put_outcome(out: &mut Vec<u8>, outcome: &Outcome) {
    match outcome {
        Outcome::Committed { revision } => {
            out.push(0);
            out.extend_from_slice(&revision.to_le_bytes());
        }
        Outcome::Conflict { failed } => {
            out.push(1);
            codec::put_count(out, failed.len());
            for position in failed {
                let position = u32::try_from(*position).unwrap_or(u32::MAX);
                out.extend_from_slice(&position.to_le_bytes());
            }
        }
    }
}

fn outcome(reader: &mut Reader<'_>) -> io::Result<Outcome> {
    match reader.u8()? {
        0 => Ok(Outcome::Committed {
            revision: reader.u64()?,
        }),
        1 => {
            let mut failed = Vec::new();
            for _ in 0..reader.u32()? {
                failed.push(reader.u32()? as usize);
            }
            Ok(Outcome::Conflict { failed })
        }
        _ => Err(codec::corrupt("an outcome")),
    }
}

/// The bytes of `reply`.
pub(crate) fn encode_reply(reply: &Reply) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    match reply {
        Reply::Append(result) => {
            out.push(1);
            put_append_result(&mut out, result);
        }
        Reply::Vote(response) => {
            out.push(2);
            put_vote(&mut out, &response.vote);
            out.push(u8::from(response.vote_granted));
            codec::put_optional_log_id(&mut out, response.last_log_id.as_ref());
        }
        Reply::Have(have) => {
            out.push(3);
            out.extend_from_slice(&have.to_le_bytes());
        }
        Reply::Installed(vote) => {
            out.push(4);
            put_vote(&mut out, vote);
        }
        Reply::ReadIndex { leader, read } => {
            out.push(5);
            out.extend_from_slice(&leader.to_le_bytes());
            codec::put_log_id(&mut out, read);
        }
        Reply::Written(outcome) => {
            out.push(6);
            put_outcome(&mut out, outcome);
        }
        Reply::NotLeader(leader) => {
            out.push(7);
            put_optional_u64(&mut out, *leader);
        }
        Reply::Failed(why) => {
            out.push(8);
            codec::put_bytes(&mut out, why.as_bytes());
        }
    }
    out
}

fn put_optional_u64(out: &mut Vec<u8>, value: Option<u64>) {
    match value {
        None => out.push(0),
        Some(value) => {
            out.push(1);
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
}

fn optional_u64(reader: &mut Reader<'_>) -> io::Result<Option<u64>> {
    match reader.u8()? {
        0 => Ok(None),
        1 => Ok(Some(reader.u64()?)),
        _ => Err(codec::corrupt("an optional number")),
    }
}

/// The reply in `bytes`.
///
/// # Errors
///
/// If they are not a reply of this layout.
pub(crate) fn decode_reply(bytes: &[u8]) -> io::Result<Reply> {
    let mut reader = Reader::new(bytes);
    let reply = match reader.u8()? {
        1 => Reply::Append(append_result(&mut reader)?),
        2 => {
            let vote = vote(&mut reader)?;
            let granted = reader.u8()? == 1;
            let last = codec::optional_log_id(&mut reader)?;
            Reply::Vote(VoteResponse::new(vote, last, granted))
        }
        3 => Reply::Have(reader.u64()?),
        4 => Reply::Installed(vote(&mut reader)?),
        5 => Reply::ReadIndex {
            leader: reader.u64()?,
            read: codec::log_id(&mut reader)?,
        },
        6 => Reply::Written(outcome(&mut reader)?),
        7 => Reply::NotLeader(optional_u64(&mut reader)?),
        8 => Reply::Failed(
            String::from_utf8(reader.bytes()?).map_err(|_| codec::corrupt("a reason"))?,
        ),
        _ => return Err(codec::corrupt("the kind of a reply")),
    };
    reader.end()?;
    Ok(reply)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests may panic")]

    use std::collections::BTreeMap;

    use openraft::EntryPayload;
    use urd_meta::{Cond, Write};

    use super::*;
    use crate::node::{NodeInfo, Roles};
    use crate::types::{Entry, LeaderId, Membership, Request as Payload};

    fn id(term: u64, node_id: u64, index: u64) -> LogId {
        LogId::new(LeaderId { term, node_id }, index)
    }

    fn requests() -> Vec<Request> {
        let txn = Txn::new(
            vec![Cond::VersionEq(b"k".to_vec(), 3)],
            vec![Write::Put(b"k".to_vec(), b"v".to_vec())],
        );
        let membership = Membership::new(
            vec![[1, 2].into()],
            BTreeMap::from([
                (1, NodeInfo::new("a:1", Roles::META)),
                (2, NodeInfo::new("b:1", Roles::ALL)),
            ]),
        )
        .unwrap();
        let entries = vec![
            Entry {
                log_id: id(2, 1, 5),
                payload: EntryPayload::Normal(Payload(txn.clone())),
            },
            Entry {
                log_id: id(2, 1, 6),
                payload: EntryPayload::Membership(membership),
            },
        ];
        let mut transfer = VoteRequest::new(Vote::new(4, 2), Some(id(3, 1, 9)));
        transfer.leadership_transfer_from = Some(Vote::new_committed(3, 1));
        vec![
            Request::Append(AppendEntriesRequest {
                vote: Vote::new_committed(2, 1),
                prev_log_id: Some(id(1, 1, 4)),
                entries,
                leader_commit: None,
            }),
            Request::Vote(transfer),
            Request::PreVote(VoteRequest::new(Vote::new(5, 3), None)),
            Request::Chunk(Chunk {
                vote: Vote::new_committed(2, 1),
                id: [9; 32],
                total: 1000,
                bound: 256,
                offset: 512,
                data: vec![1, 2, 3],
            }),
            Request::ReadIndex,
            Request::Write(txn),
        ]
    }

    #[test]
    fn every_request_and_reply_reads_back_as_written() {
        for request in requests() {
            let back = decode_request(&encode_request(&request)).unwrap();
            assert_eq!(format!("{back:?}"), format!("{request:?}"));
        }
        let replies = [
            Reply::Append(Ok(Some(id(2, 1, 6)))),
            Reply::Append(Ok(None)),
            Reply::Append(Err(AppendError::Conflict {
                log_id: id(1, 1, 4),
                hint: Some(ConflictHint::new(vec![id(1, 1, 2), id(1, 1, 3)])),
            })),
            Reply::Append(Err(AppendError::Conflict {
                log_id: id(1, 1, 4),
                hint: None,
            })),
            Reply::Append(Err(AppendError::HigherVote(Vote::new(9, 2)))),
            Reply::Vote(VoteResponse::new(Vote::new(3, 2), Some(id(2, 2, 8)), true)),
            Reply::Have(4096),
            Reply::Installed(Vote::new_committed(2, 1)),
            Reply::ReadIndex {
                leader: 3,
                read: id(4, 3, 77),
            },
            Reply::Written(Outcome::Committed { revision: 12 }),
            Reply::Written(Outcome::Conflict { failed: vec![0, 2] }),
            Reply::NotLeader(Some(2)),
            Reply::NotLeader(None),
            Reply::Failed("stopped".to_owned()),
        ];
        for reply in replies {
            assert_eq!(decode_reply(&encode_reply(&reply)).unwrap(), reply);
        }
        assert!(decode_request(&[9]).is_err());
        assert!(decode_reply(&encode_reply(&Reply::Have(1))[..4]).is_err());
    }
}
