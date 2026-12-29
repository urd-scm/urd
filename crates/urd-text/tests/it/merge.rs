//! Specification of `merge` and of `Merge::render`: a table of three-way merges written by
//! hand, each with its exact chunks, and its exact content when it is clean or its exact
//! rendering with conflict markers when it is not.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_text::Kind::{Both, Conflict, Left, Right, Same};
use urd_text::{Chunk, Kind, Labels, Merge, TEXT_PROBE_LEN, TextError, merge};

const LABELS: Labels<'static> = Labels {
    left: "left",
    base: "base",
    right: "right",
};

/// An expected chunk, as its kind and its slices of `base`, `left` and `right`.
type Expected = (Kind, &'static [u8], &'static [u8], &'static [u8]);

enum Outcome {
    /// The merge is clean, with this content.
    Clean(&'static [u8]),
    /// The merge has conflicts, and renders as this with the labels [`LABELS`].
    Conflicted(&'static [u8]),
}

struct Case {
    name: &'static str,
    base: &'static [u8],
    left: &'static [u8],
    right: &'static [u8],
    chunks: &'static [Expected],
    outcome: Outcome,
}

/// The chunks whose slices are `expected`: each range starts where the one before ends.
fn chunks(expected: &[Expected]) -> Vec<Chunk> {
    let (mut base, mut left, mut right) = (0, 0, 0);
    let mut chunks = Vec::new();
    for &(kind, b, l, r) in expected {
        chunks.push(Chunk {
            kind,
            base: base..base + b.len(),
            left: left..left + l.len(),
            right: right..right + r.len(),
        });
        base += b.len();
        left += l.len();
        right += r.len();
    }
    chunks
}

/// Asserts that two byte strings are equal, showing them as text when they differ.
fn assert_bytes(got: &[u8], expected: &[u8], name: &str) {
    assert_eq!(
        String::from_utf8_lossy(got),
        String::from_utf8_lossy(expected),
        "{name}"
    );
    assert_eq!(got, expected, "{name}");
}

fn check(case: &Case) -> Merge<'static> {
    let name = case.name;
    let merged = merge(case.base, case.left, case.right).unwrap();
    assert_eq!(merged.base(), case.base, "{name}");
    assert_eq!(merged.left(), case.left, "{name}");
    assert_eq!(merged.right(), case.right, "{name}");
    assert_eq!(merged.chunks(), chunks(case.chunks), "{name}");
    // The table itself: its slices are those of its files.
    for (chunk, &(_, b, l, r)) in merged.chunks().iter().zip(case.chunks) {
        assert_eq!(&case.base[chunk.base.clone()], b, "{name}");
        assert_eq!(&case.left[chunk.left.clone()], l, "{name}");
        assert_eq!(&case.right[chunk.right.clone()], r, "{name}");
    }
    let conflicts = case.chunks.iter().filter(|c| c.0 == Conflict).count();
    assert_eq!(merged.conflicts(), conflicts, "{name}");
    match case.outcome {
        Outcome::Clean(content) => {
            assert_eq!(conflicts, 0, "{name}: the table says clean");
            assert!(merged.is_clean(), "{name}");
            assert_eq!(merged.content().as_deref(), Some(content), "{name}");
            // A clean merge renders as its content.
            assert_bytes(&merged.render(&LABELS).unwrap(), content, name);
        }
        Outcome::Conflicted(rendered) => {
            assert_ne!(conflicts, 0, "{name}: the table says conflicted");
            assert!(!merged.is_clean(), "{name}");
            assert_eq!(merged.content(), None, "{name}");
            assert_bytes(&merged.render(&LABELS).unwrap(), rendered, name);
        }
    }
    merged
}

const CASES: &[Case] = &[
    // Whole-file cases.
    Case {
        name: "three equal files",
        base: b"a\nb\n",
        left: b"a\nb\n",
        right: b"a\nb\n",
        chunks: &[(Same, b"a\nb\n", b"a\nb\n", b"a\nb\n")],
        outcome: Outcome::Clean(b"a\nb\n"),
    },
    Case {
        name: "three empty files",
        base: b"",
        left: b"",
        right: b"",
        chunks: &[],
        outcome: Outcome::Clean(b""),
    },
    Case {
        name: "both sides make the same change",
        base: b"a\n",
        left: b"b\n",
        right: b"b\n",
        chunks: &[(Both, b"a\n", b"b\n", b"b\n")],
        outcome: Outcome::Clean(b"b\n"),
    },
    Case {
        name: "both sides empty the file",
        base: b"a\n",
        left: b"",
        right: b"",
        chunks: &[(Both, b"a\n", b"", b"")],
        outcome: Outcome::Clean(b""),
    },
    Case {
        name: "only the left side changes",
        base: b"a\nb\n",
        left: b"a\nx\n",
        right: b"a\nb\n",
        chunks: &[(Left, b"a\nb\n", b"a\nx\n", b"a\nb\n")],
        outcome: Outcome::Clean(b"a\nx\n"),
    },
    Case {
        name: "only the right side changes",
        base: b"a\nb\n",
        left: b"a\nb\n",
        right: b"",
        chunks: &[(Right, b"a\nb\n", b"a\nb\n", b"")],
        outcome: Outcome::Clean(b""),
    },
    Case {
        name: "whole-file cases answer for binary files",
        base: b"a\0",
        left: b"a\0",
        right: b"b\0",
        chunks: &[(Right, b"a\0", b"a\0", b"b\0")],
        outcome: Outcome::Clean(b"b\0"),
    },
    Case {
        name: "empty base, equal additions",
        base: b"",
        left: b"a\nb\n",
        right: b"a\nb\n",
        chunks: &[(Both, b"", b"a\nb\n", b"a\nb\n")],
        outcome: Outcome::Clean(b"a\nb\n"),
    },
    // Clean line merges.
    Case {
        name: "edits at the start and at the end",
        base: b"a\nb\nc\nd\n",
        left: b"x\nb\nc\nd\n",
        right: b"a\nb\nc\ny\n",
        chunks: &[
            (Left, b"a\n", b"x\n", b"a\n"),
            (Same, b"b\nc\n", b"b\nc\n", b"b\nc\n"),
            (Right, b"d\n", b"d\n", b"y\n"),
        ],
        outcome: Outcome::Clean(b"x\nb\nc\ny\n"),
    },
    Case {
        name: "edits in the middle, one line apart",
        base: b"a\nb\nc\nd\ne\n",
        left: b"a\nB\nc\nd\ne\n",
        right: b"a\nb\nc\nD\ne\n",
        chunks: &[
            (Same, b"a\n", b"a\n", b"a\n"),
            (Left, b"b\n", b"B\n", b"b\n"),
            (Same, b"c\n", b"c\n", b"c\n"),
            (Right, b"d\n", b"d\n", b"D\n"),
            (Same, b"e\n", b"e\n", b"e\n"),
        ],
        outcome: Outcome::Clean(b"a\nB\nc\nD\ne\n"),
    },
    Case {
        name: "both sides insert the same lines at the same place",
        base: b"a\nb\nc\nd\n",
        left: b"a\nx\ny\nb\nc\nD\n",
        right: b"a\nx\ny\nb\nc\nd\n",
        chunks: &[
            (Same, b"a\n", b"a\n", b"a\n"),
            (Both, b"", b"x\ny\n", b"x\ny\n"),
            (Same, b"b\nc\n", b"b\nc\n", b"b\nc\n"),
            (Left, b"d\n", b"D\n", b"d\n"),
        ],
        outcome: Outcome::Clean(b"a\nx\ny\nb\nc\nD\n"),
    },
    Case {
        name: "both sides delete the same line",
        base: b"a\nb\nc\nd\n",
        left: b"a\nc\nD\n",
        right: b"a\nc\nd\n",
        chunks: &[
            (Same, b"a\n", b"a\n", b"a\n"),
            (Both, b"b\n", b"", b""),
            (Same, b"c\n", b"c\n", b"c\n"),
            (Left, b"d\n", b"D\n", b"d\n"),
        ],
        outcome: Outcome::Clean(b"a\nc\nD\n"),
    },
    Case {
        name: "one side adds the final newline, the other edits the first line",
        base: b"a\nb\nc",
        left: b"a\nb\nc\n",
        right: b"x\nb\nc",
        chunks: &[
            (Right, b"a\n", b"a\n", b"x\n"),
            (Same, b"b\n", b"b\n", b"b\n"),
            (Left, b"c", b"c\n", b"c"),
        ],
        outcome: Outcome::Clean(b"x\nb\nc\n"),
    },
    Case {
        name: "one side removes the final newline, the other edits the first line",
        base: b"a\nb\nc\n",
        left: b"a\nb\nc",
        right: b"x\nb\nc\n",
        chunks: &[
            (Right, b"a\n", b"a\n", b"x\n"),
            (Same, b"b\n", b"b\n", b"b\n"),
            (Left, b"c\n", b"c", b"c\n"),
        ],
        outcome: Outcome::Clean(b"x\nb\nc"),
    },
    Case {
        name: "a line that changes to CRLF, and a line added",
        base: b"a\nb\n",
        left: b"a\r\nb\n",
        right: b"a\nb\nc\n",
        chunks: &[
            (Left, b"a\n", b"a\r\n", b"a\n"),
            (Same, b"b\n", b"b\n", b"b\n"),
            (Right, b"", b"", b"c\n"),
        ],
        outcome: Outcome::Clean(b"a\r\nb\nc\n"),
    },
    Case {
        name: "bytes that are not UTF-8, clean",
        base: b"\xff\n\xfe\n\xfd\n",
        left: b"\x80\n\xfe\n\xfd\n",
        right: b"\xff\n\xfe\n\xc3\n",
        chunks: &[
            (Left, b"\xff\n", b"\x80\n", b"\xff\n"),
            (Same, b"\xfe\n", b"\xfe\n", b"\xfe\n"),
            (Right, b"\xfd\n", b"\xfd\n", b"\xc3\n"),
        ],
        outcome: Outcome::Clean(b"\x80\n\xfe\n\xc3\n"),
    },
    // Conflicts.
    Case {
        name: "edits that touch conflict",
        base: b"a\nb\nc\nd\n",
        left: b"a\nB\nc\nd\n",
        right: b"a\nb\nC\nd\n",
        chunks: &[
            (Same, b"a\n", b"a\n", b"a\n"),
            (Conflict, b"b\nc\n", b"B\nc\n", b"b\nC\n"),
            (Same, b"d\n", b"d\n", b"d\n"),
        ],
        outcome: Outcome::Conflicted(b"a\n<<<<<<< left\nB\nc\n||||||| base\nb\nc\n=======\nb\nC\n>>>>>>> right\nd\n"),
    },
    Case {
        name: "both sides insert different lines at the same place",
        base: b"a\nb\n",
        left: b"a\nx\nb\n",
        right: b"a\ny\nb\n",
        chunks: &[
            (Same, b"a\n", b"a\n", b"a\n"),
            (Conflict, b"", b"x\n", b"y\n"),
            (Same, b"b\n", b"b\n", b"b\n"),
        ],
        outcome: Outcome::Conflicted(b"a\n<<<<<<< left\nx\n||||||| base\n=======\ny\n>>>>>>> right\nb\n"),
    },
    Case {
        name: "a deleted line against a modified one",
        base: b"a\nb\nc\n",
        left: b"a\nc\n",
        right: b"a\nB\nc\n",
        chunks: &[
            (Same, b"a\n", b"a\n", b"a\n"),
            (Conflict, b"b\n", b"", b"B\n"),
            (Same, b"c\n", b"c\n", b"c\n"),
        ],
        outcome: Outcome::Conflicted(b"a\n<<<<<<< left\n||||||| base\nb\n=======\nB\n>>>>>>> right\nc\n"),
    },
    Case {
        name: "empty base, different additions",
        base: b"",
        left: b"a\nb\n",
        right: b"a\nc\n",
        chunks: &[(Both, b"", b"a\n", b"a\n"), (Conflict, b"", b"b\n", b"c\n")],
        outcome: Outcome::Conflicted(b"a\n<<<<<<< left\nb\n||||||| base\n=======\nc\n>>>>>>> right\n"),
    },
    Case {
        name: "one side empties the file, the other adds a line",
        base: b"a\n",
        left: b"",
        right: b"a\nb\n",
        chunks: &[(Conflict, b"a\n", b"", b"a\nb\n")],
        outcome: Outcome::Conflicted(b"<<<<<<< left\n||||||| base\na\n=======\na\nb\n>>>>>>> right\n"),
    },
    Case {
        name: "one side adds the final newline, the other edits the last line",
        base: b"a\nb",
        left: b"a\nb\n",
        right: b"a\nc",
        chunks: &[
            (Same, b"a\n", b"a\n", b"a\n"),
            (Conflict, b"b", b"b\n", b"c"),
        ],
        outcome: Outcome::Conflicted(b"a\n<<<<<<< left\nb\n||||||| base\nb\n=======\nc\n>>>>>>> right\n"),
    },
    Case {
        name: "both sides edit a last line that has no newline",
        base: b"a\nb",
        left: b"a\nc",
        right: b"a\nd",
        chunks: &[(Same, b"a\n", b"a\n", b"a\n"), (Conflict, b"b", b"c", b"d")],
        outcome: Outcome::Conflicted(b"a\n<<<<<<< left\nc\n||||||| base\nb\n=======\nd\n>>>>>>> right\n"),
    },
    Case {
        name: "CRLF files",
        base: b"a\r\nb\r\nc\r\n",
        left: b"a\r\nx\r\nc\r\n",
        right: b"a\r\ny\r\nc\r\n",
        chunks: &[
            (Same, b"a\r\n", b"a\r\n", b"a\r\n"),
            (Conflict, b"b\r\n", b"x\r\n", b"y\r\n"),
            (Same, b"c\r\n", b"c\r\n", b"c\r\n"),
        ],
        outcome: Outcome::Conflicted(b"a\r\n<<<<<<< left\r\nx\r\n||||||| base\r\nb\r\n=======\r\ny\r\n>>>>>>> right\r\nc\r\n"),
    },
    Case {
        name: "the left side has no terminated line, the right one has CRLF",
        base: b"a\r\n",
        left: b"",
        right: b"b\r\n",
        chunks: &[(Conflict, b"a\r\n", b"", b"b\r\n")],
        outcome: Outcome::Conflicted(b"<<<<<<< left\r\n||||||| base\r\na\r\n=======\r\nb\r\n>>>>>>> right\r\n"),
    },
    Case {
        name: "lines that look like markers",
        base: b"<<<<<<< x\nb\n=======\n",
        left: b"<<<<<<< x\nL\n=======\n",
        right: b"<<<<<<< x\nR\n=======\n",
        chunks: &[
            (Same, b"<<<<<<< x\n", b"<<<<<<< x\n", b"<<<<<<< x\n"),
            (Conflict, b"b\n", b"L\n", b"R\n"),
            (Same, b"=======\n", b"=======\n", b"=======\n"),
        ],
        outcome: Outcome::Conflicted(b"<<<<<<< x\n<<<<<<<< left\nL\n|||||||| base\nb\n========\nR\n>>>>>>>> right\n=======\n"),
    },
    Case {
        name: "a long marker-like line in the base only",
        base: b"a\n||||||||||\nb\n",
        left: b"a\n<<<<<<\nb\n",
        right: b"a\nc\nb\n",
        chunks: &[
            (Same, b"a\n", b"a\n", b"a\n"),
            (Conflict, b"||||||||||\n", b"<<<<<<\n", b"c\n"),
            (Same, b"b\n", b"b\n", b"b\n"),
        ],
        outcome: Outcome::Conflicted(b"a\n<<<<<<<<<<< left\n<<<<<<\n||||||||||| base\n||||||||||\n===========\nc\n>>>>>>>>>>> right\nb\n"),
    },
    Case {
        name: "narrowing at the start",
        base: b"a\nb\nc\n",
        left: b"a\ns\nx\nc\n",
        right: b"a\ns\ny\nc\n",
        chunks: &[
            (Same, b"a\n", b"a\n", b"a\n"),
            (Both, b"", b"s\n", b"s\n"),
            (Conflict, b"b\n", b"x\n", b"y\n"),
            (Same, b"c\n", b"c\n", b"c\n"),
        ],
        outcome: Outcome::Conflicted(b"a\ns\n<<<<<<< left\nx\n||||||| base\nb\n=======\ny\n>>>>>>> right\nc\n"),
    },
    Case {
        name: "narrowing at the end",
        base: b"a\nb\nc\n",
        left: b"a\nx\ns\nc\n",
        right: b"a\ny\ns\nc\n",
        chunks: &[
            (Same, b"a\n", b"a\n", b"a\n"),
            (Conflict, b"b\n", b"x\n", b"y\n"),
            (Both, b"", b"s\n", b"s\n"),
            (Same, b"c\n", b"c\n", b"c\n"),
        ],
        outcome: Outcome::Conflicted(b"a\n<<<<<<< left\nx\n||||||| base\nb\n=======\ny\n>>>>>>> right\ns\nc\n"),
    },
    Case {
        name: "narrowing at both ends",
        base: b"a\nb\nc\n",
        left: b"a\ns\nx\nt\nc\n",
        right: b"a\ns\ny\nt\nc\n",
        chunks: &[
            (Same, b"a\n", b"a\n", b"a\n"),
            (Both, b"", b"s\n", b"s\n"),
            (Conflict, b"b\n", b"x\n", b"y\n"),
            (Both, b"", b"t\n", b"t\n"),
            (Same, b"c\n", b"c\n", b"c\n"),
        ],
        outcome: Outcome::Conflicted(b"a\ns\n<<<<<<< left\nx\n||||||| base\nb\n=======\ny\n>>>>>>> right\nt\nc\n"),
    },
    Case {
        name: "narrowing to an empty side",
        base: b"a\nb\nc\n",
        left: b"a\ns\nc\n",
        right: b"a\ns\nt\nc\n",
        chunks: &[
            (Same, b"a\n", b"a\n", b"a\n"),
            (Both, b"", b"s\n", b"s\n"),
            (Conflict, b"b\n", b"", b"t\n"),
            (Same, b"c\n", b"c\n", b"c\n"),
        ],
        outcome: Outcome::Conflicted(b"a\ns\n<<<<<<< left\n||||||| base\nb\n=======\nt\n>>>>>>> right\nc\n"),
    },
    Case {
        // After narrowing, the left side of the conflict equals its base: still a conflict.
        name: "narrowing keeps a side equal to the base in the conflict",
        base: b"a\nb\nc\n",
        left: b"a\ns\nb\nc\n",
        right: b"a\ns\nx\nc\n",
        chunks: &[
            (Same, b"a\n", b"a\n", b"a\n"),
            (Both, b"", b"s\n", b"s\n"),
            (Conflict, b"b\n", b"b\n", b"x\n"),
            (Same, b"c\n", b"c\n", b"c\n"),
        ],
        outcome: Outcome::Conflicted(b"a\ns\n<<<<<<< left\nb\n||||||| base\nb\n=======\nx\n>>>>>>> right\nc\n"),
    },
    Case {
        name: "several conflicts in one file",
        base: b"a\nb\nc\nd\ne\n",
        left: b"a\nX\nc\nY\ne\n",
        right: b"a\nP\nc\nQ\ne\n",
        chunks: &[
            (Same, b"a\n", b"a\n", b"a\n"),
            (Conflict, b"b\n", b"X\n", b"P\n"),
            (Same, b"c\n", b"c\n", b"c\n"),
            (Conflict, b"d\n", b"Y\n", b"Q\n"),
            (Same, b"e\n", b"e\n", b"e\n"),
        ],
        outcome: Outcome::Conflicted(b"a\n<<<<<<< left\nX\n||||||| base\nb\n=======\nP\n>>>>>>> right\nc\n<<<<<<< left\nY\n||||||| base\nd\n=======\nQ\n>>>>>>> right\ne\n"),
    },
    Case {
        name: "bytes that are not UTF-8, conflicted",
        base: b"\xff\n\xfe\n",
        left: b"\x80\n\xfe\n",
        right: b"\xc3\n\xfe\n",
        chunks: &[
            (Conflict, b"\xff\n", b"\x80\n", b"\xc3\n"),
            (Same, b"\xfe\n", b"\xfe\n", b"\xfe\n"),
        ],
        outcome: Outcome::Conflicted(b"<<<<<<< left\n\x80\n||||||| base\n\xff\n=======\n\xc3\n>>>>>>> right\n\xfe\n"),
    },
    // The left's new item could also be written one line further down, from `b: 2` to the
    // `{` that opens the next item. It would then touch the right's edit, and the merge
    // would be a conflict. The diff puts a change on a whole item, so there is none.
    Case {
        name: "an item added just before an item that the other side edits",
        base: b"[\n  {\n    a: 1\n  },\n  {\n    c: 3\n  },\n]\n",
        left: b"[\n  {\n    a: 1\n  },\n  {\n    b: 2\n  },\n  {\n    c: 3\n  },\n]\n",
        right: b"[\n  {\n    a: 1\n  },\n  {\n    c: 4\n  },\n]\n",
        chunks: &[
            (Same, b"[\n  {\n    a: 1\n  },\n", b"[\n  {\n    a: 1\n  },\n", b"[\n  {\n    a: 1\n  },\n"),
            (Left, b"", b"  {\n    b: 2\n  },\n", b""),
            (Same, b"  {\n", b"  {\n", b"  {\n"),
            (Right, b"    c: 3\n", b"    c: 3\n", b"    c: 4\n"),
            (Same, b"  },\n]\n", b"  },\n]\n", b"  },\n]\n"),
        ],
        outcome: Outcome::Clean(b"[\n  {\n    a: 1\n  },\n  {\n    b: 2\n  },\n  {\n    c: 4\n  },\n]\n"),
    },
];

#[test]
fn the_table() {
    assert!(CASES.len() >= 25);
    for case in CASES {
        check(case);
    }
}

#[test]
fn the_table_with_the_sides_swapped() {
    for case in CASES {
        let swapped: Vec<Expected> = case
            .chunks
            .iter()
            .map(|&(kind, b, l, r)| {
                let kind = match kind {
                    Left => Right,
                    Right => Left,
                    kind => kind,
                };
                (kind, b, r, l)
            })
            .collect();
        let merged = merge(case.base, case.right, case.left).unwrap();
        assert_eq!(merged.chunks(), chunks(&swapped), "{}", case.name);
    }
}

#[test]
fn a_nul_byte_makes_a_file_binary() {
    assert_eq!(merge(b"a\n", b"b\0\n", b"c\n"), Err(TextError::NotText));
    assert_eq!(merge(b"\0a\n", b"b\n", b"c\n"), Err(TextError::NotText));
    assert_eq!(merge(b"a\n", b"b\n", b"c\n\0"), Err(TextError::NotText));
    // The whole-file cases still answer.
    assert_eq!(
        merge(b"a\0", b"b\0", b"a\0").unwrap().content().as_deref(),
        Some(&b"b\0"[..])
    );
    assert_eq!(
        merge(b"a\0", b"b\0", b"b\0").unwrap().content().as_deref(),
        Some(&b"b\0"[..])
    );
}

#[test]
fn a_nul_byte_far_into_the_file_does_not_make_it_binary() {
    let mut base = vec![b'\n'; TEXT_PROBE_LEN];
    base.extend_from_slice(b"\0\n");
    let mut left = base.clone();
    left[0] = b'x';
    let mut right = base.clone();
    right[TEXT_PROBE_LEN] = b'y';
    let merged = merge(&base, &left, &right).unwrap();
    let mut expected = left.clone();
    expected[TEXT_PROBE_LEN] = b'y';
    assert_eq!(merged.content(), Some(expected));
}

#[test]
fn errors_display() {
    assert_eq!(
        TextError::NotText.to_string(),
        "a file is binary: a NUL byte among its first 8000 bytes"
    );
    assert_eq!(
        TextError::TooManyLines.to_string(),
        "a file holds more than 1073741823 lines"
    );
}

#[test]
fn a_merge_can_be_sent_to_other_threads() {
    fn shared<T: Send + Sync + Clone>() {}
    shared::<Merge<'static>>();
    shared::<Chunk>();
    shared::<TextError>();
}
