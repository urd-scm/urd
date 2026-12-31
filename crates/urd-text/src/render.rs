//! Conflict markers: a merge rendered as one file.

use std::iter;
use std::ops::Range;

use crate::{Merge, TextError, merge};

/// The names written after the conflict markers, to tell the reader where each side comes
/// from. A label must not hold a line break; an empty label writes the marker alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Labels<'a> {
    /// After the marker that opens a conflict, before the left side.
    pub left: &'a str,
    /// After the marker before the base.
    pub base: &'a str,
    /// After the marker that closes a conflict, after the right side.
    pub right: &'a str,
}

impl Labels<'_> {
    /// Refuses labels that hold a line break.
    pub(crate) fn check(&self) -> Result<(), TextError> {
        for label in [self.left, self.base, self.right] {
            if label.bytes().any(|b| b == b'\n' || b == b'\r') {
                return Err(TextError::LineBreakInLabel);
            }
        }
        Ok(())
    }
}

/// The length of the markers when no line of the files could be taken for one.
const MARKER_LEN: usize = 7;

/// The characters markers are made of.
const MARKER_CHARS: &[u8] = b"<|=>";

impl Merge<'_> {
    /// The merge as one file, with each conflict between markers.
    ///
    /// A clean merge renders as its [content](Merge::content). Otherwise the chunks that
    /// aren't conflicts are written as the merge takes them, and each conflict as its
    /// left, base and right slices between marker lines. See the
    /// [crate documentation](crate) for the markers, their length and their line ending.
    ///
    /// # Errors
    ///
    /// [`TextError::LineBreakInLabel`] if a label holds `\n` or `\r`, conflicts or not.
    pub fn render(&self, labels: &Labels<'_>) -> Result<Vec<u8>, TextError> {
        labels.check()?;
        if let Some(content) = self.content() {
            return Ok(content);
        }

        let (base, left, right) = (self.base(), self.left(), self.right());
        let markers = Markers {
            len: marker_len([base, left, right]),
            eol: line_ending([left, right, base]),
        };
        let mut out = Vec::with_capacity(base.len() + left.len() + right.len());
        for chunk in self.chunks() {
            if let Some(taken) = self.taken(chunk) {
                out.extend_from_slice(taken);
                continue;
            }
            markers.line(&mut out, b'<', labels.left);
            markers.side(&mut out, slice(left, &chunk.left));
            markers.line(&mut out, b'|', labels.base);
            markers.side(&mut out, slice(base, &chunk.base));
            markers.line(&mut out, b'=', "");
            markers.side(&mut out, slice(right, &chunk.right));
            markers.line(&mut out, b'>', labels.right);
        }
        Ok(out)
    }
}

/// A slice of a file. The chunks of a merge are its own, so their ranges are within its
/// files: the empty slice is never used.
pub(crate) fn slice<'a>(file: &'a [u8], range: &Range<usize>) -> &'a [u8] {
    file.get(range.clone()).unwrap_or_default()
}

/// How markers are written in one rendering.
pub(crate) struct Markers {
    pub(crate) len: usize,
    pub(crate) eol: &'static [u8],
}

impl Markers {
    /// A marker line: the marker, a space and the label if there is one, the line ending.
    pub(crate) fn line(&self, out: &mut Vec<u8>, c: u8, label: &str) {
        out.extend(iter::repeat_n(c, self.len));
        if !label.is_empty() {
            out.push(b' ');
            out.extend_from_slice(label.as_bytes());
        }
        out.extend_from_slice(self.eol);
    }

    /// A side of a conflict, with the line ending added if its last line has none, so that
    /// the next marker starts its own line.
    pub(crate) fn side(&self, out: &mut Vec<u8>, side: &[u8]) {
        out.extend_from_slice(side);
        if side.last().is_some_and(|&b| b != b'\n') {
            out.extend_from_slice(self.eol);
        }
    }
}

/// The length of the markers: 7, or one more than the longest run of one marker character
/// that starts a line of one of the files, when that run is 7 or longer. A line of the
/// files then can't be taken for a marker.
fn marker_len(files: [&[u8]; 3]) -> usize {
    marker_len_of(files.iter().map(|file| marker_run(file)).max().unwrap_or(0))
}

/// The longest run of one marker character that starts a line of `file`.
pub(crate) fn marker_run(file: &[u8]) -> usize {
    file.split(|&b| b == b'\n')
        .filter_map(|line| {
            let first = *line.first()?;
            MARKER_CHARS
                .contains(&first)
                .then(|| line.iter().take_while(|&&b| b == first).count())
        })
        .max()
        .unwrap_or(0)
}

/// The length of the markers when the longest run of one marker character that starts a
/// line is `longest`.
pub(crate) fn marker_len_of(longest: usize) -> usize {
    if longest >= MARKER_LEN {
        longest.saturating_add(1)
    } else {
        MARKER_LEN
    }
}

/// The line ending of the markers: `\r\n` if the first terminated line of the first file
/// that has one ends with `\r\n`, else `\n`.
pub(crate) fn line_ending(files: [&[u8]; 3]) -> &'static [u8] {
    for file in files {
        if let Some(at) = file.iter().position(|&b| b == b'\n') {
            let crlf = at.checked_sub(1).and_then(|before| file.get(before)) == Some(&b'\r');
            return if crlf { b"\r\n" } else { b"\n" };
        }
    }
    b"\n"
}

/// The labels of the markers of a conflict a changeset holds, as a working copy writes it:
/// our side (the work rebased), the base, their side (what it was rebased onto).
pub const HELD_LABELS: Labels<'static> = Labels {
    left: "ours",
    base: "base",
    right: "theirs",
};

/// The file a working copy writes for a conflict a changeset holds between the files
/// `base`, `ours` and `theirs` (a side that holds no file is empty): their merge, each
/// conflict between markers labelled [`HELD_LABELS`], the base's lines included; `None` if
/// a file is not text or has too many lines, whose sides a working copy writes whole.
pub fn held_markers(base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    merge(base, ours, theirs).ok()?.render(&HELD_LABELS).ok()
}

/// Whether `bytes` still hold conflict markers: a line that opens a conflict (7 `<` or
/// more, then the end of the line or a space) and, after it, one that closes it (as many
/// `>` or more). What resolves a file takes its markers out.
pub fn has_markers(bytes: &[u8]) -> bool {
    let mut lines = bytes.split(|&b| b == b'\n');
    lines.any(|line| marker_line(line, b'<')) && lines.any(|line| marker_line(line, b'>'))
}

/// Whether `line` is a marker of `c`: at least [`MARKER_LEN`] of it, then nothing, a space
/// or a carriage return.
fn marker_line(line: &[u8], c: u8) -> bool {
    let run = line.iter().take_while(|&&b| b == c).count();
    run >= MARKER_LEN && matches!(line.get(run), None | Some(b' ' | b'\r'))
}
