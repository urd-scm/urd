//! Specification of the resolver's fifth step: what a person settled is read back from the
//! file they committed, kept by the three sides of each conflict, and settles the same
//! conflict when it is met again.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::BTreeMap;
use std::sync::Mutex;

use urd_text::{Known, Ladder, Learned, Resolution, Settled, Sides, Step, merge};

/// A known resolution, as the tests keep them: by the three sides.
type Key = (Vec<u8>, Vec<u8>, Vec<u8>);

/// Known resolutions in memory, and the paths and sides they were asked for.
#[derive(Default)]
struct Memory {
    kept: BTreeMap<Key, Vec<u8>>,
    asked: Mutex<Vec<(String, Key)>>,
}

fn key(sides: Sides<'_>) -> Key {
    (
        sides.base.to_vec(),
        sides.ours.to_vec(),
        sides.theirs.to_vec(),
    )
}

impl Memory {
    fn keep(&mut self, learned: &Learned) {
        let sides = Sides {
            base: &learned.base,
            ours: &learned.ours,
            theirs: &learned.theirs,
        };
        self.kept.insert(key(sides), learned.resolution.clone());
    }
}

impl Known for Memory {
    /// The resolution kept for the sides as they come, else for the sides swapped.
    fn get(&self, path: &str, sides: Sides<'_>) -> Option<Vec<u8>> {
        self.asked
            .lock()
            .unwrap()
            .push((path.to_owned(), key(sides)));
        self.kept
            .get(&key(sides))
            .or_else(|| self.kept.get(&key(sides.swapped())))
            .cloned()
    }
}

/// The resolution of the plain line merge, before any step.
fn plain(base: &str, ours: &str, theirs: &str) -> Resolution {
    Resolution::of_merge(&merge(base.as_bytes(), ours.as_bytes(), theirs.as_bytes()).unwrap())
}

fn learned(base: &str, ours: &str, theirs: &str, resolution: &str) -> Learned {
    Learned {
        base: base.as_bytes().to_vec(),
        ours: ours.as_bytes().to_vec(),
        theirs: theirs.as_bytes().to_vec(),
        resolution: resolution.as_bytes().to_vec(),
    }
}

/// Two conflicts with lines both sides take around them.
const BASE: &str = "a\nb\nc\nd\ne\nf\ng\nh\ni\n";
const OURS: &str = "a\nB1\nc\nd\ne\nf\ng\nH1\ni\n";
const THEIRS: &str = "a\nB2\nc\nd\ne\nf\ng\nH2\ni\n";

#[test]
fn the_resolution_of_a_line_merge_is_its_conflicts() {
    let resolution = plain(BASE, OURS, THEIRS);
    assert_eq!(resolution.conflicts(), 2);
    assert_eq!(resolution.settled(), []);
    let hunks: Vec<_> = resolution.hunks().collect();
    assert_eq!(hunks[0].base, b"b\n");
    assert_eq!(hunks[0].ours, b"B1\n");
    assert_eq!(hunks[0].theirs, b"B2\n");
    assert_eq!(hunks[1].base, b"h\n");
    let clean = plain("a\n", "b\n", "a\n");
    assert_eq!(clean.content(), Some(b"b\n".to_vec()));
}

#[test]
fn each_conflict_settled_in_the_committed_file_is_learned() {
    let resolution = plain(BASE, OURS, THEIRS);
    let committed = "a\nB1\nB2\nc\nd\ne\nf\ng\n\ni\n";
    assert_eq!(
        resolution.learn(committed.as_bytes()),
        [
            learned("b\n", "B1\n", "B2\n", "B1\nB2\n"),
            learned("h\n", "H1\n", "H2\n", "\n"),
        ]
    );
}

#[test]
fn a_conflict_removed_whole_is_learned_empty() {
    let resolution = plain(BASE, OURS, THEIRS);
    let committed = "a\nc\nd\ne\nf\ng\nH2\ni\n";
    assert_eq!(
        resolution.learn(committed.as_bytes()),
        [
            learned("b\n", "B1\n", "B2\n", ""),
            learned("h\n", "H1\n", "H2\n", "H2\n"),
        ]
    );
}

#[test]
fn a_conflict_whose_lines_around_changed_is_not_learned() {
    let resolution = plain(BASE, OURS, THEIRS);
    // The line before the first conflict changed too: its place is not certain.
    let committed = "A\nB1\nc\nd\ne\nf\ng\nH2\ni\n";
    assert_eq!(
        resolution.learn(committed.as_bytes()),
        [learned("h\n", "H1\n", "H2\n", "H2\n")]
    );
    // The line after the second one is gone.
    let committed = "a\nB1\nc\nd\ne\nf\ng\nH2\n";
    assert_eq!(
        resolution.learn(committed.as_bytes()),
        [learned("b\n", "B1\n", "B2\n", "B1\n")]
    );
}

#[test]
fn conflicts_at_the_edges_of_the_file_are_learned() {
    let resolution = plain("a\nm\nz\n", "A1\nm\nZ1\n", "A2\nm\nZ2\n");
    assert_eq!(resolution.conflicts(), 2);
    assert_eq!(
        resolution.learn(b"A1\nA2\nm\nZ2\n"),
        [
            learned("a\n", "A1\n", "A2\n", "A1\nA2\n"),
            learned("z\n", "Z1\n", "Z2\n", "Z2\n"),
        ]
    );
    // A file both sides made, with no line alike: one conflict, learned whole.
    let whole = plain("", "x\n", "y\n");
    assert_eq!(
        whole.learn(b"y\nx\n"),
        [learned("", "x\n", "y\n", "y\nx\n")]
    );
}

#[test]
fn a_committed_file_that_holds_markers_teaches_nothing() {
    let resolution = plain(BASE, OURS, THEIRS);
    let labels = urd_text::Labels {
        left: "ours",
        base: "base",
        right: "theirs",
    };
    let rendered = resolution.render(&labels).unwrap();
    assert_eq!(resolution.learn(&rendered), []);
    // Nor a resolution that still holds a marker of its own.
    let committed = "a\n<<<<<<< mine\nB1\nc\nd\ne\nf\ng\nH2\ni\n";
    assert_eq!(
        resolution.learn(committed.as_bytes()),
        [learned("h\n", "H1\n", "H2\n", "H2\n")]
    );
}

#[test]
fn a_clean_resolution_teaches_nothing() {
    let resolution = plain("a\n", "b\n", "a\n");
    assert_eq!(resolution.learn(b"b\n"), []);
}

#[test]
fn a_known_resolution_settles_the_same_conflict_met_again() {
    let mut memory = Memory::default();
    for learned in plain(BASE, OURS, THEIRS).learn(b"a\nB1\nB2\nc\nd\ne\nf\ng\nH1\ni\n") {
        memory.keep(&learned);
    }
    let ladder = Ladder {
        known: Some(&memory),
        ..Ladder::default()
    };
    // The same conflicts, in another file around other lines.
    let base = "x\nb\ny\n\nz\nh\nw\n";
    let ours = "x\nB1\ny\n\nz\nH1\nw\n";
    let theirs = "x\nB2\ny\n\nz\nH2\nw\n";
    let resolution = ladder
        .resolve(
            "src/other.txt",
            base.as_bytes(),
            ours.as_bytes(),
            theirs.as_bytes(),
        )
        .unwrap();
    assert_eq!(
        resolution.content(),
        Some(b"x\nB1\nB2\ny\n\nz\nH1\nw\n".to_vec())
    );
    assert_eq!(
        resolution.settled(),
        [Settled {
            step: Step::Known,
            hunks: 2
        }]
    );
    let asked = memory.asked.lock().unwrap();
    assert_eq!(asked.len(), 2);
    assert!(asked.iter().all(|(path, _)| path == "src/other.txt"));
}

#[test]
fn a_known_resolution_settles_the_conflict_met_from_the_other_side() {
    let mut memory = Memory::default();
    memory.keep(&learned("b\n", "B1\n", "B2\n", "B2\nB1\n"));
    let ladder = Ladder {
        known: Some(&memory),
        ..Ladder::default()
    };
    let resolution = ladder
        .resolve("f", b"a\nb\nc\n", b"a\nB2\nc\n", b"a\nB1\nc\n")
        .unwrap();
    assert_eq!(resolution.content(), Some(b"a\nB2\nB1\nc\n".to_vec()));
}

#[test]
fn only_the_conflicts_left_are_looked_up() {
    let memory = Memory::default();
    let ladder = Ladder {
        known: Some(&memory),
        ..Ladder::default()
    };
    // Step 1 settles the first; the second is looked up, and stays.
    let base = "use a;\nfn main() {}\n\nx\n";
    let ours = "use a;\nuse b;\nfn main() {}\n\nx1\n";
    let theirs = "use a;\nuse b;\nuse c;\nfn main() {}\n\nx2\n";
    let resolution = ladder
        .resolve("f", base.as_bytes(), ours.as_bytes(), theirs.as_bytes())
        .unwrap();
    assert_eq!(resolution.conflicts(), 1);
    assert_eq!(
        resolution.settled(),
        [Settled {
            step: Step::Realign,
            hunks: 1
        }]
    );
    let asked = memory.asked.lock().unwrap();
    assert_eq!(
        *asked,
        [(
            "f".to_owned(),
            (b"x\n".to_vec(), b"x1\n".to_vec(), b"x2\n".to_vec())
        )]
    );
    // A clean merge asks nothing.
    drop(asked);
    let clean = ladder.resolve("f", b"a\n", b"b\n", b"a\n").unwrap();
    assert!(clean.is_clean());
    assert_eq!(memory.asked.lock().unwrap().len(), 1);
}

#[test]
fn swapped_sides_exchange_ours_and_theirs() {
    let one = Sides {
        base: b"b",
        ours: b"x",
        theirs: b"a",
    };
    let other = Sides {
        base: b"b",
        ours: b"a",
        theirs: b"x",
    };
    assert_eq!(one.swapped(), other);
    assert_eq!(one.swapped().swapped(), one);
}

#[test]
fn the_resolution_kept_for_the_sides_as_they_come_wins() {
    let mut memory = Memory::default();
    memory.keep(&learned("", "x\n", "y\n", "x\ny\n"));
    memory.keep(&learned("", "y\n", "x\n", "y\nx\n"));
    let ladder = Ladder {
        known: Some(&memory),
        ..Ladder::default()
    };
    let resolution = ladder.resolve("f", b"a\n", b"a\ny\n", b"a\nx\n").unwrap();
    assert_eq!(resolution.content(), Some(b"a\ny\nx\n".to_vec()));
}

#[test]
fn step_five_taken_alone_after_the_ladder_settles_what_the_ladder_given_them_settles() {
    let mut memory = Memory::default();
    memory.keep(&learned("b\n", "B1\n", "B2\n", "B1\nB2\n"));
    // Step 1 settles the first conflict; step 5 the second, and the third stays.
    let base = "use a;\nfn main() {}\n\na\nb\nc\n\nx\n";
    let ours = "use a;\nuse b;\nfn main() {}\n\na\nB1\nc\n\nx1\n";
    let theirs = "use a;\nuse b;\nuse c;\nfn main() {}\n\na\nB2\nc\n\nx2\n";
    let given = Ladder {
        known: Some(&memory),
        ..Ladder::default()
    }
    .resolve("f", base.as_bytes(), ours.as_bytes(), theirs.as_bytes())
    .unwrap();
    let mut alone = Ladder::default()
        .resolve("f", base.as_bytes(), ours.as_bytes(), theirs.as_bytes())
        .unwrap();
    assert_eq!(alone.conflicts(), 2);
    alone.settle_known("f", &memory);
    assert_eq!(alone, given);
    assert_eq!(alone.conflicts(), 1);
    assert_eq!(
        alone.settled(),
        [
            Settled {
                step: Step::Realign,
                hunks: 1
            },
            Settled {
                step: Step::Known,
                hunks: 1
            }
        ]
    );
    // Taken again, it settles nothing more, and notes nothing.
    alone.settle_known("f", &memory);
    assert_eq!(alone, given);
}
