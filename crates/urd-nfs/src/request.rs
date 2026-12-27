//! Calls parsed from the bytes of a record: the header, then the arguments of each
//! procedure of NFS version 3 and of MOUNT version 3, borrowed from the record and checked.
//!
//! [`parse`] never panics, whatever the bytes. A record that is no call is ignored; one this
//! server refuses before its procedure runs (another version of ONC RPC, credentials that
//! don't read, a program, version or procedure not served, arguments that don't read) is a
//! [`Refusal`], whose reply says why. Bytes after the arguments are ignored. Who may call
//! is not decided here: the credentials are handed over as read.

use crate::proto::{
    MAX_HANDLE, MAX_IO, MAX_NAME, MAX_PATH, MOUNT_PROGRAM, MOUNT_VERSION, NFS_PROGRAM, NFS_VERSION,
    Stable, mount_procs, procs,
};
use crate::rpc::{self, AcceptStat, AuthStat, BadHeader, CallHeader};
use crate::xdr::{Dec, Garbage};

/// A file handle as the call gives it: at most [`MAX_HANDLE`] bytes, of this server or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handle<'a>(pub &'a [u8]);

/// A time of NFS: seconds and nanoseconds since the Unix epoch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct NfsTime {
    /// The seconds.
    pub seconds: u32,
    /// The nanoseconds: below 10⁹ in a well-formed time.
    pub nseconds: u32,
}

/// How SETATTR, CREATE or MKDIR sets a time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SetTime {
    /// Leaves it.
    #[default]
    Keep,
    /// The server's time of the call.
    ServerTime,
    /// This time.
    Client(NfsTime),
}

/// What SETATTR, CREATE, MKDIR or SYMLINK sets: each field that is `Some`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sattr {
    /// The mode's bits.
    pub mode: Option<u32>,
    /// The owner.
    pub uid: Option<u32>,
    /// The group.
    pub gid: Option<u32>,
    /// The size.
    pub size: Option<u64>,
    /// The time of access.
    pub atime: SetTime,
    /// The time of the content.
    pub mtime: SetTime,
}

/// How CREATE makes a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateHow {
    /// Makes it, or opens the file there, with these attributes.
    Unchecked(Sattr),
    /// Makes it, failing if the name is taken.
    Guarded(Sattr),
    /// Makes it once: a call sent again with the same verifier finds the file it made.
    Exclusive([u8; 8]),
}

/// A call of NFS version 3, with its arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(
    missing_docs,
    reason = "the fields are those of RFC 1813, named as there"
)]
pub enum Request<'a> {
    Null,
    Getattr {
        object: Handle<'a>,
    },
    Setattr {
        object: Handle<'a>,
        set: Sattr,
        /// The time of the inode's last change the call expects, if it checks.
        guard: Option<NfsTime>,
    },
    Lookup {
        dir: Handle<'a>,
        name: &'a [u8],
    },
    Access {
        object: Handle<'a>,
        access: u32,
    },
    Readlink {
        object: Handle<'a>,
    },
    Read {
        file: Handle<'a>,
        offset: u64,
        count: u32,
    },
    Write {
        file: Handle<'a>,
        offset: u64,
        stable: Stable,
        data: &'a [u8],
    },
    Create {
        dir: Handle<'a>,
        name: &'a [u8],
        how: CreateHow,
    },
    Mkdir {
        dir: Handle<'a>,
        name: &'a [u8],
        set: Sattr,
    },
    Symlink {
        dir: Handle<'a>,
        name: &'a [u8],
        set: Sattr,
        target: &'a [u8],
    },
    Mknod {
        dir: Handle<'a>,
        name: &'a [u8],
    },
    Remove {
        dir: Handle<'a>,
        name: &'a [u8],
    },
    Rmdir {
        dir: Handle<'a>,
        name: &'a [u8],
    },
    Rename {
        from: Handle<'a>,
        name: &'a [u8],
        to: Handle<'a>,
        new_name: &'a [u8],
    },
    Link {
        file: Handle<'a>,
        dir: Handle<'a>,
        name: &'a [u8],
    },
    Readdir {
        dir: Handle<'a>,
        cookie: u64,
        verifier: u64,
        count: u32,
    },
    Readdirplus {
        dir: Handle<'a>,
        cookie: u64,
        verifier: u64,
        dircount: u32,
        maxcount: u32,
    },
    Fsstat {
        root: Handle<'a>,
    },
    Fsinfo {
        root: Handle<'a>,
    },
    Pathconf {
        object: Handle<'a>,
    },
    Commit {
        file: Handle<'a>,
        offset: u64,
        count: u32,
    },
}

impl Request<'_> {
    /// Whether it changes names or attributes: its answer must outlive a crash of the
    /// server.
    pub fn changes_metadata(&self) -> bool {
        matches!(
            self,
            Self::Setattr { .. }
                | Self::Create { .. }
                | Self::Mkdir { .. }
                | Self::Symlink { .. }
                | Self::Remove { .. }
                | Self::Rmdir { .. }
                | Self::Rename { .. }
        )
    }
}

/// A call of MOUNT version 3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountRequest<'a> {
    /// A ping.
    Null,
    /// The handle of the top of the export at `path`.
    Mnt {
        /// The path of the export.
        path: &'a [u8],
    },
    /// The mounts known.
    Dump,
    /// Forgets the mount of `path`.
    Umnt {
        /// The path of the export.
        path: &'a [u8],
    },
    /// Forgets every mount of the caller.
    Umntall,
    /// The exports.
    Export,
}

/// What a call asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body<'a> {
    /// A procedure of NFS.
    Nfs(Request<'a>),
    /// A procedure of MOUNT.
    Mount(MountRequest<'a>),
}

/// A call: its header and what it asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Call<'a> {
    /// The header.
    pub header: CallHeader,
    /// The procedure and its arguments.
    pub body: Body<'a>,
}

/// Why a call is refused before its procedure runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Another version of ONC RPC.
    RpcMismatch {
        /// The call's id.
        xid: u32,
    },
    /// Credentials or a verifier that don't read.
    BadCredentials {
        /// The call's id.
        xid: u32,
    },
    /// A program not served.
    ProgUnavail {
        /// The call's id.
        xid: u32,
    },
    /// A version of NFS or MOUNT not served.
    ProgMismatch {
        /// The call's id.
        xid: u32,
        /// The version served.
        version: u32,
    },
    /// A procedure the program doesn't have.
    ProcUnavail {
        /// The call's id.
        xid: u32,
    },
    /// Arguments that don't read.
    GarbageArgs {
        /// The call's id.
        xid: u32,
    },
}

impl Refusal {
    /// The id of the call refused.
    pub fn xid(&self) -> u32 {
        match *self {
            Self::RpcMismatch { xid }
            | Self::BadCredentials { xid }
            | Self::ProgUnavail { xid }
            | Self::ProgMismatch { xid, .. }
            | Self::ProcUnavail { xid }
            | Self::GarbageArgs { xid } => xid,
        }
    }

    /// The reply that refuses it, record mark included.
    pub fn reply(&self) -> Vec<u8> {
        match *self {
            Self::RpcMismatch { xid } => rpc::rpc_mismatch(xid),
            Self::BadCredentials { xid } => rpc::auth_error(xid, AuthStat::BadCred),
            Self::ProgUnavail { xid } => rpc::bare(xid, AcceptStat::ProgUnavail),
            Self::ProgMismatch { xid, version } => rpc::prog_mismatch(xid, version),
            Self::ProcUnavail { xid } => rpc::bare(xid, AcceptStat::ProcUnavail),
            Self::GarbageArgs { xid } => rpc::bare(xid, AcceptStat::GarbageArgs),
        }
    }
}

/// What a record holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(
    clippy::large_enum_variant,
    reason = "made once for each record, on the stack, and taken apart at once"
)]
pub enum Parsed<'a> {
    /// A call to answer.
    Call(Call<'a>),
    /// A call refused: its reply says why.
    Refused(Refusal),
    /// Nothing to answer: a reply, or too short to hold an id.
    Ignored,
}

/// Parses the call in `record`.
pub fn parse(record: &[u8]) -> Parsed<'_> {
    let header = match rpc::parse_header(record) {
        Ok(header) => header,
        Err(BadHeader::NoXid | BadHeader::NotACall) => return Parsed::Ignored,
        Err(BadHeader::RpcMismatch(xid)) => return Parsed::Refused(Refusal::RpcMismatch { xid }),
        Err(BadHeader::BadCredentials(xid)) => {
            return Parsed::Refused(Refusal::BadCredentials { xid });
        }
    };
    let xid = header.xid;
    let args = record.get(header.args..).unwrap_or_default();
    let body = match (header.prog, header.vers) {
        (NFS_PROGRAM, NFS_VERSION) => nfs(header.proc_, args).map(|body| body.map(Body::Nfs)),
        (MOUNT_PROGRAM, MOUNT_VERSION) => {
            mount(header.proc_, args).map(|body| body.map(Body::Mount))
        }
        (NFS_PROGRAM, _) => {
            return Parsed::Refused(Refusal::ProgMismatch {
                xid,
                version: NFS_VERSION,
            });
        }
        (MOUNT_PROGRAM, _) => {
            return Parsed::Refused(Refusal::ProgMismatch {
                xid,
                version: MOUNT_VERSION,
            });
        }
        _ => return Parsed::Refused(Refusal::ProgUnavail { xid }),
    };
    match body {
        Ok(Some(body)) => Parsed::Call(Call { header, body }),
        Ok(None) => Parsed::Refused(Refusal::ProcUnavail { xid }),
        Err(Garbage) => Parsed::Refused(Refusal::GarbageArgs { xid }),
    }
}

fn handle<'a>(dec: &mut Dec<'a>) -> Result<Handle<'a>, Garbage> {
    dec.opaque(MAX_HANDLE).map(Handle)
}

fn name<'a>(dec: &mut Dec<'a>) -> Result<&'a [u8], Garbage> {
    dec.opaque(MAX_NAME)
}

fn time(dec: &mut Dec<'_>) -> Result<NfsTime, Garbage> {
    Ok(NfsTime {
        seconds: dec.u32()?,
        nseconds: dec.u32()?,
    })
}

fn set_time(dec: &mut Dec<'_>) -> Result<SetTime, Garbage> {
    match dec.u32()? {
        0 => Ok(SetTime::Keep),
        1 => Ok(SetTime::ServerTime),
        2 => time(dec).map(SetTime::Client),
        _ => Err(Garbage),
    }
}

fn optional<'a, T>(
    dec: &mut Dec<'a>,
    value: impl FnOnce(&mut Dec<'a>) -> Result<T, Garbage>,
) -> Result<Option<T>, Garbage> {
    if dec.bool()? {
        value(dec).map(Some)
    } else {
        Ok(None)
    }
}

fn sattr(dec: &mut Dec<'_>) -> Result<Sattr, Garbage> {
    Ok(Sattr {
        mode: optional(dec, Dec::u32)?,
        uid: optional(dec, Dec::u32)?,
        gid: optional(dec, Dec::u32)?,
        size: optional(dec, Dec::u64)?,
        atime: set_time(dec)?,
        mtime: set_time(dec)?,
    })
}

/// The arguments of the procedure `proc_` of NFS; `None` for a procedure it doesn't have.
#[allow(
    clippy::too_many_lines,
    reason = "one arm for each procedure, as RFC 1813 lists them"
)]
fn nfs(proc_: u32, args: &[u8]) -> Result<Option<Request<'_>>, Garbage> {
    let mut dec = Dec::new(args);
    let dec = &mut dec;
    Ok(Some(match proc_ {
        procs::NULL => Request::Null,
        procs::GETATTR => Request::Getattr {
            object: handle(dec)?,
        },
        procs::SETATTR => Request::Setattr {
            object: handle(dec)?,
            set: sattr(dec)?,
            guard: optional(dec, time)?,
        },
        procs::LOOKUP => Request::Lookup {
            dir: handle(dec)?,
            name: name(dec)?,
        },
        procs::ACCESS => Request::Access {
            object: handle(dec)?,
            access: dec.u32()?,
        },
        procs::READLINK => Request::Readlink {
            object: handle(dec)?,
        },
        procs::READ => Request::Read {
            file: handle(dec)?,
            offset: dec.u64()?,
            count: dec.u32()?,
        },
        procs::WRITE => {
            let file = handle(dec)?;
            let offset = dec.u64()?;
            let count = dec.u32()?;
            let stable = Stable::of(dec.u32()?).ok_or(Garbage)?;
            let data = dec.opaque(MAX_IO as usize)?;
            // The count is the data's length, as the kernel's server checks too.
            if usize::try_from(count).ok() != Some(data.len()) {
                return Err(Garbage);
            }
            Request::Write {
                file,
                offset,
                stable,
                data,
            }
        }
        procs::CREATE => {
            let dir = handle(dec)?;
            let name = name(dec)?;
            let how = match dec.u32()? {
                0 => CreateHow::Unchecked(sattr(dec)?),
                1 => CreateHow::Guarded(sattr(dec)?),
                2 => {
                    let verifier = dec.fixed(8)?;
                    CreateHow::Exclusive(verifier.try_into().map_err(|_| Garbage)?)
                }
                _ => return Err(Garbage),
            };
            Request::Create { dir, name, how }
        }
        procs::MKDIR => Request::Mkdir {
            dir: handle(dec)?,
            name: name(dec)?,
            set: sattr(dec)?,
        },
        procs::SYMLINK => Request::Symlink {
            dir: handle(dec)?,
            name: name(dec)?,
            set: sattr(dec)?,
            target: dec.opaque(MAX_PATH)?,
        },
        procs::MKNOD => Request::Mknod {
            dir: handle(dec)?,
            name: name(dec)?,
        },
        procs::REMOVE => Request::Remove {
            dir: handle(dec)?,
            name: name(dec)?,
        },
        procs::RMDIR => Request::Rmdir {
            dir: handle(dec)?,
            name: name(dec)?,
        },
        procs::RENAME => Request::Rename {
            from: handle(dec)?,
            name: name(dec)?,
            to: handle(dec)?,
            new_name: name(dec)?,
        },
        procs::LINK => Request::Link {
            file: handle(dec)?,
            dir: handle(dec)?,
            name: name(dec)?,
        },
        procs::READDIR => Request::Readdir {
            dir: handle(dec)?,
            cookie: dec.u64()?,
            verifier: dec.u64()?,
            count: dec.u32()?,
        },
        procs::READDIRPLUS => Request::Readdirplus {
            dir: handle(dec)?,
            cookie: dec.u64()?,
            verifier: dec.u64()?,
            dircount: dec.u32()?,
            maxcount: dec.u32()?,
        },
        procs::FSSTAT => Request::Fsstat { root: handle(dec)? },
        procs::FSINFO => Request::Fsinfo { root: handle(dec)? },
        procs::PATHCONF => Request::Pathconf {
            object: handle(dec)?,
        },
        procs::COMMIT => Request::Commit {
            file: handle(dec)?,
            offset: dec.u64()?,
            count: dec.u32()?,
        },
        _ => return Ok(None),
    }))
}

/// The arguments of the procedure `proc_` of MOUNT; `None` for a procedure it doesn't
/// have.
fn mount(proc_: u32, args: &[u8]) -> Result<Option<MountRequest<'_>>, Garbage> {
    let mut dec = Dec::new(args);
    Ok(Some(match proc_ {
        mount_procs::NULL => MountRequest::Null,
        mount_procs::MNT => MountRequest::Mnt {
            path: dec.opaque(MAX_PATH)?,
        },
        mount_procs::DUMP => MountRequest::Dump,
        mount_procs::UMNT => MountRequest::Umnt {
            path: dec.opaque(MAX_PATH)?,
        },
        mount_procs::UMNTALL => MountRequest::Umntall,
        mount_procs::EXPORT => MountRequest::Export,
        _ => return Ok(None),
    }))
}
