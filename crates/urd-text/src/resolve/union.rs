//! The rule `union`: both sides' lines.

use std::collections::BTreeMap;

use super::{Hunk, Piece, Resolution, Step, joined};

/// Settles each conflict of `resolution` with both sides' lines, and notes how many.
pub(super) fn run(resolution: &mut Resolution) {
    let mut settled = 0;
    let pieces = &mut resolution.pieces;
    for index in 0..pieces.len() {
        let before = index
            .checked_sub(1)
            .and_then(|i| pieces.get(i))
            .and_then(|piece| match piece {
                Piece::Clean(bytes) => last_line(bytes),
                Piece::Conflict(_) => None,
            })
            .map(<[u8]>::to_vec);
        let after = pieces
            .get(index + 1)
            .and_then(|piece| match piece {
                Piece::Clean(bytes) => first_line(bytes),
                Piece::Conflict(_) => None,
            })
            .map(<[u8]>::to_vec);
        if let Some(Piece::Conflict(hunk)) = pieces.get(index)
            && let Some(lines) = union(hunk, before.as_deref(), after.as_deref())
            && let Some(piece) = pieces.get_mut(index)
        {
            *piece = Piece::Clean(lines);
            settled += 1;
        }
    }
    resolution.pieces = joined(std::mem::take(&mut resolution.pieces));
    resolution.note(Step::Union, settled);
}

/// The lines of `bytes`.
fn lines(bytes: &[u8]) -> Vec<&[u8]> {
    bytes.split_inclusive(|&b| b == b'\n').collect()
}

fn last_line(bytes: &[u8]) -> Option<&[u8]> {
    bytes.split_inclusive(|&b| b == b'\n').next_back()
}

fn first_line(bytes: &[u8]) -> Option<&[u8]> {
    bytes.split_inclusive(|&b| b == b'\n').next()
}

/// Both sides' lines for the conflict `hunk`, between the lines `before` and `after`: our
/// lines, then theirs that ours lack, each as many times as the side that holds it most,
/// but for the base's lines a side removed; sorted if the base's lines and the lines
/// around are in order. `None` if a line without its newline would not be the last.
fn union(hunk: &Hunk, before: Option<&[u8]>, after: Option<&[u8]>) -> Option<Vec<u8>> {
    let base = lines(&hunk.base);
    let ours = lines(&hunk.ours);
    let theirs = lines(&hunk.theirs);
    // For each line: how many times the base, ours and theirs hold it.
    let mut counts: BTreeMap<&[u8], [usize; 3]> = BTreeMap::new();
    for (side, file) in [&base, &ours, &theirs].into_iter().enumerate() {
        for &line in file {
            if let Some(count) = counts.entry(line).or_default().get_mut(side) {
                *count += 1;
            }
        }
    }
    let wanted = |line: &[u8]| {
        let [b, l, r] = counts.get(line).copied().unwrap_or_default();
        let removed = b.saturating_sub(l.min(r));
        l.max(r).saturating_sub(removed)
    };
    let mut taken: BTreeMap<&[u8], usize> = BTreeMap::new();
    let mut out: Vec<&[u8]> = Vec::new();
    for &line in ours.iter().chain(&theirs) {
        let count = taken.entry(line).or_default();
        if *count < wanted(line) {
            *count += 1;
            out.push(line);
        }
    }
    let mut window: Vec<&[u8]> = Vec::with_capacity(base.len() + 2);
    window.extend(before);
    window.extend(&base);
    window.extend(after);
    if window.len() >= 2 && window.windows(2).all(|pair| pair[0] <= pair[1]) {
        out.sort_unstable();
    }
    let runs_together = out
        .iter()
        .rev()
        .skip(1)
        .any(|line| line.last() != Some(&b'\n'));
    if runs_together {
        return None;
    }
    Some(out.concat())
}
