//! A git repository held in memory.
//!
//! The later stages of the import are tested in the simulation, where no process runs and
//! no disk is real. They read this repository instead of one on disk: it answers as
//! [`GitRepository`](crate::git::GitRepository) does on the same objects and references
//! (the tests of this crate run both on the same histories and compare every answer), so
//! that what an import does in a test is what it does on a real repository.
//!
//! Objects are put by their bytes, and named by the id those bytes have, so that every
//! object is what its id says; or, for the tests of what reads it, under an id they do not
//! have ([`MemoryRepository::insert_under`]), as a repository on disk that lies. A reader
//! hashes what it gives as one over git does, unless it is opened unchecked. References are
//! set by name. Walks are computed from the commits themselves.
//!
//! Where the two differ, it is in the words of a failure, not in whether there is one: on
//! a broken history (a parent missing, a tag of nothing), this one names the object that
//! is missing, and the other says what git said. And a walk here comes in an order of its
//! own, which is parents first, as the trait asks, but not git's.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use urd_git::commit::Commit;
use urd_git::oid::{CollisionAttack, Kind, Oid, oid};

use crate::error::Error;
use crate::peel;
use crate::source::{CommitParents, Head, Object, ObjectReader, Reference, Repository};

/// How many symbolic references git follows from one name, at most.
const SYMBOLIC_DEPTH: usize = 5;

/// A git repository in memory. See the [module documentation](self).
///
/// Cloning it is cheap: clones share what they hold until one of them changes.
#[derive(Clone, Debug)]
pub struct MemoryRepository {
    state: Arc<State>,
}

/// What a repository holds.
#[derive(Clone, Debug)]
struct State {
    objects: BTreeMap<Oid, Stored>,
    references: BTreeMap<Vec<u8>, Target>,
    head: Head,
}

/// An object, as it was put.
#[derive(Clone, Debug)]
struct Stored {
    kind: Kind,
    bytes: Arc<[u8]>,
}

/// What a reference holds.
#[derive(Clone, Debug)]
enum Target {
    Id(Oid),
    Symbolic(Vec<u8>),
}

impl Default for MemoryRepository {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryRepository {
    /// An empty repository: no object, no reference, and `HEAD` naming `refs/heads/main`.
    pub fn new() -> Self {
        Self {
            state: Arc::new(State {
                objects: BTreeMap::new(),
                references: BTreeMap::new(),
                head: Head::Symbolic(b"refs/heads/main".to_vec()),
            }),
        }
    }

    /// Puts the object of kind `kind` whose bytes are `bytes`, and gives its id. Putting an
    /// object that is there already changes nothing.
    ///
    /// # Errors
    ///
    /// [`CollisionAttack`] if the bytes are half of a known collision attack on SHA-1: they
    /// have no id, and are not put.
    pub fn insert(
        &mut self,
        kind: Kind,
        bytes: impl Into<Vec<u8>>,
    ) -> Result<Oid, CollisionAttack> {
        let bytes = bytes.into();
        let id = oid(kind, &bytes)?;
        if !self.state.objects.contains_key(&id) {
            Arc::make_mut(&mut self.state).objects.insert(
                id,
                Stored {
                    kind,
                    bytes: bytes.into(),
                },
            );
        }
        Ok(id)
    }

    /// Puts the object of kind `kind` whose bytes are `bytes` under the id `id`, which they
    /// need not have: a repository that lies, as a loose object of git under another name
    /// or a pack that lies. A reader that checks answers [`Error::HashMismatch`] for it; one
    /// opened unchecked gives the bytes. It replaces any object of that id.
    pub fn insert_under(&mut self, id: Oid, kind: Kind, bytes: impl Into<Vec<u8>>) {
        Arc::make_mut(&mut self.state).objects.insert(
            id,
            Stored {
                kind,
                bytes: bytes.into().into(),
            },
        );
    }

    /// Sets the reference `name`, a whole name such as `refs/heads/main`, to the id
    /// `target`. The object need not be there.
    pub fn set_reference(&mut self, name: impl Into<Vec<u8>>, target: Oid) {
        Arc::make_mut(&mut self.state)
            .references
            .insert(name.into(), Target::Id(target));
    }

    /// Sets the reference `name` to name the reference `target`, which need not exist.
    pub fn set_symbolic_reference(&mut self, name: impl Into<Vec<u8>>, target: impl Into<Vec<u8>>) {
        Arc::make_mut(&mut self.state)
            .references
            .insert(name.into(), Target::Symbolic(target.into()));
    }

    /// Removes the reference `name`, if there is one.
    pub fn remove_reference(&mut self, name: &[u8]) {
        if self.state.references.contains_key(name) {
            Arc::make_mut(&mut self.state).references.remove(name);
        }
    }

    /// Sets `HEAD`.
    pub fn set_head(&mut self, head: Head) {
        Arc::make_mut(&mut self.state).head = head;
    }
}

impl State {
    /// The id the reference `name` comes to, following symbolic references as git does;
    /// `None` if it comes to no reference.
    fn resolve(&self, name: &[u8]) -> Option<Oid> {
        let mut name = name;
        for _ in 0..=SYMBOLIC_DEPTH {
            match self.references.get(name)? {
                Target::Id(id) => return Some(*id),
                Target::Symbolic(to) => name = to,
            }
        }
        None
    }

    /// The object `id`, with its bytes if it is at most `limit` bytes long.
    fn object(&self, id: Oid, limit: u64) -> Option<Object> {
        self.objects.get(&id).map(|stored| {
            let size = stored.bytes.len() as u64;
            Object {
                kind: stored.kind,
                size,
                bytes: (size <= limit).then(|| stored.bytes.to_vec()),
            }
        })
    }

    /// The parents of the commit `id`.
    fn parents(&self, id: Oid) -> Result<Vec<Oid>, Error> {
        let stored = self.objects.get(&id).ok_or(Error::Missing(id))?;
        let corrupt = |what: &str| Error::Corrupt {
            id,
            what: what.to_owned(),
        };
        if stored.kind != Kind::Commit {
            return Err(corrupt(&format!(
                "a {} where a commit is needed",
                stored.kind
            )));
        }
        let commit =
            Commit::parse(&stored.bytes).map_err(|_| corrupt("a commit that does not read"))?;
        Ok(commit.parents().to_vec())
    }

    /// The commits reachable from `reach` and not from `leave_out`, parents first.
    fn walk(&self, reach: &[Oid], leave_out: &[Oid]) -> Result<Vec<CommitParents>, Error> {
        // Everything reachable from what is left out.
        let mut out: BTreeSet<Oid> = BTreeSet::new();
        let mut stack: Vec<Oid> = leave_out.to_vec();
        while let Some(id) = stack.pop() {
            if out.insert(id) {
                stack.extend(self.parents(id)?);
            }
        }
        // Depth first from each commit to reach: a commit is given once all of its parents
        // were.
        let mut walk = Vec::new();
        let mut done: BTreeSet<Oid> = BTreeSet::new();
        for &start in reach {
            if out.contains(&start) || done.contains(&start) {
                continue;
            }
            // Each commit on the path, with its parents and how many of them were seen.
            let mut path: Vec<(Oid, Vec<Oid>, usize)> = vec![(start, self.parents(start)?, 0)];
            while let Some((id, parents, seen)) = path.last_mut() {
                if let Some(&parent) = parents.get(*seen) {
                    *seen += 1;
                    if !out.contains(&parent) && !done.contains(&parent) {
                        let grandparents = self.parents(parent)?;
                        path.push((parent, grandparents, 0));
                    }
                } else {
                    let id = *id;
                    let parents = std::mem::take(parents);
                    path.pop();
                    done.insert(id);
                    walk.push(CommitParents { id, parents });
                }
            }
        }
        Ok(walk)
    }
}

impl Repository for MemoryRepository {
    type Reader = MemoryReader;
    type Commits = std::vec::IntoIter<Result<CommitParents, Error>>;

    fn references(&self) -> Result<Vec<Reference>, Error> {
        let state = &self.state;
        let mut references = Vec::new();
        for (name, target) in &state.references {
            // A symbolic reference that comes to nothing is not listed, as git does not.
            let Some(id) = state.resolve(name) else {
                continue;
            };
            let stored = state.objects.get(&id).ok_or(Error::Missing(id))?;
            let peeled = if stored.kind == Kind::Tag {
                let mut reader = self.reader()?;
                peel::to_end(&mut reader, id)?
            } else {
                None
            };
            references.push(Reference {
                name: name.clone(),
                target: id,
                peeled,
                symbolic: match target {
                    Target::Symbolic(to) => Some(to.clone()),
                    Target::Id(_) => None,
                },
            });
        }
        Ok(references)
    }

    fn head(&self) -> Result<Head, Error> {
        Ok(self.state.head.clone())
    }

    fn reader(&self) -> Result<MemoryReader, Error> {
        Ok(MemoryReader {
            state: Arc::clone(&self.state),
            check: true,
        })
    }

    fn unchecked_reader(&self) -> Result<MemoryReader, Error> {
        Ok(MemoryReader {
            state: Arc::clone(&self.state),
            check: false,
        })
    }

    fn commits(&self, reach: &[Oid], leave_out: &[Oid]) -> Result<Self::Commits, Error> {
        let mut reader = self.reader()?;
        let reach = peel::to_commits(&mut reader, reach)?;
        let leave_out = peel::to_commits(&mut reader, leave_out)?;
        // A history broken further down fails as the walk is read, as git's does.
        let walk = match self.state.walk(&reach, &leave_out) {
            Ok(walk) => walk.into_iter().map(Ok).collect(),
            Err(error) => vec![Err(error)],
        };
        Ok(walk.into_iter())
    }
}

/// A reader of the objects of a [`MemoryRepository`], which sees the repository as it was
/// when the reader was opened.
#[derive(Clone, Debug)]
pub struct MemoryReader {
    state: Arc<State>,
    /// Whether it hashes the bytes it gives, as a reader over git does.
    check: bool,
}

impl ObjectReader for MemoryReader {
    fn read_many<'a, I>(
        &'a mut self,
        ids: I,
        limit: u64,
    ) -> impl Iterator<Item = Result<(Oid, Option<Object>), Error>> + 'a
    where
        I: IntoIterator<Item = Oid>,
        I::IntoIter: 'a,
    {
        let (state, check) = (&self.state, self.check);
        ids.into_iter().map(move |id| {
            let object = state.object(id, limit);
            if let Some(Object {
                kind,
                bytes: Some(bytes),
                ..
            }) = object.as_ref().filter(|_| check)
            {
                match oid(*kind, bytes) {
                    Ok(found) if found == id => {}
                    Ok(found) => return Err(Error::HashMismatch { id, found }),
                    Err(_) => return Err(Error::CollisionAttack { id }),
                }
            }
            Ok((id, object))
        })
    }
}
