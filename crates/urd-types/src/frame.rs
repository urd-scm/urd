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
//!
//! # Compressed payloads
//!
//! With the feature `zstd`, [`compress`] makes the payload of a frame of [`Codec::Zstd`]:
//! one zstd frame, which records the length of the bytes it holds. [`Frame::unpack`] gives
//! back the object's bytes from any frame of [`Codec::None`] or [`Codec::Zstd`].
//!
//! A payload is data anyone may have written: a segment can be damaged, or copied from
//! elsewhere, and a frame travels on the wire. So the decompression is **bounded by the raw
//! length**: one above [`MAX_PAYLOAD_LEN`] is refused before anything is allocated, and the
//! payload is decompressed into room for the raw length and one byte more, never further.
//! Bytes of any other length are refused. Bytes of the right length may still be wrong,
//! since zstd's frames carry no checksum here: the checksum of the frame catches what the
//! disk does to them, and a store hashes them against the id before it trusts them.

#[cfg(feature = "zstd")]
use std::borrow::Cow;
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

#[cfg(feature = "zstd")]
impl<'a> Frame<'a> {
    /// The object's bytes: the payload itself if it is not compressed, else the payload
    /// decompressed, which must give exactly the raw length (feature `zstd`). See
    /// [Compressed payloads](self#compressed-payloads).
    ///
    /// It does not check that the bytes hash to the frame's id: that is the reader's part.
    ///
    /// # Errors
    ///
    /// - [`PayloadError::Unsupported`] for a codec whose payload this version can't read: a
    ///   dictionary's;
    /// - [`PayloadError::TooLarge`] if the raw length is above [`MAX_PAYLOAD_LEN`], before
    ///   anything is decompressed;
    /// - [`PayloadError::LengthMismatch`] if the payload records, or decompresses to, another
    ///   length than the raw length;
    /// - [`PayloadError::Malformed`] if it is no zstd data that decompresses.
    pub fn unpack(&self) -> Result<Cow<'a, [u8]>, PayloadError> {
        match self.codec {
            // `decode` and `encode` checked that the lengths agree.
            Codec::None => Ok(Cow::Borrowed(self.payload)),
            Codec::Zstd => decompress(self.payload, self.raw_len).map(Cow::Owned),
            Codec::ZstdDict => Err(PayloadError::Unsupported(self.codec)),
        }
    }
}

/// Compresses `bytes` at the zstd `level` (from `-131072` to `22`; `0` is zstd's own
/// default), if that takes at most `limit` bytes: the payload of a frame of
/// [`Codec::Zstd`] (feature `zstd`). It is one zstd frame, which records the length of
/// `bytes`.
///
/// Gives `None` if the payload takes more than `limit` bytes. It is made whole first, in
/// room for zstd's bound of its length: zstd may need more room on the way than the payload
/// takes in the end, so a smaller room could refuse a payload that fits.
#[cfg(feature = "zstd")]
pub fn compress(bytes: &[u8], level: i32, limit: usize) -> Option<Vec<u8>> {
    let mut compressor = zstd::bulk::Compressor::new(level).ok()?;
    let mut out = Vec::new();
    out.try_reserve_exact(zstd::zstd_safe::compress_bound(bytes.len()))
        .ok()?;
    compressor.compress_to_buffer(bytes, &mut out).ok()?;
    (out.len() <= limit).then_some(out)
}

/// The bytes of `payload` decompressed, which must be `raw_len` long: see
/// [`Frame::unpack`].
#[cfg(feature = "zstd")]
fn decompress(payload: &[u8], raw_len: u32) -> Result<Vec<u8>, PayloadError> {
    if raw_len > MAX_PAYLOAD_LEN {
        return Err(PayloadError::TooLarge {
            len: raw_len.into(),
        });
    }
    let expected = raw_len as usize;
    match zstd::zstd_safe::get_frame_content_size(payload) {
        Ok(Some(recorded)) if recorded != u64::from(raw_len) => {
            return Err(PayloadError::LengthMismatch);
        }
        Ok(_) => {}
        Err(_) => return Err(PayloadError::Malformed),
    }
    // Room for one byte more than the raw length, so that data longer than it shows.
    let mut out = Vec::new();
    out.try_reserve_exact(expected + 1)
        .map_err(|_| PayloadError::TooLarge {
            len: raw_len.into(),
        })?;
    let mut decompressor = zstd::bulk::Decompressor::new().map_err(|_| PayloadError::Malformed)?;
    let len = decompressor
        .decompress_to_buffer(payload, &mut out)
        .map_err(|_| PayloadError::Malformed)?;
    if len != expected || out.len() != expected {
        return Err(PayloadError::LengthMismatch);
    }
    Ok(out)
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

/// Why a frame's payload does not give back the object's bytes: see [`Frame::unpack`]
/// (feature `zstd`).
#[cfg(feature = "zstd")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadError {
    /// A codec whose payload this version can't read: one compressed with a dictionary.
    Unsupported(Codec),
    /// A raw length above [`MAX_PAYLOAD_LEN`]: nothing was decompressed.
    TooLarge {
        /// The raw length.
        len: u64,
    },
    /// The payload records, or decompresses to, more or fewer bytes than the raw length.
    LengthMismatch,
    /// The payload is no zstd data that decompresses.
    Malformed,
}

#[cfg(feature = "zstd")]
impl fmt::Display for PayloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(Codec::ZstdDict) => {
                f.write_str("a payload compressed with a dictionary, which this version can't read")
            }
            Self::Unsupported(codec) => {
                write!(
                    f,
                    "a payload of codec {}, which this version can't read",
                    codec.code()
                )
            }
            Self::TooLarge { len } => write!(
                f,
                "a raw length of {len} bytes, more than the limit of {MAX_PAYLOAD_LEN}"
            ),
            Self::LengthMismatch => {
                f.write_str("the payload decompresses to more or fewer bytes than the raw length")
            }
            Self::Malformed => {
                f.write_str("the payload is no zstd data this version can decompress")
            }
        }
    }
}

#[cfg(feature = "zstd")]
impl std::error::Error for PayloadError {}
