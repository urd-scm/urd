//! What a mount over NFS costs beside FUSE, cold (a new mount of a new workspace, the
//! system's page cache dropped): 20,000 files walked by `find`, each of them `stat`ed, and
//! a file of 256 MiB read. The medians of three rounds are printed with their budgets, not
//! asserted.
//!
//! Run where NFS mounts are made, in a release build, with `URD_NFS_SPEED=1`:
//! `URD_NFS_MOUNT_TESTS=required URD_NFS_SPEED=1 cargo test --release -p urd-node --test nfs
//! speed -- --nocapture`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use urd_node::mount::ServeOptions;
use urd_types::id::TreeId;
use urd_vfs::MemSource;

use crate::support::{
    BaseItem, Place, Scratch, build, can_mount, file, one_at_a_time, runtime, with_folders,
};

const FOLDERS: usize = 200;
const FILES_EACH: usize = 100;
const LARGE: usize = 256 << 20;
const ROUNDS: usize = 3;

/// The budgets of a mount over NFS, in milliseconds: `find`, `stat` of every file, the
/// large read.
const BUDGETS: [(&str, u128); 3] = [("find", 750), ("stat", 2100), ("read", 900)];

/// Drops the system's page cache, and what it keeps of names and inodes.
fn drop_caches() {
    let synced = Command::new("sync").status().unwrap();
    assert!(synced.success());
    let dropped = Command::new("sudo")
        .args(["-n", "sh", "-c", "echo 3 > /proc/sys/vm/drop_caches"])
        .status()
        .unwrap();
    assert!(dropped.success());
}

/// The time `work` takes on the mount at `top`.
fn timed(work: &str, top: &Path, paths: &[String]) -> Duration {
    let start = Instant::now();
    match work {
        "find" => {
            let found = Command::new("find")
                .arg(top)
                .stdout(Stdio::null())
                .status()
                .unwrap();
            assert!(found.success());
        }
        "stat" => {
            for path in paths {
                fs::symlink_metadata(top.join(path)).unwrap();
            }
        }
        _ => {
            let mut large = fs::File::open(top.join("large.bin")).unwrap();
            let mut buf = vec![0; 1 << 20];
            let mut read = 0;
            loop {
                let n = large.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                read += n;
            }
            assert_eq!(read, LARGE);
        }
    }
    start.elapsed()
}

fn median(mut times: Vec<Duration>) -> u128 {
    times.sort_unstable();
    times[times.len() / 2].as_millis()
}

#[test]
fn speed_of_a_mount_over_nfs_beside_fuse() {
    if !can_mount() {
        return;
    }
    if std::env::var_os("URD_NFS_SPEED").is_none() {
        eprintln!("skipped: set URD_NFS_SPEED=1, in a release build");
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("speed");
    let source = MemSource::new();
    let mut kept = BTreeMap::new();
    let mut paths = Vec::new();
    for folder in 0..FOLDERS {
        for n in 0..FILES_EACH {
            let path = format!("d{folder:03}/f{n:03}.txt");
            kept.insert(path.clone(), file(format!("{path}\n").as_bytes()));
            paths.push(path);
        }
    }
    let large: Vec<u8> = (0..LARGE).map(|i| (i % 251) as u8).collect();
    kept.insert(
        "large.bin".to_owned(),
        BaseItem::File {
            exec: false,
            data: large,
        },
    );
    let kept = with_folders(kept);
    let base = build(&source, &kept);
    drop(kept);
    let rt = runtime();
    let mut results: BTreeMap<(&str, &str), Vec<Duration>> = BTreeMap::new();
    for round in 0..ROUNDS {
        for (work, _) in BUDGETS {
            for backend in ["nfs", "fuse"] {
                let place_dir: PathBuf = scratch.path(&format!("{backend}-{work}-{round}"));
                let top = place_dir.join("mount");
                let took = rt.block_on(async {
                    measure(backend, work, &place_dir, &top, &source, base, &paths).await
                });
                fs::remove_dir_all(&place_dir).unwrap();
                results.entry((backend, work)).or_default().push(took);
            }
        }
    }
    for (work, budget) in BUDGETS {
        let nfs = median(results[&("nfs", work)].clone());
        let fuse = median(results[&("fuse", work)].clone());
        println!(
            "RESULT speed {work} cold: nfs {nfs} ms (budget {budget} ms{}), fuse {fuse} ms",
            if nfs <= budget { "" } else { ", over" }
        );
    }
}

/// The time of `work`, cold, on a new workspace of `base` served by `backend` at `top`.
async fn measure(
    backend: &str,
    work: &str,
    dir: &Path,
    top: &Path,
    source: &MemSource,
    base: TreeId,
    paths: &[String],
) -> Duration {
    fs::create_dir_all(top).unwrap();
    if backend == "nfs" {
        let place = Place::new(&dir.join("state"), source.clone(), base);
        let served = place.serve(top, ServeOptions::default()).await;
        let (top, paths) = (top.to_path_buf(), paths.to_vec());
        let work = work.to_owned();
        let took = tokio::task::spawn_blocking(move || {
            drop_caches();
            timed(&work, &top, &paths)
        })
        .await
        .unwrap();
        served.unmount().await.unwrap();
        took
    } else {
        let place = crate::fuse::Place::new(&dir.join("state"), source.clone(), base);
        let served = place.serve(top, ServeOptions::default()).await;
        let (top, paths) = (top.to_path_buf(), paths.to_vec());
        let work = work.to_owned();
        let took = tokio::task::spawn_blocking(move || {
            drop_caches();
            timed(&work, &top, &paths)
        })
        .await
        .unwrap();
        served.unmount().await.unwrap();
        took
    }
}
