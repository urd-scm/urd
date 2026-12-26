//! Requests of the FUSE kernel from untrusted bytes.
//!
//! `urd_fuse::request::parse` must never panic, whatever the bytes. A request it takes is
//! as long as its header says, and everything it hands over lies inside the bytes read:
//! names are non-empty, hold no NUL and are followed by one; the data of a write and the
//! value of an extended attribute are as long as the request says; the extensions are the
//! last `total_extlen` units of eight bytes. A request it refuses keeps its header when the
//! bytes hold a whole one, so that the session can answer its `unique`. Parsing is
//! deterministic.
//!
//! The first byte chooses the connection and the input: bit 0 agrees on `SETXATTR_EXT`, bit
//! 1 makes good the length in the header (so that most inputs get past that check), and the
//! bits above choose the minor version, from 7.31. The request is the rest.

#![no_main]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use libfuzzer_sys::fuzz_target;
use urd_fuse::abi::{InHeader, Wire, init_flags, opcode};
use urd_fuse::init::Negotiated;
use urd_fuse::request::{Operation, parse};

fuzz_target!(|input: &[u8]| {
    let Some((&mode, rest)) = input.split_first() else {
        return;
    };
    let mut bytes = rest.to_vec();
    if mode & 2 != 0 && bytes.len() >= 4 {
        let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        bytes[..4].copy_from_slice(&len.to_ne_bytes());
    }
    let negotiated = Negotiated {
        minor: 31 + u32::from(mode >> 2) % 16,
        flags: if mode & 1 != 0 {
            init_flags::SETXATTR_EXT
        } else {
            0
        },
        ..Negotiated::default()
    };
    check(&bytes, &negotiated);
});

fn check(bytes: &[u8], negotiated: &Negotiated) {
    let parsed = parse(bytes, negotiated);
    assert_eq!(parse(bytes, negotiated), parsed, "parsing is deterministic");
    let header = InHeader::read(bytes);
    let request = match parsed {
        Ok(request) => request,
        Err(e) => {
            assert_eq!(e.header, header, "a refusal keeps the header");
            assert_eq!(e.header.is_some(), bytes.len() >= InHeader::SIZE);
            assert!(!e.to_string().is_empty());
            return;
        }
    };
    assert_eq!(Some(request.header), header);
    assert_eq!(usize::try_from(request.header.len), Ok(bytes.len()));
    let extensions = request.extensions.as_bytes();
    assert_eq!(extensions.len(), usize::from(request.header.total_extlen) * 8);
    assert!(bytes.ends_with(extensions));
    inside(bytes, extensions);
    // The lists of the extensions may be malformed: reading them must still not panic.
    let _ = request.extensions.supplementary_groups().count();

    let check_name = |name: &OsStr| {
        let name = name.as_bytes();
        assert!(!name.is_empty(), "a name is never empty");
        assert!(!name.contains(&0), "a name holds no NUL");
        let end = inside(bytes, name);
        assert_eq!(bytes.get(end), Some(&0), "a name is followed by its NUL");
    };
    match request.op {
        Operation::Lookup { name }
        | Operation::Unlink { name }
        | Operation::Rmdir { name }
        | Operation::Removexattr { name }
        | Operation::Getxattr { name, .. } => check_name(name),
        Operation::Symlink { name, target } => {
            check_name(name);
            check_name(target);
        }
        Operation::Mknod(args) => check_name(args.name),
        Operation::Mkdir(args) => check_name(args.name),
        Operation::Create(args) => check_name(args.name),
        Operation::Link { newname, .. } => check_name(newname),
        Operation::Rename(args) => {
            check_name(args.name);
            check_name(args.newname);
            if request.header.opcode == opcode::RENAME {
                assert_eq!(args.flags, 0, "RENAME has no flags");
            }
        }
        Operation::Write(args) => {
            inside(bytes, args.data);
            let size = u32::read(&bytes[InHeader::SIZE + 16..]).unwrap_or_default();
            assert_eq!(usize::try_from(size), Ok(args.data.len()));
        }
        Operation::Setxattr(args) => {
            check_name(args.name);
            inside(bytes, args.value);
            let size = u32::read(&bytes[InHeader::SIZE..]).unwrap_or_default();
            assert_eq!(usize::try_from(size), Ok(args.value.len()));
            if !negotiated.has(init_flags::SETXATTR_EXT) {
                assert_eq!(args.setxattr_flags, 0);
            }
        }
        Operation::BatchForget(forgets) => {
            let len = forgets.len();
            assert_eq!(forgets.count(), len);
        }
        Operation::Init(init) => {
            if u64::from(init.flags) & init_flags::INIT_EXT == 0 {
                assert_eq!(init.flags2, 0, "flags2 only with INIT_EXT");
            }
        }
        Operation::CopyFileRange(args) => {
            assert_eq!(args.wide, request.header.opcode == opcode::COPY_FILE_RANGE_64);
        }
        _ => {}
    }
}

/// Checks that `part` lies inside `bytes`, and returns where it ends there.
fn inside(bytes: &[u8], part: &[u8]) -> usize {
    let start = (part.as_ptr() as usize).wrapping_sub(bytes.as_ptr() as usize);
    assert!(
        start <= bytes.len() && part.len() <= bytes.len() - start,
        "a slice outside the request"
    );
    start + part.len()
}
