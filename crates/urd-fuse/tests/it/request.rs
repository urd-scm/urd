//! Each request parsed from the bytes the kernel writes, laid out by hand from
//! `<linux/fuse.h>`; and malformed requests refused, never a panic.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "tests and their helpers, which may panic on a failure"
)]

use crate::kernel;

use std::ffi::OsStr;

use kernel::{Args, REQUEST_UNIQUE, request, request_with_extensions};
use urd_fuse::abi::{fattr, flags, init_flags, opcode};
use urd_fuse::init::Negotiated;
use urd_fuse::request::{
    CopyFileRange, Create, Extensions, Fallocate, Flush, Fsync, Lseek, Mkdir, Mknod, Open,
    Operation, ParseError, Read, Release, Rename, SetAttr, Setxattr, TimeOrNow, Timestamp, Write,
    parse,
};

/// A connection at 7.46 that agreed on the extended SETXATTR.
fn negotiated() -> Negotiated {
    Negotiated {
        major: 7,
        minor: 46,
        flags: init_flags::SETXATTR_EXT,
        ..Negotiated::default()
    }
}

/// The operation of the request `opcode` on node `nodeid` with `args`, checking the
/// header on the way.
fn op(opcode: u32, nodeid: u64, args: &Args) -> Operation<'static> {
    let bytes: &'static [u8] = request(opcode, nodeid, args).leak();
    let parsed = parse(bytes, &negotiated()).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(parsed.header.opcode, opcode);
    assert_eq!(parsed.header.unique, REQUEST_UNIQUE);
    assert_eq!(parsed.header.nodeid, nodeid);
    assert_eq!(
        (parsed.header.uid, parsed.header.gid, parsed.header.pid),
        (1000, 100, 4242)
    );
    assert_eq!(parsed.extensions, Extensions::default());
    parsed.op
}

fn name(s: &str) -> &OsStr {
    OsStr::new(s)
}

fn malformed(bytes: &[u8]) -> ParseError {
    match parse(bytes, &negotiated()) {
        Ok(r) => panic!("{bytes:?} parsed as {r:?}"),
        Err(e) => e,
    }
}

#[test]
fn a_lookup_names_its_child() {
    assert_eq!(
        op(opcode::LOOKUP, 1, Args::new().name("child")),
        Operation::Lookup {
            name: name("child")
        }
    );
}

#[test]
fn forgets_name_their_nodes_and_counts() {
    assert_eq!(
        op(opcode::FORGET, 9, Args::new().u64(3)),
        Operation::Forget { nlookup: 3 }
    );
    let Operation::BatchForget(nodes) = op(
        opcode::BATCH_FORGET,
        0,
        Args::new().u32(2).u32(0).u64(5).u64(1).u64(6).u64(7),
    ) else {
        panic!("not a batch forget")
    };
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes.collect::<Vec<_>>(), [(5, 1), (6, 7)]);
}

#[test]
fn a_getattr_names_its_handle_only_when_the_kernel_says_so() {
    assert_eq!(
        op(opcode::GETATTR, 2, Args::new().u32(0).u32(0).u64(77)),
        Operation::Getattr { fh: None }
    );
    assert_eq!(
        op(
            opcode::GETATTR,
            2,
            Args::new().u32(flags::GETATTR_FH).u32(0).u64(77)
        ),
        Operation::Getattr { fh: Some(77) }
    );
}

/// The bytes of a `fuse_setattr_in`.
fn setattr_in(valid: u32) -> Args {
    let mut a = Args::new();
    a.u32(valid).u32(0); // valid, padding
    a.u64(11).u64(4096).u64(99); // fh, size, lock_owner
    a.u64(1_000).u64(2_000).u64(3_000); // atime, mtime, ctime
    a.u32(1).u32(2).u32(3); // atimensec, mtimensec, ctimensec
    a.u32(0o100_644).u32(0); // mode, unused4
    a.u32(501).u32(20).u32(0); // uid, gid, unused5
    a
}

#[test]
fn a_setattr_sets_only_its_valid_fields() {
    assert_eq!(
        op(opcode::SETATTR, 3, &setattr_in(0)),
        Operation::Setattr(SetAttr::default())
    );
    let all = fattr::MODE
        | fattr::UID
        | fattr::GID
        | fattr::SIZE
        | fattr::ATIME
        | fattr::MTIME
        | fattr::FH
        | fattr::LOCKOWNER
        | fattr::CTIME
        | fattr::KILL_SUIDGID;
    assert_eq!(
        op(opcode::SETATTR, 3, &setattr_in(all)),
        Operation::Setattr(SetAttr {
            mode: Some(0o100_644),
            uid: Some(501),
            gid: Some(20),
            size: Some(4096),
            atime: Some(TimeOrNow::Time(Timestamp {
                secs: 1_000,
                nanos: 1
            })),
            mtime: Some(TimeOrNow::Time(Timestamp {
                secs: 2_000,
                nanos: 2
            })),
            ctime: Some(Timestamp {
                secs: 3_000,
                nanos: 3
            }),
            fh: Some(11),
            lock_owner: Some(99),
            kill_suidgid: true,
        })
    );
    // The time of the call wins over a given time, as the kernel never sends both.
    let now = fattr::ATIME_NOW | fattr::MTIME_NOW | fattr::ATIME;
    assert_eq!(
        op(opcode::SETATTR, 3, &setattr_in(now)),
        Operation::Setattr(SetAttr {
            atime: Some(TimeOrNow::Now),
            mtime: Some(TimeOrNow::Now),
            ..SetAttr::default()
        })
    );
}

#[test]
fn a_time_before_the_epoch_is_negative() {
    let mut a = Args::new();
    a.u32(fattr::MTIME).u32(0).u64(0).u64(0).u64(0);
    a.u64(0).u64((-5i64).cast_unsigned()).u64(0);
    a.u32(0).u32(7).u32(0).u32(0).u32(0).u32(0).u32(0).u32(0);
    let Operation::Setattr(set) = op(opcode::SETATTR, 3, &a) else {
        panic!("not a setattr")
    };
    assert_eq!(
        set.mtime,
        Some(TimeOrNow::Time(Timestamp { secs: -5, nanos: 7 }))
    );
}

#[test]
fn requests_without_arguments_carry_nothing() {
    assert_eq!(op(opcode::READLINK, 4, &Args::new()), Operation::Readlink);
    assert_eq!(op(opcode::STATFS, 1, &Args::new()), Operation::Statfs);
    assert_eq!(op(opcode::DESTROY, 0, &Args::new()), Operation::Destroy);
}

#[test]
fn a_symlink_carries_its_name_then_its_target() {
    assert_eq!(
        op(
            opcode::SYMLINK,
            1,
            Args::new().name("link").name("../some/target")
        ),
        Operation::Symlink {
            name: name("link"),
            target: name("../some/target"),
        }
    );
}

#[test]
fn mknod_and_mkdir_carry_a_mode_and_the_umask() {
    assert_eq!(
        op(
            opcode::MKNOD,
            1,
            Args::new()
                .u32(0o010_644)
                .u32(0x0801)
                .u32(0o022)
                .u32(0)
                .name("fifo")
        ),
        Operation::Mknod(Mknod {
            name: name("fifo"),
            mode: 0o010_644,
            rdev: 0x0801,
            umask: 0o022,
        })
    );
    assert_eq!(
        op(
            opcode::MKDIR,
            1,
            Args::new().u32(0o755).u32(0o022).name("dir")
        ),
        Operation::Mkdir(Mkdir {
            name: name("dir"),
            mode: 0o755,
            umask: 0o022,
        })
    );
}

#[test]
fn unlink_and_rmdir_name_what_goes() {
    assert_eq!(
        op(opcode::UNLINK, 1, Args::new().name("file")),
        Operation::Unlink { name: name("file") }
    );
    assert_eq!(
        op(opcode::RMDIR, 1, Args::new().name("dir")),
        Operation::Rmdir { name: name("dir") }
    );
}

#[test]
fn a_rename_names_both_sides_and_a_rename2_its_flags() {
    assert_eq!(
        op(
            opcode::RENAME,
            1,
            Args::new().u64(8).name("old").name("new")
        ),
        Operation::Rename(Rename {
            name: name("old"),
            newparent: 8,
            newname: name("new"),
            flags: 0,
        })
    );
    assert_eq!(
        op(
            opcode::RENAME2,
            1,
            Args::new().u64(8).u32(1).u32(0).name("old").name("new")
        ),
        Operation::Rename(Rename {
            name: name("old"),
            newparent: 8,
            newname: name("new"),
            flags: 1,
        })
    );
}

#[test]
fn a_link_names_the_node_and_its_new_name() {
    assert_eq!(
        op(opcode::LINK, 5, Args::new().u64(12).name("again")),
        Operation::Link {
            ino: 12,
            newname: name("again")
        }
    );
}

#[test]
fn opens_carry_their_flags() {
    let open = Open {
        flags: 0o100_002,
        open_flags: flags::OPEN_KILL_SUIDGID,
    };
    assert_eq!(
        op(
            opcode::OPEN,
            5,
            Args::new().u32(0o100_002).u32(flags::OPEN_KILL_SUIDGID)
        ),
        Operation::Open(open)
    );
    assert_eq!(
        op(
            opcode::OPENDIR,
            1,
            Args::new().u32(0o100_002).u32(flags::OPEN_KILL_SUIDGID)
        ),
        Operation::Opendir(open)
    );
}

/// The bytes of a `fuse_read_in`.
fn read_in(read_flags: u32) -> Args {
    let mut a = Args::new();
    a.u64(21)
        .u64(8192)
        .u32(4096)
        .u32(read_flags)
        .u64(55)
        .u32(0o2)
        .u32(0);
    a
}

#[test]
fn reads_and_listings_carry_where_and_how_much() {
    let read = Read {
        fh: 21,
        offset: 8192,
        size: 4096,
        lock_owner: None,
        flags: 0o2,
    };
    assert_eq!(op(opcode::READ, 5, &read_in(0)), Operation::Read(read));
    assert_eq!(
        op(opcode::READ, 5, &read_in(flags::READ_LOCKOWNER)),
        Operation::Read(Read {
            lock_owner: Some(55),
            ..read
        })
    );
    assert_eq!(
        op(opcode::READDIR, 1, &read_in(0)),
        Operation::Readdir(read)
    );
    assert_eq!(
        op(opcode::READDIRPLUS, 1, &read_in(0)),
        Operation::Readdirplus(read)
    );
}

#[test]
fn a_write_carries_its_data() {
    let mut a = Args::new();
    a.u64(21)
        .u64(10)
        .u32(5)
        .u32(flags::WRITE_LOCKOWNER)
        .u64(66)
        .u32(0o1)
        .u32(0);
    a.bytes(b"hello");
    assert_eq!(
        op(opcode::WRITE, 5, &a),
        Operation::Write(Write {
            fh: 21,
            offset: 10,
            data: b"hello",
            write_flags: flags::WRITE_LOCKOWNER,
            lock_owner: Some(66),
            flags: 0o1,
        })
    );
}

#[test]
fn releases_and_flushes_name_their_handle() {
    let release = Release {
        fh: 31,
        flags: 0o2,
        release_flags: flags::RELEASE_FLUSH,
        lock_owner: 77,
    };
    let args = Args::new()
        .u64(31)
        .u32(0o2)
        .u32(flags::RELEASE_FLUSH)
        .u64(77)
        .clone();
    assert_eq!(op(opcode::RELEASE, 5, &args), Operation::Release(release));
    assert_eq!(
        op(opcode::RELEASEDIR, 1, &args),
        Operation::Releasedir(release)
    );
    assert_eq!(
        op(opcode::FLUSH, 5, Args::new().u64(31).u32(0).u32(0).u64(78)),
        Operation::Flush(Flush {
            fh: 31,
            lock_owner: 78
        })
    );
}

#[test]
fn syncs_say_whether_only_the_data_counts() {
    assert_eq!(
        op(opcode::FSYNC, 5, Args::new().u64(41).u32(0).u32(0)),
        Operation::Fsync(Fsync {
            fh: 41,
            datasync: false
        })
    );
    assert_eq!(
        op(
            opcode::FSYNCDIR,
            1,
            Args::new().u64(41).u32(flags::FSYNC_FDATASYNC).u32(0)
        ),
        Operation::Fsyncdir(Fsync {
            fh: 41,
            datasync: true
        })
    );
}

#[test]
fn extended_attributes_carry_names_sizes_and_values() {
    assert_eq!(
        op(
            opcode::SETXATTR,
            5,
            Args::new()
                .u32(3)
                .u32(1)
                .u32(flags::SETXATTR_ACL_KILL_SGID)
                .u32(0)
                .name("user.a")
                .bytes(b"xyz")
        ),
        Operation::Setxattr(Setxattr {
            name: name("user.a"),
            value: b"xyz",
            flags: 1,
            setxattr_flags: flags::SETXATTR_ACL_KILL_SGID,
        })
    );
    // Without the extension, the argument is 8 bytes.
    let old = Negotiated {
        flags: 0,
        ..negotiated()
    };
    let bytes = request(
        opcode::SETXATTR,
        5,
        Args::new().u32(3).u32(2).name("user.a").bytes(b"xyz"),
    );
    assert_eq!(
        parse(&bytes, &old).map(|r| r.op),
        Ok(Operation::Setxattr(Setxattr {
            name: name("user.a"),
            value: b"xyz",
            flags: 2,
            setxattr_flags: 0,
        }))
    );
    assert_eq!(
        op(
            opcode::GETXATTR,
            5,
            Args::new().u32(64).u32(0).name("user.a")
        ),
        Operation::Getxattr {
            name: name("user.a"),
            size: 64
        }
    );
    assert_eq!(
        op(opcode::LISTXATTR, 5, Args::new().u32(0).u32(0)),
        Operation::Listxattr { size: 0 }
    );
    assert_eq!(
        op(opcode::REMOVEXATTR, 5, Args::new().name("user.a")),
        Operation::Removexattr {
            name: name("user.a")
        }
    );
}

#[test]
fn an_access_carries_its_mask() {
    assert_eq!(
        op(opcode::ACCESS, 5, Args::new().u32(4).u32(0)),
        Operation::Access { mask: 4 }
    );
}

#[test]
fn a_create_carries_flags_mode_and_name() {
    assert_eq!(
        op(
            opcode::CREATE,
            1,
            Args::new()
                .u32(0o100_101)
                .u32(0o100_644)
                .u32(0o022)
                .u32(0)
                .name("new")
        ),
        Operation::Create(Create {
            name: name("new"),
            flags: 0o100_101,
            mode: 0o100_644,
            umask: 0o022,
            open_flags: 0,
        })
    );
}

#[test]
fn an_interrupt_names_the_request_it_interrupts() {
    assert_eq!(
        op(opcode::INTERRUPT, 0, Args::new().u64(1234)),
        Operation::Interrupt { unique: 1234 }
    );
}

#[test]
fn fallocate_lseek_and_copy_file_range_carry_their_ranges() {
    assert_eq!(
        op(
            opcode::FALLOCATE,
            5,
            Args::new().u64(41).u64(100).u64(200).u32(1).u32(0)
        ),
        Operation::Fallocate(Fallocate {
            fh: 41,
            offset: 100,
            length: 200,
            mode: 1,
        })
    );
    assert_eq!(
        op(opcode::LSEEK, 5, Args::new().u64(41).u64(100).u32(3).u32(0)),
        Operation::Lseek(Lseek {
            fh: 41,
            offset: 100,
            whence: 3,
        })
    );
    let args = Args::new()
        .u64(41)
        .u64(1)
        .u64(6)
        .u64(42)
        .u64(2)
        .u64(300)
        .u64(0)
        .clone();
    let copy = CopyFileRange {
        fh_in: 41,
        off_in: 1,
        ino_out: 6,
        fh_out: 42,
        off_out: 2,
        len: 300,
        flags: 0,
        wide: false,
    };
    assert_eq!(
        op(opcode::COPY_FILE_RANGE, 5, &args),
        Operation::CopyFileRange(copy)
    );
    assert_eq!(
        op(opcode::COPY_FILE_RANGE_64, 5, &args),
        Operation::CopyFileRange(CopyFileRange { wide: true, ..copy })
    );
}

#[test]
fn an_init_from_an_old_kernel_has_no_second_word_of_flags() {
    let Operation::Init(init) = op(
        opcode::INIT,
        0,
        Args::new().u32(7).u32(31).u32(0x2_0000).u32(0xffff_ffff),
    ) else {
        panic!("not an init")
    };
    assert_eq!(
        (
            init.major,
            init.minor,
            init.max_readahead,
            init.flags,
            init.flags2
        ),
        (7, 31, 0x2_0000, 0xffff_ffff, 0)
    );
    let mut a = Args::new();
    a.u32(7).u32(46).u32(0x2_0000).u32(0x4000_0000).u32(0x20);
    for _ in 0..11 {
        a.u32(0);
    }
    let Operation::Init(init) = op(opcode::INIT, 0, &a) else {
        panic!("not an init")
    };
    assert_eq!(
        (init.minor, init.flags, init.flags2),
        (46, 0x4000_0000, 0x20)
    );
    // Without INIT_EXT among its flags, a kernel sends no second word: it is not read.
    let mut a = Args::new();
    a.u32(7).u32(46).u32(0x2_0000).u32(0x20).u32(0x20);
    for _ in 0..11 {
        a.u32(0);
    }
    let Operation::Init(init) = op(opcode::INIT, 0, &a) else {
        panic!("not an init")
    };
    assert_eq!((init.flags, init.flags2), (0x20, 0));
}

#[test]
fn extensions_are_split_off_the_end() {
    // A create with the supplementary groups extension: header, count, one group, padding.
    let mut ext = Args::new();
    ext.u32(16).u32(flags::EXT_GROUPS).u32(1).u32(4321);
    let bytes = request_with_extensions(
        opcode::CREATE,
        1,
        Args::new().u32(0).u32(0o100_644).u32(0).u32(0).name("f"),
        &ext,
    );
    let parsed = parse(&bytes, &negotiated()).unwrap();
    assert_eq!(parsed.header.total_extlen, 2);
    assert_eq!(parsed.extensions.as_bytes().len(), 16);
    assert_eq!(
        parsed.extensions.supplementary_groups().collect::<Vec<_>>(),
        [4321]
    );
    let Operation::Create(create) = parsed.op else {
        panic!("not a create")
    };
    assert_eq!(create.name, name("f"));

    // An extension of only its header (a security context of type 5 with no body) comes
    // first: the groups are found after it.
    let mut ext = Args::new();
    ext.u32(8).u32(5);
    ext.u32(16).u32(flags::EXT_GROUPS).u32(1).u32(4321);
    let bytes = request_with_extensions(
        opcode::CREATE,
        1,
        Args::new().u32(0).u32(0o100_644).u32(0).u32(0).name("f"),
        &ext,
    );
    let parsed = parse(&bytes, &negotiated()).unwrap();
    assert_eq!(
        parsed.extensions.supplementary_groups().collect::<Vec<_>>(),
        [4321]
    );
}

#[test]
fn operations_this_crate_does_not_serve_are_known_and_others_unknown() {
    for unsupported in [
        opcode::GETLK,
        opcode::SETLK,
        opcode::SETLKW,
        opcode::BMAP,
        opcode::IOCTL,
        opcode::POLL,
        opcode::SETUPMAPPING,
        opcode::REMOVEMAPPING,
        opcode::SYNCFS,
        opcode::TMPFILE,
        opcode::STATX,
    ] {
        assert_eq!(
            op(unsupported, 1, Args::new().bytes(&[0; 64])),
            Operation::Unsupported,
            "{unsupported}"
        );
    }
    for unknown in [0, 7, 19, 54, 4096, u32::MAX] {
        assert_eq!(
            op(unknown, 1, Args::new().bytes(b"anything")),
            Operation::Unknown,
            "{unknown}"
        );
    }
    assert_eq!(
        op(opcode::NOTIFY_REPLY, 0, Args::new().bytes(&[0; 40])),
        Operation::NotifyReply
    );
}

#[test]
fn a_resent_request_keeps_its_mark_in_its_unique() {
    let mut bytes = request(opcode::STATFS, 1, &Args::new());
    let unique = REQUEST_UNIQUE | (1 << 63);
    bytes[8..16].copy_from_slice(&unique.to_ne_bytes());
    assert_eq!(parse(&bytes, &negotiated()).unwrap().header.unique, unique);
}

#[test]
fn a_parse_error_says_what_is_wrong_and_of_which_request() {
    assert_eq!(
        malformed(&[1, 2, 3]).to_string(),
        "a request is malformed: shorter than a header"
    );
    let no_nul = request(opcode::LOOKUP, 1, Args::new().bytes(b"child"));
    assert_eq!(
        malformed(&no_nul).to_string(),
        format!(
            "request {REQUEST_UNIQUE} (opcode 1) is malformed: an argument is short or a name \
             has no NUL"
        )
    );
}

#[test]
fn bytes_shorter_than_a_header_have_no_header() {
    for n in 0..40 {
        let bytes = request(opcode::STATFS, 1, &Args::new());
        assert_eq!(malformed(&bytes[..n]).header, None, "{n} bytes");
    }
}

#[test]
fn a_length_other_than_the_bytes_read_is_refused_with_the_header() {
    let mut bytes = request(opcode::LOOKUP, 1, Args::new().name("a"));
    let extra = bytes.clone();
    bytes.push(0);
    let e = malformed(&bytes);
    assert_eq!(e.header.map(|h| h.unique), Some(REQUEST_UNIQUE));
    assert_eq!(
        malformed(&extra[..extra.len() - 1])
            .header
            .map(|h| h.opcode),
        Some(opcode::LOOKUP)
    );
}

/// Every opcode with a fixed argument, and that argument's size.
const FIXED: &[(u32, usize)] = &[
    (opcode::FORGET, 8),
    (opcode::GETATTR, 16),
    (opcode::SETATTR, 88),
    (opcode::MKNOD, 16),
    (opcode::MKDIR, 8),
    (opcode::RENAME, 8),
    (opcode::RENAME2, 16),
    (opcode::LINK, 8),
    (opcode::OPEN, 8),
    (opcode::READ, 40),
    (opcode::WRITE, 40),
    (opcode::RELEASE, 24),
    (opcode::FSYNC, 16),
    (opcode::SETXATTR, 16),
    (opcode::GETXATTR, 8),
    (opcode::LISTXATTR, 8),
    (opcode::FLUSH, 24),
    (opcode::INIT, 16),
    (opcode::OPENDIR, 8),
    (opcode::READDIR, 40),
    (opcode::RELEASEDIR, 24),
    (opcode::FSYNCDIR, 16),
    (opcode::ACCESS, 8),
    (opcode::CREATE, 16),
    (opcode::INTERRUPT, 8),
    (opcode::BATCH_FORGET, 8),
    (opcode::FALLOCATE, 32),
    (opcode::READDIRPLUS, 40),
    (opcode::LSEEK, 24),
    (opcode::COPY_FILE_RANGE, 56),
    (opcode::COPY_FILE_RANGE_64, 56),
];

#[test]
fn a_short_argument_is_refused_with_the_header() {
    for &(opcode, size) in FIXED {
        for n in 0..size {
            let bytes = request(opcode, 1, Args::new().bytes(&vec![0; n]));
            let e = malformed(&bytes);
            assert_eq!(
                e.header.map(|h| h.opcode),
                Some(opcode),
                "{opcode} with {n} bytes"
            );
        }
    }
}

#[test]
fn a_name_without_its_nul_or_empty_is_refused() {
    let no_nul = request(opcode::LOOKUP, 1, Args::new().bytes(b"abc"));
    assert!(malformed(&no_nul).header.is_some());
    let empty = request(opcode::LOOKUP, 1, Args::new().bytes(b"\0"));
    assert!(malformed(&empty).header.is_some());
    let one_name = request(opcode::SYMLINK, 1, Args::new().name("only"));
    assert!(malformed(&one_name).header.is_some());
    let rename = request(opcode::RENAME, 1, Args::new().u64(2).name("old"));
    assert!(malformed(&rename).header.is_some());
}

#[test]
fn data_shorter_than_its_size_is_refused() {
    let write = request(
        opcode::WRITE,
        5,
        Args::new()
            .u64(1)
            .u64(0)
            .u32(6)
            .u32(0)
            .u64(0)
            .u32(0)
            .u32(0)
            .bytes(b"hello"),
    );
    assert!(malformed(&write).header.is_some());
    let setxattr = request(
        opcode::SETXATTR,
        5,
        Args::new()
            .u32(4)
            .u32(0)
            .u32(0)
            .u32(0)
            .name("user.a")
            .bytes(b"xyz"),
    );
    assert!(malformed(&setxattr).header.is_some());
    let forgets = request(
        opcode::BATCH_FORGET,
        0,
        Args::new().u32(2).u32(0).u64(5).u64(1),
    );
    assert!(malformed(&forgets).header.is_some());
    let huge = request(opcode::BATCH_FORGET, 0, Args::new().u32(u32::MAX).u32(0));
    assert!(malformed(&huge).header.is_some());
}

#[test]
fn extensions_longer_than_the_request_are_refused() {
    let mut bytes = request(
        opcode::CREATE,
        1,
        Args::new().u32(0).u32(0).u32(0).u32(0).name("f"),
    );
    // total_extlen of 4 (32 bytes), with only 18 bytes after the header.
    bytes[36..38].copy_from_slice(&4u16.to_ne_bytes());
    assert!(malformed(&bytes).header.is_some());
}

#[test]
fn bytes_after_the_arguments_are_ignored() {
    assert_eq!(
        op(
            opcode::OPEN,
            5,
            Args::new().u32(2).u32(0).bytes(b"from a newer kernel")
        ),
        Operation::Open(Open {
            flags: 2,
            open_flags: 0
        })
    );
    assert_eq!(
        op(opcode::LOOKUP, 1, Args::new().name("a").bytes(b"more")),
        Operation::Lookup { name: name("a") }
    );
}
