//! ONC RPC (RFC 5531) over TCP: record marking, the header of a call, the credentials of
//! `AUTH_UNIX`, and the headers of replies.

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::xdr::{Dec, Enc, Garbage};

/// The largest record taken: a WRITE of 1 MiB and its header.
pub const MAX_RECORD: usize = (1 << 20) + 4096;

/// Reads one record: its fragments, joined. `None` at the end of the stream.
pub async fn read_record<R: AsyncRead + Unpin>(reader: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let mut record = Vec::new();
    loop {
        let mut mark = [0; 4];
        match reader.read_exact(&mut mark).await {
            Ok(_) => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::UnexpectedEof && record.is_empty() =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
        let mark = u32::from_be_bytes(mark);
        let len = (mark & 0x7fff_ffff) as usize;
        if record.len() + len > MAX_RECORD {
            return Err(std::io::Error::other("a record past the largest taken"));
        }
        let start = record.len();
        record.resize(start + len, 0);
        reader.read_exact(&mut record[start..]).await?;
        if mark & 0x8000_0000 != 0 {
            return Ok(Some(record));
        }
    }
}

/// Who calls, as `AUTH_UNIX` says (nobody for other flavours).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caller {
    pub uid: u32,
    pub gid: u32,
}

impl Caller {
    pub const NOBODY: Self = Self {
        uid: 65534,
        gid: 65534,
    };
}

/// The header of a call.
#[derive(Clone, Copy, Debug)]
pub struct Call {
    pub xid: u32,
    pub prog: u32,
    pub vers: u32,
    pub proc_: u32,
    pub caller: Caller,
    /// Where the arguments start in the record.
    pub args: usize,
}

pub const AUTH_NONE: u32 = 0;
pub const AUTH_UNIX: u32 = 1;

/// The header of the call in `record`. `Err(Some(xid))` for a call that is not version 2.
pub fn parse_call(record: &[u8]) -> Result<Call, Option<u32>> {
    let mut dec = Dec::new(record);
    let xid = dec.u32().map_err(|_| None)?;
    let parse = |dec: &mut Dec<'_>| -> Result<Call, Garbage> {
        if dec.u32()? != 0 {
            return Err(Garbage);
        }
        if dec.u32()? != 2 {
            return Err(Garbage);
        }
        let (prog, vers, proc_) = (dec.u32()?, dec.u32()?, dec.u32()?);
        let flavor = dec.u32()?;
        let body = dec.opaque(400)?;
        let caller = if flavor == AUTH_UNIX {
            let mut cred = Dec::new(body);
            cred.u32()?;
            cred.opaque(255)?;
            Caller {
                uid: cred.u32()?,
                gid: cred.u32()?,
            }
        } else {
            Caller::NOBODY
        };
        dec.u32()?;
        dec.opaque(400)?;
        Ok(Call {
            xid,
            prog,
            vers,
            proc_,
            caller,
            args: dec.pos(),
        })
    };
    parse(&mut dec).map_err(|_| Some(xid))
}

/// The accept states of a reply.
pub const SUCCESS: u32 = 0;
pub const PROG_UNAVAIL: u32 = 1;
pub const PROG_MISMATCH: u32 = 2;
pub const PROC_UNAVAIL: u32 = 3;
pub const GARBAGE_ARGS: u32 = 4;

/// A reply's bytes, the record mark first (set by [`finish`]), up to its accept state.
pub fn accepted(xid: u32, state: u32, capacity: usize) -> Enc {
    let mut enc = Enc::with_capacity(capacity + 28);
    enc.u32(0)
        .u32(xid)
        .u32(1)
        .u32(0)
        .u32(AUTH_NONE)
        .u32(0)
        .u32(state);
    enc
}

/// A reply refusing a call that is not of version 2.
pub fn rpc_mismatch(xid: u32) -> Vec<u8> {
    let mut enc = Enc::new();
    enc.u32(0).u32(xid).u32(1).u32(1).u32(0).u32(2).u32(2);
    finish(enc)
}

/// A reply that says the program's version is not served, with the one that is.
pub fn prog_mismatch(xid: u32, version: u32) -> Vec<u8> {
    let mut enc = accepted(xid, PROG_MISMATCH, 8);
    enc.u32(version).u32(version);
    finish(enc)
}

/// A reply with no result: `PROG_UNAVAIL`, `PROC_UNAVAIL`, `GARBAGE_ARGS`.
pub fn bare(xid: u32, state: u32) -> Vec<u8> {
    finish(accepted(xid, state, 0))
}

/// Sets the record mark: one fragment, the last.
pub fn finish(mut enc: Enc) -> Vec<u8> {
    let len = enc.len() as u32 - 4;
    enc.put_u32_at(0, 0x8000_0000 | len);
    enc.buf
}
