//! The helper on the real system, run in the test's process as the test's user (never
//! root): every check that comes before a mount runs against real folders, links and files
//! under the build's folder for tests, through the protocol, over a pair of sockets. As
//! the user may not mount, a request that passes every check fails at the mount call with
//! `EPERM`, which shows the checks let it through.
//!
//! Run as root, the tests are skipped: the helper refuses root callers.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "tests and their helpers, which may panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests use real files, sockets and threads, as the helper does"
)]

use std::fs;
use std::io::{Read as _, Write as _};
use std::os::fd::AsFd;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use urd_privhelper::client::{Client, Error};
use urd_privhelper::linux::LinuxSystem;
use urd_privhelper::policy::{Helper, Limits};
use urd_privhelper::protocol::{
    CheckedPath, PathError, Refusal, Request, Response, VERSION, frame,
};
use urd_privhelper::server::{Log, Server, ServerLimits, peer};

/// A folder of its own for each test, under the build's folder for tests.
fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("privhelper-local")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

/// The lines the server logged.
type Lines = Arc<Mutex<Vec<String>>>;

struct Served {
    client: Client,
    lines: Lines,
    thread: JoinHandle<()>,
}

/// A server of the real system as this user, serving one connection, and its client.
fn serve_with(limits: ServerLimits) -> Served {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let lines = Lines::default();
    let sink = lines.clone();
    let log: Log = Box::new(move |line| sink.lock().unwrap().push(line.to_owned()));
    let helper = Helper::new(LinuxSystem::new(None).unwrap(), Limits::default());
    let server = Server::new(helper, limits, log);
    let thread = std::thread::spawn(move || {
        let caller = peer(&theirs).unwrap();
        server.handle(&theirs, caller);
    });
    Served {
        client: Client::from_stream(ours),
        lines,
        thread,
    }
}

fn serve() -> Served {
    serve_with(ServerLimits::default())
}

fn refusal<T: std::fmt::Debug>(result: Result<T, Error>) -> Refusal {
    match result {
        Err(Error::Refused { reason, .. }) => reason,
        other => panic!("not a refusal: {other:?}"),
    }
}

fn errno<T: std::fmt::Debug>(result: Result<T, Error>) -> i32 {
    match result {
        Err(Error::Failed { errno, .. }) => errno,
        other => panic!("not a failed call: {other:?}"),
    }
}

const EPERM: i32 = 1;
const ENOENT: i32 = 2;

#[test]
fn mount_points_are_checked_on_the_real_system() {
    if is_root() {
        return;
    }
    let dir = scratch("mount-points");
    let empty = dir.join("empty");
    fs::create_dir(&empty).unwrap();
    let full = dir.join("full");
    fs::create_dir(&full).unwrap();
    fs::write(full.join("f"), b"x").unwrap();
    let file = dir.join("file");
    fs::write(&file, b"x").unwrap();
    symlink(&empty, dir.join("link")).unwrap();
    fs::create_dir(dir.join("real")).unwrap();
    fs::create_dir(dir.join("real/inner")).unwrap();
    symlink(dir.join("real"), dir.join("via")).unwrap();

    let mut s = serve();
    let c = &mut s.client;
    assert_eq!(refusal(c.mount_fuse(&dir.join("link"))), Refusal::Link);
    assert_eq!(refusal(c.mount_fuse(&dir.join("via/inner"))), Refusal::Link);
    // A folder that holds files passes every check, as an empty one does: the mount itself
    // needs root.
    assert_eq!(errno(c.mount_fuse(&full)), EPERM);
    // allow-root is the administrator's to allow, and isn't here.
    assert_eq!(
        refusal(c.mount_fuse_allow_root(&empty)),
        Refusal::AllowRoot
    );
    assert_eq!(refusal(c.mount_fuse(&file)), Refusal::NotDirectory);
    assert_eq!(
        refusal(c.mount_fuse(&file.join("x"))),
        Refusal::NotDirectory
    );
    // Root's.
    assert_eq!(refusal(c.mount_fuse(Path::new("/home"))), Refusal::NotOwner);
    // This user's own folders in the system's trees.
    let own_proc = format!("/proc/{}", std::process::id());
    assert_eq!(
        refusal(c.mount_fuse(Path::new(&own_proc))),
        Refusal::Forbidden
    );
    assert_eq!(
        refusal(c.mount_fuse(Path::new("/dev/shm/x"))),
        Refusal::Forbidden
    );
    assert_eq!(
        refusal(c.mount_fuse(Path::new("/etc/x"))),
        Refusal::Forbidden
    );
    // The path a server can't take is refused before asking.
    assert!(matches!(
        c.mount_fuse(Path::new("relative")),
        Err(Error::Path(PathError::Relative))
    ));
    assert!(matches!(
        c.mount_fuse(&dir.join("..").join("x")),
        Err(Error::Path(PathError::Dot))
    ));
    assert_eq!(errno(c.mount_fuse(&dir.join("missing"))), ENOENT);
    // Every check passes: the mount itself needs root.
    assert_eq!(errno(c.mount_fuse(&empty)), EPERM);
    drop(s.client);
    s.thread.join().unwrap();
    let lines = s.lines.lock().unwrap();
    assert!(lines.len() >= 11, "{lines:?}");
    let uid = rustix::process::getuid().as_raw();
    assert!(
        lines.iter().any(|l| l.contains(&format!("uid={uid}"))
            && l.contains("verb=mount-fuse")
            && l.contains("refused=link")),
        "{lines:?}"
    );
}

#[test]
fn unmounts_and_bind_targets_must_be_the_helper_s_mounts() {
    if is_root() {
        return;
    }
    let dir = scratch("unmount");
    let src = dir.join("src");
    fs::create_dir(&src).unwrap();
    let target = dir.join("target");
    fs::create_dir(&target).unwrap();
    let mut s = serve();
    let c = &mut s.client;
    assert_eq!(refusal(c.unmount(&dir)), Refusal::NotMountRoot);
    assert_eq!(
        refusal(c.unmount(Path::new("/proc"))),
        Refusal::NotHelperMount
    );
    assert_eq!(refusal(c.bind(&src, &target)), Refusal::NotHelperMount);
    assert_eq!(
        refusal(c.bind(Path::new("/etc/x"), &target)),
        Refusal::Forbidden
    );
}

#[test]
fn backing_files_need_a_mount_of_the_connection() {
    if is_root() {
        return;
    }
    let dir = scratch("backing");
    let file = fs::File::create(dir.join("f")).unwrap();
    let mut s = serve();
    let c = &mut s.client;
    assert_eq!(
        refusal(c.backing_open(7, file.as_fd())),
        Refusal::UnknownHandle
    );
    assert_eq!(refusal(c.backing_close(7, 1)), Refusal::UnknownHandle);
}

#[test]
fn nfs_ports_are_checked_on_the_real_system() {
    if is_root() {
        return;
    }
    let dir = scratch("nfs");
    let empty = dir.join("empty");
    fs::create_dir(&empty).unwrap();
    symlink(&empty, dir.join("link")).unwrap();
    let mut s = serve();
    let c = &mut s.client;
    assert_eq!(refusal(c.mount_nfs(80, &empty)), Refusal::Port);
    // A port nothing listens on (any more).
    let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = gone.local_addr().unwrap().port();
    drop(gone);
    assert_eq!(refusal(c.mount_nfs(port, &empty)), Refusal::Port);
    // This user's own listener, on the loopback: the port passes.
    let mine = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = mine.local_addr().unwrap().port();
    assert_eq!(refusal(c.mount_nfs(port, &dir.join("link"))), Refusal::Link);
    assert_eq!(errno(c.mount_nfs(port, &empty)), EPERM);
    // On every address, too.
    let any = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let port = any.local_addr().unwrap().port();
    assert_eq!(errno(c.mount_nfs(port, &empty)), EPERM);
}

fn send_with_fds(stream: &UnixStream, bytes: &[u8], fds: &[std::os::fd::BorrowedFd<'_>]) {
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
    use std::mem::MaybeUninit;
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() {
        assert!(control.push(SendAncillaryMessage::ScmRights(fds)));
    }
    let n = sendmsg(
        stream,
        &[std::io::IoSlice::new(bytes)],
        &mut control,
        SendFlags::empty(),
    )
    .unwrap();
    assert_eq!(n, bytes.len());
}

/// A server on a fresh pair, with the raw stream of its client.
fn raw_pair(limits: ServerLimits) -> (UnixStream, JoinHandle<()>, Lines) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let lines = Lines::default();
    let sink = lines.clone();
    let log: Log = Box::new(move |line| sink.lock().unwrap().push(line.to_owned()));
    let helper = Helper::new(LinuxSystem::new(None).unwrap(), Limits::default());
    let server = Server::new(helper, limits, log);
    let thread = std::thread::spawn(move || {
        let caller = peer(&theirs).unwrap();
        server.handle(&theirs, caller);
    });
    (ours, thread, lines)
}

/// Every response the server sent on `stream` until it closed it.
fn responses(stream: &UnixStream) -> Vec<Response> {
    let mut back = Vec::new();
    let mut r = stream;
    r.read_to_end(&mut back).unwrap();
    let mut out = Vec::new();
    let mut rest = &back[..];
    while rest.len() >= 4 {
        let n = usize::try_from(u32::from_le_bytes(rest[..4].try_into().unwrap())).unwrap();
        out.push(Response::decode(&rest[4..4 + n]).unwrap());
        rest = &rest[4 + n..];
    }
    assert_eq!(rest, [0u8; 0]);
    out
}

fn malformed(responses: &[Response]) -> bool {
    matches!(responses, [Response::Malformed { .. }])
}

#[test]
fn what_is_not_a_request_ends_the_connection() {
    if is_root() {
        return;
    }
    let dir = scratch("malformed");
    let file = fs::File::create(dir.join("f")).unwrap();
    let unmount = frame(&Request::Unmount.encode());
    let mount = frame(
        &Request::MountFuse {
            mountpoint: CheckedPath::new(b"/x").unwrap(),
            allow_root: false,
        }
        .encode(),
    );
    let cases: Vec<(&str, Vec<u8>, usize)> = vec![
        ("another version", frame(&[VERSION + 1, 6]), 0),
        ("an unknown verb", frame(&[VERSION, 99]), 0),
        ("a frame too long", u32::MAX.to_le_bytes().to_vec(), 0),
        (
            "a frame too short",
            1u32.to_le_bytes()
                .iter()
                .copied()
                .chain([VERSION])
                .collect(),
            0,
        ),
        ("a missing descriptor", unmount.clone(), 0),
        ("a descriptor too many", mount, 1),
        ("two descriptors", unmount, 2),
    ];
    for (what, bytes, fds) in cases {
        let (stream, thread, lines) = raw_pair(ServerLimits::default());
        let fds: Vec<_> = (0..fds).map(|_| file.as_fd()).collect();
        send_with_fds(&stream, &bytes, &fds);
        // A request after it is never read.
        let _ = (&stream).write_all(&frame(&Request::Unmount.encode()));
        assert!(malformed(&responses(&stream)), "{what}");
        thread.join().unwrap();
        assert!(
            lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("malformed")),
            "{what}"
        );
    }
}

#[test]
fn a_request_cut_short_ends_the_connection() {
    if is_root() {
        return;
    }
    // Half a request, then nothing: the server gives up after its time.
    let limits = ServerLimits {
        request_time: Duration::from_millis(200),
        ..ServerLimits::default()
    };
    let (stream, thread, _) = raw_pair(limits);
    (&stream).write_all(&[10, 0]).unwrap();
    let mut back = Vec::new();
    (&stream).read_to_end(&mut back).unwrap();
    assert!(back.is_empty() || Response::decode(&back[4..]).is_ok());
    thread.join().unwrap();
    // A client that goes away in the middle of a request.
    let (stream, thread, _) = raw_pair(ServerLimits::default());
    (&stream).write_all(&[10, 0, 0, 0, VERSION]).unwrap();
    drop(stream);
    thread.join().unwrap();
}

#[test]
fn connections_per_user_are_limited() {
    if is_root() {
        return;
    }
    let limits = ServerLimits {
        connections_per_user: 1,
        ..ServerLimits::default()
    };
    let helper = Helper::new(LinuxSystem::new(None).unwrap(), Limits::default());
    let server = Server::new(helper, limits, Box::new(|_| {}));
    let (first, first_theirs) = UnixStream::pair().unwrap();
    server.spawn(first_theirs);
    let mut first = Client::from_stream(first);
    // The first is served.
    assert_eq!(
        refusal(first.unmount(Path::new("/proc"))),
        Refusal::NotHelperMount
    );
    // The second is refused while the first lasts.
    let (second, second_theirs) = UnixStream::pair().unwrap();
    server.spawn(second_theirs);
    let mut second = Client::from_stream(second);
    assert_eq!(refusal(second.unmount(Path::new("/proc"))), Refusal::Limit);
    drop(first);
    // Once it ends, another is served (the count drops when its thread ends).
    let mut answered = false;
    for _ in 0..100 {
        let (third, third_theirs) = UnixStream::pair().unwrap();
        server.spawn(third_theirs);
        let mut third = Client::from_stream(third);
        if refusal(third.unmount(Path::new("/proc"))) == Refusal::NotHelperMount {
            answered = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(answered);
}

#[test]
fn the_peer_is_the_user_that_connected() {
    let (a, _b) = UnixStream::pair().unwrap();
    let caller = peer(&a).unwrap();
    assert_eq!(caller.uid, rustix::process::getuid().as_raw());
    assert_eq!(caller.gid, rustix::process::getgid().as_raw());
    assert_eq!(caller.pid, i32::try_from(std::process::id()).unwrap());
}

#[test]
fn a_missing_helper_is_no_helper() {
    let dir = scratch("missing");
    let e = Client::connect_to(&dir.join("socket")).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn the_state_folder_must_be_the_helper_s_alone() {
    if is_root() {
        return;
    }
    let dir = scratch("state");
    let good = dir.join("good");
    fs::create_dir(&good).unwrap();
    fs::set_permissions(&good, fs::Permissions::from_mode(0o700)).unwrap();
    LinuxSystem::new(Some(&good)).unwrap();
    let open = dir.join("open");
    fs::create_dir(&open).unwrap();
    fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(LinuxSystem::new(Some(&open)).is_err());
    symlink(&good, dir.join("link")).unwrap();
    assert!(LinuxSystem::new(Some(&dir.join("link"))).is_err());
    assert!(LinuxSystem::new(Some(Path::new("/"))).is_err());
}
