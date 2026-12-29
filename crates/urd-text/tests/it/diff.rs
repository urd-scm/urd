//! Specification of `Lines`, `is_text` and `diff`, on small inputs written by hand.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::ops::Range;

use urd_text::{Hunk, Lines, MAX_LINES, TEXT_PROBE_LEN, diff, is_text};

fn lines(bytes: &[u8]) -> Vec<&[u8]> {
    Lines::new(bytes).unwrap().iter().collect()
}

fn hunk(before: Range<u32>, after: Range<u32>) -> Hunk {
    Hunk { before, after }
}

fn diff_of(before: &str, after: &str) -> Vec<Hunk> {
    let before = Lines::new(before.as_bytes()).unwrap();
    let after = Lines::new(after.as_bytes()).unwrap();
    diff(&before, &after)
}

#[test]
fn an_empty_file_has_no_lines() {
    let empty = Lines::new(b"").unwrap();
    assert_eq!(empty.len(), 0);
    assert!(empty.is_empty());
    assert_eq!(empty.get(0), None);
    assert_eq!(empty.span(0..0), Some(0..0));
    assert_eq!(empty.span(0..1), None);
    assert_eq!(empty.bytes(), b"");
}

#[test]
fn a_line_ends_with_its_newline() {
    assert_eq!(lines(b"a\nb\n"), [&b"a\n"[..], b"b\n"]);
    assert_eq!(lines(b"\n\n"), [&b"\n"[..], b"\n"]);
    assert_eq!(lines(b"\n"), [&b"\n"[..]]);
}

#[test]
fn the_last_line_may_lack_its_newline() {
    assert_eq!(lines(b"a"), [&b"a"[..]]);
    assert_eq!(lines(b"a\nb"), [&b"a\n"[..], b"b"]);
}

#[test]
fn a_carriage_return_is_an_ordinary_byte() {
    assert_eq!(lines(b"a\r\nb\rc\n\r"), [&b"a\r\n"[..], b"b\rc\n", b"\r"]);
}

#[test]
fn bytes_are_not_decoded() {
    assert_eq!(
        lines(b"\xff\xfe\n\x00\xc3\n"),
        [&b"\xff\xfe\n"[..], b"\x00\xc3\n"]
    );
}

#[test]
fn lines_by_index_and_spans_of_lines() {
    let text = Lines::new(b"one\ntwo\nthree").unwrap();
    assert_eq!(text.len(), 3);
    assert!(!text.is_empty());
    assert_eq!(text.get(0), Some(&b"one\n"[..]));
    assert_eq!(text.get(2), Some(&b"three"[..]));
    assert_eq!(text.get(3), None);
    assert_eq!(text.get(u32::MAX), None);
    assert_eq!(text.span(0..0), Some(0..0));
    assert_eq!(text.span(1..2), Some(4..8));
    assert_eq!(text.span(1..3), Some(4..13));
    assert_eq!(text.span(3..3), Some(13..13));
    assert_eq!(text.span(0..4), None);
    assert_eq!(text.span(4..4), None);
    #[allow(clippy::reversed_empty_ranges, reason = "a reversed range is refused")]
    let reversed = 2..1;
    assert_eq!(text.span(reversed), None);
    assert_eq!(text.bytes(), b"one\ntwo\nthree");
}

#[test]
fn the_line_limit_is_below_what_the_diff_can_index() {
    // The diff indexes lines with `i32` and counts the distinct lines of both files in a
    // `u32`, doubled: two files at the limit must stay within both.
    assert!(MAX_LINES < i32::MAX.unsigned_abs());
    assert!(MAX_LINES.checked_mul(2 * 2).is_some());
}

#[test]
fn text_is_a_file_without_nul_in_its_first_bytes() {
    assert_eq!(TEXT_PROBE_LEN, 8000);
    assert!(is_text(b""));
    assert!(is_text(b"plain\n"));
    assert!(is_text(b"\xff\xfe not utf-8\n"));
    assert!(!is_text(b"\0"));
    assert!(!is_text(b"a\nb\0c\n"));

    let mut late_nul = vec![b'a'; TEXT_PROBE_LEN];
    late_nul.push(0);
    assert!(is_text(&late_nul));
    late_nul[TEXT_PROBE_LEN - 1] = 0;
    assert!(!is_text(&late_nul));
}

#[test]
fn the_same_file_has_no_hunks() {
    assert_eq!(diff_of("", ""), []);
    assert_eq!(diff_of("a\nb\n", "a\nb\n"), []);
    assert_eq!(diff_of("a\nb", "a\nb"), []);
}

#[test]
fn insertions_and_deletions() {
    assert_eq!(diff_of("", "a\nb\n"), [hunk(0..0, 0..2)]);
    assert_eq!(diff_of("a\nb\n", ""), [hunk(0..2, 0..0)]);
    assert_eq!(diff_of("b\n", "a\nb\n"), [hunk(0..0, 0..1)]);
    assert_eq!(diff_of("a\n", "a\nb\n"), [hunk(1..1, 1..2)]);
    assert_eq!(diff_of("a\nb\nc\n", "a\nc\n"), [hunk(1..2, 1..1)]);
}

#[test]
fn a_replaced_line() {
    assert_eq!(diff_of("a\nb\nc\n", "a\nx\nc\n"), [hunk(1..2, 1..2)]);
    assert_eq!(
        diff_of("a\nb\nc\nd\ne\n", "x\nb\nc\nd\ny\n"),
        [hunk(0..1, 0..1), hunk(4..5, 4..5)]
    );
}

#[test]
fn line_endings_are_part_of_the_line() {
    assert_eq!(diff_of("a\nb\n", "a\nb"), [hunk(1..2, 1..2)]);
    assert_eq!(diff_of("a\nb", "a\nb\n"), [hunk(1..2, 1..2)]);
    assert_eq!(diff_of("a\r\nb\n", "a\nb\n"), [hunk(0..1, 0..1)]);
}

#[test]
fn changes_without_an_unchanged_line_between_them_make_one_hunk() {
    // Lines 1 and 2 both change: one hunk, not two that touch.
    assert_eq!(diff_of("a\nb\nc\nd\n", "a\nx\ny\nd\n"), [hunk(1..3, 1..3)]);
    // A deleted line next to an inserted one is a replaced line.
    assert_eq!(diff_of("a\nb\nc\n", "a\nx\nc\n"), [hunk(1..2, 1..2)]);
}

#[test]
fn changes_with_an_unchanged_line_between_them_are_two_hunks() {
    assert_eq!(
        diff_of("a\nb\nc\n", "a\nc\nx\n"),
        [hunk(1..2, 1..1), hunk(3..3, 2..3)]
    );
}

#[test]
fn a_change_that_fits_several_places_sits_on_a_whole_item() {
    // Each of these changes can be written at several places with the same effect: from
    // the line that opens the new item to the line before the next one opens, or one line
    // further down, from inside the new item to the line that opens the next. The diff
    // gives the first: the whole item.
    let two_functions = "/**\n * a\n */\nfn a() {}\n\n/**\n * c\n */\nfn c() {}\n";
    let three_functions =
        "/**\n * a\n */\nfn a() {}\n\n/**\n * b\n */\nfn b() {}\n\n/**\n * c\n */\nfn c() {}\n";
    assert_eq!(diff_of(two_functions, three_functions), [hunk(5..5, 5..10)]);
    assert_eq!(diff_of(three_functions, two_functions), [hunk(5..10, 5..5)]);

    let two_items = "[\n  {\n    a: 1\n  },\n  {\n    c: 3\n  },\n]\n";
    let three_items = "[\n  {\n    a: 1\n  },\n  {\n    b: 2\n  },\n  {\n    c: 3\n  },\n]\n";
    assert_eq!(diff_of(two_items, three_items), [hunk(4..4, 4..7)]);
    assert_eq!(diff_of(three_items, two_items), [hunk(4..7, 4..4)]);
}
