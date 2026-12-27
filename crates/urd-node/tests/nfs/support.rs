//! What the NFS tests share: whether NFS mounts can be made here, one mount test at a time,
//! scratch folders that unmount what a failed test left, workspaces served over NFS at a
//! folder, and a server upstream of a daemon.

#![allow(dead_code, reason = "each test uses part of the helpers")]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

use urd_env::{Env, RealEnv};
use urd_meta::MemMeta;
use urd_node::mount::ServeOptions;
use urd_node::nfs::{self, NfsRecord};
use urd_proto::node::v1 as pn;
use urd_store::{MemObjects, ObjectBackend};
use urd_types::Hash;
use urd_types::id::TreeId;
use urd_vfs::{FileCache, Lookups, MemSource, Options, StoreOverlay, Vfs};

pub(crate) use crate::fuse::{BaseItem, Daemon, build, kept, materialize, objects, runtime};
use crate::rpc::{Repo, Server};

/// Whether a mount takes the flags of `renameat2(2)`: NFS has no way to say them.
pub(crate) const RENAME_FLAGS: bool = false;

/// Whether a file removed while open leaves its folder at once: the NFS client renames it
/// `.nfs…` instead, until it is closed.
pub(crate) const REMOVES_OPEN_FILES: bool = false;

/// What a name that is no text is refused with: NFS has no `EILSEQ`.
pub(crate) const NOT_TEXT: rustix::io::Errno = rustix::io::Errno::INVAL;

/// Whether a name a listing gives is one the tests compare: not the name the NFS client
/// gives a file removed while open.
pub(crate) fn shown(name: &[u8]) -> bool {
    !name.starts_with(b".nfs")
}

/// Whether NFS mounts are made here: only where `URD_NFS_MOUNT_TESTS=required`, which fails
/// the test if `mount.nfs` is missing or `sudo` asks for a password; else skips, printing
/// why.
pub(crate) fn can_mount() -> bool {
    if std::env::var_os("URD_NFS_MOUNT_TESTS").is_none_or(|v| v != "required") {
        eprintln!(
            "skipped: mounting NFS takes root: set URD_NFS_MOUNT_TESTS=required where sudo \
             asks for no password"
        );
        return false;
    }
    assert!(
        ["/sbin/mount.nfs", "/usr/sbin/mount.nfs"]
            .iter()
            .any(|path| Path::new(path).exists()),
        "NFS mount tests are required, but mount.nfs is not installed (package nfs-common)"
    );
    assert!(
        Command::new("sudo")
            .args(["-n", "true"])
            .status()
            .is_ok_and(|status| status.success()),
        "NFS mount tests are required, but sudo asks for a password"
    );
    true
}

/// How long a test that mounts may take before its process is ended.
const LIMIT: Duration = Duration::from_mins(8);

/// Where the test that mounts is, for the watch to print.
static STEP: Mutex<String> = Mutex::new(String::new());

/// Notes where the test is: the watch prints it if it ends the test.
pub(crate) fn step(what: &str) {
    what.clone_into(&mut STEP.lock().unwrap_or_else(PoisonError::into_inner));
}

/// Held by each test that mounts: one at a time, and a watch that ends the process if the
/// test takes longer than [`LIMIT`] (see [`end`]): a call on a hard mount whose server is
/// gone waits for good.
pub(crate) struct OneAtATime {
    _guard: MutexGuard<'static, ()>,
    _done: mpsc::Sender<()>,
}

pub(crate) fn one_at_a_time() -> OneAtATime {
    static MOUNTS: Mutex<()> = Mutex::new(());
    let guard = MOUNTS.lock().unwrap_or_else(PoisonError::into_inner);
    step("started");
    let (done, watched) = mpsc::channel::<()>();
    let test = std::thread::current().name().unwrap_or("a test").to_owned();
    std::thread::spawn(move || {
        if watched.recv_timeout(LIMIT) == Err(mpsc::RecvTimeoutError::Timeout) {
            end(&test);
        }
    });
    OneAtATime {
        _guard: guard,
        _done: done,
    }
}

/// Ends the process, the test `test` having taken too long: prints where it was, the NFS
/// mounts, and what each thread of this process and of its children waits on, read from
/// `/proc`; then the kernel's stacks and an unmount at once of each NFS mount, through
/// `sudo`, which fails the calls that wait on it. Those last start processes, which may
/// wait for good themselves: a process started closes the files it was handed, and the
/// client sends what it holds of a file of a mount whose server is gone first.
fn end(test: &str) -> ! {
    let step = STEP.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let nfs: Vec<&str> = table
        .lines()
        .filter(|line| line.contains(" - nfs"))
        .collect();
    eprintln!(
        "{test} took longer than {LIMIT:?}, at: {step}\nThe NFS mounts:\n{}",
        nfs.join("\n")
    );
    let me = std::process::id().to_string();
    let mut processes = vec![me.clone()];
    for task in tasks(&me) {
        let children = fs::read_to_string(format!("/proc/{me}/task/{task}/children"));
        processes.extend(
            children
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_owned),
        );
    }
    for process in &processes {
        for task in tasks(process) {
            let at = format!("/proc/{process}/task/{task}");
            let read = |name: &str| fs::read_to_string(format!("{at}/{name}")).unwrap_or_default();
            let stat = read("stat");
            // The state follows the name, which is in parentheses.
            let state = stat.rsplit_once(") ").map_or("?", |(_, rest)| &rest[..1]);
            eprintln!(
                "{at} {} state {state} waits in {}",
                read("comm").trim(),
                read("wchan")
            );
        }
    }
    let stacks = format!(
        "for p in {}; do for t in /proc/$p/task/*; do echo \"== $t\"; cat $t/stack; done; done",
        processes.join(" ")
    );
    if let Ok(out) = Command::new("sudo")
        .args(["-n", "sh", "-c", &stacks])
        .output()
    {
        eprintln!("{}", String::from_utf8_lossy(&out.stdout));
    }
    for line in &nfs {
        if let Some(point) = line.split(' ').nth(4) {
            let _ = Command::new("sudo")
                .args(["-n", "umount", "-f", "-l", "--", point])
                .output();
        }
    }
    std::process::exit(101);
}

/// The threads of the process `process`, by their ids.
fn tasks(process: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(format!("/proc/{process}/task")) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| Some(entry.ok()?.file_name().to_string_lossy().into_owned()))
        .collect()
}

/// The mounts below `dir`, NFS or not, as `/proc/self/mountinfo` lists them.
fn mounts_below(dir: &Path) -> Vec<(String, bool)> {
    fs::read_to_string("/proc/self/mountinfo")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let point = line.split(' ').nth(4)?;
            let kind = line.split_once(" - ")?.1.split(' ').next()?;
            Path::new(point)
                .starts_with(dir)
                .then(|| (point.to_owned(), kind.starts_with("nfs")))
        })
        .collect()
}

/// A new, empty folder under the build's folder for tests, removed when dropped with what
/// is mounted in it.
pub(crate) struct Scratch(pub(crate) PathBuf);

impl Scratch {
    pub(crate) fn new(what: &str) -> Self {
        let env = RealEnv::new();
        let mut name = format!("urd-nfs-{what}-");
        for byte in &env.random_u64().unwrap().to_le_bytes()[..5] {
            write!(name, "{byte:02x}").unwrap();
        }
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // A mount left in it, by a test that failed, goes first: an NFS one at once, the
        // calls under way failed.
        for (point, nfs) in mounts_below(&self.0).into_iter().rev() {
            if nfs {
                let _ = Command::new("sudo")
                    .args(["-n", "umount", "-f", "-l", "--", &point])
                    .output();
            } else {
                let _ = Command::new("fusermount3")
                    .args(["-u", "-z", "--", &point])
                    .output();
            }
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The port of the NFS mount of the loopback at `point`, if one is there.
pub(crate) fn nfs_port_at(point: &Path) -> Option<u16> {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    urd_nfs::mount::port_in(&table, point)
}

/// Whether something is mounted at `point`.
pub(crate) fn mounted_at(point: &Path) -> bool {
    crate::fuse::mounted_at(point)
}

/// A workspace on the real disk, its state in memory, opened as the daemon opens one it
/// serves over NFS: lookups not counted, each change logged.
pub(crate) type MemVfs = Vfs<RealEnv, MemSource, StoreOverlay<RealEnv, MemMeta>>;

/// Where a workspace lives, to open it again.
#[derive(Clone)]
pub(crate) struct Place {
    pub(crate) env: RealEnv,
    pub(crate) dir: PathBuf,
    pub(crate) meta: MemMeta,
    pub(crate) source: MemSource,
    pub(crate) base: TreeId,
}

impl Place {
    pub(crate) fn new(dir: &Path, source: MemSource, base: TreeId) -> Self {
        Self {
            env: RealEnv::new(),
            dir: dir.to_path_buf(),
            meta: MemMeta::new(),
            source,
            base,
        }
    }

    /// Opens the workspace: new the first time, as its state left it after.
    pub(crate) async fn open(&self) -> MemVfs {
        let overlay = StoreOverlay::new(self.env.clone(), &self.dir.join("ws"), self.meta.clone())
            .await
            .unwrap()
            .logged()
            .await
            .unwrap();
        let cache = FileCache::open(self.env.clone(), &self.dir.join("cache"))
            .await
            .unwrap();
        Vfs::open(
            self.env.clone(),
            self.source.clone(),
            overlay,
            cache,
            self.base,
            Options {
                lookups: Lookups::Uncounted,
                ..Options::default()
            },
        )
        .await
        .unwrap()
    }

    /// Opens the workspace and serves it over NFS, mounted at `top`, with `options`.
    pub(crate) async fn serve(
        &self,
        top: &Path,
        options: ServeOptions,
    ) -> nfs::Served<RealEnv, MemSource, StoreOverlay<RealEnv, MemMeta>> {
        fs::create_dir_all(top).unwrap();
        let vfs = Arc::new(self.open().await);
        let record = NfsRecord { port: 0, salt: 1 };
        let started = nfs::Served::start(&self.env, vfs, record, false, options)
            .await
            .unwrap();
        started.mount(top, false).await.unwrap()
    }
}

/// A server upstream of a daemon, whose repository `mono` holds a tree, and others put
/// later.
pub(crate) struct Upstream {
    server: Server,
    store: MemObjects,
    pub(crate) root: Hash,
    _repo: Repo<RealEnv>,
}

impl Upstream {
    pub(crate) async fn start(kept: &BTreeMap<String, BaseItem>) -> Self {
        let env = RealEnv::new();
        let store = MemObjects::new();
        let (root, all) = objects(kept);
        for object in all {
            store
                .put(object.ty, object.hash, object.bytes)
                .await
                .unwrap();
        }
        let repo = Repo::new(env.clone()).await;
        let server = Server::with_objects(
            &env,
            vec![("mono", Arc::clone(&repo.engine), store.clone())],
        )
        .await;
        Self {
            server,
            store,
            root: root.hash(),
            _repo: repo,
        }
    }

    /// Puts the objects of the tree of `kept` in the repository too: its root.
    pub(crate) async fn put_tree(&self, kept: &BTreeMap<String, BaseItem>) -> Hash {
        let (root, all) = objects(kept);
        for object in all {
            self.store
                .put(object.ty, object.hash, object.bytes)
                .await
                .unwrap();
        }
        root.hash()
    }

    /// The request that mounts its tree at `top`, served over NFS.
    pub(crate) fn mount(&self, top: &Path) -> pn::MountRequest {
        pn::MountRequest {
            url: self.server.url("mono"),
            top: top.to_str().unwrap().to_owned(),
            changeset: vec![7; 32],
            root_tree: self.root.as_bytes().to_vec(),
            follows: "main".to_owned(),
            backend: "nfs".to_owned(),
            ..Default::default()
        }
    }
}

/// The tree of `items`, with the folders above each: a base builds only the folders it
/// holds.
pub(crate) fn with_folders(items: BTreeMap<String, BaseItem>) -> BTreeMap<String, BaseItem> {
    kept(&items.into_iter().collect::<Vec<_>>())
}

/// A file of a base.
pub(crate) fn file(data: &[u8]) -> BaseItem {
    BaseItem::File {
        exec: false,
        data: data.to_vec(),
    }
}

/// The names in the folder `dir`, sorted, but those the NFS client gives files removed
/// while open.
pub(crate) fn names_in(dir: &Path) -> BTreeSet<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| shown(name.as_bytes()))
        .collect()
}
