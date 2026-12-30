//! The grammar of revisions: a table of texts accepted and refused, with the place of each
//! refusal, and by property, printing what was parsed parses back to it.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use proptest::prelude::*;
use urd_engine::{RefName, SourceName};
use urd_types::id::IdPrefix;
use urd_types::path::RepoPath;
use urd_view::revision::{AtPath, Base, Expected, MIN_PREFIX_DIGITS, Revision, RevisionError};

fn at(back: u64) -> Revision {
    Revision {
        base: Base::WorkingCopy,
        back,
    }
}

/// Hex digits written in lowercase: the start of an id, or a name.
fn id(prefix: &str, back: u64) -> Revision {
    Revision {
        base: Base::Prefix {
            prefix: prefix.parse().unwrap(),
            also_name: true,
        },
        back,
    }
}

/// Hex digits written with an upper case letter: only the start of an id.
fn only_id(prefix: &str, back: u64) -> Revision {
    Revision {
        base: Base::Prefix {
            prefix: prefix.parse().unwrap(),
            also_name: false,
        },
        back,
    }
}

fn ref_name(text: &str) -> RefName {
    RefName::new(text).unwrap()
}

fn name(text: &str, back: u64) -> Revision {
    Revision {
        base: Base::Name(ref_name(text)),
        back,
    }
}

fn reference(text: &str, back: u64) -> Revision {
    Revision {
        base: Base::Ref(ref_name(text)),
        back,
    }
}

fn tag(text: &str, back: u64) -> Revision {
    Revision {
        base: Base::Tag(ref_name(text)),
        back,
    }
}

fn mapped(source: &str, id: &str, back: u64) -> Revision {
    Revision {
        base: Base::Mapped {
            source: SourceName::new(source).unwrap(),
            id: id.parse().unwrap(),
        },
        back,
    }
}

#[test]
fn accepted_revisions() {
    let full = "0123456789abcdef".repeat(4);
    let sha1 = "0123456789abcdef0123456789abcdef01234567";
    let longest_id = "f".repeat(128);
    // 255 bytes, in parts of at most 64.
    let longest_name = [
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(63),
    ]
    .join("/");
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
        // Hex digits: the start of an id; in lowercase, perhaps a name too.
        ("abcd", id("abcd", 0)),
        ("2024", id("2024", 0)),
        ("ABCD~3", only_id("abcd", 3)),
        ("0aB9f~1~1", only_id("0ab9f", 2)),
        (&full, id(&full, 0)),
        // Names: a ref, else a tag.
        ("main", name("main", 0)),
        ("main~2", name("main", 2)),
        ("release/1.0~", name("release/1.0", 1)),
        ("v2.40.0", name("v2.40.0", 0)),
        ("x", name("x", 0)),
        // Fewer hex digits than an id needs, and more than an id has, in a name of parts.
        ("abc", name("abc", 0)),
        ("abcx", name("abcx", 0)),
        ("abc~1", name("abc", 1)),
        ("abcdg", name("abcdg", 0)),
        ("abcd/ef", name("abcd/ef", 0)),
        (&longest_name, name(&longest_name, 0)),
        // A ref only, a tag only: hex digits too.
        ("ref#main", reference("main", 0)),
        ("ref#2024~1", reference("2024", 1)),
        ("tag#v2.40.0", tag("v2.40.0", 0)),
        ("tag#a/b~2~", tag("a/b", 3)),
        // A commit of a source, by the start of its id there, or the whole id.
        ("git#1a2b", mapped("git", "1a2b", 0)),
        ("git#1A2B3C4~1", mapped("git", "1a2b3c4", 1)),
        (&format!("git#{sha1}"), mapped("git", sha1, 0)),
        (
            &format!("svn-main#{longest_id}"),
            mapped("svn-main", &longest_id, 0),
        ),
        ("a.b_c-d#0000", mapped("a.b_c-d", "0000", 0)),
        ("refs#abcd", mapped("refs", "abcd", 0)),
    ] {
        assert_eq!(text.parse::<Revision>(), Ok(revision), "{text}");
    }
}

#[test]
fn refused_revisions_say_where_and_what_was_expected() {
    let long = "a".repeat(65);
    let long_name = [
        "a".repeat(64),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(63),
    ]
    .join("/");
    let long_part = format!("x/{}", "c".repeat(65));
    let long_source = format!("{}#abcd", "s".repeat(65));
    let long_id = format!("git#{}", "f".repeat(129));
    for (text, position, expected) in [
        ("", 0, Expected::Base),
        ("~1", 0, Expected::Base),
        ("é", 0, Expected::Base),
        (" @", 0, Expected::Base),
        ("-a", 0, Expected::Base),
        (".a", 0, Expected::Base),
        // A name with upper case.
        ("Main", 0, Expected::Base),
        ("maIn", 2, Expected::NameChar),
        ("main/Dev", 5, Expected::NameChar),
        ("a b", 1, Expected::NameChar),
        ("aé", 1, Expected::NameChar),
        // Hex digits in upper case are an id only, which needs four.
        ("ABC", 3, Expected::HexDigit),
        ("ABC~1", 3, Expected::HexDigit),
        (&long, 64, Expected::EndOfId),
        // The rules of a name.
        ("a//b", 2, Expected::Part),
        ("a/", 2, Expected::Part),
        ("/a", 0, Expected::Base),
        ("a/.b", 2, Expected::PartStart),
        ("a/-b", 2, Expected::PartStart),
        ("a..b", 2, Expected::NotSecondDot),
        ("a.lock", 1, Expected::NotLock),
        ("a.lock/b", 1, Expected::NotLock),
        ("b/xy.lock~1", 4, Expected::NotLock),
        ("a.", 1, Expected::NotTrailingDot),
        ("v1.~1", 2, Expected::NotTrailingDot),
        (&long_part, 66, Expected::ShorterPart),
        (&long_name, 255, Expected::ShorterRefName),
        // A ref or a tag only: a name after `#`.
        ("ref#", 4, Expected::RefName),
        ("ref#~1", 4, Expected::RefName),
        ("tag#", 4, Expected::RefName),
        ("ref#Main", 4, Expected::NameChar),
        ("tag#.x", 4, Expected::PartStart),
        ("tag#a#b", 5, Expected::NameChar),
        // A source and an id.
        ("#x", 0, Expected::Source),
        ("#", 0, Expected::Source),
        ("Git#abcd", 0, Expected::Base),
        ("gIt#abcd", 1, Expected::SourceChar),
        ("a/b#abcd", 1, Expected::SourceChar),
        (&long_source, 64, Expected::ShorterSource),
        ("git#", 4, Expected::HexDigit),
        ("git#~1", 4, Expected::HexDigit),
        ("git#abc", 7, Expected::HexDigit),
        ("git#abx", 6, Expected::HexDigit),
        ("git#abcdx", 8, Expected::IdDigit),
        ("git#ab#cd", 6, Expected::HexDigit),
        (&long_id, 132, Expected::EndOfSourceId),
        // After the base.
        ("@x", 1, Expected::TildeOrEnd),
        ("@@", 1, Expected::TildeOrEnd),
        ("@~x", 2, Expected::TildeOrEnd),
        ("@~1x", 3, Expected::TildeOrEnd),
        ("@~1é", 3, Expected::TildeOrEnd),
        ("@~-1", 2, Expected::TildeOrEnd),
        ("main~x", 5, Expected::TildeOrEnd),
        ("git#abcd~1x", 10, Expected::TildeOrEnd),
        ("@:", 1, Expected::TildeOrEnd),
        ("main:", 4, Expected::TildeOrEnd),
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
        ("main~18446744073709551615~", 25, Expected::SmallerSum),
    ] {
        assert_eq!(
            text.parse::<Revision>(),
            Err(RevisionError { position, expected }),
            "{text}"
        );
    }
}

#[test]
fn positions_count_characters() {
    // `é` is two bytes, one character: the place after it is the second character.
    assert_eq!(
        "éa".parse::<Revision>(),
        Err(RevisionError {
            position: 0,
            expected: Expected::Base,
        })
    );
    let long = [
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        format!("{}é", "d".repeat(62)),
    ]
    .join("/");
    // 255 bytes are 254 characters of the name and the first byte of `é`, at fault.
    assert_eq!(
        long.parse::<Revision>(),
        Err(RevisionError {
            position: 254,
            expected: Expected::ShorterRefName,
        })
    );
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
        ("main:a", name("main", 0), path("a")),
        ("abc:a", name("abc", 0), path("a")),
        ("tag#v1~1:a/b", tag("v1", 1), path("a/b")),
        ("git#abcd:", mapped("git", "abcd", 0), None),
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
        ("main", 4, Expected::TildeOrColon),
        ("@x:a", 1, Expected::TildeOrColon),
        ("ABC:a", 3, Expected::HexDigit),
        ("Abc:a", 3, Expected::HexDigit),
        ("Abx:a", 0, Expected::Base),
        ("git#ab:a", 6, Expected::HexDigit),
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
fn the_shortest_prefix_is_four_digits() {
    assert_eq!(MIN_PREFIX_DIGITS, 4);
    // The type itself takes a single digit.
    assert!("a".parse::<IdPrefix>().is_ok());
    assert!(matches!(
        "a".parse::<Revision>(),
        Ok(Revision {
            base: Base::Name(_),
            ..
        })
    ));
    assert!("A".parse::<Revision>().is_err());
    assert!("git#a".parse::<Revision>().is_err());
}

/// The text of a base of every form; each parses.
fn base_text() -> impl Strategy<Value = String> {
    let part = "[a-z0-9][a-z0-9_-]{0,6}(\\.[a-z0-9_-]{1,3})?";
    let name = prop::collection::vec(part, 1..4).prop_map(|parts| parts.join("/"));
    let source = "[a-z0-9][a-z0-9._-]{0,8}";
    prop_oneof![
        Just("@".to_owned()),
        "[0-9a-f]{4,64}",
        "[0-9a-fA-F]{4,64}",
        name.clone(),
        name.clone().prop_map(|name| format!("ref#{name}")),
        name.prop_map(|name| format!("tag#{name}")),
        (source, "[0-9a-fA-F]{4,128}").prop_map(|(source, id)| format!("{source}#{id}")),
    ]
    .prop_filter("a name that breaks a rule", |text| {
        text.parse::<Revision>().is_ok()
    })
}

fn back() -> impl Strategy<Value = u64> {
    prop_oneof![0..5_u64, any::<u64>(), Just(u64::MAX)]
}

fn repo_path() -> impl Strategy<Value = Option<RepoPath>> {
    proptest::option::of(
        proptest::collection::vec("[a-zé:~@#. ]{1,6}", 1..4)
            .prop_filter_map("not a path", |names| RepoPath::new(names.join("/")).ok()),
    )
}

proptest! {
    #[test]
    fn a_revision_prints_and_parses_back(base in base_text(), back in back()) {
        let revision = Revision { back, ..base.parse::<Revision>().unwrap() };
        prop_assert_eq!(revision.to_string().parse::<Revision>(), Ok(revision.clone()));
    }

    #[test]
    fn a_path_in_a_revision_prints_and_parses_back(
        base in base_text(),
        back in back(),
        path in repo_path(),
    ) {
        let revision = Revision { back, ..base.parse::<Revision>().unwrap() };
        let at_path = AtPath { revision, path };
        prop_assert_eq!(at_path.to_string().parse::<AtPath>(), Ok(at_path.clone()));
    }

    #[test]
    fn a_name_that_is_a_name_of_a_ref_parses_as_one(base in base_text()) {
        // Hex digits of an id's length are read as the start of an id that may be a name;
        // every other name of a ref is a name.
        let revision = base.parse::<Revision>().unwrap();
        if let Ok(name) = RefName::new(base.clone()) {
            let hex = base.len() >= MIN_PREFIX_DIGITS && base.len() <= IdPrefix::MAX_DIGITS
                && base.bytes().all(|byte| byte.is_ascii_hexdigit());
            if hex {
                let is_prefix = matches!(
                    revision.base,
                    Base::Prefix { also_name: true, .. }
                );
                prop_assert!(is_prefix);
            } else {
                prop_assert_eq!(revision.base, Base::Name(name));
            }
        }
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

    #[test]
    fn a_text_of_the_characters_of_revisions_parses_or_is_refused_inside_it(
        text in "[a-gA-G0-9@~#:/._ -]{0,16}",
    ) {
        if let Err(error) = text.parse::<AtPath>() {
            prop_assert!(error.position <= text.chars().count());
        }
        if let Err(error) = text.parse::<Revision>() {
            prop_assert!(error.position <= text.chars().count());
        }
    }
}

#[test]
fn a_refusal_says_the_character_counted_from_one_and_what_was_expected() {
    for (text, message) in [
        ("@~x", "at character 3, expected `~` or the end"),
        (
            "maIn",
            "at character 3, expected a lowercase ASCII letter, a digit, `.`, `_`, `-` or `/`: \
             a name has no upper case",
        ),
        ("", "at character 1, expected `@`, a name, or hex digits"),
    ] {
        assert_eq!(
            text.parse::<Revision>().unwrap_err().to_string(),
            message,
            "{text}"
        );
    }
    assert_eq!(
        "ABC:x".parse::<AtPath>().unwrap_err().to_string(),
        "at character 4, expected a hex digit: the start of an id has at least 4"
    );
}

#[test]
fn what_each_refusal_expected_in_words() {
    for (expected, words) in [
        (Expected::Base, "`@`, a name, or hex digits"),
        (
            Expected::HexDigit,
            "a hex digit: the start of an id has at least 4",
        ),
        (
            Expected::EndOfId,
            "the end of the id: it has at most 64 hex digits",
        ),
        (Expected::SmallerCount, "a count that fits in 64 bits"),
        (Expected::SmallerSum, "counts whose sum fits in 64 bits"),
        (Expected::TildeOrEnd, "`~` or the end"),
        (Expected::TildeOrColon, "`~` or `:`"),
        (Expected::Name, "a name: a path has no empty name"),
        (Expected::NotDotName, "a name other than `.` and `..`"),
        (Expected::NotNul, "a character other than NUL"),
        (Expected::ShorterName, "a name of at most 255 bytes"),
        (Expected::ShorterPath, "a path of at most 4096 bytes"),
        (Expected::RefName, "the name of a ref or a tag"),
        (
            Expected::NameChar,
            "a lowercase ASCII letter, a digit, `.`, `_`, `-` or `/`: a name has no upper case",
        ),
        (
            Expected::PartStart,
            "a letter or a digit: each part of a name starts with one",
        ),
        (Expected::Part, "a part of a name: a name has no empty part"),
        (
            Expected::ShorterPart,
            "`/` or the end of the name: a part of a name has at most 64 bytes",
        ),
        (
            Expected::ShorterRefName,
            "the end of the name: a name has at most 255 bytes",
        ),
        (
            Expected::NotSecondDot,
            "a character other than `.`: a name has no `..`",
        ),
        (
            Expected::NotLock,
            "a part of a name that does not end with `.lock`",
        ),
        (
            Expected::NotTrailingDot,
            "a name that does not end with `.`",
        ),
        (
            Expected::Source,
            "the name of a source, or `ref` or `tag`, before `#`",
        ),
        (
            Expected::SourceChar,
            "a lowercase ASCII letter, a digit, `.`, `_`, `-` or `#`",
        ),
        (
            Expected::ShorterSource,
            "`#`: the name of a source has at most 64 bytes",
        ),
        (Expected::IdDigit, "a hex digit: an id is hex digits"),
        (
            Expected::EndOfSourceId,
            "the end of the id: an id of a source has at most 128 hex digits",
        ),
    ] {
        assert_eq!(expected.to_string(), words, "{expected:?}");
    }
}

#[test]
fn a_revision_prints_in_its_shortest_form() {
    // No `~0`: a revision that goes no step back prints as its base alone.
    for (revision, text) in [
        (at(0), "@"),
        (at(2), "@~2"),
        (id("abcd", 0), "abcd"),
        (only_id("abcd", 1), "ABCD~1"),
        (name("main", 0), "main"),
        (reference("main", 0), "ref#main"),
        (tag("v1.0", 3), "tag#v1.0~3"),
        (mapped("git", "1a2b", 0), "git#1a2b"),
    ] {
        assert_eq!(revision.to_string(), text);
    }
    let top = AtPath {
        revision: name("main", 0),
        path: None,
    };
    assert_eq!(top.to_string(), "main:");
    let file = AtPath {
        revision: at(1),
        path: path("a/b"),
    };
    assert_eq!(file.to_string(), "@~1:a/b");
}
