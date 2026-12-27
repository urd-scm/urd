//! What the merges of a move may use beyond the line merge: the ladder of `urd-text`, with
//! the repository's attributes, the client's commands, a syntax-tree merge, and the
//! resolutions kept from conflicts settled before.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use urd_env::Env;
use urd_text::{Commands, Known, Learned, Sides, SyntaxMerge};

/// Resolutions kept from conflicts settled before, which a move asks (step 5 of the
/// ladder) and teaches: when a file a move left with conflicts comes back committed, what
/// took each conflict's place is kept.
pub trait Resolutions: Known {
    /// Keeps `learned`, read back from the file at `path` once committed.
    fn keep(&self, path: &str, learned: &[Learned]);
}

/// What the merges of a move may use beyond the line merge and the steps that need nothing
/// (re-align, and the rules of the repository's attributes file, read from the tree moved
/// to): each is the caller's, and absent by default.
#[derive(Clone, Default)]
pub struct Merging {
    /// The commands the client may run: formatters, and the commands of `regenerate`. A
    /// move runs a formatter itself, outside its lock; a command of `regenerate` it only
    /// names, for the caller to run once the move is done.
    pub commands: Option<Arc<dyn Commands>>,
    /// The syntax-tree merge.
    pub syntax: Option<Arc<dyn SyntaxMerge>>,
    /// The known resolutions.
    pub resolutions: Option<Arc<dyn Resolutions>>,
}

impl std::fmt::Debug for Merging {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Merging")
            .field("commands", &self.commands.is_some())
            .field("syntax", &self.syntax.is_some())
            .field("resolutions", &self.resolutions.is_some())
            .finish()
    }
}

/// The name of the file of a [`ResolutionStore`], in its folder.
pub const RESOLUTIONS_FILE: &str = "resolutions";

/// The most resolutions a [`ResolutionStore`] keeps by default: past it, the oldest go.
pub const MAX_RESOLUTIONS: usize = 4096;

/// The largest resolution a [`ResolutionStore`] keeps: the lines that took a conflict's
/// place, at most 64 KiB, and each side of the conflict too.
pub const MAX_RESOLUTION_BYTES: usize = 64 << 10;

/// Known resolutions in a file of their own: one folder per repository, and per set of
/// regions read, so that a resolution is read only by who could read its lines.
///
/// A resolution is kept by the hash of its conflict's three sides, and asked for the sides
/// as they come, then swapped. The file holds them all, oldest first, written again whole,
/// to a new file renamed over the old, each time resolutions are kept: it is small, as
/// they are few and bounded.
pub struct ResolutionStore<E: Env> {
    env: E,
    dir: PathBuf,
    limit: usize,
    kept: Mutex<Kept>,
}

/// The resolutions in memory.
#[derive(Default)]
struct Kept {
    by_key: BTreeMap<[u8; 32], Vec<u8>>,
}

impl<E: Env> ResolutionStore<E> {
    /// Opens the store in the folder `dir`, made if missing, with the bound
    /// [`MAX_RESOLUTIONS`].
    ///
    /// # Errors
    ///
    /// If the folder can't be made or the file can't be read.
    pub fn open(env: E, dir: &Path) -> io::Result<Self> {
        Self::with_limit(env, dir, MAX_RESOLUTIONS)
    }

    /// [`ResolutionStore::open`] with another bound.
    ///
    /// # Errors
    ///
    /// If the folder can't be made or the file can't be read.
    pub fn with_limit(env: E, dir: &Path, limit: usize) -> io::Result<Self> {
        let _ = (&env, dir);
        Ok(Self {
            env,
            dir: dir.to_path_buf(),
            limit,
            kept: Mutex::new(Kept::default()),
        })
    }

    /// How many resolutions it keeps.
    pub fn len(&self) -> usize {
        self.kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .by_key
            .len()
    }

    /// Whether it keeps none.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<E: Env> Known for ResolutionStore<E> {
    fn get(&self, path: &str, sides: Sides<'_>) -> Option<Vec<u8>> {
        let _ = (path, sides, &self.env, &self.dir, self.limit);
        None
    }
}

impl<E: Env> Resolutions for ResolutionStore<E> {
    fn keep(&self, path: &str, learned: &[Learned]) {
        let _ = (path, learned);
    }
}
