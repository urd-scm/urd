//! The server's side of the service of objects: frames read from the repository's store
//! and sent as they are, and frames checked whole before any is stored.
//!
//! An answer is a stream, and the server reads only as far ahead of it as
//! [`READS_AHEAD`] objects: each read starts when the stream is polled, and HTTP/2 polls it
//! only when the client has taken what was sent. An expansion walks the trees level by
//! level, the root's level first, so that each directory is first met at its smallest depth,
//! and so expanded as far as the depth asked allows.

use std::collections::{BTreeSet, VecDeque};
use std::future::Future;
use std::pin::Pin;

use connectrpc::{
    ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use futures_util::stream::{self, FuturesOrdered, Stream, StreamExt};
use urd_engine::{Error, Failure, MAX_CALL_BYTES, MAX_ITEMS, Refusal, RepoApi};
use urd_proto::objects::v1 as po;
use urd_store::StoreError;
use urd_types::Hash;
use urd_types::changeset::FileChangeList;
use urd_types::frame;
use urd_types::object::{Object as _, ObjectType};

use super::{MAX_EXPANDED, MAX_OBJECT_IDS, ObjectStore, PART_BYTES, READS_AHEAD, node};
use crate::errors::to_connect;
use crate::server::{Handlers, Resolve};
use crate::wire::{self, Bad};

/// How many objects `Has` looks for at once.
const LOOKUPS: usize = 64;

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl<R: Resolve> po::Objects for Handlers<R> {
    fn get(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, po::GetRequest>,
    ) -> impl Future<Output = ServiceResult<ServiceStream<po::Frames>>> + Send {
        // Nothing is read before the answer starts: its stream reads as it is polled.
        let answer = self.objects(&ctx).and_then(|store| {
            let ids = asked(request.ids.iter().copied())?;
            let reads = stream::iter(ids)
                .map(move |id| {
                    let read = store.frame(id);
                    async move { (id, read.await) }
                })
                .buffered(READS_AHEAD);
            Response::ok(Box::pin(parts(reads)) as ServiceStream<po::Frames>)
        });
        std::future::ready(answer)
    }

    async fn expand(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, po::ExpandRequest>,
    ) -> ServiceResult<ServiceStream<po::Frames>> {
        let store = self.objects(&ctx)?;
        let root = wire::hash(request.root, "root")?;
        expanded(store, root, request.depth, request.contents_up_to).await
    }

    async fn has(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, po::HasRequest>,
    ) -> ServiceResult<po::HasResponse> {
        let store = self.objects(&ctx)?;
        let ids = asked_all(request.ids.iter().copied())?;
        let found: Vec<Result<bool, StoreError>> = stream::iter(ids.iter().copied())
            .map(|id| store.has(id))
            .buffered(LOOKUPS)
            .collect()
            .await;
        let mut held = vec![0_u8; ids.len().div_ceil(8)];
        for (index, found) in found.into_iter().enumerate() {
            if found.map_err(store_failed)? {
                held[index / 8] |= 1 << (index % 8);
            }
        }
        Response::ok(po::HasResponse {
            held,
            ..Default::default()
        })
    }

    async fn put(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, po::PutRequest>,
    ) -> ServiceResult<po::PutResponse> {
        let repo = self.repo(&ctx)?;
        let store = self.objects(&ctx)?;
        let objects = checked_puts(request.frames.iter().copied())?;
        let mut contents = Vec::new();
        let mut lists = Vec::new();
        let mut chunks = Vec::new();
        for ((ty, id, bytes), frame) in objects.into_iter().zip(request.frames.iter()) {
            match ty {
                // With the frame it came in, checked: kept as it came by a store that keeps
                // frames, so that a content compressed once by the client is not compressed
                // again here.
                ObjectType::Content => contents.push((bytes, frame.to_vec())),
                ObjectType::FileChangeList => lists.push(bytes),
                _ => chunks.push(store.put(ty, id, bytes)),
            }
        }
        for put in futures_util::future::join_all(chunks).await {
            put.map_err(store_failed)?;
        }
        if !contents.is_empty() {
            repo.put_framed_contents(contents)
                .await
                .map_err(|error| to_connect(&error))?;
        }
        if !lists.is_empty() {
            repo.put_change_lists(lists)
                .await
                .map_err(|error| to_connect(&error))?;
        }
        Response::ok(po::PutResponse::default())
    }
}

/// The answer of the service of objects to a call of `Expand` of the tree `root`, read
/// from `store`: every node of the trees under it, down to `depth` levels of directories
/// below it (all of them for `None`), with the contents of their files of at most
/// `contents_up_to` bytes (none for `None`), level by level, in parts; what `store` lacks
/// is named missing.
///
/// For a server of objects of its own ([`router_with_objects`](crate::router_with_objects))
/// that holds the trees it expands.
///
/// # Errors
///
/// The call's error, before the answer starts, if `root` is no tree or the store fails to
/// read it; an error later ends the answer.
pub async fn expanded(
    store: ObjectStore,
    root: Hash,
    depth: Option<u32>,
    contents_up_to: Option<u64>,
) -> ServiceResult<ServiceStream<po::Frames>> {
    // The root is read before the answer starts, so that a root that is no tree is refused
    // as the call's error.
    let first = store.frame(root).await.map_err(store_failed)?;
    if let Some(frame) = &first {
        let tag = frame::decode(frame)
            .map_err(|error| corrupt(root, &error))?
            .0
            .tag;
        if tag != ObjectType::Tree.tag() {
            return Err(ConnectError::invalid_argument(format!(
                "{root} is not a tree: only a tree expands"
            )));
        }
    }
    let expansion = Expansion {
        store,
        depth,
        up_to: contents_up_to,
        level: 0,
        current: VecDeque::new(),
        next: VecDeque::new(),
        seen: BTreeSet::from([root]),
        reads: FuturesOrdered::new(),
    };
    let reads = Box::pin(expansion.reads_from(root, first));
    Response::ok(Box::pin(parts_or_failure(reads)) as ServiceStream<po::Frames>)
}

/// The ids of a call, each once in the order of its first mention, and at most
/// [`MAX_OBJECT_IDS`] of them.
fn asked<'a>(ids: impl ExactSizeIterator<Item = &'a [u8]>) -> Result<Vec<Hash>, ConnectError> {
    let all = asked_all(ids)?;
    let mut seen = BTreeSet::new();
    Ok(all.into_iter().filter(|id| seen.insert(*id)).collect())
}

/// The ids of a call, as they come, and at most [`MAX_OBJECT_IDS`] of them.
fn asked_all<'a>(ids: impl ExactSizeIterator<Item = &'a [u8]>) -> Result<Vec<Hash>, ConnectError> {
    if ids.len() > MAX_OBJECT_IDS {
        return Err(to_connect(&Error::Refused(Refusal::TooManyItems {
            count: ids.len(),
            max: MAX_OBJECT_IDS,
        })));
    }
    ids.map(|id| wire::hash(id, "id").map_err(ConnectError::from))
        .collect()
}

/// The objects of the frames of a call of `Put`, each checked: a frame that does not
/// decode, whose payload does not unpack, whose bytes don't hash to its id, or of an object
/// a client may not store, refuses the call.
fn checked_puts<'a>(
    frames: impl ExactSizeIterator<Item = &'a [u8]> + Clone,
) -> Result<Vec<(ObjectType, Hash, Vec<u8>)>, ConnectError> {
    if frames.len() > MAX_ITEMS {
        return Err(to_connect(&Error::Refused(Refusal::TooManyItems {
            count: frames.len(),
            max: MAX_ITEMS,
        })));
    }
    // The lengths first, from the headers alone: nothing is unpacked of a call too large.
    let mut raw = 0_u64;
    for (index, bytes) in frames.clone().enumerate() {
        let (frame, used) = frame::decode(bytes).map_err(|error| refused(index, error))?;
        if used != bytes.len() {
            return Err(refused(index, "bytes after the frame"));
        }
        raw = raw.saturating_add(u64::from(frame.raw_len));
    }
    if raw > MAX_CALL_BYTES {
        return Err(to_connect(&Error::Refused(Refusal::TooManyBytes {
            bytes: raw,
            max: MAX_CALL_BYTES,
        })));
    }
    let mut objects = Vec::with_capacity(frames.len());
    for (index, bytes) in frames.enumerate() {
        let (frame, _) = frame::decode(bytes).map_err(|error| refused(index, error))?;
        let ty = match frame.object_type() {
            Some(ty @ (ObjectType::Content | ObjectType::Chunk | ObjectType::FileChangeList)) => ty,
            Some(ty) => {
                return Err(refused(
                    index,
                    format!("an object of type {ty:?}, which only the repository makes"),
                ));
            }
            None => return Err(refused(index, format!("an unknown tag {}", frame.tag))),
        };
        let unpacked = frame.unpack().map_err(|error| refused(index, error))?;
        if ty.hash(&unpacked) != frame.id {
            return Err(refused(
                index,
                format!("bytes that don't hash to {}", frame.id),
            ));
        }
        if ty == ObjectType::FileChangeList
            && let Err(error) = FileChangeList::from_bytes(&unpacked)
        {
            return Err(refused(index, error));
        }
        objects.push((ty, frame.id, unpacked.into_owned()));
    }
    Ok(objects)
}

/// The refusal of a call of `Put` for its frame `index`.
fn refused(index: usize, why: impl std::fmt::Display) -> ConnectError {
    ConnectError::from(Bad::new("frame", format!("frame {index}: {why}")))
}

/// What a client gets when the store failed.
fn store_failed(error: StoreError) -> ConnectError {
    to_connect(&Error::Failed(Failure::Objects(error)))
}

/// What a client gets when the store gives a frame that is not what it names.
fn corrupt(id: Hash, why: &dyn std::fmt::Display) -> ConnectError {
    ConnectError::internal(format!("the frame the store holds of {id} is wrong: {why}"))
}

/// The frames of `reads`, in parts of about [`PART_BYTES`], with the ids the store lacks.
fn parts<S>(reads: S) -> impl Stream<Item = Result<po::Frames, ConnectError>> + Send
where
    S: Stream<Item = (Hash, Result<Option<Vec<u8>>, StoreError>)> + Send + Unpin,
{
    parts_or_failure(reads.map(|(id, read)| read.map(|frame| (id, frame)).map_err(store_failed)))
}

/// The frames of `reads`, in parts of about [`PART_BYTES`], with the ids the store lacks;
/// the first failure ends the answer.
fn parts_or_failure<S>(reads: S) -> impl Stream<Item = Result<po::Frames, ConnectError>> + Send
where
    S: Stream<Item = Result<(Hash, Option<Vec<u8>>), ConnectError>> + Send + Unpin,
{
    stream::unfold(Some(reads), |state| async move {
        let mut reads = state?;
        let mut part = po::Frames::default();
        let mut bytes = 0;
        loop {
            match reads.next().await {
                None if part.frames.is_empty() && part.missing.is_empty() => return None,
                None => return Some((Ok(part), None)),
                Some(Ok((id, None))) => part.missing.push(wire::hash_bytes(id)),
                Some(Ok((_, Some(frame)))) => {
                    bytes += frame.len();
                    part.frames.push(frame);
                    if bytes >= PART_BYTES {
                        return Some((Ok(part), Some(reads)));
                    }
                }
                Some(Err(error)) => return Some((Err(error), None)),
            }
        }
    })
}

/// A read of the frame of an object, of the type it was named as.
type FrameRead =
    Pin<Box<dyn Future<Output = (Hash, ObjectType, Result<Option<Vec<u8>>, StoreError>)> + Send>>;

/// An expansion under way: the walk of the trees under a root, level by level.
struct Expansion {
    store: ObjectStore,
    depth: Option<u32>,
    up_to: Option<u64>,
    /// The level of the nodes read now: the root's is 0.
    level: u32,
    /// The objects of this level not read yet: its nodes, and the contents they name.
    current: VecDeque<(Hash, ObjectType)>,
    /// The directories of the next level.
    next: VecDeque<(Hash, ObjectType)>,
    /// Every object named so far.
    seen: BTreeSet<Hash>,
    /// The reads under way, in the order of the answer.
    reads: FuturesOrdered<FrameRead>,
}

impl Expansion {
    /// The frames of the expansion from the tree `root`, whose frame `first` was read, in
    /// order.
    fn reads_from(
        mut self,
        root: Hash,
        first: Option<Vec<u8>>,
    ) -> impl Stream<Item = Result<(Hash, Option<Vec<u8>>), ConnectError>> + Send {
        let first = self.named(root, ObjectType::Tree, first);
        let failed = first.is_err();
        let rest = stream::unfold((!failed).then_some(self), |state| async move {
            let mut expansion = state?;
            Some(match expansion.next_read().await? {
                Ok(read) => (Ok(read), Some(expansion)),
                Err(error) => (Err(error), None),
            })
        });
        stream::once(async move { first }).chain(rest)
    }

    /// The next frame read, with what it names noted; none at the end.
    async fn next_read(&mut self) -> Option<Result<(Hash, Option<Vec<u8>>), ConnectError>> {
        loop {
            while self.reads.len() < READS_AHEAD
                && let Some((id, ty)) = self.current.pop_front()
            {
                let read = self.store.frame(id);
                self.reads
                    .push_back(Box::pin(async move { (id, ty, read.await) }));
            }
            if let Some((id, ty, read)) = self.reads.next().await {
                return Some(match read {
                    Ok(frame) => self.named(id, ty, frame),
                    Err(error) => Err(store_failed(error)),
                });
            }
            // The level is read whole, and nothing more of it can be named: the next one.
            if self.next.is_empty() {
                return None;
            }
            self.level += 1;
            self.current = std::mem::take(&mut self.next);
        }
    }

    /// The frame `frame` of the object `id`, named as one of type `ty`, with what it names
    /// noted, to be read.
    fn named(
        &mut self,
        id: Hash,
        ty: ObjectType,
        frame: Option<Vec<u8>>,
    ) -> Result<(Hash, Option<Vec<u8>>), ConnectError> {
        let Some(frame) = frame else {
            return Ok((id, None));
        };
        if ty != ObjectType::Content {
            self.note(id, ty, &frame)?;
        }
        Ok((id, Some(frame)))
    }

    /// Notes what the node `id`, of type `ty`, whose frame is `frame`, names.
    fn note(&mut self, id: Hash, ty: ObjectType, frame: &[u8]) -> Result<(), ConnectError> {
        let (frame, _) = frame::decode(frame).map_err(|error| corrupt(id, &error))?;
        if frame.tag != ty.tag() {
            return Err(corrupt(id, &format!("a frame of tag {}", frame.tag)));
        }
        let bytes = frame.unpack().map_err(|error| corrupt(id, &error))?;
        let node = node(ty, &bytes).map_err(|why| corrupt(id, &why))?;
        let deeper = self.depth.is_none_or(|depth| self.level < depth);
        let shards = node
            .shards
            .into_iter()
            .map(|shard| (shard, ObjectType::TreeShard));
        let dirs = node
            .dirs
            .into_iter()
            .filter(|_| deeper)
            .map(|dir| (dir, ObjectType::Tree));
        let files = node
            .files
            .into_iter()
            .filter(|(_, size)| self.up_to.is_some_and(|up_to| *size <= up_to))
            .map(|(content, _)| (content, ObjectType::Content));
        for (named, ty) in shards.chain(dirs).chain(files) {
            if self.seen.contains(&named) {
                continue;
            }
            if self.seen.len() >= MAX_EXPANDED {
                return Err(ConnectError::resource_exhausted(format!(
                    "more than {MAX_EXPANDED} objects to expand: read the trees level by level"
                )));
            }
            self.seen.insert(named);
            if ty == ObjectType::Tree {
                self.next.push_back((named, ty));
            } else {
                self.current.push_back((named, ty));
            }
        }
        Ok(())
    }
}
