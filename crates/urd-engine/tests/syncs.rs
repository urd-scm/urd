//! The puts of one call are joined: over a repository of `urd-local` in the simulation, a
//! thousand small contents in one call make a few syncs of the store of objects, not a
//! thousand.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use urd_engine::{Engine, RepoApi};
use urd_env::sim::{EventKind, SimBuilder, Trace};
use urd_local::{Local, Options};

/// The syncs of files of the store of objects in `trace`, from event `from` on. A path is
/// shown with the separators of the system: they are read as `/`.
fn syncs(trace: &Trace, from: usize) -> usize {
    trace.events()[from..]
        .iter()
        .filter(|e| {
            e.kind == EventKind::Disk
                && e.detail
                    .replace('\\', "/")
                    .starts_with("sync /repo/objects/")
        })
        .count()
}

#[test]
fn a_thousand_contents_in_one_call_make_a_few_syncs() {
    let mut sim = SimBuilder::new(7).duration(Duration::from_hours(1)).build();
    let ready = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let go = Arc::new(AtomicBool::new(false));
    let (host_ready, host_done, host_go) = (ready.clone(), done.clone(), go.clone());
    sim.host("repo", move |env| {
        let (ready, done, go) = (host_ready.clone(), host_done.clone(), host_go.clone());
        async move {
            let local = Local::init(env.clone(), Path::new("/repo"), Options::default())
                .await
                .unwrap();
            let meta = local.meta().clone();
            let (engine, _) = Engine::init(env.clone(), local.clone(), meta)
                .await
                .unwrap();
            ready.store(true, Ordering::SeqCst);
            while !go.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let contents = (0..1_000_u64)
                .map(|n| format!("contents {n}\n").into_bytes())
                .collect();
            engine.put_contents(contents).await.unwrap();
            done.store(true, Ordering::SeqCst);
            local.close().await.unwrap();
            std::future::pending::<std::io::Result<()>>().await
        }
    })
    .unwrap();
    while !ready.load(Ordering::SeqCst) {
        sim.step().unwrap();
    }
    let from = sim.trace().len();
    go.store(true, Ordering::SeqCst);
    while !done.load(Ordering::SeqCst) {
        sim.step().unwrap();
    }
    let count = syncs(&sim.trace(), from);
    eprintln!("1,000 contents in one call: {count} syncs of the store of objects");
    assert!((1..=20).contains(&count), "{count} syncs");
}
