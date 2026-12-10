//! Specification of how the simulated disk makes changes to directories durable, and what a
//! crash keeps of the others.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use urd_env::sim::{DirSync, DiskFaults, SimBuilder, SimEnv, SimRng};
use urd_env::{EntryKind, Env, File, FileId, Fs, Metadata, OpenOptions};

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// `name` in the directory `dir`, both written with slashes, as the simulation reads them on
/// every system.
fn join(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// The 64-bit FNV-1a hash of `bytes`: a short fingerprint for a test to pin.
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// What a walk found at a path: what it is, and its content (a link's target).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Seen {
    meta: Metadata,
    content: Vec<u8>,
}

/// Everything below the root, by path.
type Tree = BTreeMap<String, Seen>;

/// What the host sees of its disk.
fn walk(env: &SimEnv) -> io::Result<Tree> {
    let fs = env.fs();
    let mut tree = Tree::new();
    let mut todo = vec!["/".to_owned()];
    while let Some(dir) = todo.pop() {
        for entry in fs.read_dir(Path::new(&dir))? {
            let path = join(&dir, &entry.name.to_string_lossy());
            let meta = fs.metadata(Path::new(&path))?;
            let content = match entry.kind {
                EntryKind::File => {
                    let file = fs.open(Path::new(&path), &OpenOptions::read_only())?;
                    let mut bytes = vec![0; usize::try_from(file.len()?).unwrap()];
                    file.read_exact_at(&mut bytes, 0)?;
                    bytes
                }
                EntryKind::Symlink => fs
                    .read_link(Path::new(&path))?
                    .to_string_lossy()
                    .into_owned()
                    .into_bytes(),
                _ => {
                    todo.push(path.clone());
                    Vec::new()
                }
            };
            tree.insert(path, Seen { meta, content });
        }
    }
    Ok(tree)
}

/// A tree as text: a line per entry with its kind, id, length, time, executable bit, and a
/// fingerprint of its content.
fn describe(tree: &Tree) -> String {
    let mut out = String::new();
    for (path, Seen { meta, content }) in tree {
        let modified = meta.modified.duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let id = meta.id.map(|id| hex(&id.to_bytes()));
        let _ = writeln!(
            out,
            "{path} {:?} {id:?} {} {modified} {:?} {:016x}",
            meta.kind,
            meta.len,
            meta.executable,
            fnv(content)
        );
    }
    out
}

/// Where the operations of [`one_change`] happen.
const PARENTS: [&str; 4] = ["/", "/a", "/a/b", "/c"];
const NAMES: [&str; 5] = ["x", "y", "a", "b", "c"];

/// One operation on the disk, chosen by `draw`: a directory made or removed, a file written
/// (and synced, now and then), renamed or removed, a directory synced, an executable bit
/// set, a link made. Its error, if any, is ignored.
fn one_change(env: &SimEnv, draw: u64) {
    let fs = env.fs();
    let pick = |shift: u32, of: usize| usize::try_from(draw >> shift).unwrap_or(0) % of;
    let dir = PARENTS[pick(8, PARENTS.len())];
    let path = join(dir, NAMES[pick(12, NAMES.len())]);
    let other = join(
        PARENTS[pick(16, PARENTS.len())],
        NAMES[pick(20, NAMES.len())],
    );
    let (path, other) = (Path::new(&path), Path::new(&other));
    let _ = match draw % 10 {
        0 => fs.create_dir_all(path),
        1 | 2 => fs.open(path, &OpenOptions::create()).and_then(|file| {
            let bytes = vec![u8::try_from(draw >> 24 & 0xff).unwrap(); pick(32, 900)];
            file.write_all_at(&bytes, draw >> 44 & 0x1ff)?;
            if draw >> 56 & 1 == 1 {
                file.sync_data()?;
            }
            Ok(())
        }),
        3 => fs.rename(path, other),
        4 => fs.remove_file(path),
        5 => fs.remove_dir(path),
        6 | 7 => fs.sync_dir(Path::new(dir)),
        8 => fs.set_executable(path, draw >> 28 & 1 == 1),
        _ => fs.symlink(other, path),
    };
}

/// A run that leaves much to its crashes: on the host `h`, batches of [`one_change`], most of
/// them in blocking work, while the power goes out four times, at moments of the seed.
/// Returns the digest of the trace, and the disk as the host sees it after a last crash.
fn crashing_run(builder: SimBuilder) -> (String, String) {
    let seen: Rc<RefCell<Option<Tree>>> = Rc::default();
    let finishing = Rc::new(Cell::new(false));
    let (out, last) = (seen.clone(), finishing.clone());
    let mut sim = builder.build();
    sim.host("h", move |env| {
        let (out, last) = (out.clone(), last.clone());
        async move {
            if last.get() {
                out.replace(Some(walk(&env)?));
                return std::future::pending().await;
            }
            loop {
                let draw = env.random_u64()?;
                let draws = (0..=draw % 4)
                    .map(|_| env.random_u64())
                    .collect::<io::Result<Vec<u64>>>()?;
                // One batch in four outside blocking work.
                if (draw >> 8).is_multiple_of(4) {
                    for one in draws {
                        one_change(&env, one);
                    }
                } else {
                    let inside = env.clone();
                    env.blocking(move || {
                        for one in draws {
                            one_change(&inside, one);
                        }
                    })
                    .await;
                }
                tokio::time::sleep(Duration::from_micros(draw >> 16 & 0xfff)).await;
            }
        }
    })
    .unwrap();
    let faults = DiskFaults {
        min_latency: Duration::from_micros(100),
        max_latency: ms(2),
        min_sync_latency: ms(1),
        max_sync_latency: ms(4),
        ..DiskFaults::default()
    };
    sim.set_disk_faults("h", faults).unwrap();
    let mut nemesis = sim.rng("nemesis");
    for _ in 0..4 {
        sim.run_for(nemesis.duration(ms(5), ms(60))).unwrap();
        sim.crash("h").unwrap();
        sim.restart("h").unwrap();
    }
    sim.run_for(nemesis.duration(ms(5), ms(60))).unwrap();
    finishing.set(true);
    sim.crash("h").unwrap();
    sim.restart("h").unwrap();
    while seen.borrow().is_none() {
        sim.step().unwrap();
    }
    let tree = seen.take().unwrap();
    (hex(&sim.trace().digest()), describe(&tree))
}

/// Of [`crashing_run`] under the defaults, by seed: the digest of the trace, and a
/// fingerprint of the disk at the end. Each directory sync and each crash is in them.
const PINNED: [(u64, &str, u64); 6] = [
    (
        0,
        "bcb14de416a816ef41ae7c0e3938221fdd89e888a998a19415f85a79750c9f7c",
        0x52eb_1487_3584_3589,
    ),
    (
        1,
        "0790dda57f641b725387e75181e05438d0820d5b85661f5117aaaa32d245733b",
        0xae6b_ba96_e0d5_70a6,
    ),
    (
        2,
        "c12d5454726df7b976caf54449f01b7e2ced60bd18ee979b850363e7beb32106",
        0x2841_afb0_ed8f_f40e,
    ),
    (
        3,
        "49488e6441c1599c8ac1309e5e81a9c1b627a1dd1f04ad8910cb07fee51a074e",
        0x4a89_bfe2_9cec_7ab9,
    ),
    (
        4,
        "db60f3e29ef2eada0d41f87e441740eb871723a420d0c09c92894a1aa59bff2f",
        0x0ebb_0b22_a242_a475,
    ),
    (
        5,
        "2a80087d26392a249a942d567c79a586bc702661713d5b9126cdd912553f601e",
        0x0853_1e7d_58dc_6226,
    ),
];

#[test]
fn the_default_disk_gives_each_seed_the_run_it_gave() {
    for (seed, trace, disk) in PINNED {
        let (got_trace, got_disk) = crashing_run(SimBuilder::new(seed));
        assert_eq!(
            (got_trace.as_str(), fnv(got_disk.as_bytes())),
            (trace, disk),
            "seed {seed}: the disk at the end is\n{got_disk}"
        );
    }
}

#[test]
#[ignore = "prints what to pin in `PINNED`"]
fn print_crashing_runs() {
    for (seed, _, _) in PINNED {
        let (trace, disk) = crashing_run(SimBuilder::new(seed));
        println!(
            "({seed}, \"{trace}\", 0x{:016x}), // {} entries",
            fnv(disk.as_bytes()),
            disk.lines().count()
        );
    }
}

#[test]
fn each_directory_on_its_own_gives_one_run_per_seed() {
    let mut apart = 0;
    for seed in 0..3 {
        let own = crashing_run(with(seed, DirSync::Own));
        assert_eq!(own, crashing_run(with(seed, DirSync::Own)), "seed {seed}");
        apart += usize::from(own.1 != crashing_run(SimBuilder::new(seed)).1);
    }
    assert!(apart > 0, "the two ways of syncing left the same disks");
}

// ----- cases by hand -----

/// A simulation of `seed` whose directory syncs are `mode`.
fn with(seed: u64, mode: DirSync) -> SimBuilder {
    SimBuilder::new(seed).dir_sync(mode)
}

/// A disk whose operations, syncs included, take 10 ms each.
fn steady() -> DiskFaults {
    DiskFaults {
        min_latency: ms(10),
        max_latency: ms(10),
        min_sync_latency: ms(10),
        max_sync_latency: ms(10),
        ..DiskFaults::default()
    }
}

/// What the host `h` sees of its disk after a power cut: it runs `script` once, the power
/// goes out `crash_at` after the start (or as soon as the script is done), and the host,
/// started again, walks its disk.
fn after_crash<S, Fut>(
    builder: SimBuilder,
    faults: DiskFaults,
    crash_at: Option<Duration>,
    script: S,
) -> Tree
where
    S: Fn(SimEnv) -> Fut + 'static,
    Fut: Future<Output = io::Result<()>> + 'static,
{
    let boots = Rc::new(Cell::new(0));
    let done = Rc::new(Cell::new(false));
    let seen: Rc<RefCell<Option<Tree>>> = Rc::default();
    let (count, finished, out) = (boots.clone(), done.clone(), seen.clone());
    let script = Rc::new(script);
    let mut sim = builder.build();
    sim.host("h", move |env| {
        count.set(count.get() + 1);
        let first = count.get() == 1;
        let (finished, out, script) = (finished.clone(), out.clone(), script.clone());
        async move {
            if first {
                script(env).await?;
                finished.set(true);
            } else {
                out.replace(Some(walk(&env)?));
            }
            std::future::pending().await
        }
    })
    .unwrap();
    sim.set_disk_faults("h", faults).unwrap();
    match crash_at {
        Some(at) => sim.run_for(at).unwrap(),
        None => {
            while !done.get() {
                assert!(sim.is_running("h").unwrap(), "the script failed");
                sim.step().unwrap();
            }
        }
    }
    sim.crash("h").unwrap();
    sim.restart("h").unwrap();
    while seen.borrow().is_none() {
        sim.step().unwrap();
    }
    seen.take().unwrap()
}

/// `/a/b/c` made at once, and in it the file `f` with its data synced, then the directories
/// `synced` synced, in order.
fn file_in_new_directories(env: &SimEnv, synced: &[&str]) -> io::Result<()> {
    let fs = env.fs();
    fs.create_dir_all(Path::new("/a/b/c"))?;
    let file = fs.open(Path::new("/a/b/c/f"), &OpenOptions::create_new())?;
    file.write_all_at(b"data", 0)?;
    file.sync_data()?;
    for dir in synced {
        fs.sync_dir(Path::new(dir))?;
    }
    Ok(())
}

const CHAIN: [&str; 4] = ["/a", "/a/b", "/a/b/c", "/a/b/c/f"];

/// How far down `/a/b/c/f` a crash left the tree, checking that it left nothing else and
/// the file whole.
fn depth(tree: &Tree, seed: u64) -> usize {
    let depth = CHAIN
        .iter()
        .take_while(|path| tree.contains_key(**path))
        .count();
    let paths: Vec<&String> = tree.keys().collect();
    assert_eq!(paths, CHAIN[..depth], "seed {seed}");
    if let Some(file) = tree.get("/a/b/c/f") {
        assert_eq!(file.content, b"data", "seed {seed}");
    }
    depth
}

#[test]
fn a_new_directory_whose_parent_was_never_synced_may_vanish_with_what_was_synced_in_it() {
    // The file and its entry in `c` are durable, but no entry above: a crash may lose `a`,
    // `b` or `c`, each with all it holds, and never brings the file back without them.
    let mut outcomes = BTreeSet::new();
    for seed in 0..200 {
        let tree = after_crash(
            with(seed, DirSync::Own),
            DiskFaults::default(),
            None,
            |env| async move { file_in_new_directories(&env, &["/a/b/c"]) },
        );
        let depth = depth(&tree, seed);
        assert_ne!(
            depth, 3,
            "seed {seed}: `c` came back without the file synced in it"
        );
        outcomes.insert(depth);
    }
    assert_eq!(outcomes, BTreeSet::from([0, 1, 2, 4]));
}

#[test]
fn a_new_file_survives_every_crash_once_each_directory_up_to_the_root_is_synced() {
    for synced in [
        ["/a/b/c", "/a/b", "/a", "/"],
        // The order makes no difference.
        ["/", "/a", "/a/b", "/a/b/c"],
    ] {
        for seed in 0..100 {
            let tree = after_crash(
                with(seed, DirSync::Own),
                DiskFaults::default(),
                None,
                move |env| async move { file_in_new_directories(&env, &synced) },
            );
            assert_eq!(depth(&tree, seed), 4, "{synced:?}, seed {seed}");
        }
    }
}

#[test]
fn one_journal_keeps_the_new_file_when_only_its_directory_is_synced() {
    // The kinder disk, and the default: the sync of `c` commits the journal up to it, the
    // creations of `a` and `b` included.
    for seed in 0..100 {
        let tree = after_crash(
            SimBuilder::new(seed),
            DiskFaults::default(),
            None,
            |env| async move { file_in_new_directories(&env, &["/a/b/c"]) },
        );
        assert_eq!(depth(&tree, seed), 4, "seed {seed}");
    }
}

/// `/a/b/c/f` made with its data, nothing synced, then a sync of the whole file system,
/// then `/late` made after it.
fn everything_then_a_sync_of_the_file_system(env: &SimEnv) -> io::Result<()> {
    let fs = env.fs();
    fs.create_dir_all(Path::new("/a/b/c"))?;
    let file = fs.open(Path::new("/a/b/c/f"), &OpenOptions::create_new())?;
    file.write_all_at(b"data", 0)?;
    fs.sync_fs(Path::new("/a/b/c/f"))?;
    fs.create_dir_all(Path::new("/late"))
}

#[test]
fn a_sync_of_the_file_system_keeps_every_change_made_before_it_in_both_modes() {
    for mode in [DirSync::Journal, DirSync::Own] {
        let mut late = BTreeSet::new();
        for seed in 0..100 {
            let tree = after_crash(
                with(seed, mode),
                DiskFaults::default(),
                None,
                |env| async move { everything_then_a_sync_of_the_file_system(&env) },
            );
            let kept = tree.contains_key("/late");
            late.insert(kept);
            let tree: Tree = tree
                .into_iter()
                .filter(|(path, _)| path != "/late")
                .collect();
            assert_eq!(depth(&tree, seed), 4, "{mode:?}, seed {seed}");
        }
        // What came after it is not covered: a crash may lose it.
        assert_eq!(late, BTreeSet::from([false, true]), "{mode:?}");
    }
}

/// The durable directories `dirs`, each in the root.
fn durable_dirs(env: &SimEnv, dirs: &[&str]) -> io::Result<()> {
    for dir in dirs {
        env.fs().create_dir_all(Path::new(dir))?;
    }
    env.fs().sync_dir(Path::new("/"))
}

/// A new file at `path`, holding `content`, synced.
fn synced_file(env: &SimEnv, path: &str, content: &[u8]) -> io::Result<()> {
    let file = env.fs().open(Path::new(path), &OpenOptions::create_new())?;
    file.write_all_at(content, 0)?;
    file.sync_data()
}

/// `/d/q` durable; then `/d/p` made, and `q` renamed from `/d` to `/e`; then `synced`.
fn rename_between_directories(env: &SimEnv, synced: &[&str]) -> io::Result<()> {
    durable_dirs(env, &["/d", "/e"])?;
    synced_file(env, "/d/q", b"q")?;
    env.fs().sync_dir(Path::new("/d"))?;
    synced_file(env, "/d/p", b"p")?;
    env.fs().rename(Path::new("/d/q"), Path::new("/e/q"))?;
    for dir in synced {
        env.fs().sync_dir(Path::new(dir))?;
    }
    Ok(())
}

#[test]
fn a_sync_of_either_side_makes_a_rename_durable_with_what_its_source_had_before() {
    for synced in ["/e", "/d"] {
        for seed in 0..100 {
            let tree = after_crash(
                with(seed, DirSync::Own),
                DiskFaults::default(),
                None,
                move |env| async move { rename_between_directories(&env, &[synced]) },
            );
            assert!(tree.contains_key("/e/q"), "{synced}, seed {seed}: {tree:?}");
            assert!(!tree.contains_key("/d/q"), "{synced}, seed {seed}");
            // Made in `/d` before the rename, so durable with it.
            assert!(tree.contains_key("/d/p"), "{synced}, seed {seed}");
        }
    }
}

#[test]
fn an_unsynced_rename_between_directories_survives_on_both_sides_or_on_neither() {
    let mut outcomes = BTreeSet::new();
    for seed in 0..200 {
        let tree = after_crash(
            with(seed, DirSync::Own),
            DiskFaults::default(),
            None,
            |env| async move { rename_between_directories(&env, &[]) },
        );
        let (in_d, in_e) = (tree.contains_key("/d/q"), tree.contains_key("/e/q"));
        assert!(
            in_d != in_e,
            "seed {seed}: `q` in `/d` {in_d}, in `/e` {in_e}"
        );
        if in_e {
            assert!(
                tree.contains_key("/d/p"),
                "seed {seed}: the rename without `p`"
            );
        }
        outcomes.insert((in_e, tree.contains_key("/d/p")));
    }
    assert_eq!(
        outcomes,
        BTreeSet::from([(false, false), (false, true), (true, true)])
    );
}

#[test]
fn a_file_made_removed_and_made_again_comes_back_as_one_of_them_or_none() {
    // In blocking work, 10 ms an operation: open, its id, remove, open, its id. Cut the power
    // at each point of it: the entry of `f` is that of a prefix of what was issued.
    for crash in 0..6_u64 {
        let issued = usize::try_from(crash).unwrap();
        let mut outcomes = BTreeSet::new();
        for seed in 0..60 {
            let ids: Arc<Mutex<Vec<FileId>>> = Arc::default();
            let made = ids.clone();
            let tree = after_crash(
                with(seed, DirSync::Own),
                steady(),
                Some(ms(5 + 10 * crash)),
                move |env| {
                    let made = made.clone();
                    async move {
                        durable_dirs(&env, &["/d"])?;
                        let inside = env.clone();
                        env.blocking(move || {
                            let fs = inside.fs();
                            let path = Path::new("/d/f");
                            for again in [false, true] {
                                let file = fs.open(path, &OpenOptions::create_new())?;
                                made.lock().unwrap().push(file.metadata()?.id.unwrap());
                                if !again {
                                    fs.remove_file(path)?;
                                }
                            }
                            Ok(())
                        })
                        .await
                    }
                },
            );
            let ids = ids.lock().unwrap().clone();
            let found = tree.get("/d/f").map(|seen| seen.meta.id.unwrap());
            let which = found.map(|id| ids.iter().position(|&made| made == id).unwrap());
            // Made by the first operation, removed by the third, made again by the fourth.
            let allowed: &[Option<usize>] = match issued {
                0 => &[None],
                1..=3 => &[None, Some(0)],
                _ => &[None, Some(0), Some(1)],
            };
            assert!(
                allowed.contains(&which),
                "{issued} issued, seed {seed}: {which:?}"
            );
            outcomes.insert(which);
        }
        let expected: BTreeSet<Option<usize>> = match issued {
            0 => [None].into(),
            1..=3 => [None, Some(0)].into(),
            _ => [None, Some(0), Some(1)].into(),
        };
        assert_eq!(outcomes, expected, "{issued} issued");
    }
}

/// `/d` durable, then one blocking work, 10 ms an operation: `/d/f` made, `/d` synced,
/// `/d/g` made.
async fn made_synced_made(env: SimEnv) -> io::Result<()> {
    durable_dirs(&env, &["/d"])?;
    let inside = env.clone();
    env.blocking(move || {
        let fs = inside.fs();
        fs.open(Path::new("/d/f"), &OpenOptions::create_new())
            .map(drop)?;
        fs.sync_dir(Path::new("/d"))?;
        fs.open(Path::new("/d/g"), &OpenOptions::create_new())
            .map(drop)
    })
    .await
}

#[test]
fn a_sync_in_blocking_work_covers_what_came_before_it_and_nothing_after() {
    // The work runs at once, then sleeps its disk time: when the sync returns, at 20 ms, the
    // creation of `g` is already in the journal. It came after the sync, which never covers
    // it.
    for mode in [DirSync::Journal, DirSync::Own] {
        let (mut kept, mut lost) = (0, 0);
        for seed in 0..60 {
            // The sync had returned; `g` was never issued.
            let tree = after_crash(with(seed, mode), steady(), Some(ms(25)), made_synced_made);
            assert!(
                tree.contains_key("/d/f") && !tree.contains_key("/d/g"),
                "{mode:?}, seed {seed}, cut at 25 ms: {tree:?}"
            );
            // The work had ended, and nothing synced `/d` after `g`.
            let tree = after_crash(with(seed, mode), steady(), Some(ms(45)), made_synced_made);
            assert!(
                tree.contains_key("/d/f"),
                "{mode:?}, seed {seed}, cut at 45 ms: {tree:?}"
            );
            if tree.contains_key("/d/g") {
                kept += 1;
            } else {
                lost += 1;
            }
        }
        assert!(
            kept > 0 && lost > 0,
            "{mode:?}: `g` kept {kept} times, lost {lost} times"
        );
    }
}

/// Runs on the host `h`, from the start: a blocking work that reads `/d` and then creates
/// `/d/x`, 10 ms an operation, and, 1 ms in, outside blocking work, `other`. Cuts the power
/// at `crash_at`, before the creation of `/d/x` was issued.
fn creation_never_issued<O>(builder: SimBuilder, other: O, crash_at: Duration) -> Tree
where
    O: Fn(&SimEnv) -> io::Result<()> + Clone + 'static,
{
    after_crash(builder, steady(), Some(crash_at), move |env| {
        let other = other.clone();
        async move {
            durable_dirs(&env, &["/d", "/e"])?;
            let later = env.clone();
            tokio::task::spawn_local(async move {
                tokio::time::sleep(ms(1)).await;
                other(&later)
            });
            let fs = env.fs().clone();
            env.blocking(move || {
                fs.metadata(Path::new("/d"))?;
                fs.open(Path::new("/d/x"), &OpenOptions::create_new())
                    .map(drop)
            })
            .await
        }
    })
}

#[test]
fn a_change_made_after_one_that_was_never_issued_is_lost_only_in_its_directory() {
    // A rename of `/d/x`, made after its creation, which was never issued, is lost with it.
    // A file made in another directory is lost with it too in one journal, but not when
    // each directory keeps its own changes.
    for mode in [DirSync::Journal, DirSync::Own] {
        let mut kept_e = 0;
        for seed in 0..100 {
            let crash_at = ms(13 + seed % 6);
            let tree = creation_never_issued(
                with(seed, mode),
                |env: &SimEnv| env.fs().rename(Path::new("/d/x"), Path::new("/d/y")),
                crash_at,
            );
            assert!(
                !tree.contains_key("/d/x") && !tree.contains_key("/d/y"),
                "{mode:?}, seed {seed}"
            );
            let tree = creation_never_issued(
                with(seed, mode),
                |env: &SimEnv| {
                    let file = env
                        .fs()
                        .open(Path::new("/e/y"), &OpenOptions::create_new())?;
                    drop(file);
                    Ok(())
                },
                crash_at,
            );
            assert!(!tree.contains_key("/d/x"), "{mode:?}, seed {seed}");
            kept_e += usize::from(tree.contains_key("/e/y"));
        }
        match mode {
            DirSync::Journal => assert_eq!(kept_e, 0),
            DirSync::Own => assert!(kept_e > 0, "`/e/y` never survived"),
        }
    }
}

#[test]
fn a_change_of_the_executable_bit_is_a_change_of_the_files_directory() {
    // The bit of `/d/f` set, then a file made in `/e`, then one of them synced: in one
    // journal, the sync of `/e` takes the bit with it.
    for (mode, synced, always) in [
        (DirSync::Own, "/d", true),
        (DirSync::Own, "/e", false),
        (DirSync::Journal, "/e", true),
    ] {
        let mut lost = 0;
        for seed in 0..60 {
            let tree = after_crash(
                with(seed, mode),
                DiskFaults::default(),
                None,
                move |env| async move {
                    durable_dirs(&env, &["/d", "/e"])?;
                    synced_file(&env, "/d/f", b"f")?;
                    env.fs().sync_dir(Path::new("/d"))?;
                    env.fs().set_executable(Path::new("/d/f"), true)?;
                    synced_file(&env, "/e/g", b"g")?;
                    env.fs().sync_dir(Path::new(synced))
                },
            );
            lost += usize::from(tree["/d/f"].meta.executable == Some(false));
        }
        if always {
            assert_eq!(lost, 0, "{mode:?}, {synced} synced");
        } else {
            assert!(
                lost > 0,
                "{mode:?}, {synced} synced: the bit was never lost"
            );
        }
    }
}

/// The ids of the directories in a tree.
fn dir_ids(tree: &Tree) -> BTreeSet<FileId> {
    tree.values()
        .filter(|seen| seen.meta.kind == EntryKind::Dir)
        .map(|seen| seen.meta.id.unwrap())
        .collect()
}

#[test]
fn two_directories_moved_in_and_out_of_each_other_never_vanish_in_a_loop() {
    // `x` into `y`, out of it to `/p3`, then `y` into `x`. A crash that kept the first move
    // and the last and lost the one between would leave each inside the other, apart from
    // the root: a directory moved to another is a change of every directory, so it never
    // does.
    let mut outcomes = BTreeSet::new();
    for seed in 0..300 {
        let ids: Rc<RefCell<BTreeSet<FileId>>> = Rc::default();
        let made = ids.clone();
        let tree = after_crash(
            with(seed, DirSync::Own),
            DiskFaults::default(),
            None,
            move |env| {
                let made = made.clone();
                async move {
                    let fs = env.fs();
                    for dir in ["/p1/y", "/p2/x", "/p3"] {
                        fs.create_dir_all(Path::new(dir))?;
                    }
                    for dir in ["/", "/p1", "/p2"] {
                        fs.sync_dir(Path::new(dir))?;
                    }
                    for dir in ["/p1/y", "/p2/x"] {
                        made.borrow_mut()
                            .insert(fs.metadata(Path::new(dir))?.id.unwrap());
                    }
                    fs.rename(Path::new("/p2/x"), Path::new("/p1/y/x"))?;
                    fs.rename(Path::new("/p1/y/x"), Path::new("/p3/x"))?;
                    fs.rename(Path::new("/p1/y"), Path::new("/p3/x/y"))
                }
            },
        );
        let ids = ids.borrow().clone();
        assert!(ids.is_subset(&dir_ids(&tree)), "seed {seed}: {tree:?}");
        outcomes.insert(tree.keys().cloned().collect::<Vec<String>>());
    }
    // None of the moves, the first, the first two; all three are rarer (each of the five
    // directories must keep them).
    assert!(outcomes.len() >= 3, "{outcomes:#?}");
}

#[test]
fn a_directory_moved_to_another_survives_only_with_every_change_made_before_it() {
    // A file moved between two directories is a change of those two only, so it may survive
    // without a file made earlier elsewhere; a directory moved is a change of every
    // directory, so it never does.
    for kind in [EntryKind::Dir, EntryKind::File] {
        let mut outcomes = BTreeSet::new();
        for seed in 0..100 {
            let tree = after_crash(
                with(seed, DirSync::Own),
                DiskFaults::default(),
                None,
                move |env| async move {
                    durable_dirs(&env, &["/m", "/n", "/x"])?;
                    match kind {
                        EntryKind::Dir => env.fs().create_dir_all(Path::new("/m/s"))?,
                        _ => synced_file(&env, "/m/s", b"s")?,
                    }
                    env.fs().sync_dir(Path::new("/m"))?;
                    synced_file(&env, "/x/f", b"f")?;
                    env.fs().rename(Path::new("/m/s"), Path::new("/n/s"))
                },
            );
            let state = (tree.contains_key("/n/s"), tree.contains_key("/x/f"));
            outcomes.insert(state);
        }
        let alone = outcomes.contains(&(true, false));
        match kind {
            EntryKind::Dir => assert!(!alone, "{outcomes:?}"),
            _ => assert!(alone, "{outcomes:?}"),
        }
        assert!(
            outcomes.contains(&(false, false)) && outcomes.contains(&(true, true)),
            "{kind:?}: {outcomes:?}"
        );
    }
}

#[test]
fn a_sync_of_any_directory_makes_a_directory_moved_before_it_durable() {
    for seed in 0..100 {
        let tree = after_crash(
            with(seed, DirSync::Own),
            DiskFaults::default(),
            None,
            |env| async move {
                durable_dirs(&env, &["/m", "/n", "/x"])?;
                env.fs().create_dir_all(Path::new("/m/s"))?;
                env.fs().sync_dir(Path::new("/m"))?;
                env.fs().rename(Path::new("/m/s"), Path::new("/n/s"))?;
                env.fs().sync_dir(Path::new("/x"))
            },
        );
        assert!(
            tree.contains_key("/n/s") && !tree.contains_key("/m/s"),
            "seed {seed}"
        );
    }
}

// ----- the law, over random operations -----

/// Where the random operations happen: the root, two directories, and the directory `r`
/// that each of them may hold.
const SPOTS: [&str; 5] = ["/", "/p", "/q", "/p/r", "/q/r"];
/// The names they use: the files `f` and `g`, and `r`, a directory's.
const LEAVES: [&str; 3] = ["f", "g", "r"];

/// An operation of a random script, on the spots and leaves above by number.
#[derive(Clone, Copy, Debug)]
enum DirOp {
    /// A new file `leaf` in `spot`.
    File(usize, usize),
    /// A new directory `r` in `spot`.
    Dir(usize),
    /// A rename of `leaf` in `spot` to `leaf` in `spot`.
    Rename(usize, usize, usize, usize),
    /// A removal of the file `leaf` in `spot`.
    RemoveFile(usize, usize),
    /// A removal of the directory `r` in `spot`.
    RemoveDir(usize),
    /// A sync of `spot`.
    Sync(usize),
}

/// A change to directories, as the test sees it, with the ids that [`Metadata::id`] gives.
#[derive(Clone, Debug)]
enum Change {
    Link {
        dir: FileId,
        name: String,
        node: FileId,
    },
    Unlink {
        dir: FileId,
        name: String,
        node: FileId,
    },
    Rename {
        from: FileId,
        from_name: String,
        to: FileId,
        to_name: String,
        node: FileId,
        moves_dir: bool,
    },
}

impl Change {
    /// The directories whose entries it changes.
    fn dirs(&self) -> Vec<FileId> {
        match self {
            Self::Link { dir, .. } | Self::Unlink { dir, .. } => vec![*dir],
            Self::Rename { from, to, .. } if from == to => vec![*from],
            Self::Rename { from, to, .. } => vec![*from, *to],
        }
    }

    /// Whether it is a change of every directory: a directory moved to another.
    fn of_every_dir(&self) -> bool {
        matches!(
            self,
            Self::Rename {
                moves_dir: true,
                ..
            }
        )
    }

    fn touches(&self, dir: FileId) -> bool {
        self.of_every_dir() || self.dirs().contains(&dir)
    }

    /// Applies it to `entries`, those of the directory `dir`, as far as it changes them.
    fn apply(&self, dir: FileId, entries: &mut BTreeMap<String, FileId>) {
        match self {
            Self::Link { dir: d, name, node } if *d == dir => {
                entries.insert(name.clone(), *node);
            }
            Self::Unlink { dir: d, name, node } if *d == dir => {
                if entries.get(name) == Some(node) {
                    entries.remove(name);
                }
            }
            Self::Rename {
                from,
                from_name,
                to,
                to_name,
                node,
                ..
            } => {
                if *from == dir && entries.get(from_name) == Some(node) {
                    entries.remove(from_name);
                }
                if *to == dir {
                    entries.insert(to_name.clone(), *node);
                }
            }
            _ => {}
        }
    }
}

/// What an operation of a script did.
#[derive(Clone, Debug)]
enum Done {
    Change(Change),
    /// A sync of the directory that returned.
    Sync(FileId),
}

/// Runs `op`, and says what it did, if anything. Its error, if any, is ignored.
fn run_dir_op(env: &SimEnv, op: DirOp) -> Option<Done> {
    let fs = env.fs();
    let meta = |path: &str| fs.metadata(Path::new(path)).ok();
    let dir = |spot: usize| {
        meta(SPOTS[spot])
            .filter(|found| found.kind == EntryKind::Dir)
            .and_then(|found| found.id)
    };
    let at = |spot: usize, leaf: usize| join(SPOTS[spot], LEAVES[leaf]);
    let done = match op {
        DirOp::File(spot, leaf) => {
            let dir = dir(spot)?;
            let path = at(spot, leaf);
            fs.open(Path::new(&path), &OpenOptions::create_new()).ok()?;
            Change::Link {
                dir,
                name: LEAVES[leaf].to_owned(),
                node: meta(&path)?.id?,
            }
        }
        DirOp::Dir(spot) => {
            let dir = dir(spot)?;
            let path = at(spot, 2);
            if meta(&path).is_some() {
                return None;
            }
            fs.create_dir_all(Path::new(&path)).ok()?;
            Change::Link {
                dir,
                name: LEAVES[2].to_owned(),
                node: meta(&path)?.id?,
            }
        }
        DirOp::Rename(from_spot, from_leaf, to_spot, to_leaf) => {
            let (from, to) = (dir(from_spot)?, dir(to_spot)?);
            let source = meta(&at(from_spot, from_leaf))?;
            let (from_path, to_path) = (at(from_spot, from_leaf), at(to_spot, to_leaf));
            fs.rename(Path::new(&from_path), Path::new(&to_path)).ok()?;
            if from == to && from_leaf == to_leaf {
                return None;
            }
            Change::Rename {
                from,
                from_name: LEAVES[from_leaf].to_owned(),
                to,
                to_name: LEAVES[to_leaf].to_owned(),
                node: source.id?,
                moves_dir: source.kind == EntryKind::Dir && from != to,
            }
        }
        DirOp::RemoveFile(spot, leaf) => {
            let dir = dir(spot)?;
            let path = at(spot, leaf);
            let node = meta(&path)?.id?;
            fs.remove_file(Path::new(&path)).ok()?;
            Change::Unlink {
                dir,
                name: LEAVES[leaf].to_owned(),
                node,
            }
        }
        DirOp::RemoveDir(spot) => {
            let dir = dir(spot)?;
            let path = at(spot, 2);
            let node = meta(&path)?.id?;
            fs.remove_dir(Path::new(&path)).ok()?;
            Change::Unlink {
                dir,
                name: LEAVES[2].to_owned(),
                node,
            }
        }
        DirOp::Sync(spot) => {
            let dir = dir(spot)?;
            fs.sync_dir(Path::new(SPOTS[spot])).ok()?;
            return Some(Done::Sync(dir));
        }
    };
    Some(Done::Change(done))
}

/// One to six operations, often on files, now and then on directories, and some syncs.
fn random_dir_ops(rng: &mut SimRng) -> Vec<DirOp> {
    let count = 1 + rng.below(6);
    (0..count)
        .map(|_| {
            let spot = rng.index(SPOTS.len());
            match rng.below(13) {
                0..=1 => DirOp::File(spot, rng.index(2)),
                2..=3 => DirOp::Dir(spot),
                4..=8 => DirOp::Rename(spot, rng.index(3), rng.index(SPOTS.len()), rng.index(3)),
                9 => DirOp::RemoveFile(spot, rng.index(2)),
                10 => DirOp::RemoveDir(spot),
                _ => DirOp::Sync(spot),
            }
        })
        .collect()
}

/// The entries of each directory, by id.
type Entries = BTreeMap<FileId, BTreeMap<String, FileId>>;

/// The entries of each directory that a walk found, `root` being the root's id.
fn entries_of(tree: &Tree, root: FileId) -> Entries {
    let mut dirs = BTreeMap::from([("/".to_owned(), root)]);
    let mut entries = Entries::from([(root, BTreeMap::new())]);
    for (path, seen) in tree {
        if seen.meta.kind == EntryKind::Dir {
            dirs.insert(path.clone(), seen.meta.id.unwrap());
            entries.insert(seen.meta.id.unwrap(), BTreeMap::new());
        }
    }
    for (path, seen) in tree {
        let (parent, name) = path.rsplit_once('/').unwrap();
        let parent = if parent.is_empty() { "/" } else { parent };
        entries
            .get_mut(&dirs[parent])
            .unwrap()
            .insert(name.to_owned(), seen.meta.id.unwrap());
    }
    entries
}

/// Every change that a sync among `done` made durable, by its index among the changes: the
/// changes that touch its directory and came before it, and every earlier change of each
/// directory one of them touches, and so on.
fn required(changes: &[&Change], done: &[Done]) -> BTreeSet<usize> {
    let mut needed = BTreeSet::new();
    let mut before = 0;
    for done in done {
        match done {
            Done::Change(_) => before += 1,
            Done::Sync(dir) => {
                let mut todo: Vec<usize> =
                    (0..before).filter(|&i| changes[i].touches(*dir)).collect();
                while let Some(i) = todo.pop() {
                    if !needed.insert(i) {
                        continue;
                    }
                    let shares = |j: usize| {
                        changes[i].of_every_dir()
                            || changes[i].dirs().iter().any(|&d| changes[j].touches(d))
                    };
                    todo.extend((0..i).filter(|&j| !needed.contains(&j) && shares(j)));
                }
            }
        }
    }
    needed
}

/// Checks that `found` is a state that a crash may leave in [`DirSync::Own`], from the
/// durable entries `initial`, after `done`, in order.
fn check_own(initial: &Entries, done: &[Done], found: &Entries) -> Result<(), String> {
    let changes: Vec<&Change> = done
        .iter()
        .filter_map(|done| match done {
            Done::Change(change) => Some(change),
            Done::Sync(_) => None,
        })
        .collect();
    let needed = required(&changes, done);
    // Each directory's changes, in order; a change of every directory is in every list.
    let mut dirs: BTreeSet<FileId> = initial.keys().chain(found.keys()).copied().collect();
    dirs.extend(changes.iter().flat_map(|change| change.dirs()));
    let lists: BTreeMap<FileId, Vec<usize>> = dirs
        .iter()
        .map(|&dir| {
            let list = (0..changes.len())
                .filter(|&i| changes[i].touches(dir))
                .collect();
            (dir, list)
        })
        .collect();
    // The prefixes of each directory found that give its entries and keep what a sync made
    // durable.
    let mut choices: Vec<(FileId, Vec<usize>)> = Vec::new();
    for (&dir, entries) in found {
        let list = &lists[&dir];
        let mut state = initial.get(&dir).cloned().unwrap_or_default();
        let mut fits = Vec::new();
        for count in 0..=list.len() {
            if count > 0 {
                changes[list[count - 1]].apply(dir, &mut state);
            }
            let keeps = list[count..].iter().all(|i| !needed.contains(i));
            if state == *entries && keeps {
                fits.push(count);
            }
        }
        if fits.is_empty() {
            return Err(format!(
                "directory {dir:?} holds {entries:?}: no prefix of its changes {:?} gives it \
                 and keeps {:?}",
                list.iter().map(|&i| changes[i]).collect::<Vec<_>>(),
                needed
            ));
        }
        choices.push((dir, fits));
    }
    // A change of several directories found survives in all of them or in none.
    let place = |dir: FileId, i: usize| lists[&dir].iter().position(|&j| j == i);
    let agree = |chosen: &[(FileId, usize)]| {
        (0..changes.len()).all(|i| {
            let mut kept = chosen
                .iter()
                .filter_map(|&(dir, count)| place(dir, i).map(|at| at < count));
            match kept.next() {
                Some(first) => kept.all(|other| other == first),
                None => true,
            }
        })
    };
    let mut chosen = Vec::new();
    if search(&choices, &mut chosen, &agree) {
        Ok(())
    } else {
        Err(format!(
            "no choice of prefixes {choices:?} keeps each change of several directories in \
             all of them or in none: {changes:?}"
        ))
    }
}

/// Whether one count of each directory's `choices` makes `agree` hold, trying them in
/// order, checking each partial choice.
fn search(
    choices: &[(FileId, Vec<usize>)],
    chosen: &mut Vec<(FileId, usize)>,
    agree: &impl Fn(&[(FileId, usize)]) -> bool,
) -> bool {
    let Some((dir, counts)) = choices.get(chosen.len()) else {
        return true;
    };
    for &count in counts {
        chosen.push((*dir, count));
        if agree(chosen) && search(choices, chosen, agree) {
            return true;
        }
        chosen.pop();
    }
    false
}

/// Makes something to rename from the start, durable: `/p/f`, `/p/r` and `/q/g`. Returns
/// the root's id and the entries of each directory.
fn durable_start(env: &SimEnv) -> io::Result<(FileId, Entries)> {
    let fs = env.fs();
    fs.create_dir_all(Path::new("/p/r"))?;
    fs.create_dir_all(Path::new("/q"))?;
    for file in ["/p/f", "/q/g"] {
        fs.open(Path::new(file), &OpenOptions::create_new())?;
    }
    for dir in ["/", "/p", "/q"] {
        fs.sync_dir(Path::new(dir))?;
    }
    let id = |path: &str| fs.metadata(Path::new(path)).map(|m| m.id.unwrap());
    let entry = |name: &str, path: &str| -> io::Result<(String, FileId)> {
        Ok((name.to_owned(), id(path)?))
    };
    let root = id("/")?;
    let entries = Entries::from([
        (root, BTreeMap::from([entry("p", "/p")?, entry("q", "/q")?])),
        (
            id("/p")?,
            BTreeMap::from([entry("f", "/p/f")?, entry("r", "/p/r")?]),
        ),
        (id("/q")?, BTreeMap::from([entry("g", "/q/g")?])),
        (id("/p/r")?, BTreeMap::new()),
    ]);
    Ok((root, entries))
}

/// What a crash left after random works.
struct Crashed {
    /// The durable entries of each directory before the works.
    initial: Entries,
    /// What the operations did, by their number among all the works'.
    log: Vec<(usize, Done)>,
    /// How many operations had surely been issued, and how many had begun.
    issued: usize,
    begun: usize,
    /// The entries of each directory found after the crash.
    found: Entries,
}

/// Random works on a host of a simulation of `seed` whose directories sync on their own,
/// most of them in blocking work, and a crash at a moment of the seed.
fn crash_random_works(seed: u64) -> Crashed {
    let mut sim = with(seed, DirSync::Own).build();
    let mut rng = sim.rng("script");
    let works: Vec<(bool, Vec<DirOp>)> = (0..=rng.below(5))
        .map(|_| (rng.below(5) > 0, random_dir_ops(&mut rng)))
        .collect();
    let crash_at = ms(1 + rng.below(60));
    let log: Arc<Mutex<Vec<(usize, Done)>>> = Arc::default();
    let start: Rc<RefCell<Option<(FileId, Entries)>>> = Rc::default();
    let after: Rc<RefCell<Option<Tree>>> = Rc::default();
    let (begun, issued, boots) = (
        Rc::new(Cell::new(0)),
        Rc::new(Cell::new(0)),
        Rc::new(Cell::new(0)),
    );
    let (out, durable, walked) = (log.clone(), start.clone(), after.clone());
    let (started, done, count) = (begun.clone(), issued.clone(), boots.clone());
    sim.host("h", move |env| {
        count.set(count.get() + 1);
        let first = count.get() == 1;
        let (out, durable, walked, works) =
            (out.clone(), durable.clone(), walked.clone(), works.clone());
        let (started, done) = (started.clone(), done.clone());
        async move {
            if !first {
                walked.replace(Some(walk(&env)?));
                return std::future::pending().await;
            }
            durable.replace(Some(durable_start(&env)?));
            for (blocking, ops) in works {
                let first_op = started.get();
                started.set(first_op + ops.len());
                let (inside, out) = (env.clone(), out.clone());
                let run = move || {
                    for (i, op) in ops.into_iter().enumerate() {
                        if let Some(did) = run_dir_op(&inside, op) {
                            out.lock().unwrap().push((first_op + i, did));
                        }
                    }
                };
                // Outside blocking work, operations take no time: no crash cuts them.
                if blocking {
                    env.blocking(run).await;
                } else {
                    run();
                }
                done.set(started.get());
            }
            std::future::pending().await
        }
    })
    .unwrap();
    let faults = DiskFaults {
        min_latency: Duration::from_micros(500),
        max_latency: ms(3),
        min_sync_latency: ms(1),
        max_sync_latency: ms(8),
        ..DiskFaults::default()
    };
    sim.set_disk_faults("h", faults).unwrap();
    sim.run_for(crash_at).unwrap();
    sim.crash("h").unwrap();
    sim.restart("h").unwrap();
    while after.borrow().is_none() {
        sim.step().unwrap();
    }
    let (root, initial) = start.take().unwrap();
    let log = log.lock().unwrap().clone();
    Crashed {
        initial,
        log,
        issued: issued.get(),
        begun: begun.get(),
        found: entries_of(&after.take().unwrap(), root),
    }
}

#[test]
fn after_a_crash_each_directory_holds_a_prefix_of_its_changes_that_keeps_what_was_synced() {
    let seeds = 300;
    let (mut inside, mut lost_synced, mut between, mut moved) = (0, 0, 0, 0);
    for seed in 0..seeds {
        let Crashed {
            initial,
            log,
            issued,
            begun,
            found,
        } = crash_random_works(seed);
        inside += usize::from(issued < begun);
        // The crash cut the work in flight somewhere: some cut must explain the state.
        let errors: Vec<String> = (issued..=begun)
            .filter_map(|cut| {
                let done: Vec<Done> = log
                    .iter()
                    .filter(|(at, _)| *at < cut)
                    .map(|(_, done)| done.clone())
                    .collect();
                check_own(&initial, &done, &found).err()
            })
            .collect();
        assert!(
            errors.len() <= begun - issued,
            "seed {seed}: cut between {issued} and {begun} of {log:#?}, found {found:#?}: \
             {errors:#?}"
        );
        // A directory synced and never removed, which the crash lost with its entry.
        let removed = |node: FileId| {
            log.iter().any(|(_, done)| {
                matches!(done, Done::Change(Change::Unlink { node: gone, .. }) if *gone == node)
            })
        };
        lost_synced += usize::from(log.iter().any(|(at, done)| {
            *at < issued
                && matches!(done, Done::Sync(dir) if !found.contains_key(dir) && !removed(*dir))
        }));
        let renamed = |moves_dir: bool| {
            log.iter().any(|(_, done)| {
                matches!(done, Done::Change(Change::Rename { from, to, moves_dir: d, .. })
                    if from != to && *d == moves_dir)
            })
        };
        between += usize::from(renamed(false));
        moved += usize::from(renamed(true));
    }
    let runs = usize::try_from(seeds).unwrap();
    println!(
        "{runs} crashes: {inside} inside blocking work, {lost_synced} lost a synced directory, \
         {between} after a file moved between directories, {moved} after a directory moved"
    );
    assert!(
        inside > runs / 4,
        "only {inside} of {runs} crashes fell inside blocking work"
    );
    assert!(
        lost_synced > 0,
        "no crash lost a directory that a sync had returned for"
    );
    assert!(between > runs / 10 && moved > runs / 20, "too few moves");
}
