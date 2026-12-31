//! The server's side of the service of objects: frames read from the repository's store
//! and sent as they are, and frames checked whole before any is stored.
//!
//! An answer is a stream, and the server reads only as far ahead of it as
//! [`READS_AHEAD`] objects: each read starts when the stream is polled, and HTTP/2 polls it
//! only when the client has taken what was sent. An expansion walks the trees level by
//! level, the root's level first, so that each directory is first met at its smallest depth,
//! and so expanded as far as the depth asked allows.
//!
//! In a repository with regions, an expansion follows the path of each node of a directory
//! that is a region's folder, inside one or around one: the contents of a file are read
//! from the namespace of its path, if the call may read it, and such a node met at two paths
//! is walked at each, and sent once. Every other directory holds public files alone, and is
//! walked once, as in a repository without regions.

use std::collections::{BTreeSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use connectrpc::{
    ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use futures_util::stream::{self, FuturesOrdered, Stream, StreamExt};
use urd_engine::{Error, Failure, MAX_CALL_BYTES, MAX_ITEMS, Refusal, RepoApi};
use urd_proto::objects::v1 as po;
use urd_store::{Namespace, RegionId, StoreError};
use urd_types::Hash;
use urd_types::changeset::FileChangeList;
use urd_types::frame;
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::RepoPath;

use super::{MAX_EXPANDED, MAX_OBJECT_IDS, ObjectStore, PART_BYTES, READS_AHEAD, named_node, node};
use crate::errors::to_connect;
use crate::server::{Handlers, InWorkspace, Resolve};
use crate::wire::{self, Bad};

/// How many objects `Has` looks for at once.
const LOOKUPS: usize = 64;

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl<R: Resolve> po::Objects for Handlers<R> {
    async fn get(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, po::GetRequest>,
    ) -> ServiceResult<ServiceStream<po::Frames>> {
        let ids = asked(request.ids.iter().copied())?;
        let (store, ns) = self.store_in(&ctx, request.region, Access::Read).await?;
        let withdrawn = store.withdrawn_among(&ns, &ids).await?.unwrap_or_default();
        // Nothing more is read before the answer starts: its stream reads as it is polled.
        let reads = stream::iter(ids)
            .map(move |id| {
                let read = store.read_in(&ns, id, withdrawn.contains(&id));
                let ns = ns.clone();
                async move { (id, ns, read.await) }
            })
            .buffered(READS_AHEAD);
        Response::ok(Box::pin(parts(reads)) as ServiceStream<po::Frames>)
    }

    async fn expand(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, po::ExpandRequest>,
    ) -> ServiceResult<ServiceStream<po::Frames>> {
        let root = wire::hash(request.root, "root")?;
        let repo = self.repo(&ctx)?;
        let map = repo.regions().await.map_err(|error| to_connect(&error))?;
        let store = self
            .objects_in(&ctx, repo.as_ref())
            .await?
            .with_regions(map)
            .withdrawn_by(Arc::clone(&repo));
        let user = caller(&ctx);
        let mut regions = Vec::with_capacity(request.regions.len());
        for region in &request.regions {
            let region = store.region(region)?;
            check_access(&store, user.as_deref(), &region, Access::Read)?;
            regions.push(region);
        }
        expanded_in(store, root, request.depth, request.contents_up_to, regions).await
    }

    async fn has(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, po::HasRequest>,
    ) -> ServiceResult<po::HasResponse> {
        let ids = asked_all(request.ids.iter().copied())?;
        let (store, ns) = self.store_in(&ctx, request.region, Access::Read).await?;
        let withdrawn = store.withdrawn_among(&ns, &ids).await?.unwrap_or_default();
        let found: Vec<Result<bool, StoreError>> = stream::iter(ids.iter().copied())
            .map(|id| store.holds_in(&ns, id, withdrawn.contains(&id)))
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
        let (store, ns) = self.store_in(&ctx, request.region, Access::Write).await?;
        let objects = checked_puts(request.frames.iter().copied(), &ns)?;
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
                _ => chunks.push(store.put_in(&ns, ty, id, bytes)),
            }
        }
        for put in futures_util::future::join_all(chunks).await {
            put.map_err(store_failed)?;
        }
        if !contents.is_empty() {
            repo.put_framed_contents_in(&ns, contents)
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

/// What a call does in a namespace: what the caller must be of its region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    /// Reads it: a reader of the region and of every region around it.
    Read,
    /// Puts in it: a writer of the region and of every region around it.
    Write,
}

/// The user the token of a call names, as the guard left it; `None` on a server that checks
/// no token, which checks no region either.
fn caller(ctx: &RequestContext) -> Option<String> {
    ctx.extensions()
        .get::<urd_auth::Caller>()
        .map(|caller| caller.user.clone())
}

/// Refuses a call of `user` that reads or writes `region` of the repository of `store`, if
/// `user` is not a reader (or a writer) of it and of every region around it.
fn check_access(
    store: &ObjectStore,
    user: Option<&str>,
    region: &RegionId,
    access: Access,
) -> Result<(), ConnectError> {
    let Some(user) = user else {
        return Ok(());
    };
    let refusal = match access {
        Access::Read => {
            store
                .regions()
                .may_read(user, region)
                .map_err(|denied| Refusal::NotReader {
                    region: denied.id.clone(),
                })
        }
        Access::Write => {
            store
                .regions()
                .may_write(user, region)
                .map_err(|denied| Refusal::NotWriter {
                    region: denied.id.clone(),
                })
        }
    };
    refusal.map_err(|refusal| to_connect(&Error::Refused(refusal)))
}

impl<R: Resolve> Handlers<R> {
    /// The store of objects of the repository a call is for, `repo`, in the bubble of the
    /// workspace the call is made in, if it names one ([`InWorkspace`]) and it has a bubble:
    /// one read of the workspace's record. A workspace not there, or dropped, has none.
    async fn objects_in(
        &self,
        ctx: &RequestContext,
        repo: &R::Repo,
    ) -> Result<ObjectStore, ConnectError> {
        let store = self.objects(ctx)?;
        let Some(InWorkspace(name)) = ctx.extensions().get::<InWorkspace>() else {
            return Ok(store);
        };
        let info = repo
            .workspace_info(name)
            .await
            .map_err(|error| to_connect(&error))?;
        Ok(store.in_bubble(info.and_then(|info| info.bubble)))
    }

    /// The store of objects of the repository a call is for, and the namespace the call
    /// names with `region`: for a region, with the repository's regions, read now, and the
    /// call refused if its caller may not read (or write) the region.
    async fn store_in(
        &self,
        ctx: &RequestContext,
        region: Option<&str>,
        access: Access,
    ) -> Result<(ObjectStore, Namespace), ConnectError> {
        let repo = self.repo(ctx)?;
        let store = self
            .objects_in(ctx, repo.as_ref())
            .await?
            .withdrawn_by(Arc::clone(&repo));
        let Some(region) = region else {
            return Ok((store, Namespace::Public));
        };
        let map = repo.regions().await.map_err(|error| to_connect(&error))?;
        let store = store.with_regions(map);
        let region = store.region(region)?;
        check_access(&store, caller(ctx).as_deref(), &region, access)?;
        Ok((store, Namespace::Region(region)))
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
    expanded_in(store, root, depth, contents_up_to, Vec::new()).await
}

/// The answer to a call of `Expand` that lists `regions`: as [`expanded`], with the
/// contents of the files of those regions too. In a repository with regions
/// ([`ObjectStore::with_regions`]), the contents of each file are read from the namespace of
/// its path, if it is the public one or one of `regions`, and named missing otherwise. It
/// checks no caller: the service checks that its caller reads each of `regions` first.
///
/// # Errors
///
/// As [`expanded`]; `not_found` for a region the store's repository does not have.
pub async fn expanded_in(
    store: ObjectStore,
    root: Hash,
    depth: Option<u32>,
    contents_up_to: Option<u64>,
    regions: Vec<RegionId>,
) -> ServiceResult<ServiceStream<po::Frames>> {
    for region in &regions {
        store.region(region.as_str())?;
    }
    // The root is read before the answer starts, so that a root that is no tree is refused
    // as the call's error.
    let first = store
        .frame_in(Namespace::PUBLIC, root)
        .await
        .map_err(store_failed)?;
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
    // Paths are followed only in a repository with regions.
    let place = if store.regions().is_empty() {
        Place::Anywhere
    } else {
        Place::Dir(Arc::from(""))
    };
    let expansion = Expansion {
        allowed: regions.into_iter().collect(),
        store,
        depth,
        up_to: contents_up_to,
        level: 0,
        current: VecDeque::new(),
        next: VecDeque::new(),
        seen: BTreeSet::from([root]),
        walked: BTreeSet::new(),
        withheld: BTreeSet::new(),
        unchecked: Vec::new(),
        withdrawn: Some(BTreeSet::new()),
        reads: FuturesOrdered::new(),
    };
    let reads = Box::pin(expansion.reads_from(root, place, first));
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

/// The objects of the frames of a call of `Put` in the namespace `ns`, each checked: a frame
/// that does not decode, whose payload does not unpack, whose bytes don't hash to its id, or
/// of an object a client may not store, or not in `ns`, refuses the call.
fn checked_puts<'a>(
    frames: impl ExactSizeIterator<Item = &'a [u8]> + Clone,
    ns: &Namespace,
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
        if !ns.admits(ty) {
            return Err(refused(
                index,
                format!("an object of type {ty:?}, which is not kept in {ns}"),
            ));
        }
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

/// A frame read, or an id the store lacks (`None`), in a namespace: an item of an answer.
type Item = (Hash, Namespace, Option<Vec<u8>>);

/// The frames of `reads`, in parts of about [`PART_BYTES`], with the ids the store lacks.
fn parts<S>(reads: S) -> impl Stream<Item = Result<po::Frames, ConnectError>> + Send
where
    S: Stream<Item = (Hash, Namespace, Result<Option<Vec<u8>>, StoreError>)> + Send + Unpin,
{
    parts_or_failure(
        reads.map(|(id, ns, read)| read.map(|frame| (id, ns, frame)).map_err(store_failed)),
    )
}

/// The frames of `reads`, in parts of about [`PART_BYTES`], with the ids the store lacks;
/// the first failure ends the answer. The frames of a part are of one namespace, which the
/// part names: a frame of another starts the next part.
fn parts_or_failure<S>(reads: S) -> impl Stream<Item = Result<po::Frames, ConnectError>> + Send
where
    S: Stream<Item = Result<Item, ConnectError>> + Send + Unpin,
{
    stream::unfold(Some((reads, None)), |state| async move {
        let (mut reads, mut held): (S, Option<Item>) = state?;
        let mut part = po::Frames::default();
        // The namespace of the part, once an item names it.
        let mut space: Option<Namespace> = None;
        let mut bytes = 0;
        loop {
            let item = match held.take() {
                Some(item) => Ok(item),
                None => match reads.next().await {
                    None if part.frames.is_empty() && part.missing.is_empty() => return None,
                    None => return Some((Ok(part), None)),
                    Some(item) => item,
                },
            };
            let (id, ns, frame) = match item {
                Ok(item) => item,
                Err(error) => return Some((Err(error), None)),
            };
            match (&space, frame) {
                (_, None) => {
                    // Named by its first item, missing or not: a part of missing ids alone,
                    // as answers a call in a region that holds none of them, is of that
                    // region.
                    if space.is_none() {
                        part.region = ns.region().map(|region| region.as_str().to_owned());
                        space = Some(ns);
                    }
                    part.missing.push(wire::hash_bytes(id));
                }
                (Some(space), Some(frame)) if *space != ns && !part.frames.is_empty() => {
                    held = Some((id, ns, Some(frame)));
                    return Some((Ok(part), Some((reads, held))));
                }
                (_, Some(frame)) => {
                    if space.as_ref() != Some(&ns) {
                        part.region = ns.region().map(|region| region.as_str().to_owned());
                        space = Some(ns);
                    }
                    bytes += frame.len();
                    part.frames.push(frame);
                    if bytes >= PART_BYTES {
                        return Some((Ok(part), Some((reads, None))));
                    }
                }
            }
        }
    })
}

/// Where an object of an expansion was named: what decides the namespace of the contents
/// it names, or holds.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    /// Anywhere: the repository has no regions, and every content is public.
    Anywhere,
    /// A node of the directory at this path, `""` for the root.
    Dir(Arc<str>),
    /// A content, read from this namespace.
    In(Namespace),
}

/// An object to read in an expansion: its id, the type it was named as, where, and whether
/// its frame is sent, or only what it names noted, as for a node sent already when met at
/// another path.
#[derive(Debug)]
struct Named {
    id: Hash,
    ty: ObjectType,
    place: Place,
    send: bool,
}

/// A read of the frame of an object named in an expansion.
type FrameRead = Pin<Box<dyn Future<Output = (Named, Result<Option<Vec<u8>>, StoreError>)> + Send>>;

/// An expansion under way: the walk of the trees under a root, level by level.
struct Expansion {
    store: ObjectStore,
    /// The regions whose contents the call reads.
    allowed: BTreeSet<RegionId>,
    depth: Option<u32>,
    up_to: Option<u64>,
    /// The level of the nodes read now: the root's is 0.
    level: u32,
    /// The objects of this level not read yet: its nodes, and the contents they name.
    current: VecDeque<Named>,
    /// The directories of the next level.
    next: VecDeque<Named>,
    /// Every object named so far, to be sent.
    seen: BTreeSet<Hash>,
    /// In a repository with regions, every node walked so far, with the path it was met
    /// at: a node met at two paths that touch a region is walked at each, as the
    /// namespaces of its files' contents depend on their paths. A node of a directory that
    /// touches no region is walked once, as [`ANYWHERE`].
    walked: BTreeSet<(Hash, Arc<str>)>,
    /// The contents named at a path of a region the call does not read: named missing at
    /// the end, unless met at a path it reads.
    withheld: BTreeSet<Hash>,
    /// The contents to read in the public namespace, or in a region that may fall back to
    /// it, not yet looked for among the withdrawn public copies.
    unchecked: Vec<Hash>,
    /// Those whose public copies are withdrawn; `None` once the repository says it withdrew
    /// none, and nothing more is looked for.
    withdrawn: Option<BTreeSet<Hash>>,
    /// The reads under way, in the order of the answer.
    reads: FuturesOrdered<FrameRead>,
}

impl Expansion {
    /// The frames of the expansion from the tree `root`, at `place`, whose frame `first`
    /// was read, in order.
    fn reads_from(
        mut self,
        root: Hash,
        place: Place,
        first: Option<Vec<u8>>,
    ) -> impl Stream<Item = Result<Item, ConnectError>> + Send {
        if let Place::Dir(path) = &place {
            self.walked.insert((root, Arc::clone(path)));
        }
        let named = Named {
            id: root,
            ty: ObjectType::Tree,
            place,
            send: true,
        };
        let first = self.named(&named, first);
        let failed = first.is_err();
        let rest = stream::unfold((!failed).then_some(self), |state| async move {
            let mut expansion = state?;
            Some(match expansion.next_read().await? {
                Ok(read) => (Ok(read), Some(expansion)),
                Err(error) => (Err(error), None),
            })
        });
        stream::once(
            async move { first.map(|first| first.unwrap_or((root, Namespace::Public, None))) },
        )
        .chain(rest)
    }

    /// The next item of the answer, with what it names noted; none at the end.
    async fn next_read(&mut self) -> Option<Result<Item, ConnectError>> {
        loop {
            if let Err(error) = self.check_withdrawn().await {
                return Some(Err(error));
            }
            while self.reads.len() < READS_AHEAD
                && let Some(named) = self.current.pop_front()
            {
                let ns = match &named.place {
                    Place::In(ns) => ns.clone(),
                    Place::Anywhere | Place::Dir(_) => Namespace::Public,
                };
                let read = if named.ty == ObjectType::Content {
                    let withdrawn = self
                        .withdrawn
                        .as_ref()
                        .is_some_and(|withdrawn| withdrawn.contains(&named.id));
                    self.store.read_in(&ns, named.id, withdrawn)
                } else {
                    self.store.frame_in(&ns, named.id)
                };
                self.reads
                    .push_back(Box::pin(async move { (named, read.await) }));
            }
            if let Some((named, read)) = self.reads.next().await {
                match read
                    .map_err(store_failed)
                    .and_then(|frame| self.named(&named, frame))
                {
                    Ok(None) => continue,
                    Ok(Some(item)) => return Some(Ok(item)),
                    Err(error) => return Some(Err(error)),
                }
            }
            // The level is read whole, and nothing more of it can be named: the next one.
            if self.next.is_empty() {
                // The contents withheld and never met where the call reads them: missing.
                return self
                    .withheld
                    .pop_first()
                    .map(|id| Ok((id, Namespace::Public, None)));
            }
            self.level += 1;
            self.current = std::mem::take(&mut self.next);
        }
    }

    /// Looks for the contents noted since the last look among the withdrawn public copies.
    async fn check_withdrawn(&mut self) -> Result<(), ConnectError> {
        if self.unchecked.is_empty() {
            return Ok(());
        }
        let ids = std::mem::take(&mut self.unchecked);
        if self.withdrawn.is_none() {
            return Ok(());
        }
        match self.store.withdrawn_among(Namespace::PUBLIC, &ids).await? {
            None => self.withdrawn = None,
            Some(found) => {
                if let Some(withdrawn) = &mut self.withdrawn {
                    withdrawn.extend(found);
                }
            }
        }
        Ok(())
    }

    /// Notes the content `id`, to be read in `ns`, to be looked for among the withdrawn
    /// public copies if a read there may find its public copy.
    fn may_withdraw(&mut self, ns: &Namespace, id: Hash) {
        let public = match ns.region() {
            None => true,
            Some(region) => self.store.regions().is_copying(region),
        };
        if public && self.withdrawn.is_some() {
            self.unchecked.push(id);
        }
    }

    /// The item of the answer for `named`, whose frame is `frame`, with what it names noted,
    /// to be read: none for a node walked again and not sent.
    fn named(
        &mut self,
        named: &Named,
        frame: Option<Vec<u8>>,
    ) -> Result<Option<Item>, ConnectError> {
        let ns = match &named.place {
            Place::In(ns) => ns.clone(),
            Place::Anywhere | Place::Dir(_) => Namespace::Public,
        };
        let Some(frame) = frame else {
            return Ok(named.send.then_some((named.id, ns, None)));
        };
        if named.ty != ObjectType::Content {
            self.note(named, &frame)?;
        }
        Ok(named.send.then_some((named.id, ns, Some(frame))))
    }

    /// Notes what the node `named`, whose frame is `frame`, names.
    fn note(&mut self, named: &Named, frame: &[u8]) -> Result<(), ConnectError> {
        let (id, ty) = (named.id, named.ty);
        let (frame, _) = frame::decode(frame).map_err(|error| corrupt(id, &error))?;
        if frame.tag != ty.tag() {
            return Err(corrupt(id, &format!("a frame of tag {}", frame.tag)));
        }
        let bytes = frame.unpack().map_err(|error| corrupt(id, &error))?;
        if let Place::Dir(path) = &named.place {
            return self.note_at(id, ty, path, &bytes);
        }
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
        let up_to = self.up_to;
        let files = node
            .files
            .into_iter()
            .filter(|(_, size)| up_to.is_some_and(|up_to| *size <= up_to))
            .map(|(content, _)| (content, ObjectType::Content));
        // With regions, a node walked at a path that touches one may be met here again:
        // it is walked here once more, as its files are public here, and not sent again.
        let paths = !self.store.regions().is_empty();
        for (named, ty) in shards.chain(dirs).chain(files) {
            let send = if paths && ty != ObjectType::Content {
                if !self.walked.insert((named, Arc::from(ANYWHERE))) {
                    continue;
                }
                check_size(self.walked.len().max(self.seen.len()))?;
                self.seen.insert(named)
            } else {
                if self.seen.contains(&named) {
                    continue;
                }
                check_size(self.seen.len())?;
                // Public here, though perhaps withheld where it was met first.
                self.withheld.remove(&named);
                self.seen.insert(named)
            };
            if ty == ObjectType::Content {
                self.may_withdraw(Namespace::PUBLIC, named);
            }
            let named = Named {
                id: named,
                ty,
                place: Place::Anywhere,
                send,
            };
            if ty == ObjectType::Tree {
                self.next.push_back(named);
            } else {
                self.current.push_back(named);
            }
        }
        Ok(())
    }

    /// Notes what the node `id`, of type `ty`, of the directory at `path`, whose bytes are
    /// `bytes`, names: in a repository with regions.
    fn note_at(
        &mut self,
        id: Hash,
        ty: ObjectType,
        path: &Arc<str>,
        bytes: &[u8],
    ) -> Result<(), ConnectError> {
        let node = named_node(ty, bytes).map_err(|why| corrupt(id, &why))?;
        let deeper = self.depth.is_none_or(|depth| self.level < depth);
        for shard in node.shards {
            self.walk(shard, ObjectType::TreeShard, Arc::clone(path))?;
        }
        if deeper {
            for (name, dir) in node.dirs {
                let inner = joined(path, name.as_str());
                if self.store.regions().touches(&inner) {
                    self.walk(dir, ObjectType::Tree, Arc::from(inner))?;
                } else {
                    // No region at it, around it or inside it: every file below is public,
                    // and the directory is walked once, wherever it is met.
                    self.walk_anywhere(dir)?;
                }
            }
        }
        let Some(up_to) = self.up_to else {
            return Ok(());
        };
        for (name, content, size) in node.files {
            if size > up_to {
                continue;
            }
            let file =
                RepoPath::new(joined(path, name.as_str())).map_err(|why| corrupt(id, &why))?;
            let ns = self.store.regions().namespace_of(&file);
            let reads = ns
                .region()
                .is_none_or(|region| self.allowed.contains(region));
            if !reads {
                if !self.seen.contains(&content) {
                    self.withheld.insert(content);
                }
                continue;
            }
            if self.seen.contains(&content) {
                continue;
            }
            check_size(self.seen.len())?;
            self.seen.insert(content);
            self.withheld.remove(&content);
            self.may_withdraw(&ns, content);
            self.current.push_back(Named {
                id: content,
                ty: ObjectType::Content,
                place: Place::In(ns),
                send: true,
            });
        }
        Ok(())
    }

    /// Notes the node `id`, of type `ty`, of the directory at `path`, to be walked there, if
    /// it was not, and sent, if it was not.
    fn walk(&mut self, id: Hash, ty: ObjectType, path: Arc<str>) -> Result<(), ConnectError> {
        if self.walked.contains(&(id, Arc::clone(&path))) {
            return Ok(());
        }
        check_size(self.walked.len().max(self.seen.len()))?;
        self.walked.insert((id, Arc::clone(&path)));
        let send = self.seen.insert(id);
        let named = Named {
            id,
            ty,
            place: Place::Dir(path),
            send,
        };
        if ty == ObjectType::Tree {
            self.next.push_back(named);
        } else {
            self.current.push_back(named);
        }
        Ok(())
    }
}

impl Expansion {
    /// Notes the root `id` of a directory that touches no region, to be walked once as one
    /// of a repository without regions, if it was not, and sent, if it was not.
    fn walk_anywhere(&mut self, id: Hash) -> Result<(), ConnectError> {
        if !self.walked.insert((id, Arc::from(ANYWHERE))) {
            return Ok(());
        }
        check_size(self.walked.len().max(self.seen.len()))?;
        let send = self.seen.insert(id);
        self.next.push_back(Named {
            id,
            ty: ObjectType::Tree,
            place: Place::Anywhere,
            send,
        });
        Ok(())
    }
}

/// The path a node walked as one of a repository without regions is noted at: no path of
/// a repository starts with `/`.
const ANYWHERE: &str = "/";

/// Fails if `count` objects are as many as an expansion gives.
fn check_size(count: usize) -> Result<(), ConnectError> {
    if count >= MAX_EXPANDED {
        return Err(ConnectError::resource_exhausted(format!(
            "more than {MAX_EXPANDED} objects to expand: read the trees level by level"
        )));
    }
    Ok(())
}

/// The path of the entry `name` of the directory at `dir`, `""` for the root.
fn joined(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}
