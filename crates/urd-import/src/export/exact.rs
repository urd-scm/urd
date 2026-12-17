//! The exact export: a history written to a repository of git as git's own objects.
//!
//! Not written yet: the interface only, for its tests.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use urd_engine::{RepoApi, SourceName};
use urd_env::Env;
use urd_git::oid::Oid;
pub use urd_git::pack::Level;
use urd_types::id::ChangesetId;

use super::{CommitReport, Commits, Export, ExportError, RefReport, TagReport};

/// The most objects a pack holds by default.
pub const PACK_LIMIT: usize = 1 << 21;

/// Where an exact export goes, and how.
#[derive(Clone, Debug)]
pub struct GitTarget {
    /// The repository of git.
    pub path: PathBuf,
    /// The program of git.
    pub program: OsString,
    /// The source whose map names the commits the target's references hold.
    pub source: Option<SourceName>,
    /// The level of compression of the objects.
    pub level: Level,
    /// The most objects a pack holds.
    pub pack_limit: usize,
}

impl GitTarget {
    /// The repository at `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            program: OsString::from("git"),
            source: None,
            level: Level::FAST,
            pack_limit: PACK_LIMIT,
        }
    }

    /// The same, with the map of `source`.
    #[must_use]
    pub fn with_source(mut self, source: SourceName) -> Self {
        self.source = Some(source);
        self
    }

    /// The same, with packs of at most `limit` objects.
    #[must_use]
    pub fn with_pack_limit(mut self, limit: usize) -> Self {
        self.pack_limit = limit;
        self
    }
}

/// How many objects of each kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Objects {
    /// Commits.
    pub commits: u64,
    /// Trees.
    pub trees: u64,
    /// Blobs.
    pub blobs: u64,
    /// Tags.
    pub tags: u64,
}

/// An object a tree names that could not be written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Missing {
    /// The changeset whose tree first named it.
    pub changeset: ChangesetId,
    /// Its path.
    pub path: Vec<u8>,
    /// Its mode.
    pub mode: String,
    /// Its id.
    pub id: Oid,
}

/// A pack written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackWritten {
    /// Its objects.
    pub objects: u32,
    /// Its bytes.
    pub bytes: u64,
}

/// What an exact export did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitReport {
    /// The commits.
    pub commits: Commits,
    /// The objects written.
    pub written: Objects,
    /// The objects the target had.
    pub found: Objects,
    /// The refs set.
    pub refs: Vec<RefReport>,
    /// The tags set.
    pub tags: Vec<TagReport>,
    /// The objects that could not be written.
    pub missing: Vec<Missing>,
    /// The packs.
    pub packs: Vec<PackWritten>,
    /// The time of `git index-pack`.
    pub index_pack: Duration,
    /// Whether the target was made.
    pub created: bool,
}

/// Exports `export` of `api` to the repository of git `target`.
///
/// # Errors
///
/// Always, for now.
pub async fn to_git<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    export: &Export,
    target: &GitTarget,
    each: impl FnMut(&CommitReport),
) -> Result<GitReport, ExportError> {
    let _ = (env, api, export, target, each);
    Err(ExportError::NoTag(urd_engine::RefName::new("x").map_err(
        |_| ExportError::Damaged {
            changeset: ChangesetId::from_hash(urd_types::Hash::from_bytes([0; 32])),
            what: String::new(),
        },
    )?))
}
