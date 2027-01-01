//! Rights read at each call, through a real server: a token of a sign-in or of a mint
//! allows what its user may do at the call, within the key's scope and cap or what the mint
//! asked; a grant taken away refuses the next call of a token held from before, a grant
//! given lets the same token through, a key or a user taken away refuses its tokens; a
//! change by hand to a user's file holds within seconds; a token's narrowings still narrow;
//! and a token of written rights, as those made before, keeps them until it expires.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use common::keys::TestKey;
use common::signin::{failure, grant, mint, remove_key, sign_in};
use common::{Running, folder_with, run};
use urd_auth::{Narrowing, Op, Repos, Rights, Token};
use urd_engine::{Error, RepoApi, TransportKind};
use urd_env::{Env as _, Fs as _, RealEnv};
use urd_proto::auth::v1 as pa;
use urd_rpc::RemoteClient;
use urdd::users::{self, Access};
use urdd::{Config, folder, tokens};

fn scope(repos: &[&str]) -> BTreeSet<String> {
    repos.iter().map(|repo| (*repo).to_owned()).collect()
}

/// The most a client's token does on its repository now, as a word: `write`, `read`,
/// `none`, or `unauthenticated: ` and why.
async fn most(client: &RemoteClient) -> String {
    let words = |result: Result<(), Error>| match result {
        Ok(()) => None,
        Err(error) => match failure(Err::<(), _>(error)) {
            (TransportKind::Denied | TransportKind::NoRepository, _) => Some("none".to_owned()),
            (TransportKind::Unauthenticated, why) => Some(format!("unauthenticated: {why}")),
            (kind, why) => panic!("{kind:?}: {why}"),
        },
    };
    let wrote = client.put_contents(vec![b"probe".to_vec()]).await.map(drop);
    match words(wrote) {
        None => "write".to_owned(),
        Some(refused) if refused.starts_with("unauthenticated") => refused,
        Some(_) => match words(client.caller().await.map(drop)) {
            None => "read".to_owned(),
            Some(refused) => refused,
        },
    }
}

/// Waits until the most `client`'s token does is `wanted`, for 10 seconds at most: what a
/// server takes to see a change by hand. Panics past them.
async fn becomes(client: &RemoteClient, wanted: &str) -> Duration {
    let begun = tokio::time::Instant::now();
    loop {
        let now = most(client).await;
        if now.starts_with(wanted) {
            return begun.elapsed();
        }
        assert!(
            begun.elapsed() < Duration::from_secs(10),
            "still {now:?}, not {wanted:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A served folder with `mono` and `docs`, taking sign-ins, and ada, who writes `mono` and
/// signs in with `laptop` (every repository) and `ci` (`mono`, at most `read`).
async fn served() -> (common::Scratch, std::path::PathBuf, Running) {
    let (scratch, dir) = folder_with(&Config::default(), &["mono", "docs"]).await;
    let env = RealEnv::new();
    users::add(&env, &dir, "ada", "urdd").await.unwrap();
    users::grant(&env, &dir, "ada", "mono", Access::Op(Op::Write), "urdd")
        .await
        .unwrap();
    for (key, repos, cap) in [
        (laptop(), &["*"][..], None),
        (ci(), &["mono"], Some(Op::Read)),
    ] {
        users::add_key(&env, &dir, "ada", &key.line(), scope(repos), cap, "urdd")
            .await
            .unwrap();
    }
    let running = Running::start_known(&dir).await;
    (scratch, dir, running)
}

fn laptop() -> TestKey {
    TestKey::new(1, "ada@laptop")
}

fn ci() -> TestKey {
    TestKey::new(2, "ada@ci")
}

/// The token of a sign-in of ada with `key`.
async fn signed_in(running: &Running, key: &TestKey) -> Token {
    let signed = sign_in(&running.bare_client("mono"), "ada", key)
        .await
        .unwrap();
    signed.token.parse().unwrap()
}

/// A client of the repository `repo` with `token`.
fn as_token(running: &Running, repo: &str, token: &Token) -> RemoteClient {
    running.bare_client(repo).with_token(token)
}

#[test]
fn a_grant_taken_away_refuses_the_next_call_of_a_token_held_from_before() {
    run(async {
        let (_scratch, _dir, running) = served().await;
        let token = signed_in(&running, &laptop()).await;
        let ada = as_token(&running, "mono", &token);
        assert_eq!(most(&ada).await, "write");
        let admin = running.client("mono");
        grant(&admin, "ada", "mono", "read").await.unwrap();
        assert_eq!(most(&ada).await, "read");
        grant(&admin, "ada", "mono", "none").await.unwrap();
        assert_eq!(most(&ada).await, "none");
        // Given back, the same token writes again.
        grant(&admin, "ada", "mono", "write").await.unwrap();
        assert_eq!(most(&ada).await, "write");
    });
}

#[test]
fn a_grant_given_lets_the_same_token_through_at_the_next_call() {
    run(async {
        let (_scratch, _dir, running) = served().await;
        let token = signed_in(&running, &laptop()).await;
        let docs = as_token(&running, "docs", &token);
        assert_eq!(most(&docs).await, "none");
        let admin = running.client("mono");
        grant(&admin, "ada", "docs", "read").await.unwrap();
        assert_eq!(most(&docs).await, "read");
        // On every repository: a repository made after reaches it too.
        grant(&admin, "ada", "*", "write").await.unwrap();
        running.admin().create("later").await.unwrap();
        let later = as_token(&running, "later", &token);
        assert_eq!(most(&later).await, "write");
    });
}

#[test]
fn a_key_taken_away_refuses_its_tokens_and_no_other() {
    run(async {
        let (_scratch, _dir, running) = served().await;
        let from_laptop = as_token(&running, "mono", &signed_in(&running, &laptop()).await);
        let from_ci = as_token(&running, "mono", &signed_in(&running, &ci()).await);
        assert_eq!(most(&from_ci).await, "read");
        let admin = running.client("mono");
        remove_key(&admin, "ada", &ci().fingerprint())
            .await
            .unwrap();
        let refused = most(&from_ci).await;
        assert!(
            refused.starts_with("unauthenticated") && refused.contains(&ci().fingerprint()),
            "{refused}"
        );
        assert_eq!(most(&from_laptop).await, "write");
    });
}

#[test]
fn the_scope_and_the_cap_of_a_key_bound_its_tokens_at_each_call() {
    run(async {
        let (_scratch, _dir, running) = served().await;
        let token = signed_in(&running, &ci()).await;
        let admin = running.client("mono");
        // Its cap: ada writes `mono`, and administers it now; the key reads.
        assert_eq!(most(&as_token(&running, "mono", &token)).await, "read");
        grant(&admin, "ada", "mono", "admin").await.unwrap();
        assert_eq!(most(&as_token(&running, "mono", &token)).await, "read");
        // Its scope: ada reads `docs` now; the key does not reach it.
        grant(&admin, "ada", "docs", "read").await.unwrap();
        assert_eq!(most(&as_token(&running, "docs", &token)).await, "none");
    });
}

#[test]
fn a_change_by_hand_holds_within_seconds() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let env = RealEnv::new();
        let token = signed_in(&running, &laptop()).await;
        let ada = as_token(&running, "mono", &token);
        assert_eq!(most(&ada).await, "write");
        // A command of the program, with no server.
        users::grant(&env, &dir, "ada", "mono", Access::Op(Op::Read), "urdd")
            .await
            .unwrap();
        let seen = becomes(&ada, "read").await;
        assert!(seen < Duration::from_secs(5), "{seen:?}");
        // A file broken by hand: nothing is allowed until it reads again.
        let file = dir.join(users::USERS_DIR).join("ada.toml");
        let good = common::read_file(&file).unwrap();
        common::write_file(&file, b"[grants]\nmono = \"everything\"\n");
        becomes(&ada, "unauthenticated").await;
        common::write_file(&file, &good);
        becomes(&ada, "read").await;
        // A user's file removed: the user is gone.
        env.fs().remove_file(&file).unwrap();
        let gone = becomes(&ada, "unauthenticated").await;
        assert!(gone < Duration::from_secs(5), "{gone:?}");
    });
}

#[test]
fn a_change_by_hand_holds_at_once_for_the_next_sign_in() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let env = RealEnv::new();
        let phone = TestKey::new(3, "ada@phone");
        users::add_key(
            &env,
            &dir,
            "ada",
            &phone.line(),
            scope(&["*"]),
            None,
            "urdd",
        )
        .await
        .unwrap();
        // Signed in at once, its token is good at once.
        let token = signed_in(&running, &phone).await;
        assert_eq!(most(&as_token(&running, "mono", &token)).await, "write");
    });
}

/// A token of the mint right of `mono` for the forge, and the forge's client.
async fn forge(dir: &Path, running: &Running) -> RemoteClient {
    let mono = Repos::One("mono".to_owned());
    let forge = tokens::mint_right(
        &RealEnv::new(),
        dir,
        "forge",
        &[mono],
        Duration::from_hours(1),
    )
    .await
    .unwrap();
    running.bare_client("mono").with_token(&forge)
}

/// The token minted at the call of `forge` for ada, of `mono` and `docs`, allowing `op`.
async fn minted(forge: &RemoteClient, op: &str) -> Token {
    let request = pa::MintRequest {
        user: "ada".to_owned(),
        repositories: vec!["mono".to_owned(), "docs".to_owned()],
        op: op.to_owned(),
        ..Default::default()
    };
    mint(forge, request).await.unwrap().token.parse().unwrap()
}

#[test]
fn a_minted_token_never_holds_more_than_its_user_holds_at_the_call() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let forge = forge(&dir, &running).await;
        let token = minted(&forge, "write").await;
        let ada = as_token(&running, "mono", &token);
        assert_eq!(most(&ada).await, "write");
        let admin = running.client("mono");
        grant(&admin, "ada", "mono", "read").await.unwrap();
        assert_eq!(most(&ada).await, "read");
        grant(&admin, "ada", "mono", "none").await.unwrap();
        assert_eq!(most(&ada).await, "none");
        // Made an admin, ada's token still writes at most, as it was asked.
        grant(&admin, "ada", "mono", "admin").await.unwrap();
        assert_eq!(most(&ada).await, "write");
        // And reaches no repository its mint right did not cover, whatever ada may do.
        grant(&admin, "ada", "docs", "write").await.unwrap();
        assert_eq!(most(&as_token(&running, "docs", &token)).await, "none");
        // A token minted to read reads.
        let reads = as_token(&running, "mono", &minted(&forge, "read").await);
        assert_eq!(most(&reads).await, "read");
        // Ada gone, it is refused.
        let file = dir.join(users::USERS_DIR).join("ada.toml");
        RealEnv::new().fs().remove_file(&file).unwrap();
        becomes(&ada, "unauthenticated").await;
    });
}

#[test]
fn a_narrowed_token_holds_less_than_its_user() {
    run(async {
        let (_scratch, _dir, running) = served().await;
        let token = signed_in(&running, &laptop()).await;
        let narrowed = token
            .narrow(&RealEnv::new(), &[Narrowing::AtMost(Op::Read)])
            .unwrap();
        let ada = as_token(&running, "mono", &narrowed);
        assert_eq!(most(&ada).await, "read");
        // Taken away from the user, it is taken from the narrowed token too.
        grant(&running.client("mono"), "ada", "mono", "none")
            .await
            .unwrap();
        assert_eq!(most(&ada).await, "none");
    });
}

#[test]
fn a_token_of_written_rights_keeps_them_until_it_expires() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let env = RealEnv::new();
        // As a sign-in made them before rights were read at each call.
        let written = folder::read_key(&env, &dir)
            .await
            .unwrap()
            .mint_rights(
                &env,
                &Rights {
                    user: "ada".to_owned(),
                    grants: vec![(Repos::One("mono".to_owned()), Op::Write)],
                    users: vec![],
                    mint: vec![],
                    manage: Vec::new(),
                    create: false,
                    by: None,
                    expires: env.now() + Duration::from_hours(1),
                },
            )
            .unwrap();
        let ada = as_token(&running, "mono", &written);
        grant(&running.client("mono"), "ada", "mono", "none")
            .await
            .unwrap();
        assert_eq!(most(&ada).await, "write");
    });
}
