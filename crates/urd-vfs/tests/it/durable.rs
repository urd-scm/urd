//! What outlives the daemon when the overlay keeps its log ([`StoreOverlay::logged`]), in the
//! simulation: every inode number the core gave names the same entry after a crash of the
//! daemon, and none is given again, as an NFS client keeps its handles across a restart
//! of its server and has no way to hear that one changed; and a change made durable by
//! [`Vfs::persist`] is there after a crash of the daemon ([`Durability::Process`]) or a
//! power cut ([`Durability::Disk`]), without a sync of the store.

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
    Durability, Errno, FileCache, Kind, MemSource, OpenFlags, Options, ROOT, RenameFlags,
    RequestFs, SetAttr, StoreOverlay, Vfs,
};

const HOST: &str = "h";

type SimVfs = Vfs<SimEnv, MemSource, StoreOverlay<SimEnv, LocalMeta<SimEnv>>>;

/// The numbers given, by path, and the kind of each.
type Given = BTreeMap<String, (u64, Kind)>;

/// Files in the directory `wide`: more than the numbers the high mark reserves at a time,
/// so that listing it raises the mark.
const WIDE: usize = 5000;

fn file(data: &[u8]) -> BaseItem {
    BaseItem::File {
        exec: false,
        data: data.to_vec(),
    }
}

fn base() -> (MemSource, TreeId) {
    let source = MemSource::new();
    let mut items = vec![
        ("a/b/c.txt".to_owned(), file(b"c")),
        ("a/d.txt".to_owned(), file(b"d")),
        ("e/f/g".to_owned(), file(b"g")),
        ("top".to_owned(), file(b"top")),
    ];
    for n in 0..WIDE {
        items.push((format!("wide/f{n:04}"), file(b"w")));
    }
    let (base, _) = build_base(&source, &items);
    (source, base)
}

async fn open(env: &SimEnv, source: &MemSource, base: TreeId) -> io::Result<SimVfs> {
    let overlay = StoreOverlay::open_local(env.clone(), Path::new("/ws"))
        .await
        .map_err(io::Error::other)?
        .logged()
        .await
        .map_err(io::Error::other)?;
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

async fn walk(vfs: &SimVfs, path: &str) -> Result<(u64, Kind), Errno> {
    let mut found = (ROOT, Kind::Dir);
    for name in path.split('/') {
        let attr = vfs.lookup(found.0, name.as_bytes()).await?.attr;
        found = (attr.ino, attr.kind);
    }
    Ok(found)
}

/// The names of the directory `ino`, with their numbers and kinds, from a listing.
async fn listing(vfs: &SimVfs, ino: u64) -> Result<Vec<(String, u64, Kind)>, Errno> {
    let fh = vfs.opendir(ino).await?;
    let mut entries = Vec::new();
    vfs.readdir(ino, fh, 0, false, &mut |entry| {
        entries.push((entry.name.to_owned(), entry.ino, entry.kind));
        true
    })
    .await?;
    vfs.releasedir(ino, fh).await?;
    Ok(entries)
}

/// Gives numbers as a kernel asks for them, through lookups, a listing and new entries,
/// syncing nothing; notes each in `given`.
async fn give(vfs: &SimVfs, given: &RefCell<Given>) -> Result<(), Errno> {
    let note = |path: &str, found: (u64, Kind)| {
        given.borrow_mut().insert(path.to_owned(), found);
    };
    for path in ["a/b/c.txt", "a/d.txt", "top"] {
        note(path, walk(vfs, path).await?);
    }
    // Numbered, and noted once moved.
    walk(vfs, "e/f/g").await?;
    let (wide, _) = walk(vfs, "wide").await?;
    for (name, ino, kind) in listing(vfs, wide).await? {
        note(&format!("wide/{name}"), (ino, kind));
    }
    let (b, _) = walk(vfs, "a/b").await?;
    let (entry, opened) = vfs
        .create(b, b"new", 0o644, OpenFlags::read_write())
        .await?;
    vfs.write(entry.attr.ino, opened.fh, 0, b"new").await?;
    vfs.release(entry.attr.ino, opened.fh).await?;
    note("a/b/new", (entry.attr.ino, Kind::File));
    let (a, _) = walk(vfs, "a").await?;
    let sub = vfs.mkdir(a, b"sub", 0o755).await?.attr.ino;
    note("a/sub", (sub, Kind::Dir));
    let link = vfs.symlink(sub, b"link", b"../d.txt").await?.attr.ino;
    note("a/sub/link", (link, Kind::Symlink));
    let (e, _) = walk(vfs, "e").await?;
    vfs.rename(e, b"f", a, b"f2", RenameFlags::default())
        .await?;
    note("a/f2", walk(vfs, "a/f2").await?);
    note("a/f2/g", walk(vfs, "a/f2/g").await?);
    Ok(())
}

/// What the boot after the crash found wrong, if anything.
async fn check(vfs: &SimVfs, given: &Given) -> Result<(), String> {
    // A kernel that kept its handles asks by number first, before any lookup.
    for (path, (ino, kind)) in given {
        let attr = vfs
            .getattr(*ino)
            .await
            .map_err(|errno| format!("{path}: the number {ino} answers {errno}"))?;
        if attr.kind != *kind {
            return Err(format!("{path}: the number {ino} is a {:?}", attr.kind));
        }
    }
    for (path, (ino, _)) in given {
        let (found, _) = walk(vfs, path)
            .await
            .map_err(|errno| format!("{path}: {errno}"))?;
        if found != *ino {
            return Err(format!("{path}: the number {found}, not {ino}"));
        }
    }
    // New entries get numbers never given before.
    let (a, _) = walk(vfs, "a").await.map_err(|errno| errno.to_string())?;
    for name in ["fresh1", "fresh2", "fresh3"] {
        let fresh = vfs
            .mkdir(a, name.as_bytes(), 0o755)
            .await
            .map_err(|errno| errno.to_string())?
            .attr
            .ino;
        if let Some((path, _)) = given.iter().find(|(_, (ino, _))| *ino == fresh) {
            return Err(format!("the number {fresh} of {path} was given again"));
        }
    }
    Ok(())
}

/// Gives numbers on a first boot, lets the simulation run `extra` steps more, ends the
/// daemon as a crash does (its process gone, its disk as the system left it), and gives
/// what the second boot found wrong.
fn crash_after_numbers(seed: u64, extra: u64) -> Result<usize, String> {
    let (source, base) = base();
    let mut sim = SimBuilder::new(seed)
        .dir_sync(DirSync::Own)
        .duration(Duration::from_secs(600))
        .build();
    let given: Rc<RefCell<Given>> = Rc::default();
    let boots: Rc<RefCell<Vec<Result<(), String>>>> = Rc::default();
    let gave = Rc::new(RefCell::new(false));
    let (noted, booted, done) = (given.clone(), boots.clone(), gave.clone());
    sim.host(HOST, move |env| {
        let (noted, booted, done, source) =
            (noted.clone(), booted.clone(), done.clone(), source.clone());
        async move {
            let first = booted.borrow().is_empty();
            let vfs = match open(&env, &source, base).await {
                Ok(vfs) => vfs,
                Err(error) => {
                    booted.borrow_mut().push(Err(error.to_string()));
                    return Err(error);
                }
            };
            if first {
                booted.borrow_mut().push(Ok(()));
                give(&vfs, &noted).await.map_err(fail)?;
                *done.borrow_mut() = true;
            } else {
                let given = noted.borrow().clone();
                let checked = check(&vfs, &given).await;
                booted.borrow_mut().push(checked);
            }
            std::future::pending().await
        }
    })
    .unwrap();
    let deadline = Duration::from_secs(300);
    while !*gave.borrow() {
        assert!(sim.elapsed() < deadline, "the numbers were never given");
        sim.step().unwrap();
    }
    for _ in 0..extra {
        sim.step().unwrap();
    }
    sim.restart(HOST).unwrap();
    while boots.borrow().len() < 2 {
        assert!(sim.elapsed() < deadline, "the workspace never opened again");
        sim.step().unwrap();
    }
    let checked = boots.borrow()[1].clone();
    checked.map(|()| given.borrow().len())
}

#[test]
fn numbers_given_before_a_crash_of_the_daemon_name_the_same_entries_after_it_and_none_is_given_again()
 {
    for seed in 0..6_u64 {
        let given = crash_after_numbers(seed, seed * 3)
            .unwrap_or_else(|error| panic!("seed {seed}: {error}"));
        assert_eq!(given, WIDE + 8, "seed {seed}");
    }
}

// ----- changes made durable one at a time -----

/// The renames and changes of mode of the script, after its first steps.
const PAIRS: usize = 8;

/// The steps of the script.
const STEPS: u64 = 12 + 2 * PAIRS as u64;

fn changes_base() -> (MemSource, TreeId) {
    let source = MemSource::new();
    let mut items = vec![
        ("dir/x".to_owned(), file(b"x")),
        ("dir/y".to_owned(), file(b"y of the base")),
        ("trunc".to_owned(), file(b"a file cut short")),
    ];
    for n in 1..=PAIRS + 3 {
        items.push((format!("f{n:02}"), file(format!("file {n}").as_bytes())));
    }
    for n in 0..20 {
        items.push((format!("list/e{n:02}"), file(b"e")));
    }
    let (base, _) = build_base(&source, &items);
    (source, base)
}

fn perm(perm: u16) -> SetAttr {
    SetAttr {
        perm: Some(perm),
        ..SetAttr::default()
    }
}

/// The barriers the store was asked for so far.
fn barriers(vfs: &SimVfs) -> u64 {
    vfs.overlay().meta().activity().barriers_asked
}

/// What the script's steps acknowledged, and whether the store was asked for a barrier
/// after the opening.
#[derive(Default)]
struct Progress {
    done: Cell<u64>,
    barrier: Cell<bool>,
    given: RefCell<Given>,
}

/// Makes the changes of the script, each made durable to `level` (or by an `fsync`) before
/// the next: steps 1 and up.
async fn changes(vfs: &SimVfs, level: Durability, progress: &Progress) -> Result<(), Errno> {
    let before = barriers(vfs);
    let ack = |step: u64| {
        if barriers(vfs) != before {
            progress.barrier.set(true);
        }
        progress.done.set(step);
    };
    let persist = || async { vfs.persist(level).await.map_err(|_| Errno::Io) };
    // 1. Numbers, from a listing.
    let (list, _) = walk(vfs, "list").await?;
    for (name, ino, kind) in listing(vfs, list).await? {
        progress
            .given
            .borrow_mut()
            .insert(format!("list/{name}"), (ino, kind));
    }
    persist().await?;
    ack(1);
    // 2. A change of mode.
    let (f01, _) = walk(vfs, "f01").await?;
    vfs.setattr(f01, None, perm(0o600)).await?;
    persist().await?;
    ack(2);
    // 3. A rename into a directory.
    let (dir, _) = walk(vfs, "dir").await?;
    vfs.rename(ROOT, b"f02", dir, b"f02", RenameFlags::default())
        .await?;
    persist().await?;
    ack(3);
    // 4. A new directory.
    let new = vfs.mkdir(ROOT, b"new", 0o700).await?.attr.ino;
    persist().await?;
    ack(4);
    // 5. A link.
    vfs.symlink(new, b"l", b"target").await?;
    persist().await?;
    ack(5);
    // 6. A removal.
    vfs.unlink(ROOT, b"f03").await?;
    persist().await?;
    ack(6);
    // 7. A new empty file.
    let (entry, opened) = vfs
        .create(new, b"file", 0o640, OpenFlags::read_write())
        .await?;
    vfs.release(entry.attr.ino, opened.fh).await?;
    persist().await?;
    ack(7);
    // 8. A rename from one directory to another.
    vfs.rename(dir, b"x", new, b"x", RenameFlags::default())
        .await?;
    persist().await?;
    ack(8);
    // 9. A write to a file of the base, which copies it.
    let (y, _) = walk(vfs, "dir/y").await?;
    let opened = vfs.open(y, OpenFlags::read_write()).await?;
    vfs.write(y, opened.fh, 0, b"Y").await?;
    vfs.release(y, opened.fh).await?;
    persist().await?;
    ack(9);
    // 10. A file of the base cut short.
    let (trunc, _) = walk(vfs, "trunc").await?;
    vfs.setattr(
        trunc,
        None,
        SetAttr {
            size: Some(3),
            ..SetAttr::default()
        },
    )
    .await?;
    persist().await?;
    ack(10);
    // 11. A new file written and synced through its handle, as a client's fsync does.
    let (entry, opened) = vfs
        .create(new, b"data", 0o644, OpenFlags::read_write())
        .await?;
    vfs.write(entry.attr.ino, opened.fh, 0, b"data").await?;
    vfs.fsync(entry.attr.ino, opened.fh, false).await?;
    vfs.release(entry.attr.ino, opened.fh).await?;
    ack(11);
    // 12. A change of mode of the new directory.
    vfs.setattr(new, None, perm(0o755)).await?;
    persist().await?;
    ack(12);
    // Then renames and changes of mode, one after the other.
    for n in 0..PAIRS {
        let from = format!("f{:02}", n + 4);
        let to = format!("g{:02}", n + 4);
        vfs.rename(
            ROOT,
            from.as_bytes(),
            ROOT,
            to.as_bytes(),
            RenameFlags::default(),
        )
        .await?;
        persist().await?;
        ack(13 + 2 * n as u64);
        let (moved, _) = walk(vfs, &to).await?;
        vfs.setattr(moved, None, perm(0o640)).await?;
        persist().await?;
        ack(14 + 2 * n as u64);
    }
    Ok(())
}

/// The content of the file at `path`, if there is one.
async fn read(vfs: &SimVfs, path: &str) -> Result<Option<Vec<u8>>, Errno> {
    let ino = match walk(vfs, path).await {
        Ok((ino, _)) => ino,
        Err(Errno::NoEnt) => return Ok(None),
        Err(errno) => return Err(errno),
    };
    let opened = vfs.open(ino, OpenFlags::read_only()).await?;
    let data = vfs.read(ino, opened.fh, 0, 1 << 16).await?;
    vfs.release(ino, opened.fh).await?;
    Ok(Some(data))
}

async fn mode(vfs: &SimVfs, path: &str) -> Result<Option<u16>, Errno> {
    match walk(vfs, path).await {
        Ok((ino, _)) => Ok(Some(vfs.getattr(ino).await?.perm)),
        Err(Errno::NoEnt) => Ok(None),
        Err(errno) => Err(errno),
    }
}

/// Whether each step's change shows, by step (the first, the numbers, is told apart: whether
/// they name the same entries), or what is wrong.
async fn shown(vfs: &SimVfs, given: &Given) -> Result<(bool, Vec<bool>), String> {
    let e = |errno: Errno| errno.to_string();
    let mut numbers = true;
    for (path, (ino, kind)) in given {
        match vfs.getattr(*ino).await {
            Ok(attr) if attr.kind == *kind => {}
            _ => numbers = false,
        }
        if walk(vfs, path).await.map_err(e)?.0 != *ino {
            numbers = false;
        }
    }
    let whole = |path: &str, a: bool, b: bool| {
        if a == b {
            Err(format!("{path}: at both names or none"))
        } else {
            Ok(b)
        }
    };
    let f02 = whole(
        "f02",
        read(vfs, "f02").await.map_err(e)?.is_some(),
        read(vfs, "dir/f02").await.map_err(e)?.is_some(),
    )?;
    let x = whole(
        "x",
        read(vfs, "dir/x").await.map_err(e)?.is_some(),
        read(vfs, "new/x").await.map_err(e)?.is_some(),
    )?;
    let new = mode(vfs, "new").await.map_err(e)?;
    let link = match walk(vfs, "new/l").await {
        Ok((ino, _)) => vfs.readlink(ino).await.map_err(e)? == b"target",
        Err(Errno::NoEnt) => false,
        Err(errno) => return Err(errno.to_string()),
    };
    let y = read(vfs, "dir/y").await.map_err(e)?.unwrap_or_default();
    let trunc = read(vfs, "trunc").await.map_err(e)?.unwrap_or_default();
    let mut steps = vec![
        false,
        numbers,
        mode(vfs, "f01").await.map_err(e)? == Some(0o600),
        f02,
        new.is_some(),
        link,
        read(vfs, "f03").await.map_err(e)?.is_none(),
        mode(vfs, "new/file").await.map_err(e)? == Some(0o640),
        x,
        y == b"Y of the base",
        trunc == b"a f",
        read(vfs, "new/data").await.map_err(e)?.as_deref() == Some(&b"data"[..]),
        new == Some(0o755),
    ];
    for n in 0..PAIRS {
        let (from, to) = (format!("f{:02}", n + 4), format!("g{:02}", n + 4));
        let moved = whole(
            &from,
            read(vfs, &from).await.map_err(e)?.is_some(),
            read(vfs, &to).await.map_err(e)?.is_some(),
        )?;
        steps.push(moved);
        steps.push(moved && mode(vfs, &to).await.map_err(e)? == Some(0o640));
    }
    Ok((numbers, steps))
}

/// What the boot after the end of the daemon found: whether the numbers given name the same
/// entries, and whether each step shows; or what is wrong.
type Boot = Result<(bool, Vec<bool>), String>;

/// Runs the script with `level` until it has acknowledged `steps` steps and `extra` steps of
/// the simulation more, then ends the daemon (a power cut with `power`, else a crash of its
/// process), boots again, and gives what was acknowledged, whether the store was asked for
/// a barrier, and what the boot found.
fn cut_changes(
    seed: u64,
    level: Durability,
    steps: u64,
    extra: u64,
    power: Option<CrashMode>,
) -> (u64, bool, Boot) {
    let (source, base) = changes_base();
    let mut sim = SimBuilder::new(seed)
        .dir_sync(DirSync::Own)
        .duration(Duration::from_secs(600))
        .build();
    let boots: Rc<RefCell<Vec<Boot>>> = Rc::default();
    let progress = Rc::new(Progress::default());
    let (booted, reached) = (boots.clone(), progress.clone());
    sim.host(HOST, move |env| {
        let (booted, reached, source) = (booted.clone(), reached.clone(), source.clone());
        async move {
            let first = booted.borrow().is_empty();
            let vfs = match open(&env, &source, base).await {
                Ok(vfs) => vfs,
                Err(error) => {
                    booted.borrow_mut().push(Err(error.to_string()));
                    return Err(error);
                }
            };
            if first {
                booted.borrow_mut().push(Ok((true, Vec::new())));
                changes(&vfs, level, &reached).await.map_err(fail)?;
            } else {
                let given = reached.given.borrow().clone();
                let found = shown(&vfs, &given).await;
                booted.borrow_mut().push(found);
            }
            std::future::pending().await
        }
    })
    .unwrap();
    let deadline = Duration::from_secs(300);
    while boots.borrow().is_empty() || progress.done.get() < steps {
        assert!(sim.elapsed() < deadline, "step {steps} never reached");
        sim.step().unwrap();
    }
    for _ in 0..extra {
        sim.step().unwrap();
    }
    let acknowledged = progress.done.get();
    if let Some(mode) = power {
        sim.set_disk_faults(
            HOST,
            DiskFaults {
                crash_mode: mode,
                ..DiskFaults::default()
            },
        )
        .unwrap();
        sim.crash(HOST).unwrap();
    }
    sim.restart(HOST).unwrap();
    while boots.borrow().len() < 2 {
        assert!(sim.elapsed() < deadline, "the workspace never opened again");
        sim.step().unwrap();
    }
    let found = boots.borrow()[1].clone();
    (acknowledged, progress.barrier.get(), found)
}

/// Checks that every step acknowledged shows, and that the steps that show are the first
/// ones: a state the workspace was in.
fn check_steps(acknowledged: u64, steps: &[bool], what: &str) {
    let leading = steps[2..].iter().take_while(|shown| **shown).count();
    let shown = leading as u64 + 1;
    assert!(
        shown >= acknowledged.max(1),
        "{what}: step {} was acknowledged and doesn't show: {steps:?}",
        shown + 1
    );
    assert!(
        steps[2..].iter().skip(leading).all(|shown| !*shown),
        "{what}: a step shows after one that doesn't: {steps:?}"
    );
}

#[test]
fn a_change_persisted_to_the_disk_survives_a_power_cut_without_a_sync_of_the_store() {
    for seed in 0..32_u64 {
        let steps = seed % (STEPS + 1);
        let extra = (seed * 7) % 30;
        let mode = if seed % 2 == 0 {
            CrashMode::Prefix
        } else {
            CrashMode::AnySubset
        };
        let (acknowledged, barrier, found) =
            cut_changes(seed, Durability::Disk, steps, extra, Some(mode));
        let what = format!("seed {seed}, cut after step {acknowledged} ({mode:?})");
        assert!(!barrier, "{what}: the store was asked for a barrier");
        let (numbers, steps) = found.unwrap_or_else(|error| panic!("{what}: {error}"));
        if acknowledged >= 1 {
            assert!(numbers, "{what}: a number given changed");
        }
        check_steps(acknowledged, &steps, &what);
    }
}

#[test]
fn a_change_persisted_to_the_process_survives_a_crash_of_the_daemon_without_any_sync() {
    for seed in 0..16_u64 {
        let steps = seed % (STEPS + 1);
        let extra = (seed * 5) % 20;
        let (acknowledged, barrier, found) =
            cut_changes(seed, Durability::Process, steps, extra, None);
        let what = format!("seed {seed}, crash after step {acknowledged}");
        assert!(!barrier, "{what}: the store was asked for a barrier");
        let (numbers, steps) = found.unwrap_or_else(|error| panic!("{what}: {error}"));
        if acknowledged >= 1 {
            assert!(numbers, "{what}: a number given changed");
        }
        check_steps(acknowledged, &steps, &what);
    }
}
