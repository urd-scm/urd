//! What every layer's program shares: its arguments, the filesystem they make, and the
//! line protocol on standard input and output by which the bench drives it.
//!
//! The program prints `ready ...` once mounted, then answers one line per line read:
//! `switch <index> <full|none|epoch|epoch-inodes>`, `stats`, `quit` (or end of input),
//! after which it unmounts and exits.

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::api::KernelCache;
use crate::core::{Invalidate, Options, SpikeFs};
use crate::synth::{self, Shape};
use crate::tree::Source;

/// The arguments every layer's program takes.
#[derive(Clone, Debug)]
pub struct Args {
    /// Where to mount.
    pub mount: PathBuf,
    /// The file cache.
    pub cache: PathBuf,
    /// `synth` or the path of an Urd store.
    pub source: String,
    /// For an Urd store: the ref whose head is mounted first.
    pub head_ref: String,
    /// For an Urd store: how far back the second snapshot is.
    pub back: usize,
    /// For the generated tree: the size of the large file, in MiB.
    pub big_mib: u64,
    /// Whether to pass reads through to the materialised file.
    pub passthrough: bool,
    /// Kernel cache lifetime of entries and attributes, in seconds.
    pub ttl: u64,
    /// Whether misses are negative entries.
    pub negative: bool,
    /// Whether opens keep cached pages.
    pub keep_cache: bool,
    /// Threads serving requests.
    pub threads: usize,
}

impl Args {
    /// Parses the process's arguments.
    ///
    /// # Errors
    ///
    /// A message for a bad argument.
    pub fn parse() -> Result<Self, String> {
        let mut a = Args {
            mount: PathBuf::new(),
            cache: PathBuf::new(),
            source: "synth".into(),
            head_ref: "main".into(),
            back: 30,
            big_mib: 1024,
            passthrough: false,
            ttl: 3600,
            negative: true,
            keep_cache: true,
            threads: 4,
        };
        let mut it = std::env::args().skip(1);
        while let Some(arg) = it.next() {
            let mut value = || it.next().ok_or_else(|| format!("{arg} needs a value"));
            match arg.as_str() {
                "--mount" => a.mount = value()?.into(),
                "--cache" => a.cache = value()?.into(),
                "--source" => a.source = value()?,
                "--ref" => a.head_ref = value()?,
                "--back" => a.back = value()?.parse().map_err(|e| format!("--back: {e}"))?,
                "--big-mib" => {
                    a.big_mib = value()?.parse().map_err(|e| format!("--big-mib: {e}"))?;
                }
                "--ttl" => a.ttl = value()?.parse().map_err(|e| format!("--ttl: {e}"))?,
                "--threads" => {
                    a.threads = value()?.parse().map_err(|e| format!("--threads: {e}"))?;
                }
                "--passthrough" => a.passthrough = true,
                "--no-negative" => a.negative = false,
                "--no-keep-cache" => a.keep_cache = false,
                other => return Err(format!("unknown argument {other}")),
            }
        }
        if a.mount.as_os_str().is_empty() || a.cache.as_os_str().is_empty() {
            return Err("--mount and --cache are needed".into());
        }
        Ok(a)
    }

    /// The snapshots and contents the arguments name.
    ///
    /// # Errors
    ///
    /// Those of reading the store.
    pub fn source(&self) -> io::Result<Source> {
        if self.source == "synth" {
            Ok(synth::source(Shape {
                big: self.big_mib << 20,
                ..Shape::default()
            }))
        } else {
            crate::urd::load(self.source.as_ref(), &self.head_ref, &[self.back])
        }
    }

    /// The filesystem the arguments describe.
    ///
    /// # Errors
    ///
    /// Those of reading the store and making the cache.
    pub fn filesystem(&self) -> io::Result<Arc<SpikeFs>> {
        let source = self.source()?;
        let fs = SpikeFs::new(
            source.snapshots,
            source.contents,
            Options {
                ttl: Duration::from_secs(self.ttl),
                negative: self.negative,
                keep_cache: self.keep_cache,
                cache_dir: self.cache.clone(),
            },
        )?;
        Ok(Arc::new(fs))
    }
}

/// Prints `ready <ready>`, then serves the control protocol on standard input until `quit`
/// or its end; `extra` adds the layer's own counters to `stats`.
///
/// # Errors
///
/// Those of standard input and output.
pub fn serve(
    fs: &SpikeFs,
    cache: &dyn KernelCache,
    ready: &str,
    extra: &dyn Fn() -> String,
) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "ready {ready}")?;
    out.flush()?;
    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let line = line?;
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["switch", index, mode] => {
                let (Ok(index), Some(mode)) = (index.parse::<usize>(), Invalidate::parse(mode))
                else {
                    writeln!(out, "error bad switch")?;
                    out.flush()?;
                    continue;
                };
                let s = fs.switch(index, mode, cache);
                writeln!(
                    out,
                    "switched index={index} update_us={} notify_us={} entries={} inodes={} \
                     uncached={} errors={} epoch={} first_error={}",
                    s.update.as_micros(),
                    s.notify.as_micros(),
                    s.entries,
                    s.inodes,
                    s.uncached,
                    s.errors,
                    s.epoch,
                    s.first_error.as_deref().unwrap_or("-").replace(' ', "_"),
                )?;
            }
            ["stats"] => {
                writeln!(
                    out,
                    "stats {} inodes={} {}",
                    fs.counters.line(),
                    fs.inode_count(),
                    extra()
                )?;
            }
            ["quit"] => break,
            [] => {}
            _ => writeln!(out, "error unknown command")?,
        }
        out.flush()?;
    }
    Ok(())
}
