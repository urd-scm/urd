//! Calls of ONC RPC to NFS version 3 and MOUNT version 3 from untrusted bytes.
//!
//! `urd_nfs::request::parse` must never panic, whatever the bytes. A record shorter than a
//! call's first two words, or that is no call, is ignored. A call it takes has the record's
//! xid, and everything it hands over lies inside the record: handles of at most 64 bytes,
//! names of at most 1,024, paths of at most 4,096, the data of a write of at most 1 MiB and
//! as long as its count says. A call it refuses answers a reply of one fragment, as long as
//! its mark says, with the record's xid, accepted or denied. Parsing is deterministic.
//!
//! The first byte chooses the input: with bit 0, a good header of a call with credentials
//! of `AUTH_SYS` comes first (so that most inputs reach the arguments), its program MOUNT
//! with bit 1 and NFS without, its procedure the byte that follows; the arguments are the
//! rest. Without bit 0, the record is the rest.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_nfs::proto::{MOUNT_PROGRAM, NFS_PROGRAM};
use urd_nfs::request::{Body, CreateHow, MountRequest, Parsed, Request, parse};
use urd_nfs::rpc::AuthSys;
use urd_nfs::xdr::Enc;

fuzz_target!(|input: &[u8]| {
    let Some((&mode, rest)) = input.split_first() else {
        return;
    };
    if mode & 1 == 0 {
        check(rest);
        return;
    }
    let Some((&proc_, args)) = rest.split_first() else {
        return;
    };
    let prog = if mode & 2 != 0 {
        MOUNT_PROGRAM
    } else {
        NFS_PROGRAM
    };
    let mut enc = Enc::new();
    enc.u32(u32::from(mode))
        .u32(0)
        .u32(2)
        .u32(prog)
        .u32(3)
        .u32(u32::from(proc_) % 24);
    let mut cred = Enc::new();
    AuthSys::new(1000, 1000, &[4, 24]).encode(b"fuzz", &mut cred);
    enc.u32(1).opaque(cred.as_bytes()).u32(0).u32(0);
    let mut record = enc.into_bytes();
    record.extend_from_slice(args);
    check(&record);
});

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    let word = bytes.get(at..at + 4)?;
    Some(u32::from_be_bytes([word[0], word[1], word[2], word[3]]))
}

fn check(bytes: &[u8]) {
    let parsed = parse(bytes);
    assert_eq!(parse(bytes), parsed, "parsing is deterministic");
    let xid = word(bytes, 0);
    match parsed {
        Parsed::Ignored => {
            assert!(
                bytes.len() < 8 || word(bytes, 4) != Some(0),
                "only a record that is no call is ignored"
            );
        }
        Parsed::Refused(refusal) => {
            assert_eq!(Some(refusal.xid()), xid);
            let reply = refusal.reply();
            let mark = word(&reply, 0).unwrap_or_default();
            assert_ne!(mark & 0x8000_0000, 0, "one fragment, the last");
            assert_eq!(usize::try_from(mark & 0x7fff_ffff), Ok(reply.len() - 4));
            assert_eq!(word(&reply, 4), xid, "the call's xid");
            assert_eq!(word(&reply, 8), Some(1), "a reply");
        }
        Parsed::Call(call) => {
            assert_eq!(Some(call.header.xid), xid);
            if let urd_nfs::rpc::Auth::Sys(sys) = call.header.auth {
                assert!(sys.groups().len() <= 16);
            }
            match call.body {
                Body::Nfs(request) => check_nfs(bytes, &request),
                Body::Mount(MountRequest::Mnt { path } | MountRequest::Umnt { path }) => {
                    assert!(path.len() <= 1024);
                    inside(bytes, path);
                }
                Body::Mount(_) => {}
            }
        }
    }
}

fn check_nfs(bytes: &[u8], request: &Request<'_>) {
    let handle = |handle: urd_nfs::request::Handle<'_>| {
        assert!(handle.0.len() <= 64, "a handle of at most 64 bytes");
        inside(bytes, handle.0);
    };
    let name = |name: &[u8]| {
        assert!(name.len() <= 1024, "a name of at most 1,024 bytes");
        inside(bytes, name);
    };
    match *request {
        Request::Null => {}
        Request::Getattr { object }
        | Request::Setattr { object, .. }
        | Request::Access { object, .. }
        | Request::Readlink { object }
        | Request::Pathconf { object } => handle(object),
        Request::Fsstat { root } | Request::Fsinfo { root } => handle(root),
        Request::Read { file, .. } | Request::Commit { file, .. } => handle(file),
        Request::Write { file, data, .. } => {
            handle(file);
            assert!(data.len() <= 1 << 20, "the data of at most 1 MiB");
            let end = inside(bytes, data);
            // The count, four bytes after the offset, before the data's length and the
            // way it is written: as long as the data.
            let count = (end - data.len())
                .checked_sub(12)
                .and_then(|at| word(bytes, at));
            assert_eq!(count.and_then(|c| usize::try_from(c).ok()), Some(data.len()));
        }
        Request::Lookup { dir, name: n }
        | Request::Remove { dir, name: n }
        | Request::Rmdir { dir, name: n }
        | Request::Mkdir { dir, name: n, .. }
        | Request::Mknod { dir, name: n, .. } => {
            handle(dir);
            name(n);
        }
        Request::Create { dir, name: n, how } => {
            handle(dir);
            name(n);
            if let CreateHow::Exclusive(verifier) = how {
                assert_eq!(verifier.len(), 8);
            }
        }
        Request::Symlink {
            dir,
            name: n,
            target,
            ..
        } => {
            handle(dir);
            name(n);
            assert!(target.len() <= 4096, "a path of at most 4,096 bytes");
            inside(bytes, target);
        }
        Request::Rename {
            from,
            name: n,
            to,
            new_name,
        } => {
            handle(from);
            handle(to);
            name(n);
            name(new_name);
        }
        Request::Link { file, dir, name: n } => {
            handle(file);
            handle(dir);
            name(n);
        }
        Request::Readdir { dir, .. } | Request::Readdirplus { dir, .. } => handle(dir),
    }
}

/// Checks that `part` lies inside `bytes`, and returns where it ends there.
fn inside(bytes: &[u8], part: &[u8]) -> usize {
    let start = (part.as_ptr() as usize).wrapping_sub(bytes.as_ptr() as usize);
    assert!(
        start <= bytes.len() && part.len() <= bytes.len() - start,
        "a slice outside the record"
    );
    start + part.len()
}
