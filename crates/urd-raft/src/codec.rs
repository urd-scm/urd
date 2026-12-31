//! The bytes of what a group stores: entries, votes, log ids, memberships and transactions.
//!
//! Integers are little-endian; a byte string is its length (`u32`) then its bytes; an
//! optional value is a byte, `0` for none or `1`, then the value:
//!
//! ```text
//! log id     := term (u64) ‖ node (u64) ‖ index (u64)
//! vote       := term (u64) ‖ node (u64) ‖ committed (1)
//! membership := configs (u32) ‖ { voters (u32) ‖ { node (u64) } } ‖ nodes (u32) ‖ { node (u64) }
//! stored     := optional log id ‖ membership
//! entry      := log id ‖ kind (1) ‖ payload
//!               kind 0: blank, no payload; 1: a transaction; 2: a membership
//! txn        := conditions (u32) ‖ { cond } ‖ writes (u32) ‖ { write }
//! cond       := 0 ‖ key                 the key is absent
//!             | 1 ‖ key ‖ version (u64)  the key has this version
//! write      := 0 ‖ key ‖ value | 1 ‖ key | 2 ‖ prefix ‖ value     put, delete, append
//! ```

use std::collections::BTreeSet;
use std::io;

use openraft::EntryPayload;
use urd_meta::{Cond, Txn, Write};

use crate::types::{Entry, LeaderId, LogId, Membership, Request, StoredMembership, Vote};

/// What reads the bytes, in order.
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    fn take(&mut self, len: usize) -> io::Result<&'a [u8]> {
        if self.bytes.len() < len {
            return Err(corrupt("the bytes end too soon"));
        }
        let (taken, rest) = self.bytes.split_at(len);
        self.bytes = rest;
        Ok(taken)
    }

    pub(crate) fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u32(&mut self) -> io::Result<u32> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes(
            bytes.try_into().map_err(|_| corrupt("u32"))?,
        ))
    }

    pub(crate) fn u64(&mut self) -> io::Result<u64> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes(
            bytes.try_into().map_err(|_| corrupt("u64"))?,
        ))
    }

    pub(crate) fn bytes(&mut self) -> io::Result<Vec<u8>> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }

    /// The bytes not read yet.
    pub(crate) fn remaining(&self) -> usize {
        self.bytes.len()
    }

    /// Fails unless every byte was read.
    pub(crate) fn end(&self) -> io::Result<()> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(corrupt("bytes left over"))
        }
    }
}

pub(crate) fn corrupt(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("corrupt: {what}"))
}

pub(crate) fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    // Keys and values are bounded far below 4 GiB by the limits of a transaction.
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bytes);
}

fn put_count(out: &mut Vec<u8>, count: usize) {
    out.extend_from_slice(&u32::try_from(count).unwrap_or(u32::MAX).to_le_bytes());
}

pub(crate) fn put_log_id(out: &mut Vec<u8>, id: &LogId) {
    out.extend_from_slice(&id.leader_id.term.to_le_bytes());
    out.extend_from_slice(&id.leader_id.node_id.to_le_bytes());
    out.extend_from_slice(&id.index.to_le_bytes());
}

pub(crate) fn log_id(reader: &mut Reader<'_>) -> io::Result<LogId> {
    let term = reader.u64()?;
    let node_id = reader.u64()?;
    let index = reader.u64()?;
    Ok(LogId::new(LeaderId { term, node_id }, index))
}

pub(crate) fn put_optional_log_id(out: &mut Vec<u8>, id: Option<&LogId>) {
    match id {
        None => out.push(0),
        Some(id) => {
            out.push(1);
            put_log_id(out, id);
        }
    }
}

pub(crate) fn optional_log_id(reader: &mut Reader<'_>) -> io::Result<Option<LogId>> {
    match reader.u8()? {
        0 => Ok(None),
        1 => log_id(reader).map(Some),
        _ => Err(corrupt("an optional log id")),
    }
}

/// The bytes of one log id, alone.
pub(crate) fn encode_log_id(id: &LogId) -> Vec<u8> {
    let mut out = Vec::with_capacity(24);
    put_log_id(&mut out, id);
    out
}

pub(crate) fn decode_log_id(bytes: &[u8]) -> io::Result<LogId> {
    let mut reader = Reader::new(bytes);
    let id = log_id(&mut reader)?;
    reader.end()?;
    Ok(id)
}

pub(crate) fn encode_vote(vote: &Vote) -> Vec<u8> {
    let mut out = Vec::with_capacity(17);
    out.extend_from_slice(&vote.leader_id.term.to_le_bytes());
    out.extend_from_slice(&vote.leader_id.node_id.to_le_bytes());
    out.push(u8::from(vote.committed));
    out
}

pub(crate) fn decode_vote(bytes: &[u8]) -> io::Result<Vote> {
    let mut reader = Reader::new(bytes);
    let term = reader.u64()?;
    let node = reader.u64()?;
    let committed = match reader.u8()? {
        0 => false,
        1 => true,
        _ => return Err(corrupt("a vote")),
    };
    reader.end()?;
    Ok(if committed {
        Vote::new_committed(term, node)
    } else {
        Vote::new(term, node)
    })
}

fn put_membership(out: &mut Vec<u8>, membership: &Membership) {
    let configs = membership.get_joint_config();
    put_count(out, configs.len());
    for voters in configs {
        put_count(out, voters.len());
        for node in voters {
            out.extend_from_slice(&node.to_le_bytes());
        }
    }
    let nodes: Vec<u64> = membership.nodes().map(|(node, _)| *node).collect();
    put_count(out, nodes.len());
    for node in nodes {
        out.extend_from_slice(&node.to_le_bytes());
    }
}

fn membership(reader: &mut Reader<'_>) -> io::Result<Membership> {
    let mut configs = Vec::new();
    for _ in 0..reader.u32()? {
        let mut voters = BTreeSet::new();
        for _ in 0..reader.u32()? {
            voters.insert(reader.u64()?);
        }
        configs.push(voters);
    }
    let mut nodes = Vec::new();
    for _ in 0..reader.u32()? {
        nodes.push(reader.u64()?);
    }
    let membership = Membership::new_with_defaults(configs, nodes);
    Ok(membership)
}

pub(crate) fn encode_stored_membership(stored: &StoredMembership) -> Vec<u8> {
    let mut out = Vec::new();
    put_optional_log_id(&mut out, stored.log_id().as_ref());
    put_membership(&mut out, stored.membership());
    out
}

pub(crate) fn stored_membership(reader: &mut Reader<'_>) -> io::Result<StoredMembership> {
    let id = optional_log_id(reader)?;
    let membership = membership(reader)?;
    Ok(StoredMembership::new(id, membership))
}

pub(crate) fn decode_stored_membership(bytes: &[u8]) -> io::Result<StoredMembership> {
    let mut reader = Reader::new(bytes);
    let stored = stored_membership(&mut reader)?;
    reader.end()?;
    Ok(stored)
}

pub(crate) fn encode_entry(entry: &Entry) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    put_log_id(&mut out, &entry.log_id);
    match &entry.payload {
        EntryPayload::Blank => out.push(0),
        EntryPayload::Normal(Request(txn)) => {
            out.push(1);
            put_txn(&mut out, txn);
        }
        EntryPayload::Membership(membership) => {
            out.push(2);
            put_membership(&mut out, membership);
        }
    }
    out
}

pub(crate) fn decode_entry(bytes: &[u8]) -> io::Result<Entry> {
    let mut reader = Reader::new(bytes);
    let log_id = log_id(&mut reader)?;
    let payload = match reader.u8()? {
        0 => EntryPayload::Blank,
        1 => EntryPayload::Normal(Request(txn(&mut reader)?)),
        2 => EntryPayload::Membership(membership(&mut reader)?),
        _ => return Err(corrupt("the kind of an entry")),
    };
    reader.end()?;
    Ok(Entry { log_id, payload })
}

fn put_txn(out: &mut Vec<u8>, txn: &Txn) {
    put_count(out, txn.conditions.len());
    for cond in &txn.conditions {
        match cond {
            Cond::Absent(key) => {
                out.push(0);
                put_bytes(out, key);
            }
            Cond::VersionEq(key, version) => {
                out.push(1);
                put_bytes(out, key);
                out.extend_from_slice(&version.to_le_bytes());
            }
        }
    }
    put_count(out, txn.writes.len());
    for write in &txn.writes {
        match write {
            Write::Put(key, value) => {
                out.push(0);
                put_bytes(out, key);
                put_bytes(out, value);
            }
            Write::Delete(key) => {
                out.push(1);
                put_bytes(out, key);
            }
            Write::Append { prefix, value } => {
                out.push(2);
                put_bytes(out, prefix);
                put_bytes(out, value);
            }
        }
    }
}

fn txn(reader: &mut Reader<'_>) -> io::Result<Txn> {
    let mut conditions = Vec::new();
    for _ in 0..reader.u32()? {
        conditions.push(match reader.u8()? {
            0 => Cond::Absent(reader.bytes()?),
            1 => Cond::VersionEq(reader.bytes()?, reader.u64()?),
            _ => return Err(corrupt("a condition")),
        });
    }
    let mut writes = Vec::new();
    for _ in 0..reader.u32()? {
        writes.push(match reader.u8()? {
            0 => Write::Put(reader.bytes()?, reader.bytes()?),
            1 => Write::Delete(reader.bytes()?),
            2 => Write::Append {
                prefix: reader.bytes()?,
                value: reader.bytes()?,
            },
            _ => return Err(corrupt("a write")),
        });
    }
    Ok(Txn::new(conditions, writes))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests may panic")]

    use super::*;

    #[test]
    fn every_kind_of_entry_reads_back_as_written() {
        let id = LogId::new(
            LeaderId {
                term: 3,
                node_id: 9,
            },
            41,
        );
        let txn = Txn::new(
            vec![
                Cond::Absent(b"a".to_vec()),
                Cond::VersionEq(b"b".to_vec(), 7),
            ],
            vec![
                Write::Put(b"c".to_vec(), vec![1; 300]),
                Write::Delete(b"d".to_vec()),
                Write::Append {
                    prefix: b"l/".to_vec(),
                    value: Vec::new(),
                },
            ],
        );
        let membership = Membership::new_with_defaults(vec![BTreeSet::from([9, 4])], [9, 4, 5]);
        for payload in [
            EntryPayload::Blank,
            EntryPayload::Normal(Request(txn)),
            EntryPayload::Membership(membership),
        ] {
            let entry = Entry {
                log_id: id,
                payload,
            };
            let back = decode_entry(&encode_entry(&entry)).unwrap();
            assert_eq!(format!("{back:?}"), format!("{entry:?}"));
        }
        let vote = Vote::new_committed(5, 9);
        assert_eq!(decode_vote(&encode_vote(&vote)).unwrap(), vote);
        let blank = Entry {
            log_id: id,
            payload: EntryPayload::Blank,
        };
        assert!(decode_entry(&encode_entry(&blank)[..20]).is_err());
    }
}
