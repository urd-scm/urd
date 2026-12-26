//! NFS v3 (RFC 1813): the procedures, each mapped to the calls of the core.
//!
//! - File handles: the workspace's salt and the inode number, 16 bytes. The core keeps its
//!   numbers across restarts, so a handle stays valid as long as its inode exists.
//! - WRITE answers `UNSTABLE` with a verifier of the run, and COMMIT is the core's `fsync`:
//!   the client keeps what it wrote until a COMMIT of the same run says it is durable, and
//!   sends it again after a restart. A WRITE asked stable is synced before its answer.
//! - READDIR and READDIRPLUS: the cookie of an entry is a hash of its name, and a folder is
//!   listed in the order of the hashes, so a place in it holds whatever changes between two
//!   pages and across restarts, with no state and no verifier. `.` is 1, `..` is 2.
//! - ACCESS answers from the permission bits; the owner of every inode is the server's user.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use urd_vfs::{Attr, DirEntry, Errno, Kind, OpenFlags, RenameFlags, RequestFs, SetAttr, TimeSet};

use super::{Server, rpc};
use crate::handles;
use crate::xdr::{Dec, Enc, Garbage};

pub const OK: u32 = 0;
pub const PERM: u32 = 1;
pub const NOENT: u32 = 2;
pub const IO: u32 = 5;
pub const EXIST: u32 = 17;
pub const NOTDIR: u32 = 20;
pub const ISDIR: u32 = 21;
pub const INVAL: u32 = 22;
pub const FBIG: u32 = 27;
pub const NOSPC: u32 = 28;
pub const NAMETOOLONG: u32 = 63;
pub const NOTEMPTY: u32 = 66;
pub const STALE: u32 = 70;
pub const BADHANDLE: u32 = 10_001;
pub const NOT_SYNC: u32 = 10_002;
pub const NOTSUPP: u32 = 10_004;

pub const UNSTABLE: u32 = 0;
pub const DATA_SYNC: u32 = 1;
pub const FILE_SYNC: u32 = 2;

const MAX_IO: u32 = 1 << 20;

/// The status of the core's error.
pub fn status(errno: Errno) -> u32 {
    match errno {
        Errno::Perm => PERM,
        Errno::NoEnt => NOENT,
        Errno::Exist => EXIST,
        Errno::NotDir => NOTDIR,
        Errno::IsDir => ISDIR,
        Errno::Inval | Errno::Loop | Errno::IlSeq => INVAL,
        Errno::FBig => FBIG,
        Errno::NoSpc => NOSPC,
        Errno::NameTooLong => NAMETOOLONG,
        Errno::NotEmpty => NOTEMPTY,
        Errno::Stale => STALE,
        Errno::NotSup => NOTSUPP,
        _ => IO,
    }
}

type R = Result<(), Garbage>;
/// A decoded file handle: the inode, or the status that refuses it.
type Fh = Result<u64, u32>;

/// What a SETATTR, CREATE or MKDIR sets.
#[derive(Clone, Copy, Debug, Default)]
struct Sattr {
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    size: Option<u64>,
    atime: Option<TimeSet>,
    mtime: Option<TimeSet>,
}

fn time_of(dec: &mut Dec<'_>) -> Result<SystemTime, Garbage> {
    let (secs, nanos) = (dec.u32()?, dec.u32()?);
    Ok(UNIX_EPOCH + Duration::new(u64::from(secs), nanos.min(999_999_999)))
}

fn set_time(dec: &mut Dec<'_>) -> Result<Option<TimeSet>, Garbage> {
    Ok(match dec.u32()? {
        0 => None,
        1 => Some(TimeSet::Now),
        2 => Some(TimeSet::At(time_of(dec)?)),
        _ => return Err(Garbage),
    })
}

fn sattr(dec: &mut Dec<'_>) -> Result<Sattr, Garbage> {
    let mode = if dec.bool()? { Some(dec.u32()?) } else { None };
    let uid = if dec.bool()? { Some(dec.u32()?) } else { None };
    let gid = if dec.bool()? { Some(dec.u32()?) } else { None };
    let size = if dec.bool()? { Some(dec.u64()?) } else { None };
    Ok(Sattr {
        mode,
        uid,
        gid,
        size,
        atime: set_time(dec)?,
        mtime: set_time(dec)?,
    })
}

fn nfstime(time: SystemTime) -> (u32, u32) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => (
            u32::try_from(after.as_secs()).unwrap_or(u32::MAX),
            after.subsec_nanos(),
        ),
        Err(_) => (0, 0),
    }
}

fn put_time(enc: &mut Enc, time: SystemTime) {
    let (secs, nanos) = nfstime(time);
    enc.u32(secs).u32(nanos);
}

fn ftype(kind: Kind) -> u32 {
    match kind {
        Kind::File => 1,
        Kind::Dir => 2,
        Kind::Symlink => 5,
    }
}

/// The size of an `entryplus3` of a name of `len` bytes, with its marker.
fn plus_size(len: usize) -> usize {
    4 + 8 + 4 + len.next_multiple_of(4) + 8 + 4 + 84 + 4 + 4 + 16
}

/// The size of an `entry3` of a name of `len` bytes, with its marker.
fn entry_size(len: usize) -> usize {
    4 + 8 + 4 + len.next_multiple_of(4) + 8
}

/// The cookie of a name: 64-bit FNV-1a, halved (some clients take cookies as signed) and
/// kept above `..`.
fn cookie_of(name: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in name {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash >> 1).max(3)
}

impl<F: RequestFs + 'static> Server<F> {
    pub(super) async fn nfs(
        self: std::sync::Arc<Self>,
        call: rpc::Call,
        record: Vec<u8>,
    ) -> Vec<u8> {
        let mut a = Dec::new(&record[call.args..]);
        let mut e = rpc::accepted(call.xid, rpc::SUCCESS, 256);
        let done = match call.proc_ {
            0 => Ok(()),
            1 => self.getattr(&mut a, &mut e).await,
            2 => self.setattr(&mut a, &mut e).await,
            3 => self.lookup(&mut a, &mut e).await,
            4 => self.access(&mut a, &mut e, call.caller).await,
            5 => self.readlink(&mut a, &mut e).await,
            6 => self.read(&mut a, &mut e).await,
            7 => self.write(&mut a, &mut e).await,
            8 => self.create(&mut a, &mut e).await,
            9 => self.mkdir(&mut a, &mut e).await,
            10 => self.symlink(&mut a, &mut e).await,
            // MKNOD: a repository keeps no devices, sockets or pipes.
            11 => {
                e.u32(NOTSUPP).bool(false).bool(false);
                Ok(())
            }
            12 => self.remove(&mut a, &mut e, false).await,
            13 => self.remove(&mut a, &mut e, true).await,
            14 => self.rename(&mut a, &mut e).await,
            // LINK: no hard links.
            15 => {
                e.u32(NOTSUPP).bool(false).bool(false).bool(false);
                Ok(())
            }
            16 => self.readdir(&mut a, &mut e, false).await,
            17 => self.readdir(&mut a, &mut e, true).await,
            18 => self.fsstat(&mut a, &mut e).await,
            19 => self.fsinfo(&mut a, &mut e).await,
            20 => self.pathconf(&mut a, &mut e).await,
            21 => self.commit(&mut a, &mut e).await,
            _ => return rpc::bare(call.xid, rpc::PROC_UNAVAIL),
        };
        match done {
            Ok(()) => rpc::finish(e),
            Err(Garbage) => rpc::bare(call.xid, rpc::GARBAGE_ARGS),
        }
    }

    fn handle(&self, a: &mut Dec<'_>) -> Result<Fh, Garbage> {
        let fh = a.opaque(64)?;
        if fh.len() != 16 {
            return Ok(Err(BADHANDLE));
        }
        let salt = u64::from_be_bytes(fh[..8].try_into().map_err(|_| Garbage)?);
        let ino = u64::from_be_bytes(fh[8..].try_into().map_err(|_| Garbage)?);
        Ok(if salt == self.salt {
            Ok(ino)
        } else {
            Err(STALE)
        })
    }

    fn dirop(&self, a: &mut Dec<'_>) -> Result<(Fh, Vec<u8>), Garbage> {
        let dir = self.handle(a)?;
        let name = a.opaque(1024)?.to_vec();
        Ok((dir, name))
    }

    fn fattr(&self, e: &mut Enc, attr: &Attr) {
        e.u32(ftype(attr.kind))
            .u32(u32::from(attr.perm))
            .u32(attr.nlink)
            .u32(self.uid)
            .u32(self.gid)
            .u64(attr.size)
            .u64(attr.size.next_multiple_of(4096))
            .u32(0)
            .u32(0)
            .u64(self.salt)
            .u64(attr.ino);
        put_time(e, attr.atime);
        put_time(e, attr.mtime);
        put_time(e, attr.ctime);
    }

    fn post_op(&self, e: &mut Enc, attr: Option<&Attr>) {
        match attr {
            Some(attr) => {
                e.bool(true);
                self.fattr(e, attr);
            }
            None => {
                e.bool(false);
            }
        }
    }

    fn wcc(&self, e: &mut Enc, pre: Option<&Attr>, post: Option<&Attr>) {
        match pre {
            Some(pre) => {
                e.bool(true).u64(pre.size);
                put_time(e, pre.mtime);
                put_time(e, pre.ctime);
            }
            None => {
                e.bool(false);
            }
        }
        self.post_op(e, post);
    }

    fn post_fh(&self, e: &mut Enc, ino: u64) {
        e.bool(true).opaque(&self.fh(ino));
    }

    async fn attr(&self, ino: u64) -> Option<Attr> {
        self.fs.getattr(ino).await.ok()
    }

    async fn getattr(&self, a: &mut Dec<'_>, e: &mut Enc) -> R {
        let ino = self.handle(a)?;
        let attr = match ino {
            Ok(ino) => self.fs.getattr(ino).await.map_err(status),
            Err(refused) => Err(refused),
        };
        match attr {
            Ok(attr) => {
                e.u32(OK);
                self.fattr(e, &attr);
            }
            Err(refused) => {
                e.u32(refused);
            }
        }
        Ok(())
    }

    async fn setattr(&self, a: &mut Dec<'_>, e: &mut Enc) -> R {
        let ino = self.handle(a)?;
        let set = sattr(a)?;
        let guard = if a.bool()? { Some(time_of(a)?) } else { None };
        let ino = match ino {
            Ok(ino) => ino,
            Err(refused) => {
                e.u32(refused);
                self.wcc(e, None, None);
                return Ok(());
            }
        };
        let pre = self.attr(ino).await;
        if let (Some(guard), Some(pre)) = (guard, &pre)
            && nfstime(guard) != nfstime(pre.ctime)
        {
            e.u32(NOT_SYNC);
            self.wcc(e, Some(pre), Some(pre));
            return Ok(());
        }
        if set.uid.is_some_and(|uid| uid != self.uid) || set.gid.is_some_and(|gid| gid != self.gid)
        {
            e.u32(PERM);
            self.wcc(e, pre.as_ref(), pre.as_ref());
            return Ok(());
        }
        let change = SetAttr {
            size: set.size,
            perm: set.mode.map(|mode| (mode & 0o7777) as u16),
            atime: set.atime,
            mtime: set.mtime,
        };
        match self.fs.setattr(ino, None, change).await {
            Ok(attr) => {
                e.u32(OK);
                self.wcc(e, pre.as_ref(), Some(&attr));
            }
            Err(error) => {
                e.u32(status(error));
                let post = self.attr(ino).await;
                self.wcc(e, pre.as_ref(), post.as_ref());
            }
        }
        Ok(())
    }

    async fn lookup(&self, a: &mut Dec<'_>, e: &mut Enc) -> R {
        let (dir, name) = self.dirop(a)?;
        let dir = match dir {
            Ok(dir) => dir,
            Err(refused) => {
                e.u32(refused).bool(false);
                return Ok(());
            }
        };
        match self.fs.lookup(dir, &name).await {
            Ok(entry) => {
                e.u32(OK).opaque(&self.fh(entry.attr.ino));
                self.post_op(e, Some(&entry.attr));
                let at = self.attr(dir).await;
                self.post_op(e, at.as_ref());
            }
            Err(error) => {
                e.u32(status(error));
                let at = self.attr(dir).await;
                self.post_op(e, at.as_ref());
            }
        }
        Ok(())
    }

    async fn access(&self, a: &mut Dec<'_>, e: &mut Enc, caller: rpc::Caller) -> R {
        let ino = self.handle(a)?;
        let want = a.u32()?;
        let attr = match ino {
            Ok(ino) => self.fs.getattr(ino).await.map_err(status),
            Err(refused) => Err(refused),
        };
        let attr = match attr {
            Ok(attr) => attr,
            Err(refused) => {
                e.u32(refused).bool(false);
                return Ok(());
            }
        };
        let perm = u32::from(attr.perm);
        let bits = if caller.uid == 0 {
            let x = if attr.kind == Kind::Dir || perm & 0o111 != 0 {
                1
            } else {
                0
            };
            0o6 | x
        } else if caller.uid == self.uid {
            (perm >> 6) & 7
        } else if caller.gid == self.gid {
            (perm >> 3) & 7
        } else {
            perm & 7
        };
        let (r, w, x) = (bits & 4 != 0, bits & 2 != 0, bits & 1 != 0);
        let dir = attr.kind == Kind::Dir;
        let mut granted = 0;
        if r {
            granted |= 0x01;
        }
        if dir && x {
            granted |= 0x02;
        }
        if w {
            granted |= 0x04 | 0x08;
            if dir {
                granted |= 0x10;
            }
        }
        if !dir && x {
            granted |= 0x20;
        }
        e.u32(OK);
        self.post_op(e, Some(&attr));
        e.u32(want & granted);
        Ok(())
    }

    async fn readlink(&self, a: &mut Dec<'_>, e: &mut Enc) -> R {
        let ino = match self.handle(a)? {
            Ok(ino) => ino,
            Err(refused) => {
                e.u32(refused).bool(false);
                return Ok(());
            }
        };
        let target = self.fs.readlink(ino).await;
        let attr = self.attr(ino).await;
        match target {
            Ok(target) => {
                e.u32(OK);
                self.post_op(e, attr.as_ref());
                e.opaque(&target);
            }
            Err(error) => {
                e.u32(status(error));
                self.post_op(e, attr.as_ref());
            }
        }
        Ok(())
    }

    async fn read(&self, a: &mut Dec<'_>, e: &mut Enc) -> R {
        let ino = self.handle(a)?;
        let offset = a.u64()?;
        let count = a.u32()?.min(MAX_IO);
        let ino = match ino {
            Ok(ino) => ino,
            Err(refused) => {
                e.u32(refused).bool(false);
                return Ok(());
            }
        };
        let data = handles::read(&*self.fs, &self.handles, ino, offset, count).await;
        let attr = self.attr(ino).await;
        match data {
            Ok(data) => {
                let eof = attr.map_or(data.len() < count as usize, |attr| {
                    offset + data.len() as u64 >= attr.size
                });
                e.buf.reserve(data.len() + 128);
                e.u32(OK);
                self.post_op(e, attr.as_ref());
                e.u32(data.len() as u32).bool(eof).opaque(&data);
            }
            Err(error) => {
                e.u32(status(error));
                self.post_op(e, attr.as_ref());
            }
        }
        Ok(())
    }

    async fn write(&self, a: &mut Dec<'_>, e: &mut Enc) -> R {
        let ino = self.handle(a)?;
        let offset = a.u64()?;
        let _count = a.u32()?;
        let stable = a.u32()?;
        let data = a.opaque(MAX_IO as usize)?;
        let ino = match ino {
            Ok(ino) => ino,
            Err(refused) => {
                e.u32(refused);
                self.wcc(e, None, None);
                return Ok(());
            }
        };
        let pre = self.attr(ino).await;
        let written = match handles::write(&*self.fs, &self.handles, ino, offset, data).await {
            Ok((fh, count)) if stable != UNSTABLE => self
                .fs
                .fsync(ino, fh, stable == DATA_SYNC)
                .await
                .map(|()| (count, FILE_SYNC)),
            Ok((_, count)) => Ok((count, UNSTABLE)),
            Err(error) => Err(error),
        };
        let post = self.attr(ino).await;
        match written {
            Ok((count, committed)) => {
                e.u32(OK);
                self.wcc(e, pre.as_ref(), post.as_ref());
                e.u32(count).u32(committed).u64(self.verifier);
            }
            Err(error) => {
                e.u32(status(error));
                self.wcc(e, pre.as_ref(), post.as_ref());
            }
        }
        Ok(())
    }

    /// The answer to a call that made an entry: CREATE, MKDIR, SYMLINK.
    fn made(&self, e: &mut Enc, made: Result<Attr, u32>, pre: Option<&Attr>, post: Option<&Attr>) {
        match made {
            Ok(attr) => {
                e.u32(OK);
                self.post_fh(e, attr.ino);
                self.post_op(e, Some(&attr));
                self.wcc(e, pre, post);
            }
            Err(refused) => {
                e.u32(refused);
                self.wcc(e, pre, post);
            }
        }
    }

    async fn create(&self, a: &mut Dec<'_>, e: &mut Enc) -> R {
        let (dir, name) = self.dirop(a)?;
        let how = a.u32()?;
        let (set, verf) = match how {
            0 | 1 => (sattr(a)?, None),
            2 => {
                let verf = a.fixed(8)?;
                let (secs, nanos) = (
                    u32::from_be_bytes(verf[..4].try_into().map_err(|_| Garbage)?),
                    u32::from_be_bytes(verf[4..].try_into().map_err(|_| Garbage)?) % 1_000_000_000,
                );
                (
                    Sattr::default(),
                    Some(UNIX_EPOCH + Duration::new(u64::from(secs), nanos)),
                )
            }
            _ => return Err(Garbage),
        };
        let dir = match dir {
            Ok(dir) => dir,
            Err(refused) => {
                e.u32(refused);
                self.wcc(e, None, None);
                return Ok(());
            }
        };
        let pre = self.attr(dir).await;
        let mode = set.mode.unwrap_or(0o644);
        let flags = OpenFlags {
            exclusive: how != 0,
            ..OpenFlags::read_write()
        };
        let made = match self.fs.create(dir, &name, mode, flags).await {
            Ok((entry, opened)) => {
                let ino = entry.attr.ino;
                let (_, close) = self.handles.put(ino, opened.fh, true);
                for (ino, fh) in close {
                    let _ = self.fs.release(ino, fh).await;
                }
                let mut change = SetAttr::default();
                if how == 0 && set.size == Some(0) && entry.attr.size != 0 {
                    change.size = Some(0);
                }
                if let Some(verf) = verf {
                    change.mtime = Some(TimeSet::At(verf));
                }
                if change == SetAttr::default() {
                    Ok(entry.attr)
                } else {
                    self.fs.setattr(ino, None, change).await.map_err(status)
                }
            }
            Err(Errno::Exist) if verf.is_some() => match self.fs.lookup(dir, &name).await {
                Ok(entry) if Some(entry.attr.mtime) == verf => Ok(entry.attr),
                _ => Err(EXIST),
            },
            Err(error) => Err(status(error)),
        };
        let post = self.attr(dir).await;
        self.made(e, made, pre.as_ref(), post.as_ref());
        Ok(())
    }

    async fn mkdir(&self, a: &mut Dec<'_>, e: &mut Enc) -> R {
        let (dir, name) = self.dirop(a)?;
        let set = sattr(a)?;
        let dir = match dir {
            Ok(dir) => dir,
            Err(refused) => {
                e.u32(refused);
                self.wcc(e, None, None);
                return Ok(());
            }
        };
        let pre = self.attr(dir).await;
        let made = self
            .fs
            .mkdir(dir, &name, set.mode.unwrap_or(0o755))
            .await
            .map(|entry| entry.attr)
            .map_err(status);
        let post = self.attr(dir).await;
        self.made(e, made, pre.as_ref(), post.as_ref());
        Ok(())
    }

    async fn symlink(&self, a: &mut Dec<'_>, e: &mut Enc) -> R {
        let (dir, name) = self.dirop(a)?;
        let _set = sattr(a)?;
        let target = a.opaque(4096)?.to_vec();
        let dir = match dir {
            Ok(dir) => dir,
            Err(refused) => {
                e.u32(refused);
                self.wcc(e, None, None);
                return Ok(());
            }
        };
        let pre = self.attr(dir).await;
        let made = self
            .fs
            .symlink(dir, &name, &target)
            .await
            .map(|entry| entry.attr)
            .map_err(status);
        let post = self.attr(dir).await;
        self.made(e, made, pre.as_ref(), post.as_ref());
        Ok(())
    }

    /// Closes the handle kept for the inode a name named before it went.
    async fn gone(&self, ino: Option<u64>) {
        if let Some(fh) = ino.and_then(|ino| self.handles.take(ino).map(|fh| (ino, fh))) {
            let _ = self.fs.release(fh.0, fh.1).await;
        }
    }

    async fn remove(&self, a: &mut Dec<'_>, e: &mut Enc, dir_too: bool) -> R {
        let (dir, name) = self.dirop(a)?;
        let dir = match dir {
            Ok(dir) => dir,
            Err(refused) => {
                e.u32(refused);
                self.wcc(e, None, None);
                return Ok(());
            }
        };
        let pre = self.attr(dir).await;
        let was = self
            .fs
            .lookup(dir, &name)
            .await
            .ok()
            .map(|entry| entry.attr.ino);
        let done = if dir_too {
            self.fs.rmdir(dir, &name).await
        } else {
            self.fs.unlink(dir, &name).await
        };
        if done.is_ok() {
            self.gone(was).await;
        }
        let post = self.attr(dir).await;
        e.u32(done.map_or_else(status, |()| OK));
        self.wcc(e, pre.as_ref(), post.as_ref());
        Ok(())
    }

    async fn rename(&self, a: &mut Dec<'_>, e: &mut Enc) -> R {
        let (from, name) = self.dirop(a)?;
        let (to, new_name) = self.dirop(a)?;
        let (from, to) = match (from, to) {
            (Ok(from), Ok(to)) => (from, to),
            (Err(refused), _) | (_, Err(refused)) => {
                e.u32(refused);
                self.wcc(e, None, None);
                self.wcc(e, None, None);
                return Ok(());
            }
        };
        let (pre_from, pre_to) = (self.attr(from).await, self.attr(to).await);
        let moved = self
            .fs
            .lookup(from, &name)
            .await
            .ok()
            .map(|entry| entry.attr.ino);
        let replaced = self
            .fs
            .lookup(to, &new_name)
            .await
            .ok()
            .map(|entry| entry.attr.ino);
        let done = self
            .fs
            .rename(from, &name, to, &new_name, RenameFlags::default())
            .await;
        if done.is_ok() && replaced != moved {
            self.gone(replaced).await;
        }
        let (post_from, post_to) = (self.attr(from).await, self.attr(to).await);
        e.u32(done.map_or_else(status, |()| OK));
        self.wcc(e, pre_from.as_ref(), post_from.as_ref());
        self.wcc(e, pre_to.as_ref(), post_to.as_ref());
        Ok(())
    }

    async fn readdir(&self, a: &mut Dec<'_>, e: &mut Enc, plus: bool) -> R {
        let dir = self.handle(a)?;
        let cookie = a.u64()?;
        let verf = a.u64()?;
        let (dircount, maxcount) = if plus {
            (a.u32()? as usize, a.u32()? as usize)
        } else {
            let count = a.u32()? as usize;
            (usize::MAX, count)
        };
        let dir = match dir {
            Ok(dir) => dir,
            Err(refused) => {
                e.u32(refused).bool(false);
                return Ok(());
            }
        };
        let dattr = match self.fs.getattr(dir).await {
            Ok(attr) if attr.kind == Kind::Dir => attr,
            Ok(_) => {
                e.u32(NOTDIR).bool(false);
                return Ok(());
            }
            Err(error) => {
                e.u32(status(error)).bool(false);
                return Ok(());
            }
        };
        let _ = verf;
        // The whole listing, in the order of the cookies: a place in it is the cookie of the
        // last name the client had, and no change of the folder moves it.
        let mut names = match self.listing(dir).await {
            Ok(names) => names,
            Err(error) => {
                e.u32(status(error));
                self.post_op(e, Some(&dattr));
                return Ok(());
            }
        };
        names.sort_unstable_by_key(|(cookie, _, _)| *cookie);
        // The reply's body starts after the RPC header and the record mark.
        let body = 28;
        e.u32(OK);
        self.post_op(e, Some(&dattr));
        // No verifier: the cookies hold without one.
        e.u64(0);
        let mut dir_used = 0usize;
        let mut full = false;
        let fits = |e: &Enc, name: usize, dir_used: &mut usize| {
            let size = if plus {
                plus_size(name)
            } else {
                entry_size(name)
            };
            let dsize = entry_size(name) - 4;
            if e.len() - body + size + 8 > maxcount || *dir_used + dsize > dircount {
                return false;
            }
            *dir_used += dsize;
            true
        };
        if cookie == 0 {
            if fits(e, 1, &mut dir_used) {
                self.dirent(e, b".", &dattr, 1, plus);
            } else {
                full = true;
            }
        }
        if cookie <= 1 && !full {
            let parent = self.fs.lookup(dir, b"..").await.map(|entry| entry.attr);
            match parent {
                Ok(pattr) if fits(e, 2, &mut dir_used) => self.dirent(e, b"..", &pattr, 2, plus),
                Ok(_) => full = true,
                Err(_) => {}
            }
        }
        let mut eof = !full;
        if !full {
            let from = names.partition_point(|(at, _, _)| *at <= cookie);
            for (at, name, ino) in &names[from..] {
                if !fits(e, name.len(), &mut dir_used) {
                    eof = false;
                    break;
                }
                // With attributes: looked up now, so they are those of this moment.
                let attr = if plus {
                    match self.fs.lookup(dir, name).await {
                        Ok(entry) => Some(entry.attr),
                        // Gone since the listing: left out.
                        Err(_) => continue,
                    }
                } else {
                    None
                };
                e.bool(true).u64(*ino).opaque(name).u64(*at);
                if plus {
                    self.post_op(e, attr.as_ref());
                    self.post_fh(e, *ino);
                }
            }
        }
        e.bool(false).bool(eof);
        Ok(())
    }

    fn dirent(&self, e: &mut Enc, name: &[u8], attr: &Attr, cookie: u64, plus: bool) {
        e.bool(true).u64(attr.ino).opaque(name).u64(cookie);
        if plus {
            self.post_op(e, Some(attr));
            self.post_fh(e, attr.ino);
        }
    }

    /// The names of `dir`, each with its cookie and inode number.
    async fn listing(&self, dir: u64) -> Result<Vec<(u64, Vec<u8>, u64)>, Errno> {
        let fh = self.fs.opendir(dir).await?;
        let mut names = Vec::new();
        let listed = self
            .fs
            .readdir(dir, fh, 0, false, &mut |entry: DirEntry<'_>| {
                let name = entry.name.as_bytes().to_vec();
                names.push((cookie_of(&name), name, entry.ino));
                true
            })
            .await;
        let _ = self.fs.releasedir(dir, fh).await;
        listed.map(|()| names)
    }

    async fn fsstat(&self, a: &mut Dec<'_>, e: &mut Enc) -> R {
        let ino = match self.handle(a)? {
            Ok(ino) => ino,
            Err(refused) => {
                e.u32(refused).bool(false);
                return Ok(());
            }
        };
        let attr = self.attr(ino).await;
        match self.fs.statfs(ino).await {
            Ok(st) => {
                let bs = u64::from(st.block_size);
                e.u32(OK);
                self.post_op(e, attr.as_ref());
                e.u64(st.blocks * bs)
                    .u64(st.blocks_free * bs)
                    .u64(st.blocks_available * bs)
                    .u64(st.files)
                    .u64(st.files_free)
                    .u64(st.files_free)
                    .u32(0);
            }
            Err(error) => {
                e.u32(status(error));
                self.post_op(e, attr.as_ref());
            }
        }
        Ok(())
    }

    async fn fsinfo(&self, a: &mut Dec<'_>, e: &mut Enc) -> R {
        let attr = match self.handle(a)? {
            Ok(ino) => self.attr(ino).await,
            Err(refused) => {
                e.u32(refused).bool(false);
                return Ok(());
            }
        };
        e.u32(OK);
        self.post_op(e, attr.as_ref());
        e.u32(MAX_IO)
            .u32(MAX_IO)
            .u32(4096)
            .u32(MAX_IO)
            .u32(MAX_IO)
            .u32(4096)
            .u32(MAX_IO)
            .u64(u64::MAX >> 1)
            .u32(0)
            .u32(1)
            .u32(0x0002 | 0x0008 | 0x0010);
        Ok(())
    }

    async fn pathconf(&self, a: &mut Dec<'_>, e: &mut Enc) -> R {
        let attr = match self.handle(a)? {
            Ok(ino) => self.attr(ino).await,
            Err(refused) => {
                e.u32(refused).bool(false);
                return Ok(());
            }
        };
        e.u32(OK);
        self.post_op(e, attr.as_ref());
        e.u32(1)
            .u32(255)
            .bool(true)
            .bool(true)
            .bool(false)
            .bool(true);
        Ok(())
    }

    async fn commit(&self, a: &mut Dec<'_>, e: &mut Enc) -> R {
        let ino = self.handle(a)?;
        let _offset = a.u64()?;
        let _count = a.u32()?;
        let ino = match ino {
            Ok(ino) => ino,
            Err(refused) => {
                e.u32(refused);
                self.wcc(e, None, None);
                return Ok(());
            }
        };
        let pre = self.attr(ino).await;
        let synced = match handles::handle(&*self.fs, &self.handles, ino, false).await {
            Ok(fh) => self.fs.fsync(ino, fh, false).await,
            Err(error) => Err(error),
        };
        let post = self.attr(ino).await;
        match synced {
            Ok(()) => {
                e.u32(OK);
                self.wcc(e, pre.as_ref(), post.as_ref());
                e.u64(self.verifier);
            }
            Err(error) => {
                e.u32(status(error));
                self.wcc(e, pre.as_ref(), post.as_ref());
            }
        }
        Ok(())
    }
}
