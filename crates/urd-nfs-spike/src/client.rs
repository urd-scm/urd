//! A small NFSv3 client over TCP, one call at a time: what checks the layers at the protocol
//! level where no mount can be made, and measures them without a kernel between.

use std::io::{self, Read, Write};
use std::net::TcpStream;

use crate::xdr::{Dec, Enc, Garbage};

pub const NFS: u32 = 100_003;
pub const MOUNT: u32 = 100_005;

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

/// A page of a listing: status, entries, verifier, end.
#[derive(Clone, Debug, Default)]
pub struct Page {
    pub status: u32,
    pub entries: Vec<Ent>,
    pub verf: u64,
    pub eof: bool,
}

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
    let _fsid = dec.u64()?;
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

fn wcc(dec: &mut Dec<'_>) -> Result<Option<FAttr>, Garbage> {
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

/// A connection to a server.
pub struct Client {
    stream: TcpStream,
    xid: u32,
    pub uid: u32,
    pub gid: u32,
}

impl Client {
    pub fn connect(addr: &str) -> io::Result<Self> {
        let stream = TcpStream::connect(addr)?;
        stream.set_nodelay(true)?;
        Ok(Self {
            stream,
            xid: 1,
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
        })
    }

    /// Calls `proc_` of `prog` with `args`, and gives the result's bytes (after `SUCCESS`).
    pub fn call(&mut self, prog: u32, proc_: u32, args: &[u8]) -> io::Result<Vec<u8>> {
        self.xid += 1;
        let mut enc = Enc::with_capacity(args.len() + 96);
        enc.u32(0)
            .u32(self.xid)
            .u32(0)
            .u32(2)
            .u32(prog)
            .u32(3)
            .u32(proc_);
        let mut cred = Enc::new();
        cred.u32(0)
            .opaque(b"spike")
            .u32(self.uid)
            .u32(self.gid)
            .u32(0);
        enc.u32(1).opaque(&cred.buf).u32(0).u32(0);
        enc.buf.extend_from_slice(args);
        let len = enc.len() as u32 - 4;
        enc.put_u32_at(0, 0x8000_0000 | len);
        self.stream.write_all(&enc.buf)?;
        let mut record = Vec::new();
        loop {
            let mut mark = [0; 4];
            self.stream.read_exact(&mut mark)?;
            let mark = u32::from_be_bytes(mark);
            let start = record.len();
            record.resize(start + (mark & 0x7fff_ffff) as usize, 0);
            self.stream.read_exact(&mut record[start..])?;
            if mark & 0x8000_0000 != 0 {
                break;
            }
        }
        let mut dec = Dec::new(&record);
        let xid = dec.u32().map_err(garbage)?;
        if xid != self.xid {
            return Err(io::Error::other("a reply to another call"));
        }
        let (_, stat) = (dec.u32().map_err(garbage)?, dec.u32().map_err(garbage)?);
        if stat != 0 {
            return Err(io::Error::other("the call was denied"));
        }
        dec.u32().map_err(garbage)?;
        dec.opaque(400).map_err(garbage)?;
        let accept = dec.u32().map_err(garbage)?;
        if accept != 0 {
            return Err(io::Error::other(format!("accept state {accept}")));
        }
        Ok(record[dec.pos()..].to_vec())
    }

    fn nfs(&mut self, proc_: u32, args: &Enc) -> io::Result<Vec<u8>> {
        self.call(NFS, proc_, &args.buf)
    }

    /// The handle of the top, by MOUNT.
    pub fn mount(&mut self) -> io::Result<Fh> {
        let mut args = Enc::new();
        args.opaque(b"/");
        let reply = self.call(MOUNT, 1, &args.buf)?;
        let mut dec = Dec::new(&reply);
        if dec.u32().map_err(garbage)? != 0 {
            return Err(io::Error::other("MNT refused"));
        }
        Ok(dec.opaque(64).map_err(garbage)?.to_vec())
    }

    pub fn null(&mut self) -> io::Result<()> {
        self.nfs(0, &Enc::new()).map(|_| ())
    }

    pub fn getattr(&mut self, fh: &[u8]) -> io::Result<(u32, Option<FAttr>)> {
        let mut args = Enc::new();
        args.opaque(fh);
        let reply = self.nfs(1, &args)?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        let attr = if status == 0 {
            Some(fattr(&mut dec).map_err(garbage)?)
        } else {
            None
        };
        Ok((status, attr))
    }

    /// SETATTR of the mode, the size and the time of the content, each if given.
    pub fn setattr(
        &mut self,
        fh: &[u8],
        mode: Option<u32>,
        size: Option<u64>,
        mtime: Option<(u32, u32)>,
    ) -> io::Result<(u32, Option<FAttr>)> {
        let mut args = Enc::new();
        args.opaque(fh);
        match mode {
            Some(mode) => args.bool(true).u32(mode),
            None => args.bool(false),
        };
        args.bool(false).bool(false);
        match size {
            Some(size) => args.bool(true).u64(size),
            None => args.bool(false),
        };
        args.u32(0);
        match mtime {
            Some((secs, nanos)) => args.u32(2).u32(secs).u32(nanos),
            None => args.u32(0),
        };
        args.bool(false);
        let reply = self.nfs(2, &args)?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        let attr = wcc(&mut dec).map_err(garbage)?;
        Ok((status, attr))
    }

    pub fn lookup(
        &mut self,
        dir: &[u8],
        name: &[u8],
    ) -> io::Result<(u32, Option<(Fh, Option<FAttr>)>)> {
        let mut args = Enc::new();
        args.opaque(dir).opaque(name);
        let reply = self.nfs(3, &args)?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        if status != 0 {
            return Ok((status, None));
        }
        let fh = dec.opaque(64).map_err(garbage)?.to_vec();
        let attr = post_op(&mut dec).map_err(garbage)?;
        Ok((status, Some((fh, attr))))
    }

    pub fn access(&mut self, fh: &[u8], want: u32) -> io::Result<(u32, u32)> {
        let mut args = Enc::new();
        args.opaque(fh).u32(want);
        let reply = self.nfs(4, &args)?;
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

    pub fn readlink(&mut self, fh: &[u8]) -> io::Result<(u32, Vec<u8>)> {
        let mut args = Enc::new();
        args.opaque(fh);
        let reply = self.nfs(5, &args)?;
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

    pub fn read(&mut self, fh: &[u8], offset: u64, count: u32) -> io::Result<(u32, Vec<u8>, bool)> {
        let mut args = Enc::new();
        args.opaque(fh).u64(offset).u32(count);
        let reply = self.nfs(6, &args)?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        post_op(&mut dec).map_err(garbage)?;
        if status != 0 {
            return Ok((status, Vec::new(), false));
        }
        dec.u32().map_err(garbage)?;
        let eof = dec.bool().map_err(garbage)?;
        let data = dec.opaque(1 << 21).map_err(garbage)?.to_vec();
        Ok((status, data, eof))
    }

    /// WRITE: status, count, how it was committed, verifier.
    pub fn write(
        &mut self,
        fh: &[u8],
        offset: u64,
        data: &[u8],
        stable: u32,
    ) -> io::Result<(u32, u32, u32, u64)> {
        let mut args = Enc::with_capacity(data.len() + 64);
        args.opaque(fh)
            .u64(offset)
            .u32(data.len() as u32)
            .u32(stable)
            .opaque(data);
        let reply = self.nfs(7, &args)?;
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
            return Ok((status, None, None));
        }
        let fh = post_fh(&mut dec).map_err(garbage)?;
        let attr = post_op(&mut dec).map_err(garbage)?;
        Ok((status, fh, attr))
    }

    pub fn create(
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
        let reply = self.nfs(8, &args)?;
        Self::made(&reply)
    }

    pub fn mkdir(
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
        let reply = self.nfs(9, &args)?;
        Self::made(&reply)
    }

    pub fn symlink(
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
        let reply = self.nfs(10, &args)?;
        Self::made(&reply)
    }

    fn status_of(reply: &[u8]) -> io::Result<u32> {
        Dec::new(reply).u32().map_err(garbage)
    }

    pub fn remove(&mut self, dir: &[u8], name: &[u8]) -> io::Result<u32> {
        let mut args = Enc::new();
        args.opaque(dir).opaque(name);
        Self::status_of(&self.nfs(12, &args)?)
    }

    pub fn rmdir(&mut self, dir: &[u8], name: &[u8]) -> io::Result<u32> {
        let mut args = Enc::new();
        args.opaque(dir).opaque(name);
        Self::status_of(&self.nfs(13, &args)?)
    }

    pub fn rename(
        &mut self,
        from: &[u8],
        name: &[u8],
        to: &[u8],
        new_name: &[u8],
    ) -> io::Result<u32> {
        let mut args = Enc::new();
        args.opaque(from).opaque(name).opaque(to).opaque(new_name);
        Self::status_of(&self.nfs(14, &args)?)
    }

    pub fn readdir(&mut self, dir: &[u8], cookie: u64, verf: u64, count: u32) -> io::Result<Page> {
        let mut args = Enc::new();
        args.opaque(dir).u64(cookie).u64(verf).u32(count);
        let reply = self.nfs(16, &args)?;
        Self::page(&reply, false)
    }

    pub fn readdirplus(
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
        let reply = self.nfs(17, &args)?;
        Self::page(&reply, true)
    }

    fn page(reply: &[u8], plus: bool) -> io::Result<Page> {
        let mut dec = Dec::new(reply);
        let status = dec.u32().map_err(garbage)?;
        post_op(&mut dec).map_err(garbage)?;
        if status != 0 {
            return Ok(Page {
                status,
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
        Ok(Page {
            status,
            entries,
            verf,
            eof,
        })
    }

    /// The whole listing of `dir`, page after page of `size` bytes, as a client goes through
    /// it; an error if a page fails, or if it never ends (a cookie given twice, or more pages
    /// than entries could fill).
    pub fn list(&mut self, dir: &[u8], plus: bool, size: u32) -> io::Result<Vec<Ent>> {
        let (mut cookie, mut verf) = (0, 0);
        let mut all: Vec<Ent> = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..100_000 {
            let page = if plus {
                self.readdirplus(dir, cookie, verf, size, size)?
            } else {
                self.readdir(dir, cookie, verf, size)?
            };
            if page.status != 0 {
                return Err(io::Error::other(format!("status {}", page.status)));
            }
            verf = page.verf;
            if page.entries.is_empty() && !page.eof {
                return Err(io::Error::other("an empty page before the end"));
            }
            for entry in page.entries {
                if !seen.insert(entry.cookie) {
                    return Err(io::Error::other(format!(
                        "the cookie {} given twice: the listing loops",
                        entry.cookie
                    )));
                }
                cookie = entry.cookie;
                all.push(entry);
            }
            if page.eof {
                return Ok(all);
            }
        }
        Err(io::Error::other("the listing never ends"))
    }

    pub fn commit(&mut self, fh: &[u8]) -> io::Result<(u32, u64)> {
        let mut args = Enc::new();
        args.opaque(fh).u64(0).u32(0);
        let reply = self.nfs(21, &args)?;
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

    /// FSINFO: rtmax, rtpref, wtmax, dtpref.
    pub fn fsinfo(&mut self, fh: &[u8]) -> io::Result<(u32, [u32; 4])> {
        let mut args = Enc::new();
        args.opaque(fh);
        let reply = self.nfs(19, &args)?;
        let mut dec = Dec::new(&reply);
        let status = dec.u32().map_err(garbage)?;
        post_op(&mut dec).map_err(garbage)?;
        if status != 0 {
            return Ok((status, [0; 4]));
        }
        let v: Vec<u32> = (0..7)
            .map(|_| dec.u32())
            .collect::<Result<_, _>>()
            .map_err(garbage)?;
        Ok((status, [v[0], v[1], v[3], v[6]]))
    }

    /// Walks `path` from `top`, `/` between names.
    pub fn walk(&mut self, top: &[u8], path: &str) -> io::Result<(u32, Option<Fh>)> {
        let mut fh = top.to_vec();
        for name in path.split('/').filter(|name| !name.is_empty()) {
            match self.lookup(&fh, name.as_bytes())? {
                (0, Some((next, _))) => fh = next,
                (status, _) => return Ok((status, None)),
            }
        }
        Ok((0, Some(fh)))
    }
}
