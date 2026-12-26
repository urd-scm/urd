//! The `nfsserve` crate over the core: its `NFSFileSystem` trait, each method mapped to the
//! calls of [`RequestFs`].
//!
//! What the trait gives and takes shapes the mapping:
//! - LOOKUP gives a file id only: the crate asks GETATTR next, a second call of the core.
//! - READDIR(PLUS) pages by "the entries after this file id": no verifier reaches the trait,
//!   so the adapter keeps the last listing of each folder, with the place of each id it gave,
//!   and takes a new one when the client starts again (`start_after` 0). Plain READDIR never
//!   passes the cookie on (`readdir_simple` has none): a folder larger than one page is
//!   listed from its start again at each call.
//! - WRITE is answered `FILE_SYNC` by the crate, and COMMIT is not served: the core's
//!   deferred durability is either a lie to the client, or an `fsync` per WRITE
//!   (`sync_writes`).
//! - MKDIR passes no mode; RMDIR and REMOVE both call `remove`; ACCESS grants all asked.
//! - File handles: by default the crate's, which carry the time the process started and
//!   go stale at every restart; `stable_handles` gives the workspace's salt instead.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use nfsserve::nfs::{
    fattr3, fileid3, filename3, fsinfo3, ftype3, nfs_fh3, nfspath3, nfsstat3, nfstime3,
    post_op_attr, sattr3, set_atime, set_gid3, set_mode3, set_mtime, set_size3, set_uid3,
    specdata3,
};
use nfsserve::vfs::{DirEntry as NfsDirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use urd_vfs::{Attr, Errno, Kind, OpenFlags, ROOT, RenameFlags, RequestFs, SetAttr, TimeSet};

use crate::handles::{self, Handles, stable};

/// The core's error as the crate's status.
pub fn status(errno: Errno) -> nfsstat3 {
    match errno {
        Errno::Perm => nfsstat3::NFS3ERR_PERM,
        Errno::NoEnt => nfsstat3::NFS3ERR_NOENT,
        Errno::Exist => nfsstat3::NFS3ERR_EXIST,
        Errno::NotDir => nfsstat3::NFS3ERR_NOTDIR,
        Errno::IsDir => nfsstat3::NFS3ERR_ISDIR,
        Errno::Inval | Errno::Loop | Errno::IlSeq => nfsstat3::NFS3ERR_INVAL,
        Errno::FBig => nfsstat3::NFS3ERR_FBIG,
        Errno::NoSpc => nfsstat3::NFS3ERR_NOSPC,
        Errno::NameTooLong => nfsstat3::NFS3ERR_NAMETOOLONG,
        Errno::NotEmpty => nfsstat3::NFS3ERR_NOTEMPTY,
        Errno::Stale => nfsstat3::NFS3ERR_STALE,
        Errno::NotSup => nfsstat3::NFS3ERR_NOTSUPP,
        _ => nfsstat3::NFS3ERR_IO,
    }
}

fn nfstime(time: SystemTime) -> nfstime3 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => nfstime3 {
            seconds: u32::try_from(after.as_secs()).unwrap_or(u32::MAX),
            nseconds: after.subsec_nanos(),
        },
        Err(_) => nfstime3::default(),
    }
}

fn time_of(time: &nfstime3) -> SystemTime {
    UNIX_EPOCH + std::time::Duration::new(u64::from(time.seconds), time.nseconds.min(999_999_999))
}

/// The last listing of a folder: the core's handle, and the place after each id given.
struct Listing {
    fh: u64,
    after: BTreeMap<u64, u64>,
}

/// The core, as `nfsserve` calls it.
pub struct Theirs<F> {
    pub fs: Arc<F>,
    pub handles: Handles,
    listings: Mutex<BTreeMap<u64, Listing>>,
    uid: u32,
    gid: u32,
    /// Handles that stay valid across restarts: the workspace's salt.
    pub stable_handles: Option<u64>,
    /// The crate's own: the time the process started, in milliseconds.
    generation: u64,
    /// An `fsync` after each WRITE, which the crate answers `FILE_SYNC`.
    pub sync_writes: bool,
    /// The whole overlay made durable before a change of names or attributes is answered,
    /// as NFSv3 asks of a server.
    pub stable_meta: bool,
}

impl<F: RequestFs + 'static> Theirs<F> {
    pub fn new(fs: Arc<F>, stable_handles: Option<u64>, sync_writes: bool) -> Self {
        let generation = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        Self {
            fs,
            handles: Handles::default(),
            listings: Mutex::new(BTreeMap::new()),
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
            stable_handles,
            generation,
            sync_writes,
            stable_meta: false,
        }
    }

    /// With `stable_meta`: every change recorded so far made durable.
    async fn stable<T>(&self, answer: Result<T, nfsstat3>) -> Result<T, nfsstat3> {
        if self.stable_meta && answer.is_ok() {
            stable(&*self.fs).await.map_err(status)?;
        }
        answer
    }

    fn fattr(&self, attr: &Attr) -> fattr3 {
        fattr3 {
            ftype: match attr.kind {
                Kind::File => ftype3::NF3REG,
                Kind::Dir => ftype3::NF3DIR,
                Kind::Symlink => ftype3::NF3LNK,
            },
            mode: u32::from(attr.perm),
            nlink: attr.nlink,
            uid: self.uid,
            gid: self.gid,
            size: attr.size,
            used: attr.size.next_multiple_of(4096),
            rdev: specdata3::default(),
            fsid: self.stable_handles.unwrap_or(1),
            fileid: attr.ino,
            atime: nfstime(attr.atime),
            mtime: nfstime(attr.mtime),
            ctime: nfstime(attr.ctime),
        }
    }

    fn set(attr: &sattr3) -> Result<SetAttr, nfsstat3> {
        let time = |set: Option<TimeSet>| set;
        Ok(SetAttr {
            size: match attr.size {
                set_size3::size(size) => Some(size),
                set_size3::Void => None,
            },
            perm: match attr.mode {
                set_mode3::mode(mode) => Some((mode & 0o7777) as u16),
                set_mode3::Void => None,
            },
            atime: time(match &attr.atime {
                set_atime::DONT_CHANGE => None,
                set_atime::SET_TO_SERVER_TIME => Some(TimeSet::Now),
                set_atime::SET_TO_CLIENT_TIME(at) => Some(TimeSet::At(time_of(at))),
            }),
            mtime: time(match &attr.mtime {
                set_mtime::DONT_CHANGE => None,
                set_mtime::SET_TO_SERVER_TIME => Some(TimeSet::Now),
                set_mtime::SET_TO_CLIENT_TIME(at) => Some(TimeSet::At(time_of(at))),
            }),
        })
    }

    fn owner_ok(&self, attr: &sattr3) -> bool {
        let uid = matches!(attr.uid, set_uid3::uid(uid) if uid != self.uid);
        let gid = matches!(attr.gid, set_gid3::gid(gid) if gid != self.gid);
        !uid && !gid
    }

    fn listings(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, Listing>> {
        self.listings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn close_listing(&self, dir: u64) {
        let old = self.listings().remove(&dir);
        if let Some(old) = old {
            let _ = self.fs.releasedir(dir, old.fh).await;
        }
    }
}

#[async_trait]
impl<F: RequestFs + 'static> NFSFileSystem for Theirs<F> {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    fn root_dir(&self) -> fileid3 {
        ROOT
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        self.fs
            .lookup(dirid, &filename.0)
            .await
            .map(|entry| entry.attr.ino)
            .map_err(status)
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        self.fs
            .getattr(id)
            .await
            .map(|attr| self.fattr(&attr))
            .map_err(status)
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        if !self.owner_ok(&setattr) {
            return Err(nfsstat3::NFS3ERR_PERM);
        }
        let change = Self::set(&setattr)?;
        let answer = self
            .fs
            .setattr(id, None, change)
            .await
            .map(|attr| self.fattr(&attr))
            .map_err(status);
        self.stable(answer).await
    }

    async fn read(
        &self,
        id: fileid3,
        offset: u64,
        count: u32,
    ) -> Result<(Vec<u8>, bool), nfsstat3> {
        let data = handles::read(&*self.fs, &self.handles, id, offset, count)
            .await
            .map_err(status)?;
        let size = self.fs.getattr(id).await.map_err(status)?.size;
        let eof = offset + data.len() as u64 >= size;
        Ok((data, eof))
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        let (fh, _) = handles::write(&*self.fs, &self.handles, id, offset, data)
            .await
            .map_err(status)?;
        if self.sync_writes {
            self.fs.fsync(id, fh, true).await.map_err(status)?;
        }
        self.getattr(id).await
    }

    async fn create(
        &self,
        dirid: fileid3,
        filename: &filename3,
        attr: sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let mode = match attr.mode {
            set_mode3::mode(mode) => mode,
            set_mode3::Void => 0o644,
        };
        let (entry, opened) = self
            .fs
            .create(dirid, &filename.0, mode, OpenFlags::read_write())
            .await
            .map_err(status)?;
        let ino = entry.attr.ino;
        let (_, close) = self.handles.put(ino, opened.fh, true);
        for (ino, fh) in close {
            let _ = self.fs.release(ino, fh).await;
        }
        let attr = if matches!(attr.size, set_size3::size(0)) && entry.attr.size != 0 {
            let cut = SetAttr {
                size: Some(0),
                ..SetAttr::default()
            };
            self.fs.setattr(ino, None, cut).await.map_err(status)?
        } else {
            entry.attr
        };
        self.stable(Ok((ino, self.fattr(&attr)))).await
    }

    async fn create_exclusive(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> Result<fileid3, nfsstat3> {
        let flags = OpenFlags {
            exclusive: true,
            ..OpenFlags::read_write()
        };
        let (entry, opened) = self
            .fs
            .create(dirid, &filename.0, 0o644, flags)
            .await
            .map_err(status)?;
        let (_, close) = self.handles.put(entry.attr.ino, opened.fh, true);
        for (ino, fh) in close {
            let _ = self.fs.release(ino, fh).await;
        }
        self.stable(Ok(entry.attr.ino)).await
    }

    async fn mkdir(
        &self,
        dirid: fileid3,
        dirname: &filename3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let entry = self
            .fs
            .mkdir(dirid, &dirname.0, 0o755)
            .await
            .map_err(status)?;
        self.stable(Ok((entry.attr.ino, self.fattr(&entry.attr))))
            .await
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        let entry = self.fs.lookup(dirid, &filename.0).await.map_err(status)?;
        let done = if entry.attr.kind == Kind::Dir {
            self.fs.rmdir(dirid, &filename.0).await
        } else {
            self.fs.unlink(dirid, &filename.0).await
        };
        done.map_err(status)?;
        if let Some(fh) = self.handles.take(entry.attr.ino) {
            let _ = self.fs.release(entry.attr.ino, fh).await;
        }
        self.stable(Ok(())).await
    }

    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        let replaced = self.fs.lookup(to_dirid, &to_filename.0).await.ok();
        self.fs
            .rename(
                from_dirid,
                &from_filename.0,
                to_dirid,
                &to_filename.0,
                RenameFlags::default(),
            )
            .await
            .map_err(status)?;
        if let Some(entry) = replaced
            && let Some(fh) = self.handles.take(entry.attr.ino)
        {
            let _ = self.fs.release(entry.attr.ino, fh).await;
        }
        self.stable(Ok(())).await
    }

    async fn readdir(
        &self,
        dirid: fileid3,
        start_after: fileid3,
        max_entries: usize,
    ) -> Result<ReadDirResult, nfsstat3> {
        // The place to go on from: in the folder's last listing, if it gave that id.
        let kept = if start_after == 0 {
            None
        } else {
            self.listings()
                .get(&dirid)
                .and_then(|listing| listing.after.get(&start_after).map(|at| (listing.fh, *at)))
        };
        let (fh, offset, skip_to) = match kept {
            Some((fh, at)) => (fh, at, None),
            None => {
                self.close_listing(dirid).await;
                let fh = self.fs.opendir(dirid).await.map_err(status)?;
                self.listings().insert(
                    dirid,
                    Listing {
                        fh,
                        after: BTreeMap::new(),
                    },
                );
                (fh, 0, (start_after != 0).then_some(start_after))
            }
        };
        let mut entries = Vec::new();
        let mut skipping = skip_to;
        let mut end = true;
        let mut given = Vec::new();
        let mut add = |entry: urd_vfs::DirEntry<'_>| {
            if let Some(after) = skipping {
                if entry.ino == after {
                    skipping = None;
                }
                given.push((entry.ino, entry.next));
                return true;
            }
            if entries.len() >= max_entries {
                end = false;
                return false;
            }
            given.push((entry.ino, entry.next));
            entries.push(NfsDirEntry {
                fileid: entry.ino,
                name: entry.name.as_bytes().into(),
                attr: entry.attr.map(|attr| self.fattr(&attr)).unwrap_or_default(),
            });
            true
        };
        self.fs
            .readdir(dirid, fh, offset, true, &mut add)
            .await
            .map_err(status)?;
        if end {
            self.close_listing(dirid).await;
        } else if let Some(listing) = self.listings().get_mut(&dirid) {
            listing.after.extend(given);
        }
        Ok(ReadDirResult { entries, end })
    }

    async fn symlink(
        &self,
        dirid: fileid3,
        linkname: &filename3,
        symlink: &nfspath3,
        _attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let entry = self
            .fs
            .symlink(dirid, &linkname.0, &symlink.0)
            .await
            .map_err(status)?;
        self.stable(Ok((entry.attr.ino, self.fattr(&entry.attr))))
            .await
    }

    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsstat3> {
        self.fs.readlink(id).await.map(Into::into).map_err(status)
    }

    /// As the layer of our own answers: reads, writes and listings of up to 1 MiB (the
    /// crate's own prefers reads of 124 KiB).
    async fn fsinfo(&self, root_fileid: fileid3) -> Result<fsinfo3, nfsstat3> {
        let attr = match self.getattr(root_fileid).await {
            Ok(attr) => post_op_attr::attributes(attr),
            Err(_) => post_op_attr::Void,
        };
        Ok(fsinfo3 {
            obj_attributes: attr,
            rtmax: 1 << 20,
            rtpref: 1 << 20,
            rtmult: 4096,
            wtmax: 1 << 20,
            wtpref: 1 << 20,
            wtmult: 4096,
            dtpref: 1 << 20,
            maxfilesize: u64::MAX >> 1,
            time_delta: nfstime3 {
                seconds: 0,
                nseconds: 1,
            },
            properties: nfsserve::nfs::FSF_SYMLINK
                | nfsserve::nfs::FSF_HOMOGENEOUS
                | nfsserve::nfs::FSF_CANSETTIME,
        })
    }

    fn id_to_fh(&self, id: fileid3) -> nfs_fh3 {
        let first = self.stable_handles.unwrap_or(self.generation);
        let mut data = Vec::with_capacity(16);
        data.extend_from_slice(&first.to_le_bytes());
        data.extend_from_slice(&id.to_le_bytes());
        nfs_fh3 { data }
    }

    fn fh_to_id(&self, fh: &nfs_fh3) -> Result<fileid3, nfsstat3> {
        if fh.data.len() != 16 {
            return Err(nfsstat3::NFS3ERR_BADHANDLE);
        }
        let first = u64::from_le_bytes(
            fh.data[..8]
                .try_into()
                .map_err(|_| nfsstat3::NFS3ERR_BADHANDLE)?,
        );
        let id = u64::from_le_bytes(
            fh.data[8..]
                .try_into()
                .map_err(|_| nfsstat3::NFS3ERR_BADHANDLE)?,
        );
        match self.stable_handles {
            Some(salt) if first == salt => Ok(id),
            Some(_) => Err(nfsstat3::NFS3ERR_STALE),
            None if first == self.generation => Ok(id),
            None if first < self.generation => Err(nfsstat3::NFS3ERR_STALE),
            None => Err(nfsstat3::NFS3ERR_BADHANDLE),
        }
    }
}
