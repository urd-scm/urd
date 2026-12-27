//! XDR (RFC 4506), as ONC RPC and NFS use it: big-endian words of four bytes, and opaque
//! data and strings after their length, padded with zeros to a multiple of four bytes.
//!
//! [`Enc`] writes, [`Dec`] reads. Reading checks every length against the bytes left and
//! against the bound its caller gives, and never panics: a message that doesn't read is
//! [`Garbage`].

use std::fmt;

/// A message that doesn't read: shorter than its fields, a length past its bound, or a
/// value its type doesn't have (a boolean other than 0 or 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Garbage;

impl fmt::Display for Garbage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a message that does not read as XDR")
    }
}

impl std::error::Error for Garbage {}

/// What reading gives.
pub type Result<T> = std::result::Result<T, Garbage>;

/// The zeros that pad opaque data of `len` bytes to four.
fn padding(len: usize) -> usize {
    (4 - len % 4) % 4
}

/// Bytes being written.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Enc {
    buf: Vec<u8>,
}

impl Enc {
    /// Nothing written yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Nothing written yet, with room for `capacity` bytes.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    /// The bytes written.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether nothing was written.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// The bytes written.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    /// The bytes written, taken.
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// Makes room for `more` bytes.
    pub fn reserve(&mut self, more: usize) {
        self.buf.reserve(more);
    }

    /// Takes back what was written past the first `len` bytes.
    pub fn truncate(&mut self, len: usize) {
        self.buf.truncate(len);
    }

    /// An unsigned word.
    pub fn u32(&mut self, value: u32) -> &mut Self {
        self.buf.extend_from_slice(&value.to_be_bytes());
        self
    }

    /// An unsigned hyper (eight bytes).
    pub fn u64(&mut self, value: u64) -> &mut Self {
        self.buf.extend_from_slice(&value.to_be_bytes());
        self
    }

    /// A boolean: a word, 0 or 1.
    pub fn bool(&mut self, value: bool) -> &mut Self {
        self.u32(u32::from(value))
    }

    /// Opaque data of a length both sides know, padded.
    pub fn fixed(&mut self, bytes: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(bytes);
        self.buf.extend_from_slice(&[0; 3][..padding(bytes.len())]);
        self
    }

    /// Opaque data of any length, or a string: its length, then the bytes, padded. Data
    /// longer than a word can count (4 GiB) is never written: its length is cut to the
    /// largest a word holds, and the message no longer reads.
    pub fn opaque(&mut self, bytes: &[u8]) -> &mut Self {
        self.u32(u32::try_from(bytes.len()).unwrap_or(u32::MAX));
        self.fixed(bytes)
    }

    /// Writes `value` over the word at `at`, written before; nothing if there is none.
    pub fn put_u32_at(&mut self, at: usize, value: u32) {
        if let Some(word) = at.checked_add(4).and_then(|end| self.buf.get_mut(at..end)) {
            word.copy_from_slice(&value.to_be_bytes());
        }
    }
}

/// Bytes being read.
#[derive(Clone, Debug)]
pub struct Dec<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Dec<'a> {
    /// Reads `buf` from its start.
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Where it is in the bytes.
    pub fn pos(&self) -> usize {
        self.pos
    }

    /// The bytes not read yet.
    pub fn rest(&self) -> &'a [u8] {
        self.buf.get(self.pos..).unwrap_or_default()
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(len).ok_or(Garbage)?;
        let bytes = self.buf.get(self.pos..end).ok_or(Garbage)?;
        self.pos = end;
        Ok(bytes)
    }

    /// An unsigned word.
    ///
    /// # Errors
    ///
    /// Fewer than four bytes left.
    pub fn u32(&mut self) -> Result<u32> {
        let bytes = self.take(4)?;
        Ok(u32::from_be_bytes(bytes.try_into().map_err(|_| Garbage)?))
    }

    /// An unsigned hyper.
    ///
    /// # Errors
    ///
    /// Fewer than eight bytes left.
    pub fn u64(&mut self) -> Result<u64> {
        let bytes = self.take(8)?;
        Ok(u64::from_be_bytes(bytes.try_into().map_err(|_| Garbage)?))
    }

    /// A boolean: 0 or 1.
    ///
    /// # Errors
    ///
    /// Fewer than four bytes left, or another value.
    pub fn bool(&mut self) -> Result<bool> {
        match self.u32()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Garbage),
        }
    }

    /// Opaque data of `len` bytes, and its padding.
    ///
    /// # Errors
    ///
    /// Fewer bytes left.
    pub fn fixed(&mut self, len: usize) -> Result<&'a [u8]> {
        let bytes = self.take(len)?;
        self.take(padding(len))?;
        Ok(bytes)
    }

    /// Opaque data, or a string, of at most `max` bytes.
    ///
    /// # Errors
    ///
    /// A length past `max`, or fewer bytes left than it says.
    pub fn opaque(&mut self, max: usize) -> Result<&'a [u8]> {
        let len = usize::try_from(self.u32()?).map_err(|_| Garbage)?;
        if len > max {
            return Err(Garbage);
        }
        self.fixed(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_data_is_padded_to_four_bytes_and_reads_back() {
        let mut enc = Enc::new();
        enc.opaque(b"abcde")
            .u32(7)
            .bool(true)
            .u64(u64::MAX)
            .fixed(b"xy");
        assert_eq!(enc.len(), 4 + 8 + 4 + 4 + 8 + 4);
        assert_eq!(&enc.as_bytes()[..12], b"\0\0\0\x05abcde\0\0\0");
        let mut dec = Dec::new(enc.as_bytes());
        assert_eq!(dec.opaque(5), Ok(&b"abcde"[..]));
        assert_eq!(dec.u32(), Ok(7));
        assert_eq!(dec.bool(), Ok(true));
        assert_eq!(dec.u64(), Ok(u64::MAX));
        assert_eq!(dec.fixed(2), Ok(&b"xy"[..]));
        assert_eq!(dec.rest(), b"");
    }

    #[test]
    fn what_does_not_read_is_garbage() {
        assert_eq!(Dec::new(b"\0\0\0").u32(), Err(Garbage));
        assert_eq!(Dec::new(b"\0\0\0\x02").bool(), Err(Garbage));
        assert_eq!(Dec::new(b"\0\0\0\x06abcdef").opaque(5), Err(Garbage));
        // The padding is missing.
        assert_eq!(Dec::new(b"\0\0\0\x06abcdef").opaque(6), Err(Garbage));
        assert_eq!(
            Dec::new(b"\xff\xff\xff\xff").opaque(usize::MAX),
            Err(Garbage)
        );
    }

    #[test]
    fn a_word_is_written_over_only_where_one_was_written() {
        let mut enc = Enc::new();
        enc.u32(0).u32(1);
        enc.put_u32_at(4, 9);
        enc.put_u32_at(6, 9);
        enc.put_u32_at(usize::MAX, 9);
        assert_eq!(enc.as_bytes(), b"\0\0\0\0\0\0\0\x09");
    }
}
