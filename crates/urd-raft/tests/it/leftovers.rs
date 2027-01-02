//! What a crash leaves of snapshots: a file of a snapshot being received is removed at the
//! next opening unless it is of a snapshot ahead of the store, whose transfer resumes; and
//! a snapshot installed is renamed over the one in place on every system, while the old
//! one is still open, as a transfer to another node holds it.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::path::{Path, PathBuf};

use openraft::storage::RaftStateMachine as _;
use urd_env::{Env, File as _, Fs as _, OpenOptions, RealEnv};
use urd_meta::{LocalMeta, LocalOptions, MetaBackend as _, Txn, Write};
use urd_raft::snapshot::SnapshotFile;
use urd_raft::{GROUP_DIR, GroupOptions, RaftMeta, StateMachine};

use crate::support::{in_sim, remove_tree, runtime, scratch_dir};

/// Writes `count` transactions to `group`.
async fn write<E: Env>(group: &RaftMeta<E>, count: u64) -> Result<(), String> {
    for i in 0..count {
        let txn = Txn::new(
            Vec::new(),
            vec![Write::Put(b"k".to_vec(), i.to_le_bytes().to_vec())],
        );
        group.txn(txn).await.map_err(|e| e.to_string())?;
    }
    Ok(())
}

async fn open<E: Env>(env: &E, dir: &Path) -> Result<RaftMeta<E>, String> {
    RaftMeta::open(env.clone(), dir, GroupOptions::new(3))
        .await
        .map_err(|e| format!("open: {e}"))
}

/// Whether `path` exists.
fn exists<E: Env>(env: &E, path: &Path) -> bool {
    env.fs().metadata(path).is_ok()
}

#[test]
fn a_file_of_a_snapshot_received_is_removed_at_the_opening_unless_it_is_ahead() {
    let result = in_sim(3, |env| async move {
        // A group far ahead, whose snapshot stands for one being received.
        let ahead = PathBuf::from("/ahead");
        let group = open(&env, &ahead).await?;
        write(&group, 20).await?;
        group.snapshot().await.map_err(|e| e.to_string())?;
        group.close().await.map_err(|e| e.to_string())?;
        let snapshot = ahead.join(GROUP_DIR).join("snapshot");
        // A group behind it, with three files a crash left under receiving names: one of
        // the snapshot ahead, one cut before its header ends, one of nothing.
        let behind = PathBuf::from("/behind");
        let group = open(&env, &behind).await?;
        write(&group, 2).await?;
        group.close().await.map_err(|e| e.to_string())?;
        let raft = behind.join(GROUP_DIR);
        let kept = raft.join(format!("recv-{}", "a".repeat(64)));
        let cut = raft.join(format!("recv-{}", "b".repeat(64)));
        let empty = raft.join(format!("recv-{}", "c".repeat(64)));
        env.fs()
            .copy_file(&snapshot, &kept)
            .map_err(|e| e.to_string())?;
        env.fs()
            .copy_file(&snapshot, &cut)
            .map_err(|e| e.to_string())?;
        let file = env
            .fs()
            .open(&cut, &OpenOptions::read_write())
            .map_err(|e| e.to_string())?;
        file.set_len(6).map_err(|e| e.to_string())?;
        drop(file);
        drop(
            env.fs()
                .open(&empty, &OpenOptions::create())
                .map_err(|e| e.to_string())?,
        );
        let group = open(&env, &behind).await?;
        let found = (
            exists(&env, &kept),
            exists(&env, &cut),
            exists(&env, &empty),
        );
        group.close().await.map_err(|e| e.to_string())?;
        // Now the store is past the snapshot: its file goes too.
        let group = open(&env, &behind).await?;
        write(&group, 30).await?;
        group.close().await.map_err(|e| e.to_string())?;
        let group = open(&env, &behind).await?;
        let later = exists(&env, &kept);
        group.close().await.map_err(|e| e.to_string())?;
        Ok((found, later))
    });
    assert_eq!(
        result,
        Ok(((true, false, false), false)),
        "(ahead, cut, empty) kept at the first opening, then the one ahead at the last"
    );
}

/// The state machine of the group whose store is in `dir`, closed.
async fn machine(env: &RealEnv, dir: &Path) -> (LocalMeta<RealEnv>, StateMachine<RealEnv>) {
    let options = LocalOptions {
        defer: true,
        ..LocalOptions::default()
    };
    let meta = LocalMeta::open(env.clone(), dir, options).await.unwrap();
    let machine = StateMachine::new(env.clone(), meta.clone(), dir.join(GROUP_DIR))
        .await
        .unwrap();
    (meta, machine)
}

#[test]
fn a_snapshot_installed_replaces_the_one_in_place_while_it_is_open() {
    let env = RealEnv::new();
    let scratch = scratch_dir(&env);
    let (ahead, behind) = (scratch.join("ahead"), scratch.join("behind"));
    let result: Result<(), String> = runtime().block_on(async {
        for (dir, count) in [(&ahead, 9), (&behind, 3)] {
            let group = open(&env, dir).await?;
            write(&group, count).await?;
            group.snapshot().await.map_err(|e| e.to_string())?;
            group.close().await.map_err(|e| e.to_string())?;
        }
        let (_, mut from) = machine(&env, &ahead).await;
        let sent = from.get_current_snapshot().await.unwrap().unwrap();
        let (meta, mut to) = machine(&env, &behind).await;
        // The snapshot ahead received whole beside the one in place, which a transfer to
        // another node holds open.
        let received = behind
            .join(GROUP_DIR)
            .join(format!("recv-{}", "d".repeat(64)));
        env.fs()
            .copy_file(sent.snapshot.path(), &received)
            .map_err(|e| e.to_string())?;
        let in_place = behind.join(GROUP_DIR).join("snapshot");
        let held = env
            .fs()
            .open(&in_place, &OpenOptions::read_only())
            .map_err(|e| e.to_string())?;
        to.install_snapshot(&sent.meta, SnapshotFile::new(received.clone()))
            .await
            .map_err(|e| format!("install: {e}"))?;
        drop(held);
        let read = meta.get(b"k").await.map_err(|e| e.to_string())?;
        meta.close().await.map_err(|e| e.to_string())?;
        let value = read.value.map(|entry| entry.value);
        if value != Some(8_u64.to_le_bytes().to_vec()) {
            return Err(format!("read {value:?} after the install"));
        }
        if exists(&env, &received) {
            return Err("the file received is still under its receiving name".to_owned());
        }
        Ok(())
    });
    remove_tree(&env, &scratch);
    assert_eq!(result, Ok(()));
}
