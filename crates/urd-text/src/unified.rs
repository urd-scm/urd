//! Unified diffs: the changes between two files, with the unchanged lines around them, in
//! the format that `patch`, `git apply` and review tools read.

use std::convert::Infallible;
use std::fmt;
use std::io;
use std::ops::Range;

use crate::{Hunk, Lines, diff};

/// How many unchanged lines are shown before and after each change, unless the caller says
/// otherwise: 3, as `diff -u` and git show.
pub const CONTEXT: u32 = 3;

/// The line written after a line that has no newline, which only the last line of a file
/// can be.
const NO_NEWLINE: &[u8] = b"\\ No newline at end of file\n";

/// A hunk of a unified diff: a range of lines of each file, which holds one or more
/// changes and the unchanged lines shown around them.
///
/// Line numbers are as in [`Lines`]: they count from 0. The header written for the hunk
/// counts from 1 (see the [crate documentation](crate#unified-diffs)).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UnifiedHunk {
    /// The hunk's lines of the old file: its unchanged and removed lines.
    pub before: Range<u32>,
    /// The hunk's lines of the new file: its unchanged and added lines.
    pub after: Range<u32>,
    /// The changes inside the hunk, in order, as [`diff`] gave them. Never empty.
    pub changes: Vec<Hunk>,
}

/// The unified diff of two files: their changes grouped into hunks, with the unchanged lines
/// around them. [`Unified::write_to`] writes it.
///
/// It borrows the two files. See the [crate documentation](crate#unified-diffs) for the
/// format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unified<'a> {
    before: &'a [u8],
    after: &'a [u8],
    hunks: Vec<UnifiedHunk>,
    /// Where the lines of each hunk sit in the two files, as ranges of bytes, in the order
    /// of `hunks`.
    spans: Vec<(Range<usize>, Range<usize>)>,
}

/// The unified diff of `before` and `after`, with `context` unchanged lines around each
/// change.
///
/// The changes are those of [`diff`]. Any `context` is accepted: 0 shows the changes alone
/// (`git apply` must be given `--unidiff-zero` to apply such a diff), and [`u32::MAX`]
/// shows the whole files around them. The result is a function of the two
/// files and `context` alone. See the [crate documentation](crate#unified-diffs) for the
/// grouping and the format.
pub fn unified<'a>(before: &Lines<'a>, after: &Lines<'a>, context: u32) -> Unified<'a> {
    // `group` and `new` fail only if the diff contradicts itself, which a correct diff
    // never does. One hunk that replaces the whole file is still a true diff then.
    group(diff(before, after), before.len(), after.len(), context)
        .and_then(|hunks| Unified::new(before, after, hunks))
        .unwrap_or_else(|| Unified::whole(before, after))
}

/// Groups changes into hunks, with up to `context` unchanged lines around each change. Two
/// changes with at most `2 × context` unchanged lines between them share a hunk.
///
/// `None` if the changes contradict themselves: out of order, touching, reversed, empty,
/// past the end of a file, or with runs of unchanged lines that differ in length between
/// the two files.
fn group(changes: Vec<Hunk>, old_len: u32, new_len: u32, context: u32) -> Option<Vec<UnifiedHunk>> {
    // Twice a `u32` fits in a `u64`.
    let join = u64::from(context) * 2;
    let mut groups: Vec<Vec<Hunk>> = Vec::new();
    // Where the previous change ended in each file.
    let (mut old_end, mut new_end) = (0, 0);
    for change in changes {
        let unchanged = change.before.start.checked_sub(old_end)?;
        let ordered = change.after.start.checked_sub(new_end)? == unchanged
            && change.before.start <= change.before.end
            && change.after.start <= change.after.end
            && !(change.before.is_empty() && change.after.is_empty())
            && change.before.end <= old_len
            && change.after.end <= new_len
            && (groups.is_empty() || unchanged > 0);
        if !ordered {
            return None;
        }
        (old_end, new_end) = (change.before.end, change.after.end);
        match groups.last_mut() {
            Some(last) if u64::from(unchanged) <= join => last.push(change),
            _ => groups.push(vec![change]),
        }
    }
    if old_len.checked_sub(old_end)? != new_len.checked_sub(new_end)? {
        return None;
    }

    let mut hunks = Vec::with_capacity(groups.len());
    // Where the previous hunk's last change ended in the old file.
    let mut previous_end = 0;
    let mut groups = groups.into_iter().peekable();
    while let Some(changes) = groups.next() {
        let (first, last) = (changes.first()?, changes.last()?);
        // The unchanged lines before the first change, back to the previous change or the
        // start of the file, and after the last change, up to the next change or the end
        // of the file. The two files have the same number of each.
        let lead = context.min(first.before.start.checked_sub(previous_end)?);
        let next_start = match groups.peek().and_then(|next| next.first()) {
            Some(next) => next.before.start,
            None => old_len,
        };
        let trail = context.min(next_start.checked_sub(last.before.end)?);
        let before = first.before.start.checked_sub(lead)?..last.before.end.checked_add(trail)?;
        let after = first.after.start.checked_sub(lead)?..last.after.end.checked_add(trail)?;
        previous_end = last.before.end;
        hunks.push(UnifiedHunk {
            before,
            after,
            changes,
        });
    }
    Some(hunks)
}

impl<'a> Unified<'a> {
    /// The diff made of `hunks`; `None` if a hunk's lines are not lines of the files.
    fn new(before: &Lines<'a>, after: &Lines<'a>, hunks: Vec<UnifiedHunk>) -> Option<Self> {
        let spans = hunks
            .iter()
            .map(|hunk| {
                Some((
                    before.span(hunk.before.clone())?,
                    after.span(hunk.after.clone())?,
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            before: before.bytes(),
            after: after.bytes(),
            hunks,
            spans,
        })
    }

    /// The diff that replaces the whole of `before` by the whole of `after`: one hunk, or
    /// none if both files are empty.
    fn whole(before: &Lines<'a>, after: &Lines<'a>) -> Self {
        let (old_len, new_len) = (before.len(), after.len());
        let (hunks, spans) = if old_len == 0 && new_len == 0 {
            (Vec::new(), Vec::new())
        } else {
            let change = Hunk {
                before: 0..old_len,
                after: 0..new_len,
            };
            let hunk = UnifiedHunk {
                before: change.before.clone(),
                after: change.after.clone(),
                changes: vec![change],
            };
            let span = (0..before.bytes().len(), 0..after.bytes().len());
            (vec![hunk], vec![span])
        };
        Self {
            before: before.bytes(),
            after: after.bytes(),
            hunks,
            spans,
        }
    }
}

impl Unified<'_> {
    /// The hunks, in order. They don't overlap, and none is empty.
    pub fn hunks(&self) -> &[UnifiedHunk] {
        &self.hunks
    }

    /// Whether there is no hunk, which is when the two files are equal.
    pub fn is_empty(&self) -> bool {
        self.hunks.is_empty()
    }

    /// How many lines the new file adds, over all hunks: the lines written with `+`.
    pub fn added(&self) -> u64 {
        self.changes().map(|change| len(&change.after)).sum()
    }

    /// How many lines of the old file are removed, over all hunks: the lines written with
    /// `-`.
    pub fn removed(&self) -> u64 {
        self.changes().map(|change| len(&change.before)).sum()
    }

    fn changes(&self) -> impl Iterator<Item = &Hunk> {
        self.hunks.iter().flat_map(|hunk| &hunk.changes)
    }

    /// Writes the diff to `out`, hunk by hunk and a line at a time.
    ///
    /// Nothing is held in memory but the hunks, so a diff larger than memory can be written
    /// to a pipe. Each line is its own write: wrap a writer that makes a system call for
    /// each write, such as a file, in an [`io::BufWriter`].
    ///
    /// # Errors
    ///
    /// The first error of `out`. Nothing more is written after it.
    pub fn write_to<W: io::Write + ?Sized>(&self, out: &mut W) -> io::Result<()> {
        self.write(|bytes| out.write_all(bytes))
    }

    /// The diff, as [`Unified::write_to`] writes it.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let Ok(()) = self.write(|bytes| {
            out.extend_from_slice(bytes);
            Ok::<(), Infallible>(())
        });
        out
    }

    /// Hands the bytes of the diff to `put`, in order, a line at most at a time.
    fn write<E>(&self, mut put: impl FnMut(&[u8]) -> Result<(), E>) -> Result<(), E> {
        for (hunk, (old_span, new_span)) in self.hunks.iter().zip(&self.spans) {
            let header = format!("@@ -{} +{} @@\n", Side(&hunk.before), Side(&hunk.after));
            put(header.as_bytes())?;

            let mut old = lines(self.before, old_span);
            let mut new = lines(self.after, new_span);
            // The first line of the old file not written yet.
            let mut at = hunk.before.start;
            for change in &hunk.changes {
                // The unchanged lines before the change are the same in both files: they
                // are written from the old one.
                let unchanged = change.before.start.saturating_sub(at);
                for _ in 0..unchanged {
                    put_line(&mut put, b' ', old.next())?;
                    new.next();
                }
                for _ in change.before.clone() {
                    put_line(&mut put, b'-', old.next())?;
                }
                for _ in change.after.clone() {
                    put_line(&mut put, b'+', new.next())?;
                }
                at = change.before.end;
            }
            // The unchanged lines after the last change: the rest of the hunk.
            for line in old {
                put_line(&mut put, b' ', Some(line))?;
            }
        }
        Ok(())
    }
}

/// The lines of `file` within `span`, which starts and ends between lines.
fn lines<'a>(file: &'a [u8], span: &Range<usize>) -> impl Iterator<Item = &'a [u8]> {
    file.get(span.clone())
        .unwrap_or_default()
        .split_inclusive(|&b| b == b'\n')
}

/// Writes a line of a hunk: `prefix`, then the line. A line without a newline gets one,
/// then the marker that says the file lacks it. Nothing for a missing line, which a hunk of
/// this diff never asks for.
fn put_line<E>(
    put: &mut impl FnMut(&[u8]) -> Result<(), E>,
    prefix: u8,
    line: Option<&[u8]>,
) -> Result<(), E> {
    let Some(line) = line else {
        return Ok(());
    };
    put(&[prefix])?;
    put(line)?;
    if !line.ends_with(b"\n") {
        put(b"\n")?;
        put(NO_NEWLINE)?;
    }
    Ok(())
}

/// The number of lines in a range.
fn len(lines: &Range<u32>) -> u64 {
    u64::from(lines.end.saturating_sub(lines.start))
}

/// One side of a hunk's header: `S,L`, or `S` alone when `L` is 1. `S` counts from 1, but
/// an empty range names the line before it, 0 at the start of the file.
struct Side<'r>(&'r Range<u32>);

impl fmt::Display for Side<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (start, len) = (u64::from(self.0.start), len(self.0));
        match len {
            0 => write!(f, "{start},0"),
            1 => write!(f, "{}", start + 1),
            _ => write!(f, "{},{len}", start + 1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(before: Range<u32>, after: Range<u32>) -> Hunk {
        Hunk { before, after }
    }

    // A correct diff never contradicts itself, so these can't be reached from `unified`.
    #[test]
    fn changes_that_contradict_themselves_are_refused() {
        #[allow(clippy::reversed_empty_ranges, reason = "a reversed range is refused")]
        let reversed = 2..1;
        for changes in [
            // Out of order, overlapping, touching.
            vec![change(3..4, 3..4), change(1..2, 1..2)],
            vec![change(1..3, 1..3), change(2..4, 2..4)],
            vec![change(1..2, 1..2), change(2..3, 2..3)],
            // Reversed, empty.
            vec![change(reversed.clone(), 1..2)],
            vec![change(1..2, reversed)],
            vec![change(1..1, 1..1)],
            // Past the end of a file.
            vec![change(4..6, 4..5)],
            vec![change(4..5, 4..6)],
            // Unchanged runs of different lengths.
            vec![change(1..2, 2..3)],
            vec![change(1..2, 1..2), change(3..4, 4..5)],
            vec![change(1..2, 1..3)],
        ] {
            assert_eq!(group(changes.clone(), 5, 5, 3), None, "{changes:?}");
        }
        assert!(group(vec![change(1..2, 1..2)], 5, 5, 3).is_some());
    }

    // What `unified` falls back to if a diff ever contradicted itself.
    #[test]
    fn a_whole_file_replaced_is_one_hunk() {
        let empty = Lines::new(b"").unwrap();
        let two = Lines::new(b"a\nb").unwrap();
        assert!(Unified::whole(&empty, &empty).is_empty());
        let removed = Unified::whole(&two, &empty);
        assert_eq!(
            removed.hunks(),
            [UnifiedHunk {
                before: 0..2,
                after: 0..0,
                changes: vec![change(0..2, 0..0)],
            }]
        );
        assert_eq!(
            removed.to_bytes(),
            b"@@ -1,2 +0,0 @@\n-a\n-b\n\\ No newline at end of file\n"
        );
        let added = Unified::whole(&empty, &two);
        assert_eq!(
            added.to_bytes(),
            b"@@ -0,0 +1,2 @@\n+a\n+b\n\\ No newline at end of file\n"
        );
    }
}
