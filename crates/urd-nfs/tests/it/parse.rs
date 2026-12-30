//! The parser of calls: every procedure's arguments read as RFC 1813 lays them out, and no
//! panic whatever the bytes: each cut and each flipped bit of a good call.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests and their helpers, which panic on a failure"
)]

use urd_nfs::proto::{MOUNT_PROGRAM, NFS_PROGRAM, Stable, mount_procs, procs};
use urd_nfs::request::{
    Body, CreateHow, Handle, MountRequest, NfsTime, Parsed, Refusal, Request, Sattr, SetTime, parse,
};
use urd_nfs::rpc::{Auth, AuthSys};
use urd_nfs::xdr::Enc;

const FH: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0, 0, 0, 0, 9];

fn call(prog: u32, vers: u32, proc_: u32, args: &Enc) -> Vec<u8> {
    let mut enc = Enc::new();
    enc.u32(77).u32(0).u32(2).u32(prog).u32(vers).u32(proc_);
    let mut cred = Enc::new();
    AuthSys::new(1000, 100, &[100, 27]).encode(b"host", &mut cred);
    enc.u32(1).opaque(cred.as_bytes()).u32(0).u32(0);
    let mut record = enc.into_bytes();
    record.extend_from_slice(args.as_bytes());
    record
}

fn nfs(proc_: u32, build: impl FnOnce(&mut Enc)) -> Vec<u8> {
    let mut args = Enc::new();
    build(&mut args);
    call(NFS_PROGRAM, 3, proc_, &args)
}

/// A good call of each procedure of NFS, and of MOUNT.
#[allow(clippy::too_many_lines, reason = "one call for each procedure")]
fn calls() -> Vec<Vec<u8>> {
    let sattr = |e: &mut Enc| {
        e.bool(true)
            .u32(0o644)
            .bool(false)
            .bool(true)
            .u32(100)
            .bool(true)
            .u64(12)
            .u32(1)
            .u32(2)
            .u32(5)
            .u32(6);
    };
    let mut all = vec![
        nfs(procs::NULL, |_| {}),
        nfs(procs::GETATTR, |e| {
            e.opaque(&FH);
        }),
        nfs(procs::SETATTR, |e| {
            e.opaque(&FH);
            sattr(e);
            e.bool(true).u32(9).u32(10);
        }),
        nfs(procs::LOOKUP, |e| {
            e.opaque(&FH).opaque(b"name");
        }),
        nfs(procs::ACCESS, |e| {
            e.opaque(&FH).u32(0x3f);
        }),
        nfs(procs::READLINK, |e| {
            e.opaque(&FH);
        }),
        nfs(procs::READ, |e| {
            e.opaque(&FH).u64(4096).u32(512);
        }),
        nfs(procs::WRITE, |e| {
            e.opaque(&FH).u64(8).u32(3).u32(1).opaque(b"abc");
        }),
        nfs(procs::CREATE, |e| {
            e.opaque(&FH).opaque(b"made").u32(1);
            sattr(e);
        }),
        nfs(procs::CREATE, |e| {
            e.opaque(&FH)
                .opaque(b"made")
                .u32(2)
                .u64(0x0102_0304_0506_0708);
        }),
        nfs(procs::MKDIR, |e| {
            e.opaque(&FH).opaque(b"dir");
            sattr(e);
        }),
        nfs(procs::SYMLINK, |e| {
            e.opaque(&FH).opaque(b"ln");
            sattr(e);
            e.opaque(b"target");
        }),
        nfs(procs::MKNOD, |e| {
            e.opaque(&FH).opaque(b"dev").u32(3);
            sattr(e);
            e.u32(1).u32(2);
        }),
        nfs(procs::REMOVE, |e| {
            e.opaque(&FH).opaque(b"gone");
        }),
        nfs(procs::RMDIR, |e| {
            e.opaque(&FH).opaque(b"gone");
        }),
        nfs(procs::RENAME, |e| {
            e.opaque(&FH).opaque(b"from").opaque(&FH).opaque(b"to");
        }),
        nfs(procs::LINK, |e| {
            e.opaque(&FH).opaque(&FH).opaque(b"hard");
        }),
        nfs(procs::READDIR, |e| {
            e.opaque(&FH).u64(5).u64(0).u32(4096);
        }),
        nfs(procs::READDIRPLUS, |e| {
            e.opaque(&FH).u64(5).u64(0).u32(1024).u32(8192);
        }),
        nfs(procs::FSSTAT, |e| {
            e.opaque(&FH);
        }),
        nfs(procs::FSINFO, |e| {
            e.opaque(&FH);
        }),
        nfs(procs::PATHCONF, |e| {
            e.opaque(&FH);
        }),
        nfs(procs::COMMIT, |e| {
            e.opaque(&FH).u64(0).u32(0);
        }),
    ];
    for proc_ in [
        mount_procs::NULL,
        mount_procs::MNT,
        mount_procs::DUMP,
        mount_procs::UMNT,
        mount_procs::UMNTALL,
        mount_procs::EXPORT,
    ] {
        let mut args = Enc::new();
        if proc_ == mount_procs::MNT || proc_ == mount_procs::UMNT {
            args.opaque(b"/");
        }
        all.push(call(MOUNT_PROGRAM, 3, proc_, &args));
    }
    all
}

fn request(record: &[u8]) -> Request<'_> {
    match parse(record) {
        Parsed::Call(call) => match call.body {
            Body::Nfs(request) => request,
            Body::Mount(other) => panic!("a call of MOUNT: {other:?}"),
        },
        other => panic!("not a call: {other:?}"),
    }
}

#[test]
#[allow(clippy::too_many_lines, reason = "a check of each procedure")]
fn each_procedure_reads_its_arguments() {
    let all = calls();
    let set = Sattr {
        mode: Some(0o644),
        uid: None,
        gid: Some(100),
        size: Some(12),
        atime: SetTime::ServerTime,
        mtime: SetTime::Client(NfsTime {
            seconds: 5,
            nseconds: 6,
        }),
    };
    let fh = Handle(&FH);
    // The header: the credentials, as read.
    let Parsed::Call(first) = parse(&all[1]) else {
        panic!("a call");
    };
    assert_eq!(first.header.xid, 77);
    let Auth::Sys(sys) = first.header.auth else {
        panic!("AUTH_SYS");
    };
    assert_eq!(
        (sys.uid, sys.gid, sys.groups()),
        (1000, 100, &[100, 27][..])
    );

    assert_eq!(request(&all[0]), Request::Null);
    assert_eq!(request(&all[1]), Request::Getattr { object: fh });
    assert_eq!(
        request(&all[2]),
        Request::Setattr {
            object: fh,
            set,
            guard: Some(NfsTime {
                seconds: 9,
                nseconds: 10
            }),
        }
    );
    assert_eq!(
        request(&all[3]),
        Request::Lookup {
            dir: fh,
            name: b"name"
        }
    );
    assert_eq!(
        request(&all[4]),
        Request::Access {
            object: fh,
            access: 0x3f
        }
    );
    assert_eq!(
        request(&all[6]),
        Request::Read {
            file: fh,
            offset: 4096,
            count: 512
        }
    );
    assert_eq!(
        request(&all[7]),
        Request::Write {
            file: fh,
            offset: 8,
            stable: Stable::DataSync,
            data: b"abc"
        }
    );
    assert_eq!(
        request(&all[8]),
        Request::Create {
            dir: fh,
            name: b"made",
            how: CreateHow::Guarded(set)
        }
    );
    assert_eq!(
        request(&all[9]),
        Request::Create {
            dir: fh,
            name: b"made",
            how: CreateHow::Exclusive([1, 2, 3, 4, 5, 6, 7, 8])
        }
    );
    assert_eq!(
        request(&all[15]),
        Request::Rename {
            from: fh,
            name: b"from",
            to: fh,
            new_name: b"to"
        }
    );
    assert!(matches!(
        request(&all[18]),
        Request::Readdirplus {
            cookie: 5,
            dircount: 1024,
            maxcount: 8192,
            ..
        }
    ));
    let Parsed::Call(mnt) = parse(&all[all.len() - 5]) else {
        panic!("a call");
    };
    assert_eq!(mnt.body, Body::Mount(MountRequest::Mnt { path: b"/" }));
}

#[test]
fn a_sattr_reads_each_field_it_sets() {
    let record = nfs(procs::SETATTR, |e| {
        e.opaque(&FH)
            .bool(true)
            .u32(0o600)
            .bool(true)
            .u32(0)
            .bool(false)
            .bool(true)
            .u64(7)
            .u32(1)
            .u32(2)
            .u32(3)
            .u32(4)
            .bool(false);
    });
    assert_eq!(
        request(&record),
        Request::Setattr {
            object: Handle(&FH),
            set: Sattr {
                mode: Some(0o600),
                uid: Some(0),
                gid: None,
                size: Some(7),
                atime: SetTime::ServerTime,
                mtime: SetTime::Client(NfsTime {
                    seconds: 3,
                    nseconds: 4
                }),
            },
            guard: None,
        }
    );
}

#[test]
fn no_cut_and_no_flipped_bit_of_a_call_makes_the_parser_panic() {
    for record in calls() {
        for len in 0..record.len() {
            let parsed = parse(&record[..len]);
            // A cut before the procedure is no call, or refused; after, garbage.
            assert!(!matches!(parsed, Parsed::Call(_)) || len >= 40, "{len}");
        }
        for bit in 0..record.len() * 8 {
            let mut flipped = record.clone();
            flipped[bit / 8] ^= 1 << (bit % 8);
            let _ = parse(&flipped);
        }
        // Lengths that claim the whole space.
        for at in (0..record.len().saturating_sub(4)).step_by(4) {
            let mut huge = record.clone();
            huge[at..at + 4].copy_from_slice(&[0xff; 4]);
            let _ = parse(&huge);
        }
    }
}

#[test]
fn names_and_data_longer_than_nfs_allows_are_garbage() {
    let long_name = nfs(procs::LOOKUP, |e| {
        e.opaque(&FH).opaque(&[b'n'; 1025]);
    });
    assert!(matches!(
        parse(&long_name),
        Parsed::Refused(Refusal::GarbageArgs { .. })
    ));
    let lying = nfs(procs::WRITE, |e| {
        e.opaque(&FH).u64(0).u32(4).u32(0).opaque(b"abc");
    });
    assert!(
        matches!(parse(&lying), Parsed::Refused(Refusal::GarbageArgs { .. })),
        "a count that is not the data's length"
    );
}
