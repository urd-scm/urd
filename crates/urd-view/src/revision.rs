//! Revisions: how a person names a changeset, and a path in one, on the command line or in
//! a forge.
//!
//! ```text
//! revision  =  base { "~" [ count ] }
//! base      =  "@"                          ; the changeset of the working copy
//!           |  hex                          ; 4 to 64 hex digits: the start of a changeset's id
//!           |  name                         ; a ref, else a tag
//!           |  "ref#" name  |  "tag#" name  ; a ref only, a tag only
//!           |  source "#" id                ; a commit of an imported source, by its id there
//! name      =  parts separated by "/"       ; a ref's or a tag's: lowercase
//! source    =  a source's name              ; lowercase; never `ref` or `tag`
//! id        =  4 to 128 hex digits          ; the start of the commit's id there, or all of it
//! count     =  a decimal number             ; absent: 1
//! at-path   =  revision ":" [ path ]        ; names separated by "/", from the top
//! ```
//!
//! For example:
//!
//! | Text | Names |
//! |---|---|
//! | `@`, `@~2` | the changeset the working copy is at; two first parents back from it |
//! | `1a2b3c4d`, `1A2B3C4D` | the changeset whose id starts with these digits |
//! | `main`, `v2.40.0~1` | the ref `main`, or the tag if there is no such ref; one back from the ref or tag `v2.40.0` |
//! | `ref#main`, `tag#v2.40.0` | the ref `main`; the tag `v2.40.0` |
//! | `git#1a2b3c4` | the changeset the commit of the source `git` whose id starts with `1a2b3c4` became |
//! | `main:src/lib.rs` | the path `src/lib.rs` in the changeset of `main` |
//!
//! `@` is the changeset the working copy is at: the head of the workspace `default`, which
//! the working copy follows. `~N` goes `N` first parents back, after any base, and several
//! add up: `@~2~1` is `@~3`. The sum must fit in 64 bits. After `:`, a path from the top of
//! the working copy; nothing after it is the top itself.
//!
//! **A name** follows the rule of the names of refs and tags ([`RefName`]): parts separated
//! by `/`, each of lowercase ASCII letters, digits, `.`, `_` and `-`, starting with a letter or
//! a digit. Alone, it names a ref, or else a tag; `ref#` and `tag#` say which. **Hex digits**
//! of an id's length (4 to 64) written in lowercase are the start of a changeset's id, and a
//! name too (`2024`, `cafe`): what they name is asked of the repository, which refuses them
//! as ambiguous if they are both. Written with an upper case letter, they can't be a name, and
//! name a changeset only. Fewer hex digits than an id needs are a name (`abc`).
//!
//! **A source** is the name an import kept its map under (`git` by default): `source#id`
//! names the changeset that the commit whose id there starts with `id` became. `ref` and
//! `tag` are never names of sources.
//!
//! None of a name, a source or an id holds `~` or `:`, so the base runs to the first of them.
//!
//! This is parsing only: finding the changeset that a revision names is the repository's
//! work (see [`resolve`](crate::resolve)). A text that does not parse is refused with the
//! place, in characters, where it goes wrong, and what was expected there; the command line
//! and the server each say it in their own way.

use std::fmt;
use std::str::FromStr;

use urd_engine::{InvalidRefName, InvalidSourceName, RefName, SourceIdPrefix, SourceName};
use urd_types::id::IdPrefix;
use urd_types::path::{MAX_NAME_LEN, MAX_PATH_LEN, PathError, RepoPath};

/// The fewest hex digits of an id that a revision takes, of a changeset or of a commit of a
/// source: fewer would name too many to be of use.
pub const MIN_PREFIX_DIGITS: usize = 4;

/// Where a revision starts from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Base {
    /// `@`: the changeset the working copy is at.
    WorkingCopy,
    /// The start of a changeset's id, of 4 to 64 hex digits.
    Prefix {
        /// The digits.
        prefix: IdPrefix,
        /// Whether the digits may be a name too: they were written in lowercase. Digits with
        /// no letter always may.
        also_name: bool,
    },
    /// A name: a ref, or else a tag. Never hex digits of an id's length, which are a
    /// [`Prefix`](Self::Prefix).
    Name(RefName),
    /// `ref#name`: a ref only.
    Ref(RefName),
    /// `tag#name`: a tag only.
    Tag(RefName),
    /// `source#id`: the changeset a commit of an imported source became, by the start of
    /// its id there.
    Mapped {
        /// The source.
        source: SourceName,
        /// The start of the commit's id there.
        id: SourceIdPrefix,
    },
}

/// A changeset, as a revision names it: a base, and how many first parents back.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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
    /// `@`, a letter or a digit: the start of a revision.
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
    /// The name of a ref or a tag, after `ref#` or `tag#`.
    RefName,
    /// A character a name holds: a lowercase ASCII letter, a digit, `.`, `_`, `-` or `/`.
    NameChar,
    /// A letter or a digit: each part of a name starts with one.
    PartStart,
    /// A part of a name: a name has no empty part, so no `/` at its start or end, and none
    /// doubled.
    Part,
    /// `/` or the end of the name: a part has at most 64 bytes.
    ShorterPart,
    /// The end of the name: a name has at most 255 bytes.
    ShorterRefName,
    /// A character other than `.`: a name never holds `..`.
    NotSecondDot,
    /// A part of a name that does not end with `.lock`.
    NotLock,
    /// A name that does not end with `.`.
    NotTrailingDot,
    /// The name of a source, or `ref` or `tag`, before `#`.
    Source,
    /// A character a source's name holds before `#`: a lowercase ASCII letter, a digit,
    /// `.`, `_` or `-`.
    SourceChar,
    /// `#` after the name of a source: it has at most 64 bytes.
    ShorterSource,
    /// A hex digit: an id of a source is hex digits.
    IdDigit,
    /// The end of the id of a source: it has at most 128 hex digits.
    EndOfSourceId,
}

impl fmt::Display for Expected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Base => f.write_str("`@`, a name, or hex digits"),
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
            Self::RefName => f.write_str("the name of a ref or a tag"),
            Self::NameChar => f.write_str(
                "a lowercase ASCII letter, a digit, `.`, `_`, `-` or `/`: a name has no upper \
                 case",
            ),
            Self::PartStart => {
                f.write_str("a letter or a digit: each part of a name starts with one")
            }
            Self::Part => f.write_str("a part of a name: a name has no empty part"),
            Self::ShorterPart => write!(
                f,
                "`/` or the end of the name: a part of a name has at most {} bytes",
                urd_engine::WorkspaceName::MAX_LEN
            ),
            Self::ShorterRefName => write!(
                f,
                "the end of the name: a name has at most {} bytes",
                RefName::MAX_LEN
            ),
            Self::NotSecondDot => f.write_str("a character other than `.`: a name has no `..`"),
            Self::NotLock => f.write_str("a part of a name that does not end with `.lock`"),
            Self::NotTrailingDot => f.write_str("a name that does not end with `.`"),
            Self::Source => f.write_str("the name of a source, or `ref` or `tag`, before `#`"),
            Self::SourceChar => {
                f.write_str("a lowercase ASCII letter, a digit, `.`, `_`, `-` or `#`")
            }
            Self::ShorterSource => write!(
                f,
                "`#`: the name of a source has at most {} bytes",
                SourceName::MAX_LEN
            ),
            Self::IdDigit => f.write_str("a hex digit: an id is hex digits"),
            Self::EndOfSourceId => write!(
                f,
                "the end of the id: an id of a source has at most {} hex digits",
                SourceIdPrefix::MAX_DIGITS
            ),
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

const fn refuse(position: usize, expected: Expected) -> RevisionError {
    RevisionError { position, expected }
}

/// How many characters of `text` lie whole in its first `byte` bytes: the place, in
/// characters, of what a check that counts bytes found at `byte`.
fn chars_before(text: &str, byte: usize) -> usize {
    text.char_indices()
        .take_while(|(at, c)| at + c.len_utf8() <= byte)
        .count()
}

/// Parses the base that is all of `text`, which holds no `~` and no `:`.
fn base(text: &str) -> Result<Base, RevisionError> {
    if text.is_empty() {
        return Err(refuse(0, Expected::Base));
    }
    if let Some((kind, rest)) = text.split_once('#') {
        // After `#`, a name or an id starts this many characters in.
        let after = kind.chars().count() + 1;
        return match kind {
            "ref" => ref_name(rest, after).map(Base::Ref),
            "tag" => ref_name(rest, after).map(Base::Tag),
            _ => {
                let source = source(kind)?;
                let id = source_id(rest, after)?;
                Ok(Base::Mapped { source, id })
            }
        };
    }
    if text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        let digits = text.len();
        let lowercase = !text.bytes().any(|byte| byte.is_ascii_uppercase());
        if digits > IdPrefix::MAX_DIGITS {
            // A part of a name is shorter than an id's digits: this is neither.
            return Err(refuse(IdPrefix::MAX_DIGITS, Expected::EndOfId));
        }
        if digits >= MIN_PREFIX_DIGITS {
            let prefix = text
                .parse::<IdPrefix>()
                .map_err(|_| refuse(0, Expected::Base))?;
            return Ok(Base::Prefix {
                prefix,
                also_name: lowercase,
            });
        }
        if !lowercase {
            // Upper case is never a name: the start of an id, too short.
            return Err(refuse(digits, Expected::HexDigit));
        }
    }
    // A name starts the text: what is wrong at its first character is what a revision can
    // start with.
    ref_name(text, 0).map(Base::Name).map_err(|error| {
        if error.position == 0 {
            refuse(0, Expected::Base)
        } else {
            error
        }
    })
}

/// The name of a ref or a tag that is all of `text`, which starts `offset` characters into
/// the revision.
fn ref_name(text: &str, offset: usize) -> Result<RefName, RevisionError> {
    RefName::new(text).map_err(|error| {
        let (byte, expected) = match error {
            InvalidRefName::Empty => (0, Expected::RefName),
            InvalidRefName::TooLong { .. } => (RefName::MAX_LEN, Expected::ShorterRefName),
            InvalidRefName::EmptyComponent { position } => (position, Expected::Part),
            InvalidRefName::LongComponent { position, .. } => (
                position + urd_engine::WorkspaceName::MAX_LEN,
                Expected::ShorterPart,
            ),
            InvalidRefName::Start { position } => (position, Expected::PartStart),
            InvalidRefName::Byte { position } => (position, Expected::NameChar),
            // At the second dot.
            InvalidRefName::DoubleDot { position } => (position + 1, Expected::NotSecondDot),
            // At the `.lock` that ends the part that starts at `position`.
            InvalidRefName::Lock { position } => {
                let end = text[position..]
                    .find('/')
                    .map_or(text.len(), |slash| position + slash);
                (end.saturating_sub(".lock".len()), Expected::NotLock)
            }
            InvalidRefName::TrailingDot => (text.len() - 1, Expected::NotTrailingDot),
        };
        refuse(offset + chars_before(text, byte), expected)
    })
}

/// The name of a source that is all of `text`, at the start of the revision.
fn source(text: &str) -> Result<SourceName, RevisionError> {
    SourceName::new(text).map_err(|error| {
        let (byte, expected) = match error {
            InvalidSourceName::Empty => return refuse(0, Expected::Source),
            InvalidSourceName::TooLong { .. } => (SourceName::MAX_LEN, Expected::ShorterSource),
            // `ref` and `tag` are read before a source's name: neither comes here.
            InvalidSourceName::Start | InvalidSourceName::Kept => (0, Expected::Source),
            InvalidSourceName::Byte { position } => (position, Expected::SourceChar),
        };
        match chars_before(text, byte) {
            // What starts the text is what a revision can start with.
            0 => refuse(0, Expected::Base),
            position => refuse(position, expected),
        }
    })
}

/// The start of an id of a source that is all of `text`, which starts `offset` characters
/// into the revision.
fn source_id(text: &str, offset: usize) -> Result<SourceIdPrefix, RevisionError> {
    let digits = text.bytes().take_while(u8::is_ascii_hexdigit).count();
    if digits < MIN_PREFIX_DIGITS {
        return Err(refuse(offset + digits, Expected::HexDigit));
    }
    if digits < text.len() {
        return Err(refuse(offset + digits, Expected::IdDigit));
    }
    if digits > SourceIdPrefix::MAX_DIGITS {
        return Err(refuse(
            offset + SourceIdPrefix::MAX_DIGITS,
            Expected::EndOfSourceId,
        ));
    }
    text.parse().map_err(|_| refuse(offset, Expected::IdDigit))
}

/// Parses the revision at the start of `chars`, and returns it with how many characters it
/// took.
fn revision_at_start(chars: &[char]) -> Result<(Revision, usize), RevisionError> {
    let (base, mut at) = if chars.first() == Some(&'@') {
        (Base::WorkingCopy, 1)
    } else {
        // No base holds `~` or `:`: the first of them ends it.
        let end = chars
            .iter()
            .position(|c| matches!(c, '~' | ':'))
            .unwrap_or(chars.len());
        let text: String = chars[..end].iter().collect();
        (base(&text)?, end)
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

/// Formats the base so that it parses back to itself: hex digits that are only an id in
/// upper case, the others as they are named.
impl fmt::Display for Base {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WorkingCopy => f.write_str("@"),
            Self::Prefix {
                prefix,
                also_name: true,
            } => write!(f, "{prefix}"),
            Self::Prefix {
                prefix,
                also_name: false,
            } => write!(f, "{}", prefix.to_string().to_ascii_uppercase()),
            Self::Name(name) => write!(f, "{name}"),
            Self::Ref(name) => write!(f, "ref#{name}"),
            Self::Tag(name) => write!(f, "tag#{name}"),
            Self::Mapped { source, id } => write!(f, "{source}#{id}"),
        }
    }
}

/// Formats the revision so that it parses back to itself: the base, then `~N` if `N` is
/// not zero.
impl fmt::Display for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.base)?;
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
