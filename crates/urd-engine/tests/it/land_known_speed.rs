//! What remembering a refusal costs a refused land, over `urd-local` with every write
//! durable: a root of 10 files of 12 lines, and the ref past it, each file's fifth line
//! changed. Each run makes two workspaces at the root whose stack changes the fifth line of
//! every file: their lands merge the 10 files and are refused for them, one through an
//! engine that remembers the conflicts for the workspace, one through an engine that
//! remembers none; the order alternates from run to run, and each land is timed.
//! A measurement, run by hand in release:
//!
//! ```text
//! cargo test --release -p urd-engine --test it -- --ignored --nocapture land_known_speed::
//! ```
//!
//! The repository is made under `URD_LAND_DIR` if it is set, else under the build's folder
//! for tests (`CARGO_TARGET_TMPDIR`), and removed after the run. `URD_LAND_RUNS` sets the
//! runs (21 by default).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a measurement, which may panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "a measurement on the real disk, in a folder the environment may name"
)]

use crate::common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use common::{changes, changeset, encoded, write};
use urd_engine::{
    Engine, Error, KnownLimits, LandRefusal, LandRequest, NoSyntax, RefName, RefRules, Refusal,
    RepoApi, WorkspaceName,
};
use urd_env::RealEnv;
use urd_local::{Local, Options};

/// The files each stack and the ref both change.
const FILES: usize = 10;

fn file(fifth: &str) -> Vec<u8> {
    format!("a\nb\nc\nd\n{fifth}\nf\ng\nh\ni\nj\nk\nl\n").into_bytes()
}

fn folder() -> PathBuf {
    std::env::var_os("URD_LAND_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("land-known-speed"),
        |dir| PathBuf::from(dir).join("urd-land-known-speed"),
    )
}

fn runs() -> usize {
    std::env::var("URD_LAND_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(21)
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn remembering_a_refusal_of_ten_files_costs_the_refusal_little() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let dir = folder();
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    runtime.block_on(async {
        let env = RealEnv::new();
        let local = Local::init(env.clone(), &dir, Options::default())
            .await
            .unwrap();
        let (engine, _) = Engine::init(env, local.clone(), local.meta().clone())
            .await
            .unwrap();
        let engine = engine.with_merger(Arc::new(NoSyntax));
        let remembering = engine.clone();
        let forgetting = engine.clone().with_known_limits(KnownLimits {
            refused_files: 0,
            ..KnownLimits::default()
        });
        let names: Vec<String> = (0..FILES).map(|n| format!("src/f{n}.txt")).collect();
        let (base, ours, theirs) = (file("e"), file("e in a stack"), file("e on the ref"));
        engine
            .put_contents(vec![base.clone(), ours.clone(), theirs.clone()])
            .await
            .unwrap();
        let all = |bytes: &[u8]| changes(names.iter().map(|at| (at.as_str(), write(bytes))));
        let (bytes, root) = encoded(&changeset(&[], all(&base), 0));
        engine.put_changesets(vec![bytes]).await.unwrap();
        let main = RefName::new("main").unwrap();
        engine
            .make_ref(&main, root, RefRules::default())
            .await
            .unwrap();
        let (bytes, moved) = encoded(&changeset(&[root], all(&theirs), 1));
        engine.put_changesets(vec![bytes]).await.unwrap();
        let version = engine.reference(&main).await.unwrap().unwrap().version;
        engine.move_ref(&main, moved, version).await.unwrap();

        let (mut with, mut without) = (Vec::new(), Vec::new());
        for run in 0..runs() {
            let mut requests = Vec::new();
            for side in ["w", "o"] {
                let workspace = WorkspaceName::new(format!("{side}{run}")).unwrap();
                let made = engine.make_workspace(&workspace, Some(root), None);
                let info = made.await.unwrap();
                let millis = 10 + i64::try_from(run).unwrap();
                let (bytes, _) = encoded(&changeset(&[root], all(&ours), millis));
                let created = engine
                    .create_changesets(&workspace, vec![bytes], info.version)
                    .await
                    .unwrap();
                requests.push(LandRequest {
                    workspace,
                    expected: created.version,
                    onto: main.clone(),
                    squash: false,
                    message: None,
                    agent: None,
                });
            }
            let mut order = [
                (&remembering, requests[0].clone(), true),
                (&forgetting, requests[1].clone(), false),
            ];
            if run % 2 == 1 {
                order.reverse();
            }
            for (lander, request, remembers) in order {
                let start = Instant::now();
                let answer = lander.land(request).await;
                let took = start.elapsed();
                match answer {
                    Err(Error::Refused(Refusal::Land(why))) => match *why {
                        LandRefusal::Conflicts(conflicts) => assert_eq!(conflicts.len(), FILES),
                        other => panic!("not conflicts: {other:?}"),
                    },
                    other => panic!("not refused: {other:?}"),
                }
                if remembers {
                    with.push(took);
                } else {
                    without.push(took);
                }
            }
        }
        let (with_median, without_median) = (median(with.clone()), median(without.clone()));
        println!("remembering: median {with_median:?} of {with:?}");
        println!("not remembering: median {without_median:?} of {without:?}");
        println!(
            "summary: remembering the conflicts of {FILES} files costs a refusal {:?} more \
             ({with_median:?} against {without_median:?})",
            with_median.saturating_sub(without_median)
        );
    });
    std::fs::remove_dir_all(&dir).unwrap();
}
