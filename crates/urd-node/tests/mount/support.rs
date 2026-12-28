//! What the mount tests share: whether mounts can be made here, one mount test at a time,
//! scratch folders, bases built in memory, and workspaces served at a folder.

#![allow(dead_code, reason = "each test uses part of the helpers")]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use urd_env::{Env, RealEnv};
use urd_meta::MemMeta;
use urd_node::mount::{ServeOptions, Served};
use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::object::ObjectType;
use urd_types::path::Name;
use urd_types::shard::NewObject;
use urd_types::tree::{Entry, Tree};
use urd_vfs::{FileCache, MemSource, Options, StoreOverlay, Vfs};

/// Whether a mount takes the flags of `renameat2(2)`: FUSE does.
pub(crate) const RENAME_FLAGS: bool = true;

/// Whether a file removed while open leaves its folder at once: on FUSE, it does.
pub(crate) const REMOVES_OPEN_FILES: bool = true;

/// What a name that is no text is refused with.
pub(crate) const NOT_TEXT: rustix::io::Errno = rustix::io::Errno::ILSEQ;

/// Whether a name a listing gives is one the tests compare: on FUSE, every one.
pub(crate) fn shown(_name: &[u8]) -> bool {
    true
}

/// Whether mounts can be made here: skips (printing why) or fails, as
/// `URD_FUSE_MOUNT_TESTS=required` asks (as in CI).
pub(crate) fn can_mount() -> bool {
    let missing = if !Path::new("/dev/fuse").exists() {
        Some("there is no /dev/fuse")
    } else if Command::new("fusermount3").arg("-V").output().is_err() {
        Some("fusermount3 is not installed (package fuse3)")
    } else {
        None
    };
    let Some(missing) = missing else {
        return true;
    };
    assert!(
        std::env::var_os("URD_FUSE_MOUNT_TESTS").is_none_or(|v| v != "required"),
        "mount tests are required, but {missing}"
    );
    eprintln!("skipped: {missing}");
    false
}

/// Held by each test that mounts: one at a time, as a process another test starts while
/// one holds files open in its mount would hold them too, until it execs, and keep that
/// mount busy.
pub(crate) fn one_at_a_time() -> MutexGuard<'static, ()> {
    static MOUNTS: Mutex<()> = Mutex::new(());
    MOUNTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A new, empty folder under the build's folder for tests, removed when dropped.
pub(crate) struct Scratch(pub(crate) PathBuf);

impl Scratch {
    pub(crate) fn new(what: &str) -> Self {
        let env = RealEnv::new();
        let mut name = format!("urd-mount-{what}-");
        for byte in &env.random_u64().unwrap().to_le_bytes()[..5] {
            write!(name, "{byte:02x}").unwrap();
        }
        // Where every user can reach it, if the run says (as the job of the privileged helper,
        // whose checks of another user's access need it).
        let base = std::env::var_os("URD_MOUNT_TEST_DIR")
            .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from);
        let dir = base.join(name);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // A mount left in it, by a test that failed, goes first.
        for line in fs::read_to_string("/proc/self/mountinfo")
            .unwrap_or_default()
            .lines()
        {
            if let Some(point) = line.split(' ').nth(4)
                && Path::new(point).starts_with(&self.0)
            {
                // The helper's, through it; else as this user's.
                let through_helper = urd_privhelper::client::Client::connect()
                    .is_some_and(|mut client| client.unmount(Path::new(point)).is_ok());
                if !through_helper {
                    let _ = Command::new("fusermount3")
                        .args(["-u", "-z", "--", point])
                        .output();
                }
            }
        }
        if fs::remove_dir_all(&self.0).is_err() {
            // A folder whose modes a test took away is given them back first.
            open_up(&self.0);
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

/// Gives the owner every right on `dir` and on each folder below it, links not followed.
fn open_up(dir: &Path) {
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            open_up(&entry.path());
        }
    }
}

/// Whether Urd's privileged helper answers here: skips (printing why) or fails where it
/// can't, as `URD_PRIVHELPER_TESTS=required` asks (as in the helper's CI job).
pub(crate) fn has_helper() -> bool {
    if urd_node::helper::HelperLink::connect().is_some() {
        return true;
    }
    assert!(
        std::env::var_os("URD_PRIVHELPER_TESTS").is_none_or(|v| v != "required"),
        "the privileged helper is required, but none answers"
    );
    eprintln!("skipped: no privileged helper answers");
    false
}

/// How many mounts are at `point`, as `/proc/self/mountinfo` says.
pub(crate) fn mounts_at(point: &Path) -> usize {
    let info = fs::read_to_string("/proc/self/mountinfo").unwrap();
    let point = point.to_str().unwrap();
    info.lines()
        .filter(|line| line.split(' ').nth(4) == Some(point))
        .count()
}

/// Whether something is mounted at `point`, as `/proc/self/mountinfo` says.
pub(crate) fn mounted_at(point: &Path) -> bool {
    let info = fs::read_to_string("/proc/self/mountinfo").unwrap();
    let point = point.to_str().unwrap();
    info.lines()
        .any(|line| line.split(' ').nth(4) == Some(point))
}

/// What a base holds at a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BaseItem {
    /// A file, executable or not, and its bytes.
    File { exec: bool, data: Vec<u8> },
    /// A link and its target.
    Link(Vec<u8>),
    /// A directory.
    Dir,
}

/// Keeps of `items` those that make a tree (a path for each, `/` between names): the
/// directories above an item are made as needed, an item under a file is left out, and a
/// file where a directory is, too.
pub(crate) fn kept(items: &[(String, BaseItem)]) -> BTreeMap<String, BaseItem> {
    let mut kept: BTreeMap<String, BaseItem> = BTreeMap::new();
    'items: for (path, item) in items {
        let names: Vec<&str> = path.split('/').collect();
        for depth in 1..names.len() {
            let above = names[..depth].join("/");
            match kept.get(&above) {
                Some(BaseItem::Dir) | None => {}
                Some(_) => continue 'items,
            }
        }
        if kept.contains_key(path) {
            continue;
        }
        let below = format!("{path}/");
        let has_below = kept
            .range(below.clone()..)
            .next()
            .is_some_and(|(p, _)| p.starts_with(&below));
        if *item != BaseItem::Dir && has_below {
            continue;
        }
        for depth in 1..names.len() {
            kept.insert(names[..depth].join("/"), BaseItem::Dir);
        }
        kept.insert(path.clone(), item.clone());
    }
    kept
}

/// Builds the tree of `kept` into `source`.
pub(crate) fn build(source: &MemSource, kept: &BTreeMap<String, BaseItem>) -> TreeId {
    build_with(kept, &mut |ty, object| match ty {
        ObjectType::Content => {
            source.put_content(&object.bytes);
        }
        _ => source.put_node(object),
    })
}

/// The objects of the tree of `kept`, its contents and its nodes, and its id: what a store
/// upstream holds.
pub(crate) fn objects(kept: &BTreeMap<String, BaseItem>) -> (TreeId, Vec<NewObject>) {
    let mut all = Vec::new();
    let id = build_with(kept, &mut |_, object| all.push(object));
    (id, all)
}

fn build_with(
    kept: &BTreeMap<String, BaseItem>,
    sink: &mut dyn FnMut(ObjectType, NewObject),
) -> TreeId {
    build_dir(kept, "", sink).0
}

fn content(data: &[u8], sink: &mut dyn FnMut(ObjectType, NewObject)) -> ContentId {
    let id = ContentId::of(data);
    sink(
        ObjectType::Content,
        NewObject {
            ty: ObjectType::Content,
            hash: id.hash(),
            bytes: data.to_vec(),
        },
    );
    id
}

fn build_dir(
    kept: &BTreeMap<String, BaseItem>,
    dir: &str,
    sink: &mut dyn FnMut(ObjectType, NewObject),
) -> (TreeId, urd_types::tree::Rollup) {
    let mut tree = Tree::default();
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    for (path, item) in kept.range(prefix.clone()..) {
        let Some(rest) = path.strip_prefix(&prefix) else {
            break;
        };
        if rest.contains('/') {
            continue;
        }
        let name = Name::new(rest).unwrap();
        let entry = match item {
            BaseItem::File { exec, data } => Entry::File {
                content: content(data, sink),
                size: data.len() as u64,
                kind: if *exec {
                    FileKind::Executable
                } else {
                    FileKind::Regular
                },
            },
            BaseItem::Link(target) => Entry::File {
                content: content(target, sink),
                size: target.len() as u64,
                kind: FileKind::Symlink,
            },
            BaseItem::Dir => {
                let (sub, rollup) = build_dir(kept, path, sink);
                Entry::Dir { tree: sub, rollup }
            }
        };
        tree.entries.insert(name, entry);
    }
    let rollup = tree.rollup();
    (
        tree.build(|object| {
            let ty = object.ty;
            sink(ty, object);
        }),
        rollup,
    )
}

/// Writes the items of `kept` in the folder `top`, as a materialized working copy holds
/// them: files with the modes a workspace shows (0644, or 0755 for an executable),
/// directories 0755.
pub(crate) fn materialize(top: &Path, kept: &BTreeMap<String, BaseItem>) {
    fs::create_dir_all(top).unwrap();
    for (path, item) in kept {
        let at = top.join(path);
        match item {
            BaseItem::Dir => {
                fs::create_dir_all(&at).unwrap();
                fs::set_permissions(&at, fs::Permissions::from_mode(0o755)).unwrap();
            }
            BaseItem::File { exec, data } => {
                fs::write(&at, data).unwrap();
                let mode = if *exec { 0o755 } else { 0o644 };
                fs::set_permissions(&at, fs::Permissions::from_mode(mode)).unwrap();
            }
            BaseItem::Link(target) => {
                use std::os::unix::ffi::OsStrExt;
                std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), &at).unwrap();
            }
        }
    }
}

/// A workspace on the real disk, its state in memory.
pub(crate) type MemVfs = Vfs<RealEnv, MemSource, StoreOverlay<RealEnv, MemMeta>>;

/// Where a workspace lives, to open it again: its folder, the store of its state, its
/// source and its base.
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
            Options::default(),
        )
        .await
        .unwrap()
    }

    /// Opens the workspace and serves it at `top` with `options`.
    pub(crate) async fn serve(
        &self,
        top: &Path,
        options: ServeOptions,
    ) -> Served<RealEnv, MemSource, StoreOverlay<RealEnv, MemMeta>> {
        fs::create_dir_all(top).unwrap();
        let vfs = Arc::new(self.open().await);
        Served::new(&self.env, vfs, top, options).await.unwrap()
    }
}

/// A runtime of two threads, which serves the calls that wait while the test's thread
/// makes calls into the mount.
pub(crate) fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// A daemon that serves working copies, in this process, on its own folder.
pub(crate) struct Daemon {
    pub(crate) found: urd_node::Found,
    pub(crate) view: urd_node::NodeView<RealEnv>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<Result<(), urd_node::NodeError>>>,
}

impl Daemon {
    /// Starts the daemon of the folder `dir`, on the current runtime, and waits until it
    /// serves.
    pub(crate) async fn start(dir: &Path) -> Self {
        Self::start_with(dir, urd_node::NodeOptions::default().with_mounts(true)).await
    }

    /// Starts the daemon of the folder `dir` with `options`, on the current runtime, and
    /// waits until it serves.
    pub(crate) async fn start_with(dir: &Path, options: urd_node::NodeOptions) -> Self {
        use urd_env::{Listener as _, Net as _};
        let env = RealEnv::new();
        let node = urd_node::Node::open(env.clone(), dir, options)
            .await
            .unwrap();
        let view = node.view();
        let listener = env.net().bind(0).await.unwrap();
        let port = listener.local_port().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(node.run(listener, async move {
            drop(stopped.await);
        }));
        let found = loop {
            if let Some(found) = urd_node::find(&env, dir).await.unwrap()
                && found.port == port
            {
                break found;
            }
            assert!(!task.is_finished(), "the daemon ended before it served");
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        };
        Self {
            found,
            view,
            stop: Some(stop),
            task: Some(task),
        }
    }

    /// The client of its own service.
    pub(crate) fn control(&self) -> urd_node::Control {
        urd_node::control(&RealEnv::new(), &self.found).unwrap()
    }

    /// Stops it, which unmounts its working copies, and waits for its end.
    pub(crate) async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            stop.send(()).ok();
        }
        if let Some(task) = self.task.take() {
            task.await.unwrap().unwrap();
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.send(()).ok();
        }
    }
}
