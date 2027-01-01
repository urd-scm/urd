//! What a store knows of a content without reading it: its info (its size and its git blob
//! id), and the alias from that git id to the content. See the [crate
//! documentation](crate#what-a-store-knows-of-a-content) for the records and their rules.

use std::error::Error;
use std::fmt;

use urd_git::oid::{Hasher, Kind, Oid};
use urd_store::{Namespace, ObjectBackend, ObjectBackendExt, StoreError};
use urd_types::Hash;
use urd_types::cbor::{self, DecodeError, Value};
use urd_types::id::ContentId;
use urd_types::object::ObjectType;

/// What the key of the info of a content starts with: the 32 bytes of its id follow.
pub const INFO_PREFIX: &[u8] = b"content/info/1/";

/// What the key of the alias of a git blob id starts with: the 20 bytes of the id follow.
pub const ALIAS_PREFIX: &[u8] = b"content/git/1/";

/// What the keys of the records of the contents of a region start with: the region's id
/// follows, then `/`, then [`INFO_PREFIX`] or [`ALIAS_PREFIX`] without their `content/`. The
/// store's prefix of the records of a region ([`urd_store::REGION_RECORDS_PREFIX`]), so that
/// they go with the region when it is dropped.
pub const REGION_PREFIX: &[u8] = urd_store::REGION_RECORDS_PREFIX;

/// The pieces the one pass over a content reads: each is hashed by both hashes while it is
/// in the cache.
const PIECE: usize = 64 << 10;

/// The length of a git blob id, in bytes.
const GIT_LEN: usize = 20;

/// What a store knows of a content without reading it, from its record: the content's info.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ContentInfo {
    /// The length of the content, in bytes.
    pub size: u64,
    /// The id git gives a blob of the content's bytes: `None` when SHA-1's detection of
    /// collision attacks refuses them, as git does (see [`urd_git::oid`]).
    pub git: Option<Oid>,
}

impl ContentInfo {
    /// The id of the content whose bytes are `bytes`, and its info: the length and both ids
    /// in one pass over the bytes.
    ///
    /// The id is the plain BLAKE3 of the bytes, which is how
    /// [`ContentId::of`](urd_types::id::Id::of) names contents: computed here piece by
    /// piece, with the git id beside it, so that a large content is read once, not twice.
    pub fn of(bytes: &[u8]) -> (ContentId, Self) {
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let mut blake = blake3::Hasher::new();
        let mut git = Hasher::new(Kind::Blob, size);
        for piece in bytes.chunks(PIECE) {
            blake.update(piece);
            git.update(piece);
        }
        let id = ContentId::from_hash(Hash::from_bytes(*blake.finalize().as_bytes()));
        // Every byte said was fed: the one refusal left is a collision attack.
        let git = git.finish().ok();
        (id, Self { size, git })
    }

    /// The bytes of the info: canonical CBOR, the map `{0: size, 1: git blob id}`, field 1
    /// left out when there is no git id.
    ///
    /// ```
    /// use urd_derive::ContentInfo;
    ///
    /// assert_eq!(ContentInfo { size: 6, git: None }.to_bytes(), [0xa1, 0x00, 0x06]);
    /// ```
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut fields = vec![(0, Value::Unsigned(self.size))];
        if let Some(git) = self.git {
            fields.push((1, Value::Bytes(git.as_bytes().to_vec())));
        }
        match cbor::encode(&Value::Map(fields)) {
            Ok(bytes) => bytes,
            // A map of two fields in increasing order, one level deep.
            Err(error) => unreachable!("an info does not encode: {error}"),
        }
    }

    /// The info whose bytes are `bytes`, the value of the record `key`: the reverse of
    /// [`to_bytes`](Self::to_bytes). The fields this version knows are read in order, then
    /// anything left is unknown.
    ///
    /// # Errors
    ///
    /// A [`RecordError`] naming `key` if `bytes` are not exactly what
    /// [`to_bytes`](Self::to_bytes) writes for an info.
    pub fn decode(key: &[u8], bytes: &[u8]) -> Result<Self, RecordError> {
        let mut fields = Fields::decode(key, bytes)?;
        let size = match fields.take(0) {
            Some(Value::Unsigned(size)) => size,
            Some(_) => return Err(fields.error(RecordProblem::Malformed(0))),
            None => return Err(fields.error(RecordProblem::MissingField(0))),
        };
        let git = match fields.take(1) {
            None => None,
            Some(Value::Bytes(bytes)) => match <[u8; GIT_LEN]>::try_from(bytes) {
                Ok(sha1) => Some(Oid::from_sha1(sha1)),
                Err(_) => return Err(fields.error(RecordProblem::Malformed(1))),
            },
            Some(_) => return Err(fields.error(RecordProblem::Malformed(1))),
        };
        fields.finish()?;
        Ok(Self { size, git })
    }
}

/// The key of the info of `content`: [`INFO_PREFIX`], then the 32 bytes of its id.
pub fn info_key(content: ContentId) -> Vec<u8> {
    [INFO_PREFIX, content.hash().as_bytes()].concat()
}

/// The key of the alias of the git blob id `blob`: [`ALIAS_PREFIX`], then its 20 bytes.
pub fn alias_key(blob: Oid) -> Vec<u8> {
    [ALIAS_PREFIX, blob.as_bytes()].concat()
}

/// The key of the info of `content` in the namespace `ns`: [`info_key`] in the public
/// namespace; in a region's, [`REGION_PREFIX`], the region's id, `/info/1/`, then the 32
/// bytes of the id.
pub fn info_key_in(ns: &Namespace, content: ContentId) -> Vec<u8> {
    match ns.region() {
        None => info_key(content),
        Some(region) => key_in(region, &INFO_PREFIX[8..], content.hash().as_bytes()),
    }
}

/// The key of the alias of the git blob id `blob` in the namespace `ns`: [`alias_key`] in
/// the public namespace; in a region's, [`REGION_PREFIX`], the region's id, `/git/1/`, then
/// its 20 bytes.
pub fn alias_key_in(ns: &Namespace, blob: Oid) -> Vec<u8> {
    match ns.region() {
        None => alias_key(blob),
        Some(region) => key_in(region, &ALIAS_PREFIX[8..], blob.as_bytes()),
    }
}

/// The key of a record of `region`: [`REGION_PREFIX`], its id, `/`, `table`, `id`.
fn key_in(region: &urd_store::RegionId, table: &[u8], id: &[u8]) -> Vec<u8> {
    [&urd_store::region_records_prefix(region)[..], table, id].concat()
}

/// The value of an alias to `content`: the 32 bytes of its id.
pub fn encode_alias(content: ContentId) -> Vec<u8> {
    content.hash().as_bytes().to_vec()
}

/// The content an alias names, from `bytes`, the value of the record `key`: the reverse of
/// [`encode_alias`].
///
/// # Errors
///
/// A [`RecordError`] naming `key` if `bytes` are not 32 bytes long.
pub fn decode_alias(key: &[u8], bytes: &[u8]) -> Result<ContentId, RecordError> {
    match <[u8; Hash::LEN]>::try_from(bytes) {
        Ok(id) => Ok(ContentId::from_hash(Hash::from_bytes(id))),
        Err(_) => Err(RecordError {
            key: key.to_vec(),
            problem: RecordProblem::WrongLength(bytes.len()),
        }),
    }
}

/// The info of `content`, from its record alone: `None` if it has none. Reads one record,
/// never the content.
///
/// # Errors
///
/// [`ContentError::Store`] if the store fails, [`ContentError::Record`] if the record does
/// not decode.
pub async fn content_info<B: ObjectBackend>(
    store: &B,
    content: ContentId,
) -> Result<Option<ContentInfo>, ContentError> {
    content_info_in(store, Namespace::PUBLIC, content).await
}

/// The info of `content` in the namespace `ns`, from its record alone: as [`content_info`],
/// whose answer it is in the public namespace.
///
/// # Errors
///
/// Those of [`content_info`].
pub async fn content_info_in<B: ObjectBackend>(
    store: &B,
    ns: &Namespace,
    content: ContentId,
) -> Result<Option<ContentInfo>, ContentError> {
    let key = info_key_in(ns, content);
    match store.record(&key).await.map_err(ContentError::Store)? {
        None => Ok(None),
        Some(bytes) => ContentInfo::decode(&key, &bytes)
            .map(Some)
            .map_err(ContentError::Record),
    }
}

/// The info of `content`: from its record, or, if it has none, from its bytes, read once,
/// with its info and its alias written on the way ([`heal_info`]). `None` only if the store
/// does not hold the content.
///
/// # Errors
///
/// Those of [`content_info`] and [`heal_info`].
pub async fn healed_info<B: ObjectBackend>(
    store: &B,
    content: ContentId,
) -> Result<Option<ContentInfo>, ContentError> {
    healed_info_in(store, Namespace::PUBLIC, content).await
}

/// The info of `content` in the namespace `ns`: as [`healed_info`], whose answer it is in
/// the public namespace. `None` only if the store does not hold the content in `ns`.
///
/// # Errors
///
/// Those of [`healed_info`].
pub async fn healed_info_in<B: ObjectBackend>(
    store: &B,
    ns: &Namespace,
    content: ContentId,
) -> Result<Option<ContentInfo>, ContentError> {
    match content_info_in(store, ns, content).await? {
        Some(info) => Ok(Some(info)),
        None => heal_info_in(store, ns, content).await,
    }
}

/// Reads `content`, which has no info, whole and once, and writes its info, then its alias:
/// what a put stopped before its records leaves undone. Gives its info, or `None` if the
/// store does not hold it (then nothing is written).
///
/// An alias that another content holds stays with it: the info is what is healed here, and
/// [`put_content`] is what says that two contents share a git id.
///
/// # Errors
///
/// [`ContentError::Store`] if the store fails; [`ContentError::WrongBytes`] if the store
/// gives the bytes of another content (then nothing is written);
/// [`ContentError::WrongInfo`] if another info was written for it meanwhile, and
/// [`ContentError::Record`] if a record in the way does not decode.
pub async fn heal_info<B: ObjectBackend>(
    store: &B,
    content: ContentId,
) -> Result<Option<ContentInfo>, ContentError> {
    heal_info_in(store, Namespace::PUBLIC, content).await
}

/// Reads `content` in the namespace `ns`, which has no info there, and writes its info,
/// then its alias, there: as [`heal_info`], whose work it is in the public namespace.
///
/// # Errors
///
/// Those of [`heal_info`].
pub async fn heal_info_in<B: ObjectBackend>(
    store: &B,
    ns: &Namespace,
    content: ContentId,
) -> Result<Option<ContentInfo>, ContentError> {
    let Some(bytes) = store
        .get_content_in(ns, content)
        .await
        .map_err(ContentError::Store)?
    else {
        return Ok(None);
    };
    let (found, info) = ContentInfo::of(&bytes);
    drop(bytes);
    if found != content {
        return Err(ContentError::WrongBytes { content, found });
    }
    write_info(store, ns, content, info).await?;
    if let Some(blob) = info.git {
        match write_alias(store, ns, blob, content).await {
            Ok(()) | Err(ContentError::GitCollision { .. }) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(Some(info))
}

/// The content that the git blob id `blob` names, from its alias: `None` if it has none.
/// Reads one record.
///
/// A content stored without its records has no alias yet: it is found once a put or a
/// healing wrote them.
///
/// # Errors
///
/// [`ContentError::Store`] if the store fails, [`ContentError::Record`] if the record does
/// not decode.
pub async fn blob_content<B: ObjectBackend>(
    store: &B,
    blob: Oid,
) -> Result<Option<ContentId>, ContentError> {
    blob_content_in(store, Namespace::PUBLIC, blob).await
}

/// The content that the git blob id `blob` names in the namespace `ns`, from its alias
/// there: as [`blob_content`], whose answer it is in the public namespace.
///
/// # Errors
///
/// Those of [`blob_content`].
pub async fn blob_content_in<B: ObjectBackend>(
    store: &B,
    ns: &Namespace,
    blob: Oid,
) -> Result<Option<ContentId>, ContentError> {
    let key = alias_key_in(ns, blob);
    match store.record(&key).await.map_err(ContentError::Store)? {
        None => Ok(None),
        Some(bytes) => decode_alias(&key, &bytes)
            .map(Some)
            .map_err(ContentError::Record),
    }
}

/// Puts the content `bytes` with its records, and gives its id: the content, then its info,
/// then its alias, each written once the one before is durable, and only what is missing.
/// Put again, the content is found with its records, and nothing is written.
///
/// It is the steps of [`ContentPut`], one after the other.
///
/// # Errors
///
/// [`ContentError::Store`] if the store fails: then some of the three may be written, in
/// their order, and putting again finishes. [`ContentError::GitCollision`] if another
/// content holds the alias of its git id: the content is stored with its info all the same,
/// and the alias stays with the other. [`ContentError::WrongInfo`] if the store holds
/// another info for it, and [`ContentError::Record`] if a record does not decode.
pub async fn put_content<B: ObjectBackend>(
    store: &B,
    bytes: Vec<u8>,
) -> Result<ContentId, ContentError> {
    put_content_in(store, Namespace::PUBLIC, bytes).await
}

/// Puts the content `bytes` with its records in the namespace `ns`: as [`put_content`],
/// whose work it is in the public namespace.
///
/// # Errors
///
/// Those of [`put_content`].
pub async fn put_content_in<B: ObjectBackend>(
    store: &B,
    ns: &Namespace,
    bytes: Vec<u8>,
) -> Result<ContentId, ContentError> {
    let mut put = ContentPut::read_in(store, ns, bytes, None).await?;
    put.put_object(store).await?;
    put.put_info(store).await?;
    put.put_alias(store).await?;
    Ok(put.id())
}

/// A content on its way into a store with its records: what [`put_content`] does, cut into
/// steps, so that a caller that puts many contents at once can join each step over all of
/// them, and a store that groups its writes makes a few of them, not one per content.
///
/// [`read`](Self::read) computes the content's id and info and reads what its records hold;
/// then [`put_object`](Self::put_object), [`put_info`](Self::put_info) and
/// [`put_alias`](Self::put_alias) write what is missing. The order of the rules is the
/// caller's to keep: each step starts once the step before ended, for every content.
#[derive(Debug)]
pub struct ContentPut {
    /// The namespace it is put in, and its records written in.
    ns: Namespace,
    id: ContentId,
    info: ContentInfo,
    /// The bytes, until they are put: none when the content has its info, which says it is
    /// stored.
    bytes: Option<Vec<u8>>,
    /// A frame of the content as another store holds it, given with it: put with the
    /// bytes, for a store that keeps such a frame rather than compress the content again.
    frame: Option<Vec<u8>>,
    info_missing: bool,
    alias_missing: bool,
    /// Another content that the alias of its git id names, as read.
    holder: Option<ContentId>,
}

impl ContentPut {
    /// Computes the id and the info of the content `bytes`, in one pass, and reads its info
    /// and, if that is there, its alias: what is missing is what the next steps write. An
    /// alias found to name another content is said by [`put_alias`](Self::put_alias), so
    /// that the steps of the other contents of a call go on.
    ///
    /// # Errors
    ///
    /// [`ContentError::Store`] if the store fails; [`ContentError::WrongInfo`] if the store
    /// holds another info for the content; [`ContentError::Record`] if a record does not
    /// decode.
    pub async fn read<B: ObjectBackend>(store: &B, bytes: Vec<u8>) -> Result<Self, ContentError> {
        Self::read_framed(store, bytes, None).await
    }

    /// As [`read`](Self::read), for a content given with `frame`, a frame of it as another
    /// store holds it (see [`urd_types::frame`]): [`put_object`](Self::put_object) gives the
    /// store both ([`ObjectBackend::put_frame`]), and a store that keeps frames may keep this
    /// one as it came, once it has checked it, rather than compress the content again.
    ///
    /// # Errors
    ///
    /// As [`read`](Self::read).
    pub async fn read_framed<B: ObjectBackend>(
        store: &B,
        bytes: Vec<u8>,
        frame: Option<Vec<u8>>,
    ) -> Result<Self, ContentError> {
        Self::read_in(store, Namespace::PUBLIC, bytes, frame).await
    }

    /// As [`read_framed`](Self::read_framed), for a content put in the namespace `ns`: its
    /// records are read there, and the next steps write the content and its records there.
    /// The records of a namespace say what that namespace holds, and no other: the same
    /// bytes put in two namespaces are put, with their records, in each.
    ///
    /// # Errors
    ///
    /// As [`read`](Self::read).
    pub async fn read_in<B: ObjectBackend>(
        store: &B,
        ns: &Namespace,
        bytes: Vec<u8>,
        frame: Option<Vec<u8>>,
    ) -> Result<Self, ContentError> {
        let (id, info) = ContentInfo::of(&bytes);
        let mut put = Self {
            ns: ns.clone(),
            id,
            info,
            bytes: None,
            frame: None,
            info_missing: false,
            alias_missing: false,
            holder: None,
        };
        match content_info_in(store, ns, id).await? {
            None => {
                put.bytes = Some(bytes);
                put.frame = frame;
                put.info_missing = true;
                put.alias_missing = info.git.is_some();
            }
            Some(stored) if stored != info => {
                return Err(ContentError::WrongInfo {
                    content: id,
                    stored,
                    actual: info,
                });
            }
            // The info names only a stored content: only its alias may be missing.
            Some(_) => {
                if let Some(blob) = info.git {
                    match blob_content_in(store, ns, blob).await? {
                        None => put.alias_missing = true,
                        Some(holder) if holder == id => {}
                        Some(holder) => put.holder = Some(holder),
                    }
                }
            }
        }
        Ok(put)
    }

    /// As [`read_in`](Self::read_in), for a content whose caller read that `ns` holds no
    /// info of it, in one read for many: nothing is read again, and the next steps write
    /// the content, its info and the alias of its git id. A record another writer set
    /// meanwhile is found the same when set again.
    pub fn absent_in(ns: &Namespace, bytes: Vec<u8>) -> Self {
        let (id, info) = ContentInfo::of(&bytes);
        Self {
            ns: ns.clone(),
            id,
            info,
            bytes: Some(bytes),
            frame: None,
            info_missing: true,
            alias_missing: info.git.is_some(),
            holder: None,
        }
    }

    /// The id of the content.
    pub fn id(&self) -> ContentId {
        self.id
    }

    /// The info of the content, from its bytes.
    pub fn info(&self) -> ContentInfo {
        self.info
    }

    /// Puts the content, unless its info says it is stored. Its bytes are given to the store
    /// and not kept: a step is done once.
    ///
    /// # Errors
    ///
    /// [`ContentError::Store`] if the store fails.
    pub async fn put_object<B: ObjectBackend>(&mut self, store: &B) -> Result<(), ContentError> {
        if let Some(bytes) = self.bytes.take() {
            let (ns, id) = (&self.ns, self.id.hash());
            let put = match self.frame.take() {
                Some(frame) => {
                    store
                        .put_frame_in(ns, ObjectType::Content, id, bytes, frame)
                        .await
                }
                None => store.put_in(ns, ObjectType::Content, id, bytes).await,
            };
            put.map_err(ContentError::Store)?;
        }
        Ok(())
    }

    /// Writes the info of the content, if it had none: once the content is durable.
    ///
    /// # Errors
    ///
    /// [`ContentError::Store`] if the store fails; [`ContentError::WrongInfo`] if another
    /// info was written for the content meanwhile.
    pub async fn put_info<B: ObjectBackend>(&self, store: &B) -> Result<(), ContentError> {
        if self.info_missing {
            write_info(store, &self.ns, self.id, self.info).await?;
        }
        Ok(())
    }

    /// Writes the alias of the git id of the content, if it had none: once its info is
    /// durable.
    ///
    /// # Errors
    ///
    /// [`ContentError::Store`] if the store fails; [`ContentError::GitCollision`] if
    /// another content holds the alias, found now or by [`read`](Self::read).
    pub async fn put_alias<B: ObjectBackend>(&self, store: &B) -> Result<(), ContentError> {
        let Some(blob) = self.info.git else {
            return Ok(());
        };
        if let Some(holder) = self.holder {
            return Err(ContentError::GitCollision {
                blob,
                holder,
                content: self.id,
            });
        }
        if self.alias_missing {
            write_alias(store, &self.ns, blob, self.id).await?;
        }
        Ok(())
    }

    /// The record of its info, `(key, value)`, if it had none: what
    /// [`put_info`](Self::put_info) sets, for a caller that sets the records of many
    /// contents, and others, in one call of [`ObjectBackend::set_records`], once the
    /// contents are durable.
    pub fn info_record(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        self.info_missing
            .then(|| (info_key_in(&self.ns, self.id), self.info.to_bytes()))
    }

    /// The record of the alias of its git id, `(key, value)`, if it had none and no other
    /// content holds it: what [`put_alias`](Self::put_alias) sets, for a caller that sets
    /// it in one call of [`ObjectBackend::set_records`] with others, after its info in the
    /// same call, which makes them durable in their order.
    pub fn alias_record(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        let blob = self.info.git?;
        (self.alias_missing && self.holder.is_none())
            .then(|| (alias_key_in(&self.ns, blob), encode_alias(self.id)))
    }

    /// What a conflict on the record `key`, which holds `existing`, means for this
    /// content, as [`put_info`](Self::put_info) and [`put_alias`](Self::put_alias) say it:
    /// [`ContentError::WrongInfo`] on its info's key, [`ContentError::GitCollision`] on
    /// its alias's; `None` on a key of neither.
    pub fn conflict(&self, key: &[u8], existing: &[u8]) -> Option<ContentError> {
        if key == info_key_in(&self.ns, self.id) {
            return Some(match ContentInfo::decode(key, existing) {
                Ok(stored) => ContentError::WrongInfo {
                    content: self.id,
                    stored,
                    actual: self.info,
                },
                Err(error) => ContentError::Record(error),
            });
        }
        let blob = self.info.git?;
        (key == alias_key_in(&self.ns, blob)).then(|| match decode_alias(key, existing) {
            Ok(holder) => ContentError::GitCollision {
                blob,
                holder,
                content: self.id,
            },
            Err(error) => ContentError::Record(error),
        })
    }
}

/// Sets the record of the info `info` of `content`.
async fn write_info<B: ObjectBackend>(
    store: &B,
    ns: &Namespace,
    content: ContentId,
    info: ContentInfo,
) -> Result<(), ContentError> {
    match store
        .set_record(info_key_in(ns, content), info.to_bytes())
        .await
    {
        Ok(_) => Ok(()),
        Err(StoreError::RecordConflict { key, existing }) => {
            let stored = ContentInfo::decode(&key, &existing).map_err(ContentError::Record)?;
            Err(ContentError::WrongInfo {
                content,
                stored,
                actual: info,
            })
        }
        Err(error) => Err(ContentError::Store(error)),
    }
}

/// Sets the record of the alias of `blob` to `content`.
async fn write_alias<B: ObjectBackend>(
    store: &B,
    ns: &Namespace,
    blob: Oid,
    content: ContentId,
) -> Result<(), ContentError> {
    match store
        .set_record(alias_key_in(ns, blob), encode_alias(content))
        .await
    {
        Ok(_) => Ok(()),
        Err(StoreError::RecordConflict { key, existing }) => {
            let holder = decode_alias(&key, &existing).map_err(ContentError::Record)?;
            Err(ContentError::GitCollision {
                blob,
                holder,
                content,
            })
        }
        Err(error) => Err(ContentError::Store(error)),
    }
}

/// Why a record of a content, or its content, could not be read or written.
///
/// - [`Store`](Self::Store): the store failed. Worth a retry: every write here can be done
///   again.
/// - [`Record`](Self::Record), [`WrongInfo`](Self::WrongInfo),
///   [`WrongBytes`](Self::WrongBytes): something stored is wrong. A retry will not help.
/// - [`GitCollision`](Self::GitCollision): two contents have one git blob id.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ContentError {
    /// The store failed, with this error.
    Store(StoreError),
    /// A record's bytes are not what it holds.
    Record(RecordError),
    /// The store holds an info for `content` that its bytes contradict: two computations of
    /// one fact disagree, which is a bug or damage. The info stored stays.
    WrongInfo {
        /// The content.
        content: ContentId,
        /// The info the store holds.
        stored: ContentInfo,
        /// The info its bytes give.
        actual: ContentInfo,
    },
    /// The store gave, for `content`, the bytes of another content, `found`.
    WrongBytes {
        /// The content asked for.
        content: ContentId,
        /// The id of the bytes the store gave.
        found: ContentId,
    },
    /// Two contents have the git blob id `blob`: SHA-1 is broken there, past its detection
    /// of collision attacks. The alias of `blob` names `holder`, and stays; `content` is
    /// stored with its info, and has no alias.
    GitCollision {
        /// The git blob id.
        blob: Oid,
        /// The content its alias names: the first one put.
        holder: ContentId,
        /// The other content.
        content: ContentId,
    },
}

impl fmt::Display for ContentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => error.fmt(f),
            Self::Record(error) => error.fmt(f),
            Self::WrongInfo {
                content,
                stored,
                actual,
            } => write!(
                f,
                "the info of contents {content} says {}, but their bytes give {}",
                Shown(stored),
                Shown(actual)
            ),
            Self::WrongBytes { content, found } => write!(
                f,
                "the store gave, for contents {content}, the bytes of contents {found}"
            ),
            Self::GitCollision {
                blob,
                holder,
                content,
            } => write!(
                f,
                "contents {holder} and {content} have the same git blob id, {blob}: its alias \
                 stays with the first"
            ),
        }
    }
}

impl Error for ContentError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Record(error) => Some(error),
            Self::WrongInfo { .. } | Self::WrongBytes { .. } | Self::GitCollision { .. } => None,
        }
    }
}

/// An info in a message.
struct Shown<'a>(&'a ContentInfo);

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.git {
            Some(git) => write!(f, "{} bytes, git blob {git}", self.0.size),
            None => write!(f, "{} bytes, no git blob id", self.0.size),
        }
    }
}

/// A record of a content whose bytes are not what it holds: its key, and what is wrong.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordError {
    /// The key of the record.
    pub key: Vec<u8>,
    /// What is wrong with its value.
    pub problem: RecordProblem,
}

/// What is wrong with the value of a record of a content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordProblem {
    /// The bytes of an info are not canonical CBOR.
    Cbor(DecodeError),
    /// An info is not a map.
    NotAMap,
    /// An info has a field that this version does not know.
    UnknownField(u64),
    /// A field of an info that must be there is not.
    MissingField(u64),
    /// A field of an info is not of its type: a size that is not an unsigned integer, a git
    /// id that is not 20 bytes.
    Malformed(u64),
    /// An alias is not the 32 bytes of an id: its length.
    WrongLength(usize),
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the value of record \"{}\" ", self.key.escape_ascii())?;
        match self.problem {
            RecordProblem::Cbor(error) => write!(f, "is not canonical CBOR: {error}"),
            RecordProblem::NotAMap => f.write_str("is not a map"),
            RecordProblem::UnknownField(key) => write!(f, "has an unknown field, {key}"),
            RecordProblem::MissingField(key) => write!(f, "lacks its field {key}"),
            RecordProblem::Malformed(key) => write!(f, "has a field {key} of the wrong type"),
            RecordProblem::WrongLength(len) => {
                write!(f, "is {len} bytes long, not the {} of an id", Hash::LEN)
            }
        }
    }
}

impl Error for RecordError {}

/// The fields of a map being decoded, taken one at a time in increasing order.
struct Fields<'a> {
    key: &'a [u8],
    fields: std::iter::Peekable<std::vec::IntoIter<(u64, Value)>>,
}

impl<'a> Fields<'a> {
    fn decode(key: &'a [u8], bytes: &[u8]) -> Result<Self, RecordError> {
        let error = |problem| RecordError {
            key: key.to_vec(),
            problem,
        };
        match cbor::decode(bytes) {
            Ok(Value::Map(fields)) => Ok(Self {
                key,
                fields: fields.into_iter().peekable(),
            }),
            Ok(_) => Err(error(RecordProblem::NotAMap)),
            Err(cbor) => Err(error(RecordProblem::Cbor(cbor))),
        }
    }

    fn error(&self, problem: RecordProblem) -> RecordError {
        RecordError {
            key: self.key.to_vec(),
            problem,
        }
    }

    /// The field `n`, if the map has it. Keys are strictly increasing in canonical CBOR, so
    /// a key below `n` that was not taken is unknown, and is found by [`finish`].
    fn take(&mut self, n: u64) -> Option<Value> {
        let (key, _) = self.fields.peek()?;
        if *key != n {
            return None;
        }
        self.fields.next().map(|(_, value)| value)
    }

    /// Fails if a field was not taken: a key this version does not know.
    fn finish(&mut self) -> Result<(), RecordError> {
        match self.fields.next() {
            None => Ok(()),
            Some((key, _)) => Err(self.error(RecordProblem::UnknownField(key))),
        }
    }
}
