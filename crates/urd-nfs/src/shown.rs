//! What the mount shows past the core, as a FUSE mount of the daemon shows it:
//!
//! - At the top, `.urd`, a read-only folder that holds one file, `mount`, which tells the
//!   command line which working copy of which daemon the mount is. It hides any entry of
//!   that name in the base, as a working copy's own folder does.
//! - The folders of the regions the user doesn't read are left out: not listed, not found,
//!   and no entry may be made in their place.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::SystemTime;

use urd_vfs::{Attr, Kind, ROOT};

use crate::proto::Status;

/// The inode number of `.urd`, at the top: far above any number the core gives, which
/// counts up from 1.
pub const URD_DIR_INO: u64 = u64::MAX - 1;

/// The inode number of `.urd/mount`.
pub const URD_FILE_INO: u64 = u64::MAX - 2;

/// The name of the mount's own folder, at its top.
pub const URD_DIR_NAME: &[u8] = b".urd";

/// The name of the file in it that tells which working copy the mount is.
pub const URD_FILE_NAME: &[u8] = b"mount";

/// The folders left out of a mount: for each directory, by inode number, the names of its
/// entries that are not shown.
pub type Hidden = BTreeMap<u64, BTreeSet<Vec<u8>>>;

/// What the mount adds to the core, and what it leaves out.
#[derive(Debug)]
pub(crate) struct Shown {
    /// The bytes of `.urd/mount`, if the mount shows `.urd`.
    urd: Option<Arc<[u8]>>,
    hidden: Hidden,
    /// The time shown for `.urd` and its file.
    time: SystemTime,
}

impl Shown {
    pub(crate) fn new(urd: Option<Vec<u8>>, hidden: Hidden, time: SystemTime) -> Self {
        Self {
            urd: urd.map(Into::into),
            hidden,
            time,
        }
    }

    /// Whether the mount shows `.urd`.
    pub(crate) fn shows_urd(&self) -> bool {
        self.urd.is_some()
    }

    /// Whether `ino` is one the mount adds: `.urd` or its file.
    pub(crate) fn is_synthetic(&self, ino: u64) -> bool {
        self.urd.is_some() && (ino == URD_DIR_INO || ino == URD_FILE_INO)
    }

    /// Whether `parent`'s entry `name` is `.urd`.
    pub(crate) fn is_urd(&self, parent: u64, name: &[u8]) -> bool {
        self.urd.is_some() && parent == ROOT && name == URD_DIR_NAME
    }

    /// Whether `parent`'s entry `name` is a folder left out.
    pub(crate) fn is_hidden(&self, parent: u64, name: &[u8]) -> bool {
        self.hidden
            .get(&parent)
            .is_some_and(|names| names.contains(name))
    }

    /// Whether the core's entry `name` of `dir` is left out of a listing: a folder left
    /// out, or an entry of the base named as the mount's own folder.
    pub(crate) fn left_out(&self, dir: u64, name: &[u8]) -> bool {
        self.is_urd(dir, name) || self.is_hidden(dir, name)
    }

    /// The bytes of `.urd/mount`.
    pub(crate) fn urd_bytes(&self) -> &[u8] {
        self.urd.as_deref().unwrap_or_default()
    }

    /// The attributes of a node the mount adds.
    pub(crate) fn attr(&self, ino: u64) -> Attr {
        let (kind, perm, size) = if ino == URD_DIR_INO {
            (Kind::Dir, 0o555, 0)
        } else {
            (Kind::File, 0o444, self.urd_bytes().len() as u64)
        };
        Attr {
            ino,
            kind,
            size,
            perm,
            nlink: 1,
            mtime: self.time,
            ctime: self.time,
            atime: self.time,
        }
    }

    /// The answer to a lookup of `parent`'s `name` the mount gives itself, if it gives one:
    /// `.urd`, what is in it, or a folder left out.
    pub(crate) fn lookup(&self, parent: u64, name: &[u8]) -> Option<Result<Attr, Status>> {
        if self.is_urd(parent, name) {
            return Some(Ok(self.attr(URD_DIR_INO)));
        }
        if self.is_synthetic(parent) {
            return Some(match (parent, name) {
                (URD_DIR_INO, URD_FILE_NAME) => Ok(self.attr(URD_FILE_INO)),
                (URD_DIR_INO, b".") => Ok(self.attr(URD_DIR_INO)),
                (URD_DIR_INO, b"..") => Err(Status::Inval),
                (URD_DIR_INO, _) => Err(Status::NoEnt),
                _ => Err(Status::NotDir),
            });
        }
        self.is_hidden(parent, name).then_some(Err(Status::NoEnt))
    }

    /// Why an entry may not be made at `parent`'s `name`, if it may not: in `.urd`, at
    /// `.urd`'s own name (it is there), or where a folder is left out.
    pub(crate) fn refuse_new(&self, parent: u64, name: &[u8]) -> Option<Status> {
        if self.is_synthetic(parent) {
            Some(Status::Access)
        } else if self.is_urd(parent, name) {
            Some(Status::Exist)
        } else if self.is_hidden(parent, name) {
            Some(Status::Access)
        } else {
            None
        }
    }

    /// Why `parent`'s entry `name` may not be removed, moved, or replaced by a move, if it
    /// may not.
    pub(crate) fn refuse_gone(&self, parent: u64, name: &[u8]) -> Option<Status> {
        if self.is_synthetic(parent) || self.is_urd(parent, name) {
            Some(Status::Perm)
        } else if self.is_hidden(parent, name) {
            Some(Status::NoEnt)
        } else {
            None
        }
    }
}
