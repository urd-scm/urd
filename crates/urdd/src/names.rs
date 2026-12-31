//! The names of repositories: see [`RepoName`].

use std::fmt;
use std::path::{Path, PathBuf};

use urd_engine::{InvalidRefName, RefName};

/// The name of a repository.
///
/// A repository lives in a directory named by its permanent id
/// ([`RepoId`](crate::registry::RepoId)), and the server's table of names gives the id of
/// each name. A name is still one a directory may carry, as in the folders of older servers,
/// which named each repository's directory by its name: so a name must never lead out of a
/// folder, nor be two names on another system. A name follows the rule of a
/// ref's name ([`RefName`]): components of lowercase ASCII letters, digits, `.`, `_` and
/// `-`, separated by `/`, each starting with a letter or a digit, so that no component is
/// `.` or `..`, and no name holds a separator of Windows or a capital letter. Two more rules
/// keep a data folder movable to any system: no component ends with a dot, which Windows
/// drops, and none is a name Windows keeps for a device (`con`, `nul`, `com1`, ...), with or
/// without an extension.
///
/// Names are no directories: a name may be the directory of another (`a` and `a/b`).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoName(RefName);

/// Why a string is not a [`RepoName`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InvalidRepoName {
    /// It breaks the rule of a ref's name.
    Ref(InvalidRefName),
    /// The component that starts at `position` ends with a dot.
    DotEnd {
        /// Where the component starts, in bytes.
        position: usize,
    },
    /// The component that starts at `position` is a name Windows keeps for a device.
    Device {
        /// Where the component starts, in bytes.
        position: usize,
    },
}

/// The names Windows keeps for devices, which no file may have, whatever its extension.
const DEVICES: &[&str] = &["con", "prn", "aux", "nul"];

/// The names of numbered devices, followed by a digit.
const NUMBERED: &[&str] = &["com", "lpt"];

impl RepoName {
    /// Checks `name` against the rule.
    ///
    /// # Errors
    ///
    /// The first rule of a ref's name it breaks, then the first component that ends with a
    /// dot or names a device.
    pub fn new(name: impl Into<String>) -> Result<Self, InvalidRepoName> {
        let name = RefName::new(name).map_err(InvalidRepoName::Ref)?;
        let mut start = 0;
        for component in name.as_str().split('/') {
            if component.ends_with('.') {
                return Err(InvalidRepoName::DotEnd { position: start });
            }
            let stem = component.split('.').next().unwrap_or(component);
            let numbered = NUMBERED.iter().any(|device| {
                stem.len() == device.len() + 1
                    && stem.starts_with(device)
                    && stem.as_bytes()[device.len()].is_ascii_digit()
            });
            if numbered || DEVICES.contains(&stem) {
                return Err(InvalidRepoName::Device { position: start });
            }
            start += component.len() + 1;
        }
        Ok(Self(name))
    }

    /// The name as text.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// The directories the name is in, shortest first: `a` and `a/b` for `a/b/c`.
    pub fn dirs(&self) -> impl Iterator<Item = &str> {
        self.0.dirs()
    }

    /// The directory a folder of an older server kept the repository in under `root`, by
    /// its name: `root`, then each component.
    pub fn dir_in(&self, root: &Path) -> PathBuf {
        dir_of(root, self.as_str())
    }
}

/// The directory `name`, a name or a directory of names, under `root`.
pub(crate) fn dir_of(root: &Path, name: &str) -> PathBuf {
    name.split('/')
        .fold(root.to_path_buf(), |dir, component| dir.join(component))
}

impl fmt::Display for RepoName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for RepoName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RepoName({:?})", self.as_str())
    }
}

impl fmt::Display for InvalidRepoName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ref(why) => write!(f, "{why}"),
            Self::DotEnd { position } => write!(
                f,
                "the component of a repository's name at byte {position} ends with a dot"
            ),
            Self::Device { position } => write!(
                f,
                "the component of a repository's name at byte {position} is a name Windows \
                 keeps for a device"
            ),
        }
    }
}

impl std::error::Error for InvalidRepoName {}
