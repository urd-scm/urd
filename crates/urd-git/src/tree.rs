//! Trees: the entries of a directory.
//!
//! A tree is a list of entries, each
//!
//! ```text
//! <mode, in octal digits> <name>\0<the 20 bytes of an id>
//! ```
//!
//! with nothing between them and nothing around them. An empty tree has no bytes.
//!
//! # Reading
//!
//! [`entries`] reads the entries in the order of the bytes, one at a time, and copies
//! nothing: each [`Entry`] borrows its mode and its name from the input. The
//! [`write`](fn@write) of the entries read is the input again: an entry keeps the text of its
//! mode and its name as they were, and the bytes between them are those of the format. A
//! tree is refused only where git could not read it: a mode that is not octal digits, and
//! bytes that end inside an entry ([`TreeError`]). Everything else is read, and [`check`]
//! says what git would refuse or warn of.
//!
//! # Modes
//!
//! A mode is kept as its text, and means what git takes it to mean ([`Mode::kind`]): git
//! reads the digits as a number and looks at its type bits, and for a file, at the bit
//! that lets its owner run it.
//!
//! | Text | Meaning | Canonical |
//! |---|---|---|
//! | `40000` | a directory: the id is a tree's | yes |
//! | `100644` | a file | yes |
//! | `100755` | an executable file | yes |
//! | `120000` | a symbolic link: the blob is its target | yes |
//! | `160000` | a gitlink: a commit of another repository (a submodule) | yes |
//! | `100664`, `100600`, `100744`, any `100xxx` | a file, executable if the owner may run it (`0100`) | no |
//! | `040000`, `40755`, `120777`, `160644` | what their type bits say | no |
//! | anything else | unknown: [`Mode::kind`] is `None` | no |
//!
//! Git writes only the canonical modes; old histories hold others.
//!
//! # Git's order
//!
//! The entries of a tree are sorted by name, bytewise, where the name of a directory
//! compares as if it ended with `/` ([`order`]). So `a.b` comes before `a` when `a` is a
//! directory (`a.b` < `a/`), and after it when `a` is a file. As in git, only the byte after
//! the shorter of two names is compared to that `/`: two names that differ beyond it, which
//! needs a `/` inside a name, compare as equal.
//!
//! # What git refuses
//!
//! [`check`] gives what `git fsck --strict` refuses or warns of in a tree, each with the
//! index of its entry ([`Irregularity`]); a tree with none of these is **regular**. Where
//! fsck and `check` part: fsck reads only the last 16 bits of a mode, so that `1040000` is a
//! directory to it, where `check` reports a mode git does not write.
//!
//! # Building
//!
//! [`build`] writes the tree git would write of entries given in any order: sorted in
//! git's order, with canonical modes. It refuses what [`check`] would report in the result.
//! This is how the id of the tree git had is computed again from other data.

use std::cmp::Ordering;
use std::fmt;

use crate::oid::{Kind, Oid, SHA1_LEN};

/// One entry of a tree: a mode, a name and an id.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Entry<'a> {
    mode: &'a [u8],
    name: &'a [u8],
    oid: Oid,
}

impl<'a> Entry<'a> {
    /// The entry with this mode, this name and this id.
    ///
    /// # Errors
    ///
    /// [`EntryError::Mode`] if the mode is not one or more octal digits, and
    /// [`EntryError::Name`] if the name holds a NUL: the entry would not read back.
    pub fn new(mode: &'a [u8], name: &'a [u8], oid: Oid) -> Result<Self, EntryError> {
        if mode.is_empty() || !mode.iter().all(|b| matches!(b, b'0'..=b'7')) {
            return Err(EntryError::Mode);
        }
        if name.contains(&0) {
            return Err(EntryError::Name);
        }
        Ok(Self { mode, name, oid })
    }

    /// The mode.
    pub fn mode(&self) -> Mode<'a> {
        Mode(self.mode)
    }

    /// The name.
    pub fn name(&self) -> &'a [u8] {
        self.name
    }

    /// The id of what the entry holds.
    pub fn oid(&self) -> Oid {
        self.oid
    }

    /// Whether the entry is a directory, as git's order sees it.
    pub fn is_dir(&self) -> bool {
        self.mode().kind() == Some(EntryKind::Directory)
    }

    /// Appends the bytes of the entry to `out`.
    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self.mode);
        out.push(b' ');
        out.extend_from_slice(self.name);
        out.push(0);
        out.extend_from_slice(self.oid.as_bytes());
    }
}

impl fmt::Debug for Entry<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Entry({} {} {})",
            self.mode.escape_ascii(),
            self.name.escape_ascii(),
            self.oid
        )
    }
}

/// Why a mode and a name can't make an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryError {
    /// The mode is not one or more octal digits.
    Mode,
    /// The name holds a NUL, which ends a name in a tree.
    Name,
}

impl fmt::Display for EntryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Mode => "a mode is one or more octal digits",
            Self::Name => "a name in a tree holds no NUL",
        })
    }
}

impl std::error::Error for EntryError {}

/// The mode of an entry, as its text.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Mode<'a>(&'a [u8]);

impl<'a> Mode<'a> {
    /// The text of the mode.
    pub fn as_bytes(&self) -> &'a [u8] {
        self.0
    }

    /// What the mode means, as git reads it; `None` if it is unknown. See the
    /// [module documentation](self).
    pub fn kind(&self) -> Option<EntryKind> {
        // As git reads it: octal digits shifted into a number, which wraps, so that its
        // type bits and permission bits are those of the last digits.
        let value = self.0.iter().fold(0u32, |value, &digit| {
            value
                .wrapping_shl(3)
                .wrapping_add(u32::from(digit.wrapping_sub(b'0')))
        });
        match value & 0o170_000 {
            0o040_000 => Some(EntryKind::Directory),
            0o100_000 if value & 0o100 != 0 => Some(EntryKind::Executable),
            0o100_000 => Some(EntryKind::File),
            0o120_000 => Some(EntryKind::Symlink),
            0o160_000 => Some(EntryKind::Gitlink),
            _ => None,
        }
    }

    /// Whether the mode is one git writes: `40000`, `100644`, `100755`, `120000` or
    /// `160000`.
    pub fn is_canonical(&self) -> bool {
        self.kind().is_some_and(|kind| kind.mode() == self.0)
    }
}

impl fmt::Debug for Mode<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Mode({})", self.0.escape_ascii())
    }
}

/// What an entry of a tree is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EntryKind {
    /// A directory: the id is a tree's.
    Directory,
    /// A file that is not executable: the id is a blob's.
    File,
    /// An executable file: the id is a blob's.
    Executable,
    /// A symbolic link: the id is that of a blob holding its target.
    Symlink,
    /// A gitlink: the id is that of a commit of another repository, a submodule.
    Gitlink,
}

impl EntryKind {
    /// The canonical mode of this kind, the one git writes.
    pub const fn mode(self) -> &'static [u8] {
        match self {
            Self::Directory => b"40000",
            Self::File => b"100644",
            Self::Executable => b"100755",
            Self::Symlink => b"120000",
            Self::Gitlink => b"160000",
        }
    }

    /// The kind of the object an entry of this kind names.
    pub const fn object_kind(self) -> Kind {
        match self {
            Self::Directory => Kind::Tree,
            Self::File | Self::Executable | Self::Symlink => Kind::Blob,
            Self::Gitlink => Kind::Commit,
        }
    }
}

/// The entries of the tree whose bytes are `bytes`, in the order of the bytes.
///
/// The iteration stops after the first error.
pub fn entries(bytes: &[u8]) -> Entries<'_> {
    Entries {
        bytes,
        at: 0,
        failed: false,
    }
}

/// The entries of a tree, read one at a time: see [`entries`].
#[derive(Clone, Debug)]
pub struct Entries<'a> {
    bytes: &'a [u8],
    at: usize,
    failed: bool,
}

impl<'a> Entries<'a> {
    fn read(&mut self) -> Result<Entry<'a>, TreeError> {
        let bytes = self.bytes;
        let start = self.at;
        let truncated = TreeError::Truncated { at: start };
        // The mode: octal digits, to a space.
        let mut at = start;
        loop {
            match bytes.get(at) {
                None => return Err(truncated),
                Some(b' ') if at > start => break,
                Some(b'0'..=b'7') => at += 1,
                Some(_) => return Err(TreeError::Mode { at }),
            }
        }
        let mode = &bytes[start..at];
        // The name, to a NUL.
        let name_start = at + 1;
        let name_len = bytes[name_start..]
            .iter()
            .position(|&b| b == 0)
            .ok_or(truncated)?;
        let name = &bytes[name_start..name_start + name_len];
        // The id.
        let id_start = name_start + name_len + 1;
        let id: [u8; SHA1_LEN] = bytes
            .get(id_start..id_start + SHA1_LEN)
            .and_then(|id| id.try_into().ok())
            .ok_or(truncated)?;
        self.at = id_start + SHA1_LEN;
        Ok(Entry {
            mode,
            name,
            oid: Oid::from_sha1(id),
        })
    }
}

impl<'a> Iterator for Entries<'a> {
    type Item = Result<Entry<'a>, TreeError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.at == self.bytes.len() {
            return None;
        }
        let entry = self.read();
        self.failed = entry.is_err();
        Some(entry)
    }
}

impl std::iter::FusedIterator for Entries<'_> {}

/// All the entries of the tree whose bytes are `bytes`, in the order of the bytes.
///
/// # Errors
///
/// The first [`TreeError`].
pub fn parse(bytes: &[u8]) -> Result<Vec<Entry<'_>>, TreeError> {
    entries(bytes).collect()
}

/// The bytes of the tree of these entries, in this order.
pub fn write(entries: &[Entry<'_>]) -> Vec<u8> {
    let len = entries
        .iter()
        .map(|e| e.mode.len() + e.name.len() + 2 + SHA1_LEN)
        .sum();
    let mut out = Vec::with_capacity(len);
    for entry in entries {
        entry.write(&mut out);
    }
    out
}

/// Why bytes are not a tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeError {
    /// The mode of an entry is empty, or holds a byte that is not an octal digit.
    Mode {
        /// The offset of that byte, or of the space that ends an empty mode.
        at: usize,
    },
    /// The bytes end inside the entry that starts at `at`.
    Truncated {
        /// The offset of the entry.
        at: usize,
    },
}

impl fmt::Display for TreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mode { at } => write!(f, "not an octal digit of a mode at byte {at}"),
            Self::Truncated { at } => write!(f, "the tree ends inside the entry at byte {at}"),
        }
    }
}

impl std::error::Error for TreeError {}

/// Git's order of two entries. See the [module documentation](self).
pub fn order(a: &Entry<'_>, b: &Entry<'_>) -> Ordering {
    compare(a.name, a.is_dir(), b.name, b.is_dir())
}

/// Git's order of two names, each of a directory or not.
pub fn compare(a: &[u8], a_is_dir: bool, b: &[u8], b_is_dir: bool) -> Ordering {
    let common = a.len().min(b.len());
    a[..common].cmp(&b[..common]).then_with(|| {
        // The next byte, or `/` after the name of a directory; the end comes first.
        let next = |name: &[u8], is_dir: bool| {
            name.get(common).copied().or_else(|| is_dir.then_some(b'/'))
        };
        next(a, a_is_dir).cmp(&next(b, b_is_dir))
    })
}

/// Something in a tree that git refuses or warns of, with the index of the entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Irregularity {
    /// The entry does not come after the one before it in git's order.
    Unordered {
        /// The index of the entry.
        index: usize,
    },
    /// The entry has the name of an earlier one, a file and a directory included.
    Duplicate {
        /// The index of the entry.
        index: usize,
    },
    /// The name is empty.
    EmptyName {
        /// The index of the entry.
        index: usize,
    },
    /// The name holds a `/`.
    Slash {
        /// The index of the entry.
        index: usize,
    },
    /// The name is `.`.
    Dot {
        /// The index of the entry.
        index: usize,
    },
    /// The name is `..`.
    DotDot {
        /// The index of the entry.
        index: usize,
    },
    /// The name is `.git` as some file system sees it: in any case, followed by dots or
    /// spaces, as the short name `git~1`, or with characters that macOS ignores in it.
    DotGit {
        /// The index of the entry.
        index: usize,
    },
    /// The mode means something, and is not the mode git writes for it.
    NonCanonicalMode {
        /// The index of the entry.
        index: usize,
    },
    /// The mode means nothing git knows.
    UnknownMode {
        /// The index of the entry.
        index: usize,
    },
    /// The id is the null id, which no object has.
    NullId {
        /// The index of the entry.
        index: usize,
    },
    /// The name is longer than [`MAX_NAME_LEN`] bytes.
    LongName {
        /// The index of the entry.
        index: usize,
    },
    /// A symbolic link named `.gitmodules`, `.gitattributes`, `.gitignore` or `.mailmap`,
    /// as some file system sees the name: git reads these files from the tree, never
    /// through a link.
    SpecialSymlink {
        /// The index of the entry.
        index: usize,
    },
}

/// The longest name git takes without a warning, in bytes.
pub const MAX_NAME_LEN: usize = 4096;

impl Irregularity {
    /// The index of the entry.
    pub fn index(&self) -> usize {
        match *self {
            Self::Unordered { index }
            | Self::Duplicate { index }
            | Self::EmptyName { index }
            | Self::Slash { index }
            | Self::Dot { index }
            | Self::DotDot { index }
            | Self::DotGit { index }
            | Self::NonCanonicalMode { index }
            | Self::UnknownMode { index }
            | Self::NullId { index }
            | Self::LongName { index }
            | Self::SpecialSymlink { index } => index,
        }
    }
}

impl fmt::Display for Irregularity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self {
            Self::Unordered { .. } => "is out of git's order",
            Self::Duplicate { .. } => "has the name of an earlier entry",
            Self::EmptyName { .. } => "has an empty name",
            Self::Slash { .. } => "has a name with a slash",
            Self::Dot { .. } => "is named `.`",
            Self::DotDot { .. } => "is named `..`",
            Self::DotGit { .. } => "is named `.git`",
            Self::NonCanonicalMode { .. } => "has a mode git does not write",
            Self::UnknownMode { .. } => "has an unknown mode",
            Self::NullId { .. } => "holds the null id",
            Self::LongName { .. } => "has a name too long",
            Self::SpecialSymlink { .. } => "is a link where git reads a file of its own",
        };
        write!(f, "the entry at index {} {what}", self.index())
    }
}

/// What git refuses or warns of in a tree of these entries, in the order of the entries.
/// Empty when the tree is **regular**.
pub fn check(entries: &[Entry<'_>]) -> Vec<Irregularity> {
    // The entries that have the name of an earlier one, in order: sorted by name then by
    // index, each but the first of a name.
    let mut by_name: Vec<(&[u8], usize)> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.name, index))
        .collect();
    by_name.sort_unstable();
    let mut duplicates: Vec<usize> = by_name
        .windows(2)
        .filter(|pair| pair[0].0 == pair[1].0)
        .map(|pair| pair[1].1)
        .collect();
    duplicates.sort_unstable();
    let mut duplicates = duplicates.into_iter().peekable();

    let mut found = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let name = entry.name;
        if let Some(before) = index.checked_sub(1).map(|i| &entries[i])
            && before.name != name
            && order(before, entry) != Ordering::Less
        {
            found.push(Irregularity::Unordered { index });
        }
        if duplicates.next_if_eq(&index).is_some() {
            found.push(Irregularity::Duplicate { index });
        }
        if name.is_empty() {
            found.push(Irregularity::EmptyName { index });
        }
        if name.contains(&b'/') {
            found.push(Irregularity::Slash { index });
        }
        match name {
            b"." => found.push(Irregularity::Dot { index }),
            b".." => found.push(Irregularity::DotDot { index }),
            // Windows takes a `\` for a separator: any part of the name may be `.git`.
            _ if is_hfs_dot(name, b"git") || name.split(|&b| b == b'\\').any(is_ntfs_dot_git) => {
                found.push(Irregularity::DotGit { index });
            }
            _ => {}
        }
        if name.len() > MAX_NAME_LEN {
            found.push(Irregularity::LongName { index });
        }
        let kind = entry.mode().kind();
        match kind {
            None => found.push(Irregularity::UnknownMode { index }),
            Some(kind) if kind.mode() != entry.mode => {
                found.push(Irregularity::NonCanonicalMode { index });
            }
            Some(_) => {}
        }
        if kind == Some(EntryKind::Symlink) && is_special_file(name) {
            found.push(Irregularity::SpecialSymlink { index });
        }
        if entry.oid.is_null() {
            found.push(Irregularity::NullId { index });
        }
    }
    found
}

/// The files git reads from a tree, without their dot, each with the start of the short
/// name Windows may give it when its first six letters do not tell it apart.
const SPECIAL_FILES: [(&[u8], &[u8]); 4] = [
    (b"gitmodules", b"gi7eba"),
    (b"gitattributes", b"gi7d29"),
    (b"gitignore", b"gi250a"),
    (b"mailmap", b"maba30"),
];

/// Whether some file system would take `name` for one of the files git reads from a tree.
/// As in git, what follows a `\` is looked at too, for `.gitmodules` on Windows.
fn is_special_file(name: &[u8]) -> bool {
    let mut after_backslashes = name
        .iter()
        .enumerate()
        .filter(|&(_, &b)| b == b'\\')
        .map(|(i, _)| &name[i + 1..]);
    SPECIAL_FILES
        .iter()
        .any(|&(file, short)| is_hfs_dot(name, file) || is_ntfs_dot(name, file, short))
        || after_backslashes.any(|rest| is_ntfs_dot(rest, b"gitmodules", b"gi7eba"))
}

/// Whether macOS would take `name` for `.` and `word` (lower-case letters): its file system
/// ignores some characters and folds case. Bytes that are not UTF-8 after the word count as
/// its end, as in git.
fn is_hfs_dot(name: &[u8], word: &[u8]) -> bool {
    let mut chars = HfsChars(name);
    if chars.next() != Some(Some('.')) {
        return false;
    }
    for &expected in word {
        match chars.next() {
            Some(Some(c)) if c.to_ascii_lowercase() == char::from(expected) => {}
            _ => return false,
        }
    }
    matches!(chars.next(), None | Some(None | Some('/')))
}

/// The characters of a name that macOS does not ignore: `Some(None)` for bytes that are not
/// UTF-8, where the reading stops.
struct HfsChars<'a>(&'a [u8]);

impl Iterator for HfsChars<'_> {
    type Item = Option<char>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let first = *self.0.first()?;
            let len = match first {
                0x00..=0x7f => 1,
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => 0,
            };
            let Some(c) = self
                .0
                .get(..len)
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .and_then(|s| s.chars().next())
                // Git takes these two for bytes that are not UTF-8 too.
                .filter(|c| !matches!(c, '\u{fffe}' | '\u{ffff}'))
            else {
                self.0 = &[];
                return Some(None);
            };
            self.0 = &self.0[len..];
            let ignored = matches!(
                u32::from(c),
                0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff
            );
            if !ignored {
                return Some(Some(c));
            }
        }
    }
}

/// Whether Windows would take `name` for `.git`: `.git` or its short name `git~1`, in any
/// case, followed by spaces and dots only, up to the end, a separator or a `:`.
fn is_ntfs_dot_git(name: &[u8]) -> bool {
    let rest = if let Some(rest) = strip_prefix_ignore_case(name, b".git") {
        rest
    } else if let Some(rest) = strip_prefix_ignore_case(name, b"git~1") {
        rest
    } else {
        return false;
    };
    for &byte in rest {
        match byte {
            b'/' | b'\\' | b':' => return true,
            b'.' | b' ' => {}
            _ => return false,
        }
    }
    true
}

/// Whether Windows would take `name` for `.` and `word` (lower-case letters, six at least):
/// in any case, or as a short name, the first six letters and `~1` to `~4`, or `short` (the
/// start of the short name Windows makes when those clash) with a `~` and digits, eight
/// characters in all; then spaces and dots only, up to the end or a `:`.
fn is_ntfs_dot(name: &[u8], word: &[u8], short: &[u8]) -> bool {
    let only_spaces_and_dots = |rest: &[u8]| {
        rest.iter()
            .position(|&b| b != b' ' && b != b'.')
            .is_none_or(|i| rest[i] == b':')
    };
    if let Some(rest) = name.strip_prefix(b".")
        && let Some(rest) = strip_prefix_ignore_case(rest, word)
    {
        return only_spaces_and_dots(rest);
    }
    if let Some(rest) = strip_prefix_ignore_case(name, &word[..6])
        && let [b'~', b'1'..=b'4', rest @ ..] = rest
    {
        return only_spaces_and_dots(rest);
    }
    // The short name of the fall-back: up to six characters of `short`, a `~`, a digit
    // from 1, then digits, eight characters in all.
    let Some(tilde) = name.iter().take(7).position(|&b| b == b'~') else {
        return false;
    };
    let head = &name[..tilde];
    let starts = head
        .iter()
        .zip(short)
        .all(|(&b, &s)| b.to_ascii_lowercase() == s);
    let tail = name.get(tilde + 1..8);
    match tail {
        Some([b'1'..=b'9', digits @ ..]) if starts && digits.iter().all(u8::is_ascii_digit) => {
            only_spaces_and_dots(&name[8..])
        }
        _ => false,
    }
}

fn strip_prefix_ignore_case<'n>(name: &'n [u8], prefix: &[u8]) -> Option<&'n [u8]> {
    let head = name.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then_some(&name[prefix.len()..])
}

/// The bytes of the tree of these entries, as git writes it: in git's order, with the
/// canonical mode of each kind.
///
/// # Errors
///
/// [`BuildError::Nul`] if a name holds a NUL, and [`BuildError::Irregular`] with the first
/// thing [`check`] reports in the tree: two entries of one name, a name git refuses or warns
/// of (a link named as a file git reads too), the null id.
pub fn build<N: AsRef<[u8]>>(
    entries: impl IntoIterator<Item = (EntryKind, N, Oid)>,
) -> Result<Vec<u8>, BuildError> {
    let given: Vec<(EntryKind, N, Oid)> = entries.into_iter().collect();
    let mut sorted = Vec::with_capacity(given.len());
    for (kind, name, oid) in &given {
        let name = name.as_ref();
        if name.contains(&0) {
            return Err(BuildError::Nul {
                name: name.to_vec(),
            });
        }
        sorted.push(Entry {
            mode: kind.mode(),
            name,
            oid: *oid,
        });
    }
    // Git's order is not a total order when a name holds a `/`, and a sort may panic on
    // such an order. This one is total, and the same as git's wherever git's tells two
    // entries apart: the bytes of the name, then a `/` for a directory. A `/` in a name is
    // refused below anyway.
    sorted.sort_by(|a, b| sort_key(a).cmp(sort_key(b)));
    if let Some(&irregularity) = check(&sorted).first() {
        return Err(BuildError::Irregular {
            name: sorted[irregularity.index()].name.to_vec(),
            irregularity,
        });
    }
    Ok(write(&sorted))
}

/// The bytes of the name of an entry, then a `/` if it is a directory.
fn sort_key<'e>(entry: &Entry<'e>) -> impl Iterator<Item = &'e u8> {
    let slash: &'static [u8] = if entry.is_dir() { b"/" } else { b"" };
    entry.name.iter().chain(slash)
}

/// Why entries can't make a regular tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildError {
    /// A name holds a NUL, which ends a name in a tree.
    Nul {
        /// The name.
        name: Vec<u8>,
    },
    /// The tree would not be regular: the first thing [`check`] reports in it (its index is
    /// in the sorted tree), and the name of that entry.
    Irregular {
        /// The name of the entry.
        name: Vec<u8>,
        /// What is wrong.
        irregularity: Irregularity,
    },
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nul { name } => write!(f, "the name {} holds a NUL", name.escape_ascii()),
            Self::Irregular { name, irregularity } => {
                write!(f, "{irregularity}: {}", name.escape_ascii())
            }
        }
    }
}

impl std::error::Error for BuildError {}
