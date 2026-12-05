//! The base: the tree that the working copy is compared with, usually the tree of the
//! changeset it was checked out from.
//!
//! This crate reaches it through [`BaseTree`], one directory at a time, so that it needs no
//! store: a caller wraps whatever holds its trees. [`MemBase`] holds one in memory, for
//! tests here and in the crates above.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;
use std::future::Future;

use urd_types::path::{Name, RepoPath};

use crate::state::FileState;

/// An entry of a directory of the base.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BaseEntry {
    /// A file, a symbolic link included, and what it holds.
    File(FileState),
    /// A directory.
    Dir,
}

/// The tree that a working copy is compared with.
pub trait BaseTree: Sync {
    /// Why a directory can't be listed.
    type Error: std::error::Error + Send + 'static;

    /// The entries of the directory `dir` (`None`: the root), sorted by name. Empty if
    /// there is no such directory.
    fn list(
        &self,
        dir: Option<&RepoPath>,
    ) -> impl Future<Output = Result<Vec<(Name, BaseEntry)>, Self::Error>> + Send;
}

/// A base tree in memory, built from the states of its files. Its directories are the ones
/// that lead to them: an empty directory is nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemBase {
    /// The entries of each directory, by the directory's path (`None`: the root).
    dirs: BTreeMap<Option<RepoPath>, BTreeMap<Name, BaseEntry>>,
}

/// A file where the base has a directory, or a directory where it has a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseConflict {
    /// The path that would be both.
    pub path: RepoPath,
}

impl fmt::Display for BaseConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} would be both a file and a directory", self.path)
    }
}

impl std::error::Error for BaseConflict {}

/// The path of the directory of `path`, and its name. `None` only if `urd-types` broke its
/// own rules: the last component of a valid path is a valid name.
fn split(path: &RepoPath) -> Option<(Option<RepoPath>, Name)> {
    let name = Name::new(path.name()).ok()?;
    Some((path.parent(), name))
}

impl MemBase {
    /// An empty base.
    pub fn new() -> Self {
        Self::default()
    }

    /// The base holding `files`.
    ///
    /// # Errors
    ///
    /// [`BaseConflict`] if a path is both a file and the directory of another.
    pub fn from_files(
        files: impl IntoIterator<Item = (RepoPath, FileState)>,
    ) -> Result<Self, BaseConflict> {
        let mut base = Self::new();
        for (path, state) in files {
            base.insert(path, state)?;
        }
        Ok(base)
    }

    /// Adds the file `path`, or replaces it.
    ///
    /// # Errors
    ///
    /// [`BaseConflict`] if `path` or one of its directories is a directory or a file of
    /// the base already: then nothing changes.
    pub fn insert(&mut self, path: RepoPath, state: FileState) -> Result<(), BaseConflict> {
        let mut ancestors = Vec::new();
        let mut up = path.parent();
        while let Some(dir) = up {
            up = dir.parent();
            ancestors.push(dir);
        }
        ancestors.reverse();
        for dir in &ancestors {
            if let Some(BaseEntry::File(_)) = self.get(dir) {
                return Err(BaseConflict { path: dir.clone() });
            }
        }
        if let Some(BaseEntry::Dir) = self.get(&path) {
            return Err(BaseConflict { path });
        }
        let entries = ancestors
            .iter()
            .map(|dir| (dir, BaseEntry::Dir))
            .chain([(&path, BaseEntry::File(state))]);
        for (path, entry) in entries {
            if let Some((parent, name)) = split(path) {
                self.dirs.entry(parent).or_default().insert(name, entry);
            }
        }
        Ok(())
    }

    /// The entry at `path`, if any.
    pub fn get(&self, path: &RepoPath) -> Option<BaseEntry> {
        let (parent, name) = split(path)?;
        self.dirs.get(&parent)?.get(&name).copied()
    }

    /// Every file, by path, in the order of paths.
    pub fn files(&self) -> BTreeMap<RepoPath, FileState> {
        let mut files = BTreeMap::new();
        for (dir, entries) in &self.dirs {
            for (name, entry) in entries {
                if let BaseEntry::File(state) = entry
                    && let Ok(path) = crate::local::child(dir.as_ref(), name)
                {
                    files.insert(path, *state);
                }
            }
        }
        files
    }
}

impl BaseTree for MemBase {
    type Error = Infallible;

    fn list(
        &self,
        dir: Option<&RepoPath>,
    ) -> impl Future<Output = Result<Vec<(Name, BaseEntry)>, Infallible>> + Send {
        let entries = match self.dirs.get(&dir.cloned()) {
            Some(entries) => entries
                .iter()
                .map(|(name, entry)| (name.clone(), *entry))
                .collect(),
            None => Vec::new(),
        };
        std::future::ready(Ok(entries))
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use urd_types::changeset::FileKind;

    use super::*;

    fn p(path: &str) -> RepoPath {
        RepoPath::new(path).unwrap()
    }

    fn state(bytes: &[u8]) -> FileState {
        FileState::of(bytes, FileKind::Regular)
    }

    /// The entries of `dir`, from a base in memory, which answers at once.
    fn list(base: &MemBase, dir: Option<&str>) -> Vec<(String, BaseEntry)> {
        let dir = dir.map(p);
        let mut listing = pin!(base.list(dir.as_ref()));
        let Poll::Ready(Ok(entries)) = listing
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("a base in memory answers at once");
        };
        entries
            .into_iter()
            .map(|(name, entry)| (name.into_string(), entry))
            .collect()
    }

    #[test]
    fn a_base_lists_its_directories_sorted_by_name() {
        let base = MemBase::from_files([
            (p("b/c/d"), state(b"d")),
            (p("a"), state(b"a")),
            (p("b/a"), state(b"ba")),
        ])
        .unwrap();
        assert_eq!(
            list(&base, None),
            [
                ("a".to_owned(), BaseEntry::File(state(b"a"))),
                ("b".to_owned(), BaseEntry::Dir),
            ]
        );
        assert_eq!(
            list(&base, Some("b")),
            [
                ("a".to_owned(), BaseEntry::File(state(b"ba"))),
                ("c".to_owned(), BaseEntry::Dir),
            ]
        );
        assert_eq!(list(&base, Some("nowhere")), []);
        assert_eq!(list(&base, Some("a")), []);
        assert_eq!(base.get(&p("b/c")), Some(BaseEntry::Dir));
        assert_eq!(base.files().len(), 3);
    }

    #[test]
    fn a_path_is_never_both_a_file_and_a_directory() {
        let mut base = MemBase::from_files([(p("a/b"), state(b"b"))]).unwrap();
        let before = base.clone();
        assert_eq!(
            base.insert(p("a"), state(b"a")),
            Err(BaseConflict { path: p("a") })
        );
        assert_eq!(
            base.insert(p("a/b/c"), state(b"c")),
            Err(BaseConflict { path: p("a/b") })
        );
        assert_eq!(base, before);
        base.insert(p("a/b"), state(b"new")).unwrap();
        assert_eq!(base.get(&p("a/b")), Some(BaseEntry::File(state(b"new"))));
    }
}
