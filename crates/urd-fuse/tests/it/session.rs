//! A session served on a fake device: the test writes requests as the kernel writes them and
//! reads the replies and notifications byte for byte, laid out by hand from
//! `<linux/fuse.h>`. INIT is agreed at 7.31, 7.36 and 7.46.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "tests and their helpers, which may panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "a reply is answered from a thread of the test's own"
)]

use crate::kernel;

use std::ffi::OsStr;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kernel::{
    Args, DEADLINE, FakeKernel, REQUEST_UNIQUE, i32_at, request, request_from, u16_at, u32_at,
    u64_at, within_deadline,
};
use urd_fuse::abi::{self, fopen, init_flags as f, opcode};
use urd_fuse::init::{Config, InitAnswer, Negotiated, init_out_size, negotiate};
use urd_fuse::reply::{
    Attr, Delivery, Entry, FileType, ReplyAttr, ReplyCopy, ReplyCreate, ReplyData, ReplyDirectory,
    ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyLseek, ReplyOpen, ReplyStatfs, ReplyWrite,
    ReplyXattr, Statfs,
};
use urd_fuse::request::{
    CopyFileRange, Create, Forgets, Lseek, Open, Read, SetAttr, Timestamp, Write,
};
use urd_fuse::{BackingId, Connection, Context, Errno, Filesystem, Session};

const INIT_UNIQUE: u64 = 2;

/// The bytes of an INIT from a kernel at `7.minor` offering `flags` (as one word): 16 bytes
/// before 7.36, 64 bytes from then on with the high half in `flags2`.
fn init_request(major: u32, minor: u32, flags: u64) -> Vec<u8> {
    let mut a = Args::new();
    a.u32(major).u32(minor).u32(0x2_0000); // major, minor, max_readahead
    #[allow(clippy::cast_possible_truncation, reason = "the low half")]
    a.u32(flags as u32);
    if minor >= 36 {
        a.u32((flags >> 32) as u32);
        for _ in 0..11 {
            a.u32(0);
        }
    }
    request_from(opcode::INIT, INIT_UNIQUE, 0, &a, &Args::new())
}

/// Every flag a kernel at 7.46 offers, and the high ones only from their version on.
fn offered(minor: u32) -> u64 {
    let mut flags = (1 << 30) - 1; // every flag up to SETXATTR_EXT
    if minor >= 36 {
        flags |= f::INIT_EXT | f::SECURITY_CTX | f::HAS_INODE_DAX;
    }
    if minor >= 38 {
        flags |= f::CREATE_SUPP_GROUP | f::HAS_EXPIRE_ONLY;
    }
    if minor >= 40 {
        flags |= f::PASSTHROUGH | f::NO_EXPORT_SUPPORT | f::HAS_RESEND;
    }
    if minor >= 43 {
        flags |= f::REQUEST_TIMEOUT;
    }
    flags
}

/// [`Session::new`] on `fd`, which reads and answers INIT: within the deadline, so that a
/// session that never agrees fails the test rather than hangs it.
fn new_session(fd: OwnedFd, config: &Config) -> std::io::Result<Session> {
    let config = *config;
    within_deadline("INIT", move || Session::new(fd, &config))
}

/// Waits for the workers of `running`, within the deadline.
fn join(running: urd_fuse::Running) -> std::io::Result<()> {
    within_deadline("the end of the session", move || running.join())
}

fn one_thread() -> Config {
    Config {
        threads: std::num::NonZeroUsize::new(1),
        ..Config::default()
    }
}

/// A session after INIT at `7.minor` with `config`, and the INIT reply's body.
fn start(minor: u32, config: &Config) -> (FakeKernel, Session, Vec<u8>) {
    let (kernel, fd) = FakeKernel::new();
    kernel.send(&init_request(7, minor, offered(minor)));
    let session = new_session(fd, config).unwrap();
    let (error, body) = kernel.reply(INIT_UNIQUE);
    assert_eq!(error, 0);
    (kernel, session, body)
}

/// The fields of an INIT reply, read at the header's offsets.
#[derive(Debug, PartialEq, Eq)]
struct InitReply {
    major: u32,
    minor: u32,
    max_readahead: u32,
    flags: u32,
    max_background: u16,
    congestion_threshold: u16,
    max_write: u32,
    time_gran: u32,
    max_pages: u16,
    map_alignment: u16,
    flags2: u32,
    max_stack_depth: u32,
    request_timeout: u16,
}

fn init_reply(body: &[u8]) -> InitReply {
    assert_eq!(body.len(), 64, "an INIT reply is 64 bytes from 7.23 on");
    assert!(body[42..].iter().all(|&b| b == 0), "unused is zero");
    InitReply {
        major: u32_at(body, 0),
        minor: u32_at(body, 4),
        max_readahead: u32_at(body, 8),
        flags: u32_at(body, 12),
        max_background: u16_at(body, 16),
        congestion_threshold: u16_at(body, 18),
        max_write: u32_at(body, 20),
        time_gran: u32_at(body, 24),
        max_pages: u16_at(body, 28),
        map_alignment: u16_at(body, 30),
        flags2: u32_at(body, 32),
        max_stack_depth: u32_at(body, 36),
        request_timeout: u16_at(body, 40),
    }
}

#[allow(clippy::cast_possible_truncation, reason = "the low half")]
fn low(flags: u64) -> u32 {
    flags as u32
}

#[test]
fn init_at_7_31_answers_in_the_old_version_without_a_second_word_of_flags() {
    let config = one_thread().with(f::PASSTHROUGH);
    let (_kernel, session, body) = start(31, &config);
    let wanted = Config::DEFAULT_FLAGS & offered(31);
    assert_eq!(
        init_reply(&body),
        InitReply {
            major: 7,
            minor: 31,
            max_readahead: 0x2_0000,
            flags: low(wanted),
            max_background: 16,
            congestion_threshold: 12,
            max_write: 1 << 20,
            time_gran: 1,
            max_pages: 256,
            map_alignment: 0,
            flags2: 0,
            max_stack_depth: 0,
            request_timeout: 0,
        }
    );
    let n = session.negotiated();
    assert_eq!((n.major, n.minor, n.flags), (7, 31, wanted));
    assert!(!n.has(f::INIT_EXT));
    assert!(!n.passthrough());
}

#[test]
fn init_at_7_36_sends_the_second_word_with_only_what_was_asked_and_offered() {
    let config = one_thread().with(f::SECURITY_CTX);
    let (_kernel, session, body) = start(36, &config);
    let reply = init_reply(&body);
    assert_eq!(reply.minor, 36);
    assert_ne!(u64::from(reply.flags) & f::INIT_EXT, 0);
    assert_eq!(reply.flags2, low(f::SECURITY_CTX >> 32));
    assert!(session.negotiated().has(f::SECURITY_CTX | f::INIT_EXT));
    assert!(!session.negotiated().has(f::HAS_INODE_DAX));
    assert!(session.negotiated().offers(f::HAS_INODE_DAX));
}

#[test]
fn init_at_7_46_agrees_on_passthrough_and_its_stack_depth() {
    let config = one_thread().with(f::PASSTHROUGH);
    let (_kernel, session, body) = start(46, &config);
    let reply = init_reply(&body);
    assert_eq!(reply.minor, 46);
    assert_eq!(
        reply.flags2,
        low((Config::DEFAULT_FLAGS | f::PASSTHROUGH) >> 32)
    );
    assert_eq!(reply.max_stack_depth, 1);
    assert!(session.negotiated().passthrough());
    assert!(session.negotiated().offers(f::HAS_RESEND));
}

#[test]
fn without_init_ext_agreed_nothing_of_the_second_word_is() {
    let config = one_thread().without(f::INIT_EXT).with(f::PASSTHROUGH);
    let (_kernel, session, body) = start(46, &config);
    let reply = init_reply(&body);
    assert_eq!(u64::from(reply.flags) & f::INIT_EXT, 0);
    assert_eq!(reply.flags2, 0);
    assert_eq!(reply.max_stack_depth, 0);
    assert_eq!(session.negotiated().flags >> 32, 0);
    assert!(!session.negotiated().passthrough());
}

#[test]
fn passthrough_gives_way_to_the_writeback_cache_as_the_kernel_wants() {
    let config = one_thread().with(f::PASSTHROUGH).with(f::WRITEBACK_CACHE);
    let (_kernel, session, body) = start(46, &config);
    let reply = init_reply(&body);
    assert_eq!(u64::from(reply.flags2) << 32 & f::PASSTHROUGH, 0);
    assert_eq!(reply.max_stack_depth, 0);
    assert!(session.negotiated().has(f::WRITEBACK_CACHE));
    assert!(!session.negotiated().passthrough());
}

#[test]
fn a_request_timeout_is_sent_only_to_a_kernel_that_knows_it() {
    let config = Config {
        request_timeout: 30,
        ..one_thread()
    };
    let (_kernel, _session, body) = start(46, &config);
    let reply = init_reply(&body);
    assert_eq!(reply.request_timeout, 30);
    assert_ne!(u64::from(reply.flags2) << 32 & f::REQUEST_TIMEOUT, 0);
    let (_kernel, _session, body) = start(40, &config);
    let reply = init_reply(&body);
    assert_eq!(reply.request_timeout, 0);
    assert_eq!(u64::from(reply.flags2) << 32 & f::REQUEST_TIMEOUT, 0);
}

#[test]
fn a_newer_kernel_is_answered_in_this_crate_s_version() {
    let (kernel, fd) = FakeKernel::new();
    kernel.send(&init_request(7, 50, offered(46)));
    let session = new_session(fd, &one_thread()).unwrap();
    let (_, body) = kernel.reply(INIT_UNIQUE);
    assert_eq!(init_reply(&body).minor, 46);
    assert_eq!(session.negotiated().minor, 46);
}

#[test]
fn a_newer_major_version_is_answered_with_ours_and_a_second_init_agrees() {
    let (kernel, fd) = FakeKernel::new();
    kernel.send(&init_request(8, 0, 0));
    kernel.send(&init_request(7, 46, offered(46)));
    let session = new_session(fd, &one_thread()).unwrap();
    let (error, body) = kernel.reply(INIT_UNIQUE);
    assert_eq!(error, 0);
    assert_eq!((u32_at(&body, 0), u32_at(&body, 4)), (7, 46));
    let (error, body) = kernel.reply(INIT_UNIQUE);
    assert_eq!(error, 0);
    assert_eq!(init_reply(&body).minor, 46);
    assert_eq!(session.negotiated().minor, 46);
}

#[test]
fn a_kernel_older_than_7_31_is_refused() {
    let (kernel, fd) = FakeKernel::new();
    kernel.send(&init_request(7, 30, offered(31)));
    assert!(new_session(fd, &one_thread()).is_err());
    let (error, body) = kernel.reply(INIT_UNIQUE);
    assert_eq!(error, -rustix::io::Errno::PROTO.raw_os_error());
    assert_eq!(body, Vec::<u8>::new());
}

#[test]
fn a_first_request_that_is_not_init_is_an_error() {
    let (kernel, fd) = FakeKernel::new();
    kernel.send(&request(opcode::STATFS, 1, &Args::new()));
    assert!(new_session(fd, &one_thread()).is_err());
    assert_eq!(
        kernel.reply(REQUEST_UNIQUE),
        (-rustix::io::Errno::IO.raw_os_error(), vec![])
    );
}

#[test]
fn the_agreement_survives_its_bytes_and_bad_bytes_are_refused() {
    let (_kernel, session, _) = start(46, &one_thread().with(f::PASSTHROUGH));
    let n = *session.negotiated();
    assert_eq!(Negotiated::from_bytes(&n.to_bytes()), Ok(n));
    let mut bytes = n.to_bytes();
    assert!(Negotiated::from_bytes(&bytes[..bytes.len() - 1]).is_err());
    assert!(Negotiated::from_bytes(&[]).is_err());
    bytes[0] = 99;
    assert!(Negotiated::from_bytes(&bytes).is_err());
    let old = Negotiated { minor: 30, ..n };
    assert!(Negotiated::from_bytes(&old.to_bytes()).is_err());
}

// The canned answers of the filesystem below.

fn attr() -> Attr {
    Attr {
        ino: 2,
        size: 1234,
        blocks: 3,
        atime: Timestamp {
            secs: 1_700_000_000,
            nanos: 11,
        },
        mtime: Timestamp {
            secs: -1,
            nanos: 22,
        },
        ctime: Timestamp {
            secs: 1_700_000_002,
            nanos: 33,
        },
        mode: 0o100_644,
        nlink: 1,
        uid: 1000,
        gid: 100,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

fn entry() -> Entry {
    Entry {
        ino: 2,
        generation: 9,
        attr: attr(),
        entry_ttl: Duration::new(1, 500_000_000),
        attr_ttl: Duration::new(2, 250_000_000),
    }
}

/// The bytes of `fuse_attr` for [`attr`].
fn attr_bytes() -> Vec<u8> {
    let mut a = Args::new();
    a.u64(2).u64(1234).u64(3); // ino, size, blocks
    a.u64(1_700_000_000).u64(u64::MAX).u64(1_700_000_002); // atime, mtime (-1), ctime
    a.u32(11).u32(22).u32(33); // the nanoseconds
    a.u32(0o100_644).u32(1).u32(1000).u32(100).u32(0); // mode, nlink, uid, gid, rdev
    a.u32(4096).u32(0); // blksize, flags
    a.0
}

/// The bytes of `fuse_entry_out` for [`entry`].
fn entry_bytes() -> Vec<u8> {
    let mut a = Args::new();
    a.u64(2).u64(9).u64(1).u64(2); // nodeid, generation, entry_valid, attr_valid
    a.u32(500_000_000).u32(250_000_000); // the nanoseconds
    a.bytes(&attr_bytes());
    a.0
}

/// What the filesystem was called with.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    Init(u32),
    Destroy,
    Forget(u64, u64),
    Interrupt(u64),
    Setattr(SetAttr),
    Write(Vec<u8>),
    Context(u32, u32, u32, u64),
}

/// A reply the filesystem was asked to hold, for the test to answer.
enum Held {
    /// A lookup of `held`.
    Entry(ReplyEntry),
    /// A creation of `held`.
    Create(ReplyCreate),
    /// A listing with attributes from offset 77, holding two entries.
    Plus(ReplyDirectoryPlus),
}

/// A filesystem with canned answers, which records its calls and hands over the replies
/// it is asked to hold.
struct Canned {
    events: Arc<Mutex<Vec<Event>>>,
    held: Mutex<Sender<Held>>,
    connection: Arc<Mutex<Option<Connection>>>,
}

impl Canned {
    fn event(&self, e: Event) {
        self.events.lock().unwrap().push(e);
    }
}

impl Filesystem for Canned {
    fn init(&self, connection: &Connection) {
        self.event(Event::Init(connection.negotiated().minor));
        *self.connection.lock().unwrap() = Some(connection.clone());
    }

    fn destroy(&self) {
        self.event(Event::Destroy);
    }

    fn lookup(&self, ctx: &Context<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        assert_eq!(parent, 1);
        match name.to_str().unwrap() {
            "file" => assert_eq!(reply.entry(&entry()), Delivery::Delivered),
            "missing" => reply.negative(Duration::from_secs(5)),
            "briefly" => reply.negative(Duration::from_millis(1500)),
            "denied" => reply.error(Errno::EACCES),
            "held" => self.held.lock().unwrap().send(Held::Entry(reply)).unwrap(),
            "dropped" => drop(reply),
            "context" => {
                self.event(Event::Context(ctx.uid, ctx.gid, ctx.pid, ctx.unique));
                reply.error(Errno::ENOENT);
            }
            "panic" => panic!("a handler that panics"),
            _ => reply.error(Errno::ENOENT),
        }
    }

    fn forget(&self, _: &Context<'_>, ino: u64, nlookup: u64) {
        self.event(Event::Forget(ino, nlookup));
    }

    fn batch_forget(&self, ctx: &Context<'_>, nodes: Forgets<'_>) {
        for (ino, nlookup) in nodes {
            self.forget(ctx, ino, nlookup);
        }
    }

    fn getattr(&self, _: &Context<'_>, _: u64, _: Option<u64>, reply: ReplyAttr) {
        reply.attr(&attr(), Duration::from_millis(500));
    }

    fn setattr(&self, _: &Context<'_>, _: u64, set: &SetAttr, reply: ReplyAttr) {
        self.event(Event::Setattr(*set));
        reply.attr(&attr(), Duration::ZERO);
    }

    fn readlink(&self, _: &Context<'_>, _: u64, reply: ReplyData) {
        reply.data(b"../target");
    }

    fn open(&self, _: &Context<'_>, ino: u64, _: &Open, reply: ReplyOpen) {
        if ino == 7 {
            reply.passthrough(
                70,
                fopen::KEEP_CACHE | fopen::NOFLUSH,
                &BackingId::from_raw(5),
            );
        } else {
            reply.opened(60, fopen::KEEP_CACHE);
        }
    }

    fn read(&self, _: &Context<'_>, _: u64, args: &Read, reply: ReplyData) {
        if args.offset == 999 {
            reply.data(&vec![b'x'; args.size as usize + 1]);
        } else {
            reply.data(b"contents");
        }
    }

    fn write(&self, _: &Context<'_>, _: u64, args: &Write<'_>, reply: ReplyWrite) {
        self.event(Event::Write(args.data.to_vec()));
        reply.written(u32::try_from(args.data.len()).unwrap());
    }

    fn statfs(&self, _: &Context<'_>, _: u64, reply: ReplyStatfs) {
        reply.statfs(&Statfs {
            blocks: 1,
            bfree: 2,
            bavail: 3,
            files: 4,
            ffree: 5,
            bsize: 4096,
            namelen: 255,
            frsize: 512,
        });
    }

    fn create(&self, _: &Context<'_>, _: u64, args: &Create<'_>, reply: ReplyCreate) {
        if args.name == "held" {
            self.held.lock().unwrap().send(Held::Create(reply)).unwrap();
        } else {
            assert_eq!(
                reply.created(&entry(), 80, fopen::DIRECT_IO),
                Delivery::Delivered
            );
        }
    }

    fn readdir(&self, _: &Context<'_>, _: u64, args: &Read, mut reply: ReplyDirectory) {
        let entries = [
            (1, FileType::Directory, "."),
            (1, FileType::Directory, ".."),
            (2, FileType::RegularFile, "a"),
            (3, FileType::Symlink, "longer-name"),
        ];
        for (i, &(ino, kind, name)) in entries
            .iter()
            .enumerate()
            .skip(usize::try_from(args.offset).unwrap())
        {
            if !reply.push(ino, i as u64 + 1, kind, OsStr::new(name)) {
                break;
            }
        }
        reply.ok();
    }

    fn readdirplus(&self, _: &Context<'_>, _: u64, args: &Read, mut reply: ReplyDirectoryPlus) {
        if args.offset == 77 {
            assert!(reply.push(&entry(), 78, OsStr::new("file")));
            assert!(reply.push(&entry(), 79, OsStr::new("again")));
            self.held.lock().unwrap().send(Held::Plus(reply)).unwrap();
            return;
        }
        assert!(reply.push(&entry(), 1, OsStr::new("file")));
        assert_eq!(reply.ok(), Delivery::Delivered);
    }

    fn getxattr(&self, _: &Context<'_>, _: u64, _: &OsStr, _: u32, reply: ReplyXattr) {
        reply.value(b"hello");
    }

    fn listxattr(&self, _: &Context<'_>, _: u64, _: u32, reply: ReplyXattr) {
        reply.value(b"user.a\0user.b\0");
    }

    fn interrupt(&self, _: &Context<'_>, unique: u64) {
        self.event(Event::Interrupt(unique));
    }

    fn lseek(&self, _: &Context<'_>, _: u64, args: &Lseek, reply: ReplyLseek) {
        reply.offset(args.offset + 1);
    }

    fn copy_file_range(&self, _: &Context<'_>, _: u64, args: &CopyFileRange, reply: ReplyCopy) {
        reply.copied(args.len);
    }

    fn unlink(&self, _: &Context<'_>, _: u64, _: &OsStr, reply: ReplyEmpty) {
        reply.ok();
    }
}

/// A running session at 7.46 (with passthrough if asked) over [`Canned`].
struct Served {
    kernel: FakeKernel,
    events: Arc<Mutex<Vec<Event>>>,
    held: Receiver<Held>,
    connection: Connection,
    running: urd_fuse::Running,
}

fn serve(minor: u32, config: &Config) -> Served {
    let (kernel, session, _) = start(minor, config);
    let events = Arc::new(Mutex::new(Vec::new()));
    let (tx, held) = channel();
    let connection = session.connection();
    let fs = Canned {
        events: events.clone(),
        held: Mutex::new(tx),
        connection: Arc::new(Mutex::new(None)),
    };
    let running = session.spawn(fs).unwrap();
    Served {
        kernel,
        events,
        held,
        connection,
        running,
    }
}

impl Served {
    /// Sends a request and returns its reply's error and body.
    fn call(&self, opcode: u32, nodeid: u64, args: &Args) -> (i32, Vec<u8>) {
        self.kernel.send(&request(opcode, nodeid, args));
        self.kernel.reply(REQUEST_UNIQUE)
    }

    fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    /// Closes the device: the session ends.
    fn end(self) {
        let Served {
            kernel, running, ..
        } = self;
        drop(kernel);
        join(running).unwrap();
    }
}

fn errno(e: rustix::io::Errno) -> i32 {
    -e.raw_os_error()
}

#[test]
fn the_filesystem_is_told_of_the_connection_before_any_request() {
    let s = serve(46, &one_thread());
    assert_eq!(s.events(), [Event::Init(46)]);
    s.end();
}

#[test]
fn a_lookup_is_answered_with_an_entry_a_negative_entry_or_an_error() {
    let s = serve(46, &one_thread());
    assert_eq!(
        s.call(opcode::LOOKUP, 1, Args::new().name("file")),
        (0, entry_bytes())
    );
    let mut negative = Args::new();
    negative
        .u64(0)
        .u64(0)
        .u64(5)
        .u64(5)
        .u32(0)
        .u32(0)
        .bytes(&[0; 88]);
    assert_eq!(
        s.call(opcode::LOOKUP, 1, Args::new().name("missing")),
        (0, negative.0)
    );
    let mut briefly = Args::new();
    briefly
        .u64(0)
        .u64(0)
        .u64(1)
        .u64(1)
        .u32(500_000_000)
        .u32(500_000_000)
        .bytes(&[0; 88]);
    assert_eq!(
        s.call(opcode::LOOKUP, 1, Args::new().name("briefly")),
        (0, briefly.0)
    );
    assert_eq!(
        s.call(opcode::LOOKUP, 1, Args::new().name("denied")),
        (errno(rustix::io::Errno::ACCESS), vec![])
    );
    s.end();
}

#[test]
fn the_handler_sees_who_calls() {
    let s = serve(46, &one_thread());
    s.call(opcode::LOOKUP, 1, Args::new().name("context"));
    assert_eq!(
        s.events()[1..],
        [Event::Context(1000, 100, 4242, REQUEST_UNIQUE)]
    );
    s.end();
}

#[test]
fn attributes_statfs_and_link_targets_are_laid_out_as_the_header_says() {
    let s = serve(46, &one_thread());
    let mut attr_out = Args::new();
    attr_out.u64(0).u32(500_000_000).u32(0).bytes(&attr_bytes());
    assert_eq!(
        s.call(opcode::GETATTR, 2, Args::new().u32(0).u32(0).u64(0)),
        (0, attr_out.0)
    );
    assert_eq!(
        s.call(opcode::READLINK, 2, &Args::new()),
        (0, b"../target".to_vec())
    );
    let mut statfs = Args::new();
    statfs.u64(1).u64(2).u64(3).u64(4).u64(5); // blocks, bfree, bavail, files, ffree
    statfs.u32(4096).u32(255).u32(512).u32(0); // bsize, namelen, frsize, padding
    statfs.bytes(&[0; 24]); // spare
    assert_eq!(s.call(opcode::STATFS, 1, &Args::new()), (0, statfs.0));
    s.end();
}

#[test]
fn a_setattr_hands_over_what_to_set_and_answers_attributes() {
    let s = serve(46, &one_thread());
    let mut a = Args::new();
    a.u32(1 << 3).u32(0).u64(0).u64(77).bytes(&[0; 64]); // valid = SIZE, size 77
    let (error, body) = s.call(opcode::SETATTR, 2, &a);
    assert_eq!((error, body.len()), (0, 104));
    assert_eq!(
        s.events()[1..],
        [Event::Setattr(SetAttr {
            size: Some(77),
            ..SetAttr::default()
        })]
    );
    s.end();
}

#[test]
fn opens_answer_their_handle_and_flags_and_passthrough_its_backing_id() {
    let s = serve(46, &one_thread().with(f::PASSTHROUGH));
    let mut plain = Args::new();
    plain.u64(60).u32(fopen::KEEP_CACHE).u32(0);
    assert_eq!(
        s.call(opcode::OPEN, 6, Args::new().u32(0).u32(0)),
        (0, plain.0)
    );
    // KEEP_CACHE is not allowed with passthrough: the kernel would refuse the open.
    let mut through = Args::new();
    through
        .u64(70)
        .u32(fopen::NOFLUSH | fopen::PASSTHROUGH)
        .u32(5);
    assert_eq!(
        s.call(opcode::OPEN, 7, Args::new().u32(0).u32(0)),
        (0, through.0)
    );
    s.end();
}

#[test]
fn without_passthrough_agreed_a_passthrough_open_is_a_plain_one() {
    let s = serve(46, &one_thread());
    let mut plain = Args::new();
    plain.u64(70).u32(fopen::KEEP_CACHE | fopen::NOFLUSH).u32(0);
    assert_eq!(
        s.call(opcode::OPEN, 7, Args::new().u32(0).u32(0)),
        (0, plain.0)
    );
    s.end();
}

/// The bytes of a `fuse_read_in` at `offset` for `size` bytes.
fn read_args(offset: u64, size: u32) -> Args {
    let mut a = Args::new();
    a.u64(60).u64(offset).u32(size).u32(0).u64(0).u32(0).u32(0);
    a
}

#[test]
fn reads_and_writes_carry_their_bytes() {
    let s = serve(46, &one_thread());
    assert_eq!(
        s.call(opcode::READ, 6, &read_args(0, 4096)),
        (0, b"contents".to_vec())
    );
    // Exactly the size asked for.
    assert_eq!(
        s.call(opcode::READ, 6, &read_args(0, 8)),
        (0, b"contents".to_vec())
    );
    // More than the kernel asked for is not sent: the kernel would refuse it.
    assert_eq!(
        s.call(opcode::READ, 6, &read_args(999, 16)),
        (errno(rustix::io::Errno::IO), vec![])
    );
    let mut w = Args::new();
    w.u64(60)
        .u64(0)
        .u32(5)
        .u32(0)
        .u64(0)
        .u32(0)
        .u32(0)
        .bytes(b"hello");
    let mut written = Args::new();
    written.u32(5).u32(0);
    assert_eq!(s.call(opcode::WRITE, 6, &w), (0, written.0));
    assert_eq!(s.events()[1..], [Event::Write(b"hello".to_vec())]);
    s.end();
}

#[test]
fn a_create_answers_an_entry_and_an_open_file() {
    let s = serve(46, &one_thread());
    let mut expected = Args::new();
    expected
        .bytes(&entry_bytes())
        .u64(80)
        .u32(fopen::DIRECT_IO)
        .u32(0);
    assert_eq!(
        s.call(
            opcode::CREATE,
            1,
            Args::new().u32(0).u32(0o100_644).u32(0).u32(0).name("new")
        ),
        (0, expected.0)
    );
    s.end();
}

/// The bytes of a `fuse_dirent` and its name, padded to 8 bytes.
fn dirent(ino: u64, off: u64, typ: u32, name: &str) -> Vec<u8> {
    let mut a = Args::new();
    a.u64(ino)
        .u64(off)
        .u32(u32::try_from(name.len()).unwrap())
        .u32(typ);
    a.bytes(name.as_bytes());
    a.0.resize(a.0.len().next_multiple_of(8), 0);
    a.0
}

#[test]
fn a_listing_packs_entries_padded_to_eight_bytes_while_they_fit() {
    let s = serve(46, &one_thread());
    let all = [
        dirent(1, 1, 4, "."),
        dirent(1, 2, 4, ".."),
        dirent(2, 3, 8, "a"),
        dirent(3, 4, 10, "longer-name"),
    ]
    .concat();
    assert_eq!(s.call(opcode::READDIR, 1, &read_args(0, 4096)), (0, all));
    // Room for three entries of 32 bytes, not for the fourth of 40.
    assert_eq!(
        s.call(opcode::READDIR, 1, &read_args(0, 100)),
        (
            0,
            [
                dirent(1, 1, 4, "."),
                dirent(1, 2, 4, ".."),
                dirent(2, 3, 8, "a")
            ]
            .concat()
        )
    );
    // Room for exactly three.
    assert_eq!(
        s.call(opcode::READDIR, 1, &read_args(0, 96)),
        (
            0,
            [
                dirent(1, 1, 4, "."),
                dirent(1, 2, 4, ".."),
                dirent(2, 3, 8, "a")
            ]
            .concat()
        )
    );
    assert_eq!(
        s.call(opcode::READDIR, 1, &read_args(3, 4096)),
        (0, dirent(3, 4, 10, "longer-name"))
    );
    assert_eq!(s.call(opcode::READDIR, 1, &read_args(4, 4096)), (0, vec![]));
    let mut plus = Args::new();
    plus.bytes(&entry_bytes()).bytes(&dirent(2, 1, 8, "file"));
    assert_eq!(
        s.call(opcode::READDIRPLUS, 1, &read_args(0, 4096)),
        (0, plus.0.clone())
    );
    // Room for exactly the one entry, of 160 bytes.
    assert_eq!(
        s.call(opcode::READDIRPLUS, 1, &read_args(0, 160)),
        (0, plus.0)
    );
    s.end();
}

#[test]
fn an_extended_attribute_answers_its_size_its_value_or_erange() {
    let s = serve(46, &one_thread());
    let mut size = Args::new();
    size.u32(5).u32(0);
    assert_eq!(
        s.call(
            opcode::GETXATTR,
            2,
            Args::new().u32(0).u32(0).name("user.a")
        ),
        (0, size.0)
    );
    assert_eq!(
        s.call(
            opcode::GETXATTR,
            2,
            Args::new().u32(64).u32(0).name("user.a")
        ),
        (0, b"hello".to_vec())
    );
    assert_eq!(
        s.call(
            opcode::GETXATTR,
            2,
            Args::new().u32(5).u32(0).name("user.a")
        ),
        (0, b"hello".to_vec())
    );
    assert_eq!(
        s.call(
            opcode::GETXATTR,
            2,
            Args::new().u32(4).u32(0).name("user.a")
        ),
        (errno(rustix::io::Errno::RANGE), vec![])
    );
    assert_eq!(
        s.call(opcode::LISTXATTR, 2, Args::new().u32(64).u32(0)),
        (0, b"user.a\0user.b\0".to_vec())
    );
    s.end();
}

#[test]
fn lseek_and_copy_file_range_answer_in_their_widths() {
    let s = serve(46, &one_thread());
    let mut offset = Args::new();
    offset.u64(101);
    assert_eq!(
        s.call(opcode::LSEEK, 6, Args::new().u64(60).u64(100).u32(3).u32(0)),
        (0, offset.0)
    );
    let mut copy = Args::new();
    copy.u64(60).u64(0).u64(7).u64(61).u64(0).u64(300).u64(0);
    let mut narrow = Args::new();
    narrow.u32(300).u32(0);
    assert_eq!(s.call(opcode::COPY_FILE_RANGE, 6, &copy), (0, narrow.0));
    let mut wide = Args::new();
    wide.u64(300);
    assert_eq!(s.call(opcode::COPY_FILE_RANGE_64, 6, &copy), (0, wide.0));
    s.end();
}

#[test]
fn operations_the_filesystem_leaves_out_answer_enosys_and_link_eperm() {
    let s = serve(46, &one_thread());
    let enosys = (errno(rustix::io::Errno::NOSYS), vec![]);
    assert_eq!(
        s.call(opcode::MKDIR, 1, Args::new().u32(0o755).u32(0).name("d")),
        enosys
    );
    assert_eq!(
        s.call(opcode::FSYNC, 6, Args::new().u64(60).u32(0).u32(0)),
        enosys
    );
    assert_eq!(
        s.call(opcode::LINK, 1, Args::new().u64(2).name("again")),
        (errno(rustix::io::Errno::PERM), vec![])
    );
    assert_eq!(
        s.call(opcode::GETLK, 6, Args::new().bytes(&[0; 48])),
        enosys
    );
    assert_eq!(s.call(999, 6, Args::new().bytes(b"?")), enosys);
    s.end();
}

#[test]
fn a_malformed_request_is_answered_einval_and_the_session_goes_on() {
    let s = serve(46, &one_thread());
    assert_eq!(
        s.call(opcode::LOOKUP, 1, Args::new().bytes(b"no nul")),
        (errno(rustix::io::Errno::INVAL), vec![])
    );
    assert_eq!(
        s.call(opcode::READ, 6, Args::new().bytes(&[0; 8])),
        (errno(rustix::io::Errno::INVAL), vec![])
    );
    s.kernel.send(&[1, 2, 3]);
    assert_eq!(
        s.call(opcode::UNLINK, 1, Args::new().name("x")),
        (0, vec![])
    );
    s.end();
}

#[test]
fn forgets_interrupts_and_notify_replies_take_no_reply() {
    let s = serve(46, &one_thread());
    s.kernel
        .send(&request(opcode::FORGET, 5, Args::new().u64(2)));
    s.kernel.send(&request(
        opcode::BATCH_FORGET,
        0,
        Args::new().u32(2).u32(0).u64(6).u64(1).u64(7).u64(3),
    ));
    s.kernel
        .send(&request(opcode::INTERRUPT, 0, Args::new().u64(77)));
    s.kernel.send(&request(
        opcode::NOTIFY_REPLY,
        0,
        Args::new().bytes(&[0; 40]),
    ));
    // A malformed forget is dropped, not answered.
    s.kernel
        .send(&request(opcode::FORGET, 5, Args::new().u32(2)));
    // The next reply is the unlink's: nothing came before it.
    assert_eq!(
        s.call(opcode::UNLINK, 1, Args::new().name("x")),
        (0, vec![])
    );
    assert!(!s.kernel.pending());
    assert_eq!(
        s.events()[1..],
        [
            Event::Forget(5, 2),
            Event::Forget(6, 1),
            Event::Forget(7, 3),
            Event::Interrupt(77)
        ]
    );
    s.end();
}

#[test]
fn a_held_reply_is_answered_from_another_thread() {
    let s = serve(46, &one_thread());
    s.kernel
        .send(&request(opcode::LOOKUP, 1, Args::new().name("held")));
    let Held::Entry(reply) = s.held.recv_timeout(DEADLINE).unwrap() else {
        panic!("not the lookup");
    };
    assert_eq!(reply.unique(), REQUEST_UNIQUE);
    // The session serves other requests meanwhile.
    assert_eq!(
        s.call(opcode::UNLINK, 1, Args::new().name("x")),
        (0, vec![])
    );
    let delivery = std::thread::spawn(move || reply.entry(&entry()))
        .join()
        .unwrap();
    assert_eq!(delivery, Delivery::Delivered);
    assert_eq!(s.kernel.reply(REQUEST_UNIQUE), (0, entry_bytes()));
    s.end();
}

/// Sends a request the filesystem holds, and returns its reply.
fn hold(s: &Served, opcode: u32, args: &Args) -> Held {
    s.kernel.send(&request(opcode, 1, args));
    s.held.recv_timeout(DEADLINE).unwrap()
}

/// The answers of a lookup, a creation and a listing with attributes, each held.
fn hold_three(s: &Served) -> (ReplyEntry, ReplyCreate, ReplyDirectoryPlus) {
    let Held::Entry(lookup) = hold(s, opcode::LOOKUP, Args::new().name("held")) else {
        panic!("not the lookup");
    };
    let mut create = Args::new();
    create.u32(0).u32(0o100_644).u32(0).u32(0).name("held");
    let Held::Create(create) = hold(s, opcode::CREATE, &create) else {
        panic!("not the creation");
    };
    let Held::Plus(plus) = hold(s, opcode::READDIRPLUS, &read_args(77, 4096)) else {
        panic!("not the listing");
    };
    (lookup, create, plus)
}

#[test]
fn answers_that_hand_the_kernel_references_say_whether_it_took_them() {
    let s = serve(46, &one_thread());
    let (lookup, create, plus) = hold_three(&s);
    assert_eq!(lookup.entry(&entry()), Delivery::Delivered);
    assert_eq!(s.kernel.reply(REQUEST_UNIQUE).0, 0);
    assert_eq!(
        create.created(&entry(), 80, fopen::DIRECT_IO),
        Delivery::Delivered
    );
    assert_eq!(s.kernel.reply(REQUEST_UNIQUE).0, 0);
    assert_eq!(plus.ok(), Delivery::Delivered);
    let (error, body) = s.kernel.reply(REQUEST_UNIQUE);
    assert_eq!((error, body.len()), (0, 2 * 160));

    // The kernel no longer waits for these: it took none, nor the references they hand over.
    let (lookup, create, plus) = hold_three(&s);
    s.kernel.stop_taking_replies();
    assert_eq!(lookup.entry(&entry()), Delivery::Lost);
    assert_eq!(
        create.created(&entry(), 80, fopen::DIRECT_IO),
        Delivery::Lost
    );
    assert_eq!(plus.ok(), Delivery::Lost);
    assert!(Delivery::Delivered.is_delivered());
    assert!(!Delivery::Lost.is_delivered());
    s.end();
}

#[test]
fn a_reply_dropped_unanswered_answers_eio() {
    let s = serve(46, &one_thread());
    assert_eq!(
        s.call(opcode::LOOKUP, 1, Args::new().name("dropped")),
        (errno(rustix::io::Errno::IO), vec![])
    );
    s.end();
}

#[test]
fn a_handler_that_panics_answers_eio_and_the_session_goes_on() {
    let s = serve(46, &one_thread());
    assert_eq!(
        s.call(opcode::LOOKUP, 1, Args::new().name("panic")),
        (errno(rustix::io::Errno::IO), vec![])
    );
    assert_eq!(
        s.call(opcode::UNLINK, 1, Args::new().name("x")),
        (0, vec![])
    );
    s.end();
}

#[test]
fn destroy_is_handed_to_the_filesystem_and_answered() {
    let s = serve(46, &one_thread());
    assert_eq!(s.call(opcode::DESTROY, 0, &Args::new()), (0, vec![]));
    assert_eq!(s.events()[1..], [Event::Destroy]);
    s.end();
}

/// Receives a notification: `unique` 0, the code in `error`; returns its code and body.
fn notification(kernel: &FakeKernel) -> (i32, Vec<u8>) {
    let msg = kernel.recv();
    assert_eq!(u32_at(&msg, 0) as usize, msg.len());
    assert_eq!(u64_at(&msg, 8), 0, "a notification has no unique");
    (i32_at(&msg, 4), msg[16..].to_vec())
}

#[test]
fn notifications_are_laid_out_as_the_header_says() {
    let s = serve(46, &one_thread());
    let c = &s.connection;
    c.inval_inode(5, 4096, -1).unwrap();
    let mut inode = Args::new();
    inode.u64(5).u64(4096).u64(u64::MAX);
    assert_eq!(notification(&s.kernel), (2, inode.0));

    c.inval_entry(1, OsStr::new("name")).unwrap();
    let mut entry = Args::new();
    entry.u64(1).u32(4).u32(0).bytes(b"name\0");
    assert_eq!(notification(&s.kernel), (3, entry.0));

    c.expire_entry(1, OsStr::new("name")).unwrap();
    let mut expire = Args::new();
    expire.u64(1).u32(4).u32(1).bytes(b"name\0");
    assert_eq!(notification(&s.kernel), (3, expire.0));

    c.delete(1, 5, OsStr::new("gone")).unwrap();
    let mut delete = Args::new();
    delete.u64(1).u64(5).u32(4).u32(0).bytes(b"gone\0");
    assert_eq!(notification(&s.kernel), (6, delete.0));

    c.inc_epoch().unwrap();
    assert_eq!(notification(&s.kernel), (8, vec![]));

    c.resend().unwrap();
    assert_eq!(notification(&s.kernel), (7, vec![]));
    s.end();
}

#[test]
fn notifications_a_kernel_does_not_know_are_refused_unsent() {
    let s = serve(38, &one_thread());
    let unsupported = |r: std::io::Result<()>| {
        assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::Unsupported);
    };
    unsupported(s.connection.inc_epoch());
    unsupported(s.connection.resend());
    let s37 = serve(37, &one_thread());
    unsupported(s37.connection.expire_entry(1, OsStr::new("name")));
    assert!(!s.kernel.pending());
    assert!(!s37.kernel.pending());
    s.end();
    s37.end();
}

#[test]
fn a_name_too_long_for_the_header_is_refused() {
    let s = serve(46, &one_thread());
    let long = OsStr::new(std::str::from_utf8(&[b'a'; 5000]).unwrap());
    assert!(s.connection.inval_entry(1, long).is_err());
    assert!(!s.kernel.pending());
    s.end();
}

#[test]
fn a_session_taken_over_serves_without_a_second_init() {
    let (kernel, session, _) = start(46, &one_thread());
    let bytes = session.negotiated().to_bytes();
    let fd: OwnedFd = session.into_fd().unwrap();
    // Another process would receive the descriptor and the bytes.
    let negotiated = Negotiated::from_bytes(&bytes).unwrap();
    let resumed = Session::resume(fd, negotiated, &one_thread());
    let events = Arc::new(Mutex::new(Vec::new()));
    let (tx, _held) = channel();
    let running = resumed
        .spawn(Canned {
            events: events.clone(),
            held: Mutex::new(tx),
            connection: Arc::new(Mutex::new(None)),
        })
        .unwrap();
    kernel.send(&request(opcode::LOOKUP, 1, Args::new().name("file")));
    assert_eq!(kernel.reply(REQUEST_UNIQUE), (0, entry_bytes()));
    assert_eq!(events.lock().unwrap()[0], Event::Init(46));
    drop(kernel);
    join(running).unwrap();
}

/// A filesystem that serves only FORGET, which it records: every other operation is the
/// trait's default.
struct Bare {
    forgets: Arc<Mutex<Vec<(u64, u64)>>>,
}

impl Filesystem for Bare {
    fn forget(&self, _: &Context<'_>, ino: u64, nlookup: u64) {
        self.forgets.lock().unwrap().push((ino, nlookup));
    }
}

/// The arguments `fixed` (zeros of the structure's size), then each of `names` with its NUL.
fn args(fixed: usize, names: &[&str]) -> Args {
    let mut a = Args::new();
    a.bytes(&vec![0; fixed]);
    for name in names {
        a.name(name);
    }
    a
}

#[test]
fn every_operation_a_filesystem_leaves_out_answers_enosys_and_link_eperm() {
    let (kernel, session, _) = start(46, &one_thread());
    let forgets = Arc::new(Mutex::new(Vec::new()));
    let running = session
        .spawn(Bare {
            forgets: forgets.clone(),
        })
        .unwrap();
    let enosys = (errno(rustix::io::Errno::NOSYS), vec![]);
    for (opcode, args) in [
        (opcode::LOOKUP, args(0, &["a"])),
        (opcode::GETATTR, args(16, &[])),
        (opcode::SETATTR, args(88, &[])),
        (opcode::READLINK, args(0, &[])),
        (opcode::SYMLINK, args(0, &["link", "target"])),
        (opcode::MKNOD, args(16, &["node"])),
        (opcode::MKDIR, args(8, &["dir"])),
        (opcode::UNLINK, args(0, &["a"])),
        (opcode::RMDIR, args(0, &["dir"])),
        (opcode::RENAME, args(8, &["a", "b"])),
        (opcode::OPEN, args(8, &[])),
        (opcode::READ, args(40, &[])),
        (opcode::WRITE, args(40, &[])),
        (opcode::STATFS, args(0, &[])),
        (opcode::RELEASE, args(24, &[])),
        (opcode::FSYNC, args(16, &[])),
        (opcode::SETXATTR, args(16, &["user.a"])),
        (opcode::GETXATTR, args(8, &["user.a"])),
        (opcode::LISTXATTR, args(8, &[])),
        (opcode::REMOVEXATTR, args(0, &["user.a"])),
        (opcode::FLUSH, args(24, &[])),
        (opcode::OPENDIR, args(8, &[])),
        (opcode::READDIR, args(40, &[])),
        (opcode::READDIRPLUS, args(40, &[])),
        (opcode::RELEASEDIR, args(24, &[])),
        (opcode::FSYNCDIR, args(16, &[])),
        (opcode::ACCESS, args(8, &[])),
        (opcode::CREATE, args(16, &["new"])),
        (opcode::FALLOCATE, args(32, &[])),
        (opcode::LSEEK, args(24, &[])),
        (opcode::COPY_FILE_RANGE, args(56, &[])),
    ] {
        kernel.send(&request(opcode, 2, &args));
        assert_eq!(kernel.reply(REQUEST_UNIQUE), enosys, "opcode {opcode}");
    }
    kernel.send(&request(opcode::LINK, 1, &args(8, &["again"])));
    assert_eq!(
        kernel.reply(REQUEST_UNIQUE),
        (errno(rustix::io::Errno::PERM), vec![])
    );
    // A batch of forgets is one forget each; the reply after it says it was handled.
    kernel.send(&request(
        opcode::BATCH_FORGET,
        0,
        Args::new().u32(2).u32(0).u64(6).u64(1).u64(7).u64(3),
    ));
    kernel.send(&request(opcode::STATFS, 1, &Args::new()));
    assert_eq!(kernel.reply(REQUEST_UNIQUE), enosys);
    assert_eq!(*forgets.lock().unwrap(), [(6, 1), (7, 3)]);
    drop(kernel);
    join(running).unwrap();
}

/// A filesystem that admits the requests of one user only, and records whom it was asked
/// about and what it forgot: every operation but FORGET is the trait's default.
struct Gated {
    admitted: u32,
    asked: Arc<Mutex<Vec<u32>>>,
    forgets: Arc<Mutex<Vec<(u64, u64)>>>,
}

impl Filesystem for Gated {
    fn admits(&self, ctx: &Context<'_>) -> bool {
        self.asked.lock().unwrap().push(ctx.uid);
        ctx.uid == self.admitted
    }

    fn forget(&self, _: &Context<'_>, ino: u64, nlookup: u64) {
        self.forgets.lock().unwrap().push((ino, nlookup));
    }
}

/// A session after INIT at 7.46 serving a [`Gated`] that admits `admitted`; the fake kernel
/// asks as user 1000.
fn gated(admitted: u32) -> (FakeKernel, urd_fuse::Running, Gated) {
    let (kernel, session, _) = start(46, &one_thread());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let forgets = Arc::new(Mutex::new(Vec::new()));
    let seen = Gated {
        admitted,
        asked: asked.clone(),
        forgets: forgets.clone(),
    };
    let running = session
        .spawn(Gated {
            admitted,
            asked,
            forgets,
        })
        .unwrap();
    (kernel, running, seen)
}

#[test]
fn a_request_of_a_user_the_filesystem_admits_reaches_its_method() {
    let (kernel, running, seen) = gated(1000);
    kernel.send(&request(opcode::LOOKUP, 1, &args(0, &["a"])));
    assert_eq!(
        kernel.reply(REQUEST_UNIQUE),
        (errno(rustix::io::Errno::NOSYS), vec![]),
        "admitted, the lookup reaches the trait's default"
    );
    assert_eq!(*seen.asked.lock().unwrap(), [1000]);
    drop(kernel);
    join(running).unwrap();
}

#[test]
fn a_request_of_a_user_the_filesystem_refuses_is_eacces_but_what_gives_back_is_served() {
    let (kernel, running, seen) = gated(0);
    let eacces = (errno(rustix::io::Errno::ACCESS), vec![]);
    for (opcode, args) in [
        (opcode::LOOKUP, args(0, &["a"])),
        (opcode::GETATTR, args(16, &[])),
        (opcode::OPEN, args(8, &[])),
        (opcode::READ, args(40, &[])),
        (opcode::OPENDIR, args(8, &[])),
        (opcode::STATFS, args(0, &[])),
        (opcode::FLUSH, args(24, &[])),
    ] {
        kernel.send(&request(opcode, 2, &args));
        assert_eq!(kernel.reply(REQUEST_UNIQUE), eacces, "opcode {opcode}");
    }
    let asked = seen.asked.lock().unwrap().len();
    assert_eq!(asked, 7, "each of those was asked about");
    // What gives back what the kernel holds is served whoever asks, without asking.
    let enosys = (errno(rustix::io::Errno::NOSYS), vec![]);
    for (opcode, args) in [
        (opcode::RELEASE, args(24, &[])),
        (opcode::RELEASEDIR, args(24, &[])),
    ] {
        kernel.send(&request(opcode, 2, &args));
        assert_eq!(kernel.reply(REQUEST_UNIQUE), enosys, "opcode {opcode}");
    }
    kernel.send(&request(opcode::FORGET, 6, Args::new().u64(2)));
    kernel.send(&request(
        opcode::BATCH_FORGET,
        0,
        Args::new().u32(1).u32(0).u64(7).u64(3),
    ));
    // A request answered after them says they were handled.
    kernel.send(&request(opcode::STATFS, 1, &Args::new()));
    assert_eq!(kernel.reply(REQUEST_UNIQUE), eacces);
    assert_eq!(*seen.forgets.lock().unwrap(), [(6, 2), (7, 3)]);
    assert_eq!(
        seen.asked.lock().unwrap().len(),
        asked + 1,
        "only the last STATFS was asked about"
    );
    drop(kernel);
    join(running).unwrap();
}

#[test]
fn an_errno_is_its_number_and_anything_not_positive_is_eio() {
    assert_eq!(Errno::ENOENT.raw(), 2);
    assert_eq!(Errno::EIO.raw(), 5);
    assert_eq!(Errno::from_raw(1), Errno::EPERM);
    assert_eq!(Errno::from_raw(2), Errno::ENOENT);
    assert_eq!(Errno::from_raw(0), Errno::EIO);
    assert_eq!(Errno::from_raw(-2), Errno::EIO);
    assert_eq!(
        Errno::from(std::io::Error::from_raw_os_error(13)),
        Errno::EACCES
    );
    assert_eq!(Errno::from(std::io::Error::other("no number")), Errno::EIO);
    assert_eq!(
        Errno::ENOENT.to_string(),
        std::io::Error::from_raw_os_error(2).to_string()
    );
}

#[test]
fn the_default_configuration_asks_for_its_features_and_counts_its_threads() {
    assert_eq!(
        Config::DEFAULT_FLAGS,
        f::ASYNC_READ
            | f::BIG_WRITES
            | f::PARALLEL_DIROPS
            | f::MAX_PAGES
            | f::CACHE_SYMLINKS
            | f::SETXATTR_EXT
            | f::INIT_EXT
    );
    let three = Config {
        threads: std::num::NonZeroUsize::new(3),
        ..Config::default()
    };
    assert_eq!(three.worker_threads(), 3);
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    assert_eq!(Config::default().worker_threads(), cpus);
}

#[test]
fn passthrough_needs_its_flag_and_a_stack_depth_and_a_buffer_holds_the_largest_request() {
    let agreed = Negotiated {
        flags: f::PASSTHROUGH,
        max_stack_depth: 1,
        ..Negotiated::default()
    };
    assert!(agreed.passthrough());
    assert!(
        !Negotiated {
            max_stack_depth: 0,
            ..agreed
        }
        .passthrough()
    );
    assert!(!Negotiated { flags: 0, ..agreed }.passthrough());
    // The largest write, or the largest extended attribute (64 KiB) with its name, and a
    // page for the headers.
    let buffer = |max_write| {
        Negotiated {
            max_write,
            ..Negotiated::default()
        }
        .buffer_size()
    };
    assert_eq!(buffer(4096), (1 << 16) + 4096);
    assert_eq!(buffer(1 << 20), (1 << 20) + 4096);
    let e = Negotiated::from_bytes(&[]).unwrap_err();
    assert_eq!(
        e.to_string(),
        "the bytes of an INIT agreement have no bytes"
    );
}

#[test]
fn init_is_agreed_in_major_version_7_answered_with_ours_above_and_refused_below() {
    #[allow(clippy::cast_possible_truncation, reason = "the two halves")]
    let init = |major, minor, flags: u64| abi::InitIn {
        major,
        minor,
        max_readahead: 0x2_0000,
        flags: flags as u32,
        flags2: (flags >> 32) as u32,
        unused: [0; 11],
    };
    let config = Config::default();
    assert!(matches!(
        negotiate(&init(7, 46, offered(46)), &config),
        InitAnswer::Agreed { .. }
    ));
    assert!(matches!(
        negotiate(&init(8, 0, 0), &config),
        InitAnswer::Downgrade { .. }
    ));
    assert_eq!(
        negotiate(&init(6, 46, offered(46)), &config),
        InitAnswer::Refused {
            major: 6,
            minor: 46
        }
    );
    // Without INIT_EXT, the second word is not the kernel's: nothing of it is offered.
    let without_ext = abi::InitIn {
        flags2: u32::MAX,
        ..init(7, 46, offered(46) & !f::INIT_EXT)
    };
    let InitAnswer::Agreed { negotiated, .. } = negotiate(&without_ext, &config) else {
        panic!("not agreed");
    };
    assert_eq!(negotiated.offered >> 32, 0);
    // The reply's size for the kernel's version: 8 bytes before 7.5, 24 before 7.23.
    assert_eq!([4, 5, 22, 23, 46].map(init_out_size), [8, 24, 24, 64, 64]);
}

#[test]
fn the_type_of_a_node_is_read_from_its_mode() {
    for (mode, kind) in [
        (0o010_644, FileType::Fifo),
        (0o020_644, FileType::CharDevice),
        (0o040_755, FileType::Directory),
        (0o060_660, FileType::BlockDevice),
        (0o100_644, FileType::RegularFile),
        (0o120_777, FileType::Symlink),
        (0o140_755, FileType::Socket),
    ] {
        assert_eq!(FileType::from_mode(mode), Some(kind), "{mode:o}");
    }
    assert_eq!(FileType::from_mode(0o644), None);
    assert_eq!(FileType::from_mode(0o170_644), None);
}

#[test]
fn the_longest_name_the_header_carries_and_an_epoch_from_7_44_are_sent() {
    let s = serve(44, &one_thread());
    let longest = "a".repeat(1024);
    s.connection.inval_entry(1, OsStr::new(&longest)).unwrap();
    let mut entry = Args::new();
    entry.u64(1).u32(1024).u32(0).name(&longest);
    assert_eq!(notification(&s.kernel), (3, entry.0));
    s.connection.inc_epoch().unwrap();
    assert_eq!(notification(&s.kernel), (8, vec![]));
    // A device that takes no more messages: its error is the caller's.
    s.kernel.stop_taking_replies();
    assert!(s.connection.inval_inode(5, 0, 0).is_err());
    s.end();
}

#[test]
fn backing_files_are_registered_and_closed_through_the_device_whose_errors_come_back() {
    let s = serve(46, &one_thread().with(f::PASSTHROUGH));
    let file = rustix::fs::open(
        "/dev/null",
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    // The fake device, a socket, has none of the ioctls of /dev/fuse.
    let enotty = Some(rustix::io::Errno::NOTTY.raw_os_error());
    let e = s.connection.open_backing(file.as_fd()).unwrap_err();
    assert_eq!(e.raw_os_error(), enotty, "{e}");
    let e = s
        .connection
        .close_backing(BackingId::from_raw(5))
        .unwrap_err();
    assert_eq!(e.raw_os_error(), enotty, "{e}");
    s.end();
}

#[test]
fn a_session_run_serves_until_its_connection_ends() {
    let (kernel, session, _) = start(46, &one_thread());
    let (tx, _held) = channel();
    let fs = Canned {
        events: Arc::new(Mutex::new(Vec::new())),
        held: Mutex::new(tx),
        connection: Arc::new(Mutex::new(None)),
    };
    let (done, ended) = channel();
    std::thread::spawn(move || done.send(session.run(fs)).unwrap());
    kernel.send(&request(opcode::LOOKUP, 1, Args::new().name("file")));
    assert_eq!(kernel.reply(REQUEST_UNIQUE), (0, entry_bytes()));
    drop(kernel);
    ended.recv_timeout(DEADLINE).unwrap().unwrap();
}

#[test]
fn a_device_that_fails_to_read_ends_the_session_with_its_error() {
    // A descriptor open only for writing can't be read: EBADF, which is no end of the
    // connection, unlike ENODEV.
    let fd = rustix::fs::open(
        "/dev/null",
        rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    let negotiated = Negotiated {
        major: 7,
        minor: 46,
        ..Negotiated::default()
    };
    let running = Session::resume(fd, negotiated, &one_thread())
        .spawn(Bare {
            forgets: Arc::new(Mutex::new(Vec::new())),
        })
        .unwrap();
    let e = join(running).unwrap_err();
    assert_eq!(
        e.raw_os_error(),
        Some(rustix::io::Errno::BADF.raw_os_error()),
        "{e}"
    );
}
