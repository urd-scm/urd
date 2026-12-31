//! Specification of `Merge::render`: labels, the length of the markers and their line
//! ending, on small merges written by hand.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_text::{Labels, TextError, merge};

const LABELS: Labels<'static> = Labels {
    left: "ours",
    base: "common",
    right: "theirs",
};

/// The rendering of a merge with the labels [`LABELS`], as text.
fn render(base: &[u8], left: &[u8], right: &[u8]) -> String {
    let rendered = merge(base, left, right).unwrap().render(&LABELS).unwrap();
    String::from_utf8(rendered).unwrap()
}

/// The rendering of a merge whose only conflict is `l` against `r` over the base line `b`,
/// between the lines `before` and `after`.
fn one_conflict(before: &str, b: &str, l: &str, r: &str, after: &str) -> String {
    let file = |middle: &str| format!("{before}{middle}{after}");
    render(file(b).as_bytes(), file(l).as_bytes(), file(r).as_bytes())
}

#[test]
fn the_markers_carry_the_labels() {
    assert_eq!(
        one_conflict("", "b\n", "l\n", "r\n", ""),
        "<<<<<<< ours\nl\n||||||| common\nb\n=======\nr\n>>>>>>> theirs\n"
    );
}

#[test]
fn empty_labels_leave_the_markers_alone() {
    let labels = Labels {
        left: "",
        base: "",
        right: "",
    };
    let rendered = merge(b"b\n", b"l\n", b"r\n")
        .unwrap()
        .render(&labels)
        .unwrap();
    assert_eq!(
        String::from_utf8(rendered).unwrap(),
        "<<<<<<<\nl\n|||||||\nb\n=======\nr\n>>>>>>>\n"
    );
}

#[test]
fn a_label_with_a_line_break_is_refused() {
    let conflicted = merge(b"b\n", b"l\n", b"r\n").unwrap();
    let clean = merge(b"b\n", b"l\n", b"b\n").unwrap();
    for bad in ["a\nb", "a\rb", "\n", "\r", "end\r\n"] {
        let labels = [
            Labels {
                left: bad,
                ..LABELS
            },
            Labels {
                base: bad,
                ..LABELS
            },
            Labels {
                right: bad,
                ..LABELS
            },
        ];
        for labels in labels {
            assert_eq!(conflicted.render(&labels), Err(TextError::LineBreakInLabel));
            // Even when no marker would be written.
            assert_eq!(clean.render(&labels), Err(TextError::LineBreakInLabel));
        }
    }
    // Any other character is fine, and is written as it is.
    let labels = Labels {
        left: "a b\tc é <<<<<<<",
        ..LABELS
    };
    let rendered = conflicted.render(&labels).unwrap();
    assert!(rendered.starts_with("<<<<<<< a b\tc é <<<<<<<\n".as_bytes()));
}

#[test]
fn a_clean_merge_renders_as_its_content() {
    let clean = merge(b"a\nb\nc\n", b"x\nb\nc\n", b"a\nb\ny").unwrap();
    assert_eq!(clean.render(&LABELS).unwrap(), b"x\nb\ny");
    // Whatever its lines look like.
    let markers = b"<<<<<<<<<\n=======\n";
    let clean = merge(markers, markers, b"").unwrap();
    assert_eq!(clean.render(&LABELS).unwrap(), b"");
    let clean = merge(b"", markers, b"").unwrap();
    assert_eq!(clean.render(&LABELS).unwrap(), markers);
}

#[test]
fn a_short_run_of_marker_characters_keeps_the_markers_short() {
    // Six characters, or seven that don't start a line: the markers keep 7.
    for line in [
        "<<<<<<\n",
        "||||||\n",
        "======\n",
        ">>>>>>\n",
        "x <<<<<<<<<\n",
        " =======\n",
    ] {
        let rendered = one_conflict(line, "b\n", "l\n", "r\n", line);
        assert!(
            rendered.contains("\n<<<<<<< ours\n") && rendered.contains("\n=======\nr\n"),
            "{line:?}: {rendered}"
        );
    }
    // A run of one character, not of several.
    let rendered = one_conflict("<<<<>>>>>>\n", "b\n", "l\n", "r\n", "");
    assert!(rendered.contains("\n<<<<<<< ours\n"), "{rendered}");
}

/// A conflict rendered with markers of `len` characters and `\n` line endings.
fn conflict(len: usize, l: &str, b: &str, r: &str) -> String {
    format!(
        "{} ours\n{l}{} common\n{b}{}\n{r}{} theirs\n",
        "<".repeat(len),
        "|".repeat(len),
        "=".repeat(len),
        ">".repeat(len),
    )
}

#[test]
fn a_run_of_seven_or_more_lengthens_every_marker() {
    for (line, len) in [
        ("<<<<<<<\n", 8),
        ("|||||||\n", 8),
        ("=======\n", 8),
        (">>>>>>>\n", 8),
        ("<<<<<<<<<<<<\n", 13),
        ("||||||||| x\n", 10),
        ("=======", 8),
    ] {
        // Inside a conflict, the line gets its newline if it lacks one.
        let ended = if line.ends_with('\n') {
            line.to_owned()
        } else {
            format!("{line}\n")
        };
        // In the lines both sides kept.
        assert_eq!(
            one_conflict("", "b\n", "l\n", "r\n", line),
            conflict(len, "l\n", "b\n", "r\n") + line,
            "{line:?}"
        );
        // In one file only.
        assert_eq!(
            render(format!("b\n{line}").as_bytes(), b"l\n", b"r\n"),
            conflict(len, "l\n", &format!("b\n{ended}"), "r\n"),
            "{line:?} in the base"
        );
        assert_eq!(
            render(b"b\n", format!("l\n{line}").as_bytes(), b"r\n"),
            conflict(len, &format!("l\n{ended}"), "b\n", "r\n"),
            "{line:?} on the left"
        );
        assert_eq!(
            render(b"b\n", b"l\n", format!("r\n{line}").as_bytes()),
            conflict(len, "l\n", "b\n", &format!("r\n{ended}")),
            "{line:?} on the right"
        );
    }
    // The longest run counts, over the three files.
    assert_eq!(
        render(b"<<<<<<<<\nb\n", b"=========\nl\n", b"r\n"),
        conflict(10, "=========\nl\n", "<<<<<<<<\nb\n", "r\n")
    );
}

#[test]
fn markers_end_lines_like_the_first_line_of_the_left_side() {
    // The first terminated line of the left side decides, even if others differ.
    assert_eq!(
        render(b"b\r\n", b"l\nm\r\n", b"r\r\n"),
        "<<<<<<< ours\nl\nm\r\n||||||| common\nb\r\n=======\nr\r\n>>>>>>> theirs\n"
    );
    assert_eq!(
        render(b"b\n", b"l\r\nm\n", b"r\n"),
        "<<<<<<< ours\r\nl\r\nm\n||||||| common\r\nb\n=======\r\nr\n>>>>>>> theirs\r\n"
    );
    // A left side without a terminated line: the right side decides, then the base.
    assert_eq!(
        render(b"b\n", b"l", b"r\r\n"),
        "<<<<<<< ours\r\nl\r\n||||||| common\r\nb\n=======\r\nr\r\n>>>>>>> theirs\r\n"
    );
    assert_eq!(
        render(b"b\r\n", b"", b"r"),
        "<<<<<<< ours\r\n||||||| common\r\nb\r\n=======\r\nr\r\n>>>>>>> theirs\r\n"
    );
    // No terminated line anywhere: `\n`.
    assert_eq!(
        render(b"b", b"l", b"r"),
        "<<<<<<< ours\nl\n||||||| common\nb\n=======\nr\n>>>>>>> theirs\n"
    );
}

#[test]
fn a_side_without_its_final_newline_gets_one_inside_a_conflict() {
    // Only inside the conflict: the lines both sides agree on keep their bytes.
    assert_eq!(
        render(b"a\r\nb", b"a\r\nl\r\nz", b"a\r\nr\r\nz"),
        "a\r\n<<<<<<< ours\r\nl\r\n||||||| common\r\nb\r\n=======\r\nr\r\n>>>>>>> theirs\r\nz"
    );
    // A last line that ends with a bare `\r` is not terminated either.
    assert_eq!(
        render(b"a\nb\r", b"a\nl\r", b"a\nr"),
        "a\n<<<<<<< ours\nl\r\n||||||| common\nb\r\n=======\nr\n>>>>>>> theirs\n"
    );
}

#[test]
fn the_label_error_displays() {
    assert_eq!(
        TextError::LineBreakInLabel.to_string(),
        "a label for conflict markers holds a line break"
    );
}

// A conflict a changeset holds, as a working copy writes it.

#[test]
fn a_held_conflict_writes_both_sides_and_the_base_between_markers_named_for_them() {
    let written = urd_text::held_markers(b"1\n2\n3\n", b"1\nours\n3\n", b"1\ntheirs\n3\n").unwrap();
    assert_eq!(
        written,
        b"1\n<<<<<<< ours\nours\n||||||| base\n2\n=======\ntheirs\n>>>>>>> theirs\n3\n"
    );
    assert!(urd_text::has_markers(&written));
    // A side removed is a side of no line; a file that is not text has no markers.
    let removed = urd_text::held_markers(b"a\n", b"b\n", b"").unwrap();
    assert_eq!(
        removed,
        b"<<<<<<< ours\nb\n||||||| base\na\n=======\n>>>>>>> theirs\n"
    );
    assert_eq!(urd_text::held_markers(b"", b"a\0", b"b\n"), None);
}

#[test]
fn markers_are_found_only_where_both_ends_of_one_start_lines() {
    let longer = urd_text::held_markers(b"x\n", b"<<<<<<<< y\n", b"z\n").unwrap();
    assert!(longer.starts_with(b"<<<<<<<<< ours\n"), "{longer:?}");
    assert!(urd_text::has_markers(&longer));
    for settled in [
        &b"1\nours\n3\n"[..],
        b"",
        b"<<<<<<< ours\nonly the start\n",
        b"text >>>>>>> theirs\nand <<<<<<< ours\n",
        b"<<<<<<<< long but\n>>>>>>\n",
        b"<<<<<<<x\n>>>>>>>y\n",
    ] {
        assert!(!urd_text::has_markers(settled), "{settled:?}");
    }
    assert!(urd_text::has_markers(b"<<<<<<<\r\na\r\n>>>>>>> theirs\r\n"));
}
