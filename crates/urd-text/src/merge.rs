//! The three-way merge.

use std::ops::Range;

use crate::{Hunk, Lines, TextError, diff, is_text};

/// What a [`Chunk`] of a merge holds, and what the merged file takes from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// No side changed these lines: the three slices are equal. The merge takes them.
    Same,
    /// Only the left side changed these lines: the base and right slices are equal. The
    /// merge takes the left slice.
    Left,
    /// Only the right side changed these lines: the base and left slices are equal. The
    /// merge takes the right slice.
    Right,
    /// Both sides made the same change: the left and right slices are equal. The merge
    /// takes them.
    Both,
    /// The sides changed these lines in different ways: the left and right slices differ.
    /// The merge can't choose.
    Conflict,
}

/// A part of a merge: a slice of each of the three files, as ranges of bytes.
///
/// The chunks of a merge cut the three files in step: see [`Merge::chunks`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Chunk {
    /// What the chunk holds.
    pub kind: Kind,
    /// Its slice of the base.
    pub base: Range<usize>,
    /// Its slice of the left side.
    pub left: Range<usize>,
    /// Its slice of the right side.
    pub right: Range<usize>,
}

/// The result of a three-way merge: the three files, cut into [`Chunk`]s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merge<'a> {
    base: &'a [u8],
    left: &'a [u8],
    right: &'a [u8],
    chunks: Vec<Chunk>,
    conflicts: usize,
}

impl<'a> Merge<'a> {
    /// The base file.
    pub fn base(&self) -> &'a [u8] {
        self.base
    }

    /// The left file.
    pub fn left(&self) -> &'a [u8] {
        self.left
    }

    /// The right file.
    pub fn right(&self) -> &'a [u8] {
        self.right
    }

    /// The chunks, in order.
    ///
    /// Their `base` ranges follow each other without gaps and cover the base exactly, and
    /// the same holds for `left` and `right`. No chunk is empty in all three files, and
    /// chunks cut files only between lines. Two chunks that follow each other differ in
    /// kind. Each [`Kind`] says which slices are equal.
    pub fn chunks(&self) -> &[Chunk] {
        &self.chunks
    }

    /// Whether the merge has no conflict.
    pub fn is_clean(&self) -> bool {
        self.conflicts == 0
    }

    /// The number of chunks that are conflicts.
    pub fn conflicts(&self) -> usize {
        self.conflicts
    }

    /// The merged file, if the merge is clean: the slice each chunk's kind takes, in order.
    pub fn content(&self) -> Option<Vec<u8>> {
        if !self.is_clean() {
            return None;
        }
        let mut content = Vec::new();
        for chunk in &self.chunks {
            content.extend_from_slice(self.taken(chunk)?);
        }
        Some(content)
    }

    /// The slice the merge takes from a chunk, or `None` for a conflict.
    pub(crate) fn taken(&self, chunk: &Chunk) -> Option<&'a [u8]> {
        match chunk.kind {
            Kind::Same => self.base.get(chunk.base.clone()),
            Kind::Left | Kind::Both => self.left.get(chunk.left.clone()),
            Kind::Right => self.right.get(chunk.right.clone()),
            Kind::Conflict => None,
        }
    }
}

/// Merges `left` and `right`, two versions of the file `base`.
///
/// See the [crate documentation](crate) for the rules and the laws of the result.
///
/// # Errors
///
/// - [`TextError::NotText`] if no whole-file case applies and one of the three files is
///   binary. The caller decides what that means, usually a conflict.
/// - [`TextError::TooManyLines`] if a file holds more than [`MAX_LINES`](crate::MAX_LINES)
///   lines.
pub fn merge<'a>(base: &'a [u8], left: &'a [u8], right: &'a [u8]) -> Result<Merge<'a>, TextError> {
    let chunks = if let Some(kind) = whole_file(base, left, right) {
        whole(kind, base, left, right)
    } else {
        if !(is_text(base) && is_text(left) && is_text(right)) {
            return Err(TextError::NotText);
        }
        let base_lines = Lines::new(base)?;
        let left_lines = Lines::new(left)?;
        let right_lines = Lines::new(right)?;
        // `line_merge` fails only if a diff contradicts itself, which a correct diff never
        // does. A conflict over the whole files keeps every edit even then.
        line_merge(&base_lines, &left_lines, &right_lines)
            .unwrap_or_else(|| whole(Kind::Conflict, base, left, right))
    };
    let conflicts = chunks
        .iter()
        .filter(|chunk| chunk.kind == Kind::Conflict)
        .count();
    Ok(Merge {
        base,
        left,
        right,
        chunks,
        conflicts,
    })
}

/// The kind of the single chunk of a merge that needs no line merge, if there is one.
fn whole_file(base: &[u8], left: &[u8], right: &[u8]) -> Option<Kind> {
    if left == right {
        Some(if base == left { Kind::Same } else { Kind::Both })
    } else if base == left {
        Some(Kind::Right)
    } else if base == right {
        Some(Kind::Left)
    } else {
        None
    }
}

/// A single chunk over the whole files, or none if all three are empty.
fn whole(kind: Kind, base: &[u8], left: &[u8], right: &[u8]) -> Vec<Chunk> {
    if base.is_empty() && left.is_empty() && right.is_empty() {
        return Vec::new();
    }
    vec![Chunk {
        kind,
        base: 0..base.len(),
        left: 0..left.len(),
        right: 0..right.len(),
    }]
}

/// One side, as the merge walks the base: the hunks of its diff not taken yet, and a line
/// of the base with its match in the side, from which unchanged lines match one to one.
struct Cursor<'h> {
    hunks: &'h [Hunk],
    from_base: u32,
    from_side: u32,
}

impl<'h> Cursor<'h> {
    fn new(hunks: &'h [Hunk]) -> Self {
        Self {
            hunks,
            from_base: 0,
            from_side: 0,
        }
    }

    /// The line of the side that matches line `line` of the base, which no hunk taken
    /// yet covers or follows.
    fn map(&self, line: u32) -> Option<u32> {
        self.from_side
            .checked_add(line.checked_sub(self.from_base)?)
    }

    /// The next hunk, if it starts at or before line `end` of the base.
    fn next_by(&self, end: u32) -> Option<&'h Hunk> {
        self.hunks.first().filter(|hunk| hunk.before.start <= end)
    }

    /// Takes the next hunk. `None` if there is none or if it doesn't start where the
    /// unchanged lines before it lead, which a correct diff never does.
    fn take(&mut self) -> Option<()> {
        let (hunk, rest) = self.hunks.split_first()?;
        if self.map(hunk.before.start)? != hunk.after.start {
            return None;
        }
        self.hunks = rest;
        self.from_base = hunk.before.end;
        self.from_side = hunk.after.end;
        Some(())
    }
}

/// The three files, and the chunks found so far.
struct Chunker<'l, 'a> {
    base: &'l Lines<'a>,
    left: &'l Lines<'a>,
    right: &'l Lines<'a>,
    chunks: Vec<Chunk>,
}

impl Chunker<'_, '_> {
    /// Adds a chunk, given as ranges of lines, unless it is empty in all three files.
    fn push(
        &mut self,
        kind: Kind,
        base: Range<u32>,
        left: Range<u32>,
        right: Range<u32>,
    ) -> Option<()> {
        let chunk = Chunk {
            kind,
            base: self.base.span(base)?,
            left: self.left.span(left)?,
            right: self.right.span(right)?,
        };
        if !(chunk.base.is_empty() && chunk.left.is_empty() && chunk.right.is_empty()) {
            self.chunks.push(chunk);
        }
        Some(())
    }

    /// The bytes of a range of lines.
    fn bytes<'s>(lines: &Lines<'s>, range: Range<u32>) -> Option<&'s [u8]> {
        lines.bytes().get(lines.span(range)?)
    }

    /// Adds the chunks of a changed region: lines `base` of the base, `left` of the left
    /// side and `right` of the right side, which hunks of the sides said have changed.
    fn region(
        &mut self,
        base: Range<u32>,
        left: Range<u32>,
        right: Range<u32>,
        changed: (bool, bool),
    ) -> Option<()> {
        let b = Self::bytes(self.base, base.clone())?;
        let l = Self::bytes(self.left, left.clone())?;
        let r = Self::bytes(self.right, right.clone())?;
        let kind = match changed {
            (true, false) => Kind::Left,
            (false, true) => Kind::Right,
            _ if l == r => Kind::Both,
            _ if l == b => Kind::Right,
            _ if r == b => Kind::Left,
            _ => Kind::Conflict,
        };
        if kind != Kind::Conflict {
            return self.push(kind, base, left, right);
        }

        // Narrow the conflict: the lines both sides share at its start, then at the end
        // of what remains, are agreed. The base stays whole.
        let start = common_run(self.left, left.clone(), self.right, right.clone());
        let left_rest = left.start.checked_add(start)?..left.end;
        let right_rest = right.start.checked_add(start)?..right.end;
        let end = common_run(
            self.left,
            left_rest.clone().rev(),
            self.right,
            right_rest.clone().rev(),
        );
        let left_mid = left_rest.start..left_rest.end.checked_sub(end)?;
        let right_mid = right_rest.start..right_rest.end.checked_sub(end)?;

        self.push(
            Kind::Both,
            base.start..base.start,
            left.start..left_mid.start,
            right.start..right_mid.start,
        )?;
        self.push(
            Kind::Conflict,
            base.clone(),
            left_mid.clone(),
            right_mid.clone(),
        )?;
        self.push(
            Kind::Both,
            base.end..base.end,
            left_mid.end..left.end,
            right_mid.end..right.end,
        )
    }
}

/// How many lines `a` and `b` share, taken in step from the two lists of line numbers.
fn common_run(
    a: &Lines<'_>,
    a_lines: impl Iterator<Item = u32>,
    b: &Lines<'_>,
    b_lines: impl Iterator<Item = u32>,
) -> u32 {
    let shared = a_lines
        .zip(b_lines)
        .take_while(|&(i, j)| matches!((a.get(i), b.get(j)), (Some(x), Some(y)) if x == y))
        .count();
    // At most the length of a range of `u32` line numbers.
    u32::try_from(shared).unwrap_or(u32::MAX)
}

/// The line merge of three text files. `None` only if a diff contradicts itself.
fn line_merge(base: &Lines<'_>, left: &Lines<'_>, right: &Lines<'_>) -> Option<Vec<Chunk>> {
    let left_hunks = diff(base, left);
    let right_hunks = diff(base, right);
    let mut l = Cursor::new(&left_hunks);
    let mut r = Cursor::new(&right_hunks);
    let mut out = Chunker {
        base,
        left,
        right,
        chunks: Vec::new(),
    };

    // The base lines before `done` are in chunks already.
    let mut done = 0;
    loop {
        // The next changed region starts at the next hunk of either side.
        let start = match (l.hunks.first(), r.hunks.first()) {
            (None, None) => break,
            (Some(hunk), None) | (None, Some(hunk)) => hunk.before.start,
            (Some(a), Some(b)) => a.before.start.min(b.before.start),
        };
        // The lines since the last region are unchanged on both sides.
        let (left_start, right_start) = (l.map(start)?, r.map(start)?);
        out.push(
            Kind::Same,
            done..start,
            l.map(done)?..left_start,
            r.map(done)?..right_start,
        )?;

        // The region grows while a hunk of either side overlaps or touches it.
        let mut end = start;
        let mut changed = (false, false);
        loop {
            if let Some(hunk) = l.next_by(end) {
                end = end.max(hunk.before.end);
                l.take()?;
                changed.0 = true;
            } else if let Some(hunk) = r.next_by(end) {
                end = end.max(hunk.before.end);
                r.take()?;
                changed.1 = true;
            } else {
                break;
            }
        }
        out.region(
            start..end,
            left_start..l.map(end)?,
            right_start..r.map(end)?,
            changed,
        )?;
        done = end;
    }

    let end = base.len();
    let (left_end, right_end) = (l.map(end)?, r.map(end)?);
    if left_end != left.len() || right_end != right.len() {
        return None;
    }
    out.push(
        Kind::Same,
        done..end,
        l.map(done)?..left_end,
        r.map(done)?..right_end,
    )?;
    Some(out.chunks)
}
