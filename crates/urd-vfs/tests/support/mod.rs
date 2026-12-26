//! What the tests share: bases built in memory, workspaces on the real disk or in the
//! simulation, and a poll of a future once.

#![allow(
    dead_code,
    unreachable_pub,
    reason = "each test crate uses a part of the support"
)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use urd_env::{EntryKind, Env, Fs, RealEnv};
use urd_meta::MemMeta;
use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::path::Name;
use urd_types::tree::{Entry, Tree};
use urd_vfs::{FileCache, MemSource, Options, StoreOverlay, Vfs};

/// What a base holds at a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BaseItem {
    /// A file, executable or not, and its bytes.
    File { exec: bool, data: Vec<u8> },
    /// A link and its target.
    Link(Vec<u8>),
    /// A directory.
    Dir,
}

/// Builds the base whose items are `items` (a path for each, `/` between names; the
/// directories above an item are made as needed, and an item under a file is left out)
/// into `source`, and gives its tree and the items it kept.
pub fn build_base(
    source: &MemSource,
    items: &[(String, BaseItem)],
) -> (TreeId, BTreeMap<String, BaseItem>) {
    // The kept items, by path: a directory for each name above an item.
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
    let tree = build_dir(source, &kept, "");
    (tree, kept)
}

fn build_dir(source: &MemSource, kept: &BTreeMap<String, BaseItem>, dir: &str) -> TreeId {
    let mut tree = Tree::default();
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    // The paths below `dir` follow each other in the map.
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
                content: source.put_content(data),
                size: data.len() as u64,
                kind: if *exec {
                    FileKind::Executable
                } else {
                    FileKind::Regular
                },
            },
            BaseItem::Link(target) => Entry::File {
                content: source.put_content(target),
                size: target.len() as u64,
                kind: FileKind::Symlink,
            },
            BaseItem::Dir => {
                let sub = build_dir(source, kept, path);
                let rollup = Tree::read(sub, |hash| source_node(source, hash))
                    .unwrap()
                    .rollup();
                Entry::Dir { tree: sub, rollup }
            }
        };
        tree.entries.insert(name, entry);
    }
    tree.build(|object| source.put_node(object))
}

fn source_node(source: &MemSource, hash: urd_types::Hash) -> Option<Vec<u8>> {
    use urd_vfs::Source as _;
    now(source.tree_node(hash)).unwrap()
}

/// The content id of `bytes`.
pub fn content(bytes: &[u8]) -> ContentId {
    ContentId::of(bytes)
}

/// Polls `future` once, with a waker that does nothing: its output if it completed.
pub fn poll_once<F: Future>(future: F) -> Option<F::Output> {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut context) {
        Poll::Ready(output) => Some(output),
        Poll::Pending => None,
    }
}

/// The output of a future that must complete on its first poll.
pub fn now<F: Future>(future: F) -> F::Output {
    poll_once(future).expect("the future completed on its first poll")
}

/// A runtime of one thread, which runs the blocking work of the real environment.
pub fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// A new, empty folder under the build's folder for tests.
pub fn scratch_dir(env: &RealEnv, what: &str) -> PathBuf {
    let mut name = format!("urd-vfs-{what}-");
    for byte in &env.random_u64().unwrap().to_le_bytes()[..6] {
        write!(name, "{byte:02x}").unwrap();
    }
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    env.fs().create_dir_all(&dir).unwrap();
    dir
}

/// Removes `dir` and everything in it.
pub fn remove_tree(env: &RealEnv, dir: &Path) {
    for entry in env.fs().read_dir(dir).unwrap() {
        let path = dir.join(&entry.name);
        match entry.kind {
            EntryKind::Dir => remove_tree(env, &path),
            EntryKind::File | EntryKind::Symlink | EntryKind::Other => {
                env.fs().remove_file(&path).unwrap();
            }
        }
    }
    env.fs().remove_dir(dir).unwrap();
}

/// A workspace on the real disk, with its state in memory.
pub type MemVfs = Vfs<RealEnv, MemSource, StoreOverlay<RealEnv, MemMeta>>;

/// Where a workspace on the real disk lives, to open it again.
#[derive(Clone)]
pub struct Place {
    pub env: RealEnv,
    pub dir: PathBuf,
    pub meta: MemMeta,
    pub source: MemSource,
    pub base: TreeId,
    pub options: Options,
}

impl Place {
    /// A new place in a scratch folder.
    pub fn new(what: &str, source: MemSource, base: TreeId, options: Options) -> Self {
        let env = RealEnv::new();
        let dir = scratch_dir(&env, what);
        Self {
            env,
            dir,
            meta: MemMeta::new(),
            source,
            base,
            options,
        }
    }

    /// Opens the workspace: new the first time, as the state left it after.
    pub async fn open(&self) -> MemVfs {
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
            self.options.clone(),
        )
        .await
        .unwrap()
    }

    /// Removes the folder.
    pub fn remove(&self) {
        remove_tree(&self.env, &self.dir);
    }
}
