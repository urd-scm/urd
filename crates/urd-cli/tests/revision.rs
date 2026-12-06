//! The grammar of revisions: a table of texts accepted and refused, with the place of each
//! refusal, and by property, printing what was parsed parses back to it.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use proptest::prelude::*;
use urd_cli::revision::{self, AtPath, Base, Expected, MIN_PREFIX_DIGITS, Revision, RevisionError};
use urd_cli::{Code, Details};
use urd_types::id::IdPrefix;
use urd_types::path::RepoPath;

fn at(back: u64) -> Revision {
    Revision {
        base: Base::WorkingCopy,
        back,
    }
}

fn id(prefix: &str, back: u64) -> Revision {
    Revision {
        base: Base::Prefix(prefix.parse().unwrap()),
        back,
    }
}

#[test]
fn accepted_revisions() {
    let full = "0123456789abcdef".repeat(4);
    for (text, revision) in [
        ("@", at(0)),
        ("@~", at(1)),
        ("@~~", at(2)),
        ("@~0", at(0)),
        ("@~2~1", at(3)),
        ("@~2~", at(3)),
        ("@~007", at(7)),
        ("@~18446744073709551615", at(u64::MAX)),
        ("@~18446744073709551614~", at(u64::MAX)),
        ("abcd", id("abcd", 0)),
        ("ABCD~3", id("abcd", 3)),
        ("0aB9f~1~1", id("0ab9f", 2)),
        (&full, id(&full, 0)),
    ] {
        assert_eq!(text.parse::<Revision>(), Ok(revision), "{text}");
    }
}

#[test]
fn refused_revisions_say_where_and_what_was_expected() {
    let long = "a".repeat(65);
    for (text, position, expected) in [
        ("", 0, Expected::Base),
        ("x", 0, Expected::Base),
        ("~1", 0, Expected::Base),
        ("é", 0, Expected::Base),
        ("abc", 3, Expected::HexDigit),
        ("abcx", 3, Expected::HexDigit),
        ("abc~1", 3, Expected::HexDigit),
        (&long, 64, Expected::EndOfId),
        ("@x", 1, Expected::TildeOrEnd),
        ("@@", 1, Expected::TildeOrEnd),
        ("@~x", 2, Expected::TildeOrEnd),
        ("@~1x", 3, Expected::TildeOrEnd),
        ("@~1é", 3, Expected::TildeOrEnd),
        ("@~-1", 2, Expected::TildeOrEnd),
        ("abcdg", 4, Expected::TildeOrEnd),
        ("@:", 1, Expected::TildeOrEnd),
        (" @", 0, Expected::Base),
        ("@ ", 1, Expected::TildeOrEnd),
        // Counts that do not fit, alone or together.
        ("@~18446744073709551616", 2, Expected::SmallerCount),
        ("@~99999999999999999999999", 2, Expected::SmallerCount),
        ("@~18446744073709551615~1", 22, Expected::SmallerSum),
        ("@~18446744073709551615~", 22, Expected::SmallerSum),
        (
            "@~9223372036854775808~9223372036854775808",
            21,
            Expected::SmallerSum,
        ),
    ] {
        assert_eq!(
            text.parse::<Revision>(),
            Err(RevisionError { position, expected }),
            "{text}"
        );
    }
}

#[allow(clippy::unnecessary_wraps, reason = "the table compares options")]
fn path(text: &str) -> Option<RepoPath> {
    Some(RepoPath::new(text).unwrap())
}

#[test]
fn accepted_paths_in_a_revision() {
    for (text, revision, path) in [
        ("@:", at(0), None),
        ("@:src/main.rs", at(0), path("src/main.rs")),
        ("abcd~2:a/b", id("abcd", 2), path("a/b")),
        ("@~:a:b", at(1), path("a:b")),
        ("@:é/ü", at(0), path("é/ü")),
    ] {
        assert_eq!(
            text.parse::<AtPath>(),
            Ok(AtPath { revision, path }),
            "{text}"
        );
    }
}

#[test]
fn refused_paths_in_a_revision() {
    let name = "n".repeat(256);
    let long = format!("@:{}", vec!["n"; 2049].join("/"));
    let with_long_name = format!("@:a/{name}");
    for (text, position, expected) in [
        ("@", 1, Expected::TildeOrColon),
        ("@~2", 3, Expected::TildeOrColon),
        ("@x:a", 1, Expected::TildeOrColon),
        ("abc:a", 3, Expected::HexDigit),
        ("@:/a", 2, Expected::Name),
        ("@:a/", 4, Expected::Name),
        ("@:a//b", 4, Expected::Name),
        ("@:./a", 2, Expected::NotDotName),
        ("@:a/..", 4, Expected::NotDotName),
        ("@:a\0b", 3, Expected::NotNul),
        // Positions count characters: `é` is two bytes.
        ("@:é//", 4, Expected::Name),
        ("@:éé/../x", 5, Expected::NotDotName),
        (&with_long_name, 4, Expected::ShorterName),
        (&long, 2, Expected::ShorterPath),
    ] {
        assert_eq!(
            text.parse::<AtPath>(),
            Err(RevisionError { position, expected }),
            "{text}"
        );
    }
}

#[test]
fn a_refusal_is_the_failure_invalid_revision() {
    let failure = revision::revision("@~x").unwrap_err();
    assert_eq!(failure.code, Code::InvalidRevision);
    assert_eq!(
        failure.message,
        "invalid revision `@~x`: at character 3, expected `~` or the end"
    );
    assert_eq!(
        *failure.details,
        Details::InvalidRevision {
            text: "@~x".to_owned(),
            position: 2,
            expected: "`~` or the end".to_owned(),
        }
    );
    let failure = revision::at_path("abc:x").unwrap_err();
    assert_eq!(
        failure.message,
        "invalid revision `abc:x`: at character 4, expected a hex digit: the start of an id \
         has at least 4"
    );
    assert_eq!(revision::revision("@~2"), Ok(at(2)));
    assert_eq!(
        revision::at_path("@:a"),
        Ok(AtPath {
            revision: at(0),
            path: path("a"),
        })
    );
}

#[test]
fn the_shortest_prefix_is_the_command_lines_rule() {
    assert_eq!(MIN_PREFIX_DIGITS, 4);
    // The type itself takes a single digit.
    assert!("a".parse::<IdPrefix>().is_ok());
    assert!("a".parse::<Revision>().is_err());
}

fn base() -> impl Strategy<Value = Base> {
    prop_oneof![
        Just(Base::WorkingCopy),
        "[0-9a-fA-F]{4,64}".prop_map(|hex| Base::Prefix(hex.parse().unwrap())),
    ]
}

fn back() -> impl Strategy<Value = u64> {
    prop_oneof![0..5_u64, any::<u64>(), Just(u64::MAX)]
}

fn repo_path() -> impl Strategy<Value = Option<RepoPath>> {
    proptest::option::of(
        proptest::collection::vec("[a-zé:~@. ]{1,6}", 1..4)
            .prop_filter_map("not a path", |names| RepoPath::new(names.join("/")).ok()),
    )
}

proptest! {
    #[test]
    fn a_revision_prints_and_parses_back(base in base(), back in back()) {
        let revision = Revision { base, back };
        prop_assert_eq!(revision.to_string().parse::<Revision>(), Ok(revision));
    }

    #[test]
    fn a_path_in_a_revision_prints_and_parses_back(
        base in base(),
        back in back(),
        path in repo_path(),
    ) {
        let at_path = AtPath { revision: Revision { base, back }, path };
        prop_assert_eq!(at_path.to_string().parse::<AtPath>(), Ok(at_path.clone()));
    }

    #[test]
    fn tildes_add_up(counts in proptest::collection::vec(proptest::option::of(0..1000_u64), 0..6)) {
        let text: String = std::iter::once("@".to_owned())
            .chain(counts.iter().map(|count| match count {
                Some(count) => format!("~{count}"),
                None => "~".to_owned(),
            }))
            .collect();
        let sum = counts.iter().map(|count| count.unwrap_or(1)).sum();
        prop_assert_eq!(text.parse::<Revision>(), Ok(at(sum)));
    }

    #[test]
    fn any_text_parses_or_is_refused_inside_it(text in "\\PC{0,12}") {
        if let Err(error) = text.parse::<AtPath>() {
            prop_assert!(error.position <= text.chars().count());
        }
        if let Err(error) = text.parse::<Revision>() {
            prop_assert!(error.position <= text.chars().count());
        }
    }
}
