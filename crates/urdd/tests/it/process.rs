//! The program itself: `urdd init`, `urdd repo create` on the folder, `urdd serve`, `urdd
//! repo list` through the server, and a stop on SIGTERM that lets the server end cleanly;
//! `urdd key public`, `urdd token mint`, of an operation or of the mint right, and the list
//! of revoked tokens read again on SIGHUP.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "these tests run the program, and signal it by the id of the process they started"
)]

use crate::common;

use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use common::{Scratch, raw, read_file, run, write_file};
use urd_auth::{Call, Op, PublicKey, Target, Token, Verifier};
use urd_engine::{Error, RepoApi, Transport, TransportKind};
use urd_env::{Env, Fs, RealEnv};
use urd_rpc::RemoteClient;

/// The program, with `args`, to its end.
fn urdd(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_urdd"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// The port of the repositories of the server of `dir`, once the server says it serves.
fn serving_port(dir: &Path, server: &mut Child) -> u16 {
    for _ in 0..1000 {
        assert!(
            server.try_wait().unwrap().is_none(),
            "the server ended before it served"
        );
        if let Ok(text) = read_file(&dir.join("serving")) {
            let text = String::from_utf8(text).unwrap();
            if let Some(port) = text
                .lines()
                .find_map(|line| line.strip_prefix("listen = "))
                .and_then(|value| value.trim_matches('"').rsplit(':').next())
                .and_then(|port| port.parse().ok())
            {
                return port;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the server never said it served");
}

/// Sends SIGTERM to `child`, a process this test started, and waits for its end.
fn terminate(child: Child) -> Output {
    signal(&child, "-TERM");
    child.wait_with_output().unwrap()
}

/// Sends the signal `which` to `child`, a process this test started.
fn signal(child: &Child, which: &str) {
    let pid = child.id().to_string();
    let sent = Command::new("kill").args([which, &pid]).status().unwrap();
    assert!(sent.success());
}

/// The kind of the failure of `result`, if it failed on its way.
fn kind<T>(result: &Result<T, Error>) -> Option<TransportKind> {
    match result {
        Err(Error::Transport(Transport { kind, .. })) => Some(*kind),
        _ => None,
    }
}

/// A data folder made by the program in `scratch`, on ports of the loopback the system
/// picks, with the repository `mono`.
fn made(scratch: &Scratch) -> std::path::PathBuf {
    let dir = scratch.dir.join("data");
    let dir_arg = dir.to_str().unwrap();
    let made = urdd(&[
        "init",
        dir_arg,
        "--listen",
        "127.0.0.1:0",
        "--admin",
        "127.0.0.1:0",
    ]);
    assert!(made.status.success(), "{made:?}");
    let created = urdd(&["repo", "create", "mono", "--dir", dir_arg]);
    assert!(created.status.success(), "{created:?}");
    dir
}

#[test]
fn the_program_serves_a_folder_and_stops_on_sigterm() {
    let scratch = Scratch::new();
    let dir = scratch.dir.join("data");
    let dir_arg = dir.to_str().unwrap();
    let made = urdd(&[
        "init",
        dir_arg,
        "--listen",
        "127.0.0.1:0",
        "--admin",
        "127.0.0.1:0",
    ]);
    assert!(made.status.success(), "{made:?}");
    let created = urdd(&["repo", "create", "mono", "--dir", dir_arg]);
    assert!(created.status.success(), "{created:?}");
    assert!(String::from_utf8_lossy(&created.stdout).contains("mono"));

    let mut server = Command::new(env!("CARGO_BIN_EXE_urdd"))
        .args(["serve", dir_arg])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let port = serving_port(&dir, &mut server);
    let health = run(raw(
        port,
        b"GET /healthz HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n",
        Duration::from_secs(10),
    ));
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    // Through the server, which makes it at once.
    let created = urdd(&["repo", "create", "team/web", "--dir", dir_arg]);
    assert!(created.status.success(), "{created:?}");
    let listed = urdd(&["repo", "list", "--dir", dir_arg]);
    assert!(listed.status.success(), "{listed:?}");
    assert_eq!(String::from_utf8_lossy(&listed.stdout), "mono\nteam/web\n");
    // A second server of the folder is refused.
    let second = urdd(&["serve", dir_arg]);
    assert!(!second.status.success());
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("urdd:"),
        "{second:?}"
    );

    let stopped = terminate(server);
    let log = String::from_utf8_lossy(&stopped.stderr);
    assert!(stopped.status.success(), "{stopped:?}\n{log}");
    assert!(log.contains("stopped"), "{log}");
    assert!(
        RealEnv::new().fs().metadata(&dir.join("serving")).is_err(),
        "the server left its address behind"
    );
    // Once it stopped, the commands work on the folder.
    let listed = urdd(&["repo", "list", "--dir", dir_arg]);
    assert_eq!(String::from_utf8_lossy(&listed.stdout), "mono\nteam/web\n");
}

#[test]
fn the_program_refuses_plain_http_to_the_network() {
    let scratch = Scratch::new();
    let dir = scratch.dir.join("data");
    let dir_arg = dir.to_str().unwrap();
    let made = urdd(&["init", dir_arg, "--listen", "0.0.0.0:0"]);
    assert!(made.status.success(), "{made:?}");
    let refused = urdd(&["serve", dir_arg]);
    assert_eq!(refused.status.code(), Some(1));
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(error.contains("--insecure-plain"), "{error}");
}

#[test]
fn the_program_mints_tokens_and_reads_the_revoked_ones_again_on_sighup() {
    let scratch = Scratch::new();
    let dir = made(&scratch);
    let dir_arg = dir.to_str().unwrap();
    let public = urdd(&["key", "public", "--dir", dir_arg]);
    assert!(public.status.success(), "{public:?}");
    let public: PublicKey = String::from_utf8(public.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        public,
        run(urdd::tokens::public_key(&RealEnv::new(), &dir)).unwrap()
    );

    let mint = |op: &str, ttl: &str| {
        urdd(&[
            "token", "mint", "--user", "ada", "--repo", "mono", "--op", op, "--ttl", ttl, "--dir",
            dir_arg,
        ])
    };
    for (op, ttl) in [
        ("delete", "1h"),
        ("read", "0s"),
        ("read", "1y"),
        ("read", ""),
    ] {
        let refused = mint(op, ttl);
        assert!(!refused.status.success(), "{op} {ttl}: {refused:?}");
        assert!(refused.stdout.is_empty(), "{op} {ttl}: {refused:?}");
    }
    let minted = mint("read", "1h");
    assert!(minted.status.success(), "{minted:?}");
    let token: Token = String::from_utf8(minted.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // The id, on standard error, revokes it.
    let said = String::from_utf8(minted.stderr).unwrap();
    let id = token.ids().unwrap().remove(0);
    assert!(said.contains(&id), "{said}");

    let mut server = Command::new(env!("CARGO_BIN_EXE_urdd"))
        .args(["serve", dir_arg])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let port = serving_port(&dir, &mut server);
    let client = RemoteClient::new(&RealEnv::new(), &format!("http://127.0.0.1:{port}/mono"))
        .unwrap()
        .with_token(&token);
    run(async {
        client.has_contents(&[]).await.unwrap();
        assert_eq!(
            kind(&client.put_contents(vec![b"x".to_vec()]).await),
            Some(TransportKind::Denied)
        );
    });
    let mut listed = read_file(&dir.join("revoked")).unwrap();
    listed.extend_from_slice(format!("{id}\n").as_bytes());
    write_file(&dir.join("revoked"), &listed);
    // Not until the server reads the list again; then from its next call, which comes once
    // the server has handled the signal.
    run(async { client.has_contents(&[]).await.unwrap() });
    signal(&server, "-HUP");
    let refused = run(async {
        for _ in 0..1000 {
            let answer = kind(&client.has_contents(&[]).await);
            if answer.is_some() {
                return answer;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        None
    });
    assert_eq!(refused, Some(TransportKind::Unauthenticated));

    let stopped = terminate(server);
    let log = String::from_utf8_lossy(&stopped.stderr);
    assert!(stopped.status.success(), "{stopped:?}\n{log}");
    assert!(log.contains("read the revoked tokens again"), "{log}");
}

#[test]
fn the_program_mints_a_token_of_the_mint_right_of_named_repositories() {
    let scratch = Scratch::new();
    let dir = made(&scratch);
    let dir_arg = dir.to_str().unwrap();
    let mint = |op: &str, repos: &[&str]| {
        let mut args = vec!["token", "mint", "--user", "forge", "--op", op];
        for repo in repos {
            args.extend(["--repo", repo]);
        }
        args.extend(["--ttl", "1h", "--dir", dir_arg]);
        urdd(&args)
    };
    let env = RealEnv::new();
    let verifier = Verifier::new(run(urdd::tokens::public_key(&env, &dir)).unwrap());
    // A repository no one made is refused: a token names a repository by its id.
    let unknown = mint("mint", &["mono", "docs"]);
    assert!(!unknown.status.success(), "{unknown:?}");
    let said = String::from_utf8(unknown.stderr).unwrap();
    assert!(said.contains("no repository is named \"docs\""), "{said}");
    let created = urdd(&["repo", "create", "docs", "--dir", dir_arg]);
    assert!(created.status.success(), "{created:?}");
    let minted = mint("mint", &["mono", "docs"]);
    assert!(minted.status.success(), "{minted:?}");
    let registry = run(urdd::registry::Registry::load(&env, &dir)).unwrap();
    let token: Token = String::from_utf8(minted.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let said = String::from_utf8(minted.stderr).unwrap();
    assert!(said.contains(&token.ids().unwrap()[0]), "{said}");
    let token = token.as_str();
    for repo in ["mono", "docs"] {
        let mut id = String::new();
        let target = common::found(&registry, Target::Repo(repo), &mut id);
        verifier.check_mint(token, target, env.now()).unwrap();
        let read = Call {
            target,
            op: Op::Read,
        };
        assert!(verifier.check(token, &read, env.now()).is_err());
    }
    assert!(
        verifier
            .check_mint(token, Target::Repo("web"), env.now())
            .is_err()
    );
    // Of every repository, if the admin mints it so.
    let every = mint("mint", &["*"]);
    assert!(every.status.success(), "{every:?}");
    // An operation reaches one repository; a mint right one or more; the create right
    // none; nothing else is minted.
    for (op, repos) in [
        ("read", &["mono", "docs"][..]),
        ("write", &[]),
        ("mint", &[]),
        ("mints", &["mono"]),
        ("users", &[]),
        ("create", &["mono"]),
        ("write", &["+created"]),
    ] {
        let refused = mint(op, repos);
        assert!(!refused.status.success(), "{op} {repos:?}: {refused:?}");
        assert!(refused.stdout.is_empty(), "{op} {repos:?}: {refused:?}");
    }
    let refused = mint("read", &["mono", "docs"]);
    let said = String::from_utf8(refused.stderr).unwrap();
    assert!(said.contains("give one --repo"), "{said}");
}

#[test]
fn the_program_mints_one_token_of_the_rights_of_a_service_that_makes_repositories() {
    let scratch = Scratch::new();
    let dir = made(&scratch);
    let minted = urdd(&[
        "token",
        "mint",
        "--user",
        "forge",
        "--op",
        "create",
        "--op",
        "read",
        "--op",
        "users",
        "--op",
        "mint",
        "--repo",
        "+created",
        "--ttl",
        "1h",
        "--dir",
        dir.to_str().unwrap(),
    ]);
    assert!(minted.status.success(), "{minted:?}");
    let token: Token = String::from_utf8(minted.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let env = RealEnv::new();
    let verifier = Verifier::new(run(urdd::tokens::public_key(&env, &dir)).unwrap());
    let token = token.as_str();
    verifier.check_create(token, env.now()).unwrap();
    let (_, managed) = verifier.users_of(token, env.now()).unwrap();
    assert_eq!(managed, [urd_auth::Repos::Created]);
    // What it made reaches no repository of another's, nor the server.
    let read = Call {
        target: Target::Repo("mono"),
        op: Op::Read,
    };
    assert!(verifier.check(token, &read, env.now()).is_err());
    let admin = Call {
        target: Target::Server,
        op: Op::Admin,
    };
    assert!(verifier.check(token, &admin, env.now()).is_err());
    // The create right alone, which reaches no repository.
    let alone = urdd(&[
        "token",
        "mint",
        "--user",
        "maker",
        "--op",
        "create",
        "--ttl",
        "1h",
        "--dir",
        dir.to_str().unwrap(),
    ]);
    assert!(alone.status.success(), "{alone:?}");
}
