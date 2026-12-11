//! A git repository as the import reads it: its references, its objects by id, and its
//! commits parents first.
//!
//! [`Repository`] is read-only and **blocking**: each call waits for its answer. The import
//! runs it on threads of its own, as many as it reads with at once, and keeps its other work
//! off them.
//!
//! # Readers in parallel
//!
//! A [`Repository`] is shared between threads; it **opens readers** of objects
//! ([`Repository::reader`]), one per thread, as many as the import wants. A reader is used
//! by one thread at a time, and readers do not wait for each other. Over `git`, each reader
//! is a process of its own.
//!
//! # Many objects at once
//!
//! [`ObjectReader::read_many`] takes the ids to read ahead of their answers, so that a
//! reader can ask for the next objects while the caller works on the last one: over `git`,
//! the pipe to it is never idle. The answers come in the order of the ids, one at a time:
//! the reader holds no more than the object it gives and the ids it asked for.
//!
//! # Large objects
//!
//! Each read gives a **limit**: an object larger than that many bytes comes back with its
//! kind and its size and **without its bytes**, which are not held. Urd refuses a content
//! larger than it can store; the import reports such an object instead of reading it.
//!
//! # Checks
//!
//! A repository need not hold what its ids say: git does not check what it reads from its
//! files, so a loose object under the wrong name, or a pack that lies, gives bytes whose
//! hash is not their id. A reader opened with [`Repository::reader`] hashes every object
//! whose bytes it gives, and answers [`Error::HashMismatch`] for one that does not hash to
//! its id.
//!
//! That hashes every byte read once. The import hashes the bytes of blobs anyway, as it
//! stores them, and checks the id it gets against the id the tree names; and it checks every
//! tree by the id of the tree of each commit, which it computes again from what it stored.
//! Hashing what it reads first would hash every byte twice, so it reads blobs and trees
//! through a reader opened with [`Repository::unchecked_reader`], which gives the bytes as
//! they are. Nothing else opens one.

use urd_git::oid::{Kind, Oid};

use crate::error::Error;

/// A git repository, read-only. See the [module documentation](self).
pub trait Repository: Send + Sync {
    /// A reader of objects.
    type Reader: ObjectReader + Send;
    /// The commits of a walk, parents first.
    type Commits: Iterator<Item = Result<CommitParents, Error>> + Send;

    /// Every reference under `refs/`, in the order of their names' bytes.
    ///
    /// A symbolic reference is listed with the id of the reference it names, and that
    /// name; one that names no reference that exists is not listed. `HEAD` is not
    /// listed: see [`head`](Self::head).
    ///
    /// # Errors
    ///
    /// If the references can't be read, or one of them names an object the repository does
    /// not have, or a tag that can't be peeled.
    fn references(&self) -> Result<Vec<Reference>, Error>;

    /// What `HEAD` is.
    ///
    /// # Errors
    ///
    /// If it can't be read.
    fn head(&self) -> Result<Head, Error>;

    /// A new reader of objects. It hashes each object whose bytes it gives, and compares
    /// the hash with the id asked for (see [Checks](self#checks)).
    ///
    /// # Errors
    ///
    /// If it can't be opened.
    fn reader(&self) -> Result<Self::Reader, Error>;

    /// A new reader of objects that gives their bytes as the repository holds them, **not
    /// hashed again**: for a caller that checks every object it reads in another way (see
    /// [Checks](self#checks)). Every other caller opens its readers with
    /// [`reader`](Self::reader).
    ///
    /// # Errors
    ///
    /// If it can't be opened.
    fn unchecked_reader(&self) -> Result<Self::Reader, Error>;

    /// The commits reachable from `reach` and not from `leave_out`, each after all of its
    /// parents, each once.
    ///
    /// Each id given may be that of a commit, or of a tag, which is peeled to the object at
    /// the end of its chain of tags. An id that does not come to a commit (a tree, a blob,
    /// a tag of one) is ignored, as git ignores it.
    ///
    /// The order is one in which every commit comes after its parents. Any two
    /// implementations give the same commits with the same parents, but they need not give
    /// them in the same order: a caller must not depend on more than that.
    ///
    /// The walk streams: what it holds does not grow with the history.
    ///
    /// # Errors
    ///
    /// [`Error::Missing`] if an id given, or the target of a tag on the way, is not in the
    /// repository. A history broken further down (a parent missing) fails during the walk:
    /// over `git`, with what git said.
    fn commits(&self, reach: &[Oid], leave_out: &[Oid]) -> Result<Self::Commits, Error>;
}

/// A reader of objects, opened by [`Repository::reader`]. See the [module
/// documentation](self).
///
/// # Errors
///
/// An error about one object ([`Error::HashMismatch`], [`Error::CollisionAttack`]) is given
/// in the place of its answer, and the reader goes on. Any other error ends the reading:
/// the reader then answers every later read with [`Error::Stopped`], and the caller opens
/// another.
pub trait ObjectReader {
    /// Reads the object `id`, with its bytes if it is at most `limit` bytes long. `None` if
    /// the repository does not have it.
    ///
    /// # Errors
    ///
    /// See the [trait's documentation](Self).
    fn read(&mut self, id: Oid, limit: u64) -> Result<Option<Object>, Error> {
        match self.read_many([id], limit).next() {
            Some(answer) => answer.map(|(_, object)| object),
            None => Err(Error::Stopped),
        }
    }

    /// Reads the objects `ids`, in their order, each with its bytes if it is at most
    /// `limit` bytes long: one answer per id, with the id, and `None` for an object the
    /// repository does not have.
    ///
    /// The reader asks for the next ids before their answers are taken, a bounded number
    /// ahead. If the iterator is dropped before its end, the answers already asked for are
    /// read and dropped at the next read of this reader.
    fn read_many<'a, I>(
        &'a mut self,
        ids: I,
        limit: u64,
    ) -> impl Iterator<Item = Result<(Oid, Option<Object>), Error>> + 'a
    where
        I: IntoIterator<Item = Oid>,
        I::IntoIter: 'a;
}

/// A reference of a repository.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reference {
    /// Its whole name, such as `refs/heads/main`, as bytes: git does not require a name to
    /// be UTF-8.
    pub name: Vec<u8>,
    /// The id it holds; for a symbolic reference, the id of the reference it names.
    pub target: Oid,
    /// If `target` is an annotated tag, the object at the end of its chain of tags, which is
    /// never a tag; `None` otherwise.
    pub peeled: Option<Oid>,
    /// If the reference is symbolic, the name of the reference it names.
    pub symbolic: Option<Vec<u8>>,
}

/// What `HEAD` is.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Head {
    /// `HEAD` names a reference, by its whole name, which may not exist yet: a branch on
    /// which nothing was committed.
    Symbolic(Vec<u8>),
    /// `HEAD` holds an id: it is detached.
    Detached(Oid),
}

/// An object read from a repository.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Object {
    /// Its kind.
    pub kind: Kind,
    /// Its size in bytes.
    pub size: u64,
    /// Its bytes, `size` of them, if `size` is at most the limit the read was given;
    /// `None` otherwise.
    pub bytes: Option<Vec<u8>>,
}

/// A commit of a walk, with its parents.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommitParents {
    /// The commit.
    pub id: Oid,
    /// Its parents, in the order the commit gives them.
    pub parents: Vec<Oid>,
}
