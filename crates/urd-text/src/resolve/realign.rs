//! Step 1: each conflict aligned again on its own.
//!
//! A conflict of the line merge holds the base's lines of its region whole, and each side's
//! lines once those both sides share at its edges left it. Merged again, on their own, those
//! three runs of lines may align otherwise than they did in the whole files: the diffs see
//! only them, so a line both sides added no longer hides that one side left the base's lines
//! as they were. A conflict that the merge of its own lines makes clean is settled; one that
//! it cuts into smaller conflicts and lines both take is cut so, and each smaller conflict
//! is aligned again in turn. Every line comes from the conflict's own lines, and what both
//! sides changed alike, or one side only, is all that is ever taken: a disagreement stays a
//! conflict.

use std::mem;

use super::{Hunk, Piece, Resolution, Step, joined, pieces_of};
use crate::{Kind, merge};

/// How many times a conflict and the conflicts it is cut into are aligned again, at most.
/// Each time cuts every conflict that changes into strictly smaller ones, so the bound is
/// never reached on files people write; it only bounds the work on files built for it.
const MAX_PASSES: usize = 16;

/// Re-aligns each conflict of `resolution`, and notes how many it settled.
pub(super) fn run(resolution: &mut Resolution) {
    let mut settled = 0;
    let mut out = Vec::with_capacity(resolution.pieces.len());
    for piece in mem::take(&mut resolution.pieces) {
        match piece {
            Piece::Conflict(hunk) => {
                let pieces = realign(hunk);
                if pieces.iter().all(|piece| matches!(piece, Piece::Clean(_))) {
                    settled += 1;
                }
                out.extend(pieces);
            }
            clean @ Piece::Clean(_) => out.push(clean),
        }
    }
    resolution.pieces = joined(out);
    resolution.note(Step::Realign, settled);
}

/// The pieces the conflict `hunk` becomes once aligned again, and its parts in turn.
fn realign(hunk: Hunk) -> Vec<Piece> {
    let mut pieces = vec![Piece::Conflict(hunk)];
    for _ in 0..MAX_PASSES {
        let mut changed = false;
        let mut next = Vec::with_capacity(pieces.len());
        for piece in pieces {
            match piece {
                Piece::Conflict(hunk) => match once(&hunk) {
                    Some(parts) => {
                        changed = true;
                        next.extend(parts);
                    }
                    None => next.push(Piece::Conflict(hunk)),
                },
                clean @ Piece::Clean(_) => next.push(clean),
            }
        }
        pieces = next;
        if !changed {
            break;
        }
    }
    pieces
}

/// The pieces of the merge of the conflict `hunk`'s own lines, if that merge does better
/// than one conflict over them all.
fn once(hunk: &Hunk) -> Option<Vec<Piece>> {
    let merged = merge(&hunk.base, &hunk.ours, &hunk.theirs).ok()?;
    if let [only] = merged.chunks()
        && only.kind == Kind::Conflict
    {
        // The merge narrows: one conflict that is not all the lines comes with lines both
        // sides take around it, as more chunks.
        return None;
    }
    Some(pieces_of(&merged))
}
