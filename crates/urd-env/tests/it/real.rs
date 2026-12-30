//! Specification of `urd_env::RealEnv`: the shared contract, on the real file system and
//! network of the machine running the tests, on tokio's multi-threaded runtime.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use crate::contract;

use std::fmt::Write as _;
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use urd_env::real::{RealFile, RealLock};
use urd_env::{EntryKind, Env, FileOf, Fs, Listener, LockOf, Net, RealEnv};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// A new, empty directory under the system's temporary directory, removed by [`remove_tree`].
fn scratch_dir(env: &RealEnv) -> PathBuf {
    let mut name = String::from("urd-env-test-");
    let mut random = [0; 8];
    env.fill_random(&mut random).unwrap();
    for byte in random {
        write!(name, "{byte:02x}").unwrap();
    }
    let dir = std::env::temp_dir().join(name);
    env.fs().create_dir_all(&dir).unwrap();
    dir
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        write!(out, "{byte:02x}").unwrap();
        out
    })
}

fn remove_tree(env: &RealEnv, dir: &Path) {
    for entry in env.fs().read_dir(dir).unwrap() {
        let path = dir.join(&entry.name);
        match entry.kind {
            EntryKind::Dir => remove_tree(env, &path),
            EntryKind::File | EntryKind::Symlink | EntryKind::Other => {
                env.fs().remove_file(&path).unwrap();
            }
        }
    }
    env.fs().remove_dir(dir).unwrap();
}

#[test]
fn the_file_system_meets_the_contract() {
    let env = RealEnv::new();
    let dir = scratch_dir(&env);
    runtime().block_on(contract::file_system(&env, &dir));
    remove_tree(&env, &dir);
}

#[test]
fn file_ids_meet_the_contract() {
    let env = RealEnv::new();
    let dir = scratch_dir(&env);
    let given = runtime().block_on(contract::file_ids(&env, &dir));
    remove_tree(&env, &dir);
    // Straight to the output, past the test harness's capture: the log of each system shows
    // what it found.
    let found = if given { "given" } else { "none" };
    writeln!(
        std::io::stdout(),
        "urd-env on {}: file ids {found}",
        std::env::consts::OS
    )
    .unwrap();
    assert_eq!(
        given,
        cfg!(any(unix, windows)),
        "ids where the system gives them"
    );
}

#[test]
fn file_systems_meet_the_contract() {
    let env = RealEnv::new();
    let dir = scratch_dir(&env);
    let told = runtime().block_on(contract::file_systems(&env, &dir));
    remove_tree(&env, &dir);
    assert_eq!(
        told,
        cfg!(any(unix, windows)),
        "the file system where the system tells it"
    );
}

#[test]
fn a_sync_of_a_file_system_works_on_linux_alone() {
    let env = RealEnv::new();
    let dir = scratch_dir(&env);
    let supported = runtime().block_on(contract::sync_fs(&env, &dir));
    remove_tree(&env, &dir);
    // Straight to the output, past the test harness's capture: the log of each system shows
    // what it found.
    let found = if supported {
        "supported"
    } else {
        "unsupported"
    };
    writeln!(
        std::io::stdout(),
        "urd-env on {}: sync_fs {found}",
        std::env::consts::OS
    )
    .unwrap();
    assert_eq!(supported, cfg!(target_os = "linux"));
}

#[test]
fn file_locks_meet_the_contract() {
    let env = RealEnv::new();
    let dir = scratch_dir(&env);
    runtime().block_on(contract::locks(&env, &dir));
    remove_tree(&env, &dir);
}

#[test]
fn the_type_aliases_name_the_real_types() {
    let _: fn(FileOf<RealEnv>) -> RealFile = std::convert::identity;
    let _: fn(LockOf<RealEnv>) -> RealLock = std::convert::identity;
}

#[test]
fn the_network_meets_the_contract() {
    let env = RealEnv::new();
    runtime().block_on(contract::network(&env, "127.0.0.1"));
}

#[test]
fn listeners_listen_on_the_loopback_address_unless_told_otherwise() {
    runtime().block_on(async {
        let listener = RealEnv::new().net().bind(0).await.unwrap();
        let address = listener.local_addr().unwrap();
        assert_eq!(address.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(address.port(), listener.local_port().unwrap());

        let everywhere = RealEnv::new().with_listen_ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let listener = everywhere.net().bind(0).await.unwrap();
        let address = listener.local_addr().unwrap();
        assert_eq!(address.ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    });
}

#[test]
fn the_clock_randomness_and_blocking_meet_the_contract() {
    let env = RealEnv::new();
    runtime().block_on(contract::the_rest(&env));
}

#[test]
fn the_boot_meets_the_contract() {
    let env = RealEnv::new();
    let boot = runtime().block_on(contract::boot(&env));
    // Straight to the output, past the test harness's capture: the log of each system shows
    // what it found.
    let found = boot.map_or_else(|| "none".to_owned(), |boot| hex(&boot.to_bytes()));
    writeln!(
        std::io::stdout(),
        "urd-env on {}: the boot {found}",
        std::env::consts::OS
    )
    .unwrap();
    let expected = cfg!(any(target_os = "linux", target_os = "macos", windows));
    assert_eq!(boot.is_some(), expected, "a boot where the system tells it");
    assert_eq!(RealEnv::new().boot().ok(), boot, "another environment");
}

#[test]
fn blocking_work_runs_off_the_async_threads() {
    let env = RealEnv::new();
    let async_thread = std::thread::current().id();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let blocking_thread = rt.block_on(env.blocking(|| std::thread::current().id()));
    assert_ne!(blocking_thread, async_thread);
}

#[test]
fn a_panic_in_blocking_work_reaches_the_caller() {
    let env = RealEnv::new();
    let result = std::panic::catch_unwind(|| {
        runtime().block_on(env.blocking(|| -> u8 { panic!("inside the blocking work") }));
    });
    let payload = result.unwrap_err();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"inside the blocking work")
    );
}

#[cfg(unix)]
#[test]
fn a_directory_private_already_is_left_as_it_is() {
    use std::os::unix::fs::MetadataExt as _;
    #[allow(
        clippy::disallowed_methods,
        reason = "the test reads when the status of the directory last changed"
    )]
    fn changed(path: &Path) -> (i64, i64) {
        let found = std::fs::metadata(path).unwrap();
        (found.ctime(), found.ctime_nsec())
    }
    #[allow(
        clippy::disallowed_methods,
        reason = "a real wait, for the clock of the file system to move on"
    )]
    fn wait() {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let env = RealEnv::new();
    let dir = scratch_dir(&env);
    let private = dir.join("private");
    env.fs().create_dir_all(&private).unwrap();
    env.fs().make_dir_private(&private).unwrap();
    let before = changed(&private);
    wait();
    // Its mode is changed only when it is not the one asked for: a change of mode, even to
    // the same one, would change its status.
    env.fs().make_dir_private(&private).unwrap();
    assert_eq!(changed(&private), before);
    remove_tree(&env, &dir);
}

#[cfg(unix)]
#[test]
fn a_private_file_is_made_for_its_owner_alone() {
    use std::os::unix::fs::PermissionsExt as _;
    use urd_env::OpenOptions;
    #[allow(
        clippy::disallowed_methods,
        reason = "the test reads the mode the file system gave each file"
    )]
    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }
    let env = RealEnv::new();
    let dir = scratch_dir(&env);
    let private = OpenOptions {
        private: true,
        ..OpenOptions::create_new()
    };
    drop(env.fs().open(&dir.join("secret"), &private).unwrap());
    assert_eq!(mode(&dir.join("secret")), 0o600);
    // Without it, the file takes what the process gives every file, readable by others
    // unless told otherwise.
    drop(
        env.fs()
            .open(&dir.join("plain"), &OpenOptions::create())
            .unwrap(),
    );
    assert_ne!(mode(&dir.join("plain")) & 0o600, 0);
    // It is the mode of a file made: one there already keeps its own.
    let before = mode(&dir.join("plain"));
    let again = OpenOptions {
        private: true,
        ..OpenOptions::create()
    };
    drop(env.fs().open(&dir.join("plain"), &again).unwrap());
    assert_eq!(mode(&dir.join("plain")), before);
    remove_tree(&env, &dir);
}
