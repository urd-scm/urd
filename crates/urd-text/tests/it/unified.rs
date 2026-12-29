//! Specification of `unified`: the exact bytes of diffs written by hand, the hunks behind
//! them, and how they are written.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use crate::unified_cases;

use std::io;

use unified_cases::{CASES, Case};
use urd_text::{CONTEXT, Hunk, Lines, Unified, UnifiedHunk, unified};

/// The diff of a case, as `unified` gives it.
fn diff_of<'a>(before: &'a [u8], after: &'a [u8], context: u32) -> Unified<'a> {
    unified(
        &Lines::new(before).unwrap(),
        &Lines::new(after).unwrap(),
        context,
    )
}

fn hunk(
    before: std::ops::Range<u32>,
    after: std::ops::Range<u32>,
    changes: &[Hunk],
) -> UnifiedHunk {
    UnifiedHunk {
        before,
        after,
        changes: changes.to_vec(),
    }
}

fn change(before: std::ops::Range<u32>, after: std::ops::Range<u32>) -> Hunk {
    Hunk { before, after }
}

fn case(what: &str) -> &'static Case {
    CASES.iter().find(|case| case.what == what).unwrap()
}

#[test]
fn every_case_gives_its_exact_bytes() {
    let mut wrong = Vec::new();
    for case in CASES {
        let diff = diff_of(case.before, case.after, case.context).to_bytes();
        if diff != case.diff {
            wrong.push(format!(
                "{} (context {}):\n  expected {}\n  got      {}",
                case.what,
                case.context,
                case.diff.escape_ascii(),
                diff.escape_ascii()
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_default_context_is_three_lines() {
    assert_eq!(CONTEXT, 3);
    let three = case("a replaced line, with three lines of context");
    assert_eq!(
        diff_of(three.before, three.after, CONTEXT).to_bytes(),
        three.diff
    );
}

#[test]
fn hunks_hold_their_lines_and_their_changes() {
    // Two hunks; the second starts one line later in the new file.
    let shifted = case("an insertion shifts the numbers of the next hunk in the new file");
    assert_eq!(
        diff_of(shifted.before, shifted.after, shifted.context).hunks(),
        [
            hunk(0..2, 0..3, &[change(1..1, 1..2)]),
            hunk(4..7, 5..8, &[change(5..6, 6..7)]),
        ]
    );
    // One hunk around two changes.
    let joined = case("two changes 2 lines apart, with one line of context");
    assert_eq!(
        diff_of(joined.before, joined.after, joined.context).hunks(),
        [hunk(0..6, 0..6, &[change(1..2, 1..2), change(4..5, 4..5)])]
    );
    // With no context, a hunk is its change, and an empty range sits where lines go.
    let inserted = case("0 lines before, 2 after, in the middle, with no context");
    assert_eq!(
        diff_of(inserted.before, inserted.after, inserted.context).hunks(),
        [hunk(2..2, 2..4, &[change(2..2, 2..4)])]
    );
    let emptied = case("a file emptied");
    assert_eq!(
        diff_of(emptied.before, emptied.after, emptied.context).hunks(),
        [hunk(0..3, 0..0, &[change(0..3, 0..0)])]
    );
}

#[test]
fn added_and_removed_count_lines_over_all_hunks() {
    for (what, added, removed) in [
        ("a replaced line, with three lines of context", 1, 1),
        (
            "removed lines come before the lines that replace them",
            2,
            1,
        ),
        (
            "two changes 7 lines apart, with three lines of context",
            2,
            2,
        ),
        ("an insertion and a deletion, with no context", 1, 1),
        ("a file made from nothing", 3, 0),
        ("a file emptied", 0, 3),
        ("a newline added to the last line", 1, 1),
        ("two equal files", 0, 0),
    ] {
        let case = case(what);
        let diff = diff_of(case.before, case.after, case.context);
        assert_eq!((diff.added(), diff.removed()), (added, removed), "{what}");
    }
}

#[test]
fn equal_files_give_nothing() {
    for file in [&b""[..], b"a\n", b"a\nb", b"\r\n\xff"] {
        for context in [0, 1, CONTEXT, u32::MAX] {
            let diff = diff_of(file, file, context);
            assert!(diff.is_empty());
            assert_eq!(diff.hunks(), []);
            assert_eq!(diff.to_bytes(), b"");
            assert_eq!((diff.added(), diff.removed()), (0, 0));
        }
    }
    let changed = case("a replaced line, with no context");
    assert!(!diff_of(changed.before, changed.after, changed.context).is_empty());
}

/// A writer that keeps each write apart, and can fail from some write on.
struct Recorder {
    writes: Vec<Vec<u8>>,
    fail_at: Option<usize>,
}

impl io::Write for Recorder {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.fail_at == Some(self.writes.len()) {
            return Err(io::Error::other("full"));
        }
        assert!(
            self.fail_at.is_none_or(|at| self.writes.len() < at),
            "a write after an error"
        );
        self.writes.push(buf.to_vec());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn write_to_writes_a_line_at_a_time() {
    for case in CASES {
        let diff = diff_of(case.before, case.after, case.context);
        let mut out = Recorder {
            writes: Vec::new(),
            fail_at: None,
        };
        diff.write_to(&mut out).unwrap();
        assert_eq!(out.writes.concat(), diff.to_bytes(), "{}", case.what);
        // A diff may be larger than memory should hold twice: no write holds more than a
        // line of the output.
        for write in &out.writes {
            let newline = write.iter().position(|&b| b == b'\n');
            assert!(
                newline.is_none_or(|at| at + 1 == write.len()),
                "{}: {}",
                case.what,
                write.escape_ascii()
            );
        }
    }
}

#[test]
fn write_to_stops_at_the_first_error() {
    let case = case("two changes 7 lines apart, with three lines of context");
    let diff = diff_of(case.before, case.after, case.context);
    for fail_at in [0, 1, 5, 20] {
        let mut out = Recorder {
            writes: Vec::new(),
            fail_at: Some(fail_at),
        };
        let error = diff.write_to(&mut out).unwrap_err();
        assert_eq!(error.to_string(), "full");
        assert_eq!(out.writes.len(), fail_at);
    }
}

#[test]
fn write_to_takes_a_writer_behind_a_reference() {
    let case = case("a file made from nothing");
    let diff = diff_of(case.before, case.after, case.context);
    let mut out: Vec<u8> = Vec::new();
    let writer: &mut dyn io::Write = &mut out;
    diff.write_to(writer).unwrap();
    assert_eq!(out, case.diff);
}

#[test]
fn the_same_files_give_the_same_diff() {
    for case in CASES {
        let first = diff_of(case.before, case.after, case.context);
        let again = diff_of(case.before, case.after, case.context);
        assert_eq!(first, again, "{}", case.what);
        assert_eq!(first.clone().to_bytes(), again.to_bytes(), "{}", case.what);
    }
}
