//! The model test of a mount: random calls made through the kernel on a workspace mounted at
//! a folder, and the same calls on a folder of the local disk that holds the same base (the
//! model). Each call answers the same on both, value or error. At the end both trees are the
//! same, the workspace's status names the files that differ from the base, and the
//! workspace, mounted again, shows the same tree.
//!
//! A fixed run of cases is part of the normal tests; `URD_MOUNT_MODEL_CASES` runs more.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use proptest::prelude::*;
use rustix::fs::{AtFlags, CWD, Mode, OFlags, RenameFlags, Timespec, Timestamps};
use urd_node::mount::ServeOptions;
use urd_types::changeset::FileKind;
use urd_types::id::ContentId;
use urd_vfs::{FileInfo, MemSource};

use crate::support::{
    BaseItem, NOT_TEXT, Place, REMOVES_OPEN_FILES, RENAME_FLAGS, Scratch, build, can_mount, kept,
    materialize, one_at_a_time, runtime, shown,
};

const NAMES: [&str; 4] = ["a", "b", "c", "d"];

/// Bytes that differ from one place to the next, from a seed.
fn pattern(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|index| seed.wrapping_add((index % 251) as u8))
        .collect()
}

/// A path of one to three names, short ones more often: calls meet the same few files.
fn path() -> impl Strategy<Value = String> {
    let depth = prop_oneof![4 => Just(1usize), 3 => Just(2usize), 1 => Just(3usize)];
    depth
        .prop_flat_map(|depth| prop::collection::vec(prop::sample::select(NAMES.to_vec()), depth))
        .prop_map(|names| names.join("/"))
}

fn data() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        4 => prop::collection::vec(any::<u8>(), 0..64),
        1 => (any::<u8>(), 65_000usize..70_000).prop_map(|(seed, len)| pattern(seed, len)),
    ]
}

fn base_item() -> impl Strategy<Value = BaseItem> {
    prop_oneof![
        5 => (any::<bool>(), data()).prop_map(|(exec, data)| BaseItem::File { exec, data }),
        1 => prop::sample::select(NAMES.to_vec())
            .prop_map(|name| BaseItem::Link(name.as_bytes().to_vec())),
        1 => Just(BaseItem::Dir),
    ]
}

/// How a file is opened.
#[derive(Clone, Copy, Debug)]
enum Access {
    Read,
    Write,
    ReadWrite,
}

#[derive(Clone, Debug)]
enum Op {
    Create {
        path: String,
        mode: u32,
        exclusive: bool,
        truncate: bool,
    },
    Open {
        path: String,
        access: Access,
        append: bool,
        truncate: bool,
    },
    Close {
        handle: usize,
    },
    Write {
        handle: usize,
        offset: u64,
        len: usize,
        seed: u8,
    },
    Read {
        handle: usize,
        offset: u64,
        len: usize,
    },
    Ftruncate {
        handle: usize,
        size: u64,
    },
    Fsync {
        handle: usize,
    },
    Fstat {
        handle: usize,
    },
    Truncate {
        path: String,
        size: u64,
    },
    Chmod {
        path: String,
        mode: u32,
    },
    SetTimes {
        path: String,
        secs: i64,
        nanos: u32,
    },
    Rename {
        from: String,
        to: String,
        flags: u8,
    },
    Unlink {
        path: String,
    },
    Mkdir {
        path: String,
        mode: u32,
    },
    Rmdir {
        path: String,
    },
    Symlink {
        path: String,
        target: String,
    },
    Readlink {
        path: String,
    },
    List {
        path: Option<String>,
    },
    Stat {
        path: String,
        follow: bool,
    },
}

const OFFSETS: [u64; 7] = [0, 1, 100, 4095, 4096, 65_550, 131_000];
const SIZES: [u64; 6] = [0, 1, 50, 4096, 65_550, 70_000];

fn op() -> impl Strategy<Value = Op> {
    let handle = 0usize..8;
    prop_oneof![
        3 => (
            path(),
            prop::sample::select(vec![0o600u32, 0o644, 0o755, 0o777, 0o444]),
            any::<bool>(),
            any::<bool>()
        )
            .prop_map(|(path, mode, exclusive, truncate)| Op::Create {
                path,
                mode,
                exclusive,
                truncate
            }),
        3 => (
            path(),
            prop::sample::select(vec![Access::Read, Access::Write, Access::ReadWrite]),
            any::<bool>(),
            any::<bool>()
        )
            .prop_map(|(path, access, append, truncate)| Op::Open {
                path,
                access,
                append,
                truncate
            }),
        2 => handle.clone().prop_map(|handle| Op::Close { handle }),
        4 => (
            handle.clone(),
            prop::sample::select(OFFSETS.to_vec()),
            prop_oneof![3 => 0usize..200, 1 => 4000usize..9000],
            any::<u8>()
        )
            .prop_map(|(handle, offset, len, seed)| Op::Write {
                handle,
                offset,
                len,
                seed
            }),
        3 => (
            handle.clone(),
            prop::sample::select(OFFSETS.to_vec()),
            prop_oneof![1 => 0usize..300, 1 => 60_000usize..140_000]
        )
            .prop_map(|(handle, offset, len)| Op::Read {
                handle,
                offset,
                len
            }),
        1 => (handle.clone(), prop::sample::select(SIZES.to_vec()))
            .prop_map(|(handle, size)| Op::Ftruncate { handle, size }),
        1 => handle.clone().prop_map(|handle| Op::Fsync { handle }),
        1 => handle.prop_map(|handle| Op::Fstat { handle }),
        1 => (path(), prop::sample::select(SIZES.to_vec()))
            .prop_map(|(path, size)| Op::Truncate { path, size }),
        1 => (
            path(),
            prop::sample::select(vec![0o644u32, 0o755, 0o600, 0o700, 0o444])
        )
            .prop_map(|(path, mode)| Op::Chmod { path, mode }),
        1 => (
            path(),
            prop::sample::select(vec![1i64, 1_000_000_000, 1_700_000_000]),
            prop::sample::select(vec![0u32, 1, 999_999_999])
        )
            .prop_map(|(path, secs, nanos)| Op::SetTimes { path, secs, nanos }),
        3 => (path(), path(), prop::sample::select(vec![0u8, 1, 2]))
            .prop_map(|(from, to, flags)| Op::Rename { from, to, flags }),
        2 => path().prop_map(|path| Op::Unlink { path }),
        2 => (path(), prop::sample::select(vec![0o755u32, 0o700]))
            .prop_map(|(path, mode)| Op::Mkdir { path, mode }),
        1 => path().prop_map(|path| Op::Rmdir { path }),
        1 => (path(), prop::sample::select(NAMES.to_vec()))
            .prop_map(|(path, target)| Op::Symlink {
                path,
                target: target.to_owned()
            }),
        1 => path().prop_map(|path| Op::Readlink { path }),
        2 => prop::option::of(path()).prop_map(|path| Op::List { path }),
        2 => (path(), any::<bool>()).prop_map(|(path, follow)| Op::Stat { path, follow }),
    ]
}

/// What a file looks like to `stat`, past what differs between filesystems: a directory's
/// size and link count, and the times.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    kind: u32,
    perm: u32,
    size: Option<u64>,
    nlink: Option<u64>,
}

impl Seen {
    fn of(meta: &fs::Metadata) -> Self {
        let kind = meta.mode() & 0o170_000;
        let dir = kind == 0o040_000;
        Self {
            kind,
            perm: meta.mode() & 0o7777,
            size: (!dir).then_some(meta.size()),
            nlink: (kind == 0o100_000).then_some(meta.nlink()),
        }
    }
}

/// The answer of a call that succeeded.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Done,
    Count(usize),
    Bytes(Vec<u8>),
    Names(Vec<Vec<u8>>),
    Stat(Seen),
    Time(i64, i64),
}

type Answered = Result<Answer, i32>;

fn raw(error: rustix::io::Errno) -> i32 {
    error.raw_os_error()
}

fn io_raw(error: &io::Error) -> i32 {
    error.raw_os_error().unwrap_or(-1)
}

/// One side of the test: the folder its calls go to, and the files it holds open.
struct Side {
    root: PathBuf,
    handles: Vec<OwnedFd>,
}

impl Side {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            handles: Vec::new(),
        }
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    fn handle(&self, index: usize) -> Option<&OwnedFd> {
        if self.handles.is_empty() {
            None
        } else {
            Some(&self.handles[index % self.handles.len()])
        }
    }

    fn open(&mut self, path: &str, flags: OFlags, mode: u32) -> Answered {
        let fd = rustix::fs::openat(
            CWD,
            self.at(path),
            flags | OFlags::CLOEXEC,
            Mode::from_raw_mode(mode),
        )
        .map_err(raw)?;
        self.handles.push(fd);
        Ok(Answer::Done)
    }

    /// Makes the call `op`; `None` for a call on a handle when none is open.
    fn apply(&mut self, op: &Op) -> Option<Answered> {
        Some(match op {
            Op::Create {
                path,
                mode,
                exclusive,
                truncate,
            } => {
                let mut flags = OFlags::CREATE | OFlags::RDWR;
                if *exclusive {
                    flags |= OFlags::EXCL;
                }
                if *truncate {
                    flags |= OFlags::TRUNC;
                }
                self.open(path, flags, *mode)
            }
            Op::Open {
                path,
                access,
                append,
                truncate,
            } => {
                let mut flags = match access {
                    Access::Read => OFlags::RDONLY,
                    Access::Write => OFlags::WRONLY,
                    Access::ReadWrite => OFlags::RDWR,
                };
                if *append {
                    flags |= OFlags::APPEND;
                }
                // A truncation needs a file open for writing.
                if *truncate && !matches!(access, Access::Read) {
                    flags |= OFlags::TRUNC;
                }
                self.open(path, flags, 0)
            }
            Op::Close { handle } => {
                if self.handles.is_empty() {
                    return None;
                }
                let index = handle % self.handles.len();
                drop(self.handles.remove(index));
                Ok(Answer::Done)
            }
            Op::Write {
                handle,
                offset,
                len,
                seed,
            } => {
                let fd = self.handle(*handle)?;
                rustix::io::pwrite(fd, &pattern(*seed, *len), *offset)
                    .map(Answer::Count)
                    .map_err(raw)
            }
            Op::Read {
                handle,
                offset,
                len,
            } => {
                let fd = self.handle(*handle)?;
                let mut buf = vec![0; *len];
                rustix::io::pread(fd, &mut buf, *offset)
                    .map(|read| {
                        buf.truncate(read);
                        Answer::Bytes(buf)
                    })
                    .map_err(raw)
            }
            Op::Ftruncate { handle, size } => {
                let fd = self.handle(*handle)?;
                rustix::fs::ftruncate(fd, *size)
                    .map(|()| Answer::Done)
                    .map_err(raw)
            }
            Op::Fsync { handle } => {
                let fd = self.handle(*handle)?;
                rustix::fs::fsync(fd).map(|()| Answer::Done).map_err(raw)
            }
            Op::Fstat { handle } => {
                let fd = self.handle(*handle)?;
                rustix::fs::fstat(fd)
                    .map(|stat| {
                        // The link count of a file removed while open is not compared:
                        // whether it shows 0 is the filesystem's choice.
                        let kind = stat.st_mode & 0o170_000;
                        Answer::Stat(Seen {
                            kind,
                            perm: stat.st_mode & 0o7777,
                            size: (kind != 0o040_000).then_some(stat.st_size as u64),
                            nlink: None,
                        })
                    })
                    .map_err(raw)
            }
            Op::Truncate { path, size } => fs::OpenOptions::new()
                .write(true)
                .open(self.at(path))
                .and_then(|file| file.set_len(*size))
                .map(|()| Answer::Done)
                .map_err(|error| io_raw(&error)),
            Op::Chmod { path, mode } => {
                let at = self.at(path);
                // A directory keeps its owner's rights, also through a link: else nothing
                // below it can be seen or removed.
                let mode = match fs::metadata(&at) {
                    Ok(meta) if meta.is_dir() => mode | 0o700,
                    _ => *mode,
                };
                rustix::fs::chmodat(CWD, &at, Mode::from_raw_mode(mode), AtFlags::empty())
                    .map(|()| Answer::Done)
                    .map_err(raw)
            }
            Op::SetTimes { path, secs, nanos } => {
                let at = self.at(path);
                let time = Timespec {
                    tv_sec: *secs,
                    tv_nsec: (*nanos).into(),
                };
                rustix::fs::utimensat(
                    CWD,
                    &at,
                    &Timestamps {
                        last_access: time,
                        last_modification: time,
                    },
                    AtFlags::empty(),
                )
                .map_err(raw)
                .and_then(|()| fs::metadata(&at).map_err(|error| io_raw(&error)))
                .map(|meta| Answer::Time(meta.mtime(), meta.mtime_nsec()))
            }
            Op::Rename { from, to, flags } => {
                let flags = match flags {
                    // A mount that takes no flags renames as `rename(2)` does, on both sides.
                    _ if !RENAME_FLAGS => RenameFlags::empty(),
                    0 => RenameFlags::empty(),
                    1 => RenameFlags::NOREPLACE,
                    _ => RenameFlags::EXCHANGE,
                };
                rustix::fs::renameat_with(CWD, self.at(from), CWD, self.at(to), flags)
                    .map(|()| Answer::Done)
                    .map_err(raw)
            }
            Op::Unlink { path } => rustix::fs::unlinkat(CWD, self.at(path), AtFlags::empty())
                .map(|()| Answer::Done)
                .map_err(raw),
            Op::Mkdir { path, mode } => {
                rustix::fs::mkdirat(CWD, self.at(path), Mode::from_raw_mode(*mode))
                    .map(|()| Answer::Done)
                    .map_err(raw)
            }
            Op::Rmdir { path } => rustix::fs::unlinkat(CWD, self.at(path), AtFlags::REMOVEDIR)
                .map(|()| Answer::Done)
                .map_err(raw),
            Op::Symlink { path, target } => {
                rustix::fs::symlinkat(target.as_str(), CWD, self.at(path))
                    .map(|()| Answer::Done)
                    .map_err(raw)
            }
            Op::Readlink { path } => rustix::fs::readlinkat(CWD, self.at(path), Vec::new())
                .map(|target| Answer::Bytes(target.into_bytes()))
                .map_err(raw),
            Op::List { path } => {
                let at = path
                    .as_deref()
                    .map_or_else(|| self.root.clone(), |path| self.at(path));
                fs::read_dir(at)
                    .and_then(|entries| {
                        let mut names = entries
                            .map(|entry| entry.map(|entry| entry.file_name().as_bytes().to_vec()))
                            .filter(|name| name.as_ref().map_or(true, |name| shown(name)))
                            .collect::<io::Result<Vec<_>>>()?;
                        names.sort();
                        Ok(Answer::Names(names))
                    })
                    .map_err(|error| io_raw(&error))
            }
            Op::Stat { path, follow } => {
                let at = self.at(path);
                let meta = if *follow {
                    fs::metadata(at)
                } else {
                    fs::symlink_metadata(at)
                };
                meta.map(|meta| Answer::Stat(Seen::of(&meta)))
                    .map_err(|error| io_raw(&error))
            }
        })
    }
}

/// A node of a tree as the test compares it.
#[derive(Debug, PartialEq, Eq)]
enum Node {
    Dir { perm: u32 },
    File { perm: u32, data: Vec<u8> },
    Link(Vec<u8>),
}

/// The tree below `root`, by path, without `root` itself.
fn tree(root: &Path) -> BTreeMap<String, Node> {
    let mut tree = BTreeMap::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            if !shown(entry.file_name().as_bytes()) {
                continue;
            }
            let name = entry.file_name().to_str().unwrap().to_owned();
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let at = entry.path();
            let meta = fs::symlink_metadata(&at).unwrap();
            let perm = meta.permissions().mode() & 0o7777;
            let node = if meta.is_dir() {
                stack.push((at, path.clone()));
                Node::Dir { perm }
            } else if meta.is_symlink() {
                Node::Link(fs::read_link(&at).unwrap().as_os_str().as_bytes().to_vec())
            } else {
                Node::File {
                    perm,
                    data: fs::read(&at).unwrap(),
                }
            };
            tree.insert(path, node);
        }
    }
    tree
}

/// The files of `tree` as a status sees them.
fn files(tree: &BTreeMap<String, Node>) -> BTreeMap<String, FileInfo> {
    tree.iter()
        .filter_map(|(path, node)| {
            let info = match node {
                Node::Dir { .. } => return None,
                Node::File { perm, data } => FileInfo {
                    kind: if perm & 0o100 == 0 {
                        FileKind::Regular
                    } else {
                        FileKind::Executable
                    },
                    content: ContentId::of(data),
                    size: data.len() as u64,
                },
                Node::Link(target) => FileInfo {
                    kind: FileKind::Symlink,
                    content: ContentId::of(target),
                    size: target.len() as u64,
                },
            };
            Some((path.clone(), info))
        })
        .collect()
}

/// What differs between the files `before` and `after`: each path, with its file before and
/// after.
type Diff = Vec<(String, Option<FileInfo>, Option<FileInfo>)>;

fn diff(before: &BTreeMap<String, FileInfo>, after: &BTreeMap<String, FileInfo>) -> Diff {
    let mut paths: Vec<&String> = before.keys().chain(after.keys()).collect();
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .filter_map(|path| {
            let (was, now) = (before.get(path).copied(), after.get(path).copied());
            (was != now).then(|| (path.clone(), was, now))
        })
        .collect()
}

/// Whether the mount's answer `got` to `op` is the refusal passthrough allows: `ETXTBSY`
/// for an open that writes or truncates, or a truncation, of a file open to read.
fn busy(op: &Op, got: Option<&Answered>) -> bool {
    let writes = match op {
        Op::Open {
            access, truncate, ..
        } => !matches!(access, Access::Read) || *truncate,
        Op::Create { .. } | Op::Truncate { .. } => true,
        _ => false,
    };
    writes && got == Some(&Err(raw(rustix::io::Errno::TXTBSY)))
}

/// Runs `ops` on a mount of the base `items` and on a model folder that holds it, and
/// checks each answer, the trees, the status, and the tree once mounted again.
fn check(items: &[(String, BaseItem)], ops: &[Op]) -> Result<(), TestCaseError> {
    let _one = one_at_a_time();
    let scratch = Scratch::new("model");
    let kept = kept(items);
    let source = MemSource::new();
    let base = build(&source, &kept);
    let model_root = scratch.path("model");
    materialize(&model_root, &kept);
    let place = Place::new(&scratch.path("state"), source, base);
    let mount_root = scratch.path("mount");
    let rt = runtime();
    let served = rt.block_on(place.serve(&mount_root, ServeOptions::default()));
    // On a mount the privileged helper made, whose large files are passed through.
    let passthrough = served.passthrough();
    let mut model = Side::new(model_root.clone());
    let mut mount = Side::new(mount_root.clone());
    prop_assert_eq!(tree(&mount_root), tree(&model_root), "the base, mounted");
    for (step, op) in ops.iter().enumerate() {
        if !REMOVES_OPEN_FILES && matches!(op, Op::Rmdir { .. } | Op::Rename { .. }) {
            // A file removed while open stays in its folder under another name until it is
            // closed: closed on both sides first, its folder can go.
            model.handles.clear();
            mount.handles.clear();
        }
        let got = mount.apply(op);
        if passthrough && busy(op, got.as_ref()) {
            // The divergence passthrough allows: a write to a file while it is open to read
            // is refused, as a running program's file is. The model makes no call.
            continue;
        }
        let expected = model.apply(op);
        prop_assert_eq!(&got, &expected, "step {}: {:?}", step, op);
    }
    model.handles.clear();
    mount.handles.clear();
    let want = tree(&model_root);
    prop_assert_eq!(&tree(&mount_root), &want, "the trees after the calls");
    let status = rt.block_on(served.vfs().status()).unwrap();
    let got: Diff = status
        .changes
        .iter()
        .filter(|change| {
            // A file removed while open goes once closed, maybe not yet.
            let name = change.path.as_str().rsplit('/').next().unwrap_or_default();
            shown(name.as_bytes())
        })
        .map(|change| (change.path.as_str().to_owned(), change.before, change.after))
        .collect();
    let base_files = files(&tree_of_base(&kept));
    prop_assert_eq!(got, diff(&base_files, &files(&want)), "the status");
    rt.block_on(served.unmount()).unwrap();
    let served = rt.block_on(place.serve(&mount_root, ServeOptions::default()));
    prop_assert_eq!(&tree(&mount_root), &want, "the tree, mounted again");
    rt.block_on(served.unmount()).unwrap();
    Ok(())
}

/// The base as the test compares trees.
fn tree_of_base(kept: &BTreeMap<String, BaseItem>) -> BTreeMap<String, Node> {
    kept.iter()
        .map(|(path, item)| {
            let node = match item {
                BaseItem::Dir => Node::Dir { perm: 0o755 },
                BaseItem::File { exec, data } => Node::File {
                    perm: if *exec { 0o755 } else { 0o644 },
                    data: data.clone(),
                },
                BaseItem::Link(target) => Node::Link(target.clone()),
            };
            (path.clone(), node)
        })
        .collect()
}

fn cases() -> u32 {
    std::env::var("URD_MOUNT_MODEL_CASES")
        .ok()
        .and_then(|cases| cases.parse().ok())
        .unwrap_or(24)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_mount_answers_as_a_folder_of_the_disk_holding_the_same_files(
        items in prop::collection::vec((path(), base_item()), 0..20),
        ops in prop::collection::vec(op(), 1..80),
    ) {
        if can_mount() {
            check(&items, &ops)?;
        }
    }
}

#[test]
fn a_mount_shows_its_base_and_takes_writes() {
    if !can_mount() {
        return;
    }
    let items = vec![
        (
            "src/main.rs".to_owned(),
            BaseItem::File {
                exec: false,
                data: b"fn main() {}\n".to_vec(),
            },
        ),
        (
            "run.sh".to_owned(),
            BaseItem::File {
                exec: true,
                data: pattern(7, 70_000),
            },
        ),
        ("link".to_owned(), BaseItem::Link(b"run.sh".to_vec())),
        ("empty".to_owned(), BaseItem::Dir),
    ];
    let ops = vec![
        Op::List { path: None },
        Op::Read {
            handle: 0,
            offset: 0,
            len: 10,
        },
        Op::Open {
            path: "run.sh".to_owned(),
            access: Access::ReadWrite,
            append: false,
            truncate: false,
        },
        Op::Read {
            handle: 0,
            offset: 65_550,
            len: 10_000,
        },
        Op::Write {
            handle: 0,
            offset: 65_550,
            len: 100,
            seed: 3,
        },
        Op::Create {
            path: "src/lib.rs".to_owned(),
            mode: 0o644,
            exclusive: true,
            truncate: false,
        },
        Op::Write {
            handle: 1,
            offset: 0,
            len: 5,
            seed: 9,
        },
        Op::Rename {
            from: "src".to_owned(),
            to: "empty".to_owned(),
            flags: 2,
        },
        Op::Stat {
            path: "link".to_owned(),
            follow: true,
        },
        Op::Readlink {
            path: "link".to_owned(),
        },
    ];
    check(&items, &ops).unwrap();
}

/// A file's name is bytes: those that are no text are refused, by the core, as any
/// filesystem refuses a name it can't keep.
#[test]
fn a_name_that_is_no_text_is_refused() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("name");
    let source = MemSource::new();
    let base = build(&source, &BTreeMap::new());
    let place = Place::new(&scratch.path("state"), source, base);
    let top = scratch.path("mount");
    let rt = runtime();
    let served = rt.block_on(place.serve(&top, ServeOptions::default()));
    let bad = top.join(OsStr::from_bytes(b"caf\xe9"));
    let error = fs::write(&bad, b"x").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(NOT_TEXT.raw_os_error()));
    rt.block_on(served.unmount()).unwrap();
}
