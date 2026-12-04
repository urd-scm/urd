//! The toy of the trial in the real world: real files, real TCP on the loopback address,
//! and tokio's multi-threaded runtime. The same code as in the simulation, and its futures
//! are `Send`, or this would not compile.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

mod toy;

use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::task::JoinSet;
use toy::{Bug, Config, Plant, Role};
use urd_env::{EntryKind, Env, File as _, Fs, Listener, Net, OpenOptions, RealEnv};

/// A new, empty directory under the system's temporary directory.
fn scratch_dir(env: &RealEnv) -> PathBuf {
    let mut name = String::from("urd-env-trial-");
    for byte in env.random_u64().unwrap().to_le_bytes() {
        write!(name, "{byte:02x}").unwrap();
    }
    let dir = std::env::temp_dir().join(name);
    env.fs().create_dir_all(&dir).unwrap();
    dir
}

fn remove_tree(env: &RealEnv, dir: &Path) {
    for entry in env.fs().read_dir(dir).unwrap() {
        let path = dir.join(&entry.name);
        match entry.kind {
            EntryKind::Dir => remove_tree(env, &path),
            EntryKind::File | EntryKind::Other => env.fs().remove_file(&path).unwrap(),
        }
    }
    env.fs().remove_dir(dir).unwrap();
}

fn read_log(env: &RealEnv, dir: &Path) -> Vec<u64> {
    let file = env
        .fs()
        .open(&toy::log_path(dir), &OpenOptions::read_only())
        .unwrap();
    let mut bytes = vec![0; usize::try_from(file.len().unwrap()).unwrap()];
    file.read_exact_at(&mut bytes, 0).unwrap();
    toy::scan(&bytes).0
}

#[test]
fn the_toy_keeps_its_invariant_on_real_disks_and_threads() {
    const APPENDS: usize = 40;
    let env = RealEnv::new().with_listen_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let scratch = scratch_dir(&env);
    let dirs = ["primary", "backup1", "backup2"].map(|name| scratch.join(name));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let acknowledged = runtime.block_on(async {
        let mut listeners = Vec::new();
        for _ in 0..3 {
            listeners.push(env.net().bind(0).await.unwrap());
        }
        let address = |i: usize| ("127.0.0.1".to_owned(), listeners[i].local_port().unwrap());
        let config = |dir: &PathBuf| Config {
            bug: Bug::None,
            plant: Plant::None,
            dir: dir.clone(),
            primary: address(0),
            backups: [address(1), address(2)],
        };
        let configs = dirs.each_ref().map(config);
        let roles = [Role::Primary, Role::Backup, Role::Backup];
        let mut servers = JoinSet::new();
        for ((listener, config), role) in listeners.into_iter().zip(configs.clone()).zip(roles) {
            servers.spawn(toy::serve(env.clone(), config, role, listener));
        }

        let acknowledged = Arc::new(Mutex::new(Vec::new()));
        let (counted, out) = (acknowledged.clone(), acknowledged.clone());
        toy::client(
            env.clone(),
            configs[0].clone(),
            move || counted.lock().unwrap().len() < APPENDS,
            move |value| out.lock().unwrap().push(value),
        )
        .await
        .unwrap();
        servers.abort_all();
        while servers.join_next().await.is_some() {}
        acknowledged.lock().unwrap().clone()
    });
    drop(runtime);

    let [primary, backup1, backup2] = dirs.each_ref().map(|dir| read_log(&env, dir));
    assert_eq!(acknowledged, (1..=APPENDS as u64).collect::<Vec<_>>());
    assert_eq!(
        toy::violation(&acknowledged, &primary, &[&backup1, &backup2]),
        None
    );
    assert_eq!(primary, acknowledged);
    remove_tree(&env, &scratch);
}
