//! Specification of `urd_git::commit` and `urd_git::tag`: commits and tags read from their
//! bytes, given back the same, and what they say.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::borrow::Cow;

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{TestCaseError, TestRunner};
use urd_git::commit::Commit;
use urd_git::headed::{Header, Irregularity, ParseError};
use urd_git::oid::{Kind, Oid, ParseOidError, oid};
use urd_git::person::{Person, PersonError};
use urd_git::tag::Tag;

const TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const P: [&str; 8] = [
    "1f3a0e4b8d2c6a9f5e7b3d1c0a2b4c6d8e0f1a2b",
    "77c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8",
    "0000000000000000000000000000000000000003",
    "0000000000000000000000000000000000000004",
    "0000000000000000000000000000000000000005",
    "0000000000000000000000000000000000000006",
    "0000000000000000000000000000000000000007",
    "0000000000000000000000000000000000000008",
];
const AUTHOR: &str = "A U Thor <author@example.com> 1700000000 +0100";
const COMMITTER: &str = "C O Mitter <committer@example.com> 1700000100 -0500";
const TAGGER: &str = "T A Gger <t@example.com> 1700000050 +0000";

fn id(hex: &str) -> Oid {
    hex.parse().unwrap()
}

/// The headers of a commit: the tree, `parents` of the eight, the author and the committer.
fn head(parents: usize) -> Vec<u8> {
    let mut bytes = format!("tree {TREE}\n").into_bytes();
    for parent in &P[..parents] {
        bytes.extend(format!("parent {parent}\n").bytes());
    }
    bytes.extend(format!("author {AUTHOR}\ncommitter {COMMITTER}\n").bytes());
    bytes
}

/// Reads a commit, checks it is written back the same with the id git gives, and that it
/// is regular and made again the same from its parts.
fn regular_commit<'a>(bytes: &'a [u8], git_id: &str) -> Commit<'a> {
    let commit = Commit::parse(bytes).unwrap();
    assert_eq!(commit.to_bytes(), bytes, "{}", bytes.escape_ascii());
    assert_eq!(commit.oid(), Ok(id(git_id)));
    assert_eq!(oid(Kind::Commit, bytes), Ok(id(git_id)));
    assert_eq!(commit.irregularities(), []);
    assert!(commit.is_regular());
    let made = Commit::new(
        commit.tree().unwrap(),
        commit.parents(),
        &commit.author().unwrap(),
        &commit.committer().unwrap(),
        commit.rest().to_vec(),
        commit.message().map(Cow::Borrowed),
    );
    assert_eq!(made.to_bytes(), bytes);
    assert_eq!(made, commit);
    commit
}

fn check_people(commit: &Commit<'_>) {
    let author = commit.author().unwrap();
    assert_eq!(author.name(), b"A U Thor");
    assert_eq!(author.email(), b"author@example.com");
    assert_eq!(author.seconds(), 1_700_000_000);
    assert_eq!(author.minutes_east(), 60);
    let committer = commit.committer().unwrap();
    assert_eq!(committer.as_bytes(), COMMITTER.as_bytes());
    assert_eq!(committer.minutes_east(), -300);
}

fn names<'h>(headers: &'h [Header<'_>]) -> Vec<&'h [u8]> {
    headers.iter().map(Header::name).collect()
}

// Each id below was computed once with `git hash-object --literally -t <kind> --no-filters`
// from the same bytes, git 2.56.

#[test]
fn a_first_commit_has_no_parent() {
    let bytes = [head(0), b"\nFirst commit\n".to_vec()].concat();
    let commit = regular_commit(&bytes, "6b1b6ece9659d0f9bda2af6f76142789ce6bcf34");
    assert_eq!(commit.tree(), Some(id(TREE)));
    assert_eq!(commit.parents(), []);
    check_people(&commit);
    assert_eq!(commit.encoding(), None);
    assert_eq!(commit.rest().len(), 0);
    assert_eq!(commit.message(), Some(&b"First commit\n"[..]));
}

#[test]
fn merges_of_two_and_of_eight() {
    let bytes = [head(2), b"\nMerge branch 'topic'\n".to_vec()].concat();
    let commit = regular_commit(&bytes, "3a226e491446212b6929a287cf13ac43b9fd9287");
    assert_eq!(commit.parents(), [id(P[0]), id(P[1])]);
    check_people(&commit);

    let bytes = [head(8), b"\nOctopus\n".to_vec()].concat();
    let commit = regular_commit(&bytes, "58625294580b3cac40670792db80101266b7b17d");
    assert_eq!(commit.parents(), P.map(id));
    check_people(&commit);
}

#[test]
fn a_signed_commit() {
    let signature = b"gpgsig -----BEGIN PGP SIGNATURE-----\n \n iQEzBAABCAAdFiEEabcd\n =wxyz\n -----END PGP SIGNATURE-----\n";
    let bytes = [head(1), signature.to_vec(), b"\nSigned\n".to_vec()].concat();
    let commit = regular_commit(&bytes, "536afbdc7c8bf0662c708e504d1c3c75d0c463ae");
    assert_eq!(names(commit.rest()), [b"gpgsig"]);
    // The signed bytes are the commit without its signature, and the signature has its
    // empty line, the line ` ` alone.
    assert_eq!(
        &*commit.rest()[0].value(),
        b"-----BEGIN PGP SIGNATURE-----\n\niQEzBAABCAAdFiEEabcd\n=wxyz\n-----END PGP SIGNATURE-----"
    );
    assert_eq!(commit.message(), Some(&b"Signed\n"[..]));
}

#[test]
fn a_merge_of_a_signed_tag_holds_the_tag() {
    let mergetag = format!(
        "mergetag object {}\n type commit\n tag v1.0\n tagger {TAGGER}\n \n Release 1.0\n",
        P[1]
    );
    let bytes = [
        head(2),
        mergetag.into_bytes(),
        b"\nMerge tag 'v1.0'\n".to_vec(),
    ]
    .concat();
    let commit = regular_commit(&bytes, "8da732823f66075eecbaeedf7f61cb03da196338");
    assert_eq!(names(commit.rest()), [b"mergetag"]);
    // The value is the tag, but for the newline that ends it.
    let tag_bytes = [&commit.rest()[0].value()[..], b"\n"].concat();
    let tag = Tag::parse(&tag_bytes).unwrap();
    assert!(tag.is_regular());
    assert_eq!(tag.object(), Some(id(P[1])));
    assert_eq!(tag.name().as_deref(), Some(&b"v1.0"[..]));
    assert_eq!(tag.message(), Some(&b"Release 1.0\n"[..]));
}

#[test]
fn an_encoding() {
    let bytes = [head(0), b"encoding ISO-8859-1\n\nCaf\xe9\n".to_vec()].concat();
    let commit = regular_commit(&bytes, "0a3288103fc55f023c75daabe9cee3058f2824d5");
    assert_eq!(commit.encoding().as_deref(), Some(&b"ISO-8859-1"[..]));
    assert_eq!(names(commit.rest()), [b"encoding"]);
    assert_eq!(commit.message(), Some(&b"Caf\xe9\n"[..]));
}

/// What follows the headers of a commit, the message read from it, and the id git gives
/// the commit (empty if it was not asked).
type Ending<'a> = (&'a [u8], Option<&'a [u8]>, &'a str);

#[test]
fn messages_of_every_shape() {
    let cases: [Ending<'_>; 7] = [
        (b"\n", Some(b""), "302aa404323414000e6650c60738eb005d89080b"),
        (
            b"\nNo newline at the end",
            Some(b"No newline at the end"),
            "cb57b5da816ee2983ad5f9bf84a221e70cd2e85c",
        ),
        (
            b"\nLine one\r\nLine two\r\n",
            Some(b"Line one\r\nLine two\r\n"),
            "14f67a5ed5a8f8ea550e698c61e39b27620a7255",
        ),
        (
            b"\n\xff\xfe bytes\n",
            Some(b"\xff\xfe bytes\n"),
            "d82510dee40eb7b3e1c899777f5dfe4f80e58660",
        ),
        (
            b"\na NUL \0 inside\n",
            Some(b"a NUL \0 inside\n"),
            "a64bbd0dc1779fc9f4aa05e090acac3bb2a21707",
        ),
        // No empty line after the headers: git takes it, and there is no message at all.
        (b"", None, "7edc070979d631f000e7434439f34878a9e43530"),
        (b"\n\n\n", Some(b"\n\n"), ""),
    ];
    for (end, message, git_id) in cases {
        let bytes = [head(0), end.to_vec()].concat();
        let commit = if git_id.is_empty() {
            Commit::parse(&bytes).unwrap()
        } else {
            regular_commit(&bytes, git_id)
        };
        assert_eq!(commit.to_bytes(), bytes);
        assert_eq!(commit.message(), message, "{}", end.escape_ascii());
        check_people(&commit);
    }
}

/// Reads an irregular commit, and checks it is written back the same.
fn irregular(bytes: &[u8]) -> Commit<'_> {
    let commit = Commit::parse(bytes).unwrap();
    assert_eq!(commit.to_bytes(), bytes, "{}", bytes.escape_ascii());
    assert!(!commit.is_regular());
    commit
}

#[test]
fn irregular_commits_are_read_and_say_why() {
    let tree = format!("tree {TREE}\n");
    let parent = format!("parent {}\n", P[0]);
    let author = format!("author {AUTHOR}\n");
    let committer = format!("committer {COMMITTER}\n");
    let missing = |index, expected| Irregularity::Missing { index, expected };
    let stray = |index| Irregularity::Stray { index };
    let cases: Vec<(Vec<&str>, Vec<Irregularity>)> = vec![
        // No tree: the block stops at once, and its other headers are strays.
        (
            vec![&parent, &author, &committer],
            vec![missing(0, "tree"), stray(0), stray(1), stray(2)],
        ),
        (
            vec![&author, &committer, &tree],
            vec![missing(0, "tree"), stray(0), stray(1), stray(2)],
        ),
        // A second author.
        (
            vec![&tree, &author, &author, &committer],
            vec![missing(2, "committer"), stray(2), stray(3)],
        ),
        (vec![&tree, &author, &committer, &author], vec![stray(3)]),
        // The committer before the author.
        (
            vec![&tree, &committer, &author],
            vec![missing(1, "author"), stray(1), stray(2)],
        ),
        // A parent after the author, which git does not read as a parent.
        (
            vec![&tree, &author, &parent, &committer],
            vec![missing(2, "committer"), stray(2), stray(3)],
        ),
        (vec![&tree, &author, &committer, &parent], vec![stray(3)]),
        // No committer, no author.
        (vec![&tree, &author], vec![missing(2, "committer")]),
        (vec![&tree], vec![missing(1, "author")]),
        (vec![], vec![missing(0, "tree")]),
        // A second tree, and a second encoding.
        (vec![&tree, &author, &committer, &tree], vec![stray(3)]),
        (
            vec![
                &tree,
                &author,
                &committer,
                "encoding a\n",
                "gpgsig x\n",
                "encoding b\n",
            ],
            vec![Irregularity::Repeated { index: 5 }],
        ),
        // An unknown header inside the block.
        (
            vec![&tree, "x y\n", &author, &committer],
            vec![missing(1, "author"), stray(2), stray(3)],
        ),
    ];
    for (headers, expected) in cases {
        let bytes = [headers.concat().as_bytes(), b"\nmessage\n"].concat();
        let commit = irregular(&bytes);
        assert_eq!(
            commit.irregularities(),
            expected,
            "{}",
            bytes.escape_ascii()
        );
    }
}

#[test]
fn an_irregular_commit_gives_what_its_block_holds() {
    let bytes = format!(
        "tree {TREE}\nparent {}\nauthor {AUTHOR}\ngpgsig x\ncommitter {COMMITTER}\n\nm\n",
        P[0]
    );
    let commit = irregular(bytes.as_bytes());
    assert_eq!(commit.tree(), Some(id(TREE)));
    assert_eq!(commit.parents(), [id(P[0])]);
    assert_eq!(commit.author().unwrap().as_bytes(), AUTHOR.as_bytes());
    // The committer is out of its place: it is not read.
    assert!(commit.committer().is_none());
    assert_eq!(names(commit.rest()), [&b"gpgsig"[..], b"committer"]);
}

#[test]
fn people_that_are_not_lines_of_a_person() {
    let bytes =
        format!("tree {TREE}\nauthor A U Thor <a@x>\ncommitter C <c@x> 1 +0000 extra\n\nm\n");
    let commit = irregular(bytes.as_bytes());
    assert_eq!(
        commit.irregularities(),
        [
            Irregularity::Person {
                index: 1,
                error: PersonError::Seconds { at: 14 },
            },
            Irregularity::Person {
                index: 2,
                error: PersonError::Zone { at: 15 },
            },
        ]
    );
    assert!(commit.author().is_none());
    assert!(commit.committer().is_none());
    // A person of several lines is not a person either.
    let bytes = format!("tree {TREE}\nauthor {AUTHOR}\n more\ncommitter {COMMITTER}\n\nm\n");
    let commit = irregular(bytes.as_bytes());
    assert_eq!(
        commit.irregularities(),
        [Irregularity::Person {
            index: 1,
            error: PersonError::Zone { at: 46 },
        }]
    );
}

#[test]
fn ids_in_upper_case_are_read_and_irregular() {
    let upper = TREE.to_ascii_uppercase();
    let bytes = format!(
        "tree {upper}\nparent {}\nparent {}\nauthor {AUTHOR}\ncommitter {COMMITTER}\n\nm\n",
        P[0],
        P[1].to_ascii_uppercase()
    );
    let commit = irregular(bytes.as_bytes());
    assert_eq!(commit.tree(), Some(id(TREE)));
    assert_eq!(commit.parents(), [id(P[0]), id(P[1])]);
    assert_eq!(
        commit.irregularities(),
        [
            Irregularity::UpperCaseId { index: 0 },
            Irregularity::UpperCaseId { index: 2 },
        ]
    );
}

#[test]
fn refusals_say_why_and_where() {
    let people = format!("author {AUTHOR}\ncommitter {COMMITTER}\n");
    let cases: Vec<(Vec<u8>, ParseError)> = vec![
        // A line of headers with no space.
        (
            format!("tree {TREE}\nparent\n{people}\n").into_bytes(),
            ParseError::NoSpace { at: 46 },
        ),
        // A line that continues a header, first.
        (
            format!(" tree {TREE}\n{people}\n").into_bytes(),
            ParseError::Continuation { at: 0 },
        ),
        // Ids that are not forty hex digits, where the block holds one.
        (
            format!("tree {}\n{people}\n", &TREE[..39]).into_bytes(),
            ParseError::Id {
                at: 5,
                error: ParseOidError::WrongLength(39),
            },
        ),
        (
            format!("tree {TREE}0\n{people}\n").into_bytes(),
            ParseError::Id {
                at: 5,
                error: ParseOidError::WrongLength(41),
            },
        ),
        (
            format!(
                "tree {TREE}\nparent {}\nparent x{}\n{people}\n",
                P[0],
                &P[1][1..]
            )
            .into_bytes(),
            ParseError::Id {
                at: 101,
                error: ParseOidError::InvalidChar { position: 0 },
            },
        ),
        (
            format!("tree {TREE}\r\n{people}\n").into_bytes(),
            ParseError::Id {
                at: 5,
                error: ParseOidError::WrongLength(41),
            },
        ),
        // An id of several lines is not an id.
        (
            format!("tree {TREE}\n x\n{people}\n").into_bytes(),
            ParseError::Id {
                at: 5,
                error: ParseOidError::WrongLength(43),
            },
        ),
        // The bytes end inside a line of headers.
        (
            format!("tree {TREE}\n{people}gpgsig x").into_bytes(),
            ParseError::Unterminated { at: 162 },
        ),
    ];
    for (bytes, error) in cases {
        assert_eq!(
            Commit::parse(&bytes).map(|c| c.to_bytes()),
            Err(error),
            "{}",
            bytes.escape_ascii()
        );
    }
    // Where the block holds no id, a value is not read as one.
    let bytes = format!("{people}tree not-an-id\n\nm\n");
    assert_eq!(
        irregular(bytes.as_bytes()).irregularities()[0],
        Irregularity::Missing {
            index: 0,
            expected: "tree"
        }
    );
}

#[test]
fn a_commit_made_from_parts() {
    let author = Person::new(b"A U Thor", b"author@example.com", 1_700_000_000, 60).unwrap();
    let committer = Person::parse(COMMITTER.as_bytes()).unwrap();
    let rest = vec![
        Header::new(&b"encoding"[..], b"ISO-8859-1").unwrap(),
        Header::new(&b"gpgsig"[..], b"line one\n\nline three").unwrap(),
    ];
    let commit = Commit::new(
        id(TREE),
        &[id(P[0]), id(P[1])],
        &author,
        &committer,
        rest,
        Some(Cow::Borrowed(b"message\n")),
    );
    let expected = format!(
        "tree {TREE}\nparent {}\nparent {}\nauthor {AUTHOR}\ncommitter {COMMITTER}\n\
         encoding ISO-8859-1\ngpgsig line one\n \n line three\n\nmessage\n",
        P[0], P[1]
    );
    assert_eq!(commit.to_bytes(), expected.as_bytes());
    assert!(commit.is_regular());
    assert_eq!(Commit::parse(expected.as_bytes()).unwrap(), commit);
    assert_eq!(commit.encoding().as_deref(), Some(&b"ISO-8859-1"[..]));

    // A header of the block in the rest makes it irregular, as it would read.
    let commit = Commit::new(
        id(TREE),
        &[],
        &author,
        &committer,
        vec![Header::new(&b"parent"[..], P[0].as_bytes()).unwrap()],
        None,
    );
    assert_eq!(commit.irregularities(), [Irregularity::Stray { index: 3 }]);
    assert_eq!(Commit::parse(&commit.to_bytes()).unwrap(), commit);

    // Owned, it outlives the bytes it was read from.
    let bytes = expected.into_bytes();
    let owned = Commit::parse(&bytes).unwrap().into_owned();
    drop(bytes);
    assert_eq!(owned.parents().len(), 2);
}

/// Reads a tag, checks it is written back the same with the id git gives, and that it is
/// regular and made again the same from its parts.
fn regular_tag<'a>(bytes: &'a [u8], git_id: &str) -> Tag<'a> {
    let tag = Tag::parse(bytes).unwrap();
    assert_eq!(tag.to_bytes(), bytes, "{}", bytes.escape_ascii());
    assert_eq!(tag.oid(), Ok(id(git_id)));
    assert_eq!(tag.irregularities(), []);
    let made = Tag::new(
        tag.object().unwrap(),
        tag.kind().unwrap(),
        &tag.name().unwrap(),
        tag.tagger().as_ref(),
        tag.rest().to_vec(),
        tag.message().map(Cow::Borrowed),
    );
    assert_eq!(made.to_bytes(), bytes);
    assert_eq!(made, tag);
    tag
}

#[test]
fn tags_of_every_shape() {
    let tagger = format!("tagger {TAGGER}\n");
    let bytes = format!(
        "object {}\ntype commit\ntag v1.0\n{tagger}\nRelease 1.0\n",
        P[0]
    );
    let tag = regular_tag(bytes.as_bytes(), "1b493b6e75caa257fdd940b85f3f431310f47ea4");
    assert_eq!(tag.object(), Some(id(P[0])));
    assert_eq!(tag.kind(), Some(Kind::Commit));
    assert_eq!(tag.name().as_deref(), Some(&b"v1.0"[..]));
    let person = tag.tagger().unwrap();
    assert_eq!(person.name(), b"T A Gger");
    assert_eq!(person.seconds(), 1_700_000_050);
    assert_eq!(tag.message(), Some(&b"Release 1.0\n"[..]));

    // An old tag has no tagger.
    let bytes = format!(
        "object {}\ntype commit\ntag v0.1\n\nOld tag, no tagger\n",
        P[0]
    );
    let tag = regular_tag(bytes.as_bytes(), "624f93ff7588e9cf9edd96d4728319135ca9f784");
    assert!(tag.tagger().is_none());

    // A signed tag holds its signature in its message.
    let bytes = format!(
        "object {}\ntype commit\ntag v1.1\n{tagger}\nRelease 1.1\n-----BEGIN PGP SIGNATURE-----\n\n\
         iQEzBAABCAAdFiEEabcd\n=wxyz\n-----END PGP SIGNATURE-----\n",
        P[0]
    );
    let tag = regular_tag(bytes.as_bytes(), "710a3c3b0e51bee1cd5d4dd11c67ea4ab81b9a10");
    assert!(
        tag.message()
            .unwrap()
            .ends_with(b"-----END PGP SIGNATURE-----\n")
    );

    let bytes = format!("object {TREE}\ntype tree\ntag a-tree\n{tagger}\nA tree\n");
    let tag = regular_tag(bytes.as_bytes(), "bc9df98c4321a80cc141a3d9f635109c87e21aad");
    assert_eq!(tag.kind(), Some(Kind::Tree));

    let bytes = format!(
        "object {}\ntype tag\ntag again\n{tagger}\nA tag of a tag\n",
        P[1]
    );
    let tag = regular_tag(bytes.as_bytes(), "8dc0a1947df7feee142a396f7cab597fe16dc0da");
    assert_eq!(tag.kind(), Some(Kind::Tag));

    // No message at all.
    let bytes = format!("object {}\ntype commit\ntag bare\n{tagger}", P[0]);
    let tag = regular_tag(bytes.as_bytes(), "1b9a8540baae56f4fe9f10cbfc91aa31cadf7db2");
    assert_eq!(tag.message(), None);
}

#[test]
fn irregular_tags_are_read_and_say_why() {
    let object = format!("object {}\n", P[0]);
    let tagger = format!("tagger {TAGGER}\n");
    let missing = |index, expected| Irregularity::Missing { index, expected };
    let stray = |index| Irregularity::Stray { index };
    let cases: Vec<(Vec<&str>, Vec<Irregularity>)> = vec![
        (
            vec!["type commit\n", &object, "tag v\n"],
            vec![missing(0, "object"), stray(0), stray(1), stray(2)],
        ),
        (
            vec![&object, "tag v\n", "type commit\n"],
            vec![missing(1, "type"), stray(1), stray(2)],
        ),
        (vec![&object, "type commit\n"], vec![missing(2, "tag")]),
        (
            vec![&object, "type commit\n", "tag v\n", "x y\n", &tagger],
            vec![stray(4)],
        ),
        (
            vec![&object, "type commit\n", "tag v\n", &tagger, &tagger],
            vec![stray(4)],
        ),
        (
            vec![&object, "type commit\n", "tag v\n", "tagger nobody\n"],
            vec![Irregularity::Person {
                index: 3,
                error: PersonError::Email { at: 6 },
            }],
        ),
    ];
    for (headers, expected) in cases {
        let bytes = [headers.concat().as_bytes(), b"\nmessage\n"].concat();
        let tag = Tag::parse(&bytes).unwrap();
        assert_eq!(tag.to_bytes(), bytes);
        assert_eq!(tag.irregularities(), expected, "{}", bytes.escape_ascii());
    }

    let bytes = format!(
        "object {}\ntype commit\ntag v\n\nm\n",
        P[0].to_ascii_uppercase()
    );
    let tag = Tag::parse(bytes.as_bytes()).unwrap();
    assert_eq!(
        tag.irregularities(),
        [Irregularity::UpperCaseId { index: 0 }]
    );
    assert_eq!(tag.object(), Some(id(P[0])));
}

#[test]
fn tag_refusals_say_why_and_where() {
    let cases: Vec<(String, ParseError)> = vec![
        // A type that is no kind.
        (
            format!("object {}\ntype commits\ntag v\n\nm\n", P[0]),
            ParseError::Kind { at: 53 },
        ),
        (
            format!("object {}\ntype Commit\ntag v\n\nm\n", P[0]),
            ParseError::Kind { at: 53 },
        ),
        (
            format!("object {}\ntype \ntag v\n\nm\n", P[0]),
            ParseError::Kind { at: 53 },
        ),
        // An object that is not an id.
        (
            format!("object {}\ntype commit\ntag v\n\nm\n", &P[0][..20]),
            ParseError::Id {
                at: 7,
                error: ParseOidError::WrongLength(20),
            },
        ),
        (
            "object\ntype commit\ntag v\n\nm\n".to_owned(),
            ParseError::NoSpace { at: 0 },
        ),
    ];
    for (bytes, error) in cases {
        assert_eq!(
            Tag::parse(bytes.as_bytes()).map(|t| t.to_bytes()),
            Err(error),
            "{}",
            bytes.escape_default()
        );
    }
    // Out of the block, a type is not read as a kind.
    let bytes = format!("object {}\ntag v\ntype nothing\n\nm\n", P[0]);
    assert!(Tag::parse(bytes.as_bytes()).is_ok());
}

#[test]
fn a_tag_made_from_parts() {
    let tagger = Person::parse(TAGGER.as_bytes()).unwrap();
    let tag = Tag::new(
        id(P[0]),
        Kind::Commit,
        b"v2.0",
        Some(&tagger),
        vec![],
        Some(Cow::Borrowed(b"Release 2.0\n")),
    );
    let expected = format!(
        "object {}\ntype commit\ntag v2.0\ntagger {TAGGER}\n\nRelease 2.0\n",
        P[0]
    );
    assert_eq!(tag.to_bytes(), expected.as_bytes());
    assert!(tag.is_regular());
    assert_eq!(Tag::parse(expected.as_bytes()).unwrap(), tag);
    let old = Tag::new(id(P[0]), Kind::Blob, b"b", None, vec![], None);
    assert_eq!(
        old.to_bytes(),
        format!("object {}\ntype blob\ntag b\n", P[0]).as_bytes()
    );
    assert_eq!(Tag::parse(&old.to_bytes()).unwrap(), old);

    // Made with no tagger, but with one first in the rest: that one is the tagger, as it
    // is when the tag is read.
    let rest = vec![Header::new(&b"tagger"[..], TAGGER.as_bytes()).unwrap()];
    let tag = Tag::new(id(P[0]), Kind::Commit, b"v", None, rest, None);
    assert!(tag.is_regular());
    assert_eq!(tag.tagger(), Some(tagger));
    assert_eq!(tag.rest(), []);
    assert_eq!(Tag::parse(&tag.to_bytes()).unwrap(), tag);
}

/// The headers of a commit or a tag, then a message or none. Half the time, the four
/// headers of `block` in order, the second said a number of times drawn from `second`, the
/// last left out at times if `last_optional`, then headers of other names; else lines of
/// headers in any order, rich in the names of the block.
fn headed_bytes(
    block: [String; 4],
    second: std::ops::Range<usize>,
    last_optional: bool,
    any_order: Vec<String>,
) -> impl Strategy<Value = Vec<u8>> {
    let after = vec(
        prop::sample::select(vec![
            "encoding ISO-8859-1\n",
            "gpgsig a\n \n b\n",
            "mergetag object x\n type commit\n",
            "x-unknown \n",
        ]),
        0..3,
    );
    let in_order = (second, any::<bool>(), after).prop_map(move |(times, last, after)| {
        let mut lines = vec![block[0].clone()];
        lines.extend(std::iter::repeat_n(block[1].clone(), times));
        lines.push(block[2].clone());
        if last || !last_optional {
            lines.push(block[3].clone());
        }
        lines.extend(after.into_iter().map(str::to_owned));
        lines
    });
    let lines = prop_oneof![in_order, vec(prop::sample::select(any_order), 0..8)];
    let message = proptest::option::of(vec(any::<u8>(), 0..20));
    (lines, message).prop_map(|(lines, message)| {
        let mut bytes = lines.concat().into_bytes();
        if let Some(message) = message {
            bytes.push(b'\n');
            bytes.extend(message);
        }
        bytes
    })
}

fn commit_bytes() -> impl Strategy<Value = Vec<u8>> {
    let block = [
        format!("tree {TREE}\n"),
        format!("parent {}\n", P[0]),
        format!("author {AUTHOR}\n"),
        format!("committer {COMMITTER}\n"),
    ];
    let mut any_order = block.to_vec();
    any_order.extend([
        "encoding UTF-8\n".to_owned(),
        "author A <a> 1\n".to_owned(),
        format!("tree {}\n", TREE.to_ascii_uppercase()),
        "gpgsig a\n b\n".to_owned(),
    ]);
    headed_bytes(block, 0..4, false, any_order)
}

fn tag_bytes() -> impl Strategy<Value = Vec<u8>> {
    let block = [
        format!("object {}\n", P[1]),
        "type commit\n".to_owned(),
        "tag v1.0\n".to_owned(),
        format!("tagger {TAGGER}\n"),
    ];
    let mut any_order = block.to_vec();
    any_order.extend([
        "tagger nobody\n".to_owned(),
        "type tree\n".to_owned(),
        "x y\n".to_owned(),
    ]);
    headed_bytes(block, 1..2, true, any_order)
}

/// Checks a commit read from `bytes` against the law, and gives whether it is regular.
fn law_of_commits(bytes: &[u8]) -> Result<bool, TestCaseError> {
    let commit = Commit::parse(bytes).unwrap();
    prop_assert_eq!(commit.to_bytes(), bytes);
    for irregularity in commit.irregularities() {
        prop_assert!(irregularity.index() <= commit.headers().len());
    }
    if commit.is_regular() {
        let made = Commit::new(
            commit.tree().unwrap(),
            commit.parents(),
            &commit.author().unwrap(),
            &commit.committer().unwrap(),
            commit.rest().to_vec(),
            commit.message().map(Cow::Borrowed),
        );
        prop_assert_eq!(&made, &commit);
    }
    Ok(commit.is_regular())
}

/// Checks a tag read from `bytes` against the law, and gives whether it is regular.
fn law_of_tags(bytes: &[u8]) -> Result<bool, TestCaseError> {
    let tag = Tag::parse(bytes).unwrap();
    prop_assert_eq!(tag.to_bytes(), bytes);
    for irregularity in tag.irregularities() {
        prop_assert!(irregularity.index() <= tag.headers().len());
    }
    if tag.is_regular() {
        let made = Tag::new(
            tag.object().unwrap(),
            tag.kind().unwrap(),
            &tag.name().unwrap(),
            tag.tagger().as_ref(),
            tag.rest().to_vec(),
            tag.message().map(Cow::Borrowed),
        );
        prop_assert_eq!(&made, &tag);
    }
    Ok(tag.is_regular())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Commits of headers in git's order or in any order are read and written back the
    /// same; the regular ones are made again the same from their parts.
    #[test]
    fn commits_read_then_written_are_the_input(bytes in commit_bytes()) {
        law_of_commits(&bytes)?;
    }

    #[test]
    fn tags_read_then_written_are_the_input(bytes in tag_bytes()) {
        law_of_tags(&bytes)?;
    }

    /// Bytes rich in the bytes of the format: read, or refused, never anything else.
    #[test]
    fn arbitrary_bytes_never_panic(bytes in vec(
        prop_oneof![
            3 => prop::sample::select(b"tree parent author committer object type tag \n<>01".to_vec()),
            1 => any::<u8>(),
        ],
        0..200,
    )) {
        if let Ok(commit) = Commit::parse(&bytes) {
            prop_assert_eq!(commit.to_bytes(), &bytes[..]);
        }
        if let Ok(tag) = Tag::parse(&bytes) {
            prop_assert_eq!(tag.to_bytes(), &bytes[..]);
        }
    }
}

/// The generated commits and tags are regular often, and irregular often: both ways of the
/// law are tried.
#[test]
fn the_generated_objects_are_often_regular_and_often_not() {
    let mut runner = TestRunner::deterministic();
    for (name, strategy, law) in [
        (
            "commits",
            commit_bytes().boxed(),
            law_of_commits as fn(&[u8]) -> _,
        ),
        ("tags", tag_bytes().boxed(), law_of_tags),
    ] {
        let regular = (0..1000)
            .filter(|_| law(&strategy.new_tree(&mut runner).unwrap().current()).unwrap())
            .count();
        assert!(
            (300..=700).contains(&regular),
            "{name}: {regular} regular of 1000"
        );
    }
}
