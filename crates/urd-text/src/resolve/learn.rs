//! Step 5's memory: what a person settled, read back from the file committed.

use super::Piece;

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
    let _ = (pieces, committed);
    Vec::new()
}
