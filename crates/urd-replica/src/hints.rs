//! Hints, and their handoff: see [Hints](crate::node#hints).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use urd_env::Env;
use urd_local::Local;
use urd_meta::{KeyRange, MetaBackend, Txn, Write};
use urd_store::{BubbleId, Namespace, ObjectBackend, Put, RegionId, StoreError};
use urd_types::Hash;

use crate::RepoKey;
use crate::map::NodeId;
use crate::message::{Request, Response};
use crate::node::StoreNode;
use crate::transport::Transport;

/// What the keys of hints start with in the metadata store of a repository on a store node.
pub const HINT_PREFIX: &[u8] = b"hints/";

/// The most hints one scan reads, and one handoff gives back at once to an owner.
pub(crate) const HINT_SCAN: usize = 1024;

/// What a hint names: an object of a namespace, or a record.
/// How long a handoff waits for the owner's answer to one call.
pub(crate) const HANDOFF_WAIT: Duration = Duration::from_secs(10);

/// The bytes of frames a handoff sends in one call, about: it stops adding frames past it.
const HANDOFF_BYTES: usize = 8 << 20;

const OBJECT: u8 = b'o';
const RECORD: u8 = b'r';

/// The prefix of the hints for `owner`.
fn owner_prefix(owner: NodeId) -> Vec<u8> {
    [HINT_PREFIX, &owner.get().to_be_bytes()].concat()
}

/// The owner a hint's key names.
pub(crate) fn owner_of(key: &[u8]) -> Option<NodeId> {
    let number = key.get(HINT_PREFIX.len()..HINT_PREFIX.len() + 8)?;
    NodeId::new(u64::from_be_bytes(number.try_into().ok()?))
}

/// The key of the hint for `absent` of the object `id` in `ns`.
fn object_key(absent: NodeId, ns: &Namespace, id: Hash) -> Vec<u8> {
    let mut key = owner_prefix(absent);
    key.push(OBJECT);
    encode_namespace(ns, &mut key);
    key.extend_from_slice(id.as_bytes());
    key
}

/// The key of the hint for `absent` of the record `record`.
fn record_key(absent: NodeId, record: &[u8]) -> Vec<u8> {
    let mut key = owner_prefix(absent);
    key.push(RECORD);
    key.extend_from_slice(blake3::hash(record).as_bytes());
    key
}

/// Writes `ns` as a hint's key holds it.
pub(crate) fn encode_namespace(ns: &Namespace, out: &mut Vec<u8>) {
    let region = |region: &RegionId, out: &mut Vec<u8>| {
        // A region's id is at most 64 bytes.
        let id = region.as_str().as_bytes();
        out.push(u8::try_from(id.len()).unwrap_or(u8::MAX));
        out.extend_from_slice(id);
    };
    match ns {
        Namespace::Public => out.push(0),
        Namespace::Region(r) => {
            out.push(1);
            region(r, out);
        }
        Namespace::Bubble(b) => {
            out.push(2);
            out.extend_from_slice(b.as_bytes());
        }
        Namespace::BubbleRegion(b, r) => {
            out.push(3);
            out.extend_from_slice(b.as_bytes());
            region(r, out);
        }
    }
}

/// Reads a namespace as a hint's key holds it, at the start of `bytes`: the namespace, and
/// the rest of `bytes`.
pub(crate) fn decode_namespace(bytes: &[u8]) -> Option<(Namespace, &[u8])> {
    let (&kind, rest) = bytes.split_first()?;
    let bubble = |rest: &[u8]| -> Option<(BubbleId, usize)> {
        let id: [u8; BubbleId::LEN] = rest.get(..BubbleId::LEN)?.try_into().ok()?;
        Some((BubbleId::from_bytes(id), BubbleId::LEN))
    };
    let region = |rest: &[u8]| -> Option<(RegionId, usize)> {
        let (&len, rest) = rest.split_first()?;
        let id = std::str::from_utf8(rest.get(..usize::from(len))?).ok()?;
        Some((RegionId::new(id).ok()?, 1 + usize::from(len)))
    };
    match kind {
        0 => Some((Namespace::Public, rest)),
        1 => region(rest).map(|(r, n)| (Namespace::Region(r), &rest[n..])),
        2 => bubble(rest).map(|(b, n)| (Namespace::Bubble(b), &rest[n..])),
        3 => {
            let (b, n) = bubble(rest)?;
            let (r, m) = region(&rest[n..])?;
            Some((Namespace::BubbleRegion(b, r), &rest[n + m..]))
        }
        _ => None,
    }
}

/// What a hint's key names.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Named {
    Object(Namespace, Hash),
    /// A record: its key is the hint's value.
    Record,
}

/// Reads a hint's key: its owner and what it names.
fn decode(key: &[u8]) -> Option<(NodeId, Named)> {
    let owner = owner_of(key)?;
    let rest = key.get(HINT_PREFIX.len() + 8..)?;
    let (&kind, rest) = rest.split_first()?;
    match kind {
        OBJECT => {
            let (ns, rest) = decode_namespace(rest)?;
            let id: [u8; 32] = rest.try_into().ok()?;
            Some((owner, Named::Object(ns, Hash::from_bytes(id))))
        }
        RECORD if rest.len() == 32 => Some((owner, Named::Record)),
        _ => None,
    }
}

/// Writes, durably, the hints for `owner` of each object of `frames` in `ns` whose put in
/// `answers` succeeded.
pub(crate) async fn hint_objects<E: Env>(
    local: &Local<E>,
    owner: NodeId,
    ns: &Namespace,
    frames: &[Arc<[u8]>],
    answers: &[Result<Put, StoreError>],
) -> Result<(), StoreError> {
    let writes = frames
        .iter()
        .zip(answers)
        .filter(|(_, answer)| answer.is_ok())
        .filter_map(|(frame, _)| {
            let (parsed, _) = urd_types::frame::decode(frame).ok()?;
            Some(Write::Put(object_key(owner, ns, parsed.id), Vec::new()))
        })
        .collect();
    write_hints(local, writes).await
}

/// Writes, durably, the hints for `owner` of the records `keys`.
pub(crate) async fn hint_records<E: Env>(
    local: &Local<E>,
    owner: NodeId,
    keys: &[Vec<u8>],
) -> Result<(), StoreError> {
    let writes = keys
        .iter()
        .map(|key| Write::Put(record_key(owner, key), key.clone()))
        .collect();
    write_hints(local, writes).await
}

/// The most hints one transaction writes: each a write, and a transaction holds 1,024.
const HINTS_AT_ONCE: usize = 512;

/// Writes `writes` to the metadata store of `local`, in transactions of at most
/// [`HINTS_AT_ONCE`], each durable before the next.
async fn write_hints<E: Env>(local: &Local<E>, mut writes: Vec<Write>) -> Result<(), StoreError> {
    while !writes.is_empty() {
        let rest = writes.split_off(writes.len().min(HINTS_AT_ONCE));
        let turn = std::mem::replace(&mut writes, rest);
        local
            .meta()
            .txn(Txn::new(Vec::new(), turn))
            .await
            .map_err(StoreError::failed)?;
    }
    Ok(())
}

/// What a handoff did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Handoff {
    /// The hints given back, and deleted.
    pub handed: u64,
    /// The hints whose object or record the node no longer holds, deleted.
    pub gone: u64,
    /// The hints kept: their owner did not answer, or not durably.
    pub kept: u64,
}

impl std::ops::AddAssign for Handoff {
    fn add_assign(&mut self, other: Self) {
        self.handed += other.handed;
        self.gone += other.gone;
        self.kept += other.kept;
    }
}

/// The hints of one repository for one owner, gathered for a handoff.
#[derive(Default)]
struct ForOwner {
    /// The hints of objects of each namespace: their keys and ids.
    objects: BTreeMap<Namespace, Vec<(Vec<u8>, Hash)>>,
    /// The hints of records: their keys and the records' keys.
    records: Vec<(Vec<u8>, Vec<u8>)>,
}

impl<E: Env> StoreNode<E> {
    /// Gives back what its hints name to their owners that answer, through `transport`, and
    /// deletes each hint once its owner answered it durable: one pass over every repository
    /// on the node's disk, at most 1,024 hints of each at a time.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if a repository does not open, or its store fails.
    pub async fn hand_off<T: Transport>(&self, transport: &T) -> Result<Handoff, StoreError> {
        let mut done = Handoff::default();
        for repo in self.repositories().await? {
            let Some(local) = self.repository(&repo, false).await? else {
                continue;
            };
            let mut range = KeyRange::prefix(HINT_PREFIX);
            loop {
                let found = local.meta().scan(range.clone(), HINT_SCAN).await;
                let found = found.map_err(StoreError::failed)?.value;
                let Some((last, _)) = found.last() else {
                    break;
                };
                range = KeyRange::new(std::ops::Bound::Excluded(last.clone()), range.end);
                let mut owners: BTreeMap<NodeId, ForOwner> = BTreeMap::new();
                for (key, entry) in found {
                    match decode(&key) {
                        Some((absent, Named::Object(ns, id))) => {
                            let of = owners.entry(absent).or_default();
                            of.objects.entry(ns).or_default().push((key, id));
                        }
                        Some((absent, Named::Record)) => {
                            let of = owners.entry(absent).or_default();
                            of.records.push((key, entry.value));
                        }
                        None => {}
                    }
                }
                for (owner, hints) in owners {
                    done += self
                        .give_back(transport, &repo, &local, owner, hints)
                        .await?;
                }
            }
        }
        Ok(done)
    }

    /// Gives back `hints` of `repo`, held in `local`, to `owner`.
    async fn give_back<T: Transport>(
        &self,
        transport: &T,
        repo: &RepoKey,
        local: &Local<E>,
        owner: NodeId,
        hints: ForOwner,
    ) -> Result<Handoff, StoreError> {
        let mut done = Handoff::default();
        for (ns, objects) in hints.objects {
            done += self
                .give_objects(transport, repo, local, owner, &ns, objects)
                .await?;
        }
        if !hints.records.is_empty() {
            done += self
                .give_records(transport, repo, local, owner, hints.records)
                .await?;
        }
        Ok(done)
    }

    /// Gives back the objects `objects` of `ns`, their hints' keys with their ids.
    async fn give_objects<T: Transport>(
        &self,
        transport: &T,
        repo: &RepoKey,
        local: &Local<E>,
        owner: NodeId,
        ns: &Namespace,
        objects: Vec<(Vec<u8>, Hash)>,
    ) -> Result<Handoff, StoreError> {
        let mut done = Handoff::default();
        let mut objects = objects.into_iter().peekable();
        while objects.peek().is_some() {
            let (mut sent, mut gone) = (Vec::new(), Vec::new());
            let (mut frames, mut bytes): (Vec<Arc<[u8]>>, usize) = (Vec::new(), 0);
            while bytes < HANDOFF_BYTES
                && let Some((key, id)) = objects.next()
            {
                match local.frame_in(ns, id).await {
                    Ok(Some(frame)) => {
                        bytes += frame.len();
                        frames.push(frame.into());
                        sent.push(key);
                    }
                    Ok(None) => gone.push(key),
                    // In the trash, or unreadable now: kept for a later pass.
                    Err(_) => done.kept += 1,
                }
            }
            done.gone += gone.len() as u64;
            self.delete_keys(local, gone).await?;
            let given = self
                .give_frames(transport, repo, local, owner, ns, sent, frames)
                .await?;
            let refused = given.kept > 0 && given.handed == 0;
            done += given;
            if refused {
                // The owner takes nothing now: the rest waits for a later pass.
                done.kept += objects.count() as u64;
                break;
            }
        }
        Ok(done)
    }

    /// Sends `frames`, whose hints' keys are `sent`, to `owner`, and deletes the hints of
    /// those it answered durable.
    #[allow(clippy::too_many_arguments, reason = "the parts of one handoff")]
    async fn give_frames<T: Transport>(
        &self,
        transport: &T,
        repo: &RepoKey,
        local: &Local<E>,
        owner: NodeId,
        ns: &Namespace,
        sent: Vec<Vec<u8>>,
        frames: Vec<Arc<[u8]>>,
    ) -> Result<Handoff, StoreError> {
        let mut done = Handoff::default();
        if sent.is_empty() {
            return Ok(done);
        }
        let early = self.drops_hints_early();
        if early {
            done.handed += sent.len() as u64;
            self.delete_keys(local, sent.clone()).await?;
        }
        let request = Request::Put {
            repo: *repo,
            ns: ns.clone(),
            frames,
            hint: None,
        };
        let answered = match call_within(transport, owner, request).await {
            Some(Response::Put(answers)) if answers.len() == sent.len() => answers,
            _ => Vec::new(),
        };
        if early {
            return Ok(done);
        }
        let (handed, kept): (Vec<_>, Vec<_>) = sent
            .into_iter()
            .enumerate()
            .partition(|(at, _)| matches!(answered.get(*at), Some(Ok(_))));
        done.handed += handed.len() as u64;
        done.kept += kept.len() as u64;
        let handed = handed.into_iter().map(|(_, key)| key).collect();
        self.delete_keys(local, handed).await?;
        Ok(done)
    }

    /// Gives back the records of `records`, their hints' keys with the records' keys.
    async fn give_records<T: Transport>(
        &self,
        transport: &T,
        repo: &RepoKey,
        local: &Local<E>,
        owner: NodeId,
        records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Handoff, StoreError> {
        let mut done = Handoff::default();
        let keys: Vec<Vec<u8>> = records.iter().map(|(_, key)| key.clone()).collect();
        let values = self.records(repo, &keys).await?;
        let (mut sent, mut gone, mut held) = (Vec::new(), Vec::new(), Vec::new());
        for ((hint, key), value) in records.into_iter().zip(values) {
            match value {
                Some(value) => {
                    held.push((key, value));
                    sent.push(hint);
                }
                None => gone.push(hint),
            }
        }
        done.gone += gone.len() as u64;
        self.delete_keys(local, gone).await?;
        if sent.is_empty() {
            return Ok(done);
        }
        if self.drops_hints_early() {
            done.handed += sent.len() as u64;
            self.delete_keys(local, sent).await?;
            let request = Request::SetRecords {
                repo: *repo,
                records: held,
                hint: None,
            };
            let _ = call_within(transport, owner, request).await;
            return Ok(done);
        }
        let request = Request::SetRecords {
            repo: *repo,
            records: held,
            hint: None,
        };
        match call_within(transport, owner, request).await {
            Some(Response::Set(Ok(_))) => {
                done.handed += sent.len() as u64;
                self.delete_keys(local, sent).await?;
            }
            _ => done.kept += sent.len() as u64,
        }
        Ok(done)
    }
}

/// The answer of `owner` to `request`, if it answers within [`HANDOFF_WAIT`].
async fn call_within<T: Transport>(
    transport: &T,
    owner: NodeId,
    request: Request,
) -> Option<Response> {
    match tokio::time::timeout(HANDOFF_WAIT, transport.call(owner, request)).await {
        Ok(Ok(response)) => Some(response),
        Ok(Err(_)) | Err(_) => None,
    }
}

/// Gives back the hints of `node` through `transport` every `every`, for as long as the
/// runtime runs: the failures of a pass wait for the next.
pub async fn hand_off_every<E: Env, T: Transport>(
    node: StoreNode<E>,
    transport: T,
    every: Duration,
) {
    loop {
        tokio::time::sleep(every).await;
        // A pass that fails is tried again at the next.
        let _ = node.hand_off(&transport).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hints_key_reads_back() {
        let owner = NodeId::new(0x0102_0304_0506_0708).unwrap();
        let region = RegionId::new("secrets").unwrap();
        let bubble = BubbleId::from_bytes([9; 16]);
        let id = Hash::from_bytes([7; 32]);
        for ns in [
            Namespace::Public,
            Namespace::Region(region.clone()),
            Namespace::Bubble(bubble),
            Namespace::BubbleRegion(bubble, region),
        ] {
            let key = object_key(owner, &ns, id);
            assert_eq!(decode(&key), Some((owner, Named::Object(ns, id))));
        }
        let key = record_key(owner, b"a record");
        assert_eq!(decode(&key), Some((owner, Named::Record)));
        assert_eq!(decode(b"hints/short"), None);
    }
}
