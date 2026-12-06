//! Revisions: how a command line names a changeset, and a path in one.
//!
//! ```text
//! revision  =  base { "~" [ count ] }
//! base      =  "@"  |  hex                  ; 4 to 64 hex digits, either case
//! count     =  a decimal number             ; absent: 1
//! at-path   =  revision ":" [ path ]        ; names separated by "/", from the top
//! ```
//!
//! `@` is the changeset the working copy is at, and `hex` the start of a changeset's id.
//! `~N` goes `N` first parents back, and several add up: `@~2~1` is `@~3`. The sum must fit
//! in 64 bits. After `:`, a path from the top of the working copy; nothing after it is the
//! top itself.
//!
//! This is parsing only: finding the changeset that a revision names is the engine's work.
//! A text that does not parse is refused with the place, in characters, where it goes wrong,
//! and what was expected there.

use std::fmt;
use std::str::FromStr;

use urd_types::id::IdPrefix;
use urd_types::path::{MAX_NAME_LEN, MAX_PATH_LEN, PathError, RepoPath};

use crate::failure::{Details, Failure};

/// The fewest hex digits of an id that the command line accepts: fewer would name too many
/// changesets to be of use.
pub const MIN_PREFIX_DIGITS: usize = 4;

/// Where a revision starts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Base {
    /// `@`: the changeset the working copy is at.
    WorkingCopy,
    /// The start of a changeset's id.
    Prefix(IdPrefix),
}

/// A changeset, as the command line names it: a base, and how many first parents back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Revision {
    /// Where it starts from.
    pub base: Base,
    /// How many first parents back from the base: the sum of its `~` counts.
    pub back: u64,
}

/// A path in a changeset: `revision:path`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AtPath {
    /// The changeset.
    pub revision: Revision,
    /// The path from the top; `None` for the top itself.
    pub path: Option<RepoPath>,
}

/// Why a text is not a revision: where it goes wrong, and what was expected there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RevisionError {
    /// How many characters come before the one at fault: the length of the text if it
    /// ends too early.
    pub position: usize,
    /// What was expected there.
    pub expected: Expected,
}

/// What a revision needed where it goes wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Expected {
    /// `@` or a hex digit: the start of a revision.
    Base,
    /// One more hex digit: the start of an id has at least [`MIN_PREFIX_DIGITS`].
    HexDigit,
    /// The end of the id: it has at most 64 hex digits.
    EndOfId,
    /// A count that fits in 64 bits.
    SmallerCount,
    /// Counts whose sum fits in 64 bits.
    SmallerSum,
    /// `~`, or the end of the text.
    TildeOrEnd,
    /// `~`, or the `:` before a path.
    TildeOrColon,
    /// A name: a path has no empty name, so no `/` at its start or end, and none doubled.
    Name,
    /// A name other than `.` and `..`.
    NotDotName,
    /// A character other than NUL.
    NotNul,
    /// A shorter name: at most 255 bytes.
    ShorterName,
    /// A shorter path: at most 4096 bytes.
    ShorterPath,
}

impl fmt::Display for Expected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Base => f.write_str("`@` or a hex digit"),
            Self::HexDigit => write!(
                f,
                "a hex digit: the start of an id has at least {MIN_PREFIX_DIGITS}"
            ),
            Self::EndOfId => f.write_str("the end of the id: it has at most 64 hex digits"),
            Self::SmallerCount => f.write_str("a count that fits in 64 bits"),
            Self::SmallerSum => f.write_str("counts whose sum fits in 64 bits"),
            Self::TildeOrEnd => f.write_str("`~` or the end"),
            Self::TildeOrColon => f.write_str("`~` or `:`"),
            Self::Name => f.write_str("a name: a path has no empty name"),
            Self::NotDotName => f.write_str("a name other than `.` and `..`"),
            Self::NotNul => f.write_str("a character other than NUL"),
            Self::ShorterName => write!(f, "a name of at most {MAX_NAME_LEN} bytes"),
            Self::ShorterPath => write!(f, "a path of at most {MAX_PATH_LEN} bytes"),
        }
    }
}

impl fmt::Display for RevisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "at character {}, expected {}",
            self.position + 1,
            self.expected
        )
    }
}

impl std::error::Error for RevisionError {}

impl RevisionError {
    /// The failure `invalid-revision` of `text`, which this error is about.
    pub fn into_failure(self, text: &str) -> Failure {
        Failure::new(
            format!("invalid revision `{text}`: {self}"),
            Some(
                "a revision is `@`, the changeset of the working copy, or the start of a \
                 changeset's id, of 4 to 64 hex digits; `~N` after it goes N first parents \
                 back; `REVISION:PATH` names a path in it"
                    .to_owned(),
            ),
            Details::InvalidRevision {
                text: text.to_owned(),
                position: self.position,
                expected: self.expected.to_string(),
            },
        )
    }
}

const fn refuse(position: usize, expected: Expected) -> RevisionError {
    RevisionError { position, expected }
}

/// Parses the revision at the start of `chars`, and returns it with how many characters it
/// took.
fn revision_at_start(chars: &[char]) -> Result<(Revision, usize), RevisionError> {
    let (base, mut at) = if chars.first() == Some(&'@') {
        (Base::WorkingCopy, 1)
    } else {
        let digits = chars.iter().take_while(|c| c.is_ascii_hexdigit()).count();
        if digits == 0 {
            return Err(refuse(0, Expected::Base));
        }
        if digits < MIN_PREFIX_DIGITS {
            return Err(refuse(digits, Expected::HexDigit));
        }
        if digits > IdPrefix::MAX_DIGITS {
            return Err(refuse(IdPrefix::MAX_DIGITS, Expected::EndOfId));
        }
        let text: String = chars[..digits].iter().collect();
        let prefix = text
            .parse::<IdPrefix>()
            .map_err(|_| refuse(0, Expected::Base))?;
        (Base::Prefix(prefix), digits)
    };
    let mut back: u64 = 0;
    while chars.get(at) == Some(&'~') {
        let tilde = at;
        at += 1;
        let digits = chars[at..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
        let count = if digits == 0 {
            1
        } else {
            let text: String = chars[at..at + digits].iter().collect();
            text.parse::<u64>()
                .map_err(|_| refuse(at, Expected::SmallerCount))?
        };
        back = back
            .checked_add(count)
            .ok_or(refuse(tilde, Expected::SmallerSum))?;
        at += digits;
    }
    Ok((Revision { base, back }, at))
}

/// Parses a revision, the whole text.
impl FromStr for Revision {
    type Err = RevisionError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let chars: Vec<char> = text.chars().collect();
        let (revision, end) = revision_at_start(&chars)?;
        if end != chars.len() {
            return Err(refuse(end, Expected::TildeOrEnd));
        }
        Ok(revision)
    }
}

/// Parses `revision:path`, the whole text.
impl FromStr for AtPath {
    type Err = RevisionError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let chars: Vec<char> = text.chars().collect();
        let (revision, end) = revision_at_start(&chars)?;
        if chars.get(end) != Some(&':') {
            return Err(refuse(end, Expected::TildeOrColon));
        }
        let start = end + 1;
        let path: String = chars[start..].iter().collect();
        if path.is_empty() {
            return Ok(Self {
                revision,
                path: None,
            });
        }
        let path = RepoPath::new(path.clone()).map_err(|error| {
            // The error counts bytes of the path; the refusal counts characters of the text.
            let (byte, expected) = match error {
                PathError::EmptyName { position } => (position, Expected::Name),
                PathError::DotName { position } => (position, Expected::NotDotName),
                PathError::Nul { position } => (position, Expected::NotNul),
                PathError::NameTooLong { position, .. } => (position, Expected::ShorterName),
                PathError::TooLong { .. } => (0, Expected::ShorterPath),
                // The text after `:` is not empty here, and a path may hold `/`: neither
                // of these comes from a path.
                PathError::Empty | PathError::Slash { .. } => (0, Expected::Name),
            };
            let before = path.get(..byte).map_or(0, |text| text.chars().count());
            refuse(start + before, expected)
        })?;
        Ok(Self {
            revision,
            path: Some(path),
        })
    }
}

/// Formats the revision so that it parses back to itself: the base, then `~N` if `N` is
/// not zero.
impl fmt::Display for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.base {
            Base::WorkingCopy => f.write_str("@")?,
            Base::Prefix(prefix) => write!(f, "{prefix}")?,
        }
        if self.back > 0 {
            write!(f, "~{}", self.back)?;
        }
        Ok(())
    }
}

/// Formats `revision:path`, with nothing after `:` for the top.
impl fmt::Display for AtPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.revision)?;
        if let Some(path) = &self.path {
            write!(f, "{path}")?;
        }
        Ok(())
    }
}

/// Parses a revision for a command.
///
/// # Errors
///
/// `invalid-revision` if `text` is not one.
pub fn revision(text: &str) -> Result<Revision, Failure> {
    text.parse()
        .map_err(|error: RevisionError| error.into_failure(text))
}

/// Parses `revision:path` for a command.
///
/// # Errors
///
/// `invalid-revision` if `text` is not one.
pub fn at_path(text: &str) -> Result<AtPath, Failure> {
    text.parse()
        .map_err(|error: RevisionError| error.into_failure(text))
}
