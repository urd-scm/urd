//! Packs: objects of git one after the other in one stream, as `git index-pack` reads them.
//!
//! A pack of version 2 is
//!
//! ```text
//! PACK <the version, 2> <the number of objects>      12 bytes, the numbers big-endian
//! <an entry per object>
//! <the SHA-1 of every byte before it>                20 bytes
//! ```
//!
//! and an entry is the object's type and size in a header of one to ten bytes, then its
//! bytes compressed with zlib. The header holds the type in bits 4 to 6 of its first byte
//! (commit 1, tree 2, blob 3, tag 4) and the size in the low 4 bits of that byte, then 7
//! bits a byte, the least significant first; the high bit of a byte says that another
//! follows ([`EntryHeader`]).
//!
//! An entry is **whole**, the object's type and bytes, or a **delta**: type 7, git's
//! `OBJ_REF_DELTA`, the size of the delta in the header, then the id of its base, which the
//! same pack holds, anywhere in it, and the delta compressed (see [`crate::delta`]). Git
//! checks a pack as it indexes it: each entry inflates to the size its header says, each
//! delta applies to its base, the trailer is the SHA-1 of the bytes, there are as many
//! entries as the header says. It hashes each object to find its id, which a pack does not
//! hold.
//!
//! # Writing
//!
//! - [`Writer`] writes a whole pack to an output, for a caller that knows the number of
//!   objects first.
//! - A caller that learns it only at the end writes the entries alone with a
//!   [`Deflater`], then gives [`header`], the entries and the trailer of a [`Checksum`] fed
//!   all of them.
//!
//! The bytes are compressed by `miniz_oxide`, at a [`Level`] the caller chooses: zlib's
//! levels, from 0 (stored, not compressed) to 9.

use std::fmt;
use std::io::{self, Write};

use miniz_oxide::DataFormat;
use miniz_oxide::deflate::core::{
    CompressionStrategy, CompressorOxide, TDEFLFlush, TDEFLStatus, compress_to_output,
};
use sha1_checked::{CollisionResult, Digest as _, Sha1};

use crate::oid::{CollisionAttack, Kind, Oid};

/// The bytes of a pack's header: `PACK`, the version, the number of objects.
pub const HEADER_LEN: usize = 12;

/// The bytes of a pack's trailer: the SHA-1 of every byte before it.
pub const TRAILER_LEN: usize = 20;

/// The longest header of an entry: 4 bits of the size in the first byte, then 7 bits in
/// each of nine more, 67 bits for a size of 64.
const ENTRY_HEADER_MAX: usize = 10;

/// The header of a pack of version 2 of `count` objects.
pub fn header(count: u32) -> [u8; HEADER_LEN] {
    let mut header = [0; HEADER_LEN];
    header[..4].copy_from_slice(b"PACK");
    header[4..8].copy_from_slice(&2_u32.to_be_bytes());
    header[8..].copy_from_slice(&count.to_be_bytes());
    header
}

/// The type of an entry that is a delta of an object it names by its id: git's
/// `OBJ_REF_DELTA`.
pub const REF_DELTA: u8 = 7;

/// The type of an object of kind `kind` in a pack, as git numbers them.
pub const fn type_code(kind: Kind) -> u8 {
    match kind {
        Kind::Commit => 1,
        Kind::Tree => 2,
        Kind::Blob => 3,
        Kind::Tag => 4,
    }
}

/// The header of an entry: the type of its object and its size, in one to ten bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryHeader {
    bytes: [u8; ENTRY_HEADER_MAX],
    len: u8,
}

impl EntryHeader {
    /// The header of an entry of an object of kind `kind` and `size` bytes.
    pub fn new(kind: Kind, size: u64) -> Self {
        Self::of_type(type_code(kind), size)
    }

    /// The header of an entry that is a delta of `size` bytes of an object it names.
    pub fn ref_delta(size: u64) -> Self {
        Self::of_type(REF_DELTA, size)
    }

    /// The header of an entry of type `code` and `size` bytes.
    fn of_type(code: u8, size: u64) -> Self {
        let mut bytes = [0; ENTRY_HEADER_MAX];
        // The low 4 bits of the size: the cast keeps them.
        let mut byte = (code << 4) | (size & 0x0f) as u8;
        let mut rest = size >> 4;
        // At most 10 bytes: 64 bits are 4, then 7 in each of 9 more.
        let mut len: u8 = 0;
        while rest != 0 {
            bytes[usize::from(len)] = byte | 0x80;
            len += 1;
            // The next 7 bits: the cast keeps them.
            byte = (rest & 0x7f) as u8;
            rest >>= 7;
        }
        bytes[usize::from(len)] = byte;
        Self {
            bytes,
            len: len + 1,
        }
    }

    /// Its bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }
}

/// A level of compression, as zlib's: from 0, the bytes stored as they are, to 9, the
/// smallest and slowest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Level(u8);

impl Level {
    /// The fastest level that compresses: 1.
    pub const FAST: Self = Self(1);
    /// The level git compresses with when it is not told otherwise: 6.
    pub const DEFAULT: Self = Self(6);

    /// The level `level`, if it is one: from 0 to 9.
    pub const fn new(level: u8) -> Option<Self> {
        if level <= 9 { Some(Self(level)) } else { None }
    }

    /// Its number.
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// What compresses the entries of a pack, one after the other, and keeps what it allocated
/// from one to the next.
pub struct Deflater {
    compressor: Box<CompressorOxide>,
}

impl Deflater {
    /// A deflater at `level`.
    pub fn new(level: Level) -> Self {
        Self {
            compressor: Box::new(CompressorOxide::with_params(
                DataFormat::Zlib,
                level.0,
                CompressionStrategy::Default,
                15,
            )),
        }
    }

    /// Writes the entry of the object of kind `kind` whose bytes are `bytes` to `out`: its
    /// header, then its bytes compressed with zlib. Gives how many bytes it wrote.
    ///
    /// # Errors
    ///
    /// Those of `out`.
    pub fn entry(&mut self, kind: Kind, bytes: &[u8], out: &mut impl Write) -> io::Result<u64> {
        let header = EntryHeader::new(kind, bytes.len() as u64);
        out.write_all(header.as_bytes())?;
        let written = header.as_bytes().len() as u64;
        Ok(written + self.compress(bytes, out)?)
    }

    /// Writes the entry of the delta `delta` of the object `base`, which the same pack holds,
    /// to `out`: its header, the base's id, then the delta compressed with zlib. Gives how
    /// many bytes it wrote.
    ///
    /// # Errors
    ///
    /// Those of `out`.
    pub fn ref_delta(&mut self, base: Oid, delta: &[u8], out: &mut impl Write) -> io::Result<u64> {
        let header = EntryHeader::ref_delta(delta.len() as u64);
        out.write_all(header.as_bytes())?;
        out.write_all(base.as_bytes())?;
        let written = (header.as_bytes().len() + base.as_bytes().len()) as u64;
        Ok(written + self.compress(delta, out)?)
    }

    /// Writes `bytes` compressed with zlib to `out`; gives how many bytes it wrote.
    fn compress(&mut self, bytes: &[u8], out: &mut impl Write) -> io::Result<u64> {
        let mut written = 0;
        self.compressor.reset();
        let mut failed: Option<io::Error> = None;
        let (status, _) = compress_to_output(
            &mut self.compressor,
            bytes,
            TDEFLFlush::Finish,
            |chunk| match out.write_all(chunk) {
                Ok(()) => {
                    written += chunk.len() as u64;
                    true
                }
                Err(error) => {
                    failed = Some(error);
                    false
                }
            },
        );
        if let Some(error) = failed {
            return Err(error);
        }
        match status {
            TDEFLStatus::Done => Ok(written),
            // Given the whole input and told to finish, the compressor ends unless its
            // output fails, which is said above.
            status => Err(io::Error::other(format!(
                "the compressor stopped: {status:?}"
            ))),
        }
    }
}

impl fmt::Debug for Deflater {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Deflater").finish_non_exhaustive()
    }
}

/// The checksum of a pack: the SHA-1 of its bytes, given in any pieces, which is its
/// trailer. Computed as git computes it, with the detection of collision attacks.
#[derive(Clone)]
pub struct Checksum(Sha1);

impl Checksum {
    /// The checksum of no bytes yet.
    pub fn new() -> Self {
        Self(Sha1::new())
    }

    /// Feeds the next bytes of the pack.
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    /// The trailer of the bytes fed.
    ///
    /// # Errors
    ///
    /// [`PackError::CollisionAttack`] if the bytes are half of a known collision attack on
    /// SHA-1, which git refuses as it checks the trailer.
    pub fn finish(self) -> Result<[u8; TRAILER_LEN], PackError> {
        match self.0.try_finalize() {
            CollisionResult::Ok(digest) => Ok(digest.into()),
            CollisionResult::Mitigated(_) | CollisionResult::Collision(_) => {
                Err(PackError::CollisionAttack)
            }
        }
    }
}

impl Default for Checksum {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Checksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Checksum").finish_non_exhaustive()
    }
}

/// An output that feeds a checksum with what it writes.
struct Summed<W> {
    out: W,
    checksum: Checksum,
}

impl<W: Write> Write for Summed<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.out.write(bytes)?;
        self.checksum.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// A pack written whole to an output: its header when it is made, each object as an entry,
/// its trailer at the end.
pub struct Writer<W> {
    out: Summed<W>,
    deflater: Deflater,
    expected: u32,
    written: u32,
}

impl<W: Write> Writer<W> {
    /// A pack of `count` objects to `out`, compressed at `level`: writes its header.
    ///
    /// # Errors
    ///
    /// Those of `out`.
    pub fn new(out: W, count: u32, level: Level) -> io::Result<Self> {
        let mut out = Summed {
            out,
            checksum: Checksum::new(),
        };
        out.write_all(&header(count))?;
        Ok(Self {
            out,
            deflater: Deflater::new(level),
            expected: count,
            written: 0,
        })
    }

    /// Writes the object of kind `kind` whose bytes are `bytes`, as the next entry.
    ///
    /// # Errors
    ///
    /// [`PackError::Count`] if the pack holds as many objects as its header says already,
    /// and [`PackError::Io`] for an error of the output.
    pub fn object(&mut self, kind: Kind, bytes: &[u8]) -> Result<(), PackError> {
        if self.written == self.expected {
            return Err(PackError::Count {
                expected: self.expected,
                written: self.written.saturating_add(1),
            });
        }
        self.deflater
            .entry(kind, bytes, &mut self.out)
            .map_err(PackError::Io)?;
        self.written += 1;
        Ok(())
    }

    /// Writes the delta `delta` of the object `base`, which the pack holds, as the next
    /// entry.
    ///
    /// # Errors
    ///
    /// As [`Writer::object`].
    pub fn ref_delta(&mut self, base: Oid, delta: &[u8]) -> Result<(), PackError> {
        if self.written == self.expected {
            return Err(PackError::Count {
                expected: self.expected,
                written: self.written.saturating_add(1),
            });
        }
        self.deflater
            .ref_delta(base, delta, &mut self.out)
            .map_err(PackError::Io)?;
        self.written += 1;
        Ok(())
    }

    /// Writes the trailer, and gives the output, flushed, and the trailer.
    ///
    /// # Errors
    ///
    /// [`PackError::Count`] if the pack holds fewer objects than its header says,
    /// [`PackError::CollisionAttack`] for a pack git would refuse so, and [`PackError::Io`]
    /// for an error of the output.
    pub fn finish(self) -> Result<(W, [u8; TRAILER_LEN]), PackError> {
        if self.written != self.expected {
            return Err(PackError::Count {
                expected: self.expected,
                written: self.written,
            });
        }
        let Summed { mut out, checksum } = self.out;
        let trailer = checksum.finish()?;
        out.write_all(&trailer).map_err(PackError::Io)?;
        out.flush().map_err(PackError::Io)?;
        Ok((out, trailer))
    }
}

impl<W> fmt::Debug for Writer<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Writer")
            .field("expected", &self.expected)
            .field("written", &self.written)
            .finish_non_exhaustive()
    }
}

/// Why a pack can't be written.
#[derive(Debug)]
#[non_exhaustive]
pub enum PackError {
    /// The output failed.
    Io(io::Error),
    /// The pack would not hold as many objects as its header says.
    Count {
        /// The number its header says.
        expected: u32,
        /// The number it would hold.
        written: u32,
    },
    /// The bytes of the pack are half of a known collision attack on SHA-1: git refuses its
    /// trailer.
    CollisionAttack,
}

impl From<CollisionAttack> for PackError {
    fn from(_: CollisionAttack) -> Self {
        Self::CollisionAttack
    }
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "the pack could not be written: {error}"),
            Self::Count { expected, written } => write!(
                f,
                "the pack's header says {expected} objects, and it would hold {written}"
            ),
            Self::CollisionAttack => {
                f.write_str("the pack is part of a collision attack on SHA-1: git refuses it")
            }
        }
    }
}

impl std::error::Error for PackError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}
