//! The helper as it runs: as root, started by systemd on its socket, asked by this test as
//! a user of the group `urd`. In CI (Linux) the job installs the units, then runs these
//! tests as the runner's user with `URD_PRIVHELPER_TESTS=required`, which makes a missing
//! helper a failure; elsewhere they are skipped, with the reason printed.
//!
//! Each test mounts FUSE through the helper in a folder of its own and serves the mount
//! with `urd-fuse`: a root folder holding a file `f` and a folder `d`.
//!
//! What the job's environment adds:
//!
//! - `URD_PRIVHELPER_SOCKET`: the helper's socket, if not the default.
//! - `URD_PRIVHELPER_TEST_DIR`: where the tests make their folders (one every user can
//!   reach, for the test that runs a process as another user).
//! - `URD_PRIVHELPER_OTHER_USER`: another user of the group `urd`, whom `sudo -n -u` runs
//!   this program as, to check the helper refuses them this user's mounts; root is run
//!   through `sudo -n` too.
//! - `URD_PRIVHELPER_RESTART`: a command that restarts the helper, to check it remembers
//!   its mounts.
//! - `URD_PRIVHELPER_UNFSD`: an NFS server (`unfsd` of unfs3) to run as this user and mount.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests and their helpers, which may panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests use real mounts, files, threads and processes"
)]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::fd::AsFd;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use urd_fuse::abi::{ROOT_ID, init_flags};
use urd_fuse::init::Config;
use urd_fuse::reply::{
    Attr, Entry, FileType, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen,
};
use urd_fuse::request::{Open, Read, Release};
use urd_fuse::{BackingId, Context, Errno, Filesystem, Running, Session};
use urd_privhelper::client::{Client, Error, SOCKET, SOCKET_VAR};
use urd_privhelper::mountinfo::{MountEntry, parse};
use urd_privhelper::protocol::Refusal;

fn required() -> bool {
    std::env::var_os("URD_PRIVHELPER_TESTS").is_some_and(|v| v == "required")
}

fn socket() -> PathBuf {
    std::env::var_os(SOCKET_VAR).map_or_else(|| PathBuf::from(SOCKET), PathBuf::from)
}

/// A connection to the helper, or `None` (printing why) if none answers and none is
/// required.
fn client() -> Option<Client> {
    match Client::connect_to(&socket()) {
        Ok(c) => Some(c),
        Err(e) => {
            assert!(
                !required(),
                "the helper is required, but {} doesn't answer: {e}",
                socket().display()
            );
            eprintln!("skipped: no helper at {}: {e}", socket().display());
            None
        }
    }
}

/// A folder of its own for each test.
fn scratch(name: &str) -> PathBuf {
    let base = std::env::var_os("URD_PRIVHELPER_TEST_DIR").map_or_else(
        || Path::new(env!("CARGO_TARGET_TMPDIR")).join("privhelper-root"),
        PathBuf::from,
    );
    let dir = base.join(name);
    if dir.exists() {
        // What a failed run left, mounts included (unmounted through the helper first).
        if let Some(mut c) = client() {
            for sub in ["mnt", "mnt/d"] {
                let _ = c.unmount(&dir.join(sub));
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

fn gid() -> u32 {
    rustix::process::getgid().as_raw()
}

/// The mount at `path` in this process's table, the last made there.
fn mount_at(path: &Path) -> Option<MountEntry> {
    use std::os::unix::ffi::OsStrExt;
    let table = fs::read("/proc/self/mountinfo").unwrap();
    parse(&table)
        .unwrap()
        .into_iter()
        .rev()
        .find(|m| m.mount_point == path.as_os_str().as_bytes())
}

/// What the test filesystem serves from: the content read through the daemon, and the
/// backing id an open of `f` answers with.
#[derive(Default)]
struct Shared {
    backing: Option<u32>,
}

const F: u64 = 2;
const D: u64 = 3;
const THROUGH_THE_DAEMON: &[u8] = b"read through the daemon\n";

struct TestFs {
    shared: Arc<Mutex<Shared>>,
}

fn attr(ino: u64) -> Attr {
    let (mode, size, nlink) = match ino {
        ROOT_ID | D => (libc_mode::DIR | 0o755, 0, 2),
        _ => (libc_mode::FILE | 0o644, 64, 1),
    };
    Attr {
        ino,
        size,
        blocks: size.div_ceil(512),
        mode,
        nlink,
        uid: uid(),
        gid: gid(),
        blksize: 4096,
        ..Attr::default()
    }
}

/// The type bits of a mode.
mod libc_mode {
    pub(crate) const DIR: u32 = 0o040_000;
    pub(crate) const FILE: u32 = 0o100_000;
}

impl Filesystem for TestFs {
    fn lookup(&self, _: &Context<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let ino = match (parent, name.to_str()) {
            (ROOT_ID, Some("f")) => F,
            (ROOT_ID, Some("d")) => D,
            _ => return reply.error(Errno::ENOENT),
        };
        let _ = reply.entry(&Entry {
            ino,
            attr: attr(ino),
            entry_ttl: Duration::from_secs(1),
            attr_ttl: Duration::from_secs(1),
            ..Entry::default()
        });
    }

    fn getattr(&self, _: &Context<'_>, ino: u64, _: Option<u64>, reply: ReplyAttr) {
        reply.attr(&attr(ino), Duration::from_secs(1));
    }

    fn open(&self, _: &Context<'_>, ino: u64, _: &Open, reply: ReplyOpen) {
        if ino != F {
            return reply.error(Errno::EISDIR);
        }
        match self.shared.lock().unwrap().backing {
            Some(id) => reply.passthrough(1, 0, &BackingId::from_raw(id)),
            None => reply.opened(1, 0),
        }
    }

    fn read(&self, _: &Context<'_>, _: u64, args: &Read, reply: ReplyData) {
        let start = usize::try_from(args.offset)
            .unwrap_or(usize::MAX)
            .min(THROUGH_THE_DAEMON.len());
        reply.data(&THROUGH_THE_DAEMON[start..]);
    }

    fn release(&self, _: &Context<'_>, _: u64, _: &Release, reply: ReplyEmpty) {
        reply.ok();
    }

    fn opendir(&self, _: &Context<'_>, _: u64, _: &Open, reply: ReplyOpen) {
        reply.opened(0, 0);
    }

    fn readdir(&self, _: &Context<'_>, ino: u64, args: &Read, mut reply: ReplyDirectory) {
        let mut entries = vec![
            (ino, FileType::Directory, "."),
            (ROOT_ID, FileType::Directory, ".."),
        ];
        if ino == ROOT_ID {
            entries.push((F, FileType::RegularFile, "f"));
            entries.push((D, FileType::Directory, "d"));
        }
        for (i, (ino, kind, name)) in entries.into_iter().enumerate() {
            let next = u64::try_from(i).unwrap() + 1;
            if next > args.offset && !reply.push(ino, next, kind, OsStr::new(name)) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _: &Context<'_>, _: u64, _: &Release, reply: ReplyEmpty) {
        reply.ok();
    }
}

/// A FUSE mount the helper made, served by the test filesystem.
struct Served {
    handle: u32,
    running: Option<Running>,
    shared: Arc<Mutex<Shared>>,
    mnt: PathBuf,
}

impl Served {
    fn passthrough(&self) -> bool {
        self.running
            .as_ref()
            .unwrap()
            .connection()
            .negotiated()
            .passthrough()
    }
}

/// Mounts FUSE at `mnt` through the helper, and serves it, asking for passthrough.
fn mount_and_serve(c: &mut Client, mnt: &Path) -> Served {
    fs::create_dir_all(mnt).unwrap();
    let mount = c.mount_fuse(mnt).unwrap();
    let config = Config::default().with(init_flags::PASSTHROUGH);
    let shared = Arc::new(Mutex::new(Shared::default()));
    let running = Session::new(mount.device, &config)
        .unwrap()
        .spawn(TestFs {
            shared: shared.clone(),
        })
        .unwrap();
    Served {
        handle: mount.handle,
        running: Some(running),
        shared,
        mnt: mnt.to_path_buf(),
    }
}

/// Unmounts through the helper, and waits for the session to end.
fn unmount(c: &mut Client, served: &mut Served) {
    c.unmount(&served.mnt).unwrap();
    assert!(mount_at(&served.mnt).is_none());
    served.running.take().unwrap().join().unwrap();
}

fn refusal<T: std::fmt::Debug>(result: Result<T, Error>) -> Refusal {
    match result {
        Err(Error::Refused { reason, .. }) => reason,
        other => panic!("not a refusal: {other:?}"),
    }
}

#[test]
fn fuse_mounts_have_the_fixed_options_and_unmount() {
    let Some(mut c) = client() else { return };
    let dir = scratch("fuse");
    let mnt = dir.join("mnt");
    let mut served = mount_and_serve(&mut c, &mnt);
    let mut names: Vec<OsString> = fs::read_dir(&mnt)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, vec![OsString::from("d"), OsString::from("f")]);
    assert_eq!(fs::read(mnt.join("f")).unwrap(), THROUGH_THE_DAEMON);
    let m = mount_at(&mnt).unwrap();
    assert_eq!(m.fstype, "fuse.urd");
    assert_eq!(m.source, b"urd");
    assert!(m.has_option("nosuid") && m.has_option("nodev"), "{m:?}");
    let super_options = String::from_utf8(m.super_options.clone()).unwrap();
    let options: Vec<&str> = super_options.split(',').collect();
    assert!(
        options.contains(&format!("user_id={}", uid()).as_str()),
        "{super_options}"
    );
    assert!(
        options.contains(&format!("group_id={}", gid()).as_str()),
        "{super_options}"
    );
    assert!(options.contains(&"default_permissions"), "{super_options}");
    assert!(!options.contains(&"allow_other"), "{super_options}");
    // Not twice at one place.
    assert_eq!(refusal(c.mount_fuse(&mnt)), Refusal::MountRoot);
    unmount(&mut c, &mut served);
}

#[test]
fn passthrough_reads_come_from_the_backing_file() {
    let Some(mut c) = client() else { return };
    let dir = scratch("passthrough");
    let served = &mut mount_and_serve(&mut c, &dir.join("mnt"));
    let content = b"read from the backing file, not through the daemon\n";
    fs::write(dir.join("backing"), content).unwrap();
    let file = fs::File::open(dir.join("backing")).unwrap();
    match c.backing_open(served.handle, file.as_fd()) {
        Ok(id) => {
            served.shared.lock().unwrap().backing = Some(id);
            assert_eq!(fs::read(served.mnt.join("f")).unwrap(), content);
            c.backing_close(served.handle, id).unwrap();
            assert_eq!(
                refusal(c.backing_close(served.handle, id)),
                Refusal::UnknownBacking
            );
        }
        Err(Error::Unsupported(why)) => eprintln!("passthrough skipped: {why}"),
        Err(Error::Failed { errno: 1, .. }) if !served.passthrough() => {
            eprintln!("passthrough skipped: the kernel didn't agree on it at INIT");
        }
        Err(e) => panic!("backing-open: {e}"),
    }
    // Files the helper won't register.
    let roots = fs::File::open("/etc/hostname").unwrap();
    assert_eq!(
        refusal(c.backing_open(served.handle, roots.as_fd())),
        Refusal::NotOwner
    );
    let folder = fs::File::open(&dir).unwrap();
    assert_eq!(
        refusal(c.backing_open(served.handle, folder.as_fd())),
        Refusal::NotRegularFile
    );
    fs::write(dir.join("setuid"), b"x").unwrap();
    fs::set_permissions(dir.join("setuid"), fs::Permissions::from_mode(0o4755)).unwrap();
    let setuid = fs::File::open(dir.join("setuid")).unwrap();
    assert_eq!(
        refusal(c.backing_open(served.handle, setuid.as_fd())),
        Refusal::SetId
    );
    assert_eq!(
        refusal(c.backing_open(served.handle + 1000, file.as_fd())),
        Refusal::UnknownHandle
    );
    unmount(&mut c, served);
}

#[test]
fn binds_land_inside_the_mount_and_unmount() {
    let Some(mut c) = client() else { return };
    let dir = scratch("bind");
    let served = &mut mount_and_serve(&mut c, &dir.join("mnt"));
    let src = dir.join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("inside"), b"bound").unwrap();
    let target = served.mnt.join("d");
    c.bind(&src, &target).unwrap();
    assert_eq!(fs::read(target.join("inside")).unwrap(), b"bound");
    let fuse = mount_at(&served.mnt).unwrap();
    let bind = mount_at(&target).unwrap();
    assert_eq!(bind.parent, fuse.mnt_id);
    assert!(
        bind.has_option("nosuid") && bind.has_option("nodev"),
        "{bind:?}"
    );
    // A target outside the helper's mounts, a source through a link.
    let outside = dir.join("outside");
    fs::create_dir(&outside).unwrap();
    assert_eq!(refusal(c.bind(&src, &outside)), Refusal::NotHelperMount);
    symlink(&src, dir.join("link")).unwrap();
    assert_eq!(refusal(c.bind(&dir.join("link"), &target)), Refusal::Link);
    c.unmount(&target).unwrap();
    assert!(mount_at(&target).is_none());
    unmount(&mut c, served);
}

/// Runs this test program as `user` (root if `None`) through `sudo -n`, doing `action`;
/// gives what it printed after `OUTCOME:`.
fn as_user(user: Option<&str>, action: &str) -> String {
    let exe = std::env::current_exe().unwrap();
    let mut command = Command::new("sudo");
    command.arg("-n");
    if let Some(user) = user {
        command.args(["-u", user]);
    }
    let output = command
        .arg("env")
        .arg(format!("URD_PRIVHELPER_CHILD={action}"))
        .arg(format!("{SOCKET_VAR}={}", socket().display()))
        .arg(exe)
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("OUTCOME: "))
        .unwrap_or_else(|| {
            panic!(
                "the child said nothing ({}): {stdout} {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )
        })
        .to_owned()
}

/// Not a test of its own: what a child run by [`as_user`] does.
#[test]
fn child() {
    let Some(action) = std::env::var_os("URD_PRIVHELPER_CHILD") else {
        return;
    };
    let action = action.into_string().unwrap();
    let mut c = Client::connect_to(&socket()).unwrap();
    let outcome = if let Some(path) = action.strip_prefix("unmount:") {
        c.unmount(Path::new(path)).map(|()| ())
    } else if let Some(path) = action.strip_prefix("mount:") {
        c.mount_fuse(Path::new(path)).map(|_| ())
    } else {
        panic!("{action}")
    };
    match outcome {
        Ok(()) => println!("OUTCOME: ok"),
        Err(Error::Refused { reason, .. }) => println!("OUTCOME: {}", reason.name()),
        Err(e) => println!("OUTCOME: error {e}"),
    }
}

#[test]
fn links_root_and_other_users_are_refused() {
    let Some(mut c) = client() else { return };
    let dir = scratch("refusals");
    let real = dir.join("real");
    fs::create_dir(&real).unwrap();
    symlink(&real, dir.join("link")).unwrap();
    assert_eq!(refusal(c.mount_fuse(&dir.join("link"))), Refusal::Link);
    let served = &mut mount_and_serve(&mut c, &dir.join("mnt"));
    let mnt = served.mnt.display().to_string();
    match std::env::var("URD_PRIVHELPER_OTHER_USER") {
        Ok(other) => {
            assert_eq!(
                as_user(Some(&other), &format!("unmount:{mnt}")),
                "not-your-mount"
            );
            assert!(mount_at(&served.mnt).is_some());
            let theirs = dir.join("theirs");
            fs::create_dir(&theirs).unwrap();
            assert_eq!(
                as_user(None, &format!("mount:{}", theirs.display())),
                "root-caller"
            );
        }
        Err(_) => {
            assert!(!required(), "URD_PRIVHELPER_OTHER_USER is required");
            eprintln!("other users skipped: URD_PRIVHELPER_OTHER_USER is not set");
        }
    }
    unmount(&mut c, served);
}

#[test]
fn the_helper_remembers_its_mounts_across_a_restart() {
    let Some(mut c) = client() else { return };
    let Ok(restart) = std::env::var("URD_PRIVHELPER_RESTART") else {
        assert!(!required(), "URD_PRIVHELPER_RESTART is required");
        eprintln!("skipped: URD_PRIVHELPER_RESTART is not set");
        return;
    };
    let dir = scratch("restart");
    let served = &mut mount_and_serve(&mut c, &dir.join("mnt"));
    drop(c);
    let status = Command::new("sh").args(["-c", &restart]).status().unwrap();
    assert!(status.success(), "{restart}: {status}");
    let mut c = None;
    for _ in 0..50 {
        if let Ok(fresh) = Client::connect_to(&socket()) {
            c = Some(fresh);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut c = c.expect("the helper answers again");
    unmount(&mut c, served);
}

#[test]
fn nfs_mounts_of_the_user_s_server() {
    let Some(mut c) = client() else { return };
    let Ok(unfsd) = std::env::var("URD_PRIVHELPER_UNFSD") else {
        assert!(!required(), "URD_PRIVHELPER_UNFSD is required");
        eprintln!("skipped: URD_PRIVHELPER_UNFSD is not set");
        return;
    };
    let dir = scratch("nfs");
    let mnt = dir.join("mnt");
    fs::create_dir(&mnt).unwrap();
    // Privileged ports and ports nothing listens on are refused before anything.
    assert_eq!(refusal(c.mount_nfs(2049, &mnt)), Refusal::Port);
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    assert_eq!(refusal(c.mount_nfs(port, &mnt)), Refusal::Port);
    // Another user's server on the port.
    if let Ok(other) = std::env::var("URD_PRIVHELPER_OTHER_USER") {
        let script = format!(
            "import socket,time\ns=socket.socket()\ns.bind(('127.0.0.1',{port}))\ns.listen()\nprint('up',flush=True)\ntime.sleep(20)\n"
        );
        let mut theirs = Command::new("sudo")
            .args([
                "-n", "-u", &other, "timeout", "30", "python3", "-c", &script,
            ])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut up = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(theirs.stdout.as_mut().unwrap()),
            &mut up,
        )
        .unwrap();
        assert_eq!(up.trim(), "up");
        assert_eq!(refusal(c.mount_nfs(port, &mnt)), Refusal::PortOwner);
        let _ = theirs.kill();
        let _ = theirs.wait();
    }
    // This user's own server, exporting `/` read-only.
    let exports = dir.join("exports");
    fs::write(&exports, "/ (ro,insecure)\n").unwrap();
    let port = {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        free.local_addr().unwrap().port()
    };
    let mut server = Command::new(&unfsd)
        .args(["-d", "-s", "-p", "-t", "-l", "127.0.0.1"])
        .arg("-n")
        .arg(port.to_string())
        .arg("-m")
        .arg(port.to_string())
        .arg("-e")
        .arg(&exports)
        .spawn()
        .unwrap();
    let mut listening = false;
    for _ in 0..100 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            listening = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(listening, "unfsd listens on {port}");
    let mounted = c.mount_nfs(port, &mnt);
    if let Err(e) = &mounted {
        let _ = server.kill();
        panic!("mount-nfs: {e}");
    }
    let hostname = fs::read("/etc/hostname").unwrap();
    assert_eq!(fs::read(mnt.join("etc/hostname")).unwrap(), hostname);
    let m = mount_at(&mnt).unwrap();
    assert_eq!(m.fstype, "nfs");
    assert!(m.has_option("nosuid") && m.has_option("nodev"), "{m:?}");
    let super_options = String::from_utf8_lossy(&m.super_options).into_owned();
    assert!(super_options.contains("vers=3"), "{super_options}");
    assert!(
        super_options.contains(&format!("port={port}")),
        "{super_options}"
    );
    c.unmount(&mnt).unwrap();
    assert!(mount_at(&mnt).is_none());
    let _ = server.kill();
    let _ = server.wait();
    // Still a folder of this user's.
    assert_eq!(fs::read_dir(&mnt).unwrap().count(), 0);
}
