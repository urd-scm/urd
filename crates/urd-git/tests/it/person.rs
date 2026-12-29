//! Specification of `urd_git::person`: the line of an author, a committer or a tagger.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use proptest::collection::vec;
use proptest::prelude::*;
use urd_git::person::{Person, PersonError};

/// What a line says: name, email, seconds, minutes east, the text of the zone, canonical.
type Said<'a> = (&'a [u8], &'a [u8], i64, i32, &'a [u8], bool);

/// Parses `line`, checks it is written back the same, and gives what it says.
fn read(line: &[u8]) -> (Vec<u8>, Vec<u8>, i64, i32, Vec<u8>, bool) {
    let person = Person::parse(line).unwrap();
    assert_eq!(person.as_bytes(), line);
    (
        person.name().to_vec(),
        person.email().to_vec(),
        person.seconds(),
        person.minutes_east(),
        person.zone().to_vec(),
        person.is_canonical(),
    )
}

fn check(line: &[u8], said: Said<'_>) {
    let (name, email, seconds, minutes, zone, canonical) = said;
    assert_eq!(
        read(line),
        (
            name.to_vec(),
            email.to_vec(),
            seconds,
            minutes,
            zone.to_vec(),
            canonical
        ),
        "{}",
        line.escape_ascii()
    );
}

#[test]
fn a_line_as_git_writes_it() {
    check(
        b"A U Thor <author@example.com> 1700000000 +0100",
        (
            b"A U Thor",
            b"author@example.com",
            1_700_000_000,
            60,
            b"+0100",
            true,
        ),
    );
    check(
        b"C O Mitter <c@x> 1700000100 -0500",
        (b"C O Mitter", b"c@x", 1_700_000_100, -300, b"-0500", true),
    );
}

#[test]
fn zones_keep_their_text() {
    let cases: [(&[u8], i32, bool); 10] = [
        (b"+0000", 0, true),
        // UTC written with a minus: the same offset, another text.
        (b"-0000", 0, false),
        (b"+0545", 5 * 60 + 45, true),
        (b"-0730", -(7 * 60 + 30), true),
        (b"+1400", 14 * 60, true),
        (b"-9959", -(99 * 60 + 59), true),
        // Broken zones from real histories, read as git reads them: n / 100 hours and
        // n % 100 minutes.
        (b"+051800", 518 * 60, false),
        (b"+0575", 5 * 60 + 75, false),
        (b"+1", 1, false),
        (b"-00100", -60, false),
    ];
    for (zone, minutes, canonical) in cases {
        let line = [&b"A <a@x> 1700000000 "[..], zone].concat();
        check(
            &line,
            (b"A", b"a@x", 1_700_000_000, minutes, zone, canonical),
        );
    }
}

#[test]
fn times_before_the_epoch_and_past_two_to_the_thirty_one() {
    let cases: [(&[u8], i64, bool); 9] = [
        (b"0", 0, true),
        (b"-1", -1, true),
        (b"-1700000000", -1_700_000_000, true),
        (b"2147483648", 1 << 31, true),
        (b"1099511627776", 1 << 40, true),
        (b"9223372036854775807", i64::MAX, true),
        (b"-9223372036854775808", i64::MIN, true),
        // Zeros before the digits, and a negative zero: the same time, another text.
        (b"0017", 17, false),
        (b"-0", 0, false),
    ];
    for (seconds, value, canonical) in cases {
        let line = [&b"A <a@x> "[..], seconds, b" +0000"].concat();
        check(&line, (b"A", b"a@x", value, 0, b"+0000", canonical));
    }
}

#[test]
fn names_and_emails_are_bytes() {
    check(b" <a@x> 1 +0000", (b"", b"a@x", 1, 0, b"+0000", true));
    check(b"A <> 1 +0000", (b"A", b"", 1, 0, b"+0000", true));
    check(
        b"\xc3\x89lo\xefse \xff <\xfe@x y> 1 +0000",
        (b"\xc3\x89lo\xefse \xff", b"\xfe@x y", 1, 0, b"+0000", true),
    );
    // Spaces before a name are part of it; a space before the email is not.
    check(
        b"  A B  C <a> 1 +0000",
        (b"  A B  C", b"a", 1, 0, b"+0000", true),
    );
}

#[test]
fn refusals_name_the_part_and_the_place() {
    let cases: [(&[u8], PersonError); 24] = [
        (b"", PersonError::Email { at: 0 }),
        (b"A U Thor a@x 1 +0000", PersonError::Email { at: 20 }),
        (b"A<a> 1 +0000", PersonError::Name { at: 1 }),
        (b"<a> 1 +0000", PersonError::Name { at: 0 }),
        (b"A > B <a> 1 +0000", PersonError::Name { at: 2 }),
        (b"A\nB <a> 1 +0000", PersonError::Name { at: 1 }),
        (b"A\0 <a> 1 +0000", PersonError::Name { at: 1 }),
        // A name that ends with white space, which git would not count as part of it.
        (b"A  <a> 1 +0000", PersonError::Name { at: 1 }),
        (b"A\t <a> 1 +0000", PersonError::Name { at: 1 }),
        (b"A\r <a> 1 +0000", PersonError::Name { at: 1 }),
        (b"A <a 1 +0000", PersonError::Email { at: 12 }),
        (b"A <a<b> 1 +0000", PersonError::Email { at: 4 }),
        (b"A <a\0> 1 +0000", PersonError::Email { at: 4 }),
        (b"A <a>1 +0000", PersonError::Seconds { at: 5 }),
        (b"A <a>  1 +0000", PersonError::Seconds { at: 6 }),
        (b"A <a> x +0000", PersonError::Seconds { at: 6 }),
        (b"A <a> - +0000", PersonError::Seconds { at: 7 }),
        (b"A <a> +1 +0000", PersonError::Seconds { at: 6 }),
        (
            b"A <a> 9223372036854775808 +0000",
            PersonError::Seconds { at: 6 },
        ),
        // The line ends after the time: no zone.
        (b"A <a> 1", PersonError::Zone { at: 7 }),
        (b"A <a> 1 0000", PersonError::Zone { at: 8 }),
        (b"A <a> 1  +0000", PersonError::Zone { at: 8 }),
        (b"A <a> 1 +", PersonError::Zone { at: 9 }),
        (b"A <a> 1 +00x0", PersonError::Zone { at: 11 }),
    ];
    for (line, error) in cases {
        assert_eq!(
            Person::parse(line).map(|p| p.as_bytes().to_vec()),
            Err(error),
            "{}",
            line.escape_ascii()
        );
    }
    let more: [(&[u8], PersonError); 4] = [
        // Anything after the zone, a space or a newline included.
        (b"A <a> 1 +0000 ", PersonError::Zone { at: 13 }),
        (b"A <a> 1 +0000\n", PersonError::Zone { at: 13 }),
        (b"A <a> 1 +0000 +0000", PersonError::Zone { at: 13 }),
        // A zone too large to say in minutes.
        (
            b"A <a> 1 +99999999999999999999",
            PersonError::Zone { at: 8 },
        ),
    ];
    for (line, error) in more {
        assert_eq!(Person::parse(line), Err(error), "{}", line.escape_ascii());
    }
}

/// Name, email, seconds, minutes east, and the line they make.
type Made<'a> = (&'a [u8], &'a [u8], i64, i32, &'a [u8]);

#[test]
fn a_person_made_from_values_has_the_canonical_line() {
    let cases: [Made<'_>; 5] = [
        (
            b"A U Thor",
            b"author@example.com",
            1_700_000_000,
            60,
            b"A U Thor <author@example.com> 1700000000 +0100",
        ),
        (b"", b"", 0, 0, b" <> 0 +0000"),
        (b"B", b"b", -5, -(7 * 60 + 30), b"B <b> -5 -0730"),
        (
            b"C",
            b"c",
            i64::MIN,
            99 * 60 + 59,
            b"C <c> -9223372036854775808 +9959",
        ),
        (b"D", b"d", 1, -1, b"D <d> 1 -0001"),
    ];
    for (name, email, seconds, minutes, line) in cases {
        let person = Person::new(name, email, seconds, minutes).unwrap();
        assert_eq!(person.as_bytes(), line);
        assert!(person.is_canonical());
        assert_eq!(Person::parse(line).unwrap(), person);
    }
}

#[test]
fn a_person_made_from_values_that_would_not_read_back_is_refused() {
    let cases: [(&[u8], &[u8], i32, PersonError); 6] = [
        (b"A<", b"a", 0, PersonError::Name { at: 1 }),
        (b"A ", b"a", 0, PersonError::Name { at: 1 }),
        (b"A\n", b"a", 0, PersonError::Name { at: 1 }),
        (b"A", b"a>", 0, PersonError::Seconds { at: 5 }),
        (b"A", b"a\0", 0, PersonError::Email { at: 4 }),
        // More than 99 hours and 59 minutes: the zone is at byte 8 of `A <a> 1 `.
        (b"A", b"a", 100 * 60, PersonError::Zone { at: 8 }),
    ];
    for (name, email, minutes, error) in cases {
        assert_eq!(
            Person::new(name, email, 1, minutes),
            Err(error),
            "{} {}",
            name.escape_ascii(),
            email.escape_ascii()
        );
    }
    assert_eq!(
        Person::new(b"A", b"a", 1, -100 * 60),
        Err(PersonError::Zone { at: 8 })
    );
}

/// Bytes that may stand in a name or an email: no `<`, `>`, newline or NUL.
fn part() -> impl Strategy<Value = Vec<u8>> {
    vec(
        prop_oneof![
            4 => prop::sample::select(b"abc @.-".to_vec()),
            1 => any::<u8>().prop_filter("no byte that ends a part", |b| {
                !matches!(b, b'<' | b'>' | b'\n' | b'\0')
            }),
        ],
        0..8,
    )
}

/// A name: a part that does not end with white space.
fn name() -> impl Strategy<Value = Vec<u8>> {
    part().prop_filter("no white space at the end", |name| {
        !matches!(name.last(), Some(b' ' | b'\t' | b'\r'))
    })
}

/// The text of seconds: an integer of an `i64`, sometimes with zeros before it.
fn seconds() -> impl Strategy<Value = (i64, Vec<u8>, bool)> {
    (any::<i64>(), 0..3usize, any::<bool>()).prop_map(|(value, zeros, plain)| {
        if plain || zeros == 0 {
            (value, value.to_string().into_bytes(), true)
        } else {
            let digits = value.unsigned_abs().to_string();
            let sign = if value < 0 { "-" } else { "" };
            let text = format!("{sign}{}{digits}", "0".repeat(zeros));
            (value, text.into_bytes(), false)
        }
    })
}

/// The text of a zone, often of four digits, sometimes broken.
fn zone() -> impl Strategy<Value = (i32, Vec<u8>, bool)> {
    let four = (-5999i32..=5999).prop_map(|minutes| {
        let sign = if minutes < 0 { '-' } else { '+' };
        let m = minutes.unsigned_abs();
        let text = format!("{sign}{:02}{:02}", m / 60, m % 60);
        (minutes, text.into_bytes(), true)
    });
    let broken = (any::<bool>(), vec(b'0'..=b'9', 1..8)).prop_map(|(negative, digits)| {
        let n: i64 = std::str::from_utf8(&digits).unwrap().parse().unwrap();
        let minutes = i32::try_from(n / 100 * 60 + n % 100).unwrap();
        let minutes = if negative { -minutes } else { minutes };
        let text = [&[if negative { b'-' } else { b'+' }][..], &digits].concat();
        let canonical = text.len() == 5 && n % 100 < 60 && !(negative && n == 0);
        (minutes, text, canonical)
    });
    prop_oneof![3 => four, 1 => broken]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// A line made of parts is read as those parts, and written back the same.
    #[test]
    fn a_line_reads_as_its_parts(
        name in name(),
        email in part(),
        (seconds, seconds_text, plain) in seconds(),
        (minutes, zone_text, four) in zone(),
    ) {
        let line = [&name[..], b" <", &email, b"> ", &seconds_text, b" ", &zone_text].concat();
        let person = Person::parse(&line).unwrap();
        prop_assert_eq!(person.as_bytes(), &line[..]);
        prop_assert_eq!(person.name(), &name[..]);
        prop_assert_eq!(person.email(), &email[..]);
        prop_assert_eq!(person.seconds(), seconds);
        prop_assert_eq!(person.minutes_east(), minutes);
        prop_assert_eq!(person.zone(), &zone_text[..]);
        prop_assert_eq!(person.is_canonical(), plain && four);
        prop_assert_eq!(person.clone().into_owned(), person);
    }

    /// Values make a canonical line that reads back as those values.
    #[test]
    fn values_make_a_line_that_reads_back(
        name in name(),
        email in part(),
        seconds in any::<i64>(),
        minutes in -5999i32..=5999,
    ) {
        let person = Person::new(&name, &email, seconds, minutes).unwrap();
        prop_assert!(person.is_canonical());
        let read = Person::parse(person.as_bytes()).unwrap();
        prop_assert_eq!(read.name(), &name[..]);
        prop_assert_eq!(read.email(), &email[..]);
        prop_assert_eq!(read.seconds(), seconds);
        prop_assert_eq!(read.minutes_east(), minutes);
    }

    /// Bytes rich in the bytes of the format: read, or refused, never anything else.
    #[test]
    fn read_then_written_is_the_input(line in format_bytes()) {
        if let Ok(person) = Person::parse(&line) {
            prop_assert_eq!(person.as_bytes(), &line[..]);
        }
    }

    #[test]
    fn arbitrary_bytes_never_panic(line in vec(any::<u8>(), 0..48)) {
        if let Ok(person) = Person::parse(&line) {
            prop_assert_eq!(person.as_bytes(), &line[..]);
        }
    }
}

fn format_bytes() -> impl Strategy<Value = Vec<u8>> {
    vec(prop::sample::select(b"a <> -+0123456789\t".to_vec()), 0..24)
}
