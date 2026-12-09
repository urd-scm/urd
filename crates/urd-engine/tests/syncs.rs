//! The writes of one call are joined: over a repository of `urd-local` in the simulation, a
//! thousand small contents in one call make a few syncs of the store of objects, and a few
//! of the metadata store for their records, not a thousand; put again, none.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use urd_engine::{Engine, RepoApi};
use urd_env::sim::{EventKind, Sim, SimBuilder, Trace};
use urd_local::{Local, Options};

/// The syncs of files under `/repo/<dir>/` in `trace`, between events `from` and `to`. A
/// path is shown with the separators of the system: they are read as `/`.
fn syncs(trace: &Trace, dir: &str, from: usize, to: usize) -> usize {
    let start = format!("sync /repo/{dir}/");
    trace.events()[from..to]
        .iter()
        .filter(|e| e.kind == EventKind::Disk && e.detail.replace('\\', "/").starts_with(&start))
        .count()
}

/// Steps `sim` until `step` is at least `at`.
fn until(sim: &mut Sim<'_>, step: &AtomicUsize, at: usize) {
    while step.load(Ordering::SeqCst) < at {
        sim.step().unwrap();
    }
}

#[test]
fn a_thousand_contents_in_one_call_make_a_few_syncs() {
    let mut sim = SimBuilder::new(7).duration(Duration::from_hours(1)).build();
    // The host says what it did in `step`, and waits for `go` to do the next call.
    let step = Arc::new(AtomicUsize::new(0));
    let go = Arc::new(AtomicUsize::new(0));
    let (host_step, host_go) = (step.clone(), go.clone());
    sim.host("repo", move |env| {
        let (step, go) = (host_step.clone(), host_go.clone());
        async move {
            let local = Local::init(env.clone(), Path::new("/repo"), Options::default())
                .await
                .unwrap();
            let meta = local.meta().clone();
            let (engine, _) = Engine::init(env.clone(), local.clone(), meta)
                .await
                .unwrap();
            let contents: Vec<Vec<u8>> = (0..1_000_u64)
                .map(|n| format!("contents {n}\n").into_bytes())
                .collect();
            step.store(1, Ordering::SeqCst);
            for call in [2, 3] {
                while go.load(Ordering::SeqCst) < call {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                engine.put_contents(contents.clone()).await.unwrap();
                step.store(call, Ordering::SeqCst);
            }
            // Closed once the test read the trace: a close syncs the stores.
            while go.load(Ordering::SeqCst) < 4 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            local.close().await.unwrap();
            std::future::pending::<std::io::Result<()>>().await
        }
    })
    .unwrap();
    until(&mut sim, &step, 1);
    let ready = sim.trace().len();
    go.store(2, Ordering::SeqCst);
    until(&mut sim, &step, 2);
    let put = sim.trace().len();
    go.store(3, Ordering::SeqCst);
    until(&mut sim, &step, 3);
    let again = sim.trace().len();
    go.store(4, Ordering::SeqCst);

    let trace = sim.trace();
    let first = (
        syncs(&trace, "objects", ready, put),
        syncs(&trace, "meta", ready, put),
    );
    let second = (
        syncs(&trace, "objects", put, again),
        syncs(&trace, "meta", put, again),
    );
    eprintln!(
        "1,000 contents in one call: {} syncs of the store of objects, {} of the metadata \
         store; put again: {} and {}",
        first.0, first.1, second.0, second.1
    );
    // Measured: 2 of the store of objects; 19 of the metadata store, which groups at most
    // 256 transactions in one commit and syncs each commit twice: the thousand infos, then
    // the thousand aliases, take about five commits each.
    assert!((1..=4).contains(&first.0), "{first:?}");
    assert!((1..=24).contains(&first.1), "{first:?}");
    // Found with their records: nothing is written.
    assert_eq!(second, (0, 0));
}
