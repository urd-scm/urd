//! Specification of `urd_env::sim::SimEnv`: the contract every environment meets, inside a
//! simulation.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use crate::contract;

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use urd_env::sim::{Sim, SimBuilder, SimEnv, SimFile, SimFs, SimLock, SimStream};
use urd_env::{DirEntry, Env, File, FileOf, Fs, LockKind, LockOf, Metadata, OpenOptions, StreamOf};

#[test]
fn the_type_aliases_name_the_simulated_types() {
    let _: fn(FileOf<SimEnv>) -> SimFile = std::convert::identity;
    let _: fn(StreamOf<SimEnv>) -> SimStream = std::convert::identity;
    let _: fn(LockOf<SimEnv>) -> SimLock = std::convert::identity;
}

#[test]
fn the_file_system_meets_the_contract() {
    let mut sim = Sim::new(1);
    sim.client("me", |env| async move {
        env.fs().create_dir_all(Path::new("/scratch"))?;
        contract::file_system(&env, Path::new("/scratch")).await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn the_file_system_meets_the_contract_without_an_executable_bit_and_with_coarse_times() {
    let mut sim = SimBuilder::new(4)
        .executable_bit(false)
        .mtime_granularity(Duration::from_secs(1))
        .build();
    sim.client("me", |env| async move {
        env.fs().create_dir_all(Path::new("/scratch"))?;
        contract::file_system(&env, Path::new("/scratch")).await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn file_ids_meet_the_contract() {
    let mut sim = Sim::new(8);
    sim.client("me", |env| async move {
        env.fs().create_dir_all(Path::new("/scratch"))?;
        let given = contract::file_ids(&env, Path::new("/scratch")).await;
        assert!(given, "ids by default");
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn file_ids_meet_the_contract_on_disks_that_give_none() {
    let mut sim = SimBuilder::new(9).file_ids(false).build();
    sim.client("me", |env| async move {
        env.fs().create_dir_all(Path::new("/scratch"))?;
        assert!(!contract::file_ids(&env, Path::new("/scratch")).await);
        contract::file_system(&env, Path::new("/scratch")).await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn file_systems_meet_the_contract() {
    for ids in [true, false] {
        let mut sim = SimBuilder::new(10).file_ids(ids).build();
        sim.client("me", |env| async move {
            env.fs().create_dir_all(Path::new("/scratch"))?;
            let told = contract::file_systems(&env, Path::new("/scratch")).await;
            assert!(told, "told, with ids or without");
            Ok(())
        })
        .unwrap();
        sim.run().unwrap();
    }
}

#[test]
fn a_sync_of_a_file_system_meets_the_contract_both_ways() {
    for on in [true, false] {
        let mut sim = SimBuilder::new(11).sync_fs(on).build();
        sim.client("me", move |env| async move {
            env.fs().create_dir_all(Path::new("/scratch"))?;
            let supported = contract::sync_fs(&env, Path::new("/scratch")).await;
            assert_eq!(
                supported, on,
                "supported by default, and not with the option"
            );
            Ok(())
        })
        .unwrap();
        sim.run().unwrap();
    }
}

#[test]
fn file_locks_meet_the_contract() {
    let mut sim = Sim::new(5);
    sim.client("me", |env| async move {
        env.fs().create_dir_all(Path::new("/scratch"))?;
        contract::locks(&env, Path::new("/scratch")).await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn the_network_meets_the_contract() {
    let mut sim = Sim::new(2);
    sim.client("me", |env| async move {
        contract::network(&env, "me").await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn the_boot_meets_the_contract() {
    let mut sim = Sim::new(6);
    sim.client("me", |env| async move {
        assert!(contract::boot(&env).await.is_some(), "a boot by default");
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn the_boot_meets_the_contract_on_a_system_that_cannot_tell_it() {
    let mut sim = SimBuilder::new(7).boot_ids(false).build();
    sim.client("me", |env| async move {
        assert_eq!(contract::boot(&env).await, None);
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn the_clock_randomness_and_blocking_meet_the_contract() {
    let mut sim = Sim::new(3);
    sim.client("me", |env| async move {
        contract::the_rest(&env).await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

/// A file system that passes every call to the simulated one, and leaves the rest to the
/// defaults of [`Fs`]: as a wrapper that forgets one would. The first read of each file it
/// opens is interrupted.
#[derive(Clone)]
struct Wrapper {
    fs: SimFs,
}

/// A simulated file, whose first read is interrupted.
struct WrappedFile {
    file: SimFile,
    interrupted: AtomicBool,
}

impl File for WrappedFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if !self.interrupted.swap(true, Ordering::SeqCst) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.file.read_at(buf, offset)
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.file.write_all_at(buf, offset)
    }

    fn len(&self) -> io::Result<u64> {
        self.file.len()
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn sync_data(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    fn metadata(&self) -> io::Result<Metadata> {
        self.file.metadata()
    }
}

impl Fs for Wrapper {
    type File = WrappedFile;
    type Lock = SimLock;

    fn open(&self, path: &Path, options: &OpenOptions) -> io::Result<WrappedFile> {
        Ok(WrappedFile {
            file: self.fs.open(path, options)?,
            interrupted: AtomicBool::new(false),
        })
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.fs.create_dir_all(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.fs.read_dir(path)
    }

    fn read_dir_with_metadata(&self, path: &Path) -> io::Result<Vec<(OsString, Metadata)>> {
        self.fs.read_dir_with_metadata(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.fs.rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.fs.remove_file(path)
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        self.fs.remove_dir(path)
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.fs.sync_dir(path)
    }

    fn sync_fs(&self, path: &Path) -> io::Result<()> {
        self.fs.sync_fs(path)
    }

    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        self.fs.metadata(path)
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        self.fs.read_link(path)
    }

    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.fs.symlink(target, link)
    }

    fn set_executable(&self, path: &Path, executable: bool) -> io::Result<()> {
        self.fs.set_executable(path, executable)
    }

    fn try_lock(&self, path: &Path, kind: LockKind) -> io::Result<Option<SimLock>> {
        self.fs.try_lock(path, kind)
    }
}

#[test]
fn the_defaults_copy_through_an_interrupted_read_and_make_no_directory_private() {
    let mut sim = Sim::new(11);
    sim.client("me", |env| async move {
        let fs = Wrapper {
            fs: env.fs().clone(),
        };
        let (from, to) = (Path::new("/scratch/from"), Path::new("/scratch/to"));
        fs.create_dir_all(Path::new("/scratch"))?;
        fs.open(from, &OpenOptions::create())?
            .write_all_at(b"copied whole", 0)?;
        assert_eq!(fs.copy_file(from, to)?, 12);
        let mut copied = vec![0; 12];
        env.fs()
            .open(to, &OpenOptions::read_only())?
            .read_exact_at(&mut copied, 0)?;
        assert_eq!(copied, b"copied whole");
        // A file system that keeps no such mode says so, rather than claim it did it.
        let refused = fs.make_dir_private(Path::new("/scratch")).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::Unsupported);
        assert_eq!(fs.metadata(Path::new("/scratch"))?.private, Some(false));
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}
