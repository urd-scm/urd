//! The procedures of NFS version 3 (RFC 1813), each answered by the calls of the core.
//!
//! - File handles: the workspace's salt, then the inode number. The core keeps its numbers
//!   across restarts, so a handle stays good as long as its inode is in the tree; one the
//!   tree no longer holds answers `NFS3ERR_STALE`, as does a handle of another workspace.
//! - WRITE answers `UNSTABLE` with a verifier of the server's start, and COMMIT makes the
//!   file and every change before it durable on the disk: a client keeps what it wrote
//!   until a COMMIT with the same verifier says it is durable, and sends it again to a new
//!   server. A WRITE asked stable is made durable before its answer.
//! - A change of names or attributes is answered once it would outlive a crash of the
//!   daemon (see [`Server`]).
//! - READDIR and READDIRPLUS go through the core's listing by cookie: a cookie is a hash of
//!   the name, which no change of the directory moves, and the cookie verifier is always 0.
//!   Two names of one cookie go in the same page.
//! - ACCESS answers from the mode, as the kernel would for an inode of the daemon's user.
//! - Hard links and devices are not made: LINK and MKNOD answer `NFS3ERR_NOTSUPP`.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use urd_env::{Env, FileOf};
use urd_vfs::{
    Access, Attr, Caller, DirEntry, Errno, Kind, OpenFlags, Overlay, ROOT, RenameFlags, RequestFs,
    SetAttr, Source, TimeSet, cookie_of,
};

use crate::proto::{HANDLE_LEN, MAX_IO, Stable, Status, fsf, ftype};
use crate::request::{CreateHow, Handle, NfsTime, Request, Sattr, SetTime};
use crate::rpc::{ACCEPTED_HEADER, AuthSys};
use crate::server::Server;
use crate::shown::{URD_DIR_INO, URD_DIR_NAME, URD_FILE_INO, URD_FILE_NAME};
use crate::xdr::Enc;

/// The bytes of a `fattr3`.
const FATTR_LEN: usize = 84;

/// The bytes of an entry of READDIR whose name has `len` bytes, its marker included.
fn entry_len(len: usize) -> usize {
    4 + 8 + 4 + len.next_multiple_of(4) + 8
}

/// The bytes of an entry of READDIRPLUS whose name has `len` bytes, its marker included:
/// with its attributes and its handle.
fn entry_plus_len(len: usize) -> usize {
    entry_len(len) + 4 + FATTR_LEN + 4 + 4 + HANDLE_LEN
}

/// The time of NFS of `time`: seconds cut to 32 bits, 0 before the epoch.
fn nfs_time(time: SystemTime) -> NfsTime {
    match time.duration_since(UNIX_EPOCH) {
        Ok(since) => NfsTime {
            seconds: u32::try_from(since.as_secs()).unwrap_or(u32::MAX),
            nseconds: since.subsec_nanos(),
        },
        Err(_) => NfsTime::default(),
    }
}

/// The time of `time` of NFS.
fn system_time(time: NfsTime) -> SystemTime {
    UNIX_EPOCH + Duration::new(u64::from(time.seconds), time.nseconds.min(999_999_999))
}

fn put_time(e: &mut Enc, time: SystemTime) {
    let time = nfs_time(time);
    e.u32(time.seconds).u32(time.nseconds);
}

fn time_set(set: SetTime) -> Option<TimeSet> {
    match set {
        SetTime::Keep => None,
        SetTime::ServerTime => Some(TimeSet::Now),
        SetTime::Client(time) => Some(TimeSet::At(system_time(time))),
    }
}

fn ftype_of(kind: Kind) -> u32 {
    match kind {
        Kind::File => ftype::REG,
        Kind::Dir => ftype::DIR,
        Kind::Symlink => ftype::LNK,
    }
}

/// The time an exclusive CREATE keeps its verifier in, as the file's time of content: the
/// first four bytes as seconds, the last four as whole hundreds of nanoseconds, which every
/// file system the core runs on keeps (NTFS keeps no finer).
fn verifier_time(verifier: [u8; 8]) -> SystemTime {
    let (seconds, rest) = verifier.split_at(4);
    let word = |bytes: &[u8]| u32::from_be_bytes(bytes.try_into().unwrap_or_default());
    system_time(NfsTime {
        seconds: word(seconds),
        nseconds: word(rest) % 10_000_000 * 100,
    })
}

/// A file handle decoded: the inode, or the status that refuses it.
type Ino = Result<u64, Status>;

/// The page of a listing being written: the bounds the client asked, and what it took.
struct Page<'a> {
    e: &'a mut Enc,
    plus: bool,
    /// The most bytes of the reply's result.
    maxcount: usize,
    /// The most bytes of names and cookies, for READDIRPLUS.
    dircount: usize,
    dir_used: usize,
    /// The entries written.
    taken: usize,
}

impl Page<'_> {
    /// Whether entries of names of `lens` bytes fit, all together; counted if they do.
    fn fits(&mut self, lens: impl Iterator<Item = usize>) -> bool {
        let (size, dsize) = lens.fold((0, 0), |(size, dsize), len| {
            let size = size
                + if self.plus {
                    entry_plus_len(len)
                } else {
                    entry_len(len)
                };
            (size, dsize + entry_len(len) - 4)
        });
        // The end of the list and the end of the listing follow.
        let used = self.e.len().saturating_sub(ACCEPTED_HEADER);
        if used + size + 8 > self.maxcount || self.dir_used + dsize > self.dircount {
            return false;
        }
        self.dir_used += dsize;
        true
    }
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Server<E, S, O> {
    /// Answers `request`, the reply's result written to `e` after its header.
    pub(crate) async fn nfs(&self, request: &Request<'_>, caller: &AuthSys, e: &mut Enc) {
        match *request {
            Request::Null => {}
            Request::Getattr { object } => self.getattr(object, e).await,
            Request::Setattr { object, set, guard } => self.setattr(object, set, guard, e).await,
            Request::Lookup { dir, name } => self.lookup(dir, name, e).await,
            Request::Access { object, access } => self.access(object, access, caller, e).await,
            Request::Readlink { object } => self.readlink(object, e).await,
            Request::Read {
                file,
                offset,
                count,
            } => self.read(file, offset, count, e).await,
            Request::Write {
                file,
                offset,
                stable,
                data,
            } => self.write(file, offset, stable, data, e).await,
            Request::Create { dir, name, how } => self.create(dir, name, how, e).await,
            Request::Mkdir { dir, name, set } => self.mkdir(dir, name, set, e).await,
            Request::Symlink {
                dir, name, target, ..
            } => self.symlink(dir, name, target, e).await,
            Request::Mknod { dir, .. } => {
                // A repository keeps no devices, sockets or pipes.
                let dir = self.ino(dir).ok();
                let attr = self.attr_of(dir).await;
                e.u32(Status::NotSupp.code());
                self.wcc(e, attr.as_ref(), attr.as_ref());
            }
            Request::Remove { dir, name } => self.remove(dir, name, false, e).await,
            Request::Rmdir { dir, name } => self.remove(dir, name, true, e).await,
            Request::Rename {
                from,
                name,
                to,
                new_name,
            } => self.rename(from, name, to, new_name, e).await,
            Request::Link { file, dir, .. } => {
                // No hard links.
                let file = self.attr_of(self.ino(file).ok()).await;
                let dir = self.attr_of(self.ino(dir).ok()).await;
                e.u32(Status::NotSupp.code());
                self.post_op(e, file.as_ref());
                self.wcc(e, dir.as_ref(), dir.as_ref());
            }
            Request::Readdir {
                dir, cookie, count, ..
            } => {
                let count = usize::try_from(count).unwrap_or(usize::MAX);
                self.readdir(dir, cookie, count, usize::MAX, false, e).await;
            }
            Request::Readdirplus {
                dir,
                cookie,
                dircount,
                maxcount,
                ..
            } => {
                let maxcount = usize::try_from(maxcount).unwrap_or(usize::MAX);
                let dircount = usize::try_from(dircount).unwrap_or(usize::MAX);
                self.readdir(dir, cookie, maxcount, dircount, true, e).await;
            }
            Request::Fsstat { root } => self.fsstat(root, e).await,
            Request::Fsinfo { root } => self.fsinfo(root, e).await,
            Request::Pathconf { object } => self.pathconf(object, e).await,
            Request::Commit { file, .. } => self.commit(file, e).await,
        }
    }

    /// The inode a file handle names, or why none.
    fn ino(&self, handle: Handle<'_>) -> Ino {
        let Ok(bytes) = <[u8; HANDLE_LEN]>::try_from(handle.0) else {
            return Err(Status::BadHandle);
        };
        let [
            s0,
            s1,
            s2,
            s3,
            s4,
            s5,
            s6,
            s7,
            i0,
            i1,
            i2,
            i3,
            i4,
            i5,
            i6,
            i7,
        ] = bytes;
        if u64::from_be_bytes([s0, s1, s2, s3, s4, s5, s6, s7]) != self.salt() {
            return Err(Status::Stale);
        }
        let ino = u64::from_be_bytes([i0, i1, i2, i3, i4, i5, i6, i7]);
        // `.urd` and its file, on a mount that doesn't show them, are none.
        if (ino == URD_DIR_INO || ino == URD_FILE_INO) && !self.shown.is_synthetic(ino) {
            return Err(Status::Stale);
        }
        Ok(ino)
    }

    /// The attributes of `ino`, the mount's own or the core's.
    async fn attr(&self, ino: u64) -> Result<Attr, Status> {
        if self.shown.is_synthetic(ino) {
            return Ok(self.shown.attr(ino));
        }
        self.vfs.getattr(ino).await.map_err(Status::of)
    }

    async fn attr_of(&self, ino: Option<u64>) -> Option<Attr> {
        match ino {
            Some(ino) => self.attr(ino).await.ok(),
            None => None,
        }
    }

    fn fattr(&self, e: &mut Enc, attr: &Attr) {
        let owner = self.options.owner;
        e.u32(ftype_of(attr.kind))
            .u32(u32::from(attr.perm))
            .u32(attr.nlink)
            .u32(owner.uid)
            .u32(owner.gid)
            .u64(attr.size)
            .u64(attr.size.next_multiple_of(4096))
            .u32(0)
            .u32(0)
            .u64(self.salt())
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
        e.bool(true).opaque(&self.file_handle(ino));
    }

    /// The answer of a call that refused `object` with `status`, and gives its attributes
    /// after alone.
    fn refused_post(e: &mut Enc, status: Status) {
        e.u32(status.code()).bool(false);
    }

    /// The answer of a call that refused with `status`, and gives the changes of a
    /// directory or a file it knows nothing of.
    fn refused_wcc(e: &mut Enc, status: Status) {
        e.u32(status.code()).bool(false).bool(false);
    }

    async fn getattr(&self, object: Handle<'_>, e: &mut Enc) {
        let attr = match self.ino(object) {
            Ok(ino) => self.attr(ino).await,
            Err(status) => Err(status),
        };
        match attr {
            Ok(attr) => {
                e.u32(Status::Ok.code());
                self.fattr(e, &attr);
            }
            Err(status) => {
                e.u32(status.code());
            }
        }
    }

    async fn setattr(&self, object: Handle<'_>, set: Sattr, guard: Option<NfsTime>, e: &mut Enc) {
        let ino = match self.ino(object) {
            Ok(ino) => ino,
            Err(status) => return Self::refused_wcc(e, status),
        };
        let pre = self.attr(ino).await.ok();
        if self.shown.is_synthetic(ino) {
            e.u32(Status::Access.code());
            return self.wcc(e, pre.as_ref(), pre.as_ref());
        }
        if let (Some(guard), Some(pre)) = (guard, &pre)
            && guard != nfs_time(pre.ctime)
        {
            e.u32(Status::NotSync.code());
            return self.wcc(e, Some(pre), Some(pre));
        }
        let owner = self.options.owner;
        if set.uid.is_some_and(|uid| uid != owner.uid)
            || set.gid.is_some_and(|gid| gid != owner.gid)
        {
            e.u32(Status::Perm.code());
            return self.wcc(e, pre.as_ref(), pre.as_ref());
        }
        let change = SetAttr {
            size: set.size,
            perm: set
                .mode
                .map(|mode| u16::try_from(mode & 0o7777).unwrap_or(0)),
            atime: time_set(set.atime),
            mtime: time_set(set.mtime),
        };
        let done = if change == SetAttr::default() {
            self.vfs.getattr(ino).await
        } else {
            self.vfs.setattr(ino, None, change).await
        };
        match done {
            Ok(attr) => {
                e.u32(Status::Ok.code());
                self.wcc(e, pre.as_ref(), Some(&attr));
            }
            Err(errno) => {
                let post = self.attr(ino).await.ok();
                e.u32(Status::of(errno).code());
                self.wcc(e, pre.as_ref(), post.as_ref());
            }
        }
    }

    async fn lookup(&self, dir: Handle<'_>, name: &[u8], e: &mut Enc) {
        let dir = match self.ino(dir) {
            Ok(dir) => dir,
            Err(status) => return Self::refused_post(e, status),
        };
        let found = match self.shown.lookup(dir, name) {
            Some(found) => found,
            None => self
                .vfs
                .lookup(dir, name)
                .await
                .map(|entry| entry.attr)
                .map_err(Status::of),
        };
        let at = self.attr(dir).await.ok();
        match found {
            Ok(attr) => {
                e.u32(Status::Ok.code()).opaque(&self.file_handle(attr.ino));
                self.post_op(e, Some(&attr));
                self.post_op(e, at.as_ref());
            }
            Err(status) => {
                e.u32(status.code());
                self.post_op(e, at.as_ref());
            }
        }
    }

    async fn access(&self, object: Handle<'_>, want: u32, caller: &AuthSys, e: &mut Enc) {
        let ino = match self.ino(object) {
            Ok(ino) => ino,
            Err(status) => return Self::refused_post(e, status),
        };
        let caller = Caller {
            uid: caller.uid,
            gid: caller.gid,
            groups: caller.groups(),
        };
        let owner = self.options.owner;
        let answered = if self.shown.is_synthetic(ino) {
            let attr = self.shown.attr(ino);
            Ok((attr, urd_vfs::access(&attr, owner, &caller, Access(want))))
        } else {
            self.vfs
                .access(ino, owner, &caller, Access(want))
                .await
                .map_err(Status::of)
        };
        match answered {
            Ok((attr, granted)) => {
                e.u32(Status::Ok.code());
                self.post_op(e, Some(&attr));
                e.u32(granted.0);
            }
            Err(status) => Self::refused_post(e, status),
        }
    }

    async fn readlink(&self, object: Handle<'_>, e: &mut Enc) {
        let ino = match self.ino(object) {
            Ok(ino) => ino,
            Err(status) => return Self::refused_post(e, status),
        };
        let target = if self.shown.is_synthetic(ino) {
            Err(Status::Inval)
        } else {
            self.vfs.readlink(ino).await.map_err(Status::of)
        };
        let attr = self.attr(ino).await.ok();
        match target {
            Ok(target) => {
                e.u32(Status::Ok.code());
                self.post_op(e, attr.as_ref());
                e.opaque(&target);
            }
            Err(status) => {
                e.u32(status.code());
                self.post_op(e, attr.as_ref());
            }
        }
    }

    async fn read(&self, file: Handle<'_>, offset: u64, count: u32, e: &mut Enc) {
        let ino = match self.ino(file) {
            Ok(ino) => ino,
            Err(status) => return Self::refused_post(e, status),
        };
        let count = count.min(MAX_IO);
        let data = if self.shown.is_synthetic(ino) {
            if ino == URD_FILE_INO {
                let bytes = self.shown.urd_bytes();
                let start = usize::try_from(offset)
                    .unwrap_or(usize::MAX)
                    .min(bytes.len());
                let end = start
                    .saturating_add(usize::try_from(count).unwrap_or(usize::MAX))
                    .min(bytes.len());
                Ok(bytes[start..end].to_vec())
            } else {
                Err(Status::IsDir)
            }
        } else {
            self.handles
                .read(&*self.vfs, ino, offset, count)
                .await
                .map_err(Status::of)
        };
        let attr = self.attr(ino).await.ok();
        match data {
            Ok(data) => {
                let len = data.len() as u64;
                let eof = attr.map_or(len < u64::from(count), |attr| {
                    offset.saturating_add(len) >= attr.size
                });
                e.reserve(data.len() + 128);
                e.u32(Status::Ok.code());
                self.post_op(e, attr.as_ref());
                e.u32(u32::try_from(data.len()).unwrap_or(u32::MAX))
                    .bool(eof)
                    .opaque(&data);
            }
            Err(status) => {
                e.u32(status.code());
                self.post_op(e, attr.as_ref());
            }
        }
    }

    async fn write(&self, file: Handle<'_>, offset: u64, stable: Stable, data: &[u8], e: &mut Enc) {
        let ino = match self.ino(file) {
            Ok(ino) => ino,
            Err(status) => return Self::refused_wcc(e, status),
        };
        let pre = self.attr(ino).await.ok();
        let written = if self.shown.is_synthetic(ino) {
            Err(Status::Access)
        } else {
            match self.handles.write(&*self.vfs, ino, offset, data).await {
                Ok((fh, count)) if stable != Stable::Unstable => self
                    .vfs
                    .fsync(ino, fh, stable == Stable::DataSync)
                    .await
                    .map(|()| (count, Stable::FileSync))
                    .map_err(Status::of),
                Ok((_, count)) => Ok((count, Stable::Unstable)),
                Err(errno) => Err(Status::of(errno)),
            }
        };
        let post = self.attr(ino).await.ok();
        match written {
            Ok((count, committed)) => {
                e.u32(Status::Ok.code());
                self.wcc(e, pre.as_ref(), post.as_ref());
                e.u32(count).u32(committed as u32).u64(self.verifier);
            }
            Err(status) => {
                e.u32(status.code());
                self.wcc(e, pre.as_ref(), post.as_ref());
            }
        }
    }

    /// The answer of a call that made an entry: CREATE, MKDIR, SYMLINK.
    fn made(
        &self,
        e: &mut Enc,
        made: Result<Attr, Status>,
        pre: Option<&Attr>,
        post: Option<&Attr>,
    ) {
        match made {
            Ok(attr) => {
                e.u32(Status::Ok.code());
                self.post_fh(e, attr.ino);
                self.post_op(e, Some(&attr));
                self.wcc(e, pre, post);
            }
            Err(status) => {
                e.u32(status.code());
                self.wcc(e, pre, post);
            }
        }
    }

    async fn create(&self, dir: Handle<'_>, name: &[u8], how: CreateHow, e: &mut Enc) {
        let dir = match self.ino(dir) {
            Ok(dir) => dir,
            Err(status) => return Self::refused_wcc(e, status),
        };
        let pre = self.attr(dir).await.ok();
        let made = match self.shown.refuse_new(dir, name) {
            Some(status) => Err(status),
            None => self.make_file(dir, name, how).await,
        };
        let post = self.attr(dir).await.ok();
        self.made(e, made, pre.as_ref(), post.as_ref());
    }

    async fn make_file(&self, dir: u64, name: &[u8], how: CreateHow) -> Result<Attr, Status> {
        let (set, verifier) = match how {
            CreateHow::Unchecked(set) | CreateHow::Guarded(set) => (set, None),
            CreateHow::Exclusive(verifier) => (Sattr::default(), Some(verifier_time(verifier))),
        };
        let unchecked = matches!(how, CreateHow::Unchecked(_));
        let flags = OpenFlags {
            exclusive: !unchecked,
            truncate: unchecked && set.size == Some(0),
            ..OpenFlags::read_write()
        };
        let mode = set.mode.unwrap_or(0o644) & 0o7777;
        match self.vfs.create(dir, name, mode, flags).await {
            Ok((entry, opened)) => {
                let ino = entry.attr.ino;
                let (_, close) = self.handles.put(ino, opened.fh, true);
                crate::handles::close_all(&*self.vfs, close).await;
                let mut change = SetAttr::default();
                if let Some(size) = set
                    .size
                    .filter(|size| unchecked && *size != entry.attr.size)
                {
                    change.size = Some(size);
                }
                if let Some(time) = verifier {
                    change.mtime = Some(TimeSet::At(time));
                }
                if change == SetAttr::default() {
                    Ok(entry.attr)
                } else {
                    self.vfs
                        .setattr(ino, None, change)
                        .await
                        .map_err(Status::of)
                }
            }
            // An exclusive CREATE sent again: the file it made holds its verifier.
            Err(Errno::Exist) if verifier.is_some() => match self.vfs.lookup(dir, name).await {
                Ok(entry)
                    if entry.attr.kind == Kind::File && Some(entry.attr.mtime) == verifier =>
                {
                    Ok(entry.attr)
                }
                _ => Err(Status::Exist),
            },
            Err(errno) => Err(Status::of(errno)),
        }
    }

    async fn mkdir(&self, dir: Handle<'_>, name: &[u8], set: Sattr, e: &mut Enc) {
        let dir = match self.ino(dir) {
            Ok(dir) => dir,
            Err(status) => return Self::refused_wcc(e, status),
        };
        let pre = self.attr(dir).await.ok();
        let made = match self.shown.refuse_new(dir, name) {
            Some(status) => Err(status),
            None => self
                .vfs
                .mkdir(dir, name, set.mode.unwrap_or(0o755) & 0o7777)
                .await
                .map(|entry| entry.attr)
                .map_err(Status::of),
        };
        let post = self.attr(dir).await.ok();
        self.made(e, made, pre.as_ref(), post.as_ref());
    }

    async fn symlink(&self, dir: Handle<'_>, name: &[u8], target: &[u8], e: &mut Enc) {
        let dir = match self.ino(dir) {
            Ok(dir) => dir,
            Err(status) => return Self::refused_wcc(e, status),
        };
        let pre = self.attr(dir).await.ok();
        let made = match self.shown.refuse_new(dir, name) {
            Some(status) => Err(status),
            None => self
                .vfs
                .symlink(dir, name, target)
                .await
                .map(|entry| entry.attr)
                .map_err(Status::of),
        };
        let post = self.attr(dir).await.ok();
        self.made(e, made, pre.as_ref(), post.as_ref());
    }

    /// The inode `dir`'s entry `name` names now, if any, for a call that may take it away.
    async fn named(&self, dir: u64, name: &[u8]) -> Option<u64> {
        self.vfs
            .lookup(dir, name)
            .await
            .ok()
            .map(|entry| entry.attr.ino)
    }

    async fn remove(&self, dir: Handle<'_>, name: &[u8], directory: bool, e: &mut Enc) {
        let dir = match self.ino(dir) {
            Ok(dir) => dir,
            Err(status) => return Self::refused_wcc(e, status),
        };
        let pre = self.attr(dir).await.ok();
        let done = if let Some(status) = self.shown.refuse_gone(dir, name) {
            Err(status)
        } else {
            let was = self.named(dir, name).await;
            let done = if directory {
                self.vfs.rmdir(dir, name).await
            } else {
                self.vfs.unlink(dir, name).await
            };
            if let (Ok(()), Some(was)) = (done, was) {
                self.handles.close(&*self.vfs, was).await;
            }
            done.map_err(Status::of)
        };
        let post = self.attr(dir).await.ok();
        e.u32(done.err().unwrap_or(Status::Ok).code());
        self.wcc(e, pre.as_ref(), post.as_ref());
    }

    async fn rename(
        &self,
        from: Handle<'_>,
        name: &[u8],
        to: Handle<'_>,
        new_name: &[u8],
        e: &mut Enc,
    ) {
        let (from, to) = match (self.ino(from), self.ino(to)) {
            (Ok(from), Ok(to)) => (from, to),
            (Err(status), _) | (_, Err(status)) => {
                e.u32(status.code());
                self.wcc(e, None, None);
                return self.wcc(e, None, None);
            }
        };
        let (pre_from, pre_to) = (self.attr(from).await.ok(), self.attr(to).await.ok());
        let refused = self.shown.refuse_gone(from, name).or_else(|| {
            match self.shown.refuse_gone(to, new_name) {
                Some(Status::NoEnt) => Some(Status::Access),
                other => other,
            }
        });
        let done = if let Some(status) = refused {
            Err(status)
        } else {
            let moved = self.named(from, name).await;
            let replaced = self.named(to, new_name).await;
            let done = self
                .vfs
                .rename(from, name, to, new_name, RenameFlags::default())
                .await;
            if let (Ok(()), Some(replaced)) = (done, replaced)
                && Some(replaced) != moved
            {
                self.handles.close(&*self.vfs, replaced).await;
            }
            done.map_err(Status::of)
        };
        let (post_from, post_to) = (self.attr(from).await.ok(), self.attr(to).await.ok());
        e.u32(done.err().unwrap_or(Status::Ok).code());
        self.wcc(e, pre_from.as_ref(), post_from.as_ref());
        self.wcc(e, pre_to.as_ref(), post_to.as_ref());
    }

    /// Writes the entry `name` of cookie `cookie` for `attr` to a page that has room for it.
    fn entry(&self, page: &mut Page<'_>, name: &[u8], ino: u64, cookie: u64, attr: Option<&Attr>) {
        page.e.bool(true).u64(ino).opaque(name).u64(cookie);
        if page.plus {
            self.post_op(page.e, attr);
            self.post_fh(page.e, ino);
        }
        page.taken += 1;
    }

    async fn readdir(
        &self,
        dir: Handle<'_>,
        cookie: u64,
        maxcount: usize,
        dircount: usize,
        plus: bool,
        e: &mut Enc,
    ) {
        let dir = match self.ino(dir) {
            Ok(dir) => dir,
            Err(status) => return Self::refused_post(e, status),
        };
        let dattr = match self.attr(dir).await {
            Ok(attr) if attr.kind == Kind::Dir => attr,
            Ok(attr) => {
                e.u32(Status::NotDir.code());
                return self.post_op(e, Some(&attr));
            }
            Err(status) => return Self::refused_post(e, status),
        };
        // The page is written after the status, which a failure rewrites: the start of the
        // result.
        let start = e.len();
        e.u32(Status::Ok.code());
        self.post_op(e, Some(&dattr));
        // No verifier: the cookies hold without one.
        e.u64(0);
        let mut page = Page {
            e,
            plus,
            maxcount,
            dircount,
            dir_used: 0,
            taken: 0,
        };
        let listed = if dir == URD_DIR_INO {
            Ok(self.list_urd(&mut page, cookie).await)
        } else {
            self.list_core(&mut page, dir, cookie).await
        };
        let taken = page.taken;
        match listed {
            Ok(false) if taken == 0 => {
                // Not one entry fits the page asked for.
                e.truncate(start);
                e.u32(Status::TooSmall.code());
                self.post_op(e, Some(&dattr));
            }
            Ok(eof) => {
                e.bool(false).bool(eof);
            }
            Err(status) => {
                e.truncate(start);
                e.u32(status.code());
                self.post_op(e, Some(&dattr));
            }
        }
    }

    /// Lists `.urd` from `after`: whether it reached the end.
    async fn list_urd(&self, page: &mut Page<'_>, after: u64) -> bool {
        let dir = self.shown.attr(URD_DIR_INO);
        let file = self.shown.attr(URD_FILE_INO);
        let root = self.vfs.getattr(ROOT).await.ok();
        let entries: [(&[u8], u64, Option<Attr>); 3] = [
            (b".", URD_DIR_INO, Some(dir)),
            (b"..", ROOT, root),
            (URD_FILE_NAME, URD_FILE_INO, Some(file)),
        ];
        for (cookie, (name, ino, attr)) in (1..).zip(entries) {
            if cookie <= after {
                continue;
            }
            if !page.fits(std::iter::once(name.len())) {
                return false;
            }
            self.entry(page, name, ino, cookie, attr.as_ref());
        }
        true
    }

    /// Lists the core's directory `dir` from `after`, with `.urd` at the top: whether it
    /// reached the end.
    async fn list_core(&self, page: &mut Page<'_>, dir: u64, after: u64) -> Result<bool, Status> {
        let plus = page.plus;
        let urd_cookie = cookie_of(".urd");
        let urd_attr = self.shown.attr(URD_DIR_INO);
        // Whether `.urd` is still to be listed in this page.
        let mut urd_due = self.shown.shows_urd() && dir == ROOT && after < urd_cookie;
        let listed = {
            let mut add = |group: &[DirEntry<'_>]| -> bool {
                let Some(cookie) = group.first().map(|entry| entry.next) else {
                    return true;
                };
                if urd_due && cookie > urd_cookie && cookie > urd_vfs::COOKIE_DOTDOT {
                    if !page.fits(std::iter::once(URD_DIR_NAME.len())) {
                        return false;
                    }
                    self.entry(page, URD_DIR_NAME, URD_DIR_INO, urd_cookie, Some(&urd_attr));
                    urd_due = false;
                }
                let kept = group
                    .iter()
                    .filter(|entry| !self.shown.left_out(dir, entry.name.as_bytes()));
                // `.urd` shares a cookie with an entry: listed in its group.
                let with_urd = urd_due && cookie == urd_cookie;
                let lens = kept
                    .clone()
                    .map(|entry| entry.name.len())
                    .chain(with_urd.then_some(URD_DIR_NAME.len()));
                if !page.fits(lens) {
                    return false;
                }
                for entry in kept {
                    self.entry(
                        page,
                        entry.name.as_bytes(),
                        entry.ino,
                        cookie,
                        entry.attr.as_ref(),
                    );
                }
                if with_urd {
                    self.entry(page, URD_DIR_NAME, URD_DIR_INO, urd_cookie, Some(&urd_attr));
                    urd_due = false;
                }
                true
            };
            self.vfs.list(dir, after, plus, &mut add).await
        };
        let mut eof = listed.map_err(Status::of)?;
        if eof && urd_due {
            if page.fits(std::iter::once(URD_DIR_NAME.len())) {
                self.entry(page, URD_DIR_NAME, URD_DIR_INO, urd_cookie, Some(&urd_attr));
            } else {
                eof = false;
            }
        }
        Ok(eof)
    }

    async fn fsstat(&self, root: Handle<'_>, e: &mut Enc) {
        let ino = match self.ino(root) {
            Ok(ino) if self.shown.is_synthetic(ino) => ROOT,
            Ok(ino) => ino,
            Err(status) => return Self::refused_post(e, status),
        };
        let attr = self.attr(ino).await.ok();
        match self.vfs.statfs(ino).await {
            Ok(totals) => {
                let block = u64::from(totals.block_size);
                e.u32(Status::Ok.code());
                self.post_op(e, attr.as_ref());
                e.u64(totals.blocks.saturating_mul(block))
                    .u64(totals.blocks_free.saturating_mul(block))
                    .u64(totals.blocks_available.saturating_mul(block))
                    .u64(totals.files)
                    .u64(totals.files_free)
                    .u64(totals.files_free)
                    .u32(0);
            }
            Err(errno) => {
                e.u32(Status::of(errno).code());
                self.post_op(e, attr.as_ref());
            }
        }
    }

    async fn fsinfo(&self, root: Handle<'_>, e: &mut Enc) {
        let attr = match self.ino(root) {
            Ok(ino) => self.attr(ino).await.ok(),
            Err(status) => return Self::refused_post(e, status),
        };
        e.u32(Status::Ok.code());
        self.post_op(e, attr.as_ref());
        // rtmax, rtpref, rtmult, wtmax, wtpref, wtmult, dtpref.
        e.u32(MAX_IO)
            .u32(MAX_IO)
            .u32(4096)
            .u32(MAX_IO)
            .u32(MAX_IO)
            .u32(4096)
            .u32(MAX_IO);
        // The largest file, the precision of times (a nanosecond), the properties.
        e.u64(u64::MAX >> 1)
            .u32(0)
            .u32(1)
            .u32(fsf::SYMLINK | fsf::HOMOGENEOUS | fsf::CANSETTIME);
    }

    async fn pathconf(&self, object: Handle<'_>, e: &mut Enc) {
        let attr = match self.ino(object) {
            Ok(ino) => self.attr(ino).await.ok(),
            Err(status) => return Self::refused_post(e, status),
        };
        e.u32(Status::Ok.code());
        self.post_op(e, attr.as_ref());
        // The most links, the longest name, names too long refused, owners changed by root
        // alone, case kept and not ignored.
        e.u32(1)
            .u32(255)
            .bool(true)
            .bool(true)
            .bool(false)
            .bool(true);
    }

    async fn commit(&self, file: Handle<'_>, e: &mut Enc) {
        let ino = match self.ino(file) {
            Ok(ino) => ino,
            Err(status) => return Self::refused_wcc(e, status),
        };
        let pre = self.attr(ino).await.ok();
        let synced = if self.shown.is_synthetic(ino) {
            Ok(())
        } else {
            match self.handles.handle(&*self.vfs, ino, false).await {
                Ok(fh) => self.vfs.fsync(ino, fh, false).await,
                Err(errno) => Err(errno),
            }
        };
        let post = self.attr(ino).await.ok();
        match synced {
            Ok(()) => {
                e.u32(Status::Ok.code());
                self.wcc(e, pre.as_ref(), post.as_ref());
                e.u64(self.verifier);
            }
            Err(errno) => {
                e.u32(Status::of(errno).code());
                self.wcc(e, pre.as_ref(), post.as_ref());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_verifier_is_kept_in_whole_hundreds_of_nanoseconds_and_two_verifiers_differ() {
        let nanos = |verifier: u64| {
            verifier_time(verifier.to_be_bytes())
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        };
        // What a file system that keeps hundreds of nanoseconds, as NTFS, keeps whole.
        for verifier in [0, 1, 77, 78, 99, u64::from(u32::MAX), u64::MAX] {
            assert_eq!(nanos(verifier) % 100, 0, "{verifier}");
        }
        assert_ne!(
            verifier_time(77u64.to_be_bytes()),
            verifier_time(78u64.to_be_bytes())
        );
        assert_ne!(
            verifier_time((1u64 << 32).to_be_bytes()),
            verifier_time(0u64.to_be_bytes())
        );
    }
}
