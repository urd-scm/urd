//! What outlives the daemon when the overlay keeps its log ([`StoreOverlay::logged`]), in the
//! simulation: every inode number the core gave names the same entry after a crash of the
//! daemon, and none is given again, as an NFS client keeps its handles across a restart
//! of its server and has no way to hear that one changed.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

mod support;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use support::{BaseItem, build_base};
use urd_env::sim::{DirSync, SimBuilder, SimEnv};
use urd_meta::LocalMeta;
use urd_types::id::TreeId;
use urd_vfs::{
    Errno, FileCache, Kind, MemSource, OpenFlags, Options, ROOT, RenameFlags, RequestFs,
    StoreOverlay, Vfs,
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
