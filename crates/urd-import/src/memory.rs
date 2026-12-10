//! A git repository held in memory.

use std::sync::Arc;

use urd_git::oid::{CollisionAttack, Kind, Oid};

use crate::error::Error;
use crate::source::{CommitParents, Head, Object, ObjectReader, Reference, Repository};

/// A git repository in memory.
#[derive(Clone, Debug, Default)]
pub struct MemoryRepository {
    state: Arc<()>,
}

impl MemoryRepository {
    /// An empty repository.
    pub fn new() -> Self {
        Self::default()
    }

    /// Puts an object.
    ///
    /// # Errors
    ///
    /// Not yet.
    pub fn insert(
        &mut self,
        kind: Kind,
        bytes: impl Into<Vec<u8>>,
    ) -> Result<Oid, CollisionAttack> {
        let _ = (kind, bytes.into(), &self.state);
        Err(CollisionAttack)
    }

    /// Sets a reference.
    pub fn set_reference(&mut self, name: impl Into<Vec<u8>>, target: Oid) {
        let _ = (name.into(), target);
    }

    /// Sets a symbolic reference.
    pub fn set_symbolic_reference(&mut self, name: impl Into<Vec<u8>>, target: impl Into<Vec<u8>>) {
        let _ = (name.into(), target.into());
    }

    /// Removes a reference.
    pub fn remove_reference(&mut self, name: &[u8]) {
        let _ = name;
    }

    /// Sets `HEAD`.
    pub fn set_head(&mut self, head: Head) {
        let _ = head;
    }
}

impl Repository for MemoryRepository {
    type Reader = MemoryReader;
    type Commits = std::vec::IntoIter<Result<CommitParents, Error>>;

    fn references(&self) -> Result<Vec<Reference>, Error> {
        Err(Error::Stopped)
    }

    fn head(&self) -> Result<Head, Error> {
        Err(Error::Stopped)
    }

    fn reader(&self) -> Result<MemoryReader, Error> {
        Err(Error::Stopped)
    }

    fn commits(&self, _reach: &[Oid], _leave_out: &[Oid]) -> Result<Self::Commits, Error> {
        Err(Error::Stopped)
    }
}

/// A reader of the objects of a [`MemoryRepository`].
#[derive(Clone, Debug)]
pub struct MemoryReader {
    state: Arc<()>,
}

impl ObjectReader for MemoryReader {
    fn read_many<'a, I>(
        &'a mut self,
        ids: I,
        _limit: u64,
    ) -> impl Iterator<Item = Result<(Oid, Option<Object>), Error>> + 'a
    where
        I: IntoIterator<Item = Oid>,
        I::IntoIter: 'a,
    {
        let _ = &self.state;
        ids.into_iter().map(|_| Err(Error::Stopped))
    }
}
