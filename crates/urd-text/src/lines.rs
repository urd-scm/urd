//! Files as lines, and the test that tells text from binary.

use std::ops::Range;

use crate::TextError;

/// The most lines a file may hold: 2^30 − 1, about a billion.
///
/// The line diff numbers lines with `i32`, and counts the distinct lines of two files, then
/// twice that, in a `u32`. Two files at this limit stay within both. A file that holds more
/// lines is refused with [`TextError::TooManyLines`], never truncated.
pub const MAX_LINES: u32 = (1 << 30) - 1;

/// How many bytes from the start of a file [`is_text`] looks at.
pub const TEXT_PROBE_LEN: usize = 8000;

/// Whether `bytes` is text: its first [`TEXT_PROBE_LEN`] bytes hold no NUL byte.
///
/// Nothing is decoded, so text need not be valid UTF-8. A NUL byte further on does not
/// make a file binary.
pub fn is_text(bytes: &[u8]) -> bool {
    let probe = bytes.get(..TEXT_PROBE_LEN).unwrap_or(bytes);
    !probe.contains(&0)
}

/// A file cut into lines.
///
/// A line is a run of bytes that ends with `\n`, the `\n` included; the last line of a file
/// may lack it. An empty file has no lines, and no line is empty. `\r` is an ordinary
/// byte, so `a\r\n` and `a\n` are different lines. Lines are numbered from 0, with `u32`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lines<'a> {
    bytes: &'a [u8],
    /// Where each line starts, then the length of the file: line `i` is
    /// `bounds[i]..bounds[i + 1]`. Never empty, starts with 0, strictly increasing.
    bounds: Vec<usize>,
}

impl<'a> Lines<'a> {
    /// Cuts `bytes` into lines.
    ///
    /// # Errors
    ///
    /// [`TextError::TooManyLines`] if the file holds more than [`MAX_LINES`] lines.
    pub fn new(bytes: &'a [u8]) -> Result<Self, TextError> {
        Self::with_limit(bytes, MAX_LINES)
    }

    /// [`Lines::new`] with another limit, so that the limit can be tested on small files.
    fn with_limit(bytes: &'a [u8], max_lines: u32) -> Result<Self, TextError> {
        let max_lines = usize::try_from(max_lines).map_err(|_| TextError::TooManyLines)?;
        let mut bounds = vec![0];
        let mut end = 0;
        for line in bytes.split_inclusive(|&b| b == b'\n') {
            if bounds.len() > max_lines {
                return Err(TextError::TooManyLines);
            }
            end += line.len();
            bounds.push(end);
        }
        Ok(Self { bytes, bounds })
    }

    /// The whole file.
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// The number of lines.
    pub fn len(&self) -> u32 {
        // `bounds` holds one more entry than there are lines, and `new` refuses a file
        // with more than `MAX_LINES` lines, so this neither wraps nor saturates.
        u32::try_from(self.bounds.len().saturating_sub(1)).unwrap_or(u32::MAX)
    }

    /// Whether the file has no lines, which is when it is empty.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Line `index`, its newline included, if there is such a line.
    pub fn get(&self, index: u32) -> Option<&'a [u8]> {
        self.bytes.get(self.span(index..index.checked_add(1)?)?)
    }

    /// Where the lines `lines` sit in the file, as a range of bytes; `None` if the range is
    /// reversed or goes past the last line. An empty range of lines gives an empty range of
    /// bytes, at the start of its line or at the end of the file.
    pub fn span(&self, lines: Range<u32>) -> Option<Range<usize>> {
        if lines.start > lines.end {
            return None;
        }
        let start = *self.bounds.get(usize::try_from(lines.start).ok()?)?;
        let end = *self.bounds.get(usize::try_from(lines.end).ok()?)?;
        Some(start..end)
    }

    /// The lines, in order.
    pub fn iter(&self) -> impl Iterator<Item = &'a [u8]> {
        self.bounds
            .windows(2)
            .filter_map(|pair| self.bytes.get(*pair.first()?..*pair.get(1)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A file at the real limit takes a gigabyte, so the limit is tested on small files.
    #[test]
    fn a_file_with_more_lines_than_the_limit_is_refused() {
        let at_limit = Lines::with_limit(b"a\nb\nc", 3).unwrap();
        assert_eq!(at_limit.len(), 3);
        assert_eq!(
            Lines::with_limit(b"a\nb\nc\n", 3).map(|lines| lines.len()),
            Ok(3)
        );
        assert_eq!(
            Lines::with_limit(b"a\nb\nc\nd", 3),
            Err(TextError::TooManyLines)
        );
        assert_eq!(
            Lines::with_limit(b"\n\n\n\n", 3),
            Err(TextError::TooManyLines)
        );
        assert_eq!(Lines::with_limit(b"", 0).map(|lines| lines.len()), Ok(0));
        assert_eq!(Lines::with_limit(b"a", 0), Err(TextError::TooManyLines));
    }
}
