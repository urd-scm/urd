//! What `urd_env::RealFs::metadata` costs, with the id of each entry, against
//! `std::fs::symlink_metadata`, which tells the rest the same way: the test prints both, so
//! that the log of each system shows them.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use urd_env::{Env, File, Fs, OpenOptions, RealEnv};

/// How many files each round tells.
const FILES: usize = 3000;
/// How many rounds each way runs, one way after the other: the fastest round counts.
const ROUNDS: usize = 3;

/// How long `tell` takes over all of `paths`.
#[allow(
    clippy::disallowed_methods,
    reason = "a measurement of the real system, on the real clock"
)]
fn time(paths: &[PathBuf], tell: impl Fn(&Path)) -> Duration {
    let start = std::time::Instant::now();
    for path in paths {
        tell(path);
    }
    start.elapsed()
}

/// What `std` alone does.
#[allow(
    clippy::disallowed_methods,
    reason = "the cost of std's own call, to compare"
)]
fn by_std(path: &Path) {
    std::fs::symlink_metadata(path).unwrap();
}

#[test]
fn metadata_with_ids_is_timed_against_std() {
    let env = RealEnv::new();
    let fs = env.fs();
    let dir = std::env::temp_dir().join(format!("urd-env-cost-{:016x}", env.random_u64().unwrap()));
    fs.create_dir_all(&dir).unwrap();
    let paths: Vec<PathBuf> = (0..FILES).map(|n| dir.join(format!("f{n}"))).collect();
    for path in &paths {
        let file = fs.open(path, &OpenOptions::create_new()).unwrap();
        file.write_all_at(b"content", 0).unwrap();
    }

    let (mut ours, mut theirs) = (Duration::MAX, Duration::MAX);
    for _ in 0..ROUNDS {
        theirs = theirs.min(time(&paths, by_std));
        ours = ours.min(time(&paths, |path| {
            fs.metadata(path).unwrap();
        }));
    }
    // Straight to the output, past the test harness's capture.
    writeln!(
        std::io::stdout(),
        "urd-env on {}: metadata of {FILES} files in {ours:?} with ids, {theirs:?} by \
         std::fs::symlink_metadata",
        std::env::consts::OS,
    )
    .unwrap();

    for path in &paths {
        fs.remove_file(path).unwrap();
    }
    fs.remove_dir(&dir).unwrap();
}
