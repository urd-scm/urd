//! What passthrough costs and saves, where Urd's privileged helper runs and the run asks
//! (`URD_PASSTHROUGH_SPEED=1`, as the helper's CI job does): a cold read of a large file
//! beside the same read of a file of the disk, reads of small files, the first open of an
//! inode and a later one, on three mounts side by side: the helper's with passthrough, the
//! helper's without, and `fusermount3`'s. Each is mounted a second time over the caches the
//! first mount filled, so that its first opens are first opens of inodes whose content is
//! at hand; rounds go from one mount to the next, so that none is measured first each time.
//! Last, the first read of files of a few sizes, fresh inodes whose content the cache holds
//! warm (in the page cache) or cold: where passthrough starts to pay for its registration.
//! It prints what it measured; it fails only on a wrong byte.

use std::fs;
use std::io::Read as _;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use urd_env::RealEnv;
use urd_meta::MemMeta;
use urd_node::mount::{HelperUse, ServeOptions, Served};
use urd_vfs::{MemSource, StoreOverlay};

use crate::support::{BaseItem, Place, Scratch, build, can_mount, has_helper, kept, runtime};

const LARGE: usize = 256 << 20;
const SMALL: usize = 4 << 10;
const SMALL_FILES: usize = 1000;
const OPENED: usize = 200;
const ROUNDS: usize = 5;
/// First opens go from one mount to the next by batches of this many files.
const BATCH: usize = 40;
/// The sizes of the files read once, in KiB.
const SIZES: [usize; 5] = [64, 128, 256, 1024, 4096];
/// Files of each size: half read warm, half cold.
const SIZED: usize = 16;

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

/// Opens each of `paths`: the time an open took, on average. The files are closed after.
fn open_each(paths: &[PathBuf]) -> Duration {
    let started = Instant::now();
    let handles: Vec<fs::File> = paths.iter().map(|p| fs::File::open(p).unwrap()).collect();
    let took = started.elapsed() / u32::try_from(paths.len()).unwrap();
    drop(handles);
    took
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn us(d: Duration) -> f64 {
    d.as_secs_f64() * 1e6
}

/// One of the mounts compared, and what was measured of it.
struct Subject {
    name: &'static str,
    state: PathBuf,
    top: PathBuf,
    served: Option<Served<RealEnv, MemSource, StoreOverlay<RealEnv, MemMeta>>>,
    cold: Duration,
    small: Duration,
    /// The median of the first opens, and their mean.
    first_open: Duration,
    first_open_mean: Duration,
    later_open: Duration,
    /// The first read of a file, warm and cold, for each of [`SIZES`].
    warm: Vec<Duration>,
    cold_sized: Vec<Duration>,
}

impl Subject {
    fn large(&self) -> PathBuf {
        self.top.join("large")
    }

    fn small(&self) -> Vec<PathBuf> {
        (0..SMALL_FILES)
            .map(|i| self.top.join(format!("small/{i}")))
            .collect()
    }

    fn opened(&self) -> Vec<PathBuf> {
        (0..OPENED)
            .map(|i| self.top.join(format!("opened/{i}")))
            .collect()
    }

    fn sized(&self, kib: usize, range: std::ops::Range<usize>) -> Vec<PathBuf> {
        range
            .map(|i| self.top.join(format!("sized/{kib}/{i}")))
            .collect()
    }

    /// Drops what the page cache holds of the cache's files.
    fn drop_caches(&self) {
        let mut cached = Vec::new();
        files_under(&self.state, &mut cached);
        for file in &cached {
            drop_cached(file);
        }
    }

    /// The time a registration with the helper took, on average.
    fn register(&self) -> Option<Duration> {
        let stats = self.served.as_ref()?.passthrough_stats()?;
        let count = stats.registered.load(Ordering::Relaxed);
        let nanos = stats.register_nanos.load(Ordering::Relaxed);
        (count > 0).then(|| Duration::from_nanos(nanos / count))
    }
}

fn items() -> Vec<(String, BaseItem)> {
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
    for kib in SIZES {
        for i in 0..SIZED {
            items.push((
                format!("sized/{kib}/{i}"),
                BaseItem::File {
                    exec: false,
                    data: pattern(kib << 10, 4 + u32::try_from(i).unwrap()),
                },
            ));
        }
    }
    items
}

/// Reads each of `paths` whole, once: the time a file took, on average.
fn read_each(paths: &[PathBuf], kib: usize) -> Duration {
    let started = Instant::now();
    for path in paths {
        assert_eq!(fs::read(path).unwrap().len(), kib << 10);
    }
    started.elapsed() / u32::try_from(paths.len()).unwrap()
}

#[test]
#[allow(clippy::too_many_lines, reason = "one measurement, step by step")]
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
    let rt = runtime();
    // The disk: the same read of a file beside the caches.
    let plain = scratch.path("plain");
    fs::write(&plain, pattern(LARGE, 1)).unwrap();
    fs::File::open(&plain).unwrap().sync_all().unwrap();

    let configs: [(&'static str, HelperUse, Option<u64>); 3] = [
        ("passthrough", HelperUse::Auto, None),
        (
            "helper without passthrough",
            HelperUse::Auto,
            Some(u64::MAX),
        ),
        ("fusermount3", HelperUse::Off, None),
    ];
    let items = items();
    let kept = kept(&items);
    let mut subjects = Vec::new();
    for (name, helper, passthrough_min) in configs {
        let source = MemSource::new();
        let base = build(&source, &kept);
        let state = scratch.path(&format!("{name}-state"));
        let top = scratch.path(&format!("{name}-top"));
        let place = Place::new(&state, source, base);
        let options = || ServeOptions {
            helper: helper.clone(),
            passthrough_min,
            ..ServeOptions::default()
        };
        let mut subject = Subject {
            name,
            state,
            top,
            served: None,
            cold: Duration::MAX,
            small: Duration::MAX,
            first_open: Duration::MAX,
            first_open_mean: Duration::MAX,
            later_open: Duration::MAX,
            warm: Vec::new(),
            cold_sized: Vec::new(),
        };
        // Everything fetched into the cache by a first mount...
        let filling = rt.block_on(place.serve(&subject.top, options()));
        assert_eq!(fs::read(subject.large()).unwrap(), pattern(LARGE, 1));
        let sized: Vec<PathBuf> = SIZES
            .iter()
            .flat_map(|kib| subject.sized(*kib, 0..SIZED))
            .collect();
        for path in subject
            .small()
            .iter()
            .chain(&subject.opened())
            .chain(&sized)
        {
            fs::read(path).unwrap();
        }
        rt.block_on(filling.unmount()).unwrap();
        // ... and served by a second, whose inodes are new.
        subject.served = Some(rt.block_on(place.serve(&subject.top, options())));
        subjects.push(subject);
    }

    // First opens of inodes looked up before, whose content is in the cache, each timed, by
    // batches that go from one mount to the next; the files stay open until all are.
    for subject in &subjects {
        for path in &subject.opened() {
            fs::metadata(path).unwrap();
        }
    }
    let mut firsts: Vec<Vec<Duration>> = vec![Vec::new(); subjects.len()];
    let mut held: Vec<Vec<fs::File>> = (0..subjects.len()).map(|_| Vec::new()).collect();
    for (b, start) in (0..OPENED).step_by(BATCH).enumerate() {
        for s in 0..subjects.len() {
            let i = (s + b) % subjects.len();
            for path in &subjects[i].opened()[start..start + BATCH] {
                let started = Instant::now();
                held[i].push(fs::File::open(path).unwrap());
                firsts[i].push(started.elapsed());
            }
        }
    }
    drop(held);
    for (subject, mut times) in subjects.iter_mut().zip(firsts) {
        times.sort();
        subject.first_open = times[times.len() / 2];
        subject.first_open_mean =
            times.iter().sum::<Duration>() / u32::try_from(times.len()).unwrap();
    }
    for _ in 0..ROUNDS {
        for subject in &mut subjects {
            subject.later_open = subject.later_open.min(open_each(&subject.opened()));
        }
    }
    // Small files, read warm.
    for subject in &subjects {
        for path in &subject.small() {
            fs::read(path).unwrap();
        }
    }
    for _ in 0..ROUNDS {
        for subject in &mut subjects {
            let small = subject.small();
            let started = Instant::now();
            for path in &small {
                assert_eq!(fs::read(path).unwrap().len(), SMALL);
            }
            subject.small = subject.small.min(started.elapsed());
        }
    }
    // First reads of files of each size, fresh inodes: warm (the cache's files are still in
    // the page cache since the first mount read them), then cold. The mount read first
    // changes from one size to the next.
    for subject in &mut subjects {
        subject.warm = vec![Duration::ZERO; SIZES.len()];
        subject.cold_sized = vec![Duration::ZERO; SIZES.len()];
    }
    for (k, kib) in SIZES.into_iter().enumerate() {
        for s in 0..subjects.len() {
            let subject = &mut subjects[(s + k) % 3];
            let warm = subject.sized(kib, SIZED / 2..SIZED);
            // In the page cache: the cache's files, not the mount's new inodes.
            subject.warm[k] = read_each(&warm, kib);
        }
    }
    for (k, kib) in SIZES.into_iter().enumerate() {
        for subject in &subjects {
            subject.drop_caches();
        }
        for s in 0..subjects.len() {
            let subject = &mut subjects[(s + k) % 3];
            // New inodes: nothing of them in the page cache, and no open yet, which would
            // register them.
            let cold = subject.sized(kib, 0..SIZED / 2);
            subject.cold_sized[k] = read_each(&cold, kib);
        }
    }

    // The large file, read cold; beside it, the same read of a file written on the disk, and
    // of the cache's file that passthrough reads (the same bytes, laid out as the cache
    // wrote them).
    let mut cached = Vec::new();
    files_under(&subjects[0].state, &mut cached);
    let backing = cached
        .into_iter()
        .max_by_key(|path| fs::metadata(path).unwrap().len())
        .unwrap();
    let mut disk = Duration::MAX;
    let mut cache_file = Duration::MAX;
    for _ in 0..3 {
        drop_cached(&plain);
        disk = disk.min(read_whole(&plain, LARGE));
        drop_cached(&backing);
        cache_file = cache_file.min(read_whole(&backing, LARGE));
        for subject in &mut subjects {
            let mut cached = Vec::new();
            files_under(&subject.state, &mut cached);
            for file in &cached {
                drop_cached(file);
            }
            drop_cached(&subject.large());
            subject.cold = subject.cold.min(read_whole(&subject.large(), LARGE));
        }
    }
    assert_eq!(fs::read(subjects[0].large()).unwrap(), pattern(LARGE, 1));

    for subject in &subjects {
        let served = subject.served.as_ref().unwrap();
        eprintln!(
            "{}: mounted by {}, passthrough {}, stats {:?}",
            subject.name,
            served.mounted_by().name(),
            served.passthrough(),
            served.passthrough_stats()
        );
    }
    let [through, helper, daemon] = &subjects[..] else {
        unreachable!()
    };
    let ratio = |a: Duration, b: Duration| a.as_secs_f64() / b.as_secs_f64();
    eprintln!(
        "cold read of 256 MiB: a file of the disk {:.0} ms, the cache's file read directly \
         {:.0} ms; passthrough {:.0} ms ({:.2}x the cache's file, {:.2}x the file of the disk), \
         helper without passthrough {:.0} ms ({:.2}x, {:.2}x), fusermount3 {:.0} ms ({:.2}x, \
         {:.2}x)",
        ms(disk),
        ms(cache_file),
        ms(through.cold),
        ratio(through.cold, cache_file),
        ratio(through.cold, disk),
        ms(helper.cold),
        ratio(helper.cold, cache_file),
        ratio(helper.cold, disk),
        ms(daemon.cold),
        ratio(daemon.cold, cache_file),
        ratio(daemon.cold, disk),
    );
    eprintln!(
        "{SMALL_FILES} small files read warm: passthrough {:.1} ms ({:+.1}%), helper without \
         passthrough {:.1} ms ({:+.1}%), fusermount3 {:.1} ms",
        ms(through.small),
        (ratio(through.small, daemon.small) - 1.0) * 100.0,
        ms(helper.small),
        (ratio(helper.small, daemon.small) - 1.0) * 100.0,
        ms(daemon.small),
    );
    eprintln!(
        "first open of an inode of 128 KiB, median (mean): passthrough {:.1} us ({:.1} us), \
         {:+.1} us ({:+.1} us), the registration with the helper {:.1} us on average; helper \
         without passthrough {:.1} us ({:.1} us), fusermount3 {:.1} us ({:.1} us)",
        us(through.first_open),
        us(through.first_open_mean),
        us(through.first_open) - us(daemon.first_open),
        us(through.first_open_mean) - us(daemon.first_open_mean),
        through.register().map_or(f64::NAN, us),
        us(helper.first_open),
        us(helper.first_open_mean),
        us(daemon.first_open),
        us(daemon.first_open_mean),
    );
    eprintln!(
        "a later open: passthrough {:.1} us ({:+.1} us), helper without passthrough {:.1} us, \
         fusermount3 {:.1} us",
        us(through.later_open),
        us(through.later_open) - us(daemon.later_open),
        us(helper.later_open),
        us(daemon.later_open),
    );
    for (k, kib) in SIZES.into_iter().enumerate() {
        eprintln!(
            "first read of a file of {kib} KiB, warm: passthrough {:.1} us ({:+.1} us), helper \
             without passthrough {:.1} us, fusermount3 {:.1} us; cold: passthrough {:.1} us \
             ({:+.1} us), helper without passthrough {:.1} us, fusermount3 {:.1} us",
            us(through.warm[k]),
            us(through.warm[k]) - us(daemon.warm[k]),
            us(helper.warm[k]),
            us(daemon.warm[k]),
            us(through.cold_sized[k]),
            us(through.cold_sized[k]) - us(daemon.cold_sized[k]),
            us(helper.cold_sized[k]),
            us(daemon.cold_sized[k]),
        );
    }
    for subject in &mut subjects {
        if let Some(served) = subject.served.take() {
            rt.block_on(served.unmount()).unwrap();
        }
    }
}
