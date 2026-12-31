//! The client's side of the service of objects: answers read part by part, every frame
//! checked against what was asked before it is given to the caller.
//!
//! An answer to `Get` must give each id asked once, as a frame or named missing; an answer
//! to `Expand` must give the root, then each object a node it gave names, down to the depth
//! and up to the size asked, each after the node that names it, the trees level by level.
//! Anything else is a [`BadAnswer`], and the answer ends there.
//!
//! Each part of an answer names the namespace its frames were read from: the one a `Get`
//! asked, or, for an `Expand`, the public one or a region it listed, and only for contents
//! and chunks. A part of another namespace is a [`BadAnswer`] too.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use connectrpc::client::{ClientTransport, ServerStream, SharedHttp2Connection};
use connectrpc::{ConnectError, ErrorCode, StreamMessage};
use urd_engine::{Error, MAX_CALL_BYTES, MAX_ITEMS, Refusal, TransportKind};
use urd_proto::objects::v1 as po;
use urd_store::{Namespace, RegionId, StoreError};
use urd_types::Hash;
use urd_types::frame::{self, MAX_PAYLOAD_LEN};
use urd_types::id::TreeId;
use urd_types::object::ObjectType;

use super::{MAX_OBJECT_IDS, node};
use crate::RemoteClient;
use crate::errors::{from_connect, transport};
use crate::wire;

/// About how many bytes of objects a part of an answer gives the caller: a part ends once
/// it holds this many, so it is at most this much and one object more, however much a
/// frame of the server's unpacks to.
const PART_OBJECT_BYTES: usize = 8 << 20;

/// The client of the service of objects of a repository: the same connection, token and
/// timeout as the [`RemoteClient`] it comes from ([`RemoteClient::objects`]).
#[derive(Clone)]
pub struct ObjectsClient {
    remote: RemoteClient,
    client: po::ObjectsClient<SharedHttp2Connection>,
}

impl fmt::Debug for ObjectsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectsClient")
            .field("remote", &self.remote)
            .finish_non_exhaustive()
    }
}

impl RemoteClient {
    /// The client of the service of objects of the same repository, over the same
    /// connection, with the same token and timeout.
    pub fn objects(&self) -> ObjectsClient {
        ObjectsClient {
            client: po::ObjectsClient::new(self.connection(), self.config()),
            remote: self.clone(),
        }
    }
}

/// An object a server gave, checked: its bytes hash to its id.
#[derive(Clone, PartialEq, Eq)]
pub struct Object {
    /// Its id.
    pub id: Hash,
    /// Its type.
    pub ty: ObjectType,
    /// Its bytes.
    pub bytes: Vec<u8>,
    /// The frame it came in, as the server's store holds it, compressed or not: for a
    /// store that keeps it as it came
    /// ([`put_frame`](urd_store::ObjectBackend::put_frame)), or a server that sends it on.
    pub frame: Vec<u8>,
}

impl fmt::Debug for Object {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Object")
            .field("id", &self.id)
            .field("ty", &self.ty)
            .field("len", &self.bytes.len())
            .field("frame_len", &self.frame.len())
            .finish()
    }
}

/// A part of an answer: objects, checked, and ids of objects the repository lacks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Part {
    /// The objects, in the order the server gave them.
    pub objects: Vec<Object>,
    /// Ids asked, or named by a node given, that the repository lacks, in the namespace
    /// they were asked in.
    pub missing: Vec<Hash>,
    /// The namespace its contents and chunks were read from: the public one, or a region's.
    /// Nodes of trees are public, and come in parts of the public namespace.
    pub namespace: Namespace,
}

/// Why a call of the service of objects, or a fetch, failed.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ObjectsError {
    /// The call failed: refused, or the network failed on the way, as for any call of a
    /// repository.
    Remote(Error),
    /// The server gave something other than what was asked: nothing of it was given on.
    BadAnswer(BadAnswer),
    /// The repository lacks these objects, which a fetch needs: the rest was fetched.
    Missing(Vec<Hash>),
    /// The store fetched into failed.
    Store(StoreError),
}

impl fmt::Display for ObjectsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Remote(error) => error.fmt(f),
            Self::BadAnswer(bad) => bad.fmt(f),
            Self::Missing(ids) => match ids.as_slice() {
                [one] => write!(f, "the repository lacks the object {one}"),
                [first, ..] => write!(
                    f,
                    "the repository lacks {} objects, {first} among them",
                    ids.len()
                ),
                [] => f.write_str("the repository lacks objects"),
            },
            Self::Store(error) => write!(f, "the store fetched into failed: {error}"),
        }
    }
}

impl std::error::Error for ObjectsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Remote(error) => Some(error),
            Self::BadAnswer(bad) => Some(bad),
            Self::Store(error) => Some(error),
            Self::Missing(_) => None,
        }
    }
}

/// A frame, or an id, a server gave that is not what was asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadAnswer {
    /// The object it names, when it names one.
    pub id: Option<Hash>,
    /// What is wrong with it.
    pub wrong: Wrong,
}

impl fmt::Display for BadAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.id {
            Some(id) => write!(f, "the server gave a wrong answer for {id}: {}", self.wrong),
            None => write!(f, "the server gave a wrong answer: {}", self.wrong),
        }
    }
}

impl std::error::Error for BadAnswer {}

/// What is wrong with a frame, or an id, a server gave.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Wrong {
    /// Bytes that are no frame, or no id.
    Undecodable(String),
    /// An object that was not asked for, nor named by a node given.
    NotAsked,
    /// An object given, or named missing, twice.
    Repeated,
    /// An object of another type than the node that names it says, or of a type this
    /// version does not know.
    Type,
    /// A payload that does not unpack.
    Payload(String),
    /// Bytes that don't hash to the id.
    Hash,
    /// A node of a tree that does not read as one.
    Node(String),
    /// A node of a level of the trees given after one of a deeper level.
    Order,
    /// An object asked for, or named, that the answer neither gave nor named missing.
    LeftOut,
    /// A part of a namespace the call did not ask for, or an object other than a content
    /// or a chunk in a part of a region's: the region, if it names one.
    Namespace(Option<String>),
}

impl fmt::Display for Wrong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Undecodable(why) => write!(f, "bytes that don't decode: {why}"),
            Self::NotAsked => f.write_str("an object not asked for"),
            Self::Repeated => f.write_str("an object given twice"),
            Self::Type => f.write_str("an object of the wrong type"),
            Self::Payload(why) => write!(f, "a payload that does not unpack: {why}"),
            Self::Hash => f.write_str("bytes that don't hash to the id"),
            Self::Node(why) => write!(f, "a node of a tree that does not read: {why}"),
            Self::Order => f.write_str("a node of the trees out of the order of their levels"),
            Self::LeftOut => f.write_str("an object neither given nor named missing"),
            Self::Namespace(None) => f.write_str("a part of the public namespace not asked for"),
            Self::Namespace(Some(region)) => {
                write!(
                    f,
                    "a part of the region {region:?}, not asked for or not of contents"
                )
            }
        }
    }
}

/// A wrong answer about the object `id`, if it names one.
fn bad(id: Option<Hash>, wrong: Wrong) -> ObjectsError {
    ObjectsError::BadAnswer(BadAnswer { id, wrong })
}

/// The body of an answer's stream.
type Body = <SharedHttp2Connection as ClientTransport>::ResponseBody;

/// An answer of the service of objects, read part by part with [`next`](Self::next).
pub struct Answer {
    stream: ServerStream<Body, po::__buffa::view::FramesView<'static>>,
    expect: Expect,
    /// The namespaces its parts may be of.
    spaces: Spaces,
    timeout: Duration,
    /// The message being given out, the place of its next frame, and its namespace.
    current: Option<(StreamMessage<po::Frames>, usize, Namespace)>,
    /// Whether the answer ended, or failed.
    ended: bool,
    /// Whether the server refused to go on for the size of the answer.
    exhausted: bool,
}

impl fmt::Debug for Answer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Answer")
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

/// The namespaces the parts of an answer may be of.
enum Spaces {
    /// This one alone: that of a `Get`.
    Only(Namespace),
    /// The public one, and these regions: those of an `Expand`.
    Public(Vec<RegionId>),
}

impl Spaces {
    /// The namespace of a part that names `region`, if the answer may hold it.
    fn of(&self, region: Option<&str>) -> Result<Namespace, ObjectsError> {
        let wrong = || bad(None, Wrong::Namespace(region.map(str::to_owned)));
        let ns = match region {
            None => Namespace::Public,
            Some(region) => Namespace::Region(RegionId::new(region).map_err(|_| wrong())?),
        };
        let asked = match (self, &ns) {
            (Self::Only(asked), ns) => asked == ns,
            (Self::Public(_), Namespace::Public) => true,
            (Self::Public(listed), Namespace::Region(region)) => listed.contains(region),
            // The wire names no bubble: a server reads a workspace's bubble for it.
            (Self::Public(_), Namespace::Bubble(_) | Namespace::BubbleRegion(..)) => false,
        };
        if asked { Ok(ns) } else { Err(wrong()) }
    }
}

/// What an answer must give.
enum Expect {
    /// Each id asked, once: whether it was answered.
    Get(BTreeMap<Hash, bool>),
    /// What the nodes given name.
    Expand(Expansion),
}

/// What an expansion has named so far, and what it gave.
struct Expansion {
    depth: Option<u32>,
    up_to: Option<u64>,
    /// Every object named: its type, the level of the first node to name it (its own
    /// level for a node), and whether it was answered.
    named: BTreeMap<Hash, Named>,
    /// The deepest level of a node given.
    level: u32,
}

/// An object an expansion named.
#[derive(Clone, Copy)]
struct Named {
    ty: ObjectType,
    level: u32,
    answered: bool,
}

impl ObjectsClient {
    /// The objects `ids` names, as an answer to read; each id is asked once, at most
    /// [`MAX_OBJECT_IDS`] of them.
    ///
    /// # Errors
    ///
    /// [`ObjectsError::Remote`] if the call fails before its answer starts, or names more
    /// than [`MAX_OBJECT_IDS`] ids, which it refuses before sending.
    pub async fn get(&self, ids: &[Hash]) -> Result<Answer, ObjectsError> {
        self.get_in(Namespace::PUBLIC, ids).await
    }

    /// The objects `ids` names in the namespace `ns`, as an answer to read: as
    /// [`get`](Self::get), whose answer it is in the public namespace. An object the
    /// repository holds in another namespace alone is missing.
    ///
    /// # Errors
    ///
    /// As [`get`](Self::get); a region the repository does not have is refused with
    /// [`Refusal::UnknownRegion`].
    pub async fn get_in(&self, ns: &Namespace, ids: &[Hash]) -> Result<Answer, ObjectsError> {
        check_ids(ids.len())?;
        let mut asked = BTreeMap::new();
        let mut request = po::GetRequest {
            region: wire::region_of(ns),
            ..Default::default()
        };
        for id in ids {
            if asked.insert(*id, false).is_none() {
                request.ids.push(wire::hash_bytes(*id));
            }
        }
        let stream = self
            .remote
            .call(self.client.get_with_options(request, self.remote.options()))
            .await
            .map_err(ObjectsError::Remote)?;
        Ok(self.answer(stream, Expect::Get(asked), Spaces::Only(ns.clone())))
    }

    /// Every node of the trees under `root`, down to `depth` levels of directories below it
    /// (all of them for `None`), with the contents of their files of at most
    /// `contents_up_to` bytes (none for `None`), as an answer to read.
    ///
    /// # Errors
    ///
    /// [`ObjectsError::Remote`] if the call fails before its answer starts: for one, if
    /// `root` is no tree.
    pub async fn expand(
        &self,
        root: TreeId,
        depth: Option<u32>,
        contents_up_to: Option<u64>,
    ) -> Result<Answer, ObjectsError> {
        self.expand_in(root, depth, contents_up_to, &[]).await
    }

    /// As [`expand`](Self::expand), with the contents of the files of `regions` too, read
    /// from their namespaces; the contents of a file of a region not listed are named
    /// missing.
    ///
    /// # Errors
    ///
    /// As [`expand`](Self::expand); a region the repository does not have is refused with
    /// [`Refusal::UnknownRegion`].
    pub async fn expand_in(
        &self,
        root: TreeId,
        depth: Option<u32>,
        contents_up_to: Option<u64>,
        regions: &[RegionId],
    ) -> Result<Answer, ObjectsError> {
        let request = po::ExpandRequest {
            root: wire::id_bytes(root),
            depth,
            contents_up_to,
            regions: regions
                .iter()
                .map(|region| region.as_str().to_owned())
                .collect(),
            ..Default::default()
        };
        let stream = self
            .remote
            .call(
                self.client
                    .expand_with_options(request, self.remote.options()),
            )
            .await
            .map_err(ObjectsError::Remote)?;
        let named = BTreeMap::from([(
            root.hash(),
            Named {
                ty: ObjectType::Tree,
                level: 0,
                answered: false,
            },
        )]);
        Ok(self.answer(
            stream,
            Expect::Expand(Expansion {
                depth,
                up_to: contents_up_to,
                named,
                level: 0,
            }),
            Spaces::Public(regions.to_vec()),
        ))
    }

    /// Which of the objects `ids` names the repository holds, in their order: at most
    /// [`MAX_OBJECT_IDS`] of them.
    ///
    /// # Errors
    ///
    /// [`ObjectsError::Remote`] if the call fails, or names more than [`MAX_OBJECT_IDS`]
    /// ids, which it refuses before sending.
    pub async fn has(&self, ids: &[Hash]) -> Result<Vec<bool>, ObjectsError> {
        self.has_in(Namespace::PUBLIC, ids).await
    }

    /// Which of the objects `ids` names the namespace `ns` holds, in their order: as
    /// [`has`](Self::has), whose answer it is in the public namespace.
    ///
    /// # Errors
    ///
    /// As [`has`](Self::has); a region the repository does not have is refused with
    /// [`Refusal::UnknownRegion`].
    pub async fn has_in(&self, ns: &Namespace, ids: &[Hash]) -> Result<Vec<bool>, ObjectsError> {
        check_ids(ids.len())?;
        let request = po::HasRequest {
            ids: ids.iter().map(|id| wire::hash_bytes(*id)).collect(),
            region: wire::region_of(ns),
            ..Default::default()
        };
        let answer = self
            .remote
            .call(self.client.has_with_options(request, self.remote.options()))
            .await
            .map_err(ObjectsError::Remote)?
            .into_owned();
        if answer.held.len() != ids.len().div_ceil(8) {
            return Err(ObjectsError::Remote(transport(
                TransportKind::Malformed,
                format!("{} bytes of bits for {} ids", answer.held.len(), ids.len()),
            )));
        }
        Ok((0..ids.len())
            .map(|index| answer.held[index / 8] & (1 << (index % 8)) != 0)
            .collect())
    }

    /// Stores the objects of `frames` in the repository: contents, chunks of large
    /// contents, and nodes of lists of file changes, at most
    /// [`MAX_ITEMS`](urd_engine::MAX_ITEMS) of them, of at most
    /// [`MAX_CALL_BYTES`](urd_engine::MAX_CALL_BYTES) in all. The server checks each frame
    /// before it stores any.
    ///
    /// # Errors
    ///
    /// [`ObjectsError::Remote`] if the call fails, or is refused: for one, if a frame is
    /// wrong, or of a tree or a changeset, in which case nothing of it is stored.
    pub async fn put(&self, frames: Vec<Vec<u8>>) -> Result<(), ObjectsError> {
        self.put_in(Namespace::PUBLIC, frames).await
    }

    /// Stores the objects of `frames` in the namespace `ns`: as [`put`](Self::put), which
    /// stores them in the public namespace. Only contents and chunks are stored in a
    /// region's: a frame of a list of file changes is refused there.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put); a region the repository does not have is refused with
    /// [`Refusal::UnknownRegion`].
    pub async fn put_in(&self, ns: &Namespace, frames: Vec<Vec<u8>>) -> Result<(), ObjectsError> {
        if frames.len() > MAX_ITEMS {
            return Err(ObjectsError::Remote(Error::Refused(
                Refusal::TooManyItems {
                    count: frames.len(),
                    max: MAX_ITEMS,
                },
            )));
        }
        let raw: u64 = frames
            .iter()
            .filter_map(|bytes| frame::decode(bytes).ok())
            .map(|(frame, _)| u64::from(frame.raw_len))
            .sum();
        if raw > MAX_CALL_BYTES {
            return Err(ObjectsError::Remote(Error::Refused(
                Refusal::TooManyBytes {
                    bytes: raw,
                    max: MAX_CALL_BYTES,
                },
            )));
        }
        let request = po::PutRequest {
            frames,
            region: wire::region_of(ns),
            ..Default::default()
        };
        self.remote
            .call(self.client.put_with_options(request, self.remote.options()))
            .await
            .map_err(ObjectsError::Remote)?;
        Ok(())
    }

    fn answer(
        &self,
        stream: ServerStream<Body, po::__buffa::view::FramesView<'static>>,
        expect: Expect,
        spaces: Spaces,
    ) -> Answer {
        Answer {
            stream,
            expect,
            spaces,
            timeout: self.remote.timeout(),
            current: None,
            ended: false,
            exhausted: false,
        }
    }
}

/// The refusal of a call that names more ids than a call may.
fn check_ids(n: usize) -> Result<(), ObjectsError> {
    if n > MAX_OBJECT_IDS {
        return Err(ObjectsError::Remote(Error::Refused(
            Refusal::TooManyItems {
                count: n,
                max: MAX_OBJECT_IDS,
            },
        )));
    }
    Ok(())
}

impl Answer {
    /// The next part of the answer, every object of it checked; `None` at its end, once
    /// every object asked for was given or named missing.
    ///
    /// Each message of the server waits at most the client's timeout. After an error, the
    /// answer is over: the next call gives `None`.
    ///
    /// # Errors
    ///
    /// [`ObjectsError::Remote`] if the call fails on the way, [`ObjectsError::BadAnswer`]
    /// if the server gives anything other than what was asked.
    pub async fn next(&mut self) -> Result<Option<Part>, ObjectsError> {
        if self.ended {
            return Ok(None);
        }
        let next = self.read().await;
        if next.is_err() {
            self.ended = true;
        }
        next
    }

    /// Whether the server refused to go on because the answer would hold too many
    /// objects: past [`MAX_EXPANDED`](super::MAX_EXPANDED), for an expansion, after which
    /// the trees are to be read level by level.
    pub fn exhausted(&self) -> bool {
        self.exhausted
    }

    async fn read(&mut self) -> Result<Option<Part>, ObjectsError> {
        loop {
            if let Some((message, at, namespace)) = self.current.take() {
                let mut part = Part {
                    namespace,
                    ..Part::default()
                };
                let mut bytes = 0;
                let mut at = at;
                while bytes < PART_OBJECT_BYTES
                    && let Some(frame) = message.frames().get(at)
                {
                    let object = self.expect.object(frame)?;
                    if !part.namespace.admits(object.ty) {
                        let region = part.namespace.region().map(|r| r.as_str().to_owned());
                        return Err(bad(Some(object.id), Wrong::Namespace(region)));
                    }
                    bytes += object.bytes.len();
                    part.objects.push(object);
                    at += 1;
                }
                if at < message.frames().len() {
                    self.current = Some((message, at, part.namespace.clone()));
                } else {
                    // The ids named missing once the frames before them are given: a node of
                    // the message may name them.
                    for id in message.missing() {
                        let id = wire::hash(id, "missing")
                            .map_err(|why| bad(None, Wrong::Undecodable(why.to_string())))?;
                        self.expect.missing(id)?;
                        part.missing.push(id);
                    }
                }
                return Ok(Some(part));
            }
            let message = match tokio::time::timeout(self.timeout, self.stream.message()).await {
                Ok(Ok(message)) => message,
                Ok(Err(error)) => return Err(self.failed(&error)),
                Err(_) => {
                    return Err(ObjectsError::Remote(transport(
                        TransportKind::TimedOut,
                        format!("no part of the answer within {:?}", self.timeout),
                    )));
                }
            };
            let Some(message) = message else {
                self.ended = true;
                self.expect.complete()?;
                return Ok(None);
            };
            let namespace = self.spaces.of(message.region())?;
            self.current = Some((message, 0, namespace));
        }
    }

    fn failed(&mut self, error: &ConnectError) -> ObjectsError {
        if error.code == ErrorCode::ResourceExhausted {
            self.exhausted = true;
        }
        ObjectsError::Remote(from_connect(error))
    }
}

impl Expect {
    /// Notes the id `id`, named missing.
    fn missing(&mut self, id: Hash) -> Result<(), ObjectsError> {
        let answered = match self {
            Self::Get(asked) => asked.get_mut(&id),
            Self::Expand(expansion) => expansion
                .named
                .get_mut(&id)
                .map(|named| &mut named.answered),
        };
        match answered {
            None => Err(bad(Some(id), Wrong::NotAsked)),
            Some(true) => Err(bad(Some(id), Wrong::Repeated)),
            Some(answered) => {
                *answered = true;
                Ok(())
            }
        }
    }

    /// The object of the frame `bytes`, checked: that it was asked for and not given yet,
    /// that its payload unpacks, and that its bytes hash to its id.
    fn object(&mut self, bytes: &[u8]) -> Result<Object, ObjectsError> {
        let (frame, used) = frame::decode(bytes)
            .map_err(|error| bad(None, Wrong::Undecodable(error.to_string())))?;
        let id = frame.id;
        if used != bytes.len() {
            return Err(bad(
                Some(id),
                Wrong::Undecodable("bytes after the frame".to_owned()),
            ));
        }
        let ty = frame.object_type().ok_or(bad(Some(id), Wrong::Type))?;
        // What was asked first, so that nothing is unpacked of an object not asked for.
        let level = match self {
            Self::Get(asked) => match asked.get_mut(&id) {
                None => return Err(bad(Some(id), Wrong::NotAsked)),
                Some(true) => return Err(bad(Some(id), Wrong::Repeated)),
                Some(answered) => {
                    *answered = true;
                    None
                }
            },
            Self::Expand(expansion) => Some(expansion.take(id, ty)?),
        };
        if frame.raw_len > MAX_PAYLOAD_LEN {
            return Err(bad(Some(id), Wrong::Payload("too large".to_owned())));
        }
        let unpacked = frame
            .unpack()
            .map_err(|error| bad(Some(id), Wrong::Payload(error.to_string())))?;
        if ty.hash(&unpacked) != id {
            return Err(bad(Some(id), Wrong::Hash));
        }
        let object = Object {
            id,
            ty,
            bytes: unpacked.into_owned(),
            frame: bytes.to_vec(),
        };
        if let (Self::Expand(expansion), Some(level)) = (self, level)
            && matches!(ty, ObjectType::Tree | ObjectType::TreeShard)
        {
            expansion.name(&object, level)?;
        }
        Ok(object)
    }

    /// Fails unless every object asked for was given or named missing.
    fn complete(&self) -> Result<(), ObjectsError> {
        let left = match self {
            Self::Get(asked) => asked
                .iter()
                .find(|(_, answered)| !**answered)
                .map(|(id, _)| *id),
            Self::Expand(expansion) => expansion
                .named
                .iter()
                .find(|(_, named)| !named.answered)
                .map(|(id, _)| *id),
        };
        match left {
            Some(id) => Err(bad(Some(id), Wrong::LeftOut)),
            None => Ok(()),
        }
    }
}

impl Expansion {
    /// Takes the object `id`, of type `ty`, as given: it must have been named as an object
    /// of that type, not answered yet, and, for a node, not of a level above the deepest
    /// given. Gives its level.
    fn take(&mut self, id: Hash, ty: ObjectType) -> Result<u32, ObjectsError> {
        let Some(named) = self.named.get_mut(&id) else {
            return Err(bad(Some(id), Wrong::NotAsked));
        };
        if named.answered {
            return Err(bad(Some(id), Wrong::Repeated));
        }
        if named.ty != ty {
            return Err(bad(Some(id), Wrong::Type));
        }
        if ty != ObjectType::Content {
            if named.level < self.level {
                return Err(bad(Some(id), Wrong::Order));
            }
            self.level = named.level;
        }
        named.answered = true;
        Ok(named.level)
    }

    /// Names what the node `object`, of level `level`, names, down to the depth and up to
    /// the size asked.
    fn name(&mut self, object: &Object, level: u32) -> Result<(), ObjectsError> {
        let node =
            node(object.ty, &object.bytes).map_err(|why| bad(Some(object.id), Wrong::Node(why)))?;
        let deeper = self.depth.is_none_or(|depth| level < depth);
        let shards = node
            .shards
            .into_iter()
            .map(|shard| (shard, ObjectType::TreeShard, level));
        let dirs = node
            .dirs
            .into_iter()
            .filter(|_| deeper)
            .map(|dir| (dir, ObjectType::Tree, level + 1));
        let up_to = self.up_to;
        let files = node
            .files
            .into_iter()
            .filter(|(_, size)| up_to.is_some_and(|up_to| *size <= up_to))
            .map(|(content, _)| (content, ObjectType::Content, level));
        for (id, ty, level) in shards.chain(dirs).chain(files) {
            let named = self.named.entry(id).or_insert(Named {
                ty,
                level,
                answered: false,
            });
            if named.ty == ty && !named.answered {
                named.level = named.level.min(level);
            }
        }
        Ok(())
    }
}
