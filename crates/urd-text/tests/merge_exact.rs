//! Merges whose exact result is known by construction.
//!
//! The base is made of unique lines, and each side replaces, deletes or inserts lines at
//! chosen places, always with fresh lines that appear nowhere else. So the line diff can
//! only find the edits that were made, and the merge is known in advance: one chunk for
//! each place, `Same` for the untouched lines around. An untouched base line always
//! separates two places.
//!
//! The first generator lets only one side edit each place, or both make the same edit: the
//! merge must be clean and hold every edit. The second also lets both sides edit the same
//! place differently: exactly those places must be conflicts, with exactly those sides.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use proptest::collection::vec;
use proptest::prelude::*;
use urd_text::{Chunk, Kind, merge};

/// Who edits a place.
#[derive(Clone, Copy, Debug)]
enum Who {
    Left,
    Right,
    /// Both sides, with the same lines.
    BothSame,
    /// Both sides, each with its own lines.
    BothApart,
}

/// A place in the base: `span` base lines that the sides may replace. A side that edits it
/// puts `left` or `right` fresh lines there instead: 0 deletes the lines, and with a span of
/// 0 the edit is an insertion.
#[derive(Clone, Debug)]
struct Place {
    span: usize,
    who: Who,
    left: usize,
    right: usize,
    /// Untouched base lines after the place: at least one, but after the last place.
    after: usize,
}

#[derive(Clone, Debug)]
struct Script {
    /// Untouched base lines before the first place.
    before: usize,
    places: Vec<Place>,
}

fn script(who: &'static [Who]) -> impl Strategy<Value = Script> {
    let place = (
        0usize..3,
        prop::sample::select(who),
        0usize..3,
        0usize..3,
        0usize..3,
    )
        .prop_map(|(span, who, left, right, after)| Place {
            span,
            who,
            left,
            right,
            after,
        });
    (0usize..3, vec(place, 0..12)).prop_map(|(before, places)| Script { before, places })
}

/// An expected chunk: its kind and its slices of the three files.
type Expected = (Kind, Vec<u8>, Vec<u8>, Vec<u8>);

/// The files of a script, and the merge expected of them.
#[derive(Debug, Default)]
struct Built {
    base: Vec<u8>,
    left: Vec<u8>,
    right: Vec<u8>,
    chunks: Vec<Expected>,
    counter: usize,
}

impl Built {
    fn new(script: &Script) -> Self {
        let mut built = Self::default();
        built.untouched(script.before);
        let last = script.places.len().saturating_sub(1);
        for (i, place) in script.places.iter().enumerate() {
            built.place(place);
            built.untouched(if i == last {
                place.after
            } else {
                place.after.max(1)
            });
        }
        built
    }

    /// `count` lines that appear nowhere else.
    fn fresh(&mut self, tag: &str, count: usize) -> Vec<u8> {
        let mut lines = Vec::new();
        for _ in 0..count {
            self.counter += 1;
            lines.extend_from_slice(format!("{tag} {}\n", self.counter).as_bytes());
        }
        lines
    }

    fn untouched(&mut self, count: usize) {
        let lines = self.fresh("base", count);
        self.push(Kind::Same, lines.clone(), lines.clone(), lines);
    }

    fn place(&mut self, place: &Place) {
        let base = self.fresh("base", place.span);
        let (left, right) = match place.who {
            Who::Left => (self.fresh("left", place.left), base.clone()),
            Who::Right => (base.clone(), self.fresh("right", place.right)),
            Who::BothSame => {
                let lines = self.fresh("both", place.left);
                (lines.clone(), lines)
            }
            Who::BothApart => (
                self.fresh("left", place.left),
                self.fresh("right", place.right),
            ),
        };
        let kind = match (left != base, right != base) {
            (false, false) => Kind::Same,
            (true, false) => Kind::Left,
            (false, true) => Kind::Right,
            (true, true) if left == right => Kind::Both,
            (true, true) => Kind::Conflict,
        };
        self.push(kind, base, left, right);
    }

    /// Adds a chunk to the expected merge, joined to the one before when both are `Same`.
    fn push(&mut self, kind: Kind, base: Vec<u8>, left: Vec<u8>, right: Vec<u8>) {
        self.base.extend_from_slice(&base);
        self.left.extend_from_slice(&left);
        self.right.extend_from_slice(&right);
        if base.is_empty() && left.is_empty() && right.is_empty() {
            return;
        }
        match self.chunks.last_mut() {
            Some((Kind::Same, b, l, r)) if kind == Kind::Same => {
                b.extend_from_slice(&base);
                l.extend_from_slice(&left);
                r.extend_from_slice(&right);
            }
            _ => self.chunks.push((kind, base, left, right)),
        }
    }

    /// The content of the clean merge: every edit applied to the base.
    fn content(&self) -> Option<Vec<u8>> {
        let mut content = Vec::new();
        for (kind, base, left, right) in &self.chunks {
            match kind {
                Kind::Same => content.extend_from_slice(base),
                Kind::Left | Kind::Both => content.extend_from_slice(left),
                Kind::Right => content.extend_from_slice(right),
                Kind::Conflict => return None,
            }
        }
        Some(content)
    }
}

/// The slices of the three files that a chunk cuts.
fn slices(built: &Built, chunk: &Chunk) -> Expected {
    (
        chunk.kind,
        built.base[chunk.base.clone()].to_vec(),
        built.left[chunk.left.clone()].to_vec(),
        built.right[chunk.right.clone()].to_vec(),
    )
}

fn check(built: &Built) {
    let merged = merge(&built.base, &built.left, &built.right).unwrap();
    let chunks: Vec<Expected> = merged.chunks().iter().map(|c| slices(built, c)).collect();
    // Whole-file cases answer with a single chunk: compare contents then.
    let whole_file =
        built.left == built.right || built.base == built.left || built.base == built.right;
    if whole_file {
        assert!(merged.is_clean());
    } else {
        assert_eq!(chunks, built.chunks);
    }
    assert_eq!(merged.content(), built.content());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn edits_apart_merge_cleanly_with_every_edit(
        script in script(&[Who::Left, Who::Right, Who::BothSame]),
    ) {
        let built = Built::new(&script);
        prop_assert!(built.content().is_some());
        check(&built);
    }

    #[test]
    fn edits_that_collide_are_exactly_the_conflicts(
        script in script(&[Who::Left, Who::Right, Who::BothSame, Who::BothApart]),
    ) {
        check(&Built::new(&script));
    }
}
