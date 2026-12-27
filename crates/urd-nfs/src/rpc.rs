//! ONC RPC version 2 (RFC 5531) over TCP: the records of a stream, the header of a call
//! and its credentials, and the headers of replies.
//!
//! On TCP, each message is a record of fragments, each after a word whose high bit marks
//! the last and whose other bits count its bytes ([`read_record`]). A reply here is always
//! one fragment ([`finish`]).

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::xdr::{Dec, Enc, Garbage};

/// The version of ONC RPC.
pub const RPC_VERSION: u32 = 2;

/// The largest record taken: a WRITE of [`MAX_IO`](crate::proto::MAX_IO) bytes and its
/// headers. A connection that sends a larger one is closed.
pub const MAX_RECORD: usize = crate::proto::MAX_IO as usize + 4096;

/// The flavour of credentials that carries none.
pub const AUTH_NONE: u32 = 0;
/// The flavour of credentials that names a user and its groups (`AUTH_SYS`, once
/// `AUTH_UNIX`).
pub const AUTH_SYS: u32 = 1;

/// The most bytes of the body of credentials or of a verifier.
const MAX_AUTH: usize = 400;
/// The most bytes of the name of the caller's machine in `AUTH_SYS`.
const MAX_MACHINE: usize = 255;
/// The most groups `AUTH_SYS` carries besides the caller's own.
pub const MAX_GROUPS: usize = 16;

/// Reads one record from `reader` into `record`, its fragments joined: `false` at the end
/// of the stream, before a record began.
///
/// # Errors
///
/// A record larger than [`MAX_RECORD`], a stream that ends inside one, or the stream's
/// failure.
pub async fn read_record<R: AsyncRead + Unpin>(
    reader: &mut R,
    record: &mut Vec<u8>,
) -> io::Result<bool> {
    record.clear();
    loop {
        let mut mark = [0; 4];
        match reader.read_exact(&mut mark).await {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof && record.is_empty() => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
        let mark = u32::from_be_bytes(mark);
        let len = usize::try_from(mark & 0x7fff_ffff).map_err(io::Error::other)?;
        let start = record.len();
        let end = start
            .checked_add(len)
            .filter(|end| *end <= MAX_RECORD)
            .ok_or_else(|| io::Error::other("a record larger than the largest taken"))?;
        record.resize(end, 0);
        reader.read_exact(&mut record[start..]).await?;
        if mark & 0x8000_0000 != 0 {
            return Ok(true);
        }
    }
}

/// Who calls, as its credentials say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Auth {
    /// No credentials (`AUTH_NONE`).
    None,
    /// A user and its groups (`AUTH_SYS`).
    Sys(AuthSys),
    /// Credentials of another flavour, not read.
    Other(u32),
}

/// The credentials of `AUTH_SYS`: a user, its group, and the groups it is in besides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthSys {
    /// The user.
    pub uid: u32,
    /// Its group.
    pub gid: u32,
    groups: [u32; MAX_GROUPS],
    count: usize,
}

impl AuthSys {
    /// The credentials of `uid` and `gid`, in the groups `groups` besides (at most
    /// [`MAX_GROUPS`]: those past it are left out).
    pub fn new(uid: u32, gid: u32, groups: &[u32]) -> Self {
        let mut kept = [0; MAX_GROUPS];
        let count = groups.len().min(MAX_GROUPS);
        kept[..count].copy_from_slice(&groups[..count]);
        Self {
            uid,
            gid,
            groups: kept,
            count,
        }
    }

    /// The groups it is in besides its own.
    pub fn groups(&self) -> &[u32] {
        &self.groups[..self.count]
    }

    /// Writes them as the body of credentials, with the machine `machine`.
    pub fn encode(&self, machine: &[u8], enc: &mut Enc) {
        enc.u32(0).opaque(machine).u32(self.uid).u32(self.gid);
        enc.u32(u32::try_from(self.count).unwrap_or(0));
        for group in self.groups() {
            enc.u32(*group);
        }
    }

    fn decode(body: &[u8]) -> Result<Self, Garbage> {
        let mut dec = Dec::new(body);
        let _stamp = dec.u32()?;
        dec.opaque(MAX_MACHINE)?;
        let uid = dec.u32()?;
        let gid = dec.u32()?;
        let count = usize::try_from(dec.u32()?).map_err(|_| Garbage)?;
        if count > MAX_GROUPS {
            return Err(Garbage);
        }
        let mut groups = [0; MAX_GROUPS];
        for group in &mut groups[..count] {
            *group = dec.u32()?;
        }
        Ok(Self {
            uid,
            gid,
            groups,
            count,
        })
    }
}

/// The header of a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallHeader {
    /// The id the reply repeats.
    pub xid: u32,
    /// The program called.
    pub prog: u32,
    /// Its version.
    pub vers: u32,
    /// The procedure.
    pub proc_: u32,
    /// Who calls.
    pub auth: Auth,
    /// Where the arguments start in the record.
    pub args: usize,
}

/// Why a record is no call this server answers with a result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadHeader {
    /// Too short to hold an id: no reply can be made.
    NoXid,
    /// A reply, or no message at all: nothing is answered.
    NotACall,
    /// A call of another version of ONC RPC: refused with the version served.
    RpcMismatch(u32),
    /// Credentials or a verifier that don't read: refused.
    BadCredentials(u32),
}

/// Reads the header of the call in `record`.
///
/// # Errors
///
/// What [`BadHeader`] says.
pub fn parse_header(record: &[u8]) -> Result<CallHeader, BadHeader> {
    let mut dec = Dec::new(record);
    let xid = dec.u32().map_err(|_| BadHeader::NoXid)?;
    if dec.u32() != Ok(0) {
        return Err(BadHeader::NotACall);
    }
    if dec.u32() != Ok(RPC_VERSION) {
        return Err(BadHeader::RpcMismatch(xid));
    }
    let bad = |_| BadHeader::BadCredentials(xid);
    let (prog, vers, proc_) = (
        dec.u32().map_err(bad)?,
        dec.u32().map_err(bad)?,
        dec.u32().map_err(bad)?,
    );
    let flavor = dec.u32().map_err(bad)?;
    let body = dec.opaque(MAX_AUTH).map_err(bad)?;
    let auth = match flavor {
        AUTH_NONE => Auth::None,
        AUTH_SYS => Auth::Sys(AuthSys::decode(body).map_err(bad)?),
        other => Auth::Other(other),
    };
    // The verifier: none is checked.
    dec.u32().map_err(bad)?;
    dec.opaque(MAX_AUTH).map_err(bad)?;
    Ok(CallHeader {
        xid,
        prog,
        vers,
        proc_,
        auth,
        args: dec.pos(),
    })
}

/// How a call that was accepted ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum AcceptStat {
    /// It ran: the result follows.
    Success = 0,
    /// The program is not served.
    ProgUnavail = 1,
    /// The version of the program is not served: the lowest and highest served follow.
    ProgMismatch = 2,
    /// The procedure is not one of the program's.
    ProcUnavail = 3,
    /// The arguments don't read.
    GarbageArgs = 4,
}

/// Why credentials were refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum AuthStat {
    /// Credentials that don't read.
    BadCred = 1,
    /// Credentials that read, but are refused: another user, or none.
    TooWeak = 5,
}

/// A reply's bytes, the record's mark first (set by [`finish`]), up to its accept state;
/// room for `capacity` bytes of result after.
pub fn accepted(xid: u32, stat: AcceptStat, capacity: usize) -> Enc {
    let mut enc = Enc::with_capacity(capacity + 28);
    // Mark, xid, REPLY, MSG_ACCEPTED, verifier AUTH_NONE of no bytes, accept state.
    enc.u32(0)
        .u32(xid)
        .u32(1)
        .u32(0)
        .u32(AUTH_NONE)
        .u32(0)
        .u32(stat as u32);
    enc
}

/// The bytes of a reply's header, record mark included, before its result.
pub const ACCEPTED_HEADER: usize = 28;

/// A reply with no result: a refusal of the program, the procedure or the arguments.
pub fn bare(xid: u32, stat: AcceptStat) -> Vec<u8> {
    finish(accepted(xid, stat, 0))
}

/// A reply that says the program's version is not served, with the one that is.
pub fn prog_mismatch(xid: u32, version: u32) -> Vec<u8> {
    let mut enc = accepted(xid, AcceptStat::ProgMismatch, 8);
    enc.u32(version).u32(version);
    finish(enc)
}

/// A reply refusing a call of another version of ONC RPC.
pub fn rpc_mismatch(xid: u32) -> Vec<u8> {
    let mut enc = Enc::with_capacity(28);
    // Mark, xid, REPLY, MSG_DENIED, RPC_MISMATCH, lowest and highest versions.
    enc.u32(0)
        .u32(xid)
        .u32(1)
        .u32(1)
        .u32(0)
        .u32(RPC_VERSION)
        .u32(RPC_VERSION);
    finish(enc)
}

/// A reply refusing a call's credentials.
pub fn auth_error(xid: u32, stat: AuthStat) -> Vec<u8> {
    let mut enc = Enc::with_capacity(24);
    // Mark, xid, REPLY, MSG_DENIED, AUTH_ERROR, why.
    enc.u32(0).u32(xid).u32(1).u32(1).u32(1).u32(stat as u32);
    finish(enc)
}

/// Sets the record's mark of a reply: one fragment, the last.
pub fn finish(mut enc: Enc) -> Vec<u8> {
    let len = u32::try_from(enc.len().saturating_sub(4)).unwrap_or(u32::MAX);
    enc.put_u32_at(0, 0x8000_0000 | (len & 0x7fff_ffff));
    enc.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(flavor: u32, cred: &[u8]) -> Vec<u8> {
        let mut enc = Enc::new();
        enc.u32(7).u32(0).u32(2).u32(100_003).u32(3).u32(1);
        enc.u32(flavor).opaque(cred).u32(0).u32(0);
        enc.u32(42);
        enc.into_bytes()
    }

    #[test]
    fn a_call_header_gives_who_calls_and_where_the_arguments_start() {
        let mut cred = Enc::new();
        AuthSys::new(1000, 100, &[4, 27]).encode(b"host", &mut cred);
        let record = call(AUTH_SYS, cred.as_bytes());
        let header = parse_header(&record).unwrap();
        assert_eq!(
            (header.xid, header.prog, header.vers, header.proc_),
            (7, 100_003, 3, 1)
        );
        let Auth::Sys(sys) = header.auth else {
            panic!("{:?}", header.auth)
        };
        assert_eq!((sys.uid, sys.gid, sys.groups()), (1000, 100, &[4, 27][..]));
        assert_eq!(&record[header.args..], &42_u32.to_be_bytes());
        assert_eq!(
            parse_header(&call(AUTH_NONE, b"")).unwrap().auth,
            Auth::None
        );
        assert_eq!(parse_header(&call(6, b"x")).unwrap().auth, Auth::Other(6));
    }

    #[test]
    fn a_header_that_does_not_read_is_refused_as_it_can_be() {
        assert_eq!(parse_header(b"\0\0"), Err(BadHeader::NoXid));
        assert_eq!(
            parse_header(b"\0\0\0\x07\0\0\0\x01"),
            Err(BadHeader::NotACall)
        );
        assert_eq!(
            parse_header(b"\0\0\0\x07\0\0\0\0\0\0\0\x03"),
            Err(BadHeader::RpcMismatch(7))
        );
        assert_eq!(
            parse_header(&call(AUTH_SYS, b"\0\0")),
            Err(BadHeader::BadCredentials(7))
        );
    }

    #[test]
    fn a_record_of_fragments_is_read_whole() {
        let mut stream: &[u8] = b"\0\0\0\x02ab\x80\0\0\x01c\x80\0\0\0";
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut record = Vec::new();
            assert!(read_record(&mut stream, &mut record).await.unwrap());
            assert_eq!(record, b"abc");
            assert!(read_record(&mut stream, &mut record).await.unwrap());
            assert_eq!(record, b"");
            assert!(!read_record(&mut stream, &mut record).await.unwrap());
            let mut big: &[u8] = b"\x7f\xff\xff\xff";
            assert!(read_record(&mut big, &mut record).await.is_err());
        });
    }

    #[test]
    fn a_reply_is_one_fragment_marked_with_its_length() {
        let reply = bare(9, AcceptStat::ProcUnavail);
        assert_eq!(reply.len(), ACCEPTED_HEADER);
        assert_eq!(&reply[..4], &(0x8000_0000_u32 | 0x18).to_be_bytes());
        assert_eq!(&reply[4..8], &9_u32.to_be_bytes());
    }
}
