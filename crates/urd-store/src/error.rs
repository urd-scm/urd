//! The one error type of every store.

use std::error::Error;
use std::fmt;
use std::sync::Arc;

use urd_types::Hash;
use urd_types::object::{ObjectError, ObjectType};

use crate::{BubbleId, RegionId};

/// Why a store did not do what it was asked.
///
/// The variants fall in two groups, so that a caller can tell "you asked for something
/// wrong" from "the store is in trouble":
///
/// - **Refusals**: the call broke a rule of the store ([`WrongId`](Self::WrongId),
///   [`ObjectTooLong`](Self::ObjectTooLong), [`InvalidKey`](Self::InvalidKey),
///   [`ValueTooLong`](Self::ValueTooLong), [`RecordConflict`](Self::RecordConflict),
///   [`TooManyKeys`](Self::TooManyKeys), [`NotInRegion`](Self::NotInRegion),
///   [`NoRegions`](Self::NoRegions), [`NoBubbles`](Self::NoBubbles),
///   [`InTrash`](Self::InTrash), [`BeingRemoved`](Self::BeingRemoved)).
///   Nothing happened, and asking again gives the same refusal.
///   [`is_refusal`](Self::is_refusal) is true for these, and only these.
/// - **A failure** of the store itself ([`Failed`](Self::Failed)): a disk, a network. The
///   call may or may not have happened, never in part, and doing it again is safe.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum StoreError {
    /// `put` was given bytes that, under the type given, hash to another id than the one
    /// given.
    WrongId {
        /// The type given.
        ty: ObjectType,
        /// The id given.
        given: Hash,
        /// The id the bytes have under that type.
        actual: Hash,
    },
    /// `put` was given an object longer than
    /// [`MAX_PAYLOAD_LEN`](urd_types::frame::MAX_PAYLOAD_LEN).
    ObjectTooLong {
        /// The type given.
        ty: ObjectType,
        /// The id given.
        id: Hash,
        /// The length of the object, in bytes.
        len: usize,
    },
    /// A record key that is empty or longer than [`MAX_KEY_LEN`](crate::MAX_KEY_LEN).
    InvalidKey {
        /// The length of the key, in bytes.
        len: usize,
    },
    /// A record value longer than [`MAX_VALUE_LEN`](crate::MAX_VALUE_LEN).
    ValueTooLong {
        /// The key.
        key: Vec<u8>,
        /// The length of the value, in bytes.
        len: usize,
    },
    /// `set_record` on a key that holds another value. Records are set once: two values
    /// for one key mean that two computations of the same fact disagree.
    RecordConflict {
        /// The key.
        key: Vec<u8>,
        /// The value the key already holds, which stays.
        existing: Vec<u8>,
    },
    /// [`records`](crate::ObjectBackend::records) was given more keys than
    /// [`MAX_RECORDS_READ`](crate::MAX_RECORDS_READ).
    TooManyKeys {
        /// The number of keys given.
        count: usize,
        /// The most one call reads.
        max: usize,
    },
    /// An object of a type that lives only in the public namespace (anything but the bytes
    /// of files and their conflicts: see [`Namespace::admits`](crate::Namespace::admits)),
    /// put in a region's.
    NotInRegion {
        /// The type given.
        ty: ObjectType,
        /// The id given.
        id: Hash,
        /// The region.
        region: RegionId,
    },
    /// A call in the namespace of a region, to a store that keeps no regions.
    NoRegions {
        /// The region.
        region: RegionId,
    },
    /// A call in a namespace of a bubble, to a store that keeps no bubbles.
    NoBubbles {
        /// The bubble.
        bubble: BubbleId,
    },
    /// A call in a namespace of a bubble that is in the trash
    /// ([`ObjectBackend::drop_bubbles`](crate::ObjectBackend::drop_bubbles)): nothing is
    /// read from it nor put in it until it is restored.
    InTrash {
        /// The bubble.
        bubble: BubbleId,
    },
    /// A restore of a bubble whose removal from the trash began
    /// ([`ObjectBackend::remove_bubbles`](crate::ObjectBackend::remove_bubbles)) and was
    /// stopped: part of it may be gone, so it is never brought back. A removal again
    /// finishes it.
    BeingRemoved {
        /// The bubble.
        bubble: BubbleId,
    },
    /// The id names an object of another type than the one asked for.
    WrongType {
        /// The id.
        id: Hash,
        /// The type asked for.
        expected: ObjectType,
        /// The type of the object the store holds.
        found: ObjectType,
    },
    /// The id names an object of the type asked for, whose bytes don't decode as one.
    Undecodable {
        /// The id.
        id: Hash,
        /// The type.
        ty: ObjectType,
        /// Why the bytes don't decode.
        error: ObjectError,
    },
    /// The store failed: its disk, its network, or anything else below it. The cause says
    /// what.
    Failed(Arc<dyn Error + Send + Sync + 'static>),
}

impl StoreError {
    /// A [failure](Self::Failed) of the store, caused by `cause`.
    pub fn failed(cause: impl Into<Box<dyn Error + Send + Sync + 'static>>) -> Self {
        Self::Failed(Arc::from(cause.into()))
    }

    /// Whether the call was refused for breaking a rule of the store: then nothing
    /// happened, and asking again gives the same refusal. False for a failure of the store
    /// and for damage.
    pub const fn is_refusal(&self) -> bool {
        match self {
            Self::WrongId { .. }
            | Self::ObjectTooLong { .. }
            | Self::InvalidKey { .. }
            | Self::ValueTooLong { .. }
            | Self::RecordConflict { .. }
            | Self::TooManyKeys { .. }
            | Self::NotInRegion { .. }
            | Self::NoRegions { .. }
            | Self::NoBubbles { .. }
            | Self::InTrash { .. }
            | Self::BeingRemoved { .. } => true,
            Self::WrongType { .. } | Self::Undecodable { .. } | Self::Failed(_) => false,
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongId { ty, given, actual } => write!(
                f,
                "a {ty:?} was given as {given}, but its bytes hash to {actual}"
            ),
            Self::ObjectTooLong { ty, id, len } => write!(
                f,
                "{ty:?} {id} is {len} bytes long, more than the largest object, {} bytes",
                urd_types::frame::MAX_PAYLOAD_LEN
            ),
            Self::InvalidKey { len } => write!(
                f,
                "a record key is 1 to {} bytes long, not {len}",
                crate::MAX_KEY_LEN
            ),
            Self::ValueTooLong { key, len } => write!(
                f,
                "the value of record \"{}\" is {len} bytes long, more than {} bytes",
                key.escape_ascii(),
                crate::MAX_VALUE_LEN
            ),
            Self::RecordConflict { key, existing } => write!(
                f,
                "record \"{}\" already holds another value, of {} bytes",
                key.escape_ascii(),
                existing.len()
            ),
            Self::TooManyKeys { count, max } => {
                write!(f, "{count} record keys read at once, more than {max}")
            }
            Self::NotInRegion { ty, id, region } => write!(
                f,
                "{ty:?} {id} put in region {region}: only the bytes of files live in a region"
            ),
            Self::NoRegions { region } => {
                write!(f, "region {region} asked of a store that keeps no regions")
            }
            Self::NoBubbles { bubble } => {
                write!(f, "bubble {bubble} asked of a store that keeps no bubbles")
            }
            Self::InTrash { bubble } => write!(f, "bubble {bubble} is in the trash"),
            Self::BeingRemoved { bubble } => write!(
                f,
                "bubble {bubble} is being removed from the trash, and can't be restored"
            ),
            Self::WrongType {
                id,
                expected,
                found,
            } => write!(f, "object {id} is a {found:?}, not a {expected:?}"),
            Self::Undecodable { id, ty, error } => {
                write!(f, "object {id} does not decode as a {ty:?}: {error}")
            }
            Self::Failed(cause) => write!(f, "the store failed: {cause}"),
        }
    }
}

impl Error for StoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Undecodable { error, .. } => Some(error),
            Self::Failed(cause) => Some(&**cause),
            _ => None,
        }
    }
}
