//! The line diff.

use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput};

use crate::Lines;

/// One change between two files: the lines `before` of the first file are replaced by the
/// lines `after` of the second.
///
/// Either range may be empty, for an insertion or a deletion, but not both. Ranges are line
/// numbers, as in [`Lines`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Hunk {
    /// The lines of the first file that are replaced.
    pub before: Range<u32>,
    /// The lines of the second file that replace them.
    pub after: Range<u32>,
}

/// The changes that turn `before` into `after`, in order.
///
/// Replacing the `before` lines of every hunk by its `after` lines turns `before` into
/// `after`, byte for byte. Hunks don't overlap, and two hunks never touch: between two
/// hunks there is at least one unchanged line. The lines between hunks are the same on
/// both sides, so the line numbers of the two files differ by a fixed amount between two
/// hunks.
///
/// The hunks are a function of the two files alone. See the [crate documentation](crate)
/// for the algorithm.
pub fn diff(before: &Lines<'_>, after: &Lines<'_>) -> Vec<Hunk> {
    let mut input = InternedInput::default();
    input.reserve(before.len(), after.len());
    input.update_before(before.iter());
    input.update_after(after.iter());
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    let mut hunks: Vec<Hunk> = Vec::new();
    for hunk in diff.hunks() {
        match hunks.last_mut() {
            // imara-diff leaves an unchanged line between its hunks already. Joining hunks
            // that touch anyway keeps the promise above whatever its version does.
            Some(last)
                if last.before.end == hunk.before.start || last.after.end == hunk.after.start =>
            {
                last.before.end = hunk.before.end;
                last.after.end = hunk.after.end;
            }
            _ => hunks.push(Hunk {
                before: hunk.before,
                after: hunk.after,
            }),
        }
    }
    hunks
}
