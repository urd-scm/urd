//! Specification of `urd_git::headed`: lines of headers, an empty line and a message, read
//! from bytes and written back to the same bytes.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::borrow::Cow;

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use urd_git::headed::{Headed, Header, HeaderNameError, ParseError};

/// The names and the values (lines joined by `\n`) of the headers.
fn pairs(headed: &Headed<'_>) -> Vec<(Vec<u8>, Vec<u8>)> {
    headed
        .headers()
        .iter()
        .map(|h| (h.name().to_vec(), h.value().into_owned()))
        .collect()
}

fn pair(name: &[u8], value: &[u8]) -> (Vec<u8>, Vec<u8>) {
    (name.to_vec(), value.to_vec())
}

/// Parses `bytes`, and checks that writing gives them back.
fn parse(bytes: &[u8]) -> Headed<'_> {
    let headed = Headed::parse(bytes).unwrap();
    assert_eq!(
        headed.to_bytes(),
        bytes,
        "written back: {}",
        bytes.escape_ascii()
    );
    headed
}

#[test]
fn headers_then_an_empty_line_then_a_message() {
    let bytes = b"tree 9bdf\nparent 1f3a\nparent 77c0\nx-unknown  two  spaces \n\nthe message\n";
    let headed = parse(bytes);
    assert_eq!(
        pairs(&headed),
        [
            pair(b"tree", b"9bdf"),
            pair(b"parent", b"1f3a"),
            pair(b"parent", b"77c0"),
            // The value is what follows the first space, spaces and all.
            pair(b"x-unknown", b" two  spaces "),
        ]
    );
    assert_eq!(headed.message(), Some(&b"the message\n"[..]));
}

#[test]
fn a_value_of_several_lines_holds_its_lines_without_the_space_that_continues_them() {
    let bytes = b"tree 9bdf\n\
        gpgsig -----BEGIN PGP SIGNATURE-----\n \n iQEz\n  indented\n -----END PGP SIGNATURE-----\n\
        next value\n\
        \n";
    let headed = parse(bytes);
    let gpgsig = &headed.headers()[1];
    assert_eq!(gpgsig.name(), b"gpgsig");
    // The line ` ` alone is an empty line of the value.
    assert_eq!(
        gpgsig.lines().collect::<Vec<_>>(),
        [
            &b"-----BEGIN PGP SIGNATURE-----"[..],
            b"",
            b"iQEz",
            b" indented",
            b"-----END PGP SIGNATURE-----",
        ]
    );
    assert_eq!(
        &*gpgsig.value(),
        b"-----BEGIN PGP SIGNATURE-----\n\niQEz\n indented\n-----END PGP SIGNATURE-----"
    );
    // As written: the continuation spaces are part of the format.
    assert_eq!(
        gpgsig.text(),
        b"-----BEGIN PGP SIGNATURE-----\n \n iQEz\n  indented\n -----END PGP SIGNATURE-----"
    );
    assert_eq!(pairs(&headed)[2], pair(b"next", b"value"));
    assert_eq!(headed.message(), Some(&b""[..]));
}

#[test]
fn a_value_of_one_line_is_borrowed() {
    let bytes = b"name value\n\n";
    let headed = parse(bytes);
    assert!(matches!(
        headed.headers()[0].value(),
        Cow::Borrowed(b"value")
    ));
}

#[test]
fn messages_of_any_bytes() {
    let cases: [(&[u8], Option<&[u8]>); 9] = [
        // An empty message: the empty line, then nothing.
        (b"a b\n\n", Some(b"")),
        // No empty line: the headers end the object, and there is no message at all.
        (b"a b\n", None),
        (b"a b\nc d\n", None),
        (
            b"a b\n\nno newline at the end",
            Some(b"no newline at the end"),
        ),
        (
            b"a b\n\nwindows\r\nlines\r\n",
            Some(b"windows\r\nlines\r\n"),
        ),
        (
            b"a b\n\nnot utf-8 \xff\xfe\n",
            Some(b"not utf-8 \xff\xfe\n"),
        ),
        (b"a b\n\na NUL \0 inside\n", Some(b"a NUL \0 inside\n")),
        // Lines that look like headers, after the empty line, are the message.
        (b"a b\n\nc d\n e\n\n\n", Some(b"c d\n e\n\n\n")),
        (b"a b\n\n\n", Some(b"\n")),
    ];
    for (bytes, message) in cases {
        let headed = parse(bytes);
        assert_eq!(headed.message(), message, "{}", bytes.escape_ascii());
        assert_eq!(pairs(&headed)[0], pair(b"a", b"b"));
    }
}

#[test]
fn no_headers_at_all() {
    assert_eq!(parse(b"").headers().len(), 0);
    assert_eq!(parse(b"").message(), None);
    let only_a_message = parse(b"\nmessage");
    assert_eq!(only_a_message.headers().len(), 0);
    assert_eq!(only_a_message.message(), Some(&b"message"[..]));
}

#[test]
fn names_and_values_are_bytes() {
    let bytes = b"\xff\x00name \x00\xfe\r\n\n";
    let headed = parse(bytes);
    assert_eq!(pairs(&headed), [pair(b"\xff\x00name", b"\x00\xfe\r")]);
    // An empty value: the space, then the end of the line.
    assert_eq!(pairs(&parse(b"name \n")), [pair(b"name", b"")]);
    assert_eq!(pairs(&parse(b"name \n \n")), [pair(b"name", b"\n")]);
}

#[test]
fn refusals_say_why_and_where() {
    let cases: [(&[u8], ParseError); 10] = [
        // A line of headers with no space.
        (b"tree\n\n", ParseError::NoSpace { at: 0 }),
        (b"a b\nparent\n", ParseError::NoSpace { at: 4 }),
        (b"a b\n c\nd\n\n", ParseError::NoSpace { at: 7 }),
        // Only a newline ends the headers: a carriage return before it is a line of headers.
        (b"a b\n\r\nmessage\r\n", ParseError::NoSpace { at: 4 }),
        // A line that continues a header, before any header.
        (b" a b\n", ParseError::Continuation { at: 0 }),
        (b" \n", ParseError::Continuation { at: 0 }),
        // The bytes end inside a line of headers.
        (b"a b", ParseError::Unterminated { at: 0 }),
        (b"a b\nc", ParseError::Unterminated { at: 4 }),
        (b"a b\n c", ParseError::Unterminated { at: 4 }),
        (b"a", ParseError::Unterminated { at: 0 }),
    ];
    for (bytes, error) in cases {
        assert_eq!(
            Headed::parse(bytes).map(|h| h.to_bytes()),
            Err(error),
            "{}",
            bytes.escape_ascii()
        );
    }
}

#[test]
fn headers_made_from_values() {
    let signature = Header::new(&b"gpgsig"[..], b"first\n\n last\n").unwrap();
    assert_eq!(signature.text(), b"first\n \n  last\n ");
    assert_eq!(&*signature.value(), b"first\n\n last\n");
    let object = Headed::new(
        vec![
            Header::new(&b"tree"[..], b"9bdf").unwrap(),
            signature,
            Header::new(b"x".to_vec(), b"").unwrap(),
        ],
        Some(Cow::Borrowed(&b"message"[..])),
    );
    let bytes = object.to_bytes();
    assert_eq!(
        bytes,
        b"tree 9bdf\ngpgsig first\n \n  last\n \nx \n\nmessage"
    );
    assert_eq!(Headed::parse(&bytes).unwrap(), object);
    let mut written = b"before".to_vec();
    object.write(&mut written);
    assert_eq!(written, [&b"before"[..], &bytes].concat());
}

#[test]
fn a_header_name_is_bytes_with_no_space_and_no_newline() {
    for name in [&b""[..], b" ", b"a b", b"a\n", b"\n", b"tree "] {
        assert_eq!(
            Header::new(name, b"v").map(|h| h.name().to_vec()),
            Err(HeaderNameError),
            "{}",
            name.escape_ascii()
        );
    }
    assert!(Header::new(&b"\x00\xff-_."[..], b"v").is_ok());
}

#[test]
fn owned_values_equal_borrowed_ones() {
    let bytes = b"a b\nc d\n e\n\nmessage".to_vec();
    let borrowed = Headed::parse(&bytes).unwrap();
    let owned: Headed<'static> = borrowed.clone().into_owned();
    drop(bytes);
    assert_eq!(owned.to_bytes(), b"a b\nc d\n e\n\nmessage");
    assert_eq!(owned.headers()[1].value(), Cow::Borrowed(&b"d\ne"[..]));
}

/// A header name: bytes with no space and no newline, often a known one.
fn name() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        2 => prop::sample::select(vec![
            &b"tree"[..], b"parent", b"author", b"committer", b"encoding", b"gpgsig", b"mergetag",
        ])
        .prop_map(<[u8]>::to_vec),
        1 => vec(any::<u8>().prop_filter("no space, no newline", |b| *b != b' ' && *b != b'\n'), 1..6),
    ]
}

/// Bytes rich in the bytes of the format: spaces and newlines.
fn format_bytes(len: std::ops::Range<usize>) -> impl Strategy<Value = Vec<u8>> {
    vec(
        prop_oneof![
            3 => Just(b'\n'),
            3 => Just(b' '),
            2 => Just(b'a'),
            1 => any::<u8>(),
        ],
        len,
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Values made from parts are written, then read back the same.
    #[test]
    fn made_then_written_reads_back(
        headers in vec((name(), format_bytes(0..12)), 0..6),
        message in proptest::option::of(format_bytes(0..12)),
    ) {
        let headed = Headed::new(
            headers
                .iter()
                .map(|(name, value)| Header::new(name.clone(), value).unwrap())
                .collect(),
            message.clone().map(Cow::Owned),
        );
        let bytes = headed.to_bytes();
        let read = Headed::parse(&bytes).unwrap();
        prop_assert_eq!(&read, &headed);
        prop_assert_eq!(pairs(&read), headers);
        prop_assert_eq!(read.message(), message.as_deref());
    }

    /// Any bytes: read, or refused, never anything else.
    #[test]
    fn read_then_written_is_the_input(bytes in format_bytes(0..40)) {
        if let Ok(headed) = Headed::parse(&bytes) {
            prop_assert_eq!(headed.to_bytes(), bytes);
        }
    }

    #[test]
    fn arbitrary_bytes_never_panic(bytes in vec(any::<u8>(), 0..64)) {
        if let Ok(headed) = Headed::parse(&bytes) {
            prop_assert_eq!(headed.to_bytes(), bytes);
        }
    }
}

/// The generator of the property above makes objects that are read, not only refused: a
/// law checked only on refusals would prove nothing.
#[test]
fn the_generated_bytes_are_often_read() {
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let strategy = format_bytes(0..40);
    let (mut read, mut several_lines) = (0, 0);
    for _ in 0..1000 {
        let bytes = strategy.new_tree(&mut runner).unwrap().current();
        if let Ok(headed) = Headed::parse(&bytes) {
            read += 1;
            if headed.headers().iter().any(|h| h.text().contains(&b'\n')) {
                several_lines += 1;
            }
        }
    }
    assert!(read >= 100, "{read} of 1000 read");
    assert!(
        several_lines >= 20,
        "{several_lines} of 1000 with a value of several lines"
    );
}
