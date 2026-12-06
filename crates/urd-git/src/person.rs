//! The line of a person: who made a commit or a tag, and when.
//!
//! The `author` and `committer` of a commit and the `tagger` of a tag hold
//!
//! ```text
//! <name> <<email>> <seconds> <zone>
//! A U Thor <author@example.com> 1700000000 +0100
//! ```
//!
//! - The name and the email are bytes, not text. Neither holds `<`, `>`, a newline or a NUL,
//!   so the four parts of a line read the same from the left, as git reads them, and from
//!   the right. The name may be empty, and does not end with white space (git would not
//!   count it as part of the name); so may the email.
//! - The seconds are a decimal integer, the time since the Unix epoch. Real histories hold
//!   negative times and times past 2^31: any time of an `i64` is read. (Git itself reads
//!   no time at all where the digits start with `-`.)
//! - The zone is a sign and digits, hours then minutes: `+0100` is one hour east of UTC.
//!   Its text is kept, since `-0000` is not `+0000`, and histories hold broken zones, with
//!   more or fewer than four digits (`+051800`) or minutes of 60 or more (`+0575`). Their
//!   offset is read as git reads it: the number `n` is `n / 100` hours and `n % 100`
//!   minutes.
//!
//! # The law
//!
//! [`Person::parse`] either refuses a line, saying which part is wrong and where, or gives a
//! value whose [`as_bytes`](Person::as_bytes) is the same line. It holds by construction: a
//! person keeps its line, and only reads its parts from it.
//!
//! A line is **canonical** when writing it from its four values alone (name, email,
//! seconds, minutes east of UTC) gives the same bytes ([`Person::is_canonical`]): no zeros
//! before the seconds, a zone of four digits with minutes below 60, `+` for UTC. Git writes
//! only canonical lines; a history can hold others, whose text must then be kept.
//!
//! Git reads more lines than these, such as a line with no time, two spaces before the
//! email, or a `>` in the name: they are refused here, and a commit or a tag that holds one
//! is still read, as irregular.

use std::borrow::Cow;
use std::fmt;

/// The line of a person. See the [module documentation](self).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Person<'a> {
    line: Cow<'a, [u8]>,
    /// The offset of the first byte of the email, after `<`.
    email_start: usize,
    /// The offset of the `>` after the email.
    email_end: usize,
    seconds: i64,
    /// The offset of the sign of the zone.
    zone_start: usize,
    minutes_east: i32,
}

/// The largest offset from UTC, in minutes, that a zone of four digits can say.
const MAX_CANONICAL_MINUTES: i32 = 99 * 60 + 59;

impl<'a> Person<'a> {
    /// Reads the line of a person, borrowing it.
    ///
    /// # Errors
    ///
    /// A [`PersonError`] naming the part that is wrong and the offset in the line where it
    /// goes wrong. The parts are read from the left: the name (to `<`, with a space before
    /// it), the email (to `>`), a space and the seconds, a space and the zone to the end.
    pub fn parse(line: &'a [u8]) -> Result<Self, PersonError> {
        let len = line.len();
        // The name, to the first `<`.
        let mut lt = None;
        for (at, &byte) in line.iter().enumerate() {
            match byte {
                b'<' => {
                    lt = Some(at);
                    break;
                }
                b'>' | b'\n' | b'\0' => return Err(PersonError::Name { at }),
                _ => {}
            }
        }
        let lt = lt.ok_or(PersonError::Email { at: len })?;
        if lt == 0 || line[lt - 1] != b' ' {
            return Err(PersonError::Name { at: lt });
        }
        if lt >= 2 && is_git_space(line[lt - 2]) {
            return Err(PersonError::Name { at: lt - 2 });
        }

        // The email, to the first `>`.
        let email_start = lt + 1;
        let mut gt = None;
        for (at, &byte) in line.iter().enumerate().skip(email_start) {
            match byte {
                b'>' => {
                    gt = Some(at);
                    break;
                }
                b'<' | b'\n' | b'\0' => return Err(PersonError::Email { at }),
                _ => {}
            }
        }
        let email_end = gt.ok_or(PersonError::Email { at: len })?;

        // A space, then the seconds, to the next space.
        let seconds_start = email_end + 2;
        if line.get(email_end + 1) != Some(&b' ') {
            return Err(PersonError::Seconds { at: email_end + 1 });
        }
        let (seconds_end, seconds) = read_seconds(line, seconds_start)?;

        // A space, then the zone, to the end of the line.
        if seconds_end == len {
            return Err(PersonError::Zone { at: len });
        }
        let zone_start = seconds_end + 1;
        let minutes_east = read_zone(line, zone_start)?;

        Ok(Self {
            line: Cow::Borrowed(line),
            email_start,
            email_end,
            seconds,
            zone_start,
            minutes_east,
        })
    }

    /// The name.
    pub fn name(&self) -> &[u8] {
        &self.line[..self.email_start - 2]
    }

    /// The email, without its `<` and `>`.
    pub fn email(&self) -> &[u8] {
        &self.line[self.email_start..self.email_end]
    }

    /// The time, in seconds since the Unix epoch.
    pub fn seconds(&self) -> i64 {
        self.seconds
    }

    /// The offset of the zone from UTC, in minutes east, as git reads it.
    pub fn minutes_east(&self) -> i32 {
        self.minutes_east
    }

    /// The text of the zone, its sign included, as it was written.
    pub fn zone(&self) -> &[u8] {
        &self.line[self.zone_start..]
    }

    /// The line, as it was read or made.
    pub fn as_bytes(&self) -> &[u8] {
        &self.line
    }

    /// Whether writing the line from the name, the email, the seconds and the minutes east
    /// alone gives the same bytes.
    pub fn is_canonical(&self) -> bool {
        canonical_line(self.name(), self.email(), self.seconds, self.minutes_east)
            .is_some_and(|line| line == *self.line)
    }

    /// The same person, holding its own bytes.
    pub fn into_owned(self) -> Person<'static> {
        Person {
            line: Cow::Owned(self.line.into_owned()),
            email_start: self.email_start,
            email_end: self.email_end,
            seconds: self.seconds,
            zone_start: self.zone_start,
            minutes_east: self.minutes_east,
        }
    }
}

impl Person<'static> {
    /// The canonical line of these four values.
    ///
    /// # Errors
    ///
    /// A [`PersonError`] if the line would not read back as these values, at its offset in
    /// that line: a name or an email that holds `<`, `>`, a newline or a NUL, a name that
    /// ends with white space, or an offset from UTC that four digits can't say (more than
    /// 99 hours and 59 minutes either way).
    pub fn new(
        name: &[u8],
        email: &[u8],
        seconds: i64,
        minutes_east: i32,
    ) -> Result<Self, PersonError> {
        let Some(line) = canonical_line(name, email, seconds, minutes_east) else {
            let zone = name.len() + email.len() + 4 + seconds.to_string().len() + 1;
            return Err(PersonError::Zone { at: zone });
        };
        // A line that parses says what it was made from: the parts come in order, and none
        // holds the byte that ends it.
        Ok(Person::parse(&line)?.into_owned())
    }
}

impl fmt::Debug for Person<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Person({})", self.line.escape_ascii())
    }
}

/// The line git would write for these values, if the offset fits in four digits.
fn canonical_line(name: &[u8], email: &[u8], seconds: i64, minutes_east: i32) -> Option<Vec<u8>> {
    if minutes_east.unsigned_abs() > MAX_CANONICAL_MINUTES.unsigned_abs() {
        return None;
    }
    let sign = if minutes_east < 0 { '-' } else { '+' };
    let minutes = minutes_east.unsigned_abs();
    let mut line = Vec::with_capacity(name.len() + email.len() + 30);
    line.extend_from_slice(name);
    line.extend_from_slice(b" <");
    line.extend_from_slice(email);
    line.extend_from_slice(b"> ");
    line.extend_from_slice(
        format!("{seconds} {sign}{:02}{:02}", minutes / 60, minutes % 60).as_bytes(),
    );
    Some(line)
}

/// White space as git's `isspace` sees it: git trims it from the end of a name.
fn is_git_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

/// Reads the seconds that start at `start`: a `-` or not, then digits, to a space or the end
/// of the line. Gives the offset where they end and their value.
fn read_seconds(line: &[u8], start: usize) -> Result<(usize, i64), PersonError> {
    let negative = line.get(start) == Some(&b'-');
    let digits_start = start + usize::from(negative);
    let mut magnitude: u64 = 0;
    let mut at = digits_start;
    loop {
        match line.get(at) {
            Some(&digit @ b'0'..=b'9') => {
                magnitude = magnitude
                    .checked_mul(10)
                    .and_then(|m| m.checked_add(u64::from(digit - b'0')))
                    .ok_or(PersonError::Seconds { at: start })?;
            }
            Some(b' ') | None if at > digits_start => break,
            _ => return Err(PersonError::Seconds { at }),
        }
        at += 1;
    }
    let seconds = if negative {
        0i64.checked_sub_unsigned(magnitude)
    } else {
        i64::try_from(magnitude).ok()
    };
    Ok((at, seconds.ok_or(PersonError::Seconds { at: start })?))
}

/// Reads the zone that starts at `start` and runs to the end of the line: a sign, then
/// digits. Gives its offset from UTC in minutes east, as git reads it.
fn read_zone(line: &[u8], start: usize) -> Result<i32, PersonError> {
    let negative = match line.get(start) {
        Some(b'+') => false,
        Some(b'-') => true,
        _ => return Err(PersonError::Zone { at: start }),
    };
    let digits = &line[start + 1..];
    if digits.is_empty() {
        return Err(PersonError::Zone { at: start + 1 });
    }
    let mut n: u64 = 0;
    for (i, &byte) in digits.iter().enumerate() {
        if !byte.is_ascii_digit() {
            return Err(PersonError::Zone { at: start + 1 + i });
        }
        n = n
            .checked_mul(10)
            .and_then(|n| n.checked_add(u64::from(byte - b'0')))
            .ok_or(PersonError::Zone { at: start })?;
    }
    let minutes = (n / 100)
        .checked_mul(60)
        .and_then(|m| m.checked_add(n % 100))
        .and_then(|m| i32::try_from(m).ok())
        .ok_or(PersonError::Zone { at: start })?;
    Ok(if negative { -minutes } else { minutes })
}

/// Why a line is not the line of a person: the part that is wrong, and the offset in the
/// line where it goes wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PersonError {
    /// A `>`, a newline or a NUL in the name; a name that ends with white space; or no
    /// space between the name and the `<` of the email.
    Name {
        /// The offset of the byte that is wrong.
        at: usize,
    },
    /// No `<`, or no `>` after it, or a `<`, a newline or a NUL in the email.
    Email {
        /// The offset of the byte that is wrong, or the length of the line.
        at: usize,
    },
    /// No space after the email, or seconds that are not a `-` or not and digits, or that
    /// do not fit an `i64`.
    Seconds {
        /// The offset of the byte that is wrong, or of the seconds if too large.
        at: usize,
    },
    /// No space after the seconds, or a zone that is not a sign and digits to the end of
    /// the line, or that is too large.
    Zone {
        /// The offset of the byte that is wrong, or of the zone if too large.
        at: usize,
    },
}

impl fmt::Display for PersonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (part, at) = match self {
            Self::Name { at } => ("name", at),
            Self::Email { at } => ("email", at),
            Self::Seconds { at } => ("time", at),
            Self::Zone { at } => ("time zone", at),
        };
        write!(f, "not the line of a person: bad {part} at byte {at}")
    }
}

impl std::error::Error for PersonError {}
