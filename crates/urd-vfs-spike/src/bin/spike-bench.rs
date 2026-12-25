//! Drives one layer's program: mounts it, runs the workloads cold (first run after a
//! mount, nothing materialised) and warm (the same run again), moves the base and checks
//! that nothing stale is ever seen, and prints one line per measurement.
//!
//! `spike-bench --layer fuser|fbr|thin --source synth|<store> [--reps N] [--big-mib N]
//! [--threads N] [--only a,b,c] [--work DIR]`

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use urd_vfs_spike::api::Kind;
use urd_vfs_spike::synth::{self, Rng, Shape};
use urd_vfs_spike::tree::{self, Changed, Node, Snapshot, Source};

struct Opts {
    layer: String,
    source: String,
    reps: usize,
    big_mib: u64,
    threads: usize,
    only: Option<BTreeSet<String>>,
    work: PathBuf,
    out: Option<PathBuf>,
}

fn parse() -> Result<Opts, String> {
    let mut o = Opts {
        layer: String::new(),
        source: "synth".into(),
        reps: 5,
        big_mib: 1024,
        threads: 4,
        only: None,
        work: PathBuf::from("crates/urd-vfs-spike/work"),
        out: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut v = || it.next().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--layer" => o.layer = v()?,
            "--source" => o.source = v()?,
            "--reps" => o.reps = v()?.parse().map_err(|e| format!("{e}"))?,
            "--big-mib" => o.big_mib = v()?.parse().map_err(|e| format!("{e}"))?,
            "--threads" => o.threads = v()?.parse().map_err(|e| format!("{e}"))?,
            "--only" => o.only = Some(v()?.split(',').map(str::to_owned).collect()),
            "--work" => o.work = v()?.into(),
            "--out" => o.out = Some(v()?.into()),
            x => return Err(format!("unknown argument {x}")),
        }
    }
    if o.layer.is_empty() {
        return Err("--layer is needed".into());
    }
    Ok(o)
}

/// A mounted layer, driven over its standard input and output; unmounted when dropped.
struct Mounted {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    mount: PathBuf,
    ready: String,
}

impl Mounted {
    fn start(bin: &Path, mount: &Path, cache: &Path, extra: &[String]) -> io::Result<Self> {
        fs::create_dir_all(mount)?;
        let mut child = Command::new(bin)
            .arg("--mount")
            .arg(mount)
            .arg("--cache")
            .arg(cache)
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().ok_or_else(|| io::Error::other("no stdout"))?);
        let mut m = Mounted {
            child: Some(child),
            stdin,
            stdout,
            mount: mount.to_owned(),
            ready: String::new(),
        };
        let line = m.read_line()?;
        if !line.starts_with("ready") {
            return Err(io::Error::other(format!("not ready: {line}")));
        }
        m.ready = line;
        Ok(m)
    }

    fn read_line(&mut self) -> io::Result<String> {
        let mut line = String::new();
        if self.stdout.read_line(&mut line)? == 0 {
            return Err(io::Error::other("layer exited"));
        }
        Ok(line.trim_end().to_owned())
    }

    fn cmd(&mut self, line: &str) -> io::Result<String> {
        let stdin = self.stdin.as_mut().ok_or_else(|| io::Error::other("closed"))?;
        writeln!(stdin, "{line}")?;
        stdin.flush()?;
        self.read_line()
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = writeln!(stdin, "quit");
        }
        // Wait for the layer to unmount and exit, at most 20 s, then kill it (it is our
        // own child) and unmount lazily.
        if let Some(mut child) = self.child.take() {
            let pid = child.id();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(child.wait());
            });
            if rx.recv_timeout(Duration::from_secs(20)).is_err() {
                eprintln!("layer {pid} did not exit: killing it");
                // SAFETY: kill(2) of our own child's pid, which it still is: its wait has
                // not returned.
                #[allow(unsafe_code)]
                unsafe {
                    libc::kill(pid as i32, libc::SIGKILL);
                }
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
        }
        if is_mounted(&self.mount) {
            let _ = Command::new("fusermount3").arg("-u").arg("-z").arg(&self.mount).status();
        }
    }
}

fn is_mounted(path: &Path) -> bool {
    let Ok(abs) = fs::canonicalize(path) else { return false };
    fs::read_to_string("/proc/self/mounts")
        .is_ok_and(|m| m.lines().any(|l| l.split(' ').nth(1) == Some(abs.to_str().unwrap_or(""))))
}

/// One measurement line: what, which phase, the median and every repetition.
fn report(out: &mut dyn Write, layer: &str, source: &str, what: &str, phase: &str, unit: &str, values: &[f64], note: &str) {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let median = sorted.get(sorted.len() / 2).copied().unwrap_or(f64::NAN);
    let all: Vec<String> = values.iter().map(|v| format!("{v:.3}")).collect();
    let line = format!(
        "result layer={layer} source={source} what={what} phase={phase} median={median:.3} unit={unit} all={} {note}",
        all.join(",")
    );
    println!("{line}");
    let _ = writeln!(out, "{line}");
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn run_find(mnt: &Path) -> io::Result<(Duration, usize)> {
    let start = Instant::now();
    let out = Command::new("find").arg(mnt).arg("-type").arg("f").stderr(Stdio::inherit()).output()?;
    let n = out.stdout.iter().filter(|&&b| b == b'\n').count();
    Ok((start.elapsed(), n))
}

fn run_ls(mnt: &Path) -> io::Result<Duration> {
    let start = Instant::now();
    let status = Command::new("ls")
        .arg("-lR")
        .arg(mnt)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()?;
    if !status.success() {
        return Err(io::Error::other("ls failed"));
    }
    Ok(start.elapsed())
}

fn run_stats(mnt: &Path, paths: &[String]) -> io::Result<Duration> {
    let start = Instant::now();
    for p in paths {
        fs::symlink_metadata(mnt.join(p))?;
    }
    Ok(start.elapsed())
}

fn run_stats_parallel(mnt: &Path, paths: &[String], threads: usize) -> io::Result<Duration> {
    let paths = Arc::new(paths.to_vec());
    let start = Instant::now();
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            let paths = paths.clone();
            let mnt = mnt.to_owned();
            std::thread::spawn(move || -> io::Result<()> {
                for p in paths.iter().skip(t).step_by(threads) {
                    fs::symlink_metadata(mnt.join(p))?;
                }
                Ok(())
            })
        })
        .collect();
    for h in handles {
        h.join().map_err(|_| io::Error::other("thread"))??;
    }
    Ok(start.elapsed())
}

fn run_reads(mnt: &Path, paths: &[String]) -> io::Result<(Duration, u64)> {
    let mut buf = Vec::with_capacity(1 << 16);
    let mut bytes = 0;
    let start = Instant::now();
    for p in paths {
        buf.clear();
        File::open(mnt.join(p))?.read_to_end(&mut buf)?;
        bytes += buf.len() as u64;
    }
    Ok((start.elapsed(), bytes))
}

fn walk(dir: &Path, n: &mut u64) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let md = fs::symlink_metadata(e.path())?;
        *n += 1;
        if md.is_dir() {
            walk(&e.path(), n)?;
        }
    }
    Ok(())
}

fn run_walk(mnt: &Path) -> io::Result<(Duration, u64)> {
    let mut n = 0;
    let start = Instant::now();
    walk(mnt, &mut n)?;
    Ok((start.elapsed(), n))
}

fn read_seq(path: &Path) -> io::Result<(Duration, u64)> {
    let mut f = File::open(path)?;
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    let start = Instant::now();
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
    }
    Ok((start.elapsed(), total))
}

fn evict(path: &Path) -> io::Result<()> {
    let f = File::open(path)?;
    // SAFETY: fadvise on a file we opened; drops its clean pages from the page cache.
    #[allow(unsafe_code)]
    let r = unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    if r == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(r)) }
}

fn cache_path(cache: &Path, key: &[u8; 32]) -> PathBuf {
    let mut name = String::new();
    for b in key {
        name.push_str(&format!("{b:02x}"));
    }
    cache.join(name)
}

fn sample(paths: &[String], n: usize, seed: u64, cycle: bool) -> Vec<String> {
    let mut rng = Rng(seed);
    let mut idx: Vec<usize> = (0..paths.len()).collect();
    for i in (1..idx.len()).rev() {
        let j = (rng.next() % (i as u64 + 1)) as usize;
        idx.swap(i, j);
    }
    let mut out: Vec<String> = idx.iter().take(n).map(|&i| paths[i].clone()).collect();
    if cycle && !out.is_empty() {
        let base = out.clone();
        while out.len() < n {
            out.push(base[out.len() % base.len()].clone());
        }
    }
    out
}

fn clear_dir(dir: &Path) -> io::Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    fs::create_dir_all(dir)
}

/// What the stale check found after a move of the base.
#[derive(Default, Debug)]
struct Stale {
    checked: u64,
    entry: u64,
    attr: u64,
    data: u64,
    listing: u64,
    examples: Vec<String>,
}

impl Stale {
    fn total(&self) -> u64 {
        self.entry + self.attr + self.data + self.listing
    }

    fn note(&mut self, what: String) {
        if self.examples.len() < 3 {
            self.examples.push(what);
        }
    }
}

fn mode_of(kind: Kind) -> u32 {
    kind.type_bits() | u32::from(kind.perm())
}

/// Reads every changed path through the mount and compares it with `new`.
fn check(mnt: &Path, changes: &[Changed], source: &Source, big: u64) -> Stale {
    let mut s = Stale::default();
    for c in changes {
        s.checked += 1;
        let p = mnt.join(&c.path);
        let md = fs::symlink_metadata(&p);
        match (&c.new, md) {
            (None, Ok(_)) => {
                s.entry += 1;
                s.note(format!("{} still there", c.path));
            }
            (None, Err(_)) => {}
            (Some(_), Err(e)) => {
                s.entry += 1;
                s.note(format!("{} missing: {e}", c.path));
            }
            (Some(node), Ok(md)) => {
                let kind = node.kind();
                if md.mode() != mode_of(kind) || (kind != Kind::Dir && md.len() != node.size()) {
                    s.attr += 1;
                    s.note(format!(
                        "{} attr mode {:o} size {} want {:o} {}",
                        c.path,
                        md.mode(),
                        md.len(),
                        mode_of(kind),
                        node.size()
                    ));
                    continue;
                }
                match node {
                    Node::File(f) if f.kind != Kind::Symlink && f.size < big => {
                        let want = source.contents.read_all(f).unwrap_or_default();
                        match fs::read(&p) {
                            Ok(got) if got == want => {}
                            Ok(got) => {
                                s.data += 1;
                                s.note(format!("{} data differs ({} bytes read)", c.path, got.len()));
                            }
                            Err(e) => {
                                s.data += 1;
                                s.note(format!("{} read failed: {e}", c.path));
                            }
                        }
                    }
                    Node::Dir(d) => {
                        let want: BTreeSet<String> =
                            d.children.iter().map(|(n, _)| n.to_string()).collect();
                        let got: BTreeSet<String> = fs::read_dir(&p)
                            .map(|rd| {
                                rd.filter_map(Result::ok)
                                    .map(|e| e.file_name().to_string_lossy().into_owned())
                                    .collect()
                            })
                            .unwrap_or_default();
                        if got != want {
                            s.listing += 1;
                            s.note(format!("{} listing differs", c.path));
                        }
                    }
                    Node::File(_) => {}
                }
            }
        }
    }
    s
}

/// Puts into the kernel's caches everything a move of the base could leave stale: the
/// entries and attributes of every path, the pages of every file about to change, the
/// listings of directories about to change, and negative entries for names about to
/// appear.
/// A walk that goes on past errors: after a move of the base that left the kernel's caches
/// stale, a listing may name what a lookup no longer finds.
fn walk_lenient(dir: &Path, n: &mut u64) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.filter_map(Result::ok) {
        *n += 1;
        if fs::symlink_metadata(e.path()).is_ok_and(|md| md.is_dir()) {
            walk_lenient(&e.path(), n);
        }
    }
}

fn warm_for_switch(mnt: &Path, changes: &[Changed], hold: bool) -> io::Result<Vec<File>> {
    let mut n = 0;
    walk_lenient(mnt, &mut n);
    let mut held = Vec::new();
    for c in changes {
        let p = mnt.join(&c.path);
        match &c.old {
            Some(Node::File(f)) if f.kind != Kind::Symlink && f.size < (64 << 20) => {
                if let Ok(mut file) = File::open(&p) {
                    let mut buf = Vec::new();
                    let _ = file.read_to_end(&mut buf);
                    // Files that keep their path as files stay open across the move when
                    // asked: an open file keeps its inode, and with it what the kernel
                    // cached, alive.
                    let still_file = matches!(&c.new, Some(Node::File(_)));
                    if hold && still_file && held.len() < 800 {
                        held.push(file);
                    }
                }
            }
            Some(Node::Dir(_)) => {
                let _ = fs::read_dir(&p).map(|rd| rd.count());
            }
            None => {
                let _ = fs::symlink_metadata(&p);
            }
            _ => {}
        }
    }
    Ok(held)
}

fn field<'a>(line: &'a str, key: &str) -> &'a str {
    line.split_whitespace()
        .find_map(|w| w.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
        .unwrap_or("?")
}

/// Writes the tree `dir` (a snapshot's directory) with its contents under `path`.
fn write_tree(path: &Path, dir: &tree::DirNode, source: &Source) -> io::Result<()> {
    fs::create_dir_all(path)?;
    for (name, node) in &dir.children {
        let p = path.join(&**name);
        match node {
            Node::Dir(d) => write_tree(&p, d, source)?,
            Node::File(f) if f.kind == Kind::Symlink => {
                let target = source.contents.read_all(f)?;
                std::os::unix::fs::symlink(std::ffi::OsStr::new(&String::from_utf8_lossy(&target).into_owned()), &p)?;
            }
            Node::File(f) => {
                let mut out = io::BufWriter::new(File::create(&p)?);
                source.contents.write_to(f, &mut out)?;
                out.flush()?;
                drop(out);
                let mode = if f.kind == Kind::Exec { 0o555 } else { 0o444 };
                fs::set_permissions(&p, fs::Permissions::from_mode(mode))?;
            }
        }
    }
    Ok(())
}

/// The requests counted in a `stats` line, less those of `before`.
fn requests(after: &str, before: Option<&str>) -> String {
    let mut parts = Vec::new();
    for key in ["lookup", "getattr", "readdir", "open", "read", "forget"] {
        let a: u64 = field(after, key).parse().unwrap_or(0);
        let b: u64 = before.map_or(0, |b| field(b, key).parse().unwrap_or(0));
        parts.push(format!("req_{key}={}", a.saturating_sub(b)));
    }
    parts.join(" ")
}

fn run(o: &Opts) -> io::Result<()> {
    let bin = std::env::current_exe()?.with_file_name(format!("spike-{}", o.layer));
    let src_label = if o.source == "synth" { "synth".to_owned() } else { "urd".to_owned() };
    let mut out: Box<dyn Write> = match &o.out {
        Some(p) => Box::new(fs::OpenOptions::new().create(true).append(true).open(p)?),
        None => Box::new(io::sink()),
    };
    let wants = |w: &str| o.only.as_ref().is_none_or(|s| s.contains(w));

    let t0 = Instant::now();
    let source: Source = if o.source == "synth" {
        synth::source(Shape { big: o.big_mib << 20, ..Shape::default() })
    } else {
        urd_vfs_spike::urd::load(o.source.as_ref(), "main", &[30])?
    };
    let s0: Arc<Snapshot> = source.snapshots[0].clone();
    let s1: Arc<Snapshot> = source.snapshots[1].clone();
    let files0: Vec<(String, tree::FileNode)> = s0.files();
    let big = if o.source == "synth" && o.big_mib > 0 { o.big_mib << 20 } else { u64::MAX };
    let small: Vec<String> = files0.iter().filter(|(_, f)| f.size < (1 << 20)).map(|(p, _)| p.clone()).collect();
    eprintln!(
        "source {} loaded in {:?}: {} files, {} dirs; {} -> {}",
        src_label,
        t0.elapsed(),
        s0.root.count_files(),
        s0.root.count_dirs(),
        s0.name,
        s1.name
    );

    let mnt = o.work.join(format!("mnt-bench-{}", o.layer));
    let cache = o.work.join(format!("cache-bench-{}", o.layer));
    let mut base_args: Vec<String> = vec!["--threads".into(), o.threads.to_string()];
    if o.source == "synth" {
        base_args.extend(["--big-mib".into(), o.big_mib.to_string()]);
    } else {
        base_args.extend(["--source".into(), o.source.clone(), "--ref".into(), "main".into(), "--back".into(), "30".into()]);
    }
    let with = |more: &[&str]| -> Vec<String> {
        let mut v = base_args.clone();
        v.extend(more.iter().map(|s| (*s).to_owned()));
        v
    };
    let stat_paths = sample(&small, 10_000, 7, true);
    let read_paths = sample(&small, 1_000, 11, false);
    let (l, s) = (o.layer.as_str(), src_label.as_str());

    // Cold and warm runs of each workload with long lifetimes: each repetition mounts
    // afresh with an empty file cache.
    type Workload<'a> = (&'a str, &'a str, Box<dyn Fn(&Path) -> io::Result<f64> + 'a>);
    let workloads: Vec<Workload> = vec![
        ("find", "ms", Box::new(|m: &Path| run_find(m).map(|(d, _)| ms(d)))),
        ("ls-lR", "ms", Box::new(|m: &Path| run_ls(m).map(ms))),
        ("stat10k", "ms", Box::new(|m: &Path| run_stats(m, &stat_paths).map(ms))),
        ("read1k", "ms", Box::new(|m: &Path| run_reads(m, &read_paths).map(|(d, _)| ms(d)))),
        ("walk", "ms", Box::new(|m: &Path| run_walk(m).map(|(d, _)| ms(d)))),
    ];
    // The same workloads on an ordinary directory holding the same tree: the native
    // baseline. Only warm: dropping the kernel's caches needs privileges.
    if o.layer == "native" {
        let dir = o.work.join(format!("native-{s}"));
        if !dir.exists() {
            let t = Instant::now();
            write_tree(&dir, &s0.root, &source)?;
            eprintln!("wrote {} in {:?}", dir.display(), t.elapsed());
        }
        for (name, unit, f) in &workloads {
            if !wants(name) {
                continue;
            }
            f(&dir)?;
            let mut warm = Vec::new();
            for _ in 0..o.reps {
                warm.push(f(&dir)?);
            }
            report(&mut out, l, s, name, "warm-native", unit, &warm, "");
        }
        return Ok(());
    }
    for (name, unit, f) in &workloads {
        if !wants(name) {
            continue;
        }
        // With no kernel caching, a recursive listing costs minutes and says nothing the
        // stats don't: only the cheaper workloads run that way.
        let configs: &[(&str, &[&str])] = if matches!(*name, "ls-lR" | "walk") {
            &[("ttl3600", &[])]
        } else {
            &[("ttl3600", &[]), ("ttl0", &["--ttl", "0"])]
        };
        for &(config, more) in configs {
            let (mut cold, mut warm) = (Vec::new(), Vec::new());
            let (mut cold_reqs, mut warm_reqs) = (String::new(), String::new());
            for _ in 0..o.reps {
                clear_dir(&cache)?;
                let mut m = Mounted::start(&bin, &mnt, &cache, &with(more))?;
                cold.push(f(&m.mount)?);
                let before = m.cmd("stats")?;
                warm.push(f(&m.mount)?);
                let after = m.cmd("stats")?;
                cold_reqs = requests(&before, None);
                warm_reqs = requests(&after, Some(&before));
                drop(m);
            }
            report(&mut out, l, s, name, &format!("cold-{config}"), unit, &cold, &cold_reqs);
            report(&mut out, l, s, name, &format!("warm-{config}"), unit, &warm, &warm_reqs);
        }
    }

    // Requests per second from parallel stats with no kernel caching: what the layer
    // itself serves.
    if wants("pstat") {
        for threads in [1usize, 8] {
            let mut v = Vec::new();
            for _ in 0..o.reps {
                clear_dir(&cache)?;
                let m = Mounted::start(&bin, &mnt, &cache, &with(&["--ttl", "0"]))?;
                run_stats_parallel(&m.mount, &stat_paths, threads)?;
                let d = run_stats_parallel(&m.mount, &stat_paths, threads)?;
                v.push(stat_paths.len() as f64 / d.as_secs_f64());
                drop(m);
            }
            report(&mut out, l, s, &format!("pstat-{threads}t"), "warm-ttl0", "stat/s", &v, "");
        }
    }

    // The large file: first open (materialises it), then reads through the layer with the
    // pages of the materialised file evicted (cold) and cached (warm). No keep-cache, so
    // every open drops the mount's own pages and the reads reach the layer. The native
    // read of the materialised file is the ceiling passthrough would reach.
    if wants("big") && o.source == "synth" && o.big_mib > 0 {
        for pt in [false, true] {
            let mut more = vec!["--no-keep-cache"];
            if pt {
                more.push("--passthrough");
            }
            let (mut first, mut cold, mut warm, mut ncold, mut nwarm) =
                (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
            let mut stats_line = String::new();
            let reps = o.reps.min(3);
            for _ in 0..reps {
                clear_dir(&cache)?;
                let mut m = Mounted::start(&bin, &mnt, &cache, &with(&more))?;
                let file = m.mount.join("big/blob.bin");
                let (d, n) = read_seq(&file)?;
                assert_eq!(n, o.big_mib << 20);
                first.push(ms(d));
                let Some(Node::File(fnode)) = s0.find("big/blob.bin") else {
                    return Err(io::Error::other("no big file"));
                };
                let backing = cache_path(&cache, &fnode.key);
                let mib = (o.big_mib) as f64;
                evict(&backing)?;
                let (d, _) = read_seq(&file)?;
                cold.push(mib / d.as_secs_f64());
                let (d, _) = read_seq(&file)?;
                warm.push(mib / d.as_secs_f64());
                evict(&backing)?;
                let (d, _) = read_seq(&backing)?;
                ncold.push(mib / d.as_secs_f64());
                let (d, _) = read_seq(&backing)?;
                nwarm.push(mib / d.as_secs_f64());
                stats_line = m.cmd("stats")?;
                drop(m);
            }
            let tag = if pt { "pt-on" } else { "pt-off" };
            let note = format!(
                "pt_opened={} pt_refused={} pt_error={}",
                field(&stats_line, "pt_opened"),
                field(&stats_line, "pt_refused"),
                field(&stats_line, "pt_error")
            );
            report(&mut out, l, s, "big-first-open-read", tag, "ms", &first, &note);
            report(&mut out, l, s, "big-read", &format!("cold-{tag}"), "MiB/s", &cold, &note);
            report(&mut out, l, s, "big-read", &format!("warm-{tag}"), "MiB/s", &warm, &note);
            report(&mut out, l, s, "big-native", &format!("cold-{tag}"), "MiB/s", &ncold, "");
            report(&mut out, l, s, "big-native", &format!("warm-{tag}"), "MiB/s", &nwarm, "");
        }
    }

    // Small files with passthrough asked for: does it take, and what does it cost.
    if wants("read1k-pt") {
        let mut v = Vec::new();
        let mut stats_line = String::new();
        for _ in 0..o.reps {
            clear_dir(&cache)?;
            let mut m = Mounted::start(&bin, &mnt, &cache, &with(&["--passthrough"]))?;
            run_reads(&m.mount, &read_paths)?;
            let (d, _) = run_reads(&m.mount, &read_paths)?;
            v.push(ms(d));
            stats_line = m.cmd("stats")?;
            drop(m);
        }
        let note = format!(
            "pt_negotiated={} pt_opened={} pt_refused={} pt_error={}",
            field(&stats_line, "pt_negotiated"),
            field(&stats_line, "pt_opened"),
            field(&stats_line, "pt_refused"),
            field(&stats_line, "pt_error")
        );
        report(&mut out, l, s, "read1k", "warm-ttl3600-pt", "ms", &v, &note);
    }

    // Moving the base, A to B and back, with each way of telling the kernel.
    if wants("switch") {
        let forward = tree::changes(&s0, &s1);
        let back = tree::changes(&s1, &s0);
        eprintln!("switch: {} paths change forward, {} back", forward.len(), back.len());
        for mode in ["full", "none", "epoch", "epoch-inodes"] {
            for rep in 0..o.reps.min(3) {
                clear_dir(&cache)?;
                let mut m = Mounted::start(&bin, &mnt, &cache, &with(&[]))?;
                for (to, changes, hold) in [
                    (1usize, &forward, false),
                    (0usize, &back, false),
                    (1usize, &forward, true),
                    (0usize, &back, true),
                ] {
                    let held = warm_for_switch(&m.mount, changes, hold)?;
                    let nheld = held.len();
                    let start = Instant::now();
                    let line = m.cmd(&format!("switch {to} {mode}"))?;
                    let total = start.elapsed();
                    let stale = check(&m.mount, changes, &source, big);
                    drop(held);
                    let dir = match (to, hold) {
                        (1, false) => "forward",
                        (_, false) => "back",
                        (1, true) => "forward-held",
                        (_, true) => "back-held",
                    };
                    let line_out = format!(
                        "switch layer={l} source={s} mode={mode} rep={rep} dir={dir} held={nheld} changed={} total_ms={:.3} update_us={} notify_us={} entries={} inodes={} errors={} epoch={} first_error={} checked={} stale={} entry={} attr={} data={} listing={} examples={:?}",
                        changes.len(),
                        ms(total),
                        field(&line, "update_us"),
                        field(&line, "notify_us"),
                        field(&line, "entries"),
                        field(&line, "inodes"),
                        field(&line, "errors"),
                        field(&line, "epoch"),
                        field(&line, "first_error"),
                        stale.checked,
                        stale.total(),
                        stale.entry,
                        stale.attr,
                        stale.data,
                        stale.listing,
                        stale.examples
                    );
                    println!("{line_out}");
                    let _ = writeln!(out, "{line_out}");
                }
                drop(m);
            }
        }
    }
    let _ = fs::remove_dir_all(&cache);
    let _ = fs::set_permissions(&mnt, fs::Permissions::from_mode(0o755));
    Ok(())
}

fn main() -> ExitCode {
    let o = match parse() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("spike-bench: {e}");
            return ExitCode::from(2);
        }
    };
    match run(&o) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("spike-bench: {e}");
            ExitCode::FAILURE
        }
    }
}
