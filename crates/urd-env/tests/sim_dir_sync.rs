//! Specification of how the simulated disk makes changes to directories durable, and what a
//! crash keeps of the others.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, UNIX_EPOCH};

use urd_env::sim::{DiskFaults, SimBuilder, SimEnv};
use urd_env::{EntryKind, Env, File, Fs, Metadata, OpenOptions};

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
