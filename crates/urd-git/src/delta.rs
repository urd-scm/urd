//! Deltas: an object written as the instructions that make it of another, its base, as a
//! pack holds them.
//!
//! A delta is the size of the base and the size of the target, each 7 bits a byte, the
//! least significant first, the high bit saying that another byte follows; then
//! instructions, each making the next bytes of the target:
//!
//! - **copy**, a first byte with its high bit set: bytes of the base, from an offset of up
//!   to 4 bytes and of a size of up to 3, the first byte's bits 0 to 3 saying which bytes of
//!   the offset follow and bits 4 to 6 which of the size, the least significant first, each
//!   missing byte zero; a size of zero means 0x10000;
//! - **insert**, a first byte of 1 to 127: that many bytes, which follow;
//! - a first byte of 0 is reserved, and refused.
//!
//! [`delta`] finds what the target shares with the base as git's own deltas do: the base is
//! indexed by blocks of [`BLOCK`] bytes at every multiple of [`BLOCK`], and the target is
//! read a byte at a time, each block of [`BLOCK`] bytes from there looked up in the index; a
//! block found is grown backwards and forwards as far as the two agree, and copied. What
//! the base does not hold is inserted. Like git, it writes no copy longer than 0x10000
//! bytes, which every reader of packs takes.
//!
//! [`apply`] makes the target again, checking every instruction against the base and the
//! sizes the delta says.

use std::fmt;

/// The bytes of the blocks the base is indexed by: a copy is at least this long.
pub const BLOCK: usize = 16;

/// The longest copy written.
const MAX_COPY: usize = 0x10000;

/// The most bytes an insert holds.
const MAX_INSERT: usize = 127;

/// The delta that makes `target` of `base`, if it takes fewer than `limit` bytes; `None`
/// if it would take more, or if the base is too large for the offsets of a copy (4 GiB).
pub fn delta(base: &[u8], target: &[u8], limit: usize) -> Option<Vec<u8>> {
    if u32::try_from(base.len()).is_err() {
        return None;
    }
    let mut out = Out {
        bytes: Vec::with_capacity(limit.min(target.len() / 8 + 32)),
        limit,
    };
    out.number(base.len() as u64);
    out.number(target.len() as u64);
    // What the two hold in common at their start needs no index, and is the usual case.
    let mut at = common(base, target);
    if at < BLOCK {
        at = 0;
    } else {
        out.copy(0, at);
    }
    let index = Index::of(base);
    // The bytes of the target from `pending` to `at` are not written yet.
    let mut pending = at;
    while at + BLOCK <= target.len() {
        let Some(found) = index.find(base, &target[at..at + BLOCK]) else {
            at += 1;
            // Inserted, they take a byte more for every 127.
            if out.bytes.len() + (at - pending) + (at - pending) / MAX_INSERT >= limit {
                return None;
            }
            continue;
        };
        // Grown backwards into what is not written yet, then forwards.
        let back = target[pending..at]
            .iter()
            .rev()
            .zip(base[..found].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let (from, start) = (found - back, at - back);
        let len = back + BLOCK + common(&base[found + BLOCK..], &target[at + BLOCK..]);
        out.insert(&target[pending..start]);
        out.copy(from, len);
        at = start + len;
        pending = at;
        if out.bytes.len() >= limit {
            return None;
        }
    }
    out.insert(&target[pending..]);
    (out.bytes.len() < limit).then_some(out.bytes)
}

/// The bytes `delta` makes of `base`.
///
/// # Errors
///
/// A [`DeltaError`] for a delta that is not one of `base`: another size of base, a copy
/// outside it, bytes made that are not the size it says, the reserved instruction, or a
/// delta cut short.
pub fn apply(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, DeltaError> {
    let mut read = Reader {
        bytes: delta,
        at: 0,
    };
    if read.number()? != base.len() as u64 {
        return Err(DeltaError::BaseSize);
    }
    let size = usize::try_from(read.number()?).map_err(|_| DeltaError::TargetSize)?;
    let mut target = Vec::with_capacity(size.min(delta.len().saturating_mul(64)));
    while let Some(first) = read.next() {
        let piece = if first & 0x80 != 0 {
            let mut offset: usize = 0;
            for byte in 0..4 {
                if first & (1 << byte) != 0 {
                    offset |= usize::from(read.byte()?) << (8 * byte);
                }
            }
            let mut len: usize = 0;
            for byte in 0..3 {
                if first & (0x10 << byte) != 0 {
                    len |= usize::from(read.byte()?) << (8 * byte);
                }
            }
            if len == 0 {
                len = MAX_COPY;
            }
            base.get(offset..offset.checked_add(len).ok_or(DeltaError::Copy)?)
                .ok_or(DeltaError::Copy)?
        } else if first != 0 {
            read.take(usize::from(first))?
        } else {
            return Err(DeltaError::Reserved);
        };
        if target.len() + piece.len() > size {
            return Err(DeltaError::TargetSize);
        }
        target.extend_from_slice(piece);
    }
    if target.len() != size {
        return Err(DeltaError::TargetSize);
    }
    Ok(target)
}

/// Why bytes are not a delta of a base.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeltaError {
    /// The delta is of a base of another size.
    BaseSize,
    /// The bytes made are not the size the delta says.
    TargetSize,
    /// A copy reaches outside the base.
    Copy,
    /// An instruction is 0, which git reserves.
    Reserved,
    /// The delta is cut short.
    Truncated,
}

impl fmt::Display for DeltaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BaseSize => "the delta is of a base of another size",
            Self::TargetSize => "the delta makes another size than it says",
            Self::Copy => "a copy of the delta reaches outside its base",
            Self::Reserved => "the delta holds the reserved instruction 0",
            Self::Truncated => "the delta is cut short",
        })
    }
}

impl std::error::Error for DeltaError {}

/// How many bytes `a` and `b` hold in common at their start.
fn common(a: &[u8], b: &[u8]) -> usize {
    let len = a.len().min(b.len());
    // A word at a time, then a byte at a time.
    let mut at = 0;
    while at + 8 <= len {
        let x = u64::from_le_bytes(word(&a[at..]));
        let y = u64::from_le_bytes(word(&b[at..]));
        if x != y {
            return at + ((x ^ y).trailing_zeros() / 8) as usize;
        }
        at += 8;
    }
    at + a[at..len]
        .iter()
        .zip(&b[at..len])
        .take_while(|(x, y)| x == y)
        .count()
}

/// The first 8 bytes of `bytes`, which holds at least 8.
fn word(bytes: &[u8]) -> [u8; 8] {
    let mut word = [0; 8];
    word.copy_from_slice(&bytes[..8]);
    word
}

/// The blocks of a base, by a hash of their bytes: each slot holds one offset plus one, the
/// first block of the base with that hash, or 0.
struct Index {
    slots: Vec<u32>,
    shift: u32,
}

impl Index {
    /// The index of `base`'s blocks at every multiple of [`BLOCK`].
    fn of(base: &[u8]) -> Self {
        let blocks = base.len() / BLOCK;
        // Twice as many slots as blocks, at least two, a power of two.
        let bits = (blocks.max(1) * 2)
            .next_power_of_two()
            .trailing_zeros()
            .max(1);
        let mut index = Self {
            slots: vec![0_u32; 1 << bits],
            shift: 64 - bits,
        };
        // From the last block to the first, so that the first one of a hash stays.
        for block in (0..blocks).rev() {
            let at = block * BLOCK;
            let slot = index.slot(&base[at..at + BLOCK]);
            // At most 4 GiB of base (see `delta`), so the offset fits.
            index.slots[slot] = u32::try_from(at + 1).unwrap_or(0);
        }
        index
    }

    /// The slot of the bytes `block`: under the number of slots, which is a `usize`.
    fn slot(&self, block: &[u8]) -> usize {
        usize::try_from(hash(block) >> self.shift).unwrap_or(usize::MAX)
    }

    /// Where in `base` a block of the bytes `block` is, if the index holds one.
    fn find(&self, base: &[u8], block: &[u8]) -> Option<usize> {
        let slot = self.slots[self.slot(block)];
        let at = (slot as usize).checked_sub(1)?;
        (base[at..at + BLOCK] == *block).then_some(at)
    }
}

/// A hash of the [`BLOCK`] bytes of `block`, its high bits the best mixed.
fn hash(block: &[u8]) -> u64 {
    let a = u64::from_le_bytes(word(block));
    let b = u64::from_le_bytes(word(&block[8..]));
    (a.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ b.rotate_left(29)).wrapping_mul(0xbf58_476d_1ce4_e5b9)
}

/// A delta being written.
struct Out {
    bytes: Vec<u8>,
    limit: usize,
}

impl Out {
    /// A number, 7 bits a byte, the least significant first.
    fn number(&mut self, mut n: u64) {
        loop {
            // The low 7 bits: the cast keeps them.
            let byte = (n & 0x7f) as u8;
            n >>= 7;
            if n == 0 {
                self.bytes.push(byte);
                return;
            }
            self.bytes.push(byte | 0x80);
        }
    }

    /// Copies of `len` bytes of the base from `from`, each at most [`MAX_COPY`].
    fn copy(&mut self, mut from: usize, mut len: usize) {
        while len > 0 && self.bytes.len() < self.limit {
            let piece = len.min(MAX_COPY);
            let mut first = 0x80_u8;
            let mut rest = [0_u8; 7];
            let mut n = 0;
            // The offsets are under 4 GiB (see `delta`): their first 4 bytes are all.
            let offset = (from as u64).to_le_bytes();
            for (byte, &value) in offset.iter().take(4).enumerate() {
                if value != 0 {
                    first |= 1 << byte;
                    rest[n] = value;
                    n += 1;
                }
            }
            // 0x10000 is written as no byte.
            let size = if piece == MAX_COPY { 0 } else { piece as u64 };
            for (byte, &value) in size.to_le_bytes().iter().take(3).enumerate() {
                if value != 0 {
                    first |= 0x10 << byte;
                    rest[n] = value;
                    n += 1;
                }
            }
            self.bytes.push(first);
            self.bytes.extend_from_slice(&rest[..n]);
            from += piece;
            len -= piece;
        }
    }

    /// Inserts of `bytes`, each at most [`MAX_INSERT`].
    fn insert(&mut self, bytes: &[u8]) {
        for piece in bytes.chunks(MAX_INSERT) {
            if self.bytes.len() >= self.limit {
                return;
            }
            // At most 127: its first byte is all of it.
            self.bytes.push(piece.len().to_le_bytes()[0]);
            self.bytes.extend_from_slice(piece);
        }
    }
}

/// A delta being read.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    /// The next byte, if any.
    fn next(&mut self) -> Option<u8> {
        let byte = *self.bytes.get(self.at)?;
        self.at += 1;
        Some(byte)
    }

    /// The next byte, which must be there.
    fn byte(&mut self) -> Result<u8, DeltaError> {
        self.next().ok_or(DeltaError::Truncated)
    }

    /// The next `len` bytes, which must be there.
    fn take(&mut self, len: usize) -> Result<&'a [u8], DeltaError> {
        let bytes = self
            .bytes
            .get(self.at..self.at + len)
            .ok_or(DeltaError::Truncated)?;
        self.at += len;
        Ok(bytes)
    }

    /// A number, 7 bits a byte, the least significant first.
    fn number(&mut self) -> Result<u64, DeltaError> {
        let mut n: u64 = 0;
        let mut shift = 0;
        loop {
            let byte = self.byte()?;
            if shift < 64 {
                n |= u64::from(byte & 0x7f) << shift;
            }
            shift += 7;
            if byte & 0x80 == 0 {
                return Ok(n);
            }
        }
    }
}
