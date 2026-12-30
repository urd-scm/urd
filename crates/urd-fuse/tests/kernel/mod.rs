//! The kernel's side, played by the tests: requests written byte for byte as the kernel
//! writes them (offsets from `<linux/fuse.h>`, not from the crate's structures), and a fake
//! device that a session reads requests from and writes replies to.

#![allow(dead_code, reason = "each test uses part of the helpers")]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::os::fd::OwnedFd;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use rustix::net::sockopt::{Timeout, set_socket_timeout};
use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};

/// The `unique` of every request these helpers build.
pub(crate) const REQUEST_UNIQUE: u64 = 0x1234_5678_9abc_def0;

/// How long a test waits for the session: it answers in microseconds, so only a session
/// that stopped answering makes a test wait this long, which then fails rather than hangs.
pub(crate) const DEADLINE: Duration = Duration::from_secs(10);

/// Runs `f` on a thread of its own and gives what it returns, or fails the test if it takes
/// longer than [`DEADLINE`] (the thread is left behind) or panics.
#[allow(
    clippy::disallowed_methods,
    reason = "the deadline of a test that runs the session's own blocking code"
)]
pub(crate) fn within_deadline<T: Send + 'static>(
    what: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(DEADLINE) {
        Ok(value) => value,
        Err(RecvTimeoutError::Timeout) => panic!("{what} took longer than {DEADLINE:?}"),
        Err(RecvTimeoutError::Disconnected) => panic!("{what} panicked"),
    }
}

/// The arguments of a request, built field by field in the host's byte order.
#[derive(Clone, Debug, Default)]
pub(crate) struct Args(pub(crate) Vec<u8>);

impl Args {
    pub(crate) fn new() -> Args {
        Args::default()
    }

    pub(crate) fn u16(&mut self, v: u16) -> &mut Args {
        self.0.extend_from_slice(&v.to_ne_bytes());
        self
    }

    pub(crate) fn u32(&mut self, v: u32) -> &mut Args {
        self.0.extend_from_slice(&v.to_ne_bytes());
        self
    }

    pub(crate) fn u64(&mut self, v: u64) -> &mut Args {
        self.0.extend_from_slice(&v.to_ne_bytes());
        self
    }

    pub(crate) fn bytes(&mut self, b: &[u8]) -> &mut Args {
        self.0.extend_from_slice(b);
        self
    }

    /// A name and its NUL.
    pub(crate) fn name(&mut self, name: &str) -> &mut Args {
        self.0.extend_from_slice(name.as_bytes());
        self.0.push(0);
        self
    }
}

/// The bytes of a request: `fuse_in_header` (len, opcode, unique, nodeid, uid 1000, gid
/// 100, pid 4242, no extensions) and the arguments.
pub(crate) fn request(opcode: u32, nodeid: u64, args: &Args) -> Vec<u8> {
    request_with_extensions(opcode, nodeid, args, &Args::new())
}

/// The bytes of a request with extensions after its arguments, padded to 8 bytes.
pub(crate) fn request_with_extensions(
    opcode: u32,
    nodeid: u64,
    args: &Args,
    ext: &Args,
) -> Vec<u8> {
    request_from(opcode, REQUEST_UNIQUE, nodeid, args, ext)
}

/// The bytes of a request with the given `unique`.
pub(crate) fn request_from(
    opcode: u32,
    unique: u64,
    nodeid: u64,
    args: &Args,
    ext: &Args,
) -> Vec<u8> {
    let mut ext = ext.0.clone();
    ext.resize(ext.len().next_multiple_of(8), 0);
    let len = 40 + args.0.len() + ext.len();
    let mut out = Args::new();
    out.u32(u32::try_from(len).unwrap()); // len
    out.u32(opcode); // opcode
    out.u64(unique); // unique
    out.u64(nodeid); // nodeid
    out.u32(1000).u32(100).u32(4242); // uid, gid, pid
    out.u16(u16::try_from(ext.len() / 8).unwrap()); // total_extlen
    out.u16(0); // padding
    out.bytes(&args.0).bytes(&ext);
    out.0
}

/// Reads a `u32` at `offset` of `bytes`.
pub(crate) fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// Reads a `u64` at `offset` of `bytes`.
pub(crate) fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_ne_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

/// Reads a `u16` at `offset` of `bytes`.
pub(crate) fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_ne_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

/// Reads an `i32` at `offset` of `bytes`.
pub(crate) fn i32_at(bytes: &[u8], offset: usize) -> i32 {
    i32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// A fake device: a pair of sockets that keep each message whole, as `/dev/fuse` keeps
/// each request and reply. The session gets one end; the test keeps the other, whose reads
/// fail once [`DEADLINE`] passes without a message.
pub(crate) struct FakeKernel {
    ours: OwnedFd,
}

impl FakeKernel {
    /// The kernel's end, and the end to give the session.
    pub(crate) fn new() -> (FakeKernel, OwnedFd) {
        let (ours, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        set_socket_timeout(&ours, Timeout::Recv, Some(DEADLINE)).unwrap();
        (FakeKernel { ours }, theirs)
    }

    /// Sends a request.
    pub(crate) fn send(&self, bytes: &[u8]) {
        let n = rustix::io::write(&self.ours, bytes).unwrap();
        assert_eq!(n, bytes.len());
    }

    /// Receives one message (a reply or a notification), whole; fails the test if none
    /// comes within [`DEADLINE`].
    pub(crate) fn recv(&self) -> Vec<u8> {
        let mut buf = vec![0; 1 << 20];
        let n = rustix::io::read(&self.ours, &mut buf)
            .unwrap_or_else(|e| panic!("no message from the session within {DEADLINE:?}: {e}"));
        buf.truncate(n);
        buf
    }

    /// Receives a reply, checks its header (`len` the bytes received, `unique` the given
    /// one), and returns its error and its body.
    pub(crate) fn reply(&self, unique: u64) -> (i32, Vec<u8>) {
        let msg = self.recv();
        assert!(msg.len() >= 16, "a reply of {} bytes", msg.len());
        assert_eq!(
            u32_at(&msg, 0) as usize,
            msg.len(),
            "the length in the header"
        );
        assert_eq!(u64_at(&msg, 8), unique, "the unique in the header");
        (i32_at(&msg, 4), msg[16..].to_vec())
    }

    /// Takes no more replies, as a kernel that no longer waits for them: writing one then
    /// fails. (`/dev/fuse` fails such a write with `ENOENT`; a socket, with `EPIPE`.)
    pub(crate) fn stop_taking_replies(&self) {
        rustix::net::shutdown(&self.ours, rustix::net::Shutdown::Read).unwrap();
    }

    /// Whether a message is waiting, without waiting for one.
    pub(crate) fn pending(&self) -> bool {
        let mut buf = [0u8; 1];
        match rustix::net::recv(
            &self.ours,
            &mut buf,
            rustix::net::RecvFlags::PEEK | rustix::net::RecvFlags::DONTWAIT,
        ) {
            Ok(_) => true,
            Err(e) if e == rustix::io::Errno::AGAIN => false,
            Err(e) => panic!("{e}"),
        }
    }
}
