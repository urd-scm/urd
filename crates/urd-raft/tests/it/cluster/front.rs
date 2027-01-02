//! What the simulation's clients ask the meta nodes, over the same links as the nodes'
//! messages, on a group id of its own: reads and conditional writes of one repository's
//! metadata and of entries of the directory's registry, the directory's changes, and the
//! audit of a node's replicas.

use std::io;
use std::sync::Arc;

use urd_env::sim::SimEnv;
use urd_meta::{Cond, KeyRange, MetaBackend, Outcome, Txn, Write};
use urd_raft::links::{GroupId, Inbound, Peer, Reply};
use urd_raft::{Member, MetaNode, NodeInfo, RaftMeta, Roles, WriteError};

/// The group id of the clients' calls.
pub(crate) const CLIENT: GroupId = u64::MAX;

/// The repository whose metadata the clients read and write.
pub(crate) const REPO: &[u8] = b"repo";

/// What a client asks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ask {
    /// A linearizable read of `key`.
    Read(Vec<u8>),
    /// A write of `value` to `key`, if its version is `version` (`None`: if absent); with
    /// no condition at all if `cas` is false.
    Write {
        key: Vec<u8>,
        cas: bool,
        version: Option<u64>,
        value: u64,
    },
    /// Adds the node `node`, in the failure domain `domain`.
    Join { node: u64, domain: String },
    /// Marks the node as leaving.
    Leave(u64),
    /// Makes the repository's group, with a value of this many bytes in it.
    MakeGroup(u64),
    /// What the node's replicas hold: for the final checks.
    Audit,
    /// Removes the repository's group.
    RemoveGroup,
}

/// What a node answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    /// The value read, and its version.
    Read(Option<(u64, u64)>),
    /// The write applied; the revision it made.
    Committed(u64),
    /// The condition failed.
    Conflict,
    /// Not applied, and won't be.
    NotApplied(String),
    /// May or may not be applied.
    Unknown(String),
    /// Done.
    Done,
    /// Each replica: group, last index applied, revision, hash of its contents.
    Audit(Vec<(GroupId, u64, u64, [u8; 32])>),
    /// Failed.
    Failed(String),
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
    out.extend_from_slice(bytes);
}

fn put_optional(out: &mut Vec<u8>, value: Option<u64>) {
    match value {
        None => out.push(0),
        Some(value) => {
            out.push(1);
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, len: usize) -> io::Result<&[u8]> {
        if self.0.len() < len {
            return Err(io::Error::other("short"));
        }
        let (head, rest) = self.0.split_at(len);
        self.0 = rest;
        Ok(head)
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn bytes(&mut self) -> io::Result<Vec<u8>> {
        let len = u32::from_le_bytes(self.take(4)?.try_into().unwrap()) as usize;
        Ok(self.take(len)?.to_vec())
    }

    fn optional(&mut self) -> io::Result<Option<u64>> {
        Ok(match self.u8()? {
            0 => None,
            _ => Some(self.u64()?),
        })
    }

    fn text(&mut self) -> io::Result<String> {
        String::from_utf8(self.bytes()?).map_err(io::Error::other)
    }
}

pub(crate) fn encode_ask(ask: &Ask) -> Vec<u8> {
    let mut out = Vec::new();
    match ask {
        Ask::Read(key) => {
            out.push(1);
            put_bytes(&mut out, key);
        }
        Ask::Write {
            key,
            cas,
            version,
            value,
        } => {
            out.push(2);
            put_bytes(&mut out, key);
            out.push(u8::from(*cas));
            put_optional(&mut out, *version);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Ask::Join { node, domain } => {
            out.push(3);
            out.extend_from_slice(&node.to_le_bytes());
            put_bytes(&mut out, domain.as_bytes());
        }
        Ask::Leave(node) => {
            out.push(4);
            out.extend_from_slice(&node.to_le_bytes());
        }
        Ask::MakeGroup(ballast) => {
            out.push(5);
            out.extend_from_slice(&ballast.to_le_bytes());
        }
        Ask::Audit => out.push(6),
        Ask::RemoveGroup => out.push(7),
    }
    out
}

fn decode_ask(bytes: &[u8]) -> io::Result<Ask> {
    let mut reader = Reader(bytes);
    Ok(match reader.u8()? {
        1 => Ask::Read(reader.bytes()?),
        2 => Ask::Write {
            key: reader.bytes()?,
            cas: reader.u8()? != 0,
            version: reader.optional()?,
            value: reader.u64()?,
        },
        3 => Ask::Join {
            node: reader.u64()?,
            domain: reader.text()?,
        },
        4 => Ask::Leave(reader.u64()?),
        5 => Ask::MakeGroup(reader.u64()?),
        6 => Ask::Audit,
        7 => Ask::RemoveGroup,
        _ => return Err(io::Error::other("an unknown ask")),
    })
}

fn encode_answer(answer: &Answer) -> Vec<u8> {
    let mut out = Vec::new();
    match answer {
        Answer::Read(found) => {
            out.push(1);
            put_optional(&mut out, found.map(|(value, _)| value));
            put_optional(&mut out, found.map(|(_, version)| version));
        }
        Answer::Committed(revision) => {
            out.push(2);
            out.extend_from_slice(&revision.to_le_bytes());
        }
        Answer::Conflict => out.push(3),
        Answer::NotApplied(why) => {
            out.push(4);
            put_bytes(&mut out, why.as_bytes());
        }
        Answer::Unknown(why) => {
            out.push(5);
            put_bytes(&mut out, why.as_bytes());
        }
        Answer::Done => out.push(6),
        Answer::Audit(replicas) => {
            out.push(7);
            out.extend_from_slice(&(replicas.len() as u64).to_le_bytes());
            for (group, applied, revision, hash) in replicas {
                for number in [group, applied, revision] {
                    out.extend_from_slice(&number.to_le_bytes());
                }
                out.extend_from_slice(hash);
            }
        }
        Answer::Failed(why) => {
            out.push(8);
            put_bytes(&mut out, why.as_bytes());
        }
    }
    out
}

pub(crate) fn decode_answer(bytes: &[u8]) -> io::Result<Answer> {
    let mut reader = Reader(bytes);
    Ok(match reader.u8()? {
        1 => {
            let value = reader.optional()?;
            let version = reader.optional()?;
            Answer::Read(value.zip(version))
        }
        2 => Answer::Committed(reader.u64()?),
        3 => Answer::Conflict,
        4 => Answer::NotApplied(reader.text()?),
        5 => Answer::Unknown(reader.text()?),
        6 => Answer::Done,
        7 => {
            let count = reader.u64()?;
            let mut replicas = Vec::new();
            for _ in 0..count {
                let (group, applied, revision) = (reader.u64()?, reader.u64()?, reader.u64()?);
                let hash: [u8; 32] = reader.take(32)?.try_into().unwrap();
                replicas.push((group, applied, revision, hash));
            }
            Answer::Audit(replicas)
        }
        8 => Answer::Failed(reader.text()?),
        _ => return Err(io::Error::other("an unknown answer")),
    })
}

/// The address the simulation gives the node `node`.
pub(crate) fn address(node: u64) -> String {
    format!("node-{node}:7700")
}

/// A meta node of the simulation, as its links serve it: its groups' messages go to it,
/// the clients' calls are answered here.
pub(crate) struct Front {
    pub(crate) node: MetaNode<SimEnv>,
}

impl Inbound for Front {
    fn handle(&self, from: Peer, group: GroupId, request: Vec<u8>) -> Reply {
        if group != CLIENT {
            return self.node.handle(from, group, request);
        }
        let node = self.node.clone();
        Box::pin(async move {
            let answer = match decode_ask(&request) {
                Ok(ask) => answer(&node, ask).await,
                Err(error) => Answer::Failed(error.to_string()),
            };
            Ok(encode_answer(&answer))
        })
    }
}

/// The node's replica of the repository's group.
async fn repository(node: &MetaNode<SimEnv>) -> Option<RaftMeta<SimEnv>> {
    let map = node.map().await.ok()?;
    node.group(*map.repos.get(REPO)?)
}

/// The node's replica of the group that holds `key`: the directory for a key of its
/// registry, the repository's group for any other.
async fn holder(node: &MetaNode<SimEnv>, key: &[u8]) -> Option<RaftMeta<SimEnv>> {
    if key.starts_with(urd_raft::directory::REGISTRY) {
        return Some(node.directory().clone());
    }
    repository(node).await
}

async fn answer(node: &MetaNode<SimEnv>, ask: Ask) -> Answer {
    match ask {
        Ask::Read(key) => {
            let Some(group) = holder(node, &key).await else {
                return Answer::Failed("no replica of the repository here".to_owned());
            };
            match group.get(&key).await {
                Ok(read) => Answer::Read(read.value.map(|entry| {
                    let value = u64::from_le_bytes(entry.value.as_slice().try_into().unwrap());
                    (value, entry.version)
                })),
                Err(error) => Answer::Failed(error.to_string()),
            }
        }
        Ask::Write {
            key,
            cas,
            version,
            value,
        } => write(node, key, cas, version, value).await,
        Ask::Join { node: id, domain } => {
            let member = Member::new(NodeInfo::new(address(id), Roles::ALL), domain);
            done(node.join(id, member).await)
        }
        Ask::Leave(id) => done(node.leave(id).await),
        Ask::MakeGroup(ballast) => make_group(node, ballast).await,
        Ask::Audit => audit(node).await,
        Ask::RemoveGroup => done(node.remove_group(REPO).await),
    }
}

/// Makes the repository's group, and writes the ballast into it.
async fn make_group(node: &MetaNode<SimEnv>, ballast: u64) -> Answer {
    if let Err(error) = node.make_group(REPO).await {
        return Answer::Failed(error.to_string());
    }
    if ballast == 0 {
        return Answer::Done;
    }
    let Some(group) = repository(node).await else {
        return Answer::Failed("no replica of the repository here yet".to_owned());
    };
    let value = vec![0x5a; usize::try_from(ballast).unwrap()];
    let txn = Txn::new(Vec::new(), vec![Write::Put(b"ballast".to_vec(), value)]);
    match group.write(txn).await {
        Ok(_) => Answer::Done,
        Err(error) => Answer::Failed(error.to_string()),
    }
}

fn done(result: Result<(), urd_meta::MetaError>) -> Answer {
    match result {
        Ok(()) => Answer::Done,
        Err(error) => Answer::Failed(error.to_string()),
    }
}

async fn write(
    node: &MetaNode<SimEnv>,
    key: Vec<u8>,
    cas: bool,
    version: Option<u64>,
    value: u64,
) -> Answer {
    let Some(group) = holder(node, &key).await else {
        return Answer::NotApplied("no replica of the repository here".to_owned());
    };
    let conditions = match (cas, version) {
        (false, _) => Vec::new(),
        (true, Some(version)) => vec![Cond::VersionEq(key.clone(), version)],
        (true, None) => vec![Cond::Absent(key.clone())],
    };
    let txn = Txn::new(
        conditions,
        vec![Write::Put(key, value.to_le_bytes().to_vec())],
    );
    match group.write(txn).await {
        Ok(Outcome::Committed { revision }) => Answer::Committed(revision),
        Ok(Outcome::Conflict { .. }) => Answer::Conflict,
        Err(WriteError::NotApplied(error)) => Answer::NotApplied(error.to_string()),
        Err(WriteError::Unknown(error)) => Answer::Unknown(error.to_string()),
    }
}

async fn audit(node: &MetaNode<SimEnv>) -> Answer {
    let mut replicas = vec![(0, node.directory().clone())];
    replicas.extend(node.groups());
    let mut audited = Vec::new();
    for (id, group) in replicas {
        let status = group.status();
        let Ok(read) = group.scan(KeyRange::all(), usize::MAX).await else {
            return Answer::Failed(format!("group {id} could not be read"));
        };
        let mut hasher = blake3::Hasher::new();
        for (key, entry) in &read.value {
            hasher.update(&(key.len() as u64).to_le_bytes());
            hasher.update(key);
            hasher.update(&(entry.value.len() as u64).to_le_bytes());
            hasher.update(&entry.value);
            hasher.update(&entry.version.to_le_bytes());
        }
        let applied = status.applied.map_or(0, |id| id.index);
        audited.push((id, applied, read.revision, *hasher.finalize().as_bytes()));
    }
    Answer::Audit(audited)
}

/// Keeps `Arc` in use for the links' serve call.
pub(crate) fn serve(links: &urd_raft::sim::SimLinks, node: MetaNode<SimEnv>) {
    use urd_raft::links::Links as _;
    links.serve(Arc::new(Front { node }));
}
