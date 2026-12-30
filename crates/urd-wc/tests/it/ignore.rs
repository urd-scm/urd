//! The patterns of an ignore file, on the cases written by hand: every rule of the syntax,
//! with the answer git gives (see `tests/ignore_git.rs`, which asks git itself).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::ignore_cases;

use std::fmt::Write as _;

use ignore_cases::CASES;
use urd_wc::ignore::{MAX_LEN, Patterns};

#[test]
fn every_case_written_by_hand_gets_its_answer() {
    let wrong: Vec<String> = CASES
        .iter()
        .filter_map(|case| {
            let found = Patterns::parse(case.text).decide(case.path, case.dir);
            (found != case.says).then(|| {
                format!(
                    "{}: {:?} says {found:?} of {:?} (a {}), not {:?}",
                    case.rule,
                    case.text,
                    case.path,
                    if case.dir { "directory" } else { "file" },
                    case.says
                )
            })
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    println!("{} cases", CASES.len());
}

#[test]
fn a_file_with_no_line_that_can_match_is_empty() {
    for text in [
        "",
        "\n\n",
        "# a comment\n",
        "   \n",
        "!",
        "/",
        "//",
        "[abc",
        "[[:nothing:]]",
        "a\\",
        "\u{feff}",
        "\r\n",
    ] {
        assert!(Patterns::parse(text).is_empty(), "{text:?}");
        assert_eq!(Patterns::parse(text).decide("a", false), None, "{text:?}");
    }
    for text in ["a", "!a", "*", "a/", "\\#", "[abc\nb"] {
        assert!(!Patterns::parse(text).is_empty(), "{text:?}");
    }
    assert!(Patterns::default().is_empty());
}

#[test]
fn a_path_is_only_ever_matched_from_the_file_s_directory() {
    // `decide` takes paths relative to the file's directory: a pattern with a `/` is matched
    // against the whole of it, and never against a part.
    let patterns = Patterns::parse("/a/b\nc/d\n");
    assert_eq!(patterns.decide("a/b", false), Some(true));
    assert_eq!(patterns.decide("x/a/b", false), None);
    assert_eq!(patterns.decide("c/d", false), Some(true));
    assert_eq!(patterns.decide("c/d/e", false), None);
}

#[test]
fn the_largest_ignore_file_that_applies_is_one_mebibyte() {
    assert_eq!(MAX_LEN, 1 << 20);
}

#[test]
fn many_lines_and_long_paths_are_answered_at_once() {
    // A thousand lines that each need the table of matches, and a path of 2000 bytes: some
    // ten million steps, whatever the lines.
    let mut text = String::new();
    for n in 0..1000 {
        writeln!(text, "**/x{n}*y*").unwrap();
    }
    let patterns = Patterns::parse(&text);
    let path = format!("{}/x5zzz", "a/".repeat(1000));
    assert_eq!(patterns.decide(&path, false), None);
}
