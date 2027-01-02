//! The errors of opening a repository, and the causes of the failures of its calls.

use std::error::Error;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use urd_meta::MetaError;
use urd_types::Hash;

use crate::layout::FORMAT_MARK;

/// Why [`Local::init`](crate::Local::init) or [`Local::open`](crate::Local::open) failed.
///
/// Whatever the error, the lock is free again and both stores are closed when it is
/// returned.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum OpenError {
    /// Another holder kept the lock of the repository for the whole wait
    /// ([`Options::with_lock_wait`](crate::Options::with_lock_wait)).
    Busy {
        /// The lock file.
        lock: PathBuf,
    },
    /// The directory is missing, or holds no `format`: it is no repository, or one whose
    /// making did not finish, which [`Local::init`](crate::Local::init) finishes.
    NotARepository {
        /// The directory.
        dir: PathBuf,
    },
    /// `format` holds something else than the mark of this version: a repository of a later
    /// version, or damage. Nothing is guessed, and nothing repaired.
    UnknownFormat {
        /// The file.
        file: PathBuf,
        /// Its first bytes: at most 64 of them.
        found: Vec<u8>,
    },
    /// [`Local::init`](crate::Local::init) found a repository in the directory already, and
    /// changed nothing.
    Exists {
        /// The directory.
        dir: PathBuf,
    },
    /// A repository lacks one of its stores: something outside this crate removed it, since
    /// a repository gets its `format` only once both are made. Opening never makes a new,
    /// empty store in its place.
    MissingStore {
        /// What is missing.
        path: PathBuf,
    },
    /// The disk failed, at `path`. Opening again may succeed.
    Io {
        /// Where.
        path: PathBuf,
        /// The error of the system.
        error: Arc<io::Error>,
    },
    /// The store of objects did not open.
    Objects {
        /// Its directory.
        dir: PathBuf,
        /// Whether the repository was left half made: [`Local::init`](crate::Local::init)
        /// found the store there, without `format`. It removed nothing.
        half_made: bool,
        /// Why the store did not open.
        error: urd_segstore::StoreError,
    },
    /// The metadata store did not open.
    Meta {
        /// Its file.
        file: PathBuf,
        /// Whether the repository was left half made: [`Local::init`](crate::Local::init)
        /// found the store there, without `format`. It removed nothing.
        half_made: bool,
        /// Why the store did not open.
        error: MetaError,
    },
}

impl OpenError {
    pub(crate) fn io(path: PathBuf, error: io::Error) -> Self {
        Self::Io {
            path,
            error: Arc::new(error),
        }
    }
}

/// Says that the store `what` at `path` does not open, and whether the repository was half
/// made.
fn store_failed(
    f: &mut fmt::Formatter<'_>,
    what: &str,
    path: &Path,
    half_made: bool,
    error: &dyn Error,
) -> fmt::Result {
    if half_made {
        write!(
            f,
            "the repository was left half made, without its format file, and its {what}, {}, \
             does not open (nothing was removed): {error}",
            path.display()
        )
    } else {
        write!(f, "the {what}, {}, does not open: {error}", path.display())
    }
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy { lock } => write!(
                f,
                "the repository is in use: another holds its lock, {}",
                lock.display()
            ),
            Self::NotARepository { dir } => write!(
                f,
                "{} is not a repository: it holds no format file",
                dir.display()
            ),
            Self::UnknownFormat { file, found } => write!(
                f,
                "{} holds \"{}\", not \"{}\": the repository may have been made by a later \
                 version of Urd",
                file.display(),
                found.escape_ascii(),
                FORMAT_MARK.escape_ascii()
            ),
            Self::Exists { dir } => write!(f, "{} is a repository already", dir.display()),
            Self::MissingStore { path } => write!(
                f,
                "{} is missing: the repository lost one of its stores",
                path.display()
            ),
            Self::Io { path, error } => {
                write!(f, "the disk failed at {}: {error}", path.display())
            }
            Self::Objects {
                dir,
                half_made,
                error,
            } => store_failed(f, "store of objects", dir, *half_made, error),
            Self::Meta {
                file,
                half_made,
                error,
            } => store_failed(f, "metadata store", file, *half_made, error),
        }
    }
}

impl Error for OpenError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { error, .. } => Some(&**error),
            Self::Objects { error, .. } => Some(error),
            Self::Meta { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// What went wrong below a call of a repository: the cause of the
/// [`StoreError::Failed`](urd_store::StoreError::Failed) that the call returns.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum CallError {
    /// The repository was closed.
    Closed,
    /// The repository was opened for reading only
    /// ([`Local::open_reading`](crate::Local::open_reading)): nothing was written.
    ReadOnly,
    /// The store of objects failed: its disk, damage it found, or it stopped after an
    /// earlier error of its disk.
    Objects(urd_segstore::StoreError),
    /// The metadata store failed: its disk, or it stopped after an earlier error.
    Meta(MetaError),
    /// The store of objects of a region failed, or did not open: its disk, damage it found,
    /// or it stopped after an earlier error of its disk.
    Region {
        /// The region.
        region: urd_store::RegionId,
        /// Why.
        error: urd_segstore::StoreError,
    },
    /// The store of objects returned an object whose tag is no type's: damage.
    UnknownTag {
        /// The object asked for.
        id: Hash,
        /// The tag of its frame.
        tag: u8,
    },
    /// A record's key was taken when it was set, and empty when it was read just after:
    /// something removed it through the metadata store, which nothing may do.
    RecordRemoved {
        /// The record's key.
        key: Vec<u8>,
    },
    /// The folder of the stores of the regions could not be read.
    RegionsDir(Arc<io::Error>),
    /// A store of objects of a bubble failed, or did not open, or its folder could not be
    /// moved or removed: its disk, damage it found, or it stopped after an earlier error of
    /// its disk.
    Bubble {
        /// The bubble.
        bubble: urd_store::BubbleId,
        /// Why.
        error: urd_segstore::StoreError,
    },
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("the repository is closed"),
            Self::ReadOnly => f.write_str("the repository was opened for reading only"),
            Self::Objects(error) => write!(f, "the store of objects failed: {error}"),
            Self::Meta(error) => write!(f, "the metadata store failed: {error}"),
            Self::Region { region, error } => {
                write!(f, "the store of objects of region {region} failed: {error}")
            }
            Self::UnknownTag { id, tag } => write!(
                f,
                "object {id} is stored with the tag {tag:#04x}, which is no type's: the store \
                 is damaged"
            ),
            Self::RecordRemoved { key } => write!(
                f,
                "record \"{}\" was taken, then removed",
                key.escape_ascii()
            ),
            Self::RegionsDir(error) => {
                write!(
                    f,
                    "the folder of the stores of the regions can't be read: {error}"
                )
            }
            Self::Bubble { bubble, error } => {
                write!(f, "the store of objects of bubble {bubble} failed: {error}")
            }
        }
    }
}

impl Error for CallError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Objects(error) | Self::Region { error, .. } | Self::Bubble { error, .. } => {
                Some(error)
            }
            Self::Meta(error) => Some(error),
            Self::RegionsDir(error) => Some(&**error),
            _ => None,
        }
    }
}

impl CallError {
    /// Whether it says that a copy of an object is damaged, as a read found it: a frame
    /// that fails its checks, or whose tag is no type's. Not a failure of the disk, which
    /// may pass.
    pub fn is_damage(&self) -> bool {
        match self {
            Self::Objects(error) | Self::Region { error, .. } | Self::Bubble { error, .. } => {
                matches!(error, urd_segstore::StoreError::Corrupt { .. })
            }
            Self::UnknownTag { .. } => true,
            _ => false,
        }
    }
}

/// Whether `error`, the failure of a read of an object of a [`Local`](crate::Local), says
/// that its copy is damaged ([`CallError::is_damage`]).
pub fn is_damage(error: &urd_store::StoreError) -> bool {
    match error {
        urd_store::StoreError::Failed(cause) => cause
            .downcast_ref::<CallError>()
            .is_some_and(CallError::is_damage),
        _ => false,
    }
}
