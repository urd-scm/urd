//! Specification of segment files' names and headers.

use std::ffi::OsStr;

use proptest::prelude::*;
use urd_segstore::segment::{self, HEADER_LEN, LAYOUT_VERSION, MAGIC};

#[test]
fn the_header_is_the_magic_then_the_number() {
    assert_eq!(MAGIC, *b"URDSEG\x00\x01");
    assert_eq!(LAYOUT_VERSION, 1);
    assert_eq!(HEADER_LEN, 16);
    assert_eq!(
        segment::header(1),
        *b"URDSEG\x00\x01\x01\x00\x00\x00\x00\x00\x00\x00"
    );
    assert_eq!(
        segment::header(0x0102_0304_0506_0708),
        *b"URDSEG\x00\x01\x08\x07\x06\x05\x04\x03\x02\x01"
    );
}

#[test]
fn names_are_sixteen_lower_case_hex_digits() {
    assert_eq!(segment::file_name(1), "0000000000000001.seg");
    assert_eq!(segment::file_name(0xab), "00000000000000ab.seg");
    assert_eq!(segment::file_name(u64::MAX), "ffffffffffffffff.seg");
}

#[test]
fn only_the_exact_form_names_a_segment() {
    let parse = |name: &str| segment::parse_file_name(OsStr::new(name));
    assert_eq!(parse("0000000000000001.seg"), Some(1));
    assert_eq!(parse("00000000000000ab.seg"), Some(0xab));
    assert_eq!(parse("ffffffffffffffff.seg"), Some(u64::MAX));
    for name in [
        "00000000000000AB.seg",
        "0000000000000001.SEG",
        "1.seg",
        "00000000000000001.seg",
        "000000000000001.seg",
        "0000000000000001",
        "0000000000000001.seg.tmp",
        "+000000000000001.seg",
        "000000000000000g.seg",
        "",
        ".seg",
    ] {
        assert_eq!(parse(name), None, "{name:?}");
    }
}

proptest! {
    #[test]
    fn names_sort_as_their_numbers(a in any::<u64>(), b in any::<u64>()) {
        prop_assert_eq!(segment::file_name(a).cmp(&segment::file_name(b)), a.cmp(&b));
        prop_assert_eq!(segment::parse_file_name(OsStr::new(&segment::file_name(a))), Some(a));
    }
}
