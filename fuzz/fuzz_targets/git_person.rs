//! Lines of persons (authors, committers, taggers) from untrusted bytes.
//!
//! `Person::parse` must never panic, and must keep the law: a line it accepts is given back
//! as it was, and its parts are pieces of it in order. A canonical line is the line made from
//! its four values alone; a line that is not canonical is not.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_git::person::Person;

fuzz_target!(|line: &[u8]| {
    let Ok(person) = Person::parse(line) else {
        return;
    };
    assert_eq!(
        person.as_bytes(),
        line,
        "accepted a line it does not give back"
    );
    assert!(line.starts_with(person.name()));
    assert!(line.ends_with(person.zone()));
    assert_eq!(Person::parse(line).unwrap().into_owned(), person);

    let made = Person::new(
        person.name(),
        person.email(),
        person.seconds(),
        person.minutes_east(),
    );
    match made {
        Ok(made) => {
            assert_eq!(made.name(), person.name());
            assert_eq!(made.email(), person.email());
            assert_eq!(made.seconds(), person.seconds());
            assert_eq!(made.minutes_east(), person.minutes_east());
            assert!(made.is_canonical());
            assert_eq!(made == person, person.is_canonical());
        }
        // Only an offset that four digits can't say makes no line.
        Err(_) => {
            assert!(!person.is_canonical());
            assert!(person.minutes_east().unsigned_abs() > 99 * 60 + 59);
        }
    }
});
