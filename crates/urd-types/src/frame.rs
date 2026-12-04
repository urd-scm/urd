//! Frames: one object, with its identity and a checksum, as it sits in a segment file and
//! travels on the wire.
//!
//! The same bytes serve the storage engine, the caches and the network, so an object is
//! never re-encoded on its way from disk to disk.
//!
//! ```text
//! frame := magic "URD1" (4)
//!        ‖ id (32) ‖ tag (1) ‖ codec (1) ‖ flags (2)
//!        ‖ raw length (4) ‖ stored length (4)
//!        ‖ payload (stored length)
//!        ‖ CRC-32C of everything before it (4)
//! ```
//!
//! Integers are little-endian. The **payload** is the object's bytes (see
//! [`object`](crate::object)), compressed by the [`Codec`]; the raw length is their length
//! before compression. The **id** is the object's identifier and the **tag** its
//! [`ObjectType`]. A frame of a tag this version doesn't know still decodes: only its reader
//! needs to know the type.
//!
//! The checksum catches torn and corrupted writes cheaply. It does not prove the payload is
//! the object `id` names: a store checks that by hashing, when it needs to.
//!
//! # Reading a damaged segment
//!
//! [`decode`] tells a frame that is cut short ([`FrameError::Incomplete`]: at the end of a
//! file, a write that didn't finish) from one that is wrong. A torn write can leave any
//! prefix of a frame, including part of the magic, and decodes as incomplete.

use std::fmt;

use crate::Hash;
use crate::object::ObjectType;

/// The first four bytes of every frame. The `1` is the version of the frame layout.
pub const MAGIC: [u8; 4] = *b"URD1";

/// The length of the header, from the magic to the stored length.
pub const HEADER_LEN: usize = 48;

/// The length of the trailer: the checksum.
pub const TRAILER_LEN: usize = 4;

/// The largest payload a frame may hold, in bytes. Large files are split into chunks well
/// below this, so a larger length means corruption, and is rejected before anything is
/// read or allocated.
pub const MAX_PAYLOAD_LEN: u32 = 64 << 20;

// Offsets of the header fields.
const ID: usize = 4;
const TAG: usize = 36;
const CODEC: usize = 37;
const FLAGS: usize = 38;
const RAW_LEN: usize = 40;
const STORED_LEN: usize = 44;

/// How a payload is compressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Codec {
    /// Not compressed: the payload is the object's bytes.
    None,
    /// A zstd frame.
    Zstd,
    /// A zstd frame compressed with a dictionary, which the zstd frame names.
    ZstdDict,
}

impl Codec {
    /// The byte this codec is written as.
    pub const fn code(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Zstd => 1,
            Self::ZstdDict => 2,
        }
    }

    /// The codec written as `code`, if this version knows it.
    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::None),
            1 => Some(Self::Zstd),
            2 => Some(Self::ZstdDict),
            _ => None,
        }
    }
}

/// A frame, borrowing its payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    /// The identifier of the object.
    pub id: Hash,
    /// The tag of the object's type (see [`ObjectType::tag`]).
    pub tag: u8,
    /// How the payload is compressed.
    pub codec: Codec,
    /// The length of the object's bytes before compression.
    pub raw_len: u32,
    /// The stored bytes.
    pub payload: &'a [u8],
}

impl Frame<'_> {
    /// The object's type, if this version knows the tag.
    pub const fn object_type(&self) -> Option<ObjectType> {
        ObjectType::from_tag(self.tag)
    }

    /// The length of the encoded frame.
    pub const fn encoded_len(&self) -> usize {
        HEADER_LEN + self.payload.len() + TRAILER_LEN
    }
}

/// Appends the encoding of `frame` to `out`.
///
/// # Errors
///
/// - [`FrameError::TooLarge`] if the payload is longer than [`MAX_PAYLOAD_LEN`];
/// - [`FrameError::LengthMismatch`] if the payload is not compressed and its length is not
///   the raw length.
///
/// On error, nothing is appended.
pub fn encode(frame: &Frame<'_>, out: &mut Vec<u8>) -> Result<(), FrameError> {
    let stored_len = u32::try_from(frame.payload.len())
        .ok()
        .filter(|&len| len <= MAX_PAYLOAD_LEN)
        .ok_or(FrameError::TooLarge {
            len: frame.payload.len() as u64,
        })?;
    if frame.codec == Codec::None && frame.raw_len != stored_len {
        return Err(FrameError::LengthMismatch);
    }

    let start = out.len();
    out.reserve(frame.encoded_len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(frame.id.as_bytes());
    out.push(frame.tag);
    out.push(frame.codec.code());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&frame.raw_len.to_le_bytes());
    out.extend_from_slice(&stored_len.to_le_bytes());
    out.extend_from_slice(frame.payload);
    let crc = crc32c::crc32c(&out[start..]);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(())
}

/// Decodes the frame at the start of `bytes`, and returns it with its encoded length.
///
/// Checked in this order: the magic, the stored length against [`MAX_PAYLOAD_LEN`], that the
/// whole frame is there, the checksum, then the codec, flags and lengths.
///
/// # Errors
///
/// A [`FrameError`]: [`Incomplete`](FrameError::Incomplete) if `bytes` end before the frame
/// does, otherwise why the frame is invalid.
pub fn decode(bytes: &[u8]) -> Result<(Frame<'_>, usize), FrameError> {
    if bytes.len() < MAGIC.len() {
        return if MAGIC.starts_with(bytes) {
            Err(FrameError::Incomplete { needed: HEADER_LEN })
        } else {
            Err(FrameError::BadMagic)
        };
    }
    if !bytes.starts_with(&MAGIC) {
        return Err(FrameError::BadMagic);
    }
    let Some(header) = bytes.get(..HEADER_LEN) else {
        return Err(FrameError::Incomplete { needed: HEADER_LEN });
    };

    let stored_len = le_u32(header, STORED_LEN);
    if stored_len > MAX_PAYLOAD_LEN {
        return Err(FrameError::TooLarge {
            len: stored_len.into(),
        });
    }
    let body_end = HEADER_LEN + stored_len as usize;
    let end = body_end + TRAILER_LEN;
    let Some(frame) = bytes.get(..end) else {
        return Err(FrameError::Incomplete { needed: end });
    };
    if crc32c::crc32c(&frame[..body_end]) != le_u32(frame, body_end) {
        return Err(FrameError::Checksum);
    }

    let codec = Codec::from_code(header[CODEC]).ok_or(FrameError::UnknownCodec(header[CODEC]))?;
    let flags = u16::from_le_bytes([header[FLAGS], header[FLAGS + 1]]);
    if flags != 0 {
        return Err(FrameError::UnknownFlags(flags));
    }
    let raw_len = le_u32(header, RAW_LEN);
    if codec == Codec::None && raw_len != stored_len {
        return Err(FrameError::LengthMismatch);
    }

    let mut id = [0; Hash::LEN];
    id.copy_from_slice(&header[ID..ID + Hash::LEN]);
    let frame = Frame {
        id: Hash::from_bytes(id),
        tag: header[TAG],
        codec,
        raw_len,
        payload: &frame[HEADER_LEN..body_end],
    };
    Ok((frame, end))
}

/// The little-endian `u32` at `at`. The caller has checked that `bytes` are long enough.
fn le_u32(bytes: &[u8], at: usize) -> u32 {
    let mut le = [0; 4];
    le.copy_from_slice(&bytes[at..at + 4]);
    u32::from_le_bytes(le)
}

/// Why bytes are not a valid frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// The bytes end before the frame does. At the end of a segment, this is a write that
    /// didn't finish.
    Incomplete {
        /// How many bytes the frame needs, at least, counted from its start.
        needed: usize,
    },
    /// The bytes don't start with [`MAGIC`].
    BadMagic,
    /// A payload longer than [`MAX_PAYLOAD_LEN`].
    TooLarge {
        /// Its length.
        len: u64,
    },
    /// The checksum doesn't match: the frame is corrupted.
    Checksum,
    /// A codec this version doesn't know.
    UnknownCodec(u8),
    /// Flags this version doesn't know. None are defined yet.
    UnknownFlags(u16),
    /// The payload is not compressed, but its length is not the raw length.
    LengthMismatch,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Incomplete { needed } => {
                write!(f, "incomplete frame: {needed} bytes needed")
            }
            Self::BadMagic => f.write_str("not a frame: bad magic"),
            Self::TooLarge { len } => write!(
                f,
                "payload of {len} bytes, more than the limit of {MAX_PAYLOAD_LEN}"
            ),
            Self::Checksum => f.write_str("frame checksum mismatch"),
            Self::UnknownCodec(code) => write!(f, "unknown codec {code}"),
            Self::UnknownFlags(flags) => write!(f, "unknown frame flags {flags:#06x}"),
            Self::LengthMismatch => {
                f.write_str("uncompressed payload length differs from the raw length")
            }
        }
    }
}

impl std::error::Error for FrameError {}
