//! The names of refs and tags, of sources, and the ids a source gives: every rule at its
//! edges, and every name of a ref also a name git takes for a reference.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::process::Command;

use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use urd_engine::{
    InvalidRefName, InvalidSourceId, InvalidSourceIdPrefix, InvalidSourceName, RefName, SourceId,
    SourceIdPrefix, SourceName, WorkspaceName,
};

fn name(text: &str) -> Result<RefName, InvalidRefName> {
    RefName::new(text)
}

#[test]
fn a_name_is_components_of_a_workspace_name_separated_by_slashes() {
    for good in [
        "main",
        "a",
        "0",
        "release/1.2",
        "a/b/c",
        "env/production",
        "a_b-c.d/e",
        "v1.0.0",
        "a./b",
        "a.-",
        "x.lockx",
        "lock",
    ] {
        assert_eq!(name(good).unwrap().as_str(), good, "{good}");
    }
    assert_eq!(name(""), Err(InvalidRefName::Empty));
}

#[test]
fn no_component_is_empty() {
    assert_eq!(
        name("/a"),
        Err(InvalidRefName::EmptyComponent { position: 0 })
    );
    assert_eq!(
        name("a/"),
        Err(InvalidRefName::EmptyComponent { position: 2 })
    );
    assert_eq!(
        name("a//b"),
        Err(InvalidRefName::EmptyComponent { position: 2 })
    );
    assert_eq!(
        name("/"),
        Err(InvalidRefName::EmptyComponent { position: 0 })
    );
    assert_eq!(
        name("a/b/"),
        Err(InvalidRefName::EmptyComponent { position: 4 })
    );
}

#[test]
fn each_component_starts_with_a_letter_or_a_digit() {
    for (text, position) in [
        ("-a", 0),
        (".a", 0),
        ("_a", 0),
        ("a/.b", 2),
        ("a/-b", 2),
        ("a/_", 2),
        // `.` and `..` are never components.
        (".", 0),
        ("..", 0),
        ("a/.", 2),
        ("a/../b", 2),
        ("a/./b", 2),
        (".lock", 0),
    ] {
        assert_eq!(
            name(text),
            Err(InvalidRefName::Start { position }),
            "{text}"
        );
    }
}

#[test]
fn only_lowercase_letters_digits_three_signs_and_slashes() {
    for (text, position) in [
        ("A", 0),
        ("mAin", 1),
        ("a/B", 2),
        ("a b", 1),
        ("a\\b", 1),
        ("a:b", 1),
        ("a~1", 1),
        ("a^", 1),
        ("a?", 1),
        ("a*", 1),
        ("a[b", 1),
        ("a@{1}", 1),
        ("ab\0", 2),
        // Not ASCII: its first byte is refused.
        ("aé", 1),
    ] {
        assert_eq!(name(text), Err(InvalidRefName::Byte { position }), "{text}");
    }
}

#[test]
fn no_component_ends_with_lock() {
    assert_eq!(name("a.lock"), Err(InvalidRefName::Lock { position: 0 }));
    assert_eq!(name("a/b.lock"), Err(InvalidRefName::Lock { position: 2 }));
    assert_eq!(name("a.lock/b"), Err(InvalidRefName::Lock { position: 0 }));
    assert_eq!(
        name("x/0.lock/y"),
        Err(InvalidRefName::Lock { position: 2 })
    );
}

#[test]
fn no_two_dots_in_a_row_and_no_dot_at_the_end() {
    // Both are refused by git in a reference, whatever the component.
    assert_eq!(name("a..b"), Err(InvalidRefName::DoubleDot { position: 1 }));
    assert_eq!(
        name("a/b..c"),
        Err(InvalidRefName::DoubleDot { position: 3 })
    );
    assert_eq!(name("a.."), Err(InvalidRefName::DoubleDot { position: 1 }));
    assert_eq!(name("a."), Err(InvalidRefName::TrailingDot));
    assert_eq!(name("a/b."), Err(InvalidRefName::TrailingDot));
    // A dot ends a component that is not the last.
    assert!(name("a./b").is_ok());
}

#[test]
fn the_length_is_checked_first_then_each_component_in_order() {
    // The longest name: four components, 64 + 1 + 64 + 1 + 64 + 1 + 60 bytes.
    let longest = [
        "a".repeat(64),
        "b".repeat(64),
        "c".repeat(64),
        "d".repeat(60),
    ]
    .join("/");
    assert_eq!(longest.len(), RefName::MAX_LEN);
    assert_eq!(name(&longest).unwrap().as_str(), longest);
    assert_eq!(RefName::MAX_LEN, 255);
    let over = format!("{longest}d");
    assert_eq!(name(&over), Err(InvalidRefName::TooLong { len: 256 }));
    assert_eq!(
        name(&"-".repeat(300)),
        Err(InvalidRefName::TooLong { len: 300 })
    );
    // A component has the length of a workspace's name at most.
    let component = "a".repeat(WorkspaceName::MAX_LEN);
    assert!(name(&component).is_ok());
    let long = format!("x/{component}b/c");
    assert_eq!(
        name(&long),
        Err(InvalidRefName::LongComponent {
            position: 2,
            len: 65
        })
    );
    // The first rule broken, in the order of the bytes.
    assert_eq!(name("A/-"), Err(InvalidRefName::Byte { position: 0 }));
    assert_eq!(name("a/-/B"), Err(InvalidRefName::Start { position: 2 }));
    assert_eq!(
        name("a..b/c.lock"),
        Err(InvalidRefName::DoubleDot { position: 1 })
    );
    assert_eq!(
        name("a.lock/b..c"),
        Err(InvalidRefName::Lock { position: 0 })
    );
}

#[test]
fn a_name_says_its_directories_shortest_first() {
    let dirs =
        |text: &str| -> Vec<String> { name(text).unwrap().dirs().map(str::to_owned).collect() };
    assert_eq!(dirs("main"), Vec::<String>::new());
    assert_eq!(dirs("a/b"), ["a"]);
    assert_eq!(dirs("a./b/c"), ["a.", "a./b"]);
}

#[test]
fn a_name_as_text() {
    let main = name("release/1.0").unwrap();
    assert_eq!(main.to_string(), "release/1.0");
    assert_eq!(format!("{main:?}"), "RefName(\"release/1.0\")");
    assert_eq!(main, "release/1.0".parse().unwrap());
    assert_eq!(
        name("a.lock").unwrap_err().to_string(),
        "the component of a ref's name at byte 0 ends with `.lock`"
    );
    assert!(name("a").unwrap() < name("a-b").unwrap());
    assert!(name("a-b").unwrap() < name("a/b").unwrap());
}

/// Whether git takes `refs/tags/<text>` as the name of a reference.
#[allow(
    clippy::disallowed_methods,
    reason = "runs git itself, the judge of its names; no other test of the crate starts a process"
)]
fn git_takes(text: &str) -> bool {
    let status = Command::new("git")
        .args(["check-ref-format", &format!("refs/tags/{text}")])
        .status()
        .unwrap_or_else(|error| panic!("git can't be run: {error}"));
    status.success()
}

#[test]
fn every_name_of_a_ref_is_a_name_of_a_git_reference() {
    // The edges first, then names drawn from the bytes the rules are about.
    for text in [
        "a", "a./b", "a.-", "x.lockx", "a/b/c", "v1.0", "0", "a_b", "lock", "a-.b",
    ] {
        assert!(name(text).is_ok(), "{text}");
        assert!(git_takes(text), "{text}");
    }
    for text in ["a.", "a..b", "a.lock", "a/.b", "a//b", "a/", ".a"] {
        assert!(name(text).is_err(), "{text}");
        assert!(!git_takes(text), "{text}");
    }
    let config = ProptestConfig {
        cases: 300,
        ..ProptestConfig::default()
    };
    let mut runner = TestRunner::new(config);
    let taken = std::cell::Cell::new(0);
    // Components mostly right, sometimes starting with a sign or ending with `.lock`.
    let component = prop_oneof![
        12 => "[a-c0][a-c0_-]{0,3}(\\.[a-c0_-]{1,2}){0,2}\\.?",
        1 => "[._-][a-c]{0,2}",
        1 => "[a-c]{1,2}\\.lock",
        1 => "[a-c]\\.\\.[a-c]",
    ];
    let names = prop_oneof![
        8 => prop::collection::vec(component, 1..4).prop_map(|parts| parts.join("/")),
        1 => "[a-c0._/-]{1,8}",
    ];
    let result = runner.run(&names, |text| {
        if name(&text).is_ok() {
            taken.set(taken.get() + 1);
            prop_assert!(git_takes(&text), "{text} is taken here, not by git");
        }
        Ok(())
    });
    if let Err(error) = result {
        panic!("{error}");
    }
    let taken = taken.get();
    // About a quarter of the names drawn are names: 75 expected.
    assert!(taken >= 40, "only {taken} names were taken");
}

#[test]
fn a_source_is_named_as_a_workspace() {
    for good in ["git-main", "svn", "0", "a.b_c"] {
        assert_eq!(SourceName::new(good).unwrap().as_str(), good);
    }
    assert_eq!(SourceName::new(""), Err(InvalidSourceName::Empty));
    assert_eq!(
        SourceName::new("a".repeat(65)),
        Err(InvalidSourceName::TooLong { len: 65 })
    );
    assert!(SourceName::new("a".repeat(64)).is_ok());
    assert_eq!(SourceName::new("-a"), Err(InvalidSourceName::Start));
    assert_eq!(
        SourceName::new("git/main"),
        Err(InvalidSourceName::Byte { position: 3 })
    );
    assert_eq!(
        SourceName::new("Git"),
        Err(InvalidSourceName::Byte { position: 0 })
    );
    let svn = SourceName::new("svn").unwrap();
    assert_eq!(svn.to_string(), "svn");
    assert_eq!(format!("{svn:?}"), "SourceName(\"svn\")");
    assert_eq!(svn, "svn".parse().unwrap());
    assert_eq!(
        SourceName::new("-a").unwrap_err().to_string(),
        "a source's name starts with a letter or a digit"
    );
}

#[test]
fn ref_and_tag_are_kept_for_revisions_and_name_no_source() {
    // A revision names a commit of a source as `source#id`, and a ref or a tag alone as
    // `ref#name` and `tag#name`: a source of either name could not be named.
    for kept in ["ref", "tag"] {
        assert_eq!(SourceName::new(kept), Err(InvalidSourceName::Kept));
        assert!(kept.parse::<SourceName>().is_err());
    }
    for good in ["refs", "tags", "ref.x", "tag-1", "xref", "re", "ta"] {
        assert_eq!(SourceName::new(good).unwrap().as_str(), good);
    }
    assert_eq!(
        InvalidSourceName::Kept.to_string(),
        "`ref` and `tag` are kept for revisions, and name no source"
    );
    // The other rules come first.
    assert_eq!(
        SourceName::new("Ref"),
        Err(InvalidSourceName::Byte { position: 0 })
    );
}

#[test]
fn a_prefix_of_an_id_of_a_source_is_1_to_128_hex_digits() {
    for (text, shown, digits) in [
        ("a", "a", 1),
        ("AB", "ab", 2),
        ("0aF", "0af", 3),
        ("0123456789abcdef", "0123456789abcdef", 16),
    ] {
        let prefix: SourceIdPrefix = text.parse().unwrap();
        assert_eq!(prefix.to_string(), shown);
        assert_eq!(prefix.digits(), digits);
        assert_eq!(format!("{prefix:?}"), format!("SourceIdPrefix({shown})"));
    }
    let longest = "f".repeat(128);
    assert_eq!(longest.parse::<SourceIdPrefix>().unwrap().digits(), 128);
    assert_eq!(SourceIdPrefix::MAX_DIGITS, 2 * SourceId::MAX_LEN);
    assert_eq!(
        "".parse::<SourceIdPrefix>(),
        Err(InvalidSourceIdPrefix::Empty)
    );
    assert_eq!(
        "f".repeat(129).parse::<SourceIdPrefix>(),
        Err(InvalidSourceIdPrefix::TooLong { len: 129 })
    );
    assert_eq!(
        "abg".parse::<SourceIdPrefix>(),
        Err(InvalidSourceIdPrefix::Digit { position: 2 })
    );
    // Positions count bytes: `é` is two.
    assert_eq!(
        "aé".parse::<SourceIdPrefix>(),
        Err(InvalidSourceIdPrefix::Digit { position: 1 })
    );
    assert_eq!(
        InvalidSourceIdPrefix::Digit { position: 2 }.to_string(),
        "byte 2 of a prefix of an id of a source is not a hex digit"
    );
    assert_eq!(
        InvalidSourceIdPrefix::Empty.to_string(),
        "a prefix of an id of a source has at least one hex digit"
    );
    assert_eq!(
        InvalidSourceIdPrefix::TooLong { len: 129 }.to_string(),
        "a prefix of an id of a source of 129 digits, more than 128"
    );
}

#[test]
fn a_prefix_matches_the_ids_whose_text_starts_with_it() {
    let id = SourceId::new(vec![0xab, 0xcd, 0x01]).unwrap();
    for (text, matches) in [
        ("a", true),
        ("ab", true),
        ("abc", true),
        ("ABCD", true),
        ("abcd0", true),
        ("abcd01", true),
        ("abcd010", false),
        ("abcd02", false),
        ("b", false),
        ("abd", false),
    ] {
        let prefix: SourceIdPrefix = text.parse().unwrap();
        assert_eq!(prefix.matches(&id), matches, "{text}");
    }
}

proptest! {
    #[test]
    fn a_prefix_matches_exactly_the_ids_whose_text_starts_with_it(
        bytes in prop::collection::vec(any::<u8>(), 1..8),
        text in "[0-9a-f]{1,12}",
    ) {
        let id = SourceId::new(bytes).unwrap();
        let prefix: SourceIdPrefix = text.parse().unwrap();
        prop_assert_eq!(prefix.matches(&id), id.to_string().starts_with(&text));
        // Each start of an id's text is a prefix that matches it.
        let whole = id.to_string();
        for digits in 1..=whole.len() {
            let start: SourceIdPrefix = whole[..digits].parse().unwrap();
            prop_assert!(start.matches(&id));
        }
    }
}

#[test]
fn an_id_of_a_source_is_1_to_64_bytes() {
    assert_eq!(SourceId::new(Vec::new()), Err(InvalidSourceId::Empty));
    assert_eq!(
        SourceId::new(vec![0; 65]),
        Err(InvalidSourceId::TooLong { len: 65 })
    );
    assert_eq!(SourceId::MAX_LEN, 64);
    for len in [1, 20, 32, 64] {
        let id = SourceId::new(vec![0xab; len]).unwrap();
        assert_eq!(id.as_bytes(), vec![0xab; len]);
    }
    // Any bytes, shown in hexadecimal: a git commit id is 20.
    let id = SourceId::new(vec![0x00, 0x2f, 0xff]).unwrap();
    assert_eq!(id.to_string(), "002fff");
    assert_eq!(format!("{id:?}"), "SourceId(002fff)");
    assert_eq!(
        InvalidSourceId::TooLong { len: 65 }.to_string(),
        "an id of a source of 65 bytes, more than 64"
    );
}
