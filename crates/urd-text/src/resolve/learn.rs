//! Step 5's memory: what a person settled, read back from the file committed.
//!
//! The resolution's settled lines, put end to end, are compared with the committed file by
//! the line diff. A conflict sits between two of those lines (or at an edge of the file);
//! its place in the committed file is certain when the settled lines around it, up to
//! [`CONTEXT`] on each side, are all unchanged and follow each other there as they do in
//! the resolution. Then the committed lines between them are what took its place. A place
//! that is not certain teaches nothing: a resolution read at the wrong place would settle
//! the next conflict wrongly, where a resolution not read only leaves it to a person.

use super::Piece;
use crate::{Lines, diff};

/// How many settled lines on each side of a conflict must be found unchanged around it.
const CONTEXT: u32 = 3;

/// The length of the conflict markers: a committed line that starts with this many `<` or
/// `>` still holds a conflict.
const MARKER_LEN: usize = 7;

/// A conflict settled by a person or an agent, read back from the file they committed: its
/// three sides and the lines that took its place.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Learned {
    /// The base's lines of the conflict.
    pub base: Vec<u8>,
    /// Our side's lines.
    pub ours: Vec<u8>,
    /// Their side's lines.
    pub theirs: Vec<u8>,
    /// The lines that took its place.
    pub resolution: Vec<u8>,
}

/// What `committed` settled of the conflicts of `pieces`.
pub(super) fn learn(pieces: &[Piece], committed: &[u8]) -> Vec<Learned> {
    // The settled lines end to end, and where each conflict sits among them, as the
    // number of settled lines before it.
    let mut settled = Vec::new();
    let mut at = Vec::new();
    for piece in pieces {
        match piece {
            Piece::Clean(bytes) => settled.extend_from_slice(bytes),
            Piece::Conflict(hunk) => at.push((settled.len(), hunk)),
        }
    }
    if at.is_empty() {
        return Vec::new();
    }
    let (Ok(settled_lines), Ok(committed_lines)) = (Lines::new(&settled), Lines::new(committed))
    else {
        return Vec::new();
    };
    // Each settled line's match in the committed file, if it is unchanged.
    let len = settled_lines.len();
    let mut matched: Vec<Option<u32>> = vec![None; usize::try_from(len).unwrap_or(0)];
    let mut from_settled = 0;
    let mut from_committed = 0u32;
    let mark = |from: u32, to: u32, offset: u32, matched: &mut Vec<Option<u32>>| {
        for (k, line) in (from..to).enumerate() {
            if let Some(slot) = matched.get_mut(line as usize) {
                *slot = offset.checked_add(u32::try_from(k).unwrap_or(u32::MAX));
            }
        }
    };
    for hunk in diff(&settled_lines, &committed_lines) {
        mark(
            from_settled,
            hunk.before.start,
            from_committed,
            &mut matched,
        );
        from_settled = hunk.before.end;
        from_committed = hunk.after.end;
    }
    mark(from_settled, len, from_committed, &mut matched);

    // The line number of each conflict's place, among the settled lines.
    let places: Vec<Option<u32>> = at
        .iter()
        .map(|&(offset, _)| line_at(&settled_lines, offset))
        .collect();
    let mut out = Vec::new();
    for (index, &(_, hunk)) in at.iter().enumerate() {
        let Some(place) = places.get(index).copied().flatten() else {
            continue;
        };
        // The settled lines between this conflict and its neighbours.
        let previous = index
            .checked_sub(1)
            .and_then(|i| places.get(i).copied().flatten())
            .unwrap_or(0);
        let next = places.get(index + 1).copied().flatten().unwrap_or(len);
        let before = previous.max(place.saturating_sub(CONTEXT))..place;
        let after = place..next.min(place.saturating_add(CONTEXT));
        // Two conflicts with no settled line between them have no certain place.
        let inner = (index > 0 && before.is_empty()) || (index + 1 < at.len() && after.is_empty());
        if inner {
            continue;
        }
        let Some(start) = run_end(&matched, before) else {
            continue;
        };
        let Some(end) = run_start(&matched, after, committed_lines.len()) else {
            continue;
        };
        if start > end {
            continue;
        }
        let Some(bytes) = committed_lines
            .span(start..end)
            .and_then(|span| committed.get(span))
        else {
            continue;
        };
        if holds_marker(bytes) {
            continue;
        }
        out.push(Learned {
            base: hunk.base.clone(),
            ours: hunk.ours.clone(),
            theirs: hunk.theirs.clone(),
            resolution: bytes.to_vec(),
        });
    }
    out
}

/// The number of the line of `lines` that starts at byte `offset`, or the number of lines
/// for the end of the file.
fn line_at(lines: &Lines<'_>, offset: usize) -> Option<u32> {
    let mut low = 0u32;
    let mut high = lines.len();
    // The first line whose start is at or past `offset`.
    while low < high {
        let mid = low + (high - low) / 2;
        let start = lines.span(mid..mid)?.start;
        if start < offset {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    (lines.span(low..low)?.start == offset).then_some(low)
}

/// Where the committed lines after the settled lines `before` start: one past the match of
/// the last of them, if they are all unchanged and follow each other there; 0 if there are
/// none (the start of the file).
fn run_end(matched: &[Option<u32>], before: std::ops::Range<u32>) -> Option<u32> {
    let mut last = None;
    for line in before {
        let found = (*matched.get(line as usize)?)?;
        if let Some(previous) = last
            && found != u32::checked_add(previous, 1)?
        {
            return None;
        }
        last = Some(found);
    }
    match last {
        Some(found) => found.checked_add(1),
        None => Some(0),
    }
}

/// Where the committed lines before the settled lines `after` end: the match of the first
/// of them, if they are all unchanged and follow each other there; the number of committed
/// lines if there are none (the end of the file).
fn run_start(matched: &[Option<u32>], after: std::ops::Range<u32>, len: u32) -> Option<u32> {
    let mut first = None;
    let mut last: Option<u32> = None;
    for line in after {
        let found = (*matched.get(line as usize)?)?;
        if let Some(previous) = last
            && found != previous.checked_add(1)?
        {
            return None;
        }
        first.get_or_insert(found);
        last = Some(found);
    }
    Some(first.unwrap_or(len))
}

/// Whether a line of `bytes` starts with a conflict marker that opens or closes a conflict.
fn holds_marker(bytes: &[u8]) -> bool {
    bytes.split(|&b| b == b'\n').any(|line| {
        b"<>"
            .iter()
            .any(|&c| line.len() >= MARKER_LEN && line.iter().take(MARKER_LEN).all(|&b| b == c))
    })
}
