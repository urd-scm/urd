//! A power cut in the simulation: every change an `fsync` acknowledged is there after it,
//! and the workspace opens.
//!
//! A script makes changes through `RequestFs` and syncs each (a file with `fsync`, a
//! directory with `fsyncdir`), counting those acknowledged. The power is cut at many points
//! of it, with each directory synced on its own as the system promises, and the workspace
//! opened again: what was acknowledged must be there, and a rename never half done.
//!
//! Another script moves the base of a changed workspace, and the power is cut before,
//! during and after the move: the workspace is on the old base with its changes, or on the
//! new one with its changes merged, never between; a move cut short and made again gives
//! what the whole move gives.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use crate::support;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use support::{BaseItem, build_base};
use urd_env::sim::{CrashMode, DirSync, DiskFaults, SimBuilder, SimEnv};
use urd_meta::LocalMeta;
use urd_types::id::TreeId;
use urd_vfs::{
    Errno, FileCache, JournalToken, MemSource, MoveLabels, OpenFlags, Options, ROOT, RenameFlags,
    RequestFs, StoreOverlay, Vfs, VfsError,
};

const HOST: &str = "h";

type SimVfs = Vfs<SimEnv, MemSource, StoreOverlay<SimEnv, LocalMeta<SimEnv>>>;

/// The files a boot finds, by path; `None` for a path where nothing is.
type Found = BTreeMap<&'static str, Option<Vec<u8>>>;

const PATHS: [&str; 8] = [
    "new",
    "sub/new",
    "sub/x",
    "base.txt",
    "dir/inner.txt",
    "dir/big",
    "dir/cut",
    "dir/copied",
];

fn big() -> Vec<u8> {
    (0..200_000_u32).map(|i| (i % 253) as u8).collect()
}

/// The content of `dir/copied` in the base.
fn copied() -> Vec<u8> {
    (0..100_000_u32).map(|i| (i % 241) as u8 + 1).collect()
}

async fn open(env: &SimEnv, source: &MemSource, base: TreeId, logged: bool) -> io::Result<SimVfs> {
    let mut overlay = StoreOverlay::open_local(env.clone(), Path::new("/ws"))
        .await
        .map_err(io::Error::other)?;
    if logged {
        overlay = overlay.logged().await.map_err(io::Error::other)?;
    }
    let cache = FileCache::open(env.clone(), Path::new("/cache")).await?;
    Vfs::open(
        env.clone(),
        source.clone(),
        overlay,
        cache,
        base,
        Options::default(),
    )
    .await
    .map_err(io::Error::other)
}

fn fail(errno: Errno) -> io::Error {
    io::Error::other(errno.to_string())
}

async fn walk(vfs: &SimVfs, path: &str) -> Result<u64, Errno> {
    let mut ino = ROOT;
    for name in path.split('/') {
        ino = vfs.lookup(ino, name.as_bytes()).await?.attr.ino;
    }
    Ok(ino)
}

async fn read_path(vfs: &SimVfs, path: &str) -> io::Result<Option<Vec<u8>>> {
    let ino = match walk(vfs, path).await {
        Ok(ino) => ino,
        Err(Errno::NoEnt) => return Ok(None),
        Err(errno) => return Err(fail(errno)),
    };
    let opened = vfs.open(ino, OpenFlags::read_only()).await.map_err(fail)?;
    let mut data = Vec::new();
    loop {
        let piece = vfs
            .read(ino, opened.fh, data.len() as u64, 1 << 16)
            .await
            .map_err(fail)?;
        if piece.is_empty() {
            break;
        }
        data.extend(piece);
    }
    vfs.release(ino, opened.fh).await.map_err(fail)?;
    Ok(Some(data))
}

/// Writes `data` at `offset` of the file `ino`, opened for writing, then syncs it.
async fn write_synced(
    vfs: &SimVfs,
    ino: u64,
    fh: u64,
    offset: u64,
    data: &[u8],
) -> Result<(), Errno> {
    let mut at = 0;
    while at < data.len() {
        let end = (at + 65_536).min(data.len());
        vfs.write(ino, fh, offset + at as u64, &data[at..end])
            .await?;
        at = end;
    }
    vfs.fsync(ino, fh, false).await
}

async fn sync_dir(vfs: &SimVfs, ino: u64) -> Result<(), Errno> {
    let fh = vfs.opendir(ino).await?;
    vfs.fsyncdir(ino, fh, false).await?;
    vfs.releasedir(ino, fh).await
}

/// The steps acknowledged, and the token of the journal after each.
#[derive(Default)]
struct Acks {
    done: Cell<u64>,
    tokens: RefCell<Vec<JournalToken>>,
}

impl Acks {
    fn set(&self, vfs: &SimVfs, step: u64) {
        self.tokens.borrow_mut().push(vfs.token());
        self.done.set(step);
    }
}

/// The script: each step ends acknowledged, and counts in `done`.
async fn script(vfs: &SimVfs, done: &Acks) -> Result<(), Errno> {
    let rw = OpenFlags::read_write();
    // 1. A new file.
    let (entry, opened) = vfs.create(ROOT, b"new", 0o644, rw).await?;
    write_synced(vfs, entry.attr.ino, opened.fh, 0, b"one").await?;
    vfs.release(entry.attr.ino, opened.fh).await?;
    sync_dir(vfs, ROOT).await?;
    done.set(vfs, 1);
    // 2. An append to a file of the base: a copy, then a write.
    let file = walk(vfs, "base.txt").await?;
    let opened = vfs.open(file, rw).await?;
    write_synced(vfs, file, opened.fh, 5, b"+two").await?;
    vfs.release(file, opened.fh).await?;
    done.set(vfs, 2);
    // 3. A new directory, and a file in it.
    let sub = vfs.mkdir(ROOT, b"sub", 0o755).await?.attr.ino;
    sync_dir(vfs, ROOT).await?;
    let (entry, opened) = vfs.create(sub, b"x", 0o644, rw).await?;
    write_synced(vfs, entry.attr.ino, opened.fh, 0, b"x").await?;
    vfs.release(entry.attr.ino, opened.fh).await?;
    sync_dir(vfs, sub).await?;
    done.set(vfs, 3);
    // 4. A rename from one directory to another.
    vfs.rename(ROOT, b"new", sub, b"new", RenameFlags::default())
        .await?;
    sync_dir(vfs, ROOT).await?;
    sync_dir(vfs, sub).await?;
    done.set(vfs, 4);
    // 5. A removal of a file of the base.
    let dir = walk(vfs, "dir").await?;
    vfs.unlink(dir, b"inner.txt").await?;
    sync_dir(vfs, dir).await?;
    done.set(vfs, 5);
    // 6. A large file.
    let (entry, opened) = vfs.create(dir, b"big", 0o644, rw).await?;
    write_synced(vfs, entry.attr.ino, opened.fh, 0, &big()).await?;
    vfs.release(entry.attr.ino, opened.fh).await?;
    sync_dir(vfs, dir).await?;
    done.set(vfs, 6);
    // 7. A file of the base cut short: a copy, then a truncation.
    let cut = walk(vfs, "dir/cut").await?;
    let opened = vfs.open(cut, rw).await?;
    vfs.setattr(
        cut,
        Some(opened.fh),
        urd_vfs::SetAttr {
            size: Some(3),
            ..urd_vfs::SetAttr::default()
        },
    )
    .await?;
    vfs.fsync(cut, opened.fh, false).await?;
    vfs.release(cut, opened.fh).await?;
    done.set(vfs, 7);
    // 8. A file of the base copied for a write that nothing syncs, then the sync of the
    // daemon: the copy is the base's content, with the write or without.
    let file = walk(vfs, "dir/copied").await?;
    let opened = vfs.open(file, rw).await?;
    vfs.write(file, opened.fh, 0, b"Z").await?;
    vfs.release(file, opened.fh).await?;
    vfs.sync().await.map_err(|_| Errno::Io)?;
    done.set(vfs, 8);
    // Then a write that nothing acknowledges.
    let x = walk(vfs, "sub/x").await?;
    let opened = vfs.open(x, rw).await?;
    vfs.write(x, opened.fh, 0, b"unsynced").await?;
    vfs.release(x, opened.fh).await?;
    done.set(vfs, 9);
    Ok(())
}

/// What a boot found: the files, or why the workspace didn't open.
type Boots = Rc<RefCell<Vec<Result<Found, String>>>>;

fn base() -> (MemSource, TreeId) {
    let source = MemSource::new();
    let items = vec![
        (
            "base.txt".to_owned(),
            BaseItem::File {
                exec: false,
                data: b"base\n".to_vec(),
            },
        ),
        (
            "dir/inner.txt".to_owned(),
            BaseItem::File {
                exec: false,
                data: b"inner".to_vec(),
            },
        ),
        (
            "dir/copied".to_owned(),
            BaseItem::File {
                exec: false,
                data: copied(),
            },
        ),
        (
            "dir/cut".to_owned(),
            BaseItem::File {
                exec: true,
                data: b"a file cut short".to_vec(),
            },
        ),
    ];
    let (base, _) = build_base(&source, &items);
    (source, base)
}

/// Runs the script until it has acknowledged `steps` steps and a little more, cuts the power,
/// boots again, and returns how many steps were acknowledged, what the boot found, and
/// whether the journal could tell what changed since the token of each step. With `logged`,
/// the overlay keeps its log.
fn cut_after(
    seed: u64,
    steps: u64,
    extra: u64,
    mode: CrashMode,
    logged: bool,
) -> (u64, Result<Found, String>, Vec<bool>) {
    let (source, base) = base();
    let mut sim = SimBuilder::new(seed)
        .dir_sync(DirSync::Own)
        .duration(Duration::from_secs(600))
        .build();
    let boots: Boots = Rc::default();
    let acks = Rc::new(Acks::default());
    let complete: Rc<RefCell<Vec<bool>>> = Rc::default();
    let (booted, reached, told) = (boots.clone(), acks.clone(), complete.clone());
    sim.host(HOST, move |env| {
        let (booted, reached, told, source) = (
            booted.clone(),
            reached.clone(),
            told.clone(),
            source.clone(),
        );
        async move {
            let first = booted.borrow().is_empty();
            let vfs = match open(&env, &source, base, logged).await {
                Ok(vfs) => vfs,
                Err(error) => {
                    booted.borrow_mut().push(Err(error.to_string()));
                    return Err(error);
                }
            };
            let mut found = Found::new();
            for path in PATHS {
                match read_path(&vfs, path).await {
                    Ok(data) => {
                        found.insert(path, data);
                    }
                    Err(error) => {
                        booted.borrow_mut().push(Err(format!("{path}: {error}")));
                        return Err(error);
                    }
                }
            }
            if !first {
                let tokens = reached.tokens.borrow();
                told.borrow_mut()
                    .extend(tokens.iter().map(|token| vfs.since(*token).complete));
            }
            booted.borrow_mut().push(Ok(found));
            if first {
                script(&vfs, &reached).await.map_err(fail)?;
            }
            std::future::pending().await
        }
    })
    .unwrap();
    let deadline = Duration::from_secs(300);
    while boots.borrow().is_empty() || acks.done.get() < steps {
        assert!(sim.elapsed() < deadline, "step {steps} never reached");
        sim.step().unwrap();
    }
    for _ in 0..extra {
        sim.step().unwrap();
    }
    let acknowledged = acks.done.get();
    sim.set_disk_faults(
        HOST,
        DiskFaults {
            crash_mode: mode,
            ..DiskFaults::default()
        },
    )
    .unwrap();
    sim.crash(HOST).unwrap();
    sim.restart(HOST).unwrap();
    while boots.borrow().len() < 2 {
        assert!(sim.elapsed() < deadline, "the workspace never opened again");
        sim.step().unwrap();
    }
    let found = boots.borrow()[1].clone();
    let complete = complete.borrow().clone();
    (acknowledged, found, complete)
}

/// Checks what a boot found after `acknowledged` steps were acknowledged. With `lenient`,
/// a removal not acknowledged may be there too, as the overlay's log may keep it: then
/// every step before it must be.
fn check(acknowledged: u64, found: &Found, what: &str, lenient: bool) {
    let get = |path: &str| found[path].as_deref();
    if acknowledged >= 1 {
        // The rename is whole or not made: the file is at one name.
        let at_old = get("new");
        let at_new = get("sub/new");
        assert!(
            at_old.is_some() != at_new.is_some(),
            "{what}: the file is at both names or none: {at_old:?} {at_new:?}"
        );
        assert_eq!(at_old.or(at_new), Some(&b"one"[..]), "{what}: new");
    }
    if acknowledged >= 2 {
        assert_eq!(
            get("base.txt"),
            Some(&b"base\n+two"[..]),
            "{what}: base.txt"
        );
    } else {
        let content = get("base.txt").unwrap();
        assert!(
            content == b"base\n" || content.starts_with(b"base\n"),
            "{what}: base.txt is {content:?}"
        );
    }
    if acknowledged >= 3 {
        let x = get("sub/x").unwrap();
        // The write after it, unsynced, may be there, whole or torn.
        assert!((1..=8).contains(&x.len()), "{what}: sub/x is {x:?}");
    }
    if acknowledged >= 4 {
        assert_eq!(get("new"), None, "{what}: new");
    }
    if acknowledged >= 5 {
        assert_eq!(get("dir/inner.txt"), None, "{what}: dir/inner.txt");
    } else if !lenient {
        assert_eq!(get("dir/inner.txt"), Some(&b"inner"[..]), "{what}: inner");
    }
    if acknowledged >= 6 {
        assert_eq!(get("dir/big"), Some(&big()[..]), "{what}: dir/big");
    }
    if acknowledged >= 7 {
        assert_eq!(get("dir/cut"), Some(&b"a f"[..]), "{what}: dir/cut");
    } else {
        let cut = get("dir/cut").unwrap();
        assert!(
            cut == b"a file cut short" || cut == b"a f",
            "{what}: dir/cut is {cut:?}"
        );
    }
    let copy = get("dir/copied").unwrap();
    let mut written = copied();
    written[0] = b'Z';
    assert!(
        copy == copied() || copy == written,
        "{what}: dir/copied is {} bytes, starting {:?}",
        copy.len(),
        &copy[..copy.len().min(8)]
    );
}

#[test]
fn every_change_an_fsync_acknowledged_survives_a_power_cut_and_the_workspace_opens() {
    let mut cuts = 0;
    let mut lost_tokens = 0;
    for seed in 0..48_u64 {
        let steps = seed % 10;
        let extra = (seed * 7) % 40;
        let mode = if seed % 2 == 0 {
            CrashMode::Prefix
        } else {
            CrashMode::AnySubset
        };
        let (acknowledged, found, complete) = cut_after(seed, steps, extra, mode, false);
        let what = format!("seed {seed}, cut after step {acknowledged} ({mode:?})");
        let found = found.unwrap_or_else(|error| panic!("{what}: {error}"));
        check(acknowledged, &found, &what, false);
        // A token given once its step was durable still tells what changed since: the
        // journal kept every entry before it.
        let durable = usize::try_from(acknowledged.min(8)).unwrap();
        assert!(
            complete[..durable].iter().all(|complete| *complete),
            "{what}: the journal lost a token it gave: {complete:?}"
        );
        // One given after a change the cut took can't.
        lost_tokens += usize::from(complete.get(8) == Some(&false));
        cuts += 1;
    }
    assert_eq!(cuts, 48);
    assert!(lost_tokens > 0, "no token was past what a cut kept");
}

#[test]
fn with_the_log_every_change_an_fsync_acknowledged_survives_a_power_cut_and_the_workspace_opens() {
    // The log's records not synced may be torn or lost by the cut: the opening replays those
    // that follow the store, never one after a gap, and what the boot finds is a state the
    // workspace was in.
    for seed in 0..48_u64 {
        let steps = seed % 10;
        let extra = (seed * 5) % 40;
        let mode = if seed % 2 == 0 {
            CrashMode::AnySubset
        } else {
            CrashMode::Prefix
        };
        let (acknowledged, found, complete) = cut_after(seed, steps, extra, mode, true);
        let what = format!("seed {seed}, cut after step {acknowledged} ({mode:?}), logged");
        let found = found.unwrap_or_else(|error| panic!("{what}: {error}"));
        // The last step whose names show, acknowledged or not: every step before it is
        // there whole.
        let mut seen = 0_u64;
        if found["sub/new"].is_some() {
            seen = 4;
        }
        if found["dir/inner.txt"].is_none() {
            seen = 5;
        }
        if found["dir/big"].is_some() {
            seen = 6;
        }
        check(
            acknowledged.max(seen.saturating_sub(1)),
            &found,
            &what,
            true,
        );
        let durable = usize::try_from(acknowledged.min(8)).unwrap();
        assert!(
            complete[..durable].iter().all(|complete| *complete),
            "{what}: the journal lost a token it gave: {complete:?}"
        );
    }
}

// ----- a move of the base cut by a power cut -----

/// The paths the move's script looks at.
const MOVED: [&str; 8] = [
    "keep.txt",
    "merge.txt",
    "gone.txt",
    "clash.txt",
    "dir/a",
    "dir/b",
    "local.txt",
    "big",
];

fn text(lines: &[&str]) -> Vec<u8> {
    lines.concat().into_bytes()
}

/// The old base and the new one.
fn move_bases() -> (MemSource, TreeId, TreeId) {
    let source = MemSource::new();
    let file = |data: Vec<u8>| BaseItem::File { exec: false, data };
    let old = vec![
        ("keep.txt".to_owned(), file(b"keep\n".to_vec())),
        (
            "merge.txt".to_owned(),
            file(text(&["1\n", "2\n", "3\n", "4\n", "5\n"])),
        ),
        ("gone.txt".to_owned(), file(b"gone\n".to_vec())),
        ("clash.txt".to_owned(), file(b"x\n".to_vec())),
        ("dir/a".to_owned(), file(b"a\n".to_vec())),
        ("big".to_owned(), file(big())),
    ];
    let mut new: Vec<(String, BaseItem)> = old
        .iter()
        .filter(|(path, _)| path != "gone.txt")
        .cloned()
        .collect();
    for (path, item) in &mut new {
        match path.as_str() {
            "keep.txt" => *item = file(b"kept\n".to_vec()),
            "merge.txt" => *item = file(text(&["1\n", "2\n", "3\n", "4\n", "five\n"])),
            "clash.txt" => *item = file(b"z\n".to_vec()),
            "dir/a" => *item = file(b"A\n".to_vec()),
            _ => {}
        }
    }
    new.push(("dir/b".to_owned(), file(b"b\n".to_vec())));
    let (old, _) = build_base(&source, &old);
    let (new, _) = build_base(&source, &new);
    (source, old, new)
}

/// What the workspace holds on the old base, with its changes.
fn on_old() -> Found {
    let mut found = Found::new();
    found.insert("keep.txt", Some(b"keep\n".to_vec()));
    found.insert(
        "merge.txt",
        Some(text(&["one\n", "2\n", "3\n", "4\n", "5\n"])),
    );
    found.insert("gone.txt", Some(b"gone\n".to_vec()));
    found.insert("clash.txt", Some(b"y\n".to_vec()));
    found.insert("dir/a", Some(b"a\n".to_vec()));
    found.insert("dir/b", None);
    found.insert("local.txt", Some(b"local\n".to_vec()));
    found.insert("big", Some(big()));
    found
}

/// What it holds on the new base, its changes merged.
fn on_new() -> Found {
    let labels = MoveLabels::default();
    let clash = urd_text::merge(b"x\n", b"y\n", b"z\n")
        .unwrap()
        .render(&urd_text::Labels {
            left: &labels.local,
            base: &labels.base,
            right: &labels.other,
        })
        .unwrap();
    let mut found = Found::new();
    found.insert("keep.txt", Some(b"kept\n".to_vec()));
    found.insert(
        "merge.txt",
        Some(text(&["one\n", "2\n", "3\n", "4\n", "five\n"])),
    );
    found.insert("gone.txt", None);
    found.insert("clash.txt", Some(clash));
    found.insert("dir/a", Some(b"A\n".to_vec()));
    found.insert("dir/b", Some(b"b\n".to_vec()));
    found.insert("local.txt", Some(b"local\n".to_vec()));
    found.insert("big", Some(big()));
    found
}

/// Opens the workspace on whichever of `bases` its overlay holds.
async fn open_on(
    env: &SimEnv,
    source: &MemSource,
    bases: [TreeId; 2],
) -> io::Result<(SimVfs, TreeId)> {
    for base in bases {
        let overlay = StoreOverlay::open_local(env.clone(), Path::new("/ws"))
            .await
            .map_err(io::Error::other)?;
        let cache = FileCache::open(env.clone(), Path::new("/cache")).await?;
        let opened = Vfs::open(
            env.clone(),
            source.clone(),
            overlay,
            cache,
            base,
            Options::default(),
        )
        .await;
        match opened {
            Ok(vfs) => return Ok((vfs, base)),
            Err(VfsError::OtherBase) => {}
            Err(error) => return Err(io::Error::other(error)),
        }
    }
    Err(io::Error::other("the workspace is on neither base"))
}

/// Writes all of `data` to the file at `path`, emptied first, and syncs it.
async fn rewrite(vfs: &SimVfs, path: &str, data: &[u8]) -> Result<(), Errno> {
    let ino = walk(vfs, path).await?;
    let flags = OpenFlags {
        truncate: true,
        ..OpenFlags::read_write()
    };
    let opened = vfs.open(ino, flags).await?;
    write_synced(vfs, ino, opened.fh, 0, data).await?;
    vfs.release(ino, opened.fh).await
}

/// The script of the move: changes, all synced (1); the move (2); a removal after it,
/// synced (3).
async fn move_script(vfs: &SimVfs, new: TreeId, done: &Cell<u64>) -> Result<(), Errno> {
    rewrite(
        vfs,
        "merge.txt",
        &text(&["one\n", "2\n", "3\n", "4\n", "5\n"]),
    )
    .await?;
    rewrite(vfs, "clash.txt", b"y\n").await?;
    // Read once, so that the move meets loaded entries.
    let _ = walk(vfs, "dir/a").await?;
    let _ = walk(vfs, "big").await?;
    let (entry, opened) = vfs
        .create(ROOT, b"local.txt", 0o644, OpenFlags::read_write())
        .await?;
    write_synced(vfs, entry.attr.ino, opened.fh, 0, b"local\n").await?;
    vfs.release(entry.attr.ino, opened.fh).await?;
    sync_dir(vfs, ROOT).await?;
    done.set(1);
    let report = vfs
        .move_base(new, &MoveLabels::default())
        .await
        .map_err(|_| Errno::Io)?;
    assert_eq!(report.merged.len(), 1, "{report:?}");
    assert_eq!(report.conflicts.len(), 1, "{report:?}");
    done.set(2);
    vfs.unlink(ROOT, b"keep.txt").await?;
    sync_dir(vfs, ROOT).await?;
    done.set(3);
    Ok(())
}

/// What a boot after the cut found: the base, the files, and the files once moved to the
/// new base if it was on the old one.
type MoveBoot = Result<(TreeId, Found, Option<Found>), String>;

/// Runs the move's script until it has acknowledged `steps` steps and `extra` steps of the
/// simulation more, cuts the power, boots again, and gives what was acknowledged and what
/// the boot found.
fn cut_move(seed: u64, steps: u64, extra: u64, mode: CrashMode) -> (u64, MoveBoot) {
    let (source, old, new) = move_bases();
    let mut sim = SimBuilder::new(seed)
        .dir_sync(DirSync::Own)
        .duration(Duration::from_secs(600))
        .build();
    let boots: Rc<RefCell<Vec<MoveBoot>>> = Rc::default();
    let done = Rc::new(Cell::new(0_u64));
    let (booted, reached) = (boots.clone(), done.clone());
    sim.host(HOST, move |env| {
        let (booted, reached, source) = (booted.clone(), reached.clone(), source.clone());
        async move {
            let first = booted.borrow().is_empty();
            let (vfs, base) = match open_on(&env, &source, [old, new]).await {
                Ok(opened) => opened,
                Err(error) => {
                    booted.borrow_mut().push(Err(error.to_string()));
                    return Err(error);
                }
            };
            if first {
                booted.borrow_mut().push(Ok((base, Found::new(), None)));
                move_script(&vfs, new, &reached).await.map_err(fail)?;
                return std::future::pending().await;
            }
            let found = match read_moved(&vfs).await {
                Ok(found) => found,
                Err(error) => {
                    booted.borrow_mut().push(Err(error.to_string()));
                    return Err(error);
                }
            };
            let moved = if base == old {
                if let Err(error) = vfs.move_base(new, &MoveLabels::default()).await {
                    booted.borrow_mut().push(Err(error.to_string()));
                    return Err(io::Error::other(error));
                }
                Some(read_moved(&vfs).await?)
            } else {
                None
            };
            booted.borrow_mut().push(Ok((base, found, moved)));
            std::future::pending().await
        }
    })
    .unwrap();
    let deadline = Duration::from_secs(300);
    while boots.borrow().is_empty() || done.get() < steps {
        assert!(sim.elapsed() < deadline, "step {steps} never reached");
        sim.step().unwrap();
    }
    for _ in 0..extra {
        sim.step().unwrap();
    }
    let acknowledged = done.get();
    sim.set_disk_faults(
        HOST,
        DiskFaults {
            crash_mode: mode,
            ..DiskFaults::default()
        },
    )
    .unwrap();
    sim.crash(HOST).unwrap();
    sim.restart(HOST).unwrap();
    while boots.borrow().len() < 2 {
        assert!(sim.elapsed() < deadline, "the workspace never opened again");
        sim.step().unwrap();
    }
    let found = boots.borrow()[1].clone();
    (acknowledged, found)
}

/// Checks that `found` is `expected`, naming the paths that differ.
fn same(found: &Found, expected: &Found, what: &str) {
    let short = |data: &Option<Vec<u8>>| {
        data.as_ref()
            .map(|data| String::from_utf8_lossy(&data[..data.len().min(40)]).into_owned())
    };
    let differ: Vec<String> = expected
        .iter()
        .filter(|(path, data)| found.get(*path) != Some(*data))
        .map(|(path, data)| {
            let got = found.get(path).and_then(short);
            format!("{path}: {got:?}, not {:?}", short(data))
        })
        .collect();
    assert!(differ.is_empty(), "{what}: {differ:?}");
}

/// The files of the move's script.
async fn read_moved(vfs: &SimVfs) -> io::Result<Found> {
    let mut found = Found::new();
    for path in MOVED {
        found.insert(path, read_path(vfs, path).await?);
    }
    Ok(found)
}

#[test]
fn a_move_cut_by_a_power_cut_is_on_one_base_or_the_other_and_finishes_when_made_again() {
    let (_, old, new) = move_bases();
    let (mut on_old_seen, mut on_new_seen) = (0, 0);
    for seed in 0..48_u64 {
        // Most cuts fall in the move, one step of the simulation after another.
        let (steps, extra) = match seed {
            0..40 => (1, seed),
            _ => (seed % 4, seed % 8),
        };
        let mode = if seed % 2 == 0 {
            CrashMode::Prefix
        } else {
            CrashMode::AnySubset
        };
        let (acknowledged, boot) = cut_move(seed, steps, extra, mode);
        let what = format!("seed {seed}, cut after step {acknowledged} ({mode:?})");
        let (base, found, moved) = boot.unwrap_or_else(|error| panic!("{what}: {error}"));
        if acknowledged < 1 {
            continue;
        }
        if base == old {
            assert!(acknowledged < 2, "{what}: an acknowledged move was lost");
            same(&found, &on_old(), &format!("{what}: on the old base"));
            same(&moved.unwrap(), &on_new(), &format!("{what}: moved again"));
            on_old_seen += 1;
        } else {
            assert_eq!(base, new, "{what}");
            let mut expected = on_new();
            // The removal after the move is there once acknowledged, and may be before.
            if acknowledged >= 3 || (acknowledged == 2 && found["keep.txt"].is_none()) {
                expected.insert("keep.txt", None);
            }
            same(&found, &expected, &format!("{what}: on the new base"));
            on_new_seen += 1;
        }
    }
    assert!(
        on_old_seen > 0 && on_new_seen > 0,
        "{on_old_seen} {on_new_seen}"
    );
}
