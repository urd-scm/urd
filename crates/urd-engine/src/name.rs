//! The name of a workspace.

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
