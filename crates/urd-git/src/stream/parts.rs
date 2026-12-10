//! The parts of commands: each checked when it is made, so that whatever is written reads
//! back as the same part, and git takes it.

use std::fmt;
use std::num::NonZeroU64;

use crate::oid::Oid;
use crate::tree::EntryKind;

/// A mark: a number from 1 that names an object in later commands, written `:<number>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Mark(NonZeroU64);

impl Mark {
    /// The mark of this number, if it is not 0, which git keeps for "no mark".
    pub const fn new(number: u64) -> Option<Self> {
        match NonZeroU64::new(number) {
            Some(number) => Some(Self(number)),
            None => None,
        }
    }

    /// The number.
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

/// Formats the mark as the stream writes it: `:` then the number.
impl fmt::Display for Mark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, ":{}", self.0)
    }
}

/// Text in a line of the stream: bytes with no line feed, which would end the line, and no
/// NUL, at which git stops reading a line's text.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Text(Vec<u8>);

impl Text {
    /// The text of these bytes.
    ///
    /// # Errors
    ///
    /// [`PartError::Text`] at the first line feed or NUL.
    pub fn new(bytes: impl Into<Vec<u8>>) -> Result<Self, PartError> {
        let bytes = bytes.into();
        check_text(&bytes).map_err(|at| PartError::Text { at })?;
        Ok(Self(bytes))
    }

    /// The bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The bytes, owned.
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Text({})", self.0.escape_ascii())
    }
}

/// The name of a branch or a tag, as `git check-ref-format --allow-onelevel` takes it.
///
/// None of its slash-separated components is empty, starts with `.` or ends with `.lock`; it
/// holds no `..`, no `@{`, no control byte, no space and none of `: ? [ \ ^ ~ *`; it does
/// not end with `.` and is not `@`. (A tag's name is the part after `refs/tags/`.)
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RefName(Vec<u8>);

impl RefName {
    /// The name of these bytes.
    ///
    /// # Errors
    ///
    /// [`PartError::RefName`] where git would refuse it: at the byte that is wrong, or at the
    /// start of the component that is.
    pub fn new(bytes: impl Into<Vec<u8>>) -> Result<Self, PartError> {
        let bytes = bytes.into();
        check_ref_name(&bytes).map_err(|at| PartError::RefName { at })?;
        Ok(Self(bytes))
    }

    /// The bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for RefName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RefName({})", self.0.escape_ascii())
    }
}

/// The path of a file or a directory in a commit's tree: bytes, not text.
///
/// It is in the canonical form git's documentation of the stream asks for: not empty, no
/// NUL, and between its slashes no component that is empty (so no `/` at either end), `.` or
/// `..`. It may hold any other byte, a line feed included: the writer quotes what needs it.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Path(Vec<u8>);

impl Path {
    /// The path of these bytes.
    ///
    /// # Errors
    ///
    /// [`PartError::Path`] at a NUL, or at the start of a component that is empty, `.` or
    /// `..`; at 0 for the empty path.
    pub fn new(bytes: impl Into<Vec<u8>>) -> Result<Self, PartError> {
        let bytes = bytes.into();
        check_path(&bytes).map_err(|at| PartError::Path { at })?;
        Ok(Self(bytes))
    }

    /// The bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Path({})", self.0.escape_ascii())
    }
}

/// A name for a commit other than a mark or a full id: a branch, a reference, or any
/// expression git resolves (`refs/heads/main^0`, an abbreviated id). Kept as written.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Revision(Vec<u8>);

impl Revision {
    /// The revision of these bytes.
    ///
    /// # Errors
    ///
    /// [`PartError::Revision`] if it is empty (at 0), holds a line feed or a NUL (at that
    /// byte), or would be read back as something else: a mark (it starts with `:`) or a full
    /// id (forty hexadecimal digits), at 0.
    pub fn new(bytes: impl Into<Vec<u8>>) -> Result<Self, PartError> {
        let bytes = bytes.into();
        check_revision(&bytes).map_err(|at| PartError::Revision { at })?;
        Ok(Self(bytes))
    }

    /// The bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Revision({})", self.0.escape_ascii())
    }
}

/// What a commit's `from` or `merge`, a tag's `from`, a note or an alias names: kept as the
/// kind of name it was.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CommitIsh {
    /// A mark set earlier in the stream.
    Mark(Mark),
    /// A full id, forty hexadecimal digits (written in lower case).
    Id(Oid),
    /// Any other name.
    Revision(Revision),
}

/// The contents of a file or a note: a mark, a full id, or the data that follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DataRef {
    /// A blob marked earlier in the stream (or, for a directory, a tree).
    Mark(Mark),
    /// The full id of an object that exists.
    Id(Oid),
    /// `inline`: the data that follows the command.
    Inline,
}

/// An `M`: a file, a link, a gitlink or a directory set at a path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Modify {
    mode: EntryKind,
    data: DataRef,
    path: Path,
}

impl Modify {
    /// The command that sets `path` to `data` as an entry of kind `mode`.
    ///
    /// # Errors
    ///
    /// [`PartError::Inline`] for a gitlink or a directory given inline: git takes only a
    /// mark or an id for them.
    pub fn new(mode: EntryKind, data: DataRef, path: Path) -> Result<Self, PartError> {
        if data == DataRef::Inline && matches!(mode, EntryKind::Gitlink | EntryKind::Directory) {
            return Err(PartError::Inline);
        }
        Ok(Self { mode, data, path })
    }

    /// What the path becomes: a file, an executable file, a link, a gitlink or a directory.
    pub fn mode(&self) -> EntryKind {
        self.mode
    }

    /// Its contents.
    pub fn data(&self) -> DataRef {
        self.data
    }

    /// The path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The date formats a stream may declare with `feature date-format=<name>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DateFormat {
    /// `raw`, the default: seconds since the Unix epoch (a `-` before them or not), a space,
    /// and a zone, `+` or `-` then digits whose number is at most 1400.
    #[default]
    Raw,
    /// `raw-permissive`: as `raw`, with a zone of any number.
    RawPermissive,
    /// `rfc2822`: a date as an email gives it, which git parses. Not checked here.
    Rfc2822,
    /// `now`: the word `now`, for git to put the time of the import.
    Now,
}

impl DateFormat {
    /// The format of this name, if there is one.
    pub fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"raw" => Some(Self::Raw),
            b"raw-permissive" => Some(Self::RawPermissive),
            b"rfc2822" => Some(Self::Rfc2822),
            b"now" => Some(Self::Now),
            _ => None,
        }
    }

    /// The name of the format.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::RawPermissive => "raw-permissive",
            Self::Rfc2822 => "rfc2822",
            Self::Now => "now",
        }
    }

    /// Checks that `date` is a date of this format, as git checks it.
    ///
    /// # Errors
    ///
    /// [`PartError::Date`] at the first byte that is wrong, or at the length of the date if
    /// it ends too soon.
    pub fn check(self, date: &[u8]) -> Result<(), PartError> {
        let wrong = |at| Err(PartError::Date { at });
        match self {
            Self::Raw => raw_date(date, MAX_RAW_ZONE).map(|_| ()).or_else(wrong),
            Self::RawPermissive => raw_date(date, u64::MAX).map(|_| ()).or_else(wrong),
            Self::Rfc2822 if date.is_empty() => wrong(0),
            Self::Rfc2822 => check_text(date).or_else(wrong),
            Self::Now if date == b"now" => Ok(()),
            Self::Now => wrong(0),
        }
    }
}

/// The largest number of a zone that git takes in a raw date.
const MAX_RAW_ZONE: u64 = 1400;

/// Reads a raw date: a `-` or not, digits, a space, `+` or `-`, digits to the end, each
/// number fitting a `u64` (as git's `strtoul` on a 64-bit system), the zone's at most
/// `max_zone`. Gives the seconds (with their sign) and the offset of the zone, or the
/// offset of what is wrong: of a byte, of the end, or of a number too large.
fn raw_date(date: &[u8], max_zone: u64) -> Result<(i128, usize), usize> {
    let negative = date.first() == Some(&b'-');
    let digits_start = usize::from(negative);
    let (seconds, at) = digits(date, digits_start).ok_or(0usize)?;
    if at == digits_start {
        return Err(at);
    }
    if date.get(at) != Some(&b' ') {
        return Err(at);
    }
    let zone = at + 1;
    if !matches!(date.get(zone), Some(b'+' | b'-')) {
        return Err(zone);
    }
    let (minutes, end) = digits(date, zone + 1).ok_or(zone)?;
    if end == zone + 1 {
        return Err(end);
    }
    if end != date.len() {
        return Err(end);
    }
    if minutes > max_zone {
        return Err(zone);
    }
    let seconds = i128::from(seconds);
    Ok((if negative { -seconds } else { seconds }, zone))
}

/// The number of the decimal digits from `start` on, and the offset after them; `None` if
/// it does not fit a `u64`.
pub(super) fn digits(bytes: &[u8], start: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut at = start;
    while let Some(&digit @ b'0'..=b'9') = bytes.get(at) {
        value = value
            .checked_mul(10)?
            .checked_add(u64::from(digit - b'0'))?;
        at += 1;
    }
    Some((value, at))
}

/// A person, with the time of what they did: the `author`, `committer` or `tagger` line.
///
/// ```text
/// author A U Thor <a@x> 1700000000 +0100
/// committer <c@x> 1700000000 +0000        (no name)
/// ```
///
/// The name is optional, and differs from an empty name (`committer  <c@x> …`, with two
/// spaces) though git makes the same commit of both. The date is kept as written, in the
/// date format of the stream.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Ident {
    name: Option<Vec<u8>>,
    email: Vec<u8>,
    date: Vec<u8>,
}

impl Ident {
    /// The person of this name, email and date, the date in the date format `format`.
    ///
    /// # Errors
    ///
    /// [`PartError::Name`] or [`PartError::Email`] at a `<`, a `>`, a line feed or a NUL in
    /// them, and [`PartError::Date`] if the date is not one of `format`.
    pub fn new(
        name: Option<&[u8]>,
        email: &[u8],
        date: &[u8],
        format: DateFormat,
    ) -> Result<Self, PartError> {
        // Neither holds the bytes that end it, nor what ends the line or its text.
        let stray = |part: &[u8]| {
            part.iter()
                .position(|b| matches!(b, b'<' | b'>' | b'\n' | b'\0'))
        };
        if let Some(at) = name.and_then(stray) {
            return Err(PartError::Name { at });
        }
        if let Some(at) = stray(email) {
            return Err(PartError::Email { at });
        }
        format.check(date)?;
        Ok(Self {
            name: name.map(<[u8]>::to_vec),
            email: email.to_vec(),
            date: date.to_vec(),
        })
    }

    /// The name, if there is one.
    pub fn name(&self) -> Option<&[u8]> {
        self.name.as_deref()
    }

    /// The email, without its `<` and `>`.
    pub fn email(&self) -> &[u8] {
        &self.email
    }

    /// The date, as written.
    pub fn date(&self) -> &[u8] {
        &self.date
    }

    /// The seconds since the Unix epoch and the text of the zone, if the date is a raw one
    /// and the seconds fit an `i64`.
    pub fn raw_date(&self) -> Option<(i64, &[u8])> {
        let (seconds, zone) = raw_date(&self.date, u64::MAX).ok()?;
        Some((i64::try_from(seconds).ok()?, &self.date[zone..]))
    }
}

impl fmt::Debug for Ident {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = self
            .name
            .as_ref()
            .map_or_else(String::new, |name| format!("{} ", name.escape_ascii()));
        write!(
            f,
            "Ident({name}<{}> {})",
            self.email.escape_ascii(),
            self.date.escape_ascii()
        )
    }
}

/// A data held whole: a message or a signature.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Data {
    /// The bytes.
    pub bytes: Vec<u8>,
    /// Whether the optional line feed follows the bytes. It is not part of them.
    pub line_feed: bool,
}

impl fmt::Debug for Data {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Data({}{})",
            self.bytes.escape_ascii(),
            if self.line_feed { ", line feed" } else { "" }
        )
    }
}

/// The object format of the commit a signature signs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HashAlgorithm {
    /// `sha1`: the signature is in the `gpgsig` header.
    Sha1,
    /// `sha256`: the signature is in the `gpgsig-sha256` header.
    Sha256,
}

impl HashAlgorithm {
    /// The name the stream gives it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
        }
    }
}

/// The kind of a signature, as the stream names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SignatureFormat {
    /// `openpgp`.
    OpenPgp,
    /// `x509`.
    X509,
    /// `ssh`.
    Ssh,
    /// `unknown`.
    Unknown,
}

impl SignatureFormat {
    /// The name the stream gives it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::OpenPgp => "openpgp",
            Self::X509 => "x509",
            Self::Ssh => "ssh",
            Self::Unknown => "unknown",
        }
    }
}

/// A `gpgsig` of a commit: `gpgsig <algorithm> <format>`, then the signature as a data.
///
/// The first form git wrote (2.50) has no format: `gpgsig sha1`. It is read, and written back
/// as it was; git reads only the form with a format since 2.51.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Signature {
    /// The object format of the commit it signs.
    pub algorithm: HashAlgorithm,
    /// The kind of signature, which the first form did not say.
    pub format: Option<SignatureFormat>,
    /// The signature.
    pub data: Data,
}

/// A `feature`: its name, and the argument after `=` if there is one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Feature {
    name: Text,
    argument: Option<Text>,
}

impl Feature {
    /// The feature of this name and argument.
    ///
    /// # Errors
    ///
    /// [`PartError::Text`] for a line feed or a NUL in either, and [`PartError::Feature`]
    /// for an empty name or a `=` in it (at that byte), or for a `date-format` whose argument
    /// is not a [`DateFormat`] (at 0).
    pub fn new(name: &[u8], argument: Option<&[u8]>) -> Result<Self, PartError> {
        let feature = Self {
            name: Text::new(name)?,
            argument: argument.map(Text::new).transpose()?,
        };
        if name.is_empty() {
            return Err(PartError::Feature { at: 0 });
        }
        if let Some(at) = name.iter().position(|&b| b == b'=') {
            return Err(PartError::Feature { at });
        }
        if name == DATE_FORMAT && feature.date_format().is_none() {
            return Err(PartError::Feature { at: 0 });
        }
        Ok(feature)
    }

    /// The name.
    pub fn name(&self) -> &[u8] {
        self.name.as_bytes()
    }

    /// The argument, after `=`.
    pub fn argument(&self) -> Option<&[u8]> {
        self.argument.as_ref().map(Text::as_bytes)
    }

    /// The date format this feature declares, if it is `date-format`.
    pub fn date_format(&self) -> Option<DateFormat> {
        if self.name() != DATE_FORMAT {
            return None;
        }
        DateFormat::from_name(self.argument()?)
    }
}

/// The name of the feature that declares the date format.
const DATE_FORMAT: &[u8] = b"date-format";

/// Why bytes can't be a part of a command: the stream could not carry them, git would refuse
/// them, or they would be read back as another part. Each says where, an offset in the bytes
/// of the part.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PartError {
    /// Text with a line feed or a NUL.
    Text {
        /// The offset of the byte.
        at: usize,
    },
    /// A path that is empty, holds a NUL, or has a component that is empty, `.` or `..`.
    Path {
        /// The offset of the NUL or of the component.
        at: usize,
    },
    /// A name of a branch or a tag that git refuses.
    RefName {
        /// The offset of the byte, or of the component, that is wrong.
        at: usize,
    },
    /// A revision that is empty, holds a line feed or a NUL, or reads as a mark or an id.
    Revision {
        /// The offset of the byte that is wrong, or 0.
        at: usize,
    },
    /// A name of a person with a `<`, a `>`, a line feed or a NUL, or not followed by a
    /// space and `<`.
    Name {
        /// The offset of the byte.
        at: usize,
    },
    /// An email with a `<`, a line feed or a NUL, or not ended by `>` and a space.
    Email {
        /// The offset of the byte, or the length of the email.
        at: usize,
    },
    /// A date that is not of the stream's date format.
    Date {
        /// The offset of the byte that is wrong, or the length of the date.
        at: usize,
    },
    /// A feature with an empty name or a `=` in it, or a `date-format` that is not one.
    Feature {
        /// The offset of the byte, or 0.
        at: usize,
    },
    /// A gitlink or a directory given inline.
    Inline,
}

impl fmt::Display for PartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (part, at) = match *self {
            Self::Text { at } => ("text", at),
            Self::Path { at } => ("path", at),
            Self::RefName { at } => ("name of a branch or a tag", at),
            Self::Revision { at } => ("name of a commit", at),
            Self::Name { at } => ("name of a person", at),
            Self::Email { at } => ("email", at),
            Self::Date { at } => ("date", at),
            Self::Feature { at } => ("feature", at),
            Self::Inline => {
                return f.write_str("a gitlink or a directory can't be given inline");
            }
        };
        write!(f, "bad {part} at byte {at}")
    }
}

impl std::error::Error for PartError {}

/// The offset of the first line feed or NUL, if there is one.
pub(super) fn check_text(bytes: &[u8]) -> Result<(), usize> {
    match bytes.iter().position(|&b| b == b'\n' || b == 0) {
        Some(at) => Err(at),
        None => Ok(()),
    }
}

/// Where git's `check_refname_format`, one level allowed, refuses a name.
fn check_ref_name(name: &[u8]) -> Result<(), usize> {
    if name.is_empty() || name == b"@" {
        return Err(0);
    }
    let mut start = 0;
    for component in name.split(|&b| b == b'/') {
        if component.is_empty() || component[0] == b'.' {
            return Err(start);
        }
        if component.ends_with(b".lock") {
            return Err(start + component.len() - b".lock".len());
        }
        let mut last = 0;
        for (i, &byte) in component.iter().enumerate() {
            match byte {
                0..=0x1f | 0x7f | b' ' | b':' | b'?' | b'[' | b'\\' | b'^' | b'~' | b'*' => {
                    return Err(start + i);
                }
                b'.' if last == b'.' => return Err(start + i - 1),
                b'{' if last == b'@' => return Err(start + i - 1),
                _ => {}
            }
            last = byte;
        }
        start += component.len() + 1;
    }
    if name.ends_with(b".") {
        return Err(name.len() - 1);
    }
    Ok(())
}

/// Where a path is not in canonical form: at a NUL, or at the start of a component that is
/// empty, `.` or `..`.
fn check_path(path: &[u8]) -> Result<(), usize> {
    if let Some(at) = path.iter().position(|&b| b == 0) {
        return Err(at);
    }
    let mut start = 0;
    for component in path.split(|&b| b == b'/') {
        if matches!(component, b"" | b"." | b"..") {
            return Err(start);
        }
        start += component.len() + 1;
    }
    Ok(())
}

/// Where a revision is wrong: empty, or read back as a mark or a full id, at 0; at a line
/// feed or a NUL.
fn check_revision(text: &[u8]) -> Result<(), usize> {
    if text.is_empty() || text[0] == b':' || is_full_id(text) {
        return Err(0);
    }
    check_text(text)
}

/// Whether `text` is forty hexadecimal digits, of either case: what the reader takes for a
/// full id.
pub(super) fn is_full_id(text: &[u8]) -> bool {
    text.len() == 40 && text.iter().all(u8::is_ascii_hexdigit)
}
