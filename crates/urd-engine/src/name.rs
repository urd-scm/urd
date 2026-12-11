//! The names of workspaces, of refs and tags, and of the sources of an import, and the ids
//! a source gives its commits.

use std::fmt;
use std::str::FromStr;

/// The name of a workspace: 1 to [`MAX_LEN`](Self::MAX_LEN) bytes of lowercase ASCII
/// letters, digits, `.`, `_` and `-`, starting with a letter or a digit.
///
/// The rule keeps a name safe in a key of the metadata store (no `/`, which separates the
/// parts of a key), in a file name on every system (no upper case, which two systems out
/// of three fold), and on a command line (nothing a shell or an option parser reads).
///
/// ```
/// use urd_engine::{InvalidWorkspaceName, WorkspaceName};
///
/// assert_eq!(WorkspaceName::new("fix-42")?.as_str(), "fix-42");
/// assert_eq!(WorkspaceName::new("-x"), Err(InvalidWorkspaceName::Start));
/// # Ok::<(), InvalidWorkspaceName>(())
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceName(String);

/// Why a string is not a [`WorkspaceName`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InvalidWorkspaceName {
    /// The name is empty.
    Empty,
    /// The name is longer than [`WorkspaceName::MAX_LEN`] bytes.
    TooLong {
        /// Its length, in bytes.
        len: usize,
    },
    /// The name starts with `.`, `_` or `-`.
    Start,
    /// The byte at `position` is not a lowercase ASCII letter, a digit, `.`, `_` or `-`.
    Byte {
        /// Where it is, in bytes from the start.
        position: usize,
    },
}

impl WorkspaceName {
    /// The longest name, in bytes.
    pub const MAX_LEN: usize = 64;

    /// The name of the workspace every repository starts with.
    pub const DEFAULT: &'static str = "default";

    /// Checks `name` against the rule.
    ///
    /// # Errors
    ///
    /// The first rule broken: emptiness, then the length, then each byte in order (the
    /// first one against the rule of the start).
    pub fn new(name: impl Into<String>) -> Result<Self, InvalidWorkspaceName> {
        let name = name.into();
        if name.is_empty() {
            return Err(InvalidWorkspaceName::Empty);
        }
        if name.len() > Self::MAX_LEN {
            return Err(InvalidWorkspaceName::TooLong { len: name.len() });
        }
        for (position, byte) in name.bytes().enumerate() {
            match byte {
                b'.' | b'_' | b'-' if position == 0 => return Err(InvalidWorkspaceName::Start),
                b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' => {}
                _ => return Err(InvalidWorkspaceName::Byte { position }),
            }
        }
        Ok(Self(name))
    }

    /// The workspace every repository starts with, [`DEFAULT`](Self::DEFAULT).
    pub fn default_workspace() -> Self {
        Self(Self::DEFAULT.to_owned())
    }

    /// The name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for WorkspaceName {
    type Err = InvalidWorkspaceName;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::new(name)
    }
}

impl fmt::Display for WorkspaceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for WorkspaceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WorkspaceName({:?})", self.0)
    }
}

impl fmt::Display for InvalidWorkspaceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("a workspace's name can't be empty"),
            Self::TooLong { len } => write!(
                f,
                "a workspace's name of {len} bytes, more than {}",
                WorkspaceName::MAX_LEN
            ),
            Self::Start => f.write_str("a workspace's name starts with a letter or a digit"),
            Self::Byte { position } => write!(
                f,
                "byte {position} of a workspace's name is not a lowercase ASCII letter, a \
                 digit, `.`, `_` or `-`"
            ),
        }
    }
}

impl std::error::Error for InvalidWorkspaceName {}

/// The name of a ref or of a tag: 1 to [`MAX_LEN`](Self::MAX_LEN) bytes, components
/// separated by `/`, none empty, each with the rule of a [`WorkspaceName`] (lowercase ASCII
/// letters, digits, `.`, `_` and `-`, starting with a letter or a digit, at most
/// [`WorkspaceName::MAX_LEN`] bytes); no component ends with `.lock`, no two dots follow
/// each other, and the name does not end with a dot.
///
/// So every name is also the name of a reference git takes under `refs/` (`git
/// check-ref-format`): a repository's refs and tags can always be written to git. Upper
/// case stays out, as for a workspace: two names that differ by case would be one file on
/// two systems out of three. Refs and tags are separate sets of names, and within each no
/// name is the directory of another (`a` and `a/b`), as in git.
///
/// ```
/// use urd_engine::{InvalidRefName, RefName};
///
/// assert_eq!(RefName::new("release/1.0")?.as_str(), "release/1.0");
/// assert_eq!(RefName::new("a//b"), Err(InvalidRefName::EmptyComponent { position: 2 }));
/// # Ok::<(), InvalidRefName>(())
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RefName(String);

/// Why a string is not a [`RefName`]. Positions are in bytes from the start of the name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InvalidRefName {
    /// The name is empty.
    Empty,
    /// The name is longer than [`RefName::MAX_LEN`] bytes.
    TooLong {
        /// Its length, in bytes.
        len: usize,
    },
    /// The component that starts at `position` is empty: the name starts or ends with `/`,
    /// or holds `//`.
    EmptyComponent {
        /// Where the component starts.
        position: usize,
    },
    /// The component that starts at `position` is longer than [`WorkspaceName::MAX_LEN`]
    /// bytes.
    LongComponent {
        /// Where the component starts.
        position: usize,
        /// Its length, in bytes.
        len: usize,
    },
    /// The component that starts at `position` starts with `.`, `_` or `-`: so no
    /// component is `.` or `..`.
    Start {
        /// Where the component starts.
        position: usize,
    },
    /// The byte at `position` is not a lowercase ASCII letter, a digit, `.`, `_`, `-` or
    /// `/`.
    Byte {
        /// Where it is.
        position: usize,
    },
    /// Two dots follow each other, the first at `position`.
    DoubleDot {
        /// Where the first dot is.
        position: usize,
    },
    /// The component that starts at `position` ends with `.lock`, which git keeps for its
    /// own files.
    Lock {
        /// Where the component starts.
        position: usize,
    },
    /// The name ends with a dot.
    TrailingDot,
}

impl RefName {
    /// The longest name, in bytes.
    pub const MAX_LEN: usize = 255;

    /// Checks `name` against the rule.
    ///
    /// # Errors
    ///
    /// The first rule broken: emptiness, then the length, then each component in order:
    /// its emptiness, its length, each of its bytes in order (the first one against the
    /// rule of the start, a dot after a dot), its end in `.lock`; then a dot at the end.
    pub fn new(name: impl Into<String>) -> Result<Self, InvalidRefName> {
        let name = name.into();
        if name.is_empty() {
            return Err(InvalidRefName::Empty);
        }
        if name.len() > Self::MAX_LEN {
            return Err(InvalidRefName::TooLong { len: name.len() });
        }
        let mut start = 0;
        for component in name.split('/') {
            check_component(component, start)?;
            start += component.len() + 1;
        }
        if name.ends_with('.') {
            return Err(InvalidRefName::TrailingDot);
        }
        Ok(Self(name))
    }

    /// The name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The directories the name is in, shortest first: `a` and `a/b` for `a/b/c`, none for
    /// a name of one component. A directory need not be a name itself (`a.` for `a./b`).
    pub fn dirs(&self) -> impl Iterator<Item = &str> {
        self.0
            .match_indices('/')
            .map(|(position, _)| &self.0[..position])
    }
}

/// Checks the component `component` of a ref's name, which starts at byte `start`.
fn check_component(component: &str, start: usize) -> Result<(), InvalidRefName> {
    if component.is_empty() {
        return Err(InvalidRefName::EmptyComponent { position: start });
    }
    if component.len() > WorkspaceName::MAX_LEN {
        return Err(InvalidRefName::LongComponent {
            position: start,
            len: component.len(),
        });
    }
    let mut previous = None;
    for (offset, byte) in component.bytes().enumerate() {
        let position = start + offset;
        match byte {
            b'.' | b'_' | b'-' if offset == 0 => {
                return Err(InvalidRefName::Start { position: start });
            }
            b'.' if previous == Some(b'.') => {
                return Err(InvalidRefName::DoubleDot {
                    position: position - 1,
                });
            }
            b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' => {}
            _ => return Err(InvalidRefName::Byte { position }),
        }
        previous = Some(byte);
    }
    // A component holds no upper case: its bytes are compared.
    if component.as_bytes().ends_with(b".lock") {
        return Err(InvalidRefName::Lock { position: start });
    }
    Ok(())
}

impl FromStr for RefName {
    type Err = InvalidRefName;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::new(name)
    }
}

impl fmt::Display for RefName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for RefName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RefName({:?})", self.0)
    }
}

impl fmt::Display for InvalidRefName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("a ref's name can't be empty"),
            Self::TooLong { len } => write!(
                f,
                "a ref's name of {len} bytes, more than {}",
                RefName::MAX_LEN
            ),
            Self::EmptyComponent { position } => {
                write!(
                    f,
                    "the component of a ref's name at byte {position} is empty"
                )
            }
            Self::LongComponent { position, len } => write!(
                f,
                "the component of a ref's name at byte {position} is {len} bytes long, more \
                 than {}",
                WorkspaceName::MAX_LEN
            ),
            Self::Start { position } => write!(
                f,
                "the component of a ref's name at byte {position} does not start with a \
                 letter or a digit"
            ),
            Self::Byte { position } => write!(
                f,
                "byte {position} of a ref's name is not a lowercase ASCII letter, a digit, \
                 `.`, `_`, `-` or `/`"
            ),
            Self::DoubleDot { position } => {
                write!(f, "a ref's name holds two dots at byte {position}")
            }
            Self::Lock { position } => write!(
                f,
                "the component of a ref's name at byte {position} ends with `.lock`"
            ),
            Self::TrailingDot => f.write_str("a ref's name ends with a dot"),
        }
    }
}

impl std::error::Error for InvalidRefName {}

/// The name of a source of an import (`git-main`, `svn`): the rule of a [`WorkspaceName`],
/// but for the names [`KEPT`](Self::KEPT).
///
/// A revision names a commit of a source by its id there as `source#id`, and a ref or a tag
/// alone as `ref#name` and `tag#name`: so `ref` and `tag` name no source, or the commits of
/// that source could never be named. The rule holds here, not in one program that reads
/// revisions, so that it holds for every repository whatever made its sources.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceName(String);

/// Why a string is not a [`SourceName`]: the rule of a workspace's name, or a name kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InvalidSourceName {
    /// The name is empty.
    Empty,
    /// The name is longer than [`SourceName::MAX_LEN`] bytes.
    TooLong {
        /// Its length, in bytes.
        len: usize,
    },
    /// The name starts with `.`, `_` or `-`.
    Start,
    /// The byte at `position` is not a lowercase ASCII letter, a digit, `.`, `_` or `-`.
    Byte {
        /// Where it is, in bytes from the start.
        position: usize,
    },
    /// The name is one of [`SourceName::KEPT`], which revisions use.
    Kept,
}

impl SourceName {
    /// The longest name, in bytes: a workspace's.
    pub const MAX_LEN: usize = WorkspaceName::MAX_LEN;

    /// The names kept for revisions, which name no source: `ref#name` and `tag#name` name a
    /// ref and a tag.
    pub const KEPT: [&'static str; 2] = ["ref", "tag"];

    /// Checks `name` against the rule.
    ///
    /// # Errors
    ///
    /// The first rule broken, in the order of [`WorkspaceName::new`]; then
    /// [`InvalidSourceName::Kept`] for a name of [`KEPT`](Self::KEPT).
    pub fn new(name: impl Into<String>) -> Result<Self, InvalidSourceName> {
        match WorkspaceName::new(name) {
            Ok(name) if Self::KEPT.contains(&name.as_str()) => Err(InvalidSourceName::Kept),
            Ok(name) => Ok(Self(name.0)),
            Err(InvalidWorkspaceName::Empty) => Err(InvalidSourceName::Empty),
            Err(InvalidWorkspaceName::TooLong { len }) => Err(InvalidSourceName::TooLong { len }),
            Err(InvalidWorkspaceName::Start) => Err(InvalidSourceName::Start),
            Err(InvalidWorkspaceName::Byte { position }) => {
                Err(InvalidSourceName::Byte { position })
            }
        }
    }

    /// The name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for SourceName {
    type Err = InvalidSourceName;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::new(name)
    }
}

impl fmt::Display for SourceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for SourceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SourceName({:?})", self.0)
    }
}

impl fmt::Display for InvalidSourceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("a source's name can't be empty"),
            Self::TooLong { len } => write!(
                f,
                "a source's name of {len} bytes, more than {}",
                SourceName::MAX_LEN
            ),
            Self::Start => f.write_str("a source's name starts with a letter or a digit"),
            Self::Byte { position } => write!(
                f,
                "byte {position} of a source's name is not a lowercase ASCII letter, a digit, \
                 `.`, `_` or `-`"
            ),
            Self::Kept => f.write_str("`ref` and `tag` are kept for revisions, and name no source"),
        }
    }
}

impl std::error::Error for InvalidSourceName {}

/// The id a source gives one of its commits, which the map of the source keeps: 1 to
/// [`MAX_LEN`](Self::MAX_LEN) bytes, any bytes (a git commit id is 20). Shown in
/// hexadecimal.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceId(Vec<u8>);

/// Why bytes are not a [`SourceId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InvalidSourceId {
    /// No bytes.
    Empty,
    /// More than [`SourceId::MAX_LEN`] bytes.
    TooLong {
        /// How many.
        len: usize,
    },
}

impl SourceId {
    /// The longest id, in bytes.
    pub const MAX_LEN: usize = 64;

    /// Checks the length of `bytes`.
    ///
    /// # Errors
    ///
    /// If there are none, or more than [`MAX_LEN`](Self::MAX_LEN).
    pub fn new(bytes: impl Into<Vec<u8>>) -> Result<Self, InvalidSourceId> {
        let bytes = bytes.into();
        if bytes.is_empty() {
            return Err(InvalidSourceId::Empty);
        }
        if bytes.len() > Self::MAX_LEN {
            return Err(InvalidSourceId::TooLong { len: bytes.len() });
        }
        Ok(Self(bytes))
    }

    /// The bytes of the id.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Display for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SourceId({self})")
    }
}

impl fmt::Display for InvalidSourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("an id of a source can't be empty"),
            Self::TooLong { len } => write!(
                f,
                "an id of a source of {len} bytes, more than {}",
                SourceId::MAX_LEN
            ),
        }
    }
}

impl std::error::Error for InvalidSourceId {}

/// The start of the text of a [`SourceId`]: 1 to [`MAX_DIGITS`](Self::MAX_DIGITS) hex
/// digits, so that it may end in the middle of a byte. It names every id whose text starts
/// with it, as a person names a git commit by its first digits.
///
/// It is made from text, of either case, and printed in lowercase. The ids it names lie
/// together in the order of ids, those of other lengths among them (`ab` before `abcd`), so
/// that a store finds them all by one scan of its keys in order.
///
/// ```
/// use urd_engine::{SourceId, SourceIdPrefix};
///
/// let prefix: SourceIdPrefix = "1A2".parse()?;
/// assert_eq!(prefix.to_string(), "1a2");
/// assert!(prefix.matches(&SourceId::new(vec![0x1a, 0x2f])?));
/// assert!(!prefix.matches(&SourceId::new(vec![0x1a, 0x3f])?));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct SourceIdPrefix {
    /// The whole bytes the digits fill, then the byte of an odd last digit in its high half.
    bytes: Vec<u8>,
    /// Whether the last byte holds one digit only.
    half: bool,
}

/// Why a string is not a [`SourceIdPrefix`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InvalidSourceIdPrefix {
    /// No digit.
    Empty,
    /// More than [`SourceIdPrefix::MAX_DIGITS`] digits.
    TooLong {
        /// How many bytes the text has.
        len: usize,
    },
    /// The byte at `position` is not a hex digit.
    Digit {
        /// Where it is, in bytes from the start.
        position: usize,
    },
}

impl SourceIdPrefix {
    /// The most digits a prefix has: those of the longest id.
    pub const MAX_DIGITS: usize = 2 * SourceId::MAX_LEN;

    /// How many hex digits it has: 1 to [`MAX_DIGITS`](Self::MAX_DIGITS).
    pub fn digits(&self) -> usize {
        2 * self.bytes.len() - usize::from(self.half)
    }

    /// Whether the text of `id` starts with this prefix.
    pub fn matches(&self, id: &SourceId) -> bool {
        let (whole, last) = self.parts();
        let bytes = id.as_bytes();
        bytes.starts_with(whole)
            && last.is_none_or(|high| bytes.get(whole.len()).is_some_and(|b| b >> 4 == high >> 4))
    }

    /// The bytes its digits fill whole, and the byte of an odd last digit, the digit in its
    /// high half and zero in its low half.
    pub fn parts(&self) -> (&[u8], Option<u8>) {
        if self.half {
            let (last, whole) = self.bytes.split_last().unwrap_or((&0, &[]));
            (whole, Some(*last))
        } else {
            (&self.bytes, None)
        }
    }
}

impl FromStr for SourceIdPrefix {
    type Err = InvalidSourceIdPrefix;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.is_empty() {
            return Err(InvalidSourceIdPrefix::Empty);
        }
        if text.len() > Self::MAX_DIGITS {
            return Err(InvalidSourceIdPrefix::TooLong { len: text.len() });
        }
        let mut bytes = Vec::with_capacity(text.len().div_ceil(2));
        for (position, byte) in text.bytes().enumerate() {
            let digit = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                b'A'..=b'F' => byte - b'A' + 10,
                _ => return Err(InvalidSourceIdPrefix::Digit { position }),
            };
            if position.is_multiple_of(2) {
                bytes.push(digit << 4);
            } else if let Some(last) = bytes.last_mut() {
                *last |= digit;
            }
        }
        Ok(Self {
            bytes,
            half: !text.len().is_multiple_of(2),
        })
    }
}

/// Formats the prefix as its digits, in lowercase.
impl fmt::Display for SourceIdPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (whole, last) = self.parts();
        whole.iter().try_for_each(|byte| write!(f, "{byte:02x}"))?;
        match last {
            Some(byte) => write!(f, "{:x}", byte >> 4),
            None => Ok(()),
        }
    }
}

impl fmt::Debug for SourceIdPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SourceIdPrefix({self})")
    }
}

impl fmt::Display for InvalidSourceIdPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("a prefix of an id of a source has at least one hex digit"),
            Self::TooLong { len } => write!(
                f,
                "a prefix of an id of a source of {len} digits, more than {}",
                SourceIdPrefix::MAX_DIGITS
            ),
            Self::Digit { position } => write!(
                f,
                "byte {position} of a prefix of an id of a source is not a hex digit"
            ),
        }
    }
}

impl std::error::Error for InvalidSourceIdPrefix {}
