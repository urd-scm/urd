//! Tags of git from untrusted bytes.
//!
//! `Tag::parse` must never panic, and must keep the law: a tag it accepts is written back to
//! the very bytes it was read from. It refuses exactly what the reading of headers refuses,
//! plus an object that is not an id and a type that is not a kind, where the block holds
//! them. A regular tag is made again from its typed parts alone to the same bytes; what is
//! irregular names headers that exist.

#![no_main]

use std::borrow::Cow;

use libfuzzer_sys::fuzz_target;
use urd_git::headed::{Headed, Irregularity};
use urd_git::oid::{Kind, oid};
use urd_git::tag::Tag;

fuzz_target!(|bytes: &[u8]| {
    let headed = Headed::parse(bytes);
    let tag = match Tag::parse(bytes) {
        Ok(tag) => tag,
        Err(error) => {
            if let Err(header_error) = headed {
                assert_eq!(error, header_error);
            }
            return;
        }
    };
    assert_eq!(
        tag.to_bytes(),
        bytes,
        "accepted bytes it does not give back"
    );
    assert_eq!(tag.headed(), &headed.unwrap());
    assert_eq!(tag.oid(), oid(Kind::Tag, bytes));
    assert_eq!(Tag::parse(bytes).unwrap().into_owned().to_bytes(), bytes);

    let headers = tag.headers().len();
    for irregularity in tag.irregularities() {
        match irregularity {
            Irregularity::Missing { index, .. } => assert!(*index <= headers),
            other => assert!(other.index() < headers),
        }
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
        assert_eq!(made.to_bytes(), bytes, "a regular tag not made again");
        assert_eq!(made, tag);
    }
});
