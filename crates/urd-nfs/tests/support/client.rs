//! A small client of NFS version 3 over a stream, one call at a time: what checks the
//! server at the protocol level, where no mount can be made.

use std::collections::BTreeSet;
use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use urd_nfs::proto::{MOUNT_PROGRAM, NFS_PROGRAM, mount_procs, procs};
use urd_nfs::rpc::AuthSys;
use urd_nfs::xdr::{Dec, Enc, Garbage};

/// A file handle.
pub type Fh = Vec<u8>;

/// The attributes a reply gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FAttr {
    pub kind: u32,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub fsid: u64,
    pub fileid: u64,
    pub mtime: (u32, u32),
    pub ctime: (u32, u32),
}

/// An entry of a listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ent {
    pub fileid: u64,
    pub name: Vec<u8>,
    pub cookie: u64,
    pub attr: Option<FAttr>,
    pub fh: Option<Fh>,
}

/// A page of a listing.
#[derive(Clone, Debug, Default)]
pub struct Page {
    pub status: u32,
    pub dir: Option<FAttr>,
    pub entries: Vec<Ent>,
    pub verf: u64,
    pub eof: bool,
}

/// How a call ended, when it did not run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denied {
    /// Accepted, with this state other than `SUCCESS`.
    Accept(u32),
    /// `RPC_MISMATCH`.
    RpcMismatch,
    /// `AUTH_ERROR`, with why.
    Auth(u32),
}

/// What a call gives: the bytes of the result, or why it did not run.
pub type Answer = Result<Vec<u8>, Denied>;

fn garbage(_: Garbage) -> io::Error {
    io::Error::other("a malformed reply")
}

pub fn fattr(dec: &mut Dec<'_>) -> Result<FAttr, Garbage> {
    let kind = dec.u32()?;
    let mode = dec.u32()?;
    let nlink = dec.u32()?;
    let uid = dec.u32()?;
    let gid = dec.u32()?;
    let size = dec.u64()?;
    let _used = dec.u64()?;
    let _rdev = (dec.u32()?, dec.u32()?);
    let fsid = dec.u64()?;
    let fileid = dec.u64()?;
    let _atime = (dec.u32()?, dec.u32()?);
    let mtime = (dec.u32()?, dec.u32()?);
    let ctime = (dec.u32()?, dec.u32()?);
    Ok(FAttr {
        kind,
        mode,
        nlink,
        uid,
        gid,
        size,
        fsid,
        fileid,
        mtime,
        ctime,
    })
}

pub fn post_op(dec: &mut Dec<'_>) -> Result<Option<FAttr>, Garbage> {
    if dec.bool()? {
        fattr(dec).map(Some)
    } else {
        Ok(None)
    }
}

/// The attributes after, of `wcc_data`.
pub fn wcc(dec: &mut Dec<'_>) -> Result<Option<FAttr>, Garbage> {
    if dec.bool()? {
        dec.u64()?;
        dec.u64()?;
        dec.u64()?;
    }
    post_op(dec)
}

fn post_fh(dec: &mut Dec<'_>) -> Result<Option<Fh>, Garbage> {
    if dec.bool()? {
        Ok(Some(dec.opaque(64)?.to_vec()))
    } else {
        Ok(None)
    }
}

/// How CREATE makes a file.
#[derive(Clone, Copy, Debug)]
pub enum How {
    Unchecked { mode: u32, truncate: bool },
    Guarded { mode: u32 },
    Exclusive { verf: u64 },
}

/// What SETATTR sets.
#[derive(Clone, Copy, Debug, Default)]
pub struct Set {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub size: Option<u64>,
    pub mtime: Option<(u32, u32)>,
    pub guard: Option<(u32, u32)>,
}

/// A connection to a server.
pub struct Client<T> {
    stream: T,
    xid: u32,
    /// The credentials it calls with; `None` for `AUTH_NONE`.
    pub auth: Option<AuthSys>,
}

impl<T: AsyncRead + AsyncWrite + Unpin> Client<T> {
    /// A client on `stream`, calling as `uid` and `gid`.
    pub fn new(stream: T, uid: u32, gid: u32) -> Self {
        Self {
            stream,
            xid: 1,
            auth: Some(AuthSys::new(uid, gid, &[])),
        }
    }

    /// Sends `record` as one fragment, and reads the reply's record.
    pub async fn exchange(&mut self, record: &[u8]) -> io::Result<Vec<u8>> {
        self.send(record).await?;
        self.receive().await
    }

    /// Sends `record` as one fragment.
    pub async fn send(&mut self, record: &[u8]) -> io::Result<()> {
        let len = u32::try_from(record.len()).unwrap();
        let mut out = (0x8000_0000 | len).to_be_bytes().to_vec();
        out.extend_from_slice(record);
        self.stream.write_all(&out).await
    }

    /// Reads the next record.
    pub async fn receive(&mut self) -> io::Result<Vec<u8>> {
        let mut reply = Vec::new();
        loop {
            let mut mark = [0; 4];
            self.stream.read_exact(&mut mark).await?;
            let mark = u32::from_be_bytes(mark);
            let start = reply.len();
            reply.resize(start + (mark & 0x7fff_ffff) as usize, 0);
            self.stream.read_exact(&mut reply[start..]).await?;
            if mark & 0x8000_0000 != 0 {
                return Ok(reply);
            }
        }
    }

    /// The record of a call of `proc_` of version `vers` of `prog`, with `args`.
    pub fn record(&mut self, prog: u32, vers: u32, proc_: u32, args: &[u8]) -> Vec<u8> {
        self.xid += 1;
        let mut enc = Enc::new();
        enc.u32(self.xid)
            .u32(0)
            .u32(2)
            .u32(prog)
            .u32(vers)
            .u32(proc_);
        match &self.auth {
            Some(auth) => {
                let mut cred = Enc::new();
                auth.encode(b"test", &mut cred);
                enc.u32(1).opaque(cred.as_bytes());
            }
            None => {
                enc.u32(0).u32(0);
            }
        }
        enc.u32(0).u32(0);
        let mut record = enc.into_bytes();
        record.extend_from_slice(args);
        record
    }

    /// Calls `proc_` of `prog` (version 3) with `args`.
    pub async fn call(&mut self, prog: u32, proc_: u32, args: &[u8]) -> io::Result<Answer> {
        let record = self.record(prog, 3, proc_, args);
        let reply = self.exchange(&record).await?;
        self.answer(&reply)
    }

    /// The answer in `reply`, the reply to the last call.
    pub fn answer(&self, reply: &[u8]) -> io::Result<Answer> {
        let mut dec = Dec::new(reply);
        if dec.u32().map_err(garbage)? != self.xid {
            return Err(io::Error::other("a reply to another call"));
        }
        assert_eq!(dec.u32().map_err(garbage)?, 1, "a reply");
        match dec.u32().map_err(garbage)? {
            0 => {}
            _ => {
                return Ok(Err(match dec.u32().map_err(garbage)? {
                    0 => Denied::RpcMismatch,
                    _ => Denied::Auth(dec.u32().map_err(garbage)?),
                }));
            }
        }
        dec.u32().map_err(garbage)?;
        dec.opaque(400).map_err(garbage)?;
        match dec.u32().map_err(garbage)? {
            0 => Ok(Ok(dec.rest().to_vec())),
            state => Ok(Err(Denied::Accept(state))),
        }
    }

    async fn nfs(&mut self, proc_: u32, args: &Enc) -> io::Result<Vec<u8>> {
        self.call(NFS_PROGRAM, proc_, args.as_bytes())
            .await?
            .map_err(|denied| io::Error::other(format!("{denied:?}")))
    }

    /// The handle of the top, by MOUNT.
    pub async fn mount(&mut self) -> io::Result<Fh> {
        let mut args = Enc::new();
        args.opaque(b"/");
        let reply = self
            .call(MOUNT_PROGRAM, mount_procs::MNT, args.as_bytes())
            .await?
            .map_err(|denied| io::Error::other(format!("{denied:?}")))?;
        let mut dec = Dec::new(&reply);
        assert_eq!(dec.u32().map_err(garbage)?, 0, "MNT refused");
        let fh = dec.opaque(64).map_err(garbage)?.to_vec();
        let flavors = dec.u32().map_err(garbage)?;
        assert_eq!((flavors, dec.u32().map_err(garbage)?), (1, 1), "AUTH_SYS");
        Ok(fh)
    }

    pub async fn null(&mut self) -> io::Result<Answer> {
        self.call(NFS_PROGRAM, procs::NULL, &[]).await
    }

    pub async fn getattr(&mut self, fh: &[u8]) -> io::Result<(u32, Option<FAttr>)> {
        let mut args = Enc::new();
        args.opaque(fh);
        let reply = self.nfs(procs::GETATTR, &args).await?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        let attr = if status == 0 {
            Some(fattr(&mut dec).map_err(garbage)?)
        } else {
            None
        };
        Ok((status, attr))
    }

    pub async fn setattr(&mut self, fh: &[u8], set: Set) -> io::Result<(u32, Option<FAttr>)> {
        let mut args = Enc::new();
        args.opaque(fh);
        match set.mode {
            Some(mode) => args.bool(true).u32(mode),
            None => args.bool(false),
        };
        match set.uid {
            Some(uid) => args.bool(true).u32(uid),
            None => args.bool(false),
        };
        args.bool(false);
        match set.size {
            Some(size) => args.bool(true).u64(size),
            None => args.bool(false),
        };
        args.u32(0);
        match set.mtime {
            Some((secs, nanos)) => args.u32(2).u32(secs).u32(nanos),
            None => args.u32(0),
        };
        match set.guard {
            Some((secs, nanos)) => args.bool(true).u32(secs).u32(nanos),
            None => args.bool(false),
        };
        let reply = self.nfs(procs::SETATTR, &args).await?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        let attr = wcc(&mut dec).map_err(garbage)?;
        Ok((status, attr))
    }

    /// LOOKUP: the status, the handle and attributes found, the directory's attributes.
    pub async fn lookup_full(
        &mut self,
        dir: &[u8],
        name: &[u8],
    ) -> io::Result<(u32, Option<(Fh, Option<FAttr>)>, Option<FAttr>)> {
        let mut args = Enc::new();
        args.opaque(dir).opaque(name);
        let reply = self.nfs(procs::LOOKUP, &args).await?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        if status != 0 {
            let dir = post_op(&mut dec).map_err(garbage)?;
            return Ok((status, None, dir));
        }
        let fh = dec.opaque(64).map_err(garbage)?.to_vec();
        let attr = post_op(&mut dec).map_err(garbage)?;
        let dir = post_op(&mut dec).map_err(garbage)?;
        Ok((status, Some((fh, attr)), dir))
    }

    pub async fn lookup(
        &mut self,
        dir: &[u8],
        name: &[u8],
    ) -> io::Result<(u32, Option<(Fh, Option<FAttr>)>)> {
        let (status, found, _) = self.lookup_full(dir, name).await?;
        Ok((status, found))
    }

    /// The handle of `dir`'s `name`, which must be there.
    pub async fn find(&mut self, dir: &[u8], name: &str) -> Fh {
        match self.lookup(dir, name.as_bytes()).await.unwrap() {
            (0, Some((fh, _))) => fh,
            other => panic!("{name}: {other:?}"),
        }
    }

    pub async fn access(&mut self, fh: &[u8], want: u32) -> io::Result<(u32, u32)> {
        let mut args = Enc::new();
        args.opaque(fh).u32(want);
        let reply = self.nfs(procs::ACCESS, &args).await?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        post_op(&mut dec).map_err(garbage)?;
        let granted = if status == 0 {
            dec.u32().map_err(garbage)?
        } else {
            0
        };
        Ok((status, granted))
    }

    pub async fn readlink(&mut self, fh: &[u8]) -> io::Result<(u32, Vec<u8>)> {
        let mut args = Enc::new();
        args.opaque(fh);
        let reply = self.nfs(procs::READLINK, &args).await?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        post_op(&mut dec).map_err(garbage)?;
        let target = if status == 0 {
            dec.opaque(4096).map_err(garbage)?.to_vec()
        } else {
            Vec::new()
        };
        Ok((status, target))
    }

    /// READ: the status, the bytes, whether the end was reached.
    pub async fn read(
        &mut self,
        fh: &[u8],
        offset: u64,
        count: u32,
    ) -> io::Result<(u32, Vec<u8>, bool)> {
        let mut args = Enc::new();
        args.opaque(fh).u64(offset).u32(count);
        let reply = self.nfs(procs::READ, &args).await?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        post_op(&mut dec).map_err(garbage)?;
        if status != 0 {
            return Ok((status, Vec::new(), false));
        }
        let count = dec.u32().map_err(garbage)?;
        let eof = dec.bool().map_err(garbage)?;
        let data = dec.opaque(1 << 21).map_err(garbage)?.to_vec();
        assert_eq!(count as usize, data.len());
        Ok((status, data, eof))
    }

    /// Every byte of the file `fh`, read in pieces of `piece`.
    pub async fn read_all(&mut self, fh: &[u8], piece: u32) -> io::Result<Vec<u8>> {
        let mut all = Vec::new();
        loop {
            let (status, data, eof) = self.read(fh, all.len() as u64, piece).await?;
            assert_eq!(status, 0, "READ at {}", all.len());
            all.extend_from_slice(&data);
            if eof {
                return Ok(all);
            }
            assert!(!data.is_empty(), "a READ of nothing before the end");
        }
    }

    /// WRITE: status, count, how it was committed, verifier.
    pub async fn write(
        &mut self,
        fh: &[u8],
        offset: u64,
        data: &[u8],
        stable: u32,
    ) -> io::Result<(u32, u32, u32, u64)> {
        let mut args = Enc::with_capacity(data.len() + 64);
        args.opaque(fh)
            .u64(offset)
            .u32(u32::try_from(data.len()).unwrap())
            .u32(stable)
            .opaque(data);
        let reply = self.nfs(procs::WRITE, &args).await?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        wcc(&mut dec).map_err(garbage)?;
        if status != 0 {
            return Ok((status, 0, 0, 0));
        }
        let count = dec.u32().map_err(garbage)?;
        let committed = dec.u32().map_err(garbage)?;
        let verf = dec.u64().map_err(garbage)?;
        Ok((status, count, committed, verf))
    }

    fn made(reply: &[u8]) -> io::Result<(u32, Option<Fh>, Option<FAttr>)> {
        let mut dec = Dec::new(reply);
        let status = dec.u32().map_err(garbage)?;
        if status != 0 {
            wcc(&mut dec).map_err(garbage)?;
            return Ok((status, None, None));
        }
        let fh = post_fh(&mut dec).map_err(garbage)?;
        let attr = post_op(&mut dec).map_err(garbage)?;
        wcc(&mut dec).map_err(garbage)?;
        Ok((status, fh, attr))
    }

    pub async fn create(
        &mut self,
        dir: &[u8],
        name: &[u8],
        how: How,
    ) -> io::Result<(u32, Option<Fh>, Option<FAttr>)> {
        let mut args = Enc::new();
        args.opaque(dir).opaque(name);
        match how {
            How::Unchecked { mode, truncate } => {
                args.u32(0).bool(true).u32(mode).bool(false).bool(false);
                if truncate {
                    args.bool(true).u64(0);
                } else {
                    args.bool(false);
                }
                args.u32(0).u32(0);
            }
            How::Guarded { mode } => {
                args.u32(1)
                    .bool(true)
                    .u32(mode)
                    .bool(false)
                    .bool(false)
                    .bool(false)
                    .u32(0)
                    .u32(0);
            }
            How::Exclusive { verf } => {
                args.u32(2).u64(verf);
            }
        }
        let reply = self.nfs(procs::CREATE, &args).await?;
        Self::made(&reply)
    }

    pub async fn mkdir(
        &mut self,
        dir: &[u8],
        name: &[u8],
        mode: u32,
    ) -> io::Result<(u32, Option<Fh>, Option<FAttr>)> {
        let mut args = Enc::new();
        args.opaque(dir)
            .opaque(name)
            .bool(true)
            .u32(mode)
            .bool(false)
            .bool(false)
            .bool(false)
            .u32(0)
            .u32(0);
        let reply = self.nfs(procs::MKDIR, &args).await?;
        Self::made(&reply)
    }

    pub async fn symlink(
        &mut self,
        dir: &[u8],
        name: &[u8],
        target: &[u8],
    ) -> io::Result<(u32, Option<Fh>, Option<FAttr>)> {
        let mut args = Enc::new();
        args.opaque(dir)
            .opaque(name)
            .bool(false)
            .bool(false)
            .bool(false)
            .bool(false)
            .u32(0)
            .u32(0)
            .opaque(target);
        let reply = self.nfs(procs::SYMLINK, &args).await?;
        Self::made(&reply)
    }

    /// MKNOD of a pipe.
    pub async fn mknod(&mut self, dir: &[u8], name: &[u8]) -> io::Result<u32> {
        let mut args = Enc::new();
        // NF3FIFO, then its attributes.
        args.opaque(dir)
            .opaque(name)
            .u32(7)
            .bool(false)
            .bool(false)
            .bool(false)
            .bool(false)
            .u32(0)
            .u32(0);
        let reply = self.nfs(procs::MKNOD, &args).await?;
        Dec::new(&reply).u32().map_err(garbage)
    }

    /// The status of a reply whose result is a status and `wcc_data`, which must read.
    fn status_wcc(reply: &[u8], wccs: usize) -> io::Result<u32> {
        let mut dec = Dec::new(reply);
        let status = dec.u32().map_err(garbage)?;
        for _ in 0..wccs {
            wcc(&mut dec).map_err(garbage)?;
        }
        Ok(status)
    }

    pub async fn remove(&mut self, dir: &[u8], name: &[u8]) -> io::Result<u32> {
        let mut args = Enc::new();
        args.opaque(dir).opaque(name);
        Self::status_wcc(&self.nfs(procs::REMOVE, &args).await?, 1)
    }

    pub async fn rmdir(&mut self, dir: &[u8], name: &[u8]) -> io::Result<u32> {
        let mut args = Enc::new();
        args.opaque(dir).opaque(name);
        Self::status_wcc(&self.nfs(procs::RMDIR, &args).await?, 1)
    }

    pub async fn rename(
        &mut self,
        from: &[u8],
        name: &[u8],
        to: &[u8],
        new_name: &[u8],
    ) -> io::Result<u32> {
        let mut args = Enc::new();
        args.opaque(from).opaque(name).opaque(to).opaque(new_name);
        Self::status_wcc(&self.nfs(procs::RENAME, &args).await?, 2)
    }

    pub async fn link(&mut self, file: &[u8], dir: &[u8], name: &[u8]) -> io::Result<u32> {
        let mut args = Enc::new();
        args.opaque(file).opaque(dir).opaque(name);
        let reply = self.nfs(procs::LINK, &args).await?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        post_op(&mut dec).map_err(garbage)?;
        wcc(&mut dec).map_err(garbage)?;
        Ok(status)
    }

    pub async fn readdir(
        &mut self,
        dir: &[u8],
        cookie: u64,
        verf: u64,
        count: u32,
    ) -> io::Result<Page> {
        let mut args = Enc::new();
        args.opaque(dir).u64(cookie).u64(verf).u32(count);
        let reply = self.nfs(procs::READDIR, &args).await?;
        Self::page(&reply, false)
    }

    pub async fn readdirplus(
        &mut self,
        dir: &[u8],
        cookie: u64,
        verf: u64,
        dircount: u32,
        maxcount: u32,
    ) -> io::Result<Page> {
        let mut args = Enc::new();
        args.opaque(dir)
            .u64(cookie)
            .u64(verf)
            .u32(dircount)
            .u32(maxcount);
        let reply = self.nfs(procs::READDIRPLUS, &args).await?;
        Self::page(&reply, true)
    }

    fn page(reply: &[u8], plus: bool) -> io::Result<Page> {
        let mut dec = Dec::new(reply);
        let status = dec.u32().map_err(garbage)?;
        let dir = post_op(&mut dec).map_err(garbage)?;
        if status != 0 {
            return Ok(Page {
                status,
                dir,
                ..Page::default()
            });
        }
        let verf = dec.u64().map_err(garbage)?;
        let mut entries = Vec::new();
        while dec.bool().map_err(garbage)? {
            let fileid = dec.u64().map_err(garbage)?;
            let name = dec.opaque(1024).map_err(garbage)?.to_vec();
            let cookie = dec.u64().map_err(garbage)?;
            let (attr, fh) = if plus {
                (
                    post_op(&mut dec).map_err(garbage)?,
                    post_fh(&mut dec).map_err(garbage)?,
                )
            } else {
                (None, None)
            };
            entries.push(Ent {
                fileid,
                name,
                cookie,
                attr,
                fh,
            });
        }
        let eof = dec.bool().map_err(garbage)?;
        assert_eq!(dec.rest(), b"", "bytes after the listing");
        Ok(Page {
            status,
            dir,
            entries,
            verf,
            eof,
        })
    }

    /// The whole listing of `dir`, page after page of `size` bytes, as a client goes
    /// through it: an error if a page fails, an entry's cookie comes twice, or a page is
    /// empty before the end.
    pub async fn list(&mut self, dir: &[u8], plus: bool, size: u32) -> io::Result<Vec<Ent>> {
        let (mut cookie, mut verf) = (0, 0);
        let mut all: Vec<Ent> = Vec::new();
        let mut seen = BTreeSet::new();
        loop {
            let page = if plus {
                self.readdirplus(dir, cookie, verf, size, size).await?
            } else {
                self.readdir(dir, cookie, verf, size).await?
            };
            if page.status != 0 {
                return Err(io::Error::other(format!("status {}", page.status)));
            }
            verf = page.verf;
            if page.entries.is_empty() && !page.eof {
                return Err(io::Error::other("an empty page before the end"));
            }
            for entry in page.entries {
                if !seen.insert((entry.cookie, entry.name.clone())) {
                    return Err(io::Error::other(format!(
                        "{:?} given twice: the listing loops",
                        String::from_utf8_lossy(&entry.name)
                    )));
                }
                cookie = entry.cookie;
                all.push(entry);
            }
            if page.eof {
                return Ok(all);
            }
        }
    }

    pub async fn commit(&mut self, fh: &[u8]) -> io::Result<(u32, u64)> {
        let mut args = Enc::new();
        args.opaque(fh).u64(0).u32(0);
        let reply = self.nfs(procs::COMMIT, &args).await?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        wcc(&mut dec).map_err(garbage)?;
        let verf = if status == 0 {
            dec.u64().map_err(garbage)?
        } else {
            0
        };
        Ok((status, verf))
    }

    /// FSSTAT: the status, then total, free and available bytes, total and free files.
    pub async fn fsstat(&mut self, fh: &[u8]) -> io::Result<(u32, [u64; 5])> {
        let mut args = Enc::new();
        args.opaque(fh);
        let reply = self.nfs(procs::FSSTAT, &args).await?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        post_op(&mut dec).map_err(garbage)?;
        if status != 0 {
            return Ok((status, [0; 5]));
        }
        let mut totals = [0; 5];
        for total in &mut totals {
            *total = dec.u64().map_err(garbage)?;
        }
        Ok((status, totals))
    }

    /// FSINFO: the status, then rtmax, rtpref, rtmult, wtmax, wtpref, wtmult, dtpref, and
    /// the properties.
    pub async fn fsinfo(&mut self, fh: &[u8]) -> io::Result<(u32, [u32; 7], u32)> {
        let mut args = Enc::new();
        args.opaque(fh);
        let reply = self.nfs(procs::FSINFO, &args).await?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        post_op(&mut dec).map_err(garbage)?;
        if status != 0 {
            return Ok((status, [0; 7], 0));
        }
        let mut sizes = [0; 7];
        for size in &mut sizes {
            *size = dec.u32().map_err(garbage)?;
        }
        dec.u64().map_err(garbage)?;
        dec.u32().map_err(garbage)?;
        dec.u32().map_err(garbage)?;
        let properties = dec.u32().map_err(garbage)?;
        Ok((status, sizes, properties))
    }

    /// PATHCONF: the status, the most links, the longest name, then `no_trunc`,
    /// `chown_restricted`, `case_insensitive`, `case_preserving`.
    pub async fn pathconf(&mut self, fh: &[u8]) -> io::Result<(u32, u32, u32, [bool; 4])> {
        let mut args = Enc::new();
        args.opaque(fh);
        let reply = self.nfs(procs::PATHCONF, &args).await?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        post_op(&mut dec).map_err(garbage)?;
        if status != 0 {
            return Ok((status, 0, 0, [false; 4]));
        }
        let links = dec.u32().map_err(garbage)?;
        let name = dec.u32().map_err(garbage)?;
        let mut flags = [false; 4];
        for flag in &mut flags {
            *flag = dec.bool().map_err(garbage)?;
        }
        Ok((status, links, name, flags))
    }

    /// Walks `path` from `top`, `/` between names.
    pub async fn walk(&mut self, top: &[u8], path: &str) -> io::Result<(u32, Option<Fh>)> {
        let mut fh = top.to_vec();
        for name in path.split('/').filter(|name| !name.is_empty()) {
            match self.lookup(&fh, name.as_bytes()).await? {
                (0, Some((next, _))) => fh = next,
                (status, _) => return Ok((status, None)),
            }
        }
        Ok((0, Some(fh)))
    }
}
