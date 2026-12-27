//! What a caller may do to an inode, for a backend whose kernel asks, as an NFS client does
//! with its `ACCESS` call: the inodes belong to the daemon's user, their modes are as the
//! workspace keeps them, and the answer is what the kernel would give a caller for an inode
//! of that owner and mode.

use std::ops::{BitAnd, BitOr, Not};

use urd_env::{Env, FileOf};

use crate::error::Errno;
use crate::overlay::Overlay;
use crate::request::Attr;
use crate::source::Source;
use crate::vfs::Vfs;

/// Rights a caller may have on an inode, as bits: the bits of the `ACCESS` call of NFS version 3.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Access(pub u32);

impl Access {
    /// Reading a file's content, or listing a directory.
    pub const READ: Self = Self(0x01);
    /// Looking up a name in a directory.
    pub const LOOKUP: Self = Self(0x02);
    /// Changing a file's content, or a directory's entries.
    pub const MODIFY: Self = Self(0x04);
    /// Adding to a file's content, or entries to a directory.
    pub const EXTEND: Self = Self(0x08);
    /// Removing an entry from a directory.
    pub const DELETE: Self = Self(0x10);
    /// Executing a file.
    pub const EXECUTE: Self = Self(0x20);
    /// Every right.
    pub const ALL: Self = Self(0x3f);

    /// Whether every right of `other` is in it.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for Access {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitAnd for Access {
    type Output = Self;

    fn bitand(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

impl Not for Access {
    type Output = Self;

    fn not(self) -> Self {
        Self(!self.0 & Self::ALL.0)
    }
}

/// Whom the inodes belong to: the daemon's user and group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Owner {
    /// The user.
    pub uid: u32,
    /// The group.
    pub gid: u32,
}

/// Who asks: a user, its group, and the groups it is in besides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Caller<'a> {
    /// The user.
    pub uid: u32,
    /// Its group.
    pub gid: u32,
    /// The groups it is in besides.
    pub groups: &'a [u32],
}

/// The rights among `want` that `caller` has on an inode of attributes `attr` that belongs
/// to `owner`.
#[must_use]
pub fn access(attr: &Attr, owner: Owner, caller: &Caller<'_>, want: Access) -> Access {
    let _ = (attr, owner, caller, want);
    Access::default()
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Vfs<E, S, O> {
    /// The attributes of the inode `ino`, and the rights among `want` that `caller` has on
    /// it, the inodes belonging to `owner` ([`access`]).
    ///
    /// # Errors
    ///
    /// `ESTALE` if the inode is gone.
    pub async fn access(
        &self,
        ino: u64,
        owner: Owner,
        caller: &Caller<'_>,
        want: Access,
    ) -> Result<(Attr, Access), Errno> {
        let attr = self.run(|state| state.attr(ino)).await?;
        Ok((attr, access(&attr, owner, caller, want)))
    }
}
