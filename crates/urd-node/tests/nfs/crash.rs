//! A daemon killed under its working copy's hard NFS mount, in a child process: the mount
//! stays, a call made meanwhile waits, and the daemon started again takes the mount on the
//! same port. Nothing it answered is lost: changes of names and attributes, files closed or
//! synced; what the client had written and not yet seen committed it sends again.
//!
//! Both children are started before a file is opened on the mount: a process started
//! while no daemon serves would wait for good, as its start closes the files it was handed,
//! and the client sends what it holds of them first.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use urd_env::RealEnv;
use urd_proto::node::v1 as pn;

use crate::support::{
    BaseItem, Daemon, Scratch, Upstream, can_mount, file, mounted_at, nfs_port_at, one_at_a_time,
    runtime, step, with_folders,
};

/// What the child prints once its daemon serves.
const READY: &str = "urd-nfs-test-daemon-ready";

/// The daemon of the crash test, in the child process it starts: once a line comes on its
/// standard input, serves the folder that `URD_NFS_TEST_DAEMON` names until killed.
#[test]
#[ignore = "the daemon of the crash test, which starts it in a child process"]
fn daemon_of_a_child() {
    let Some(dir) = std::env::var_os("URD_NFS_TEST_DAEMON") else {
        return;
    };
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    runtime().block_on(async {
        let _daemon = Daemon::start(Path::new(&dir)).await;
        println!("{READY}");
        std::io::stdout().flush().unwrap();
        std::future::pending::<()>().await;
    });
}

/// A daemon in a child process, killed when dropped.
struct ChildDaemon {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl ChildDaemon {
    /// A child process for a daemon on the folder `dir`, which waits for [`start`](Self::start).
    fn spawn(dir: &Path) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "crash::daemon_of_a_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("URD_NFS_TEST_DAEMON", dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Read on a thread of its own, to the end, so that it never writes to a closed pipe.
        let out = BufReader::new(child.stdout.take().unwrap());
        let (sent, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in out.lines() {
                let Ok(line) = line else { break };
                drop(sent.send(line));
            }
        });
        Self { child, lines }
    }

    /// Starts its daemon, and waits until it serves.
    fn start(mut self) -> Self {
        let mut input = self.child.stdin.take().unwrap();
        input.write_all(b"start\n").unwrap();
        drop(input);
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                // After the name of the test, on its line.
                Ok(line) if line.ends_with(READY) => return self,
                Ok(_) => {}
                Err(error) => panic!("the child's daemon did not serve: {error}"),
            }
        }
    }

    /// Kills it, as a crash would, and waits for its end.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for ChildDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The client of the daemon of the folder `dir`.
fn control_of(rt: &tokio::runtime::Runtime, dir: &Path) -> urd_node::Control {
    let env = RealEnv::new();
    let found = rt
        .block_on(urd_node::find(&env, dir))
        .unwrap()
        .expect("a daemon");
    urd_node::control(&env, &found).unwrap()
}

/// Runs `work` on a thread of its own, which a call on a mount whose server is away blocks:
/// its answer comes on the channel.
fn on_a_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
    let (sent, received) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sent.send(work());
    });
    received
}

#[test]
fn a_daemon_killed_under_its_hard_nfs_mount_loses_nothing_it_answered() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("crash");
    let rt = runtime();
    let mut kept = BTreeMap::new();
    kept.insert("README.md".to_owned(), file(b"# mono\n"));
    kept.insert("src/main.rs".to_owned(), file(b"fn main() {}\n"));
    kept.insert(
        "run.sh".to_owned(),
        BaseItem::File {
            exec: true,
            data: b"#!/bin/sh\n".to_vec(),
        },
    );
    let kept = with_folders(kept);
    let up = rt.block_on(Upstream::start(&kept));
    let node = scratch.path("node");
    step("the first daemon starts");
    let (first, second) = (ChildDaemon::spawn(&node), ChildDaemon::spawn(&node));
    let child = first.start();
    let control = control_of(&rt, &node);
    let top = scratch.path("wc");
    step("mounting");
    let mounted = rt.block_on(control.mount(up.mount(&top))).unwrap();
    let id = mounted.id.clone();
    let port = nfs_port_at(&top).unwrap();
    step("writing what the daemon answers");

    // Answered: changes of names and attributes, a file closed, a file synced and held.
    fs::write(top.join("closed.txt"), b"closed").unwrap();
    let mut synced = fs::File::create(top.join("synced.txt")).unwrap();
    synced.write_all(b"synced").unwrap();
    synced.sync_all().unwrap();
    fs::create_dir(top.join("dir")).unwrap();
    fs::rename(top.join("src/main.rs"), top.join("dir/main.rs")).unwrap();
    std::os::unix::fs::symlink("closed.txt", top.join("ln")).unwrap();
    fs::set_permissions(top.join("run.sh"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(top.join("README.md")).unwrap();
    // Written, not yet seen committed: the client keeps it.
    let mut dirty = fs::File::create(top.join("dirty.txt")).unwrap();
    dirty.write_all(&vec![b'd'; 3 << 20]).unwrap();

    // Killed: the mount stays, and a call made meanwhile waits for the next daemon.
    step("killing the daemon");
    child.kill();
    assert_eq!(
        nfs_port_at(&top),
        Some(port),
        "the mount outlives its daemon"
    );
    step("a write waits");
    let at = top.join("while-away.txt");
    let waiting = on_a_thread(move || fs::write(&at, b"waited").map_err(|error| error.to_string()));
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        waiting.try_recv().is_err(),
        "a call answered while no daemon serves"
    );

    // Started again: the mount is taken as it is, on the same port.
    step("the second daemon starts");
    let child = second.start();
    let control = control_of(&rt, &node);
    // Held from here, so that a failure closes them before it kills the daemon: a file
    // closed under a hard mount whose server is gone waits for good.
    let (mut synced, dirty) = (synced, dirty);
    step("the write that waited ends");
    assert_eq!(
        waiting.recv_timeout(Duration::from_secs(120)).unwrap(),
        Ok(())
    );
    step("reading back");
    assert!(mounted_at(&top));
    assert_eq!(nfs_port_at(&top), Some(port));
    let listed = rt.block_on(control.list()).unwrap();
    assert!(listed[0].mounted, "{listed:?}");

    synced.write_all(b" and more").unwrap();
    drop(synced);
    drop(dirty);
    assert_eq!(fs::read(top.join("closed.txt")).unwrap(), b"closed");
    assert_eq!(
        fs::read(top.join("synced.txt")).unwrap(),
        b"synced and more"
    );
    assert_eq!(
        fs::read(top.join("dir/main.rs")).unwrap(),
        b"fn main() {}\n"
    );
    assert!(!top.join("src/main.rs").exists());
    assert_eq!(
        fs::read_link(top.join("ln")).unwrap(),
        Path::new("closed.txt")
    );
    assert_eq!(
        fs::metadata(top.join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(!top.join("README.md").exists());
    assert_eq!(fs::read(top.join("while-away.txt")).unwrap(), b"waited");
    let dirty = fs::read(top.join("dirty.txt")).unwrap();
    assert!(dirty.len() == 3 << 20 && dirty.iter().all(|byte| *byte == b'd'));

    // What the daemon holds says so too.
    step("the status");
    let status = rt.block_on(control.status(&id, None)).unwrap();
    let mut paths: Vec<&str> = status
        .changes
        .iter()
        .map(|change| change.path.as_str())
        .collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        [
            "README.md",
            "closed.txt",
            "dir/main.rs",
            "dirty.txt",
            "ln",
            "src/main.rs",
            "synced.txt",
            "while-away.txt"
        ]
    );

    step("unmounting");
    rt.block_on(control.unmount(pn::UnmountRequest {
        workspace: id,
        discard: true,
        ..Default::default()
    }))
    .unwrap();
    assert!(!mounted_at(&top));
    child.kill();
}
