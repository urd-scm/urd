//! Errors of the store.

use std::fmt;
use std::io;
use std::sync::Arc;

use urd_types::Hash;
use urd_types::frame::{FrameError, MAX_PAYLOAD_LEN, PayloadError};

/// Why the store refused or failed a call.
///
/// Errors are cheap to clone: one disk error answers every put that waited on the same
/// sync.
#[derive(Clone, Debug)]
pub enum StoreError {
    /// A put names a tag that is no type this version knows. Nothing was written.
    UnknownTag(u8),
    /// A put's bytes don't hash to the id it names. Nothing was written.
    IdMismatch {
        /// The id the put names.
        id: Hash,
        /// The hash of the bytes, in the domain of the put's type.
        actual: Hash,
    },
    /// A put's bytes are longer than a frame can hold. Nothing was written.
    TooLarge {
        /// Their length.
        len: u64,
    },
    /// The frame where the index says an object is fails its checks: the store never
    /// returns its bytes.
    Corrupt {
        /// The object asked for.
        id: Hash,
        /// The segment of the frame.
        segment: u64,
        /// The offset of the frame in the segment.
        offset: u64,
        /// What is wrong with it.
        why: Corruption,
    },
    /// The store holds the object only in a frame this version can't read: compressed with
    /// a dictionary, or of a type it doesn't know.
    Unsupported {
        /// The object asked for.
        id: Hash,
    },
    /// The disk failed. After a failed append, sync or new segment, the store is poisoned
    /// as well; after a failed read, it is not.
    Io(Arc<io::Error>),
    /// The store stopped after an earlier failure, given here, and refuses every call until
    /// it is opened again: after a failed sync, nobody knows what the disk holds, and only
    /// recovery finds out.
    Poisoned(Arc<StoreError>),
    /// Every segment number is taken: the store can't start a new segment.
    OutOfSegmentNumbers,
    /// The store was closed ([`SegStore::close`](crate::SegStore::close)), and refuses every
    /// put and get.
    Closed,
    /// The store was opened for reading only
    /// ([`SegStore::open_reading`](crate::SegStore::open_reading)), and refuses every put.
    /// Nothing was written.
    ReadOnly,
}

/// What is wrong with a frame that fails its checks when it is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Corruption {
    /// The segment ends before the frame does.
    Truncated,
    /// The bytes are no valid frame: a wrong checksum, mostly.
    Frame(FrameError),
    /// The frame is valid, but not the one the index expects there.
    OtherFrame,
    /// The frame is valid, but its bytes don't hash to its id.
    Hash,
    /// The frame is valid, but its payload does not give back bytes of its raw length: it
    /// is compressed, and does not decompress, or decompresses to another length.
    Payload(PayloadError),
}

impl StoreError {
    /// The error for a disk error.
    pub(crate) fn io(error: io::Error) -> Self {
        Self::Io(Arc::new(error))
    }
}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::io(error)
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTag(tag) => write!(f, "unknown object type tag {tag:#04x}"),
            Self::IdMismatch { id, actual } => {
                write!(f, "the bytes of object {id} hash to {actual}")
            }
            Self::TooLarge { len } => write!(
                f,
                "an object of {len} bytes, more than a frame holds ({MAX_PAYLOAD_LEN})"
            ),
            Self::Corrupt {
                id,
                segment,
                offset,
                why,
            } => write!(
                f,
                "the frame of object {id}, in segment {segment} at offset {offset}, is corrupt: {why}"
            ),
            Self::Unsupported { id } => write!(
                f,
                "object {id} is stored only in a frame this version can't read"
            ),
            Self::Io(error) => write!(f, "disk error: {error}"),
            Self::Poisoned(cause) => write!(
                f,
                "the store stopped after an earlier error, until it is opened again: {cause}"
            ),
            Self::OutOfSegmentNumbers => f.write_str("every segment number is taken"),
            Self::Closed => f.write_str("the store is closed"),
            Self::ReadOnly => f.write_str("the store was opened for reading only"),
        }
    }
}

impl fmt::Display for Corruption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("the segment ends before the frame"),
            Self::Frame(error) => write!(f, "{error}"),
            Self::OtherFrame => f.write_str("another frame is there"),
            Self::Hash => f.write_str("its bytes don't hash to its id"),
            Self::Payload(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(&**error),
            Self::Poisoned(cause) => Some(&**cause),
            _ => None,
        }
    }
}
