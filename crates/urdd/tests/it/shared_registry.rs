//! One registry for every node of a cluster, between three programs on the loopback: a
//! repository made through one node is found through another at its next call; a name
//! made through two nodes at once is made once, and refused once; a grant taken away
//! through one node refuses the next call of a token held from before on every other; a
//! token revoked through one node is refused by every other; a node cut off from the others
//! refuses calls once its lease ends, and serves again once it catches up; and changes of a
//! repository's life through different nodes, at once, end as one order of them would.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "these tests run the program, signal it by the id of the process they started, \
              and time what follows"
)]

use crate::cluster_process::urdd;
use crate::common::signin::{self, Refused, create_repo, delete_repo, rename_repo, restore_repo};
use crate::common::{self, Scratch};
use crate::meta::runtime;
use crate::meta_process::Three;

use std::path::Path;
use std::time::{Duration, Instant};

use urd_auth::{Op, Repos, Token};
use urd_engine::{Error, RepoApi as _, TransportKind};
use urd_env::RealEnv;
use urd_proto::auth::v1 as pa;
use urd_rpc::RemoteClient;
use urdd::tokens;

/// The address the server of the folder `dir` serves its calls on.
fn listen_of(dir: &Path) -> String {
    let text = String::from_utf8(common::read_file(&dir.join("serving")).unwrap()).unwrap();
    text.lines()
        .find_map(|line| line.strip_prefix("listen = "))
        .unwrap()
        .trim_matches('"')
        .to_owned()
}

/// A client of the repository `repo` through the server of the folder `dir`, with `token`.
fn client(dir: &Path, repo: &str, token: &Token) -> RemoteClient {
    let url = format!("http://{}/{repo}", listen_of(dir));
    RemoteClient::new(&RealEnv::new(), &url)
        .unwrap()
        .with_token(token)
}

/// A token of the node of the folder `dir` that allows every call.
async fn admin_of(dir: &Path) -> Token {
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

/// Runs `urdd` with `args` and `--dir dir`; panics if it fails.
fn command(args: &[&str], dir: &Path) -> String {
    let mut all = args.to_vec();
    all.extend(["--dir", dir.to_str().unwrap()]);
    let output = urdd(&all);
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// What a call reading `client`'s repository with its token gets: `allowed` if the rights
/// let it through, to the repository or to the answer that another node holds it; `none`
/// if they do not; `unauthenticated`; or `unavailable` if the node serves no call now.
async fn reads(client: &RemoteClient) -> &'static str {
    match client.caller().await {
        Ok(_) => "allowed",
        Err(Error::Transport(transport)) => match transport.kind {
            TransportKind::Denied | TransportKind::NoRepository => "none",
            TransportKind::Unauthenticated => "unauthenticated",
            TransportKind::Rejected if transport.detail.contains("held by the node") => "allowed",
            TransportKind::Rejected if transport.detail.contains("unavailable") => "unavailable",
            kind => panic!("{kind:?}: {}", transport.detail),
        },
        Err(error) => panic!("{error}"),
    }
}

/// A token minted for ada at the call of a forge, through the node of the folder `dir`, of
/// the repository `repo`, to write.
async fn minted_for_ada(dir: &Path, repo: &str) -> Token {
    let forge = tokens::mint_right(
        &RealEnv::new(),
        dir,
        "forge",
        &[Repos::One(repo.to_owned())],
        Duration::from_hours(1),
    )
    .await
    .unwrap();
    let request = pa::MintRequest {
        user: "ada".to_owned(),
        repositories: vec![repo.to_owned()],
        op: "write".to_owned(),
        ..Default::default()
    };
    signin::mint(&client(dir, repo, &forge), request)
        .await
        .unwrap()
        .token
        .parse()
        .unwrap()
}

#[test]
fn a_change_through_one_node_holds_on_every_other_at_its_next_call() {
    let scratch = Scratch::new();
    let three = Three::start(&scratch);
    let dirs = three.dirs.clone();
    runtime().block_on(async {
        let admins = [
            admin_of(&dirs[0]).await,
            admin_of(&dirs[1]).await,
            admin_of(&dirs[2]).await,
        ];
        // Made through a, found through b and c at their next call.
        command(&["repo", "create", "web"], &dirs[0]);
        for n in [1, 2] {
            let found = client(&dirs[n], "web", &admins[n]);
            assert_eq!(reads(&found).await, "allowed", "through {n}");
        }
        let listed = command(&["repo", "list"], &dirs[2]);
        assert_eq!(listed.lines().collect::<Vec<_>>(), ["web"]);
        // A user made through b, granted through c, minted for through a and b.
        command(&["user", "add", "ada"], &dirs[1]);
        command(
            &["user", "grant", "ada", "--repo", "web", "--op", "write"],
            &dirs[2],
        );
        let tokens = [
            minted_for_ada(&dirs[0], "web").await,
            minted_for_ada(&dirs[1], "web").await,
            minted_for_ada(&dirs[2], "web").await,
        ];
        for n in 0..3 {
            assert_eq!(reads(&client(&dirs[n], "web", &tokens[n])).await, "allowed");
        }
        // The grant taken away through a: the next call of every token is refused, on
        // every node, as soon as the command answered.
        command(
            &["user", "grant", "ada", "--repo", "web", "--op", "none"],
            &dirs[0],
        );
        for n in 0..3 {
            assert_eq!(
                reads(&client(&dirs[n], "web", &tokens[n])).await,
                "none",
                "on {n}"
            );
        }
        // Tokens revoked through c: refused by every node at once.
        let written: Vec<Token> = {
            let mut written = Vec::new();
            for dir in &dirs {
                let web = Repos::One("web".to_owned());
                let env = RealEnv::new();
                let token = tokens::mint(&env, dir, "ci", &web, Op::Read, Duration::from_hours(1))
                    .await
                    .unwrap();
                written.push(token);
            }
            written
        };
        for n in 0..3 {
            assert_eq!(
                reads(&client(&dirs[n], "web", &written[n])).await,
                "allowed"
            );
        }
        let ids: Vec<String> = written
            .iter()
            .map(|token| token.ids().unwrap()[0].clone())
            .collect();
        let mut args = vec!["token", "revoke"];
        args.extend(ids.iter().map(String::as_str));
        command(&args, &dirs[2]);
        for n in 0..3 {
            let refused = reads(&client(&dirs[n], "web", &written[n])).await;
            assert_eq!(refused, "unauthenticated", "on {n}");
        }
    });
    three.stop();
}

#[test]
fn a_name_made_through_two_nodes_at_once_is_made_once() {
    let scratch = Scratch::new();
    let three = Three::start(&scratch);
    let dirs = three.dirs.clone();
    runtime().block_on(async {
        let (a, b) = (admin_of(&dirs[0]).await, admin_of(&dirs[1]).await);
        for n in 0..10 {
            let name = format!("app{n}");
            let through_a = client(&dirs[0], &name, &a);
            let through_b = client(&dirs[1], &name, &b);
            let (one, two) = tokio::join!(
                create_repo(&through_a, &name, false, &[]),
                create_repo(&through_b, &name, false, &[]),
            );
            let made: Vec<&String> = [&one, &two].into_iter().flatten().collect();
            assert_eq!(made.len(), 1, "{name}: {one:?} {two:?}");
            let refused: Vec<&Refused> = [&one, &two]
                .into_iter()
                .filter_map(|answer| answer.as_ref().err())
                .collect();
            assert_eq!(refused.len(), 1);
            assert_eq!(
                refused[0].code,
                connectrpc::ErrorCode::AlreadyExists,
                "{refused:?}"
            );
        }
        let listed = command(&["repo", "list"], &dirs[2]);
        assert_eq!(listed.lines().count(), 10, "{listed}");
    });
    three.stop();
}

/// The repositories and the trash as the node of the folder `dir` lists them.
fn state_of(dir: &Path) -> (String, Vec<String>) {
    let live = command(&["repo", "list"], dir);
    let trashed = command(&["repo", "list", "--trashed"], dir);
    let names = trashed
        .lines()
        .map(|line| line.split_whitespace().next().unwrap_or("").to_owned())
        .collect();
    (live, names)
}

#[test]
fn changes_of_a_life_through_different_nodes_at_once_end_as_one_order_of_them() {
    let scratch = Scratch::new();
    let three = Three::start(&scratch);
    let dirs = three.dirs.clone();
    runtime().block_on(async {
        let admins = [
            admin_of(&dirs[0]).await,
            admin_of(&dirs[1]).await,
            admin_of(&dirs[2]).await,
        ];
        let through = |n: usize| client(&dirs[n], "x", &admins[n]);
        for round in 0..5 {
            let name = format!("web{round}");
            let renamed = format!("www{round}");
            create_repo(&through(0), &name, false, &[]).await.unwrap();
            // A rename through b and a delete through c, at once.
            let (b, c) = (through(1), through(2));
            let (rename, delete) =
                tokio::join!(rename_repo(&b, &name, &renamed), delete_repo(&c, &name),);
            let (live, trashed) = state_of(&dirs[0]);
            let live: Vec<&str> = live.lines().collect();
            match (&rename, &delete) {
                // Renamed first: the delete found it by its old name, and trashed it.
                (Ok(()), Ok(_)) => {
                    assert!(!live.contains(&renamed.as_str()), "{live:?}");
                    assert!(trashed.contains(&renamed), "{trashed:?}");
                }
                // Deleted first: the rename found nothing live of that name.
                (Err(refused), Ok(_)) => {
                    assert_eq!(refused.code, connectrpc::ErrorCode::NotFound, "{refused:?}");
                    assert!(trashed.contains(&name), "{trashed:?}");
                }
                other => panic!("no order gives {other:?}"),
            }
            // Every node lists the same.
            for dir in &dirs[1..] {
                assert_eq!(state_of(dir), state_of(&dirs[0]));
            }
            // Restored through a, then renamed back through c.
            let in_trash = if rename.is_ok() { &renamed } else { &name };
            restore_repo(&through(0), in_trash).await.unwrap();
            if rename.is_ok() {
                rename_repo(&through(2), &renamed, &name).await.unwrap();
            }
            assert_eq!(reads(&client(&dirs[1], &name, &admins[1])).await, "allowed");
        }
    });
    three.stop();
}

#[test]
fn a_node_cut_off_refuses_calls_once_its_lease_ends_and_serves_again_once_back() {
    let scratch = Scratch::new();
    let three = Three::start(&scratch);
    let dirs = three.dirs.clone();
    runtime().block_on(async {
        command(&["repo", "create", "web"], &dirs[0]);
        let c = admin_of(&dirs[2]).await;
        let through_c = client(&dirs[2], "web", &c);
        assert_eq!(reads(&through_c).await, "allowed");
        // a and b stopped: c reaches no directory, and refuses once its lease ends.
        three.pause(0, true);
        three.pause(1, true);
        let cut = Instant::now();
        let refused = loop {
            if reads(&through_c).await == "unavailable" {
                break cut.elapsed();
            }
            assert!(cut.elapsed() < Duration::from_secs(20), "never refused");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        three.pause(0, false);
        three.pause(1, false);
        // No refusal before the lease of 2 s could end.
        assert!(
            refused >= Duration::from_secs(1),
            "refused after {refused:?}"
        );
        let back = Instant::now();
        loop {
            if reads(&through_c).await == "allowed" {
                break;
            }
            assert!(
                back.elapsed() < Duration::from_secs(20),
                "never served again"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    three.stop();
}

#[test]
fn a_command_on_a_node_whose_server_is_down_is_refused_and_another_node_takes_it() {
    let scratch = Scratch::new();
    let mut three = Three::start(&scratch);
    let dirs = three.dirs.clone();
    three.kill(1);
    let b = dirs[1].to_str().unwrap();
    for args in [
        &["user", "add", "bob", "--dir", b][..],
        &["user", "list", "--dir", b],
        &["repo", "create", "web", "--dir", b],
        &["repo", "list", "--dir", b],
        &["token", "revoke", "00ff", "--dir", b],
    ] {
        let refused = urdd(args);
        assert!(!refused.status.success(), "{args:?}: {refused:?}");
        let said = String::from_utf8_lossy(&refused.stderr);
        assert!(
            said.contains("no server runs on") && said.contains("a node of a cluster"),
            "{args:?}: {said}"
        );
    }
    // The folder is as it was: no directory of its own was made there.
    assert!(common::read_file(&dirs[1].join("imported")).is_err());
    // Through a node that runs, the command holds.
    command(&["user", "add", "bob"], &dirs[2]);
    let listed = command(&["user", "list"], &dirs[0]);
    assert!(listed.lines().any(|line| line == "bob"), "{listed}");
    three.stop();
}
