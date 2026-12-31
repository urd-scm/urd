//! Paths inside a repository.
//!
//! A [`RepoPath`] is a relative, `/`-separated, UTF-8 path such as `src/main.rs`. It is
//! made of one or more [`Name`]s (components), and obeys these rules, checked when it is
//! created:
//!
//! - it is not empty: the root of the repository is not a `RepoPath` (an API that accepts
//!   the root takes an `Option<RepoPath>`);
//! - no component is empty, so there is no leading, trailing or doubled `/`;
//! - no component is `.` or `..`;
//! - there is no NUL byte;
//! - components are at most [`MAX_NAME_LEN`] bytes, and the whole path at most
//!   [`MAX_PATH_LEN`] bytes.
//!
//! These rules are structural: they make a path unambiguous. Whether a path is *portable*
//! (no case or Unicode-normalization collisions, no names Windows reserves) is a
//! repository policy, checked when changes are committed.
//!
//! # Order
//!
//! Names sort bytewise. Paths sort **component by component**, so everything under `a/`
//! sorts right after `a` and before `a.b` (bytewise, `.` would sort before `/`). That is the
//! order of a depth-first walk of a tree whose entries are sorted by name, which lets file
//! changes and trees be merged in one pass.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

/// Maximum length of a [`Name`], in bytes.
pub const MAX_NAME_LEN: usize = 255;

/// Maximum length of a [`RepoPath`], in bytes.
pub const MAX_PATH_LEN: usize = 4096;

/// A file or directory name: one component of a [`RepoPath`].
///
/// Names sort bytewise, and can be looked up by `&str` in maps keyed by `Name`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(String);

impl Name {
    /// Validates a name: not empty, no `/`, then the rules of a path component (see the
    /// [module documentation](self)).
    ///
    /// # Errors
    ///
    /// The first rule broken, as a [`PathError`].
    pub fn new(name: impl Into<String>) -> Result<Self, PathError> {
        let name = name.into();
        check_name(name.as_bytes())?;
        Ok(Self(name))
    }

    /// A name already checked, as [`check_name`] checks it.
    pub(crate) fn checked(name: String) -> Self {
        debug_assert_eq!(check_name(name.as_bytes()), Ok(()));
        Self(name)
    }

    /// The name as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The name as an owned string.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl AsRef<str> for Name {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Sound because `Name`'s `Eq`, `Ord` and `Hash` are those of its string.
impl Borrow<str> for Name {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl FromStr for Name {
    type Err = PathError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Name({:?})", self.0)
    }
}

/// A path inside a repository, relative to its root. See the [module documentation](self)
/// for its rules and its order.
//
// No `Borrow<str>`: a path's order is not the order of its string.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RepoPath(String);

impl RepoPath {
    /// Validates a path.
    ///
    /// The whole length is checked first, then the components from left to right; within a
    /// component: empty, NUL, length, then `.` and `..`.
    ///
    /// # Errors
    ///
    /// The first rule broken, as a [`PathError`].
    pub fn new(path: impl Into<String>) -> Result<Self, PathError> {
        let path = path.into();
        check_path(path.as_bytes())?;
        Ok(Self(path))
    }

    /// A path already checked, as [`check_path`] checks it.
    pub(crate) fn checked(path: String) -> Self {
        debug_assert_eq!(check_path(path.as_bytes()), Ok(()));
        Self(path)
    }

    /// The path as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The path as an owned string.
    pub fn into_string(self) -> String {
        self.0
    }

    /// The components, from the root down.
    pub fn components(&self) -> impl DoubleEndedIterator<Item = &str> + '_ {
        self.0.split('/')
    }

    /// The last component: the name of the file or directory the path points to.
    pub fn name(&self) -> &str {
        self.0.rsplit_once('/').map_or(&self.0, |(_, name)| name)
    }

    /// The path of the directory that contains this one, or `None` if that is the root.
    pub fn parent(&self) -> Option<Self> {
        self.0
            .rsplit_once('/')
            .map(|(parent, _)| Self(parent.to_owned()))
    }

    /// The path of `name` inside this directory.
    ///
    /// # Errors
    ///
    /// [`PathError::TooLong`] if the result is longer than [`MAX_PATH_LEN`].
    pub fn join(&self, name: &Name) -> Result<Self, PathError> {
        let len = self.0.len() + 1 + name.0.len();
        if len > MAX_PATH_LEN {
            return Err(PathError::TooLong { len });
        }
        let mut path = String::with_capacity(len);
        path.push_str(&self.0);
        path.push('/');
        path.push_str(&name.0);
        Ok(Self(path))
    }

    /// Whether `other` is strictly inside this path: `a` is an ancestor of `a/b` and
    /// `a/b/c`, but not of `a` or `ab`.
    pub fn is_ancestor_of(&self, other: &Self) -> bool {
        is_ancestor(&self.0, &other.0)
    }
}

impl From<Name> for RepoPath {
    fn from(name: Name) -> Self {
        Self(name.0)
    }
}

impl AsRef<str> for RepoPath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for RepoPath {
    type Err = PathError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl fmt::Display for RepoPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for RepoPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RepoPath({:?})", self.0)
    }
}

impl PartialOrd for RepoPath {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Component by component, each compared bytewise.
impl Ord for RepoPath {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_paths(self.0.as_bytes(), other.0.as_bytes())
    }
}

/// How the paths whose texts are `a` and `b` compare, in the order of [`RepoPath`]:
/// component by component, each compared bytewise.
pub(crate) fn compare_paths(a: &[u8], b: &[u8]) -> Ordering {
    // Comparing the bytes with `/` read as 0 is the same as comparing component by
    // component: no component contains `/` or NUL, so the separator sorts below every byte a
    // component can continue with. And it is a single pass, with no splitting. Read so, a
    // path maps to its bytes one to one: the first byte where two paths differ decides, else
    // the shorter comes first.
    let key = |b: u8| if b == b'/' { 0 } else { b };
    match a.iter().zip(b).position(|(x, y)| x != y) {
        Some(at) => key(a[at]).cmp(&key(b[at])),
        None => a.len().cmp(&b.len()),
    }
}

/// Whether the path `other` is strictly inside the path `path`: see
/// [`RepoPath::is_ancestor_of`].
pub(crate) fn is_ancestor(path: &str, other: &str) -> bool {
    other
        .strip_prefix(path)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Checks the rules of a [`Name`], as [`Name::new`] does, on its bytes, without making one:
/// not empty, no `/`, then the rules of a component. The first rule broken is the error.
pub(crate) fn check_name(name: &[u8]) -> Result<(), PathError> {
    if name.is_empty() {
        return Err(PathError::Empty);
    }
    // One pass over the bytes for the two a name can't hold. A `/` is refused first,
    // wherever it is, so past a NUL the rest is searched for one.
    if let Some(at) = name.iter().position(|&b| b == b'/' || b == 0) {
        if let Some(slash) = name[at..].iter().position(|&b| b == b'/') {
            return Err(PathError::Slash {
                position: at + slash,
            });
        }
        return Err(PathError::Nul { position: at });
    }
    if name.len() > MAX_NAME_LEN {
        return Err(PathError::NameTooLong {
            position: 0,
            len: name.len(),
        });
    }
    if name == b"." || name == b".." {
        return Err(PathError::DotName { position: 0 });
    }
    Ok(())
}

/// Checks the rules of a [`RepoPath`], as [`RepoPath::new`] does, on its bytes, without
/// making one.
///
/// The whole length is checked first, then the components from left to right; within a
/// component: empty, NUL, length, then `.` and `..`.
pub(crate) fn check_path(path: &[u8]) -> Result<(), PathError> {
    if path.is_empty() {
        return Err(PathError::Empty);
    }
    if path.len() > MAX_PATH_LEN {
        return Err(PathError::TooLong { len: path.len() });
    }
    let mut start = 0;
    for component in path.split(|&b| b == b'/') {
        check_component(component, start)?;
        start += component.len() + 1;
    }
    Ok(())
}

/// Checks one component that starts at byte `start` of its path.
fn check_component(component: &[u8], start: usize) -> Result<(), PathError> {
    if component.is_empty() {
        return Err(PathError::EmptyName { position: start });
    }
    if let Some(i) = component.iter().position(|&b| b == 0) {
        return Err(PathError::Nul {
            position: start + i,
        });
    }
    if component.len() > MAX_NAME_LEN {
        return Err(PathError::NameTooLong {
            position: start,
            len: component.len(),
        });
    }
    if component == b"." || component == b".." {
        return Err(PathError::DotName { position: start });
    }
    Ok(())
}

/// Why a string is not a valid [`RepoPath`] or [`Name`]. Positions are byte offsets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathError {
    /// The input is empty. (The root is not a path.)
    Empty,
    /// The path is longer than [`MAX_PATH_LEN`] bytes.
    TooLong {
        /// Its length in bytes.
        len: usize,
    },
    /// An empty component: a leading, trailing or doubled `/`.
    EmptyName {
        /// Where the empty component starts.
        position: usize,
    },
    /// A component that is `.` or `..`.
    DotName {
        /// Where the component starts.
        position: usize,
    },
    /// A NUL byte.
    Nul {
        /// Where the NUL is.
        position: usize,
    },
    /// A `/` in a [`Name`].
    Slash {
        /// Where the `/` is.
        position: usize,
    },
    /// A component longer than [`MAX_NAME_LEN`] bytes.
    NameTooLong {
        /// Where the component starts.
        position: usize,
        /// Its length in bytes.
        len: usize,
    },
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("a path or name can't be empty"),
            Self::TooLong { len } => {
                write!(f, "path of {len} bytes, more than {MAX_PATH_LEN}")
            }
            Self::EmptyName { position } => write!(f, "empty component at byte {position}"),
            Self::DotName { position } => {
                write!(f, "`.` or `..` component at byte {position}")
            }
            Self::Nul { position } => write!(f, "NUL byte at byte {position}"),
            Self::Slash { position } => write!(f, "`/` in a name at byte {position}"),
            Self::NameTooLong { position, len } => write!(
                f,
                "component of {len} bytes at byte {position}, more than {MAX_NAME_LEN}"
            ),
        }
    }
}

impl std::error::Error for PathError {}
