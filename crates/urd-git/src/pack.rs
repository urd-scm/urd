//! Packs: objects of git one after the other in one stream, as `git index-pack` reads them.
//!
//! Not written yet: the interface only, for its tests.

use std::fmt;
use std::io::{self, Write};

use crate::oid::Kind;

/// The bytes of a pack's header: `PACK`, the version, the number of objects.
pub const HEADER_LEN: usize = 12;

/// The bytes of a pack's trailer: the SHA-1 of every byte before it.
pub const TRAILER_LEN: usize = 20;

/// The header of a pack of version 2 of `count` objects.
pub fn header(count: u32) -> [u8; HEADER_LEN] {
    let _ = count;
    [0; HEADER_LEN]
}

/// The type of an object of kind `kind` in a pack.
pub fn type_code(kind: Kind) -> u8 {
    let _ = kind;
    0
}

/// The header of an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryHeader {
    bytes: [u8; 10],
    len: u8,
}

impl EntryHeader {
    /// The header of an entry of an object of kind `kind` and `size` bytes.
    pub fn new(kind: Kind, size: u64) -> Self {
        let _ = (kind, size);
        Self {
            bytes: [0; 10],
            len: 0,
        }
    }

    /// Its bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }
}

/// A level of compression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Level(u8);

impl Level {
    /// The fastest that compresses.
    pub const FAST: Self = Self(1);
    /// Git's own.
    pub const DEFAULT: Self = Self(6);

    /// The level `level`.
    pub fn new(level: u8) -> Option<Self> {
        Some(Self(level))
    }
}

/// What compresses the entries of a pack.
pub struct Deflater {
    level: Level,
}

impl Deflater {
    /// A deflater at `level`.
    pub fn new(level: Level) -> Self {
        Self { level }
    }

    /// Writes the entry of an object to `out`.
    ///
    /// # Errors
    ///
    /// Those of `out`.
    pub fn entry(&mut self, kind: Kind, bytes: &[u8], out: &mut impl Write) -> io::Result<u64> {
        let _ = (kind, bytes, out, self.level);
        Ok(0)
    }
}

/// The checksum of a pack.
pub struct Checksum(Vec<u8>);

impl Checksum {
    /// A checksum of nothing yet.
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// Feeds it.
    pub fn update(&mut self, bytes: &[u8]) {
        let _ = bytes;
    }

    /// The trailer.
    ///
    /// # Errors
    ///
    /// Never yet.
    pub fn finish(self) -> Result<[u8; TRAILER_LEN], PackError> {
        Ok([0; TRAILER_LEN])
    }
}

impl Default for Checksum {
    fn default() -> Self {
        Self::new()
    }
}

/// A pack written whole.
pub struct Writer<W> {
    out: W,
}

impl<W: Write> Writer<W> {
    /// A pack of `count` objects to `out`.
    ///
    /// # Errors
    ///
    /// Those of `out`.
    pub fn new(out: W, count: u32, level: Level) -> io::Result<Self> {
        let _ = (count, level);
        Ok(Self { out })
    }

    /// Writes an object.
    ///
    /// # Errors
    ///
    /// Never yet.
    pub fn object(&mut self, kind: Kind, bytes: &[u8]) -> Result<(), PackError> {
        let _ = (kind, bytes);
        Ok(())
    }

    /// The pack's end.
    ///
    /// # Errors
    ///
    /// Never yet.
    pub fn finish(self) -> Result<(W, [u8; TRAILER_LEN]), PackError> {
        Ok((self.out, [0; TRAILER_LEN]))
    }
}

/// Why a pack can't be written.
#[derive(Debug)]
pub enum PackError {
    /// The output failed.
    Io(io::Error),
    /// Not as many objects as the header says.
    Count {
        /// The number the header says.
        expected: u32,
        /// The number written.
        written: u32,
    },
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for PackError {}
