//! What a command writes, on the simulated disk: a command that only reads writes no byte
//! and syncs nothing, in the repository or anywhere else, once the repository was closed
//! cleanly and the working copy has settled.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

use std::cell::RefCell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use support::{identity, init, mkdir, no_vars, urd, write};
use urd_cli::Exit;
use urd_env::sim::{EventKind, SimBuilder, SimEnv, Trace};

/// Runs `test` as the one client of a simulation, and gives what it returned and the trace.
/// A tick is 100 ms: the test sleeps minutes for its files to settle.
fn traced<T: 'static>(
    test: impl FnOnce(SimEnv) -> std::pin::Pin<Box<dyn Future<Output = T>>>,
) -> (T, Trace) {
    let mut sim = SimBuilder::new(13)
        .tick(Duration::from_millis(100))
        .duration(Duration::from_secs(3600))
        .build();
    let out = Rc::new(RefCell::new(None));
    let result = out.clone();
    sim.client("test", move |env| {
        let run = test(env);
        async move {
            *result.borrow_mut() = Some(run.await);
            Ok(())
        }
    })
    .unwrap();
    sim.run().unwrap();
    let trace = sim.trace();
    (out.borrow_mut().take().unwrap(), trace)
}

/// The events between the marks `from` and `to` that change the disk or wait on it, their
/// paths written with `/` on every system.
fn writes_between(trace: &Trace, from: &str, to: &str) -> Vec<String> {
    let disk: Vec<String> = trace
        .events()
        .iter()
        .filter(|event| event.kind == EventKind::Disk)
        .map(|event| event.detail.replace('\\', "/"))
        .collect();
    let at = |name: &str| {
        let start = format!("create_dir_all /marks/{name}");
        disk.iter()
            .position(|detail| detail.starts_with(&start))
            .unwrap_or_else(|| panic!("no mark {name} in the trace"))
    };
    disk[at(from)..at(to)]
        .iter()
        .filter(|detail| {
            [
                "write ",
                "set_len ",
                "sync ",
                "sync_dir ",
                "rename ",
                "remove_",
                "create_dir_all /w",
            ]
            .iter()
            .any(|word| detail.starts_with(word))
        })
        .cloned()
        .collect()
}

/// The command lines that only read, each with a name for its marks.
const READING: &[(&str, &[&str])] = &[
    ("log", &["log", "--limit", "10"]),
    ("log-json", &["log", "--json"]),
    ("show", &["show", "@"]),
    ("show-json", &["show", "--json"]),
    ("cat", &["cat", "@:d/a"]),
    ("ls", &["ls", "@"]),
    ("ls-recursive", &["ls", "--recursive", "--json"]),
    ("status", &["status"]),
    ("status-json", &["status", "--json"]),
    ("diff", &["diff"]),
    ("diff-json", &["diff", "--json"]),
    ("diff-trees", &["diff", "--from", "@~1", "--to", "@"]),
];

#[test]
fn a_command_that_only_reads_writes_nothing_and_syncs_nothing() {
    let (exits, trace) = traced(|env| {
        Box::pin(async move {
            let w = PathBuf::from("/w");
            init(&env, &w).await;
            for name in ["d/a", "d/b", "e/c", "f"] {
                write(&env, &w.join(name), name.as_bytes()).await;
            }
            let ran = urd(&env, &w, &identity(), &["commit", "-m", "first"]).await;
            assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            write(&env, &w.join("d").join("a"), b"changed").await;
            // Long enough for every file to settle, so that a status has nothing to save.
            tokio::time::sleep(Duration::from_secs(300)).await;
            let ran = urd(&env, &w, &identity(), &["commit", "-m", "second"]).await;
            assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            let ran = urd(&env, &w, &no_vars(), &["status"]).await;
            assert_eq!(ran.out, "no changes\n", "{ran:?}");
            let mut exits = Vec::new();
            for (name, line) in READING {
                mkdir(&env, &Path::new("/marks").join(format!("{name}-before"))).await;
                let ran = urd(&env, &w, &no_vars(), line).await;
                mkdir(&env, &Path::new("/marks").join(format!("{name}-after"))).await;
                exits.push((*name, ran.exit, ran.err));
            }
            exits
        })
    });
    for (name, exit, err) in exits {
        assert_eq!(exit, Exit::Ok, "{name}: {err}");
        let writes = writes_between(&trace, &format!("{name}-before"), &format!("{name}-after"));
        assert_eq!(writes, Vec::<String>::new(), "{name}");
    }
}
