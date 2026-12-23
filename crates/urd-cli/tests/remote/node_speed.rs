//! The time of a clone through the daemon of the machine, cold and warm, beside a clone
//! straight from the server; and of a ref read the daemon answers. A repository of 10,000
//! files is published to a server on the loopback, then cloned each way, in turns. Printed,
//! not asserted, since a machine shared with other work gives times that vary. Run it in a
//! release build:
//!
//! ```sh
//! cargo test --release -p urd-cli --test remote node_speed -- --ignored --nocapture
//! ```

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a measurement on the real clock"
)]

use std::path::Path;
use std::time::{Duration, Instant};

use urd_engine::{RefName, RepoApi};

use crate::common::{ok, on_loopback, person, urd_in};
use crate::node::{Daemon, knows_main};
use crate::support::write;

/// The files of the repository.
const FILES: usize = 10_000;

/// The clones of each kind.
const RUNS: usize = 3;

/// The ref reads timed.
const READS: usize = 2_000;

/// The median of `times`.
fn median(mut times: Vec<Duration>) -> Duration {
    times.sort_unstable();
    times[times.len() / 2]
}

#[test]
#[ignore = "a measurement: run it in a release build, with --nocapture"]
fn speed_of_clones_and_ref_reads_through_the_daemon() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let a = root.join("a");
        crate::support::mkdir(&env, &a).await;
        ok(&env, &a, &vars, &["init"]).await;
        for n in 0..FILES {
            let path = a
                .join(format!("d{:02}", n % 100))
                .join(format!("f{n:05}.txt"));
            let text = format!("file {n}\n").repeat(16 + n % 64);
            write(&env, &path, text.as_bytes()).await;
        }
        ok(&env, &a, &vars, &["commit", "-m", "the files"]).await;
        ok(&env, &a, &vars, &["remote", "add", "origin", &server.url()]).await;
        let login = urd_in(
            &env,
            &a,
            &vars,
            &["login", "origin"],
            server.write.as_str().as_bytes(),
        )
        .await;
        assert_eq!(login.exit, urd_cli::Exit::Ok, "{login:?}");
        ok(&env, &a, &vars, &["publish"]).await;

        let url = server.url();
        let clone = |vars: std::collections::BTreeMap<_, _>, dir: String| {
            let (env, root, url) = (env.clone(), root.clone(), url.clone());
            async move {
                let start = Instant::now();
                ok(
                    &env,
                    &root,
                    &vars,
                    &["clone", "--materialized", &url, &dir],
                )
                .await;
                start.elapsed()
            }
        };
        let with_dir = |dir: &Path| {
            let mut vars = vars.clone();
            vars.insert("URD_NODE_DIR".to_owned(), dir.as_os_str().to_owned());
            vars
        };
        let (mut direct, mut cold, mut warm) = (Vec::new(), Vec::new(), Vec::new());
        for run in 0..RUNS {
            let mut off = vars.clone();
            off.insert("URD_NODE".to_owned(), "off".into());
            direct.push(clone(off, format!("direct{run}")).await);
            // A new folder: a daemon with nothing in its cache.
            let node_dir = root.join(format!("node{run}"));
            let daemon = Daemon::start(&env, &node_dir).await;
            cold.push(clone(with_dir(&node_dir), format!("cold{run}")).await);
            warm.push(clone(with_dir(&node_dir), format!("warm{run}")).await);
            daemon.stop().await;
        }
        let (direct, cold, warm) = (median(direct), median(cold), median(warm));
        println!(
            "clone --materialized of {FILES} files: straight {direct:?}, through a cold daemon \
             {cold:?} ({:+.1}%), through a warm one {warm:?} ({:.1}% of the cold)",
            (cold.as_secs_f64() / direct.as_secs_f64() - 1.0) * 100.0,
            warm.as_secs_f64() / cold.as_secs_f64() * 100.0,
        );

        // Ref reads the daemon answers from what its watch keeps.
        let node_dir = root.join("reads");
        let daemon = Daemon::start(&env, &node_dir).await;
        let found = urd_node::find(&env, &node_dir).await.unwrap().unwrap();
        let client = urd_node::client(&env, &found, &url)
            .unwrap()
            .with_token(&server.read);
        let main = RefName::new("main").unwrap();
        client.reference(&main).await.unwrap().unwrap();
        knows_main(&daemon.view, &server, None).await;
        for _ in 0..100 {
            client.reference(&main).await.unwrap().unwrap();
        }
        let mut times = Vec::with_capacity(READS);
        for _ in 0..READS {
            let start = Instant::now();
            client.reference(&main).await.unwrap().unwrap();
            times.push(start.elapsed());
        }
        let direct_client = server.client();
        let mut straight = Vec::with_capacity(READS);
        for _ in 0..READS {
            let start = Instant::now();
            direct_client.reference(&main).await.unwrap().unwrap();
            straight.push(start.elapsed());
        }
        println!(
            "a ref read: through the daemon {:?}, straight from the server {:?} (medians of \
             {READS})",
            median(times),
            median(straight)
        );
        daemon.stop().await;
        server.stop().await;
    });
}
