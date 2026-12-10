//! A git repository read through `git` itself.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use urd_git::oid::Oid;

use crate::error::Error;
use crate::source::{CommitParents, Head, Object, ObjectReader, Reference, Repository};

/// A git repository on disk, read through `git`.
#[derive(Clone, Debug)]
pub struct GitRepository {
    program: OsString,
    path: PathBuf,
    git_dir: PathBuf,
}

impl GitRepository {
    /// Opens the repository at `path` with the program `git`.
    ///
    /// # Errors
    ///
    /// Not yet.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with("git", path)
    }

    /// Opens the repository at `path` with the program `program`.
    ///
    /// # Errors
    ///
    /// Not yet.
    pub fn open_with(program: impl Into<OsString>, path: impl AsRef<Path>) -> Result<Self, Error> {
        let _ = (program.into(), path.as_ref());
        Err(Error::Stopped)
    }

    /// The directory of the repository.
    pub fn git_dir(&self) -> &Path {
        let _ = (&self.program, &self.path);
        &self.git_dir
    }
}

impl Repository for GitRepository {
    type Reader = GitReader;
    type Commits = GitCommits;

    fn references(&self) -> Result<Vec<Reference>, Error> {
        Err(Error::Stopped)
    }

    fn head(&self) -> Result<Head, Error> {
        Err(Error::Stopped)
    }

    fn reader(&self) -> Result<GitReader, Error> {
        Err(Error::Stopped)
    }

    fn commits(&self, _reach: &[Oid], _leave_out: &[Oid]) -> Result<GitCommits, Error> {
        Err(Error::Stopped)
    }
}

/// A reader of objects over `git cat-file`.
#[derive(Debug)]
pub struct GitReader {
    id: u32,
}

impl GitReader {
    /// The id of the process of git behind this reader, as the system gives it.
    pub fn process_id(&self) -> u32 {
        self.id
    }
}

impl ObjectReader for GitReader {
    fn read_many<'a, I>(
        &'a mut self,
        ids: I,
        _limit: u64,
    ) -> impl Iterator<Item = Result<(Oid, Option<Object>), Error>> + 'a
    where
        I: IntoIterator<Item = Oid>,
        I::IntoIter: 'a,
    {
        ids.into_iter().map(|_| Err(Error::Stopped))
    }
}

/// The commits of a walk over `git rev-list`.
#[derive(Debug)]
pub struct GitCommits {
    id: u32,
}

impl GitCommits {
    /// The id of the process of git behind this walk, as the system gives it.
    pub fn process_id(&self) -> u32 {
        self.id
    }
}

impl Iterator for GitCommits {
    type Item = Result<CommitParents, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        None
    }
}
