//! The program `urdd` serves as its own worker of the merge by syntax trees: started with
//! the worker's argument, it locks itself down and merges, before it parses its arguments.

#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "a test makes a program of its own on the disk"
)]

mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use urd_engine::{
    ConflictKind, Engine, Error, LandMergedFile, LandRefusal, LandRequest, RefName, RefRules,
    Refusal, RepoApi, Step, WorkspaceName,
};
use urd_env::RealEnv;
use urd_meta::MemMeta;
use urd_store::MemObjects;
use urd_syntax::sandbox::protocol::Hello;
use urd_syntax::sandbox::{Answer, Config, Pool};
use urd_types::changeset::FileChanges;
use urd_types::id::ChangesetId;
use urdd::syntax::{Merger, workers};

#[test]
fn urdd_started_as_a_worker_merges_in_its_sandbox() {
    let pool = Pool::new(Config {
        workers: 1,
        timeout: Duration::from_secs(10),
        program: Some(PathBuf::from(env!("CARGO_BIN_EXE_urdd"))),
        spares: 0,
    })
    .unwrap();
    assert_eq!(pool.check(), Ok(()));
    let base = b"fn one() {}\n";
    let ours = b"fn one() {}\nfn two() {}\n";
    let theirs = b"fn one() {}\nfn three() {}\n";
    assert_eq!(
        pool.merge_path("src/lib.rs", base, ours, theirs),
        Answer::Clean(b"fn one() {}\nfn two() {}\nfn three() {}\n".to_vec())
    );
    assert_eq!(pool.stats().started, 1);
    // The server's own pool starts none until a merge needs one, or it is told to start
    // its spares.
    let server = workers(
        urdd::syntax::default_workers(),
        urdd::syntax::DEFAULT_TIMEOUT,
        2,
        None,
    )
    .unwrap();
    assert_eq!(server.stats().started, 0);
}

/// The three versions of a file of Rust that only the syntax-tree merge settles.
const BASE: &[u8] = b"fn one() -> u32 {\n    1\n}\n";
const OURS: &[u8] = b"fn one() -> u32 {\n    1\n}\n\nfn two() -> u32 {\n    2\n}\n";
const THEIRS: &[u8] = b"fn one() -> u32 {\n    1\n}\n\nfn three() -> u32 {\n    3\n}\n";

fn urdd() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_urdd"))
}

/// The merger of the server's lands, with workers that run `program`, and one spare.
fn merger(program: PathBuf) -> Arc<Merger> {
    Arc::new(Merger::new(workers(
        2,
        Duration::from_secs(10),
        1,
        Some(program),
    )))
}

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// A changeset on `parents` that writes each of `files`, at `millis`.
fn changeset_of(parents: &[ChangesetId], files: &[(&str, &[u8])], millis: i64) -> Vec<u8> {
    let mut changeset = common::changeset(parents, files[0].0, files[0].1, millis);
    changeset.file_changes = FileChanges::Inline(
        files
            .iter()
            .map(|(file, bytes)| (common::path(file), common::write(bytes)))
            .collect::<BTreeMap<_, _>>(),
    );
    common::encoded(&changeset).0
}

/// Makes the `main` of the repository `engine` hold `files` files of Rust, `a0.rs`...,
/// each changed by the ref since its first changeset, and a workspace for each at that
/// changeset whose stack changes it too: the requests that land the workspaces.
async fn overlapping<A: RepoApi>(engine: &A, files: usize) -> Vec<LandRequest> {
    engine
        .put_contents(vec![BASE.to_vec(), OURS.to_vec(), THEIRS.to_vec()])
        .await
        .unwrap();
    let names: Vec<String> = (0..files).map(|n| format!("a{n}.rs")).collect();
    let base: Vec<(&str, &[u8])> = names.iter().map(|name| (name.as_str(), BASE)).collect();
    let root_bytes = changeset_of(&[], &base, 1);
    let root = engine.put_changesets(vec![root_bytes]).await.unwrap()[0];
    let theirs: Vec<(&str, &[u8])> = names.iter().map(|name| (name.as_str(), THEIRS)).collect();
    let moved_bytes = changeset_of(&[root], &theirs, 2);
    let moved = engine.put_changesets(vec![moved_bytes]).await.unwrap()[0];
    engine
        .make_ref(&main_ref(), moved, RefRules::default())
        .await
        .unwrap();
    let mut requests = Vec::new();
    for (n, name) in names.iter().enumerate() {
        let workspace = WorkspaceName::new(&format!("w{n}")).unwrap();
        let info = engine.make_workspace(&workspace, Some(root)).await.unwrap();
        let bytes = changeset_of(&[root], &[(name, OURS)], 3 + i64::try_from(n).unwrap());
        let created = engine
            .create_changesets(&workspace, vec![bytes], info.version)
            .await
            .unwrap();
        requests.push(LandRequest {
            workspace,
            expected: created.version,
            onto: main_ref(),
            squash: false,
            message: None,
        });
    }
    requests
}

#[test]
fn each_land_merges_by_syntax_in_a_worker_of_its_own_retired_after_it() {
    common::run(async {
        let merger = merger(urdd());
        let (engine, _) = Engine::init(RealEnv::new(), MemObjects::new(), MemMeta::new())
            .await
            .unwrap();
        let engine = engine.with_merger(merger.clone());
        let requests = overlapping(&engine, 3).await;
        for (n, request) in requests.into_iter().enumerate() {
            let landed = engine.land(request).await.unwrap();
            assert_eq!(
                landed.merged,
                vec![LandMergedFile {
                    path: common::path(&format!("a{n}.rs")),
                    step: Some(Step::Syntax),
                }]
            );
        }
        let stats = merger.stats().unwrap();
        // A worker for each land, ended once the land merged: none served two.
        assert_eq!(
            (stats.leases, stats.retired, stats.reused),
            (3, 3, 0),
            "{stats:?}"
        );
        assert_eq!(merger.off(), None);
    });
}

#[test]
fn a_worker_that_dies_leaves_its_file_a_conflict_and_the_land_refused_as_one() {
    common::run(async {
        // A program that says it is ready, as a worker does, then ends.
        let scratch = common::Scratch::new();
        let program = scratch.dir.join("dies");
        let hello: String = urd_syntax::sandbox::protocol::encode_hello(Hello::Ready)
            .iter()
            .map(|byte| format!("\\{byte:03o}"))
            .collect();
        common::write_file(
            &program,
            format!("#!/bin/sh\nprintf '{hello}'\n").as_bytes(),
        );
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let merger = merger(program);
        let (engine, _) = Engine::init(RealEnv::new(), MemObjects::new(), MemMeta::new())
            .await
            .unwrap();
        let engine = engine.with_merger(merger.clone());
        let request = overlapping(&engine, 1).await.remove(0);
        let refused = engine.land(request).await.unwrap_err();
        let Error::Refused(Refusal::Land(why)) = refused else {
            panic!("{refused:?}");
        };
        let LandRefusal::Conflicts(conflicts) = *why else {
            panic!("{why:?}");
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kind, ConflictKind::BothChanged);
        assert_eq!(conflicts[0].tried, [Step::Realign, Step::Syntax]);
        let stats = merger.stats().unwrap();
        assert!(stats.died >= 1, "{stats:?}");
        assert_eq!(stats.reused, 0);
    });
}

#[test]
fn a_server_merges_the_files_of_its_lands_by_syntax_in_its_workers() {
    common::run(async {
        let (_scratch, dir) = common::folder_with(&urdd::Config::default(), &["mono"]).await;
        let running = common::Running::start_with_syntax(&dir, urdd()).await;
        let client = running.client("mono");
        let request = overlapping(&client, 1).await.remove(0);
        let landed = client.land(request).await.unwrap();
        assert_eq!(
            landed.merged,
            vec![LandMergedFile {
                path: common::path("a0.rs"),
                step: Some(Step::Syntax),
            }]
        );
        running.stop().await;
    });
}
