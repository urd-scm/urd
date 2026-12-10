//! The base: the tree that the working copy is compared with, usually the tree of the
//! changeset it was checked out from.
//!
//! This crate reaches it through [`BaseTree`], one directory at a time, so that it needs no
//! store: a caller wraps whatever holds its trees. [`MemBase`] holds one in memory, for
//! tests here and in the crates above.
//!
//! A base may give a [`Token`] for each of its directories: 32 bytes that name what the
//! directory lists, to any depth. The stat cache records the token of each directory that a
//! status found level with the base, so that the next status, finding the same token and
//! the same files, lists nothing of the base there (see "The rule of trust" in the [crate
//! documentation](crate)).

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;
use std::future::Future;

use urd_types::changeset::FileKind;
use urd_types::hash::{Domain, Hash};
use urd_types::path::{Name, RepoPath};

use crate::state::FileState;

/// What a base says of one of its directories: two directories with the same token list
/// the same entries, to any depth. The id of a stored directory is one.
///
/// A token says nothing of a directory with another: different tokens may still list the
/// same entries, which only costs a status a listing.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Token([u8; 32]);

impl Token {
    /// The token whose bytes are `bytes`.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Its bytes.
    pub const fn to_bytes(self) -> [u8; 32] {
        self.0
    }

    /// Its bytes, borrowed.
    pub(crate) const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(")?;
        for byte in &self.0[..8] {
            write!(f, "{byte:02x}")?;
        }
        f.write_str("..)")
    }
}

/// An entry of a directory of the base.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BaseEntry {
    /// A file, a symbolic link included, and what it holds.
    File(FileState),
    /// A directory, and its token if the base gives one.
    Dir(Option<Token>),
}

/// The tree that a working copy is compared with.
pub trait BaseTree: Sync {
    /// Why a directory can't be listed.
    type Error: std::error::Error + Send + 'static;

    /// The entries of the directory `dir` (`None`: the root), sorted by name. Empty if
    /// there is no such directory. `token` is the token this base gave for it, if any: a
    /// base may find the directory by it rather than by its path.
    fn list(
        &self,
        dir: Option<&RepoPath>,
        token: Option<&Token>,
    ) -> impl Future<Output = Result<Vec<(Name, BaseEntry)>, Self::Error>> + Send;

    /// The token of the root, if the base gives tokens. None by default: then a status lists
    /// the root of the base each time, and every directory under it whose token it lacks.
    fn root_token(&self) -> impl Future<Output = Result<Option<Token>, Self::Error>> + Send {
        std::future::ready(Ok(None))
    }
}

/// A base tree in memory, built from the states of its files. Its directories are the ones
/// that lead to them: an empty directory is nothing.
///
/// Its tokens are hashes of what each directory lists, to any depth: so two bases in memory
/// that share a directory give it the same token, as two trees in a store share the id of a
/// directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemBase {
    /// The entries of each directory, by the directory's path (`None`: the root).
    dirs: BTreeMap<Option<RepoPath>, BTreeMap<Name, Kept>>,
}

/// An entry of a directory, as a [`MemBase`] keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kept {
    File(FileState),
    Dir,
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
            if let Some(Kept::File(_)) = self.kept(dir) {
                return Err(BaseConflict { path: dir.clone() });
            }
        }
        if let Some(Kept::Dir) = self.kept(&path) {
            return Err(BaseConflict { path });
        }
        let entries = ancestors
            .iter()
            .map(|dir| (dir, Kept::Dir))
            .chain([(&path, Kept::File(state))]);
        for (path, entry) in entries {
            if let Some((parent, name)) = split(path) {
                self.dirs.entry(parent).or_default().insert(name, entry);
            }
        }
        Ok(())
    }

    fn kept(&self, path: &RepoPath) -> Option<Kept> {
        let (parent, name) = split(path)?;
        self.dirs.get(&parent)?.get(&name).copied()
    }

    /// The entry at `path`, if any.
    pub fn get(&self, path: &RepoPath) -> Option<BaseEntry> {
        Some(self.entry(path, self.kept(path)?))
    }

    /// Every file, by path, in the order of paths.
    pub fn files(&self) -> BTreeMap<RepoPath, FileState> {
        let mut files = BTreeMap::new();
        for (dir, entries) in &self.dirs {
            for (name, entry) in entries {
                if let Kept::File(state) = entry
                    && let Ok(path) = crate::local::child(dir.as_ref(), name)
                {
                    files.insert(path, *state);
                }
            }
        }
        files
    }

    /// The entry of the base at `path`, kept as `kept`.
    fn entry(&self, path: &RepoPath, kept: Kept) -> BaseEntry {
        match kept {
            Kept::File(state) => BaseEntry::File(state),
            Kept::Dir => BaseEntry::Dir(Some(self.token(Some(path)))),
        }
    }

    /// The token of the directory `dir` (`None`: the root): a hash of its entries, each
    /// directory by its own token.
    pub(crate) fn token(&self, dir: Option<&RepoPath>) -> Token {
        let mut bytes = b"urd-wc listing in memory\n".to_vec();
        for (name, entry) in self.dirs.get(&dir.cloned()).into_iter().flatten() {
            bytes.extend_from_slice(&(name.as_str().len() as u64).to_le_bytes());
            bytes.extend_from_slice(name.as_str().as_bytes());
            match entry {
                Kept::File(state) => {
                    bytes.push(match state.kind {
                        FileKind::Regular => 0,
                        FileKind::Executable => 1,
                        FileKind::Symlink => 2,
                    });
                    bytes.extend_from_slice(state.content.hash().as_bytes());
                    bytes.extend_from_slice(&state.size.to_le_bytes());
                }
                Kept::Dir => {
                    bytes.push(3);
                    let below = crate::local::child(dir, name).ok();
                    let token = below.map_or(Token([0; 32]), |below| self.token(Some(&below)));
                    bytes.extend_from_slice(token.as_bytes());
                }
            }
        }
        Token(*Hash::of(Domain::Content, &bytes).as_bytes())
    }
}

impl BaseTree for MemBase {
    type Error = Infallible;

    fn list(
        &self,
        dir: Option<&RepoPath>,
        _token: Option<&Token>,
    ) -> impl Future<Output = Result<Vec<(Name, BaseEntry)>, Infallible>> + Send {
        let entries = match self.dirs.get(&dir.cloned()) {
            Some(entries) => entries
                .iter()
                .map(|(name, kept)| {
                    let entry = match (kept, crate::local::child(dir, name)) {
                        (Kept::Dir, Ok(path)) => self.entry(&path, *kept),
                        (Kept::Dir, Err(_)) => BaseEntry::Dir(None),
                        (Kept::File(state), _) => BaseEntry::File(*state),
                    };
                    (name.clone(), entry)
                })
                .collect(),
            None => Vec::new(),
        };
        std::future::ready(Ok(entries))
    }

    fn root_token(&self) -> impl Future<Output = Result<Option<Token>, Infallible>> + Send {
        std::future::ready(Ok(Some(self.token(None))))
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;

    fn p(path: &str) -> RepoPath {
        RepoPath::new(path).unwrap()
    }

    fn state(bytes: &[u8]) -> FileState {
        FileState::of(bytes, FileKind::Regular)
    }

    /// What `future`, of a base in memory, gives: it answers at once.
    fn now<T>(future: impl Future<Output = Result<T, Infallible>>) -> T {
        let mut future = pin!(future);
        let Poll::Ready(Ok(found)) = future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("a base in memory answers at once");
        };
        found
    }

    /// The entries of `dir`, from a base in memory.
    fn list(base: &MemBase, dir: Option<&str>) -> Vec<(String, BaseEntry)> {
        let dir = dir.map(p);
        now(base.list(dir.as_ref(), None))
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
        let (b, c) = (base.token(Some(&p("b"))), base.token(Some(&p("b/c"))));
        assert_eq!(
            list(&base, None),
            [
                ("a".to_owned(), BaseEntry::File(state(b"a"))),
                ("b".to_owned(), BaseEntry::Dir(Some(b))),
            ]
        );
        assert_eq!(
            list(&base, Some("b")),
            [
                ("a".to_owned(), BaseEntry::File(state(b"ba"))),
                ("c".to_owned(), BaseEntry::Dir(Some(c))),
            ]
        );
        assert_eq!(list(&base, Some("nowhere")), []);
        assert_eq!(list(&base, Some("a")), []);
        assert_eq!(base.get(&p("b/c")), Some(BaseEntry::Dir(Some(c))));
        assert_eq!(base.files().len(), 3);
        assert_eq!(now(base.root_token()), Some(base.token(None)));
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

    #[test]
    fn equal_directories_have_equal_tokens_to_any_depth() {
        let one = MemBase::from_files([
            (p("a/x/f"), state(b"f")),
            (p("a/y"), state(b"y")),
            (p("b/x/f"), state(b"f")),
            (p("b/y"), state(b"y")),
            (p("c"), state(b"c")),
        ])
        .unwrap();
        let token = |base: &MemBase, dir: &str| base.token(Some(&p(dir)));
        // The same entries, in two places of one base.
        assert_eq!(token(&one, "a"), token(&one, "b"));
        assert_eq!(token(&one, "a/x"), token(&one, "b/x"));
        assert_ne!(token(&one, "a"), token(&one, "a/x"));
        // A change deep down changes every directory above it, and no other.
        let mut two = one.clone();
        two.insert(p("a/x/f"), state(b"F")).unwrap();
        assert_ne!(token(&two, "a/x"), token(&one, "a/x"));
        assert_ne!(token(&two, "a"), token(&one, "a"));
        assert_ne!(two.token(None), one.token(None));
        assert_eq!(token(&two, "b"), token(&one, "b"));
        // The kind counts, and so does a name.
        let mut exe = one.clone();
        let state = FileState::of(b"y", FileKind::Executable);
        exe.insert(p("a/y"), state).unwrap();
        assert_ne!(token(&exe, "a"), token(&one, "a"));
        let mut more = one.clone();
        more.insert(p("a/z"), self::state(b"y")).unwrap();
        assert_ne!(token(&more, "a"), token(&one, "a"));
        // An empty base has a token too, its own.
        assert_ne!(MemBase::new().token(None), one.token(None));
        assert_eq!(MemBase::new().token(None), MemBase::new().token(None));
    }
}
