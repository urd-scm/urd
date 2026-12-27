//! What passthrough costs and saves, where Urd's privileged helper runs and the run asks
//! (`URD_PASSTHROUGH_SPEED=1`, as the helper's CI job does): a cold read of a large file
//! beside the same read of a file of the disk, reads of small files, and the first open of
//! a large file, each with passthrough and without (a `fusermount3` mount). It prints what
//! it measured; it fails only on a wrong byte.

use std::fs;
use std::io::Read as _;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use urd_node::mount::{HelperUse, ServeOptions};
use urd_vfs::MemSource;

use crate::support::{BaseItem, Place, Scratch, build, can_mount, has_helper, kept, runtime};

const LARGE: usize = 256 << 20;
const SMALL: usize = 4 << 10;
const SMALL_FILES: usize = 1000;
const OPENED: usize = 200;

fn pattern(len: usize, seed: u32) -> Vec<u8> {
    (0..len)
        .map(|i| {
            u8::try_from((i as u32).wrapping_mul(2_654_435_761).wrapping_add(seed) >> 24).unwrap()
        })
        .collect()
}

/// Drops what the page cache holds of `path`.
fn drop_cached(path: &Path) {
    let file = fs::File::open(path).unwrap();
    rustix::fs::fadvise(file.as_fd(), 0, None, rustix::fs::Advice::DontNeed).unwrap();
}

/// Every regular file under `dir`.
fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            files_under(&entry.path(), out);
        } else if kind.is_file() {
            out.push(entry.path());
        }
    }
}

/// Reads `path` whole, in 1 MiB reads: the time it took.
fn read_whole(path: &Path, len: usize) -> Duration {
    let started = Instant::now();
    let mut file = fs::File::open(path).unwrap();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0;
    loop {
        let n = file.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        total += n;
    }
    let took = started.elapsed();
    assert_eq!(total, len);
    took
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

struct Measured {
    cold: Duration,
    small: Duration,
    /// An open of a file read before.
    open: Duration,
    /// What a registration with the helper took, on average: what the first open of an
    /// inode passed through costs more.
    register: Option<Duration>,
}

fn measure(scratch: &Scratch, name: &str, helper: HelperUse) -> Measured {
    let mut items = vec![(
        "large".to_owned(),
        BaseItem::File {
            exec: false,
            data: pattern(LARGE, 1),
        },
    )];
    for i in 0..SMALL_FILES {
        items.push((
            format!("small/{i}"),
            BaseItem::File {
                exec: false,
                data: pattern(SMALL, 2),
            },
        ));
    }
    for i in 0..OPENED {
        items.push((
            format!("opened/{i}"),
            BaseItem::File {
                exec: false,
                data: pattern(128 << 10, 3),
            },
        ));
    }
    let kept = kept(&items);
    let source = MemSource::new();
    let base = build(&source, &kept);
    let state = scratch.path(&format!("{name}-state"));
    let place = Place::new(&state, source, base);
    let top = scratch.path(&format!("{name}-top"));
    let rt = runtime();
    let served = rt.block_on(place.serve(
        &top,
        ServeOptions {
            helper,
            ..ServeOptions::default()
        },
    ));
    // Fetched into the cache once, then read cold, best of three.
    assert_eq!(fs::read(top.join("large")).unwrap(), pattern(LARGE, 1));
    let mut cached = Vec::new();
    files_under(&state, &mut cached);
    let mut cold = Duration::MAX;
    for _ in 0..3 {
        for file in &cached {
            drop_cached(file);
        }
        drop_cached(&top.join("large"));
        cold = cold.min(read_whole(&top.join("large"), LARGE));
    }
    // Small files: fetched once, then read warm, best of three.
    let small: Vec<PathBuf> = (0..SMALL_FILES)
        .map(|i| top.join(format!("small/{i}")))
        .collect();
    for path in &small {
        fs::read(path).unwrap();
    }
    let mut small_time = Duration::MAX;
    for _ in 0..3 {
        let started = Instant::now();
        for path in &small {
            assert_eq!(fs::read(path).unwrap().len(), SMALL);
        }
        small_time = small_time.min(started.elapsed());
    }
    // First opens: each file fetched and looked up first, then opened once.
    let opened: Vec<PathBuf> = (0..OPENED)
        .map(|i| top.join(format!("opened/{i}")))
        .collect();
    for path in &opened {
        fs::read(path).unwrap();
    }
    let started = Instant::now();
    let handles: Vec<fs::File> = opened.iter().map(|p| fs::File::open(p).unwrap()).collect();
    let open = started.elapsed() / u32::try_from(OPENED).unwrap();
    drop(handles);
    let register = served.passthrough_stats().and_then(|stats| {
        let count = stats.registered.load(std::sync::atomic::Ordering::Relaxed);
        let nanos = stats
            .register_nanos
            .load(std::sync::atomic::Ordering::Relaxed);
        (count > 0).then(|| Duration::from_nanos(nanos / count))
    });
    eprintln!(
        "{name}: mounted by {}, passthrough {}, stats {:?}",
        served.mounted_by().name(),
        served.passthrough(),
        served.passthrough_stats()
    );
    rt.block_on(served.unmount()).unwrap();
    Measured {
        cold,
        small: small_time,
        open,
        register,
    }
}

#[test]
fn passthrough_reads_at_the_disk_s_speed() {
    if std::env::var_os("URD_PASSTHROUGH_SPEED").is_none_or(|v| v != "1") {
        eprintln!("skipped: set URD_PASSTHROUGH_SPEED=1 to measure passthrough");
        return;
    }
    if !can_mount() || !has_helper() {
        return;
    }
    let _one = crate::support::one_at_a_time();
    let scratch = Scratch::new("speed");
    // The disk: the same read of a file beside the caches.
    let plain = scratch.path("plain");
    fs::write(&plain, pattern(LARGE, 1)).unwrap();
    fs::File::open(&plain).unwrap().sync_all().unwrap();
    let mut disk = Duration::MAX;
    for _ in 0..3 {
        drop_cached(&plain);
        disk = disk.min(read_whole(&plain, LARGE));
    }
    let through = measure(&scratch, "passthrough", HelperUse::Auto);
    let daemon = measure(&scratch, "fusermount3", HelperUse::Off);
    eprintln!(
        "cold read of 256 MiB: disk {:.0} ms, passthrough {:.0} ms ({:.2}x the disk), daemon {:.0} ms ({:.2}x)",
        ms(disk),
        ms(through.cold),
        through.cold.as_secs_f64() / disk.as_secs_f64(),
        ms(daemon.cold),
        daemon.cold.as_secs_f64() / disk.as_secs_f64()
    );
    eprintln!(
        "{SMALL_FILES} small files read warm: passthrough mount {:.1} ms, daemon {:.1} ms ({:+.1}%)",
        ms(through.small),
        ms(daemon.small),
        (through.small.as_secs_f64() / daemon.small.as_secs_f64() - 1.0) * 100.0
    );
    eprintln!(
        "first open of an inode passed through: +{:.1} us (the registration with the helper)",
        through.register.map_or(f64::NAN, |d| d.as_secs_f64() * 1e6)
    );
    eprintln!(
        "a later open of a 128 KiB file: passthrough {:.1} us, daemon {:.1} us ({:+.1} us)",
        through.open.as_secs_f64() * 1e6,
        daemon.open.as_secs_f64() * 1e6,
        (through.open.as_secs_f64() - daemon.open.as_secs_f64()) * 1e6
    );
}
