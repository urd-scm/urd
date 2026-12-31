//! The log and the state machine pass openraft's own suite of storage tests: votes,
//! appends, truncations, purges, the state at opening, memberships, snapshots.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use openraft::StorageError;
use openraft::testing::log::{StoreBuilder, Suite};
use urd_env::{Env, RealEnv};
use urd_meta::{LocalMeta, LocalOptions};
use urd_raft::{GROUP_DIR, GroupTypes, LogStore, StateMachine};

use crate::support::{remove_tree, runtime, scratch_dir};

/// A new log and store for each test of the suite, each in a directory of its own.
struct Builder {
    env: RealEnv,
    base: PathBuf,
    next: AtomicU64,
}

impl StoreBuilder<GroupTypes, LogStore<RealEnv>, StateMachine<RealEnv>> for Builder {
    async fn build(
        &self,
    ) -> Result<((), LogStore<RealEnv>, StateMachine<RealEnv>), StorageError<GroupTypes>> {
        let dir = self
            .base
            .join(self.next.fetch_add(1, Ordering::SeqCst).to_string());
        let options = LocalOptions {
            defer: true,
            ..LocalOptions::default()
        };
        let meta = LocalMeta::open(self.env.clone(), &dir, options)
            .await
            .unwrap();
        let group = dir.join(GROUP_DIR);
        LogStore::<RealEnv>::make_if_missing(self.env.fs(), &group, 1).unwrap();
        let log = LogStore::open(self.env.clone(), &group).await.unwrap();
        let machine = StateMachine::new(self.env.clone(), meta, group)
            .await
            .unwrap();
        Ok(((), log, machine))
    }
}

#[test]
fn the_log_and_the_state_machine_pass_the_storage_suite() {
    let env = RealEnv::new();
    let base = scratch_dir(&env);
    let builder = Builder {
        env: env.clone(),
        base: base.clone(),
        next: AtomicU64::new(0),
    };
    runtime().block_on(Suite::test_all(builder)).unwrap();
    remove_tree(&env, &base);
}
