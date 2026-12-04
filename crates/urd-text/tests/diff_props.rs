//! Laws of `Lines` and `diff`, checked on generated files.
//!
//! Files are made of lines drawn from a tiny alphabet, so that repeated lines are common
//! and the diff has many equally good answers to choose from. Some lines end with `\r\n`,
//! and the last line may lack its newline. Pairs of files are either unrelated or one is an
//! edited copy of the other. Arbitrary bytes check that nothing panics.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use proptest::collection::vec;
use proptest::prelude::*;
use urd_text::{Lines, diff, is_text};

/// What a line holds before its newline. `a\r` makes a line that ends with `\r\n`.
const BODIES: [&[u8]; 6] = [b"a", b"b", b"c", b"a\r", b"", b"  b"];

/// The file made of the lines `picks` (indexes into [`BODIES`]), with or without a
/// newline after the last one.
fn build(picks: &[usize], final_newline: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    for &pick in picks {
        bytes.extend_from_slice(BODIES[pick]);
        bytes.push(b'\n');
    }
    if !final_newline {
        bytes.pop();
    }
    bytes
}

/// An edit of a list of lines: at a position, delete some lines, insert others.
type Edit = (usize, usize, Vec<usize>);

fn edits() -> impl Strategy<Value = Vec<Edit>> {
    vec(
        (any::<usize>(), 0usize..3, vec(0..BODIES.len(), 0..3)),
        0..5,
    )
}

/// `picks` with the edits applied one after the other.
fn edited(picks: &[usize], edits: &[Edit]) -> Vec<usize> {
    let mut out = picks.to_vec();
    for (pos, delete, insert) in edits {
        let pos = pos % (out.len() + 1);
        let end = (pos + delete).min(out.len());
        out.splice(pos..end, insert.iter().copied());
    }
    out
}

fn picks() -> impl Strategy<Value = Vec<usize>> {
    vec(0..BODIES.len(), 0..24)
}

/// A file of the tiny alphabet.
fn text() -> impl Strategy<Value = Vec<u8>> {
    (picks(), any::<bool>()).prop_map(|(picks, final_newline)| build(&picks, final_newline))
}

/// A file and an edited copy of it.
fn related() -> impl Strategy<Value = (Vec<u8>, Vec<u8>)> {
    (picks(), any::<bool>(), edits(), any::<bool>()).prop_map(
        |(picks, before_newline, edits, after_newline)| {
            (
                build(&picks, before_newline),
                build(&edited(&picks, &edits), after_newline),
            )
        },
    )
}

/// Short runs of bytes in which newlines and carriage returns are common.
fn line_soup() -> impl Strategy<Value = Vec<u8>> {
    vec(prop::sample::select(&b"ab\n\r\xff"[..]), 0..32)
}

/// The laws of a file cut into lines: the lines, concatenated, are the file; each ends
/// with its only newline, except the last, which may have none; none is empty.
fn check_lines(bytes: &[u8]) {
    let lines = Lines::new(bytes).unwrap();
    assert_eq!(lines.bytes(), bytes);
    let all: Vec<&[u8]> = lines.iter().collect();
    assert_eq!(all.len(), usize::try_from(lines.len()).unwrap());
    assert_eq!(lines.is_empty(), bytes.is_empty());
    assert_eq!(all.concat(), bytes);
    let newlines = bytes.split(|&b| b == b'\n').count() - 1;
    let unterminated = usize::from(!bytes.is_empty() && !bytes.ends_with(b"\n"));
    assert_eq!(all.len(), newlines + unterminated);
    for (i, line) in all.iter().enumerate() {
        assert_ne!(line.len(), 0);
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        assert!(!body.contains(&b'\n'));
        if i + 1 < all.len() {
            assert!(line.ends_with(b"\n"));
        }
        assert_eq!(lines.get(u32::try_from(i).unwrap()), Some(*line));
    }
    assert_eq!(lines.get(lines.len()), None);

    let len = lines.len();
    for start in 0..=len + 1 {
        for end in 0..=len + 1 {
            let span = lines.span(start..end);
            if start <= end && end <= len {
                let (s, e) = (start as usize, end as usize);
                assert_eq!(&bytes[span.unwrap()], all[s..e].concat());
            } else {
                assert_eq!(span, None, "{start}..{end} of {len} lines");
            }
        }
    }
}

/// The laws of the diff: hunks in order, never empty, never touching, within the files;
/// the lines between hunks are equal on both sides; and replacing each hunk's `before`
/// lines by its `after` lines turns `before` into `after`, byte for byte.
fn check_diff(before: &[u8], after: &[u8]) {
    let old = Lines::new(before).unwrap();
    let new = Lines::new(after).unwrap();
    let hunks = diff(&old, &new);
    // A pure function: the same answer again, with new lines and a new interner.
    assert_eq!(
        diff(&Lines::new(before).unwrap(), &Lines::new(after).unwrap()),
        hunks
    );
    if before == after {
        assert_eq!(hunks, []);
    }

    let mut rebuilt = Vec::new();
    let (mut old_pos, mut new_pos) = (0, 0);
    for (i, hunk) in hunks.iter().enumerate() {
        assert!(hunk.before.start <= hunk.before.end, "{hunks:?}");
        assert!(hunk.after.start <= hunk.after.end, "{hunks:?}");
        assert!(
            !hunk.before.is_empty() || !hunk.after.is_empty(),
            "{hunks:?}"
        );
        // The unchanged lines before this hunk: as many on both sides, the same lines,
        // and at least one between two hunks.
        assert!(hunk.before.start >= old_pos, "{hunks:?}");
        let unchanged = hunk.before.start - old_pos;
        assert_eq!(hunk.after.start.checked_sub(new_pos), Some(unchanged));
        if i > 0 {
            assert!(unchanged >= 1, "hunks touch: {hunks:?}");
        }
        let kept = &before[old.span(old_pos..hunk.before.start).unwrap()];
        assert_eq!(kept, &after[new.span(new_pos..hunk.after.start).unwrap()]);
        rebuilt.extend_from_slice(kept);
        rebuilt.extend_from_slice(&after[new.span(hunk.after.clone()).unwrap()]);
        old_pos = hunk.before.end;
        new_pos = hunk.after.end;
    }
    assert!(old_pos <= old.len() && new_pos <= new.len());
    assert_eq!(old.len() - old_pos, new.len() - new_pos, "{hunks:?}");
    rebuilt.extend_from_slice(&before[old.span(old_pos..old.len()).unwrap()]);
    assert_eq!(rebuilt, after, "{hunks:?}");
}

proptest! {
    #[test]
    fn lines_of_text(bytes in text()) {
        check_lines(&bytes);
    }

    #[test]
    fn lines_of_any_bytes(bytes in vec(any::<u8>(), 0..64)) {
        check_lines(&bytes);
    }

    #[test]
    fn lines_of_line_soup(bytes in line_soup()) {
        check_lines(&bytes);
    }

    #[test]
    fn text_has_no_nul_among_its_first_bytes(bytes in vec(any::<u8>(), 0..64)) {
        prop_assert_eq!(is_text(&bytes), !bytes.contains(&0));
    }

    #[test]
    fn diff_of_related_files((before, after) in related()) {
        check_diff(&before, &after);
        check_diff(&after, &before);
    }

    #[test]
    fn diff_of_unrelated_files(before in text(), after in text()) {
        check_diff(&before, &after);
    }

    #[test]
    fn diff_of_line_soup(before in line_soup(), after in line_soup()) {
        check_diff(&before, &after);
    }

    #[test]
    fn diff_of_any_bytes(before in vec(any::<u8>(), 0..64), after in vec(any::<u8>(), 0..64)) {
        check_diff(&before, &after);
    }
}
