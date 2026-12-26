//! The tool of the comparison: serves a workspace through a layer, and runs the checks and
//! the measurements on a mount or at the protocol level.
//!
//! ```text
//! urd-nfs-spike serve --layer ours|nfsserve|nfsserve-stable|fuse --base SPEC [--next SPEC]
//!               --state DIR [--port P] [--mountpoint DIR] [--control SOCK] [--repo DIR]
//!               [--sync-writes] [--touch DIR]
//! urd-nfs-spike materialize --base SPEC --to DIR [--repo DIR]
//! urd-nfs-spike model --mount DIR --model DIR --cases N --steps N --seed S [--nfs]
//! urd-nfs-spike compare --a DIR --b DIR
//! urd-nfs-spike stale --mount DIR --control SOCK --base SPEC --next SPEC [--hold N] [--timeout S]
//! urd-nfs-spike bench --dir DIR --base SPEC --workload find|ls|stat|read1000|big [--label L]
//! urd-nfs-spike proto --addr HOST:PORT [--label L] [--count N]
//! urd-nfs-spike restart --mount DIR --pid PID --script FILE
//! ```

#![allow(
    clippy::pedantic,
    clippy::style,
    clippy::complexity,
    clippy::panic,
    missing_docs,
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "a throwaway tool of measurement"
)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, CWD, Mode, OFlags, RenameFlags, Timespec, Timestamps};
use urd_env::{Env, RealEnv};
use urd_nfs_spike::base::{self, Item, Items, Rng};
use urd_nfs_spike::norefs::NoRefs;
use urd_nfs_spike::workspace::{self, SpikeVfs};
use urd_nfs_spike::{client, handles, ours, theirs};
use urd_vfs::{MemSource, MoveLabels};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = args.split_first() else {
        eprintln!(
            "usage: urd-nfs-spike serve|materialize|model|compare|stale|bench|proto|restart ..."
        );
        std::process::exit(2);
    };
    let opts = Opts::parse(rest);
    let outcome = match command.as_str() {
        "serve" => serve(&opts),
        "materialize" => materialize(&opts),
        "model" => model(&opts),
        "compare" => compare(&opts),
        "stale" => stale(&opts),
        "bench" => bench(&opts),
        "proto" => proto(&opts),
        "restart" => restart(&opts),
        "ask" => ask(
            Path::new(opts.get("control").unwrap_or("control")),
            opts.opt("command").unwrap_or("stats"),
        )
        .map(|answer| println!("{answer}")),
        other => Err(io::Error::other(format!("no command {other}"))),
    };
    if let Err(error) = outcome {
        eprintln!("urd-nfs-spike {command}: {error}");
        std::process::exit(1);
    }
}

/// `--name value` pairs, and flags.
struct Opts(BTreeMap<String, String>);

impl Opts {
    fn parse(args: &[String]) -> Self {
        let mut map = BTreeMap::new();
        let mut at = 0;
        while at < args.len() {
            let key = args[at].trim_start_matches("--").to_owned();
            match args.get(at + 1) {
                Some(value) if !value.starts_with("--") => {
                    map.insert(key, value.clone());
                    at += 2;
                }
                _ => {
                    map.insert(key, String::new());
                    at += 1;
                }
            }
        }
        Self(map)
    }

    fn get(&self, key: &str) -> io::Result<&str> {
        self.0
            .get(key)
            .map(String::as_str)
            .ok_or_else(|| io::Error::other(format!("--{key} is missing")))
    }

    fn opt(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    fn num(&self, key: &str, default: u64) -> u64 {
        self.opt(key)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }

    fn flag(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    fn repo(&self) -> PathBuf {
        PathBuf::from(self.opt("repo").unwrap_or("."))
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("a runtime")
}

// ---------------------------------------------------------------------------------------
// serve

fn serve(opts: &Opts) -> io::Result<()> {
    let layer = opts.get("layer")?.to_owned();
    let state = PathBuf::from(opts.get("state")?);
    let repo = opts.repo();
    let started = Instant::now();
    let source = MemSource::new();
    let base_items = base::load(opts.get("base")?, &repo)?;
    let base = base::build(&source, &base_items);
    drop(base_items);
    let next = match opts.opt("next") {
        Some(spec) => {
            let items = base::load(spec, &repo)?;
            Some(base::build(&source, &items))
        }
        None => None,
    };
    let built = started.elapsed();
    let rt = runtime();
    rt.block_on(async move {
        let env = RealEnv::new();
        let vfs = Arc::new(workspace::open(&env, &state, source, base).await?);
        let salt = workspace::salt(&env, &state)?;
        let verifier = env.random_u64()?;
        let port = opts.num("port", 0) as u16;
        let mut fuse = None;
        let mut ours_server = None;
        let mut theirs_fs = None;
        let bound;
        match layer.as_str() {
            "ours" => {
                let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
                bound = listener.local_addr()?.port();
                let mut server = ours::Server::new(Arc::new(NoRefs(Arc::clone(&vfs))), salt, verifier);
                server.stable_meta = opts.flag("stable-meta");
                let server = Arc::new(server);
                ours_server = Some(Arc::clone(&server));
                tokio::spawn(server.serve(listener));
            }
            "nfsserve" | "nfsserve-stable" => {
                use nfsserve::tcp::{NFSTcp, NFSTcpListener};
                let stable = (layer == "nfsserve-stable").then_some(salt);
                let mut fs = theirs::Theirs::new(Arc::new(NoRefs(Arc::clone(&vfs))), stable, opts.flag("sync-writes"));
                fs.stable_meta = opts.flag("stable-meta");
                let listener = NFSTcpListener::bind(&format!("127.0.0.1:{port}"), fs).await?;
                bound = listener.get_listen_port();
                theirs_fs = Some(());
                tokio::spawn(async move {
                    let _ = listener.handle_forever().await;
                });
            }
            "fuse" => {
                let at = PathBuf::from(opts.get("mountpoint")?);
                fuse = Some(fuse_mount(&env, &vfs, &at).await?);
                bound = 0;
            }
            other => return Err(io::Error::other(format!("no layer {other}"))),
        }
        let _ = theirs_fs;
        println!(
            "ready layer={layer} port={bound} pid={} built_ms={}",
            std::process::id(),
            built.as_millis()
        );
        io::stdout().flush()?;
        // The daemon syncs every 5 s.
        let syncing = Arc::clone(&vfs);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let _ = syncing.sync().await;
            }
        });
        let control = opts.opt("control").map(PathBuf::from);
        let touch = opts.opt("touch").map(PathBuf::from);
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let listener = match &control {
            Some(path) => {
                let _ = fs::remove_file(path);
                Some(tokio::net::UnixListener::bind(path)?)
            }
            None => None,
        };
        loop {
            let accepted = async {
                match &listener {
                    Some(listener) => listener.accept().await.map(|(stream, _)| stream),
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = term.recv() => break,
                _ = tokio::signal::ctrl_c() => break,
                stream = accepted => {
                    let stream = stream?;
                    let quit = control_session(stream, &vfs, next, fuse.as_ref(), ours_server.as_deref(), touch.as_deref()).await?;
                    if quit {
                        break;
                    }
                }
            }
        }
        // Stop: answer nothing more, close the handles kept, make every change durable.
        urd_nfs_spike::norefs::stop();
        if let Some(server) = &ours_server {
            handles::close_all(&*vfs, &server.handles).await;
        }
        if let Some(served) = fuse {
            let _ = served.unmount().await;
        }
        vfs.sync().await.map_err(|error| io::Error::other(error.to_string()))?;
        let _ = vfs.overlay().close().await;
        if let Some(path) = control {
            let _ = fs::remove_file(path);
        }
        Ok::<(), io::Error>(())
    })?;
    rt.shutdown_timeout(Duration::from_millis(200));
    Ok(())
}

#[cfg(target_os = "linux")]
type Served = urd_node::mount::Served<
    RealEnv,
    MemSource,
    urd_vfs::StoreOverlay<RealEnv, urd_meta::LocalMeta<RealEnv>>,
>;

#[cfg(target_os = "linux")]
async fn fuse_mount(env: &RealEnv, vfs: &Arc<SpikeVfs>, at: &Path) -> io::Result<Served> {
    urd_node::mount::Served::new(
        env,
        Arc::clone(vfs),
        at,
        urd_node::mount::ServeOptions::default(),
    )
    .await
}

/// The daemon's FUSE mount is Linux's only: elsewhere there is none.
#[cfg(not(target_os = "linux"))]
enum Served {}

#[cfg(not(target_os = "linux"))]
impl Served {
    async fn invalidate(&self) -> io::Result<usize> {
        match *self {}
    }

    async fn unmount(self) -> io::Result<()> {
        match self {}
    }
}

#[cfg(not(target_os = "linux"))]
async fn fuse_mount(_: &RealEnv, _: &Arc<SpikeVfs>, _: &Path) -> io::Result<Served> {
    Err(io::Error::other("the FUSE mount is Linux's only"))
}

/// One connection of the control socket: a command per line, an answer per line.
async fn control_session(
    stream: tokio::net::UnixStream,
    vfs: &Arc<SpikeVfs>,
    next: Option<urd_types::id::TreeId>,
    fuse: Option<&Served>,
    ours_server: Option<&ours::Server<NoRefs<SpikeVfs>>>,
    touch: Option<&Path>,
) -> io::Result<bool> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let (read, mut write) = stream.into_split();
    let mut lines = tokio::io::BufReader::new(read).lines();
    while let Some(line) = lines.next_line().await? {
        let answer = match line.trim() {
            "move" => {
                let Some(to) = next else {
                    write.write_all(b"error no next base\n").await?;
                    continue;
                };
                let token = vfs.token();
                let started = Instant::now();
                let report = vfs
                    .move_base(to, &MoveLabels::default())
                    .await
                    .map_err(|error| io::Error::other(error.to_string()))?;
                let moved = started.elapsed();
                let notify_started = Instant::now();
                // A FUSE mount tells the kernel; NFS has no way to.
                let (count, sent) = match fuse {
                    Some(served) => {
                        let sent = served.invalidate().await?;
                        (sent, sent)
                    }
                    None => (vfs.take_invalidations().len(), 0),
                };
                let notified = notify_started.elapsed();
                let paths: Vec<String> = vfs
                    .since(token)
                    .entries
                    .iter()
                    .flat_map(|entry| {
                        entry
                            .paths()
                            .map(|path| path.as_str().to_owned())
                            .collect::<Vec<_>>()
                    })
                    .collect();
                let touched = match touch {
                    Some(top) => {
                        let top = top.to_path_buf();
                        let paths = paths.clone();
                        let started = Instant::now();
                        let count = tokio::task::spawn_blocking(move || touch_paths(&top, &paths))
                            .await
                            .unwrap_or(0);
                        format!(
                            " touched={count} touch_ms={:.1}",
                            started.elapsed().as_secs_f64() * 1e3
                        )
                    }
                    None => String::new(),
                };
                format!(
                    "moved ms={:.1} invalidations={count} sent={sent} notify_ms={:.1} journal_paths={} conflicts={}{touched}\n",
                    moved.as_secs_f64() * 1e3,
                    notified.as_secs_f64() * 1e3,
                    paths.len(),
                    report.conflicts.len()
                )
            }
            "sync" => {
                vfs.sync()
                    .await
                    .map_err(|error| io::Error::other(error.to_string()))?;
                "synced\n".to_owned()
            }
            "stats" => match ours_server {
                Some(server) => {
                    use std::sync::atomic::Ordering::Relaxed;
                    let procs: Vec<String> = server
                        .stats
                        .procs
                        .iter()
                        .enumerate()
                        .filter(|(_, n)| n.load(Relaxed) > 0)
                        .map(|(p, n)| format!("{}:{}", proc_name(p), n.load(Relaxed)))
                        .collect();
                    format!(
                        "inline={} later={} handles={} inodes={} procs={}\n",
                        server.stats.inline.load(Relaxed),
                        server.stats.later.load(Relaxed),
                        server.handles.len(),
                        vfs.loaded_inodes(),
                        procs.join(",")
                    )
                }
                None => format!("inodes={}\n", vfs.loaded_inodes()),
            },
            "quit" => {
                write.write_all(b"bye\n").await?;
                return Ok(true);
            }
            other => format!("error unknown {other}\n"),
        };
        write.write_all(answer.as_bytes()).await?;
    }
    Ok(false)
}

fn proc_name(proc_: usize) -> &'static str {
    [
        "null",
        "getattr",
        "setattr",
        "lookup",
        "access",
        "readlink",
        "read",
        "write",
        "create",
        "mkdir",
        "symlink",
        "mknod",
        "remove",
        "rmdir",
        "rename",
        "link",
        "readdir",
        "readdirplus",
        "fsstat",
        "fsinfo",
        "pathconf",
        "commit",
    ]
    .get(proc_)
    .copied()
    .unwrap_or("?")
}

/// Opens and closes each path and its folder through the mount at `top`: the client asks the
/// server again for what it cached of them (close-to-open).
fn touch_paths(top: &Path, paths: &[String]) -> usize {
    let mut seen = std::collections::BTreeSet::new();
    for path in paths {
        let mut at = path.as_str();
        loop {
            if seen.insert(at.to_owned()) {
                let _ = rustix::fs::open(
                    top.join(at),
                    OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
            }
            match at.rsplit_once('/') {
                Some((up, _)) => at = up,
                None => break,
            }
        }
    }
    if seen.insert(String::new()) {
        let _ = rustix::fs::open(top, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty());
    }
    seen.len()
}

// ---------------------------------------------------------------------------------------
// materialize, compare

/// How a node of the mount differs from the model's.
fn describe(mount: Option<&Node>, model: Option<&Node>) -> String {
    let show = |node: Option<&Node>| match node {
        None => "missing".to_owned(),
        Some(Node::Dir { perm }) => format!("dir {perm:o}"),
        Some(Node::File { perm, data }) => format!("file {perm:o} {} bytes", data.len()),
        Some(Node::Link(target)) => format!("link to {}", String::from_utf8_lossy(target)),
    };
    format!("mount {} model {}", show(mount), show(model))
}

fn materialize(opts: &Opts) -> io::Result<()> {
    let items = base::load(opts.get("base")?, &opts.repo())?;
    base::materialize(Path::new(opts.get("to")?), &items)
}

/// A node of a tree as the checks compare it.
#[derive(Debug, PartialEq, Eq)]
enum Node {
    Dir { perm: u32 },
    File { perm: u32, data: Vec<u8> },
    Link(Vec<u8>),
}

fn tree(root: &Path) -> io::Result<BTreeMap<String, Node>> {
    let mut tree = BTreeMap::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let at = entry.path();
            let meta = fs::symlink_metadata(&at)?;
            let perm = meta.permissions().mode() & 0o7777;
            let node = if meta.is_dir() {
                stack.push((at, path.clone()));
                Node::Dir { perm }
            } else if meta.is_symlink() {
                Node::Link(fs::read_link(&at)?.as_os_str().as_bytes().to_vec())
            } else {
                Node::File {
                    perm,
                    data: fs::read(&at)?,
                }
            };
            tree.insert(path, node);
        }
    }
    Ok(tree)
}

fn compare(opts: &Opts) -> io::Result<()> {
    let a = tree(Path::new(opts.get("a")?))?;
    let b = tree(Path::new(opts.get("b")?))?;
    let mut differ = 0;
    let keys: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    for key in keys {
        if a.get(key) != b.get(key) {
            differ += 1;
            if differ <= 10 {
                println!("differs: {key}");
            }
        }
    }
    println!("compare paths={} differ={differ}", a.len().max(b.len()));
    if differ == 0 {
        Ok(())
    } else {
        Err(io::Error::other("the trees differ"))
    }
}

// ---------------------------------------------------------------------------------------
// model: random calls through the mount and on a folder of the disk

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

impl Op {
    fn name(&self) -> &'static str {
        match self {
            Op::Create { .. } => "create",
            Op::Open { .. } => "open",
            Op::Close { .. } => "close",
            Op::Write { .. } => "write",
            Op::Read { .. } => "read",
            Op::Ftruncate { .. } => "ftruncate",
            Op::Fsync { .. } => "fsync",
            Op::Fstat { .. } => "fstat",
            Op::Truncate { .. } => "truncate",
            Op::Chmod { .. } => "chmod",
            Op::SetTimes { .. } => "settimes",
            Op::Rename { .. } => "rename",
            Op::Unlink { .. } => "unlink",
            Op::Mkdir { .. } => "mkdir",
            Op::Rmdir { .. } => "rmdir",
            Op::Symlink { .. } => "symlink",
            Op::Readlink { .. } => "readlink",
            Op::List { .. } => "list",
            Op::Stat { .. } => "stat",
        }
    }
}

const OFFSETS: [u64; 7] = [0, 1, 100, 4095, 4096, 65_550, 131_000];
const SIZES: [u64; 6] = [0, 1, 50, 4096, 65_550, 70_000];

fn rand_path(rng: &mut Rng) -> String {
    let depth = match rng.below(8) {
        0..=3 => 1,
        4..=6 => 2,
        _ => 3,
    };
    (0..depth)
        .map(|_| *rng.pick(&base::NAMES))
        .collect::<Vec<_>>()
        .join("/")
}

/// A call drawn with the weights of the model test of the FUSE mount.
fn rand_op(rng: &mut Rng) -> Op {
    let handle = rng.below(8) as usize;
    let weights: [u64; 19] = [3, 3, 2, 4, 3, 1, 1, 1, 1, 1, 1, 3, 2, 2, 1, 1, 1, 2, 2];
    let total: u64 = weights.iter().sum();
    let mut pick = rng.below(total);
    let mut which = 0;
    for (index, weight) in weights.iter().enumerate() {
        if pick < *weight {
            which = index;
            break;
        }
        pick -= weight;
    }
    match which {
        0 => Op::Create {
            path: rand_path(rng),
            mode: *rng.pick(&[0o600, 0o644, 0o755, 0o777, 0o444]),
            exclusive: rng.below(2) == 0,
            truncate: rng.below(2) == 0,
        },
        1 => Op::Open {
            path: rand_path(rng),
            access: *rng.pick(&[Access::Read, Access::Write, Access::ReadWrite]),
            append: rng.below(2) == 0,
            truncate: rng.below(2) == 0,
        },
        2 => Op::Close { handle },
        3 => Op::Write {
            handle,
            offset: *rng.pick(&OFFSETS),
            len: if rng.below(4) == 0 {
                4000 + rng.below(5000) as usize
            } else {
                rng.below(200) as usize
            },
            seed: rng.below(256) as u8,
        },
        4 => Op::Read {
            handle,
            offset: *rng.pick(&OFFSETS),
            len: if rng.below(2) == 0 {
                rng.below(300) as usize
            } else {
                60_000 + rng.below(80_000) as usize
            },
        },
        5 => Op::Ftruncate {
            handle,
            size: *rng.pick(&SIZES),
        },
        6 => Op::Fsync { handle },
        7 => Op::Fstat { handle },
        8 => Op::Truncate {
            path: rand_path(rng),
            size: *rng.pick(&SIZES),
        },
        9 => Op::Chmod {
            path: rand_path(rng),
            mode: *rng.pick(&[0o644, 0o755, 0o600, 0o700, 0o444]),
        },
        10 => Op::SetTimes {
            path: rand_path(rng),
            secs: *rng.pick(&[1, 1_000_000_000, 1_700_000_000]),
            nanos: *rng.pick(&[0, 1, 999_999_999]),
        },
        11 => Op::Rename {
            from: rand_path(rng),
            to: rand_path(rng),
            flags: rng.below(3) as u8,
        },
        12 => Op::Unlink {
            path: rand_path(rng),
        },
        13 => Op::Mkdir {
            path: rand_path(rng),
            mode: *rng.pick(&[0o755, 0o700]),
        },
        14 => Op::Rmdir {
            path: rand_path(rng),
        },
        15 => Op::Symlink {
            path: rand_path(rng),
            target: (*rng.pick(&base::NAMES)).to_owned(),
        },
        16 => Op::Readlink {
            path: rand_path(rng),
        },
        17 => Op::List {
            path: if rng.below(2) == 0 {
                None
            } else {
                Some(rand_path(rng))
            },
        },
        _ => Op::Stat {
            path: rand_path(rng),
            follow: rng.below(2) == 0,
        },
    }
}

fn pattern(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|index| seed.wrapping_add((index % 251) as u8))
        .collect()
}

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
        Self {
            kind,
            perm: meta.mode() & 0o7777,
            size: (kind != 0o040_000).then_some(meta.size()),
            nlink: (kind == 0o100_000).then_some(meta.nlink()),
        }
    }
}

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

struct Side {
    root: PathBuf,
    handles: Vec<OwnedFd>,
    nfs: bool,
}

impl Side {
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
            Mode::from_raw_mode(mode as _),
        )
        .map_err(raw)?;
        self.handles.push(fd);
        Ok(Answer::Done)
    }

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
                        let kind = stat.st_mode & 0o170_000;
                        Answer::Stat(Seen {
                            kind: u32::from(kind),
                            perm: u32::from(stat.st_mode & 0o7777),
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
                let mode = match fs::metadata(&at) {
                    Ok(meta) if meta.is_dir() => mode | 0o700,
                    _ => *mode,
                };
                rustix::fs::chmodat(CWD, &at, Mode::from_raw_mode(mode as _), AtFlags::empty())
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
                rustix::fs::mkdirat(CWD, self.at(path), Mode::from_raw_mode(*mode as _))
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
                let nfs = self.nfs;
                fs::read_dir(at)
                    .and_then(|entries| {
                        let mut names = Vec::new();
                        for entry in entries {
                            let name = entry?.file_name().as_bytes().to_vec();
                            // The names a client gives a file removed while open.
                            if nfs && name.starts_with(b".nfs") {
                                continue;
                            }
                            names.push(name);
                        }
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

fn model(opts: &Opts) -> io::Result<()> {
    let mount = PathBuf::from(opts.get("mount")?);
    let model_root = PathBuf::from(opts.get("model")?);
    let cases = opts.num("cases", 16) as usize;
    let steps = opts.num("steps", 80) as usize;
    let seed = opts.num("seed", 1);
    let nfs = opts.flag("nfs");
    let mut passed = 0;
    let mut skipped_ops = BTreeMap::<&str, usize>::new();
    let mut mismatches: Vec<String> = Vec::new();
    let mut by_op = BTreeMap::<&str, usize>::new();
    let mut total_ops = 0;
    for case in 0..cases {
        let dir = format!("case-{case:03}");
        let mut rng = Rng::new(seed.wrapping_mul(1_000_003) ^ case as u64);
        let mut mine = Side {
            root: mount.join(&dir),
            handles: Vec::new(),
            nfs,
        };
        let mut theirs = Side {
            root: model_root.join(&dir),
            handles: Vec::new(),
            nfs,
        };
        let mut failed = None;
        let count = 1 + rng.below(steps as u64) as usize;
        for step in 0..count {
            let op = rand_op(&mut rng);
            // What NFSv3 has no way to say: renameat2's flags.
            if nfs && matches!(op, Op::Rename { flags: 1.., .. }) {
                *skipped_ops.entry("rename-flags").or_default() += 1;
                continue;
            }
            total_ops += 1;
            let expected = theirs.apply(&op);
            let got = mine.apply(&op);
            if got != expected {
                let silly = fs::read_dir(&mine.root)
                    .map(|entries| {
                        entries
                            .flatten()
                            .any(|e| e.file_name().as_bytes().starts_with(b".nfs"))
                    })
                    .unwrap_or(false);
                failed = Some(format!(
                    "case {case} step {step}: {op:?}: mount {} model {}{}",
                    short(&got),
                    short(&expected),
                    if silly {
                        " (a .nfs file is in the case's folder)"
                    } else {
                        ""
                    }
                ));
                *by_op.entry(op.name()).or_default() += 1;
                break;
            }
        }
        mine.handles.clear();
        theirs.handles.clear();
        if failed.is_none() {
            let a = tree(&mine.root)?;
            let b = tree(&theirs.root)?;
            let a: BTreeMap<_, _> = a
                .into_iter()
                .filter(|(k, _)| !(nfs && k.rsplit('/').next().unwrap_or("").starts_with(".nfs")))
                .collect();
            if a != b {
                let keys: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
                let first = keys
                    .into_iter()
                    .find(|k| a.get(*k) != b.get(*k))
                    .cloned()
                    .unwrap_or_default();
                let what = describe(a.get(&first), b.get(&first));
                failed = Some(format!(
                    "case {case}: the trees differ after the calls, first at {first}: {what}"
                ));
                *by_op.entry("tree").or_default() += 1;
            }
        }
        match failed {
            Some(text) => mismatches.push(text),
            None => passed += 1,
        }
    }
    println!(
        "model cases={cases} passed={passed} ops={total_ops} skipped={skipped_ops:?} mismatches_by_op={by_op:?}"
    );
    for text in mismatches.iter().take(30) {
        println!("  {text}");
    }
    Ok(())
}

fn short(answer: &Option<Answered>) -> String {
    match answer {
        None => "none".to_owned(),
        Some(Err(errno)) => format!("errno {errno}"),
        Some(Ok(Answer::Bytes(bytes))) => format!("{} bytes", bytes.len()),
        Some(Ok(other)) => format!("{other:?}"),
    }
}

// ---------------------------------------------------------------------------------------
// stale: what the client shows after the base moves

fn ask(control: &Path, command: &str) -> io::Result<String> {
    let mut stream = std::os::unix::net::UnixStream::connect(control)?;
    writeln!(stream, "{command}")?;
    let mut line = String::new();
    io::BufReader::new(stream).read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

/// What `path` should show, from `items`, as a stat sees it: kind, size, permission bits.
fn expected_stat(items: &Items, path: &str) -> Option<(u32, u64, u32)> {
    match items.get(path)? {
        Item::Dir => Some((0o040_000, 0, 0o755)),
        Item::File { exec, data } => Some((
            0o100_000,
            data.len() as u64,
            if *exec { 0o755 } else { 0o644 },
        )),
        Item::Link(target) => Some((0o120_000, target.len() as u64, 0o777)),
    }
}

fn names_of(items: &Items, dir: &str) -> Vec<String> {
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    items
        .range(prefix.clone()..)
        .take_while(|(path, _)| path.starts_with(&prefix))
        .filter_map(|(path, _)| {
            let rest = &path[prefix.len()..];
            (!rest.contains('/')).then(|| rest.to_owned())
        })
        .collect()
}

fn stale(opts: &Opts) -> io::Result<()> {
    let mount = PathBuf::from(opts.get("mount")?);
    let control = PathBuf::from(opts.get("control")?);
    let repo = opts.repo();
    let before = base::load(opts.get("base")?, &repo)?;
    let after = base::load(opts.get("next")?, &repo)?;
    let hold = opts.num("hold", 100) as usize;
    let timeout = Duration::from_secs(opts.num("timeout", 75));
    // Which checks run in each round: all of them (stat, list, held, read, in that order), or
    // one alone, since a list or an open refreshes what the client caches for the others.
    let probe = opts.opt("probe").unwrap_or("all").to_owned();
    let runs = |name: &str| probe == "all" || probe == name;
    // Seconds of stat rounds before the move: each that finds the attributes unchanged lets
    // the client keep them longer, up to its maximum.
    let age = Duration::from_secs(opts.num("age", 0));
    let changed = base::changed(&before, &after);
    let mut dirs: Vec<String> = changed
        .iter()
        .map(|path| {
            path.rsplit_once('/')
                .map_or(String::new(), |(dir, _)| dir.to_owned())
        })
        .filter(|dir| matches!(after.get(dir), Some(Item::Dir)) || dir.is_empty())
        .collect();
    dirs.sort();
    dirs.dedup();
    // Warm the client's caches: every changed path and its folder, as they were.
    for path in &changed {
        let at = mount.join(path);
        let _ = fs::symlink_metadata(&at);
        if matches!(before.get(path), Some(Item::File { .. })) {
            let _ = fs::read(&at);
        }
    }
    for dir in &dirs {
        let _ = fs::read_dir(mount.join(dir)).map(|entries| entries.count());
    }
    let aging = Instant::now();
    while aging.elapsed() < age {
        for path in changed.iter().chain(&dirs) {
            let _ = fs::symlink_metadata(mount.join(path));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    // Files held open across the move: changed in content, files on both sides.
    let held: Vec<(String, fs::File)> = changed
        .iter()
        .filter(|path| {
            matches!((before.get(*path), after.get(*path)), (Some(Item::File { data: a, .. }), Some(Item::File { data: b, .. })) if a != b)
        })
        .take(hold)
        .filter_map(|path| {
            let file = fs::File::open(mount.join(path)).ok()?;
            let mut buf = Vec::new();
            io::Read::read_to_end(&mut &file, &mut buf).ok()?;
            Some((path.clone(), file))
        })
        .collect();
    let moved = ask(&control, "move")?;
    let start = Instant::now();
    println!(
        "stale probe={probe} age_s={} changed={} dirs={} held={} server: {moved}",
        age.as_secs(),
        changed.len(),
        dirs.len(),
        held.len()
    );
    let check_stat = |path: &String| -> bool {
        let want = expected_stat(&after, path);
        let got = fs::symlink_metadata(mount.join(path)).ok().map(|meta| {
            let kind = meta.mode() & 0o170_000;
            let size = if kind == 0o040_000 { 0 } else { meta.size() };
            (kind, size, meta.mode() & 0o7777)
        });
        got == want
    };
    let check_read = |path: &String| -> bool {
        match after.get(path) {
            Some(Item::File { data, .. }) => {
                fs::read(mount.join(path)).ok().as_deref() == Some(&data[..])
            }
            _ => true,
        }
    };
    let check_list = |dir: &String| -> bool {
        let mut got: Vec<String> = match fs::read_dir(mount.join(dir)) {
            Ok(entries) => entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect(),
            Err(_) => return false,
        };
        got.sort();
        got == names_of(&after, dir)
    };
    let check_held = |(path, file): &(String, fs::File)| -> bool {
        let Some(Item::File { data, .. }) = after.get(path) else {
            return true;
        };
        let mut buf = vec![0; data.len() + 1];
        let read = rustix::io::pread(file, &mut buf, 0).unwrap_or(0);
        buf.truncate(read);
        buf[..] == data[..]
    };
    let mut first: Option<[usize; 4]> = None;
    let mut clean_at: [Option<f64>; 4] = [None; 4];
    let mut rounds = 0;
    loop {
        rounds += 1;
        let t = start.elapsed().as_secs_f64();
        // Attributes first: a read opens the file, which asks the server again.
        let counts = [
            if runs("stat") {
                changed.iter().filter(|p| !check_stat(p)).count()
            } else {
                0
            },
            if runs("list") {
                dirs.iter().filter(|d| !check_list(d)).count()
            } else {
                0
            },
            if runs("held") {
                held.iter().filter(|h| !check_held(h)).count()
            } else {
                0
            },
            if runs("read") {
                changed.iter().filter(|p| !check_read(p)).count()
            } else {
                0
            },
        ];
        if first.is_none() {
            first = Some(counts);
        }
        for (slot, count) in clean_at.iter_mut().zip(counts) {
            if count == 0 && slot.is_none() {
                *slot = Some(t);
            }
        }
        if clean_at.iter().all(Option::is_some) || start.elapsed() > timeout {
            println!(
                "stale first_round stat={} list={} held={} read={} | clean_after_s stat={} list={} held={} read={} | rounds={rounds}",
                first.unwrap()[0],
                first.unwrap()[1],
                first.unwrap()[2],
                first.unwrap()[3],
                fmt_secs(clean_at[0]),
                fmt_secs(clean_at[1]),
                fmt_secs(clean_at[2]),
                fmt_secs(clean_at[3]),
            );
            if clean_at.iter().any(Option::is_none) {
                println!(
                    "stale still at the end: stat={} list={} held={} read={}",
                    counts[0], counts[1], counts[2], counts[3]
                );
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

fn fmt_secs(at: Option<f64>) -> String {
    at.map_or_else(|| "never".to_owned(), |t| format!("{t:.2}"))
}

// ---------------------------------------------------------------------------------------
// bench

fn bench(opts: &Opts) -> io::Result<()> {
    let dir = PathBuf::from(opts.get("dir")?);
    let workload = opts.get("workload")?;
    let label = opts.opt("label").unwrap_or("");
    let items = if matches!(workload, "stat" | "read1000") {
        let spec = opts.get("base")?;
        // The large file is not needed to list the paths.
        let spec = if spec == "gen" { "gen-small" } else { spec };
        base::load(spec, &opts.repo())?
    } else {
        Items::new()
    };
    let files: Vec<&String> = items
        .iter()
        .filter(|(_, item)| matches!(item, Item::File { .. }))
        .map(|(path, _)| path)
        .collect();
    let start = Instant::now();
    let detail = match workload {
        "find" => {
            let out = std::process::Command::new("find")
                .arg(&dir)
                .args(["-type", "f"])
                .output()?;
            format!(
                "lines={}",
                out.stdout.iter().filter(|b| **b == b'\n').count()
            )
        }
        "ls" => {
            let out = std::process::Command::new("ls")
                .arg("-lR")
                .arg(&dir)
                .output()?;
            format!("bytes={}", out.stdout.len())
        }
        "stat" => {
            let mut ok = 0;
            for path in &files {
                if fs::symlink_metadata(dir.join(path)).is_ok() {
                    ok += 1;
                }
            }
            format!("files={ok}")
        }
        "read1000" => {
            let step = (files.len() / 1000).max(1);
            let mut bytes = 0;
            let mut count = 0;
            for path in files.iter().step_by(step).take(1000) {
                bytes += fs::read(dir.join(path))?.len();
                count += 1;
            }
            format!("files={count} bytes={bytes}")
        }
        "big" => {
            let mut file = fs::File::open(dir.join(base::BIG))?;
            let mut buf = vec![0; 1 << 20];
            let mut total = 0;
            loop {
                let read = io::Read::read(&mut file, &mut buf)?;
                if read == 0 {
                    break;
                }
                total += read;
            }
            format!("bytes={total}")
        }
        "write" => {
            // 64 MiB written in 1 MiB pieces, then fsync.
            let path = dir.join("written.bin");
            let mut file = fs::File::create(&path)?;
            let buf = vec![7u8; 1 << 20];
            for _ in 0..64 {
                Write::write_all(&mut file, &buf)?;
            }
            file.sync_all()?;
            drop(file);
            fs::remove_file(&path)?;
            "bytes=67108864".to_owned()
        }
        "meta" => {
            // Changes of names and attributes, as a build or a checkout makes them: 100
            // folders, 1,000 small files made and written, 200 renamed, 200 made executable,
            // then all removed. No fsync: what the server must make durable before it answers.
            let top = dir.join("meta-bench");
            fs::create_dir(&top)?;
            for d in 0..100 {
                fs::create_dir(top.join(format!("d{d}")))?;
            }
            for f in 0..1000 {
                fs::write(top.join(format!("d{}/f{f}", f % 100)), b"0123456789abcdef")?;
            }
            for f in 0..200 {
                let d = f % 100;
                fs::rename(
                    top.join(format!("d{d}/f{f}")),
                    top.join(format!("d{d}/r{f}")),
                )?;
            }
            for f in 200..400 {
                fs::set_permissions(
                    top.join(format!("d{}/f{f}", f % 100)),
                    fs::Permissions::from_mode(0o755),
                )?;
            }
            let made_ms = start.elapsed().as_secs_f64() * 1e3;
            // The removal as the standard library makes it: names removed while the folder
            // is read. Then what is left, if anything, and why.
            let removed = fs::remove_dir_all(&top).map_err(|e| e.raw_os_error());
            let all_ms = start.elapsed().as_secs_f64() * 1e3;
            let left = leftovers(&top);
            let _ = remove_tree(&top);
            format!(
                "ops=2600 made_ms={made_ms:.1} all_ms={all_ms:.1} remove_dir_all={removed:?} left={left}"
            )
        }
        other => return Err(io::Error::other(format!("no workload {other}"))),
    };
    let ms = start.elapsed().as_secs_f64() * 1e3;
    println!("bench {label} {workload} ms={ms:.1} {detail}");
    Ok(())
}

/// What is left under `top`: the count, and a few names, of which `.nfs` ones are the
/// client's renames of files removed while open.
fn leftovers(top: &Path) -> String {
    let mut names = Vec::new();
    let mut stack = vec![top.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(path.clone());
            }
            names.push(
                path.strip_prefix(top)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    let silly = names
        .iter()
        .filter(|n| n.rsplit('/').next().unwrap_or("").starts_with(".nfs"))
        .count();
    let count = names.len();
    names.sort();
    names.truncate(4);
    format!("{count}(nfs-renamed {silly}){names:?}")
}

/// Removes `top` whole, each folder read to its end before any of its names is removed.
fn remove_tree(top: &Path) -> io::Result<()> {
    if !top.exists() {
        return Ok(());
    }
    let entries: Vec<_> = fs::read_dir(top)?.flatten().collect();
    for entry in entries {
        if entry.file_type()?.is_dir() {
            remove_tree(&entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    fs::remove_dir(top)
}

// ---------------------------------------------------------------------------------------
// proto: latency at the protocol level, no kernel between

fn percentiles(mut samples: Vec<f64>) -> (f64, f64, f64) {
    samples.sort_by(f64::total_cmp);
    let at = |q: f64| samples[((samples.len() as f64 - 1.0) * q) as usize];
    let mean = samples.iter().sum::<f64>() / samples.len() as f64;
    (at(0.5), at(0.99), mean)
}

/// Times `count` calls: p50, p99 and mean of all, and the p50 of the first and the last
/// thousand (a cost that grows with the calls shows there).
fn timed(count: usize, mut call: impl FnMut() -> io::Result<()>) -> io::Result<[f64; 5]> {
    let mut samples = Vec::with_capacity(count);
    for _ in 0..count {
        let start = Instant::now();
        call()?;
        samples.push(start.elapsed().as_secs_f64() * 1e6);
    }
    let window = samples.len().min(1000);
    let first = percentiles(samples[..window].to_vec()).0;
    let last = percentiles(samples[samples.len() - window..].to_vec()).0;
    let (p50, p99, mean) = percentiles(samples);
    Ok([p50, p99, mean, first, last])
}

fn proto(opts: &Opts) -> io::Result<()> {
    let addr = opts.get("addr")?.to_owned();
    let label = opts.opt("label").unwrap_or("");
    let count = opts.num("count", 20_000) as usize;
    let only = opts
        .opt("only")
        .unwrap_or("null,getattr,lookup,access,read4k,readdirplus,parallel,big");
    let wants = |name: &str| only.split(',').any(|w| w == name);
    let mut c = client::Client::connect(&addr)?;
    let top = c.mount()?;
    let (_, dir) = c.walk(&top, "top00/s000")?;
    let dir = dir.ok_or_else(|| io::Error::other("no top00/s000: serve the generated tree"))?;
    let (_, file) = c.walk(&dir, "f0.txt")?;
    let file = file.ok_or_else(|| io::Error::other("no f0.txt"))?;
    // Warm: the folder listed, the file's content fetched.
    c.list(&dir, true, 65_536)?;
    c.read(&file, 0, 4096)?;
    let mut results = Vec::new();
    if wants("null") {
        results.push(("null", timed(count, || c.null())?));
    }
    if wants("getattr") {
        results.push(("getattr", timed(count, || c.getattr(&file).map(|_| ()))?));
    }
    if wants("lookup") {
        results.push((
            "lookup",
            timed(count, || c.lookup(&dir, b"f0.txt").map(|_| ()))?,
        ));
    }
    if wants("access") {
        results.push((
            "access",
            timed(count, || c.access(&file, 0x3f).map(|_| ()))?,
        ));
    }
    if wants("read4k") {
        results.push((
            "read4k",
            timed(count, || c.read(&file, 0, 4096).map(|_| ()))?,
        ));
    }
    if wants("readdirplus") {
        results.push((
            "readdirplus",
            timed(count / 4, || {
                c.readdirplus(&dir, 0, 0, 65_536, 65_536).map(|_| ())
            })?,
        ));
    }
    for (name, [p50, p99, mean, first, last]) in results {
        println!(
            "proto {label} {name} p50_us={p50:.1} p99_us={p99:.1} mean_us={mean:.1} p50_first1k_us={first:.1} p50_last1k_us={last:.1}"
        );
    }
    if !wants("parallel") {
        return proto_big(&mut c, &top, label, wants("big"));
    }
    // Throughput: threads, a connection each, GETATTR in a loop.
    for threads in [1usize, 8] {
        let per = count;
        let start = Instant::now();
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                let addr = addr.clone();
                std::thread::spawn(move || -> io::Result<()> {
                    let mut c = client::Client::connect(&addr)?;
                    let top = c.mount()?;
                    let (_, fh) = c.walk(&top, "top00/s000/f1.txt")?;
                    let fh = fh.ok_or_else(|| io::Error::other("no file"))?;
                    for _ in 0..per {
                        c.getattr(&fh)?;
                    }
                    Ok(())
                })
            })
            .collect();
        for worker in workers {
            worker
                .join()
                .map_err(|_| io::Error::other("a worker panicked"))??;
        }
        let rate = (threads * per) as f64 / start.elapsed().as_secs_f64();
        println!("proto {label} getattr_parallel threads={threads} ops_per_s={rate:.0}");
    }
    proto_big(&mut c, &top, label, wants("big"))
}

/// A large read through the protocol: the large file, 1 MiB at a time.
fn proto_big(c: &mut client::Client, top: &[u8], label: &str, wanted: bool) -> io::Result<()> {
    if !wanted {
        return Ok(());
    }
    if let (0, Some(big)) = c.walk(top, base::BIG)? {
        c.read(&big, 0, 1 << 20)?;
        for round in ["cold", "warm"] {
            let start = Instant::now();
            let mut offset = 0u64;
            while offset < 256 << 20 {
                let (_, data, eof) = c.read(&big, offset, 1 << 20)?;
                offset += data.len() as u64;
                if eof || data.is_empty() {
                    break;
                }
            }
            let secs = start.elapsed().as_secs_f64();
            println!(
                "proto {label} read256m_{round} mib_per_s={:.0}",
                (offset as f64 / (1 << 20) as f64) / secs
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// restart: what a client holding the mount sees when the server restarts

fn restart(opts: &Opts) -> io::Result<()> {
    let mount = PathBuf::from(opts.get("mount")?);
    let pid: i32 = opts.get("pid")?.parse().map_err(io::Error::other)?;
    let script = opts.get("script")?;
    // The restart's own process, made now and started later: a process made while files of
    // the mount are open closes its copies of them as it starts the script, and Linux's
    // client writes a file's pages back at each close, to a server that only the script
    // would bring back.
    let mut helper = std::process::Command::new("sh")
        .arg("-c")
        .arg("read _ && exec sh \"$0\"")
        .arg(script)
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    // Hold: a folder as the working directory, a file open, a path whose handle is cached.
    let dir = mount.join("top00/s001");
    let file_path = dir.join("f2.txt");
    let held = fs::File::open(&file_path)?;
    let mut buf = Vec::new();
    io::Read::read_to_end(&mut &held, &mut buf)?;
    let cwd = rustix::fs::open(
        &dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let _ = fs::metadata(&file_path)?;
    // Written before the restart, not committed: the client must send it again.
    let written = mount.join("restart-written.txt");
    let mut wfile = fs::File::create(&written)?;
    Write::write_all(&mut wfile, b"written before the restart\n")?;
    // A stop (TERM, the server syncs) or a crash (KILL, what was not synced is lost).
    let signal = match opts.opt("signal").unwrap_or("TERM") {
        "KILL" => rustix::process::Signal::KILL,
        _ => rustix::process::Signal::TERM,
    };
    // Made and named just before: a folder and a file in it, whose creation the server
    // answered as done.
    let made_dir = mount.join("restart-made");
    let _ = fs::create_dir(&made_dir);
    fs::write(made_dir.join("inner.txt"), b"made before the restart\n")?;
    let made_meta = fs::metadata(made_dir.join("inner.txt"))?;
    rustix::process::kill_process(rustix::process::Pid::from_raw(pid).unwrap(), signal)?;
    let start = Instant::now();
    if let Some(mut go) = helper.stdin.take() {
        Write::write_all(&mut go, b"go\n")?;
    }
    let status = helper.wait()?;
    println!(
        "restart server back after {:.0} ms (script {status})",
        start.elapsed().as_secs_f64() * 1e3
    );
    // The first call that must reach the server: a name never looked up. How long the
    // client takes to come back to it.
    let first = Instant::now();
    let reached = fs::symlink_metadata(mount.join("top00/s002/f3.txt"))
        .map(|_| ())
        .map_err(|e| e.raw_os_error());
    println!(
        "restart first call after {:.0} ms: {reached:?}",
        first.elapsed().as_secs_f64() * 1e3
    );
    // Then what the client keeps of what is not open, dropped: what follows asks the server.
    if let Some(drop) = opts.opt("drop") {
        let _ = std::process::Command::new("sh")
            .arg("-c")
            .arg(drop)
            .status();
    }
    let mut again = vec![0; buf.len() + 1];
    let read = rustix::io::pread(&held, &mut again, 0).map_err(|e| e.raw_os_error());
    let held_ok = matches!(read, Ok(n) if again[..n] == buf[..]);
    let cwd_list = rustix::fs::openat(&cwd, ".", OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())
        .map(|_| ())
        .map_err(|e| e.raw_os_error());
    let stat = fs::metadata(&file_path)
        .map(|_| ())
        .map_err(|e| e.raw_os_error());
    let listing = fs::read_dir(&dir)
        .map(|e| e.count())
        .map_err(|e| e.raw_os_error());
    Write::write_all(&mut wfile, b"and after\n")?;
    let synced = wfile.sync_all().map_err(|e| e.raw_os_error());
    drop(wfile);
    let content = fs::read(&written).map_err(|e| e.raw_os_error());
    // The file made before: still there, the same inode, the same bytes.
    let made_now = fs::metadata(made_dir.join("inner.txt")).map_err(|e| e.raw_os_error());
    let made_same = matches!(&made_now, Ok(m) if m.ino() == made_meta.ino());
    let made_read = fs::read(made_dir.join("inner.txt")).map_err(|e| e.raw_os_error());
    // What the server itself has now, under the names: listed afresh.
    let made_listed = fs::read_dir(&made_dir)
        .map(|e| e.flatten().count())
        .map_err(|e| e.raw_os_error());
    println!(
        "restart held_read={} cwd={cwd_list:?} stat={stat:?} list={listing:?} write_fsync={synced:?} written_ok={} made_stat={:?} made_same_ino={made_same} made_read_ok={} made_listed={made_listed:?}",
        if held_ok {
            "ok".to_owned()
        } else {
            format!("{read:?}")
        },
        matches!(&content, Ok(c) if c == b"written before the restart\nand after\n"),
        made_now.as_ref().map(|_| ()),
        matches!(&made_read, Ok(c) if c == b"made before the restart\n"),
    );
    let _ = fs::remove_file(&written);
    let _ = fs::remove_file(made_dir.join("inner.txt"));
    let _ = fs::remove_dir(&made_dir);
    drop(held);
    drop(cwd);
    let _ = OsStr::new("");
    Ok(())
}
