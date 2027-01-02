//! What one registry for a cluster costs: a making of a repository through a node of a
//! cluster of three, under 5 ms; a grant taken away through one, answered once every node
//! holds it, under 10 ms; a call on a node whose copy is current, no slower than on a
//! server alone; and the import of a folder of 1,000 repositories and 1,000 users, under
//! 2 s. Each the median of 20, measured at the client, on the loopback. Run by hand, built
//! for release:
//!
//! ```text
//! cargo test --release -p urdd --test it -- --ignored --nocapture registry_speed::
//! ```
//!
//! It measures, and fails only if a call fails: timings on a shared machine vary too much
//! for a verdict.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(clippy::cast_precision_loss, reason = "timings, for a person to read")]
#![allow(clippy::disallowed_methods, reason = "a measure of real time")]

use crate::common::signin::create_repo;
use crate::common::{self, Scratch};
use crate::meta::runtime;
use crate::meta_process::Three;

use std::path::Path;
use std::time::{Duration, Instant};

use urd_auth::{Op, Repos, Token};
use urd_engine::RepoApi as _;
use urd_env::{Env as _, File as _, Fs as _, OpenOptions, RealEnv};
use urd_rpc::RemoteClient;
use urdd::admin::AdminClient;
use urdd::registry::{Record, RepoId};
use urdd::users::Access;
use urdd::{Config, RepoName, folder, tokens};

/// The times each measure takes.
const ROUNDS: usize = 20;

/// The median of `times`.
fn median(mut times: Vec<Duration>) -> Duration {
    times.sort_unstable();
    times[times.len() / 2]
}

/// Milliseconds, for a person.
fn ms(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.0
}

/// Whether `time` is within `budget`.
fn within(time: Duration, budget: Duration) -> &'static str {
    if time <= budget { "within" } else { "OVER" }
}

/// What a serving file of the folder `dir` says of `what`.
fn serving(dir: &Path, what: &str) -> String {
    let text = String::from_utf8(common::read_file(&dir.join("serving")).unwrap()).unwrap();
    text.lines()
        .find_map(|line| line.strip_prefix(&format!("{what} = ")))
        .unwrap()
        .trim_matches('"')
        .to_owned()
}

/// A token of the node of the folder `dir` that allows every call.
async fn admin_token(dir: &Path) -> Token {
    tokens::mint(
        &RealEnv::new(),
        dir,
        "root",
        &Repos::All,
        Op::Admin,
        Duration::from_hours(1),
    )
    .await
    .unwrap()
}

/// A client of the repository `repo` through the server of `dir`, with `token`.
fn client(dir: &Path, repo: &str, token: &Token) -> RemoteClient {
    let url = format!("http://{}/{repo}", serving(dir, "listen"));
    RemoteClient::new(&RealEnv::new(), &url)
        .unwrap()
        .with_token(token)
}

/// The admin client of the server of `dir`, with `token`.
fn admin(dir: &Path, token: &Token) -> AdminClient {
    AdminClient::new(&RealEnv::new(), &serving(dir, "admin"))
        .unwrap()
        .with_token(token)
}

#[test]
#[ignore = "a measure, run by hand: see the module's documentation"]
fn makings_and_removals_through_a_cluster_of_three() {
    let scratch = Scratch::new();
    let three = Three::start(&scratch);
    let dirs = three.dirs.clone();
    runtime().block_on(async {
        // Through the node that is not the authority's: most likely not the leader.
        let (b, c) = (&dirs[1], &dirs[2]);
        let token = admin_token(b).await;
        let through = client(b, "x", &token);
        create_repo(&through, "warm", false, &[]).await.unwrap();
        let mut makings = Vec::new();
        for n in 0..ROUNDS {
            let begun = Instant::now();
            create_repo(&through, &format!("r{n}"), false, &[])
                .await
                .unwrap();
            makings.push(begun.elapsed());
        }
        let admin_b = admin(b, &token);
        admin_b.add_user("ada", "urdd").await.unwrap();
        let mut removals = Vec::new();
        for n in 0..ROUNDS {
            let repo = format!("r{n}");
            admin_b
                .grant_user("ada", &repo, Access::Op(Op::Write), "urdd")
                .await
                .unwrap();
            let begun = Instant::now();
            admin_b
                .grant_user("ada", &repo, Access::None, "urdd")
                .await
                .unwrap();
            removals.push(begun.elapsed());
        }
        // A call on a node whose copy is current: the same read through c, of a repository
        // another node holds, as a server alone answers it.
        let reads = client(c, "r0", &admin_token(c).await);
        let mut calls = Vec::new();
        for _ in 0..ROUNDS * 10 {
            let begun = Instant::now();
            let _ = reads.caller().await;
            calls.push(begun.elapsed());
        }
        let (making, removal, call) = (median(makings), median(removals), median(calls));
        println!(
            "making through a node of three          median {:>8.3} ms   budget 5 ms: {}",
            ms(making),
            within(making, Duration::from_millis(5))
        );
        println!(
            "grant taken away through a node of three median {:>8.3} ms   budget 10 ms: {}",
            ms(removal),
            within(removal, Duration::from_millis(10))
        );
        println!(
            "a call on a node whose copy is current  median {:>8.3} ms",
            ms(call)
        );
    });
    three.stop();
}

/// Writes `bytes` to the file `path`.
fn write(path: &Path, bytes: &[u8]) {
    let file = RealEnv::new()
        .fs()
        .open(path, &OpenOptions::create())
        .unwrap();
    file.set_len(0).unwrap();
    file.write_all_at(bytes, 0).unwrap();
}

/// A folder as an older version left it, with `repos` repositories and `users` users, each
/// user granted one repository and holding one key scoped to it.
async fn older_folder(dir: &Path, repos: usize, users: usize) {
    let env = RealEnv::new();
    folder::init(&env, dir, &Config::default()).await.unwrap();
    let mut ids = Vec::new();
    for n in 0..repos {
        let id = RepoId::draw(&env).unwrap();
        let name = RepoName::new(format!("team{}/repo{n}", n % 10)).unwrap();
        let record = Record::first(id, name, false, "", 1_790_000_000);
        urdd::older::repo(&env, dir, &record).await.unwrap();
        ids.push(id);
    }
    let users_dir = dir.join(urdd::users::USERS_DIR);
    env.fs().create_dir_all(&users_dir).unwrap();
    for n in 0..users {
        let id = ids[n % ids.len()];
        let key = common::keys::TestKey::new(u8::try_from(n % 250).unwrap() + 1, "key");
        let text = format!(
            "format = 2\n\n[grants]\n\"{id}\" = \"write\"\n\n[[keys]]\nkey = \"{}\"\n\
             scope = [\"{id}\"]\nadded_by = \"urdd\"\nadded = 1790000000\n",
            key.line()
        );
        write(&users_dir.join(format!("user{n}.toml")), text.as_bytes());
    }
}

#[test]
#[ignore = "a measure, run by hand: see the module's documentation"]
fn the_import_of_a_thousand_repositories_and_users() {
    common::run(async {
        let scratch = Scratch::new();
        let model = scratch.dir.join("model");
        older_folder(&model, 1_000, 1_000).await;
        let mut times = Vec::new();
        for n in 0..ROUNDS {
            let dir = scratch.dir.join(format!("copy-{n}"));
            common::cut::copy_dir(&model, &dir);
            let begun = Instant::now();
            let registry = urdd::registry::Registry::load(&RealEnv::new(), &dir)
                .await
                .unwrap();
            times.push(begun.elapsed());
            assert_eq!(registry.list((None, 2_000), false, |_| true).0.len(), 1_000);
            RealEnv::new().fs().remove_dir(&dir).ok();
        }
        let import = median(times);
        println!(
            "import of 1,000 repositories and users  median {:>8.3} ms   budget 2,000 ms: {}",
            ms(import),
            within(import, Duration::from_secs(2))
        );
    });
}
