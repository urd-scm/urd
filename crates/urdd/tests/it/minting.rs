//! Tokens a server mints for a user at the call of a service that acts for people: through
//! a real server, a token of the mint right has a token minted for bob, with which bob
//! approves and lands as himself, within his grants; the server refuses what it may not
//! mint, says why, and logs nothing of a token; revoking the token of the mint right
//! revokes what it had minted; and a minted token lasts 15 minutes at most by the server's
//! clock.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::signin::{failure, mint as mint_with};
use common::{Running, commit, encoded, folder_with, run, write_file};
use tokio::sync::oneshot;
use urd_auth::{Op, Repos, Token};
use urd_engine::{
    About, AttestationKind, Error, LandRequest, RefName, RefRules, Refusal, RepoApi, TransportKind,
    WorkspaceName,
};
use urd_env::{Boot, Env, Listener as _, Net as _, RealEnv};
use urd_proto::auth::v1 as pa;
use urd_rpc::RemoteClient;
use urdd::users::{self, Access};
use urdd::{Config, Options, Server, folder, tokens};

fn mono() -> Repos {
    Repos::One("mono".to_owned())
}

/// `Tokens/Mint` of a token for `user`, of `repositories`, allowing `op`, for `ttl` seconds
/// (0 for the default), asked by the token of `client`.
async fn mint(
    client: &RemoteClient,
    user: &str,
    repositories: &[&str],
    op: &str,
    ttl: u32,
) -> Result<pa::MintResponse, Error> {
    let request = pa::MintRequest {
        user: user.to_owned(),
        repositories: repositories.iter().map(|repo| (*repo).to_owned()).collect(),
        op: op.to_owned(),
        ttl_seconds: ttl,
        ..Default::default()
    };
    mint_with(client, request).await
}

/// The token of an answer of a mint.
fn token_of(answer: &pa::MintResponse) -> Token {
    answer.token.parse().unwrap()
}

/// What an answer of a mint says the token allows, as `repo:op`.
fn grants_of(answer: &pa::MintResponse) -> Vec<String> {
    answer
        .grants
        .iter()
        .map(|grant| format!("{}:{}", grant.repo, grant.op))
        .collect()
}

/// Makes the users of the folder `dir`: `bob` and `ada` write `mono`, `rita` reads it,
/// `docs` is everyone's to read; and an admin who administers everything.
async fn people(dir: &Path) {
    let env = RealEnv::new();
    for (user, grants) in [
        ("bob", &[("mono", Op::Write)][..]),
        ("ada", &[("mono", Op::Write)]),
        ("rita", &[("mono", Op::Read), ("*", Op::Read)]),
        ("root", &[("*", Op::Admin)]),
    ] {
        users::add(&env, dir, user, users::PROGRAM).await.unwrap();
        for (repo, op) in grants {
            users::grant(&env, dir, user, repo, Access::Op(*op), users::PROGRAM)
                .await
                .unwrap();
        }
    }
    users::grant(&env, dir, "root", "*", Access::Users, users::PROGRAM)
        .await
        .unwrap();
}

/// A served folder with `mono` and `docs`, its people, and a token of the mint right of
/// `mono`, for an hour.
async fn served() -> (common::Scratch, std::path::PathBuf, Running, Token) {
    let (scratch, dir) = folder_with(&Config::default(), &["mono", "docs"]).await;
    people(&dir).await;
    let running = Running::start(&dir).await;
    let forge = tokens::mint_right(
        &RealEnv::new(),
        &dir,
        "forge",
        &[mono()],
        Duration::from_hours(1),
    )
    .await
    .unwrap();
    (scratch, dir, running, forge)
}

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// Makes a workspace `name` from `base` with `client`, and a changeset on it: the land of
/// it onto `main`.
async fn work(client: &RemoteClient, name: &str, base: urd_types::id::ChangesetId) -> LandRequest {
    let workspace = WorkspaceName::new(name.to_owned()).unwrap();
    let made = client
        .make_workspace(&workspace, Some(base), None)
        .await
        .unwrap();
    let bytes = name.as_bytes().to_vec();
    client.put_contents(vec![bytes.clone()]).await.unwrap();
    let (changeset, _) = encoded(&common::changeset(
        &[base],
        &format!("{name}.txt"),
        &bytes,
        9,
    ));
    let created = client
        .create_changesets(&workspace, vec![changeset], made.version)
        .await
        .unwrap();
    LandRequest {
        workspace,
        expected: created.version,
        onto: main_ref(),
        squash: false,
        message: None,
        agent: None,
    }
}

#[test]
fn a_forge_has_a_token_minted_for_bob_who_approves_and_lands_as_himself() {
    run(async {
        let (_scratch, _dir, running, forge) = served().await;
        let admin = running.client("mono");
        let (head, _) = commit(&admin, None, 1, "a.txt", b"one\n", 1).await;
        admin
            .make_ref(&main_ref(), head, RefRules::default())
            .await
            .unwrap();
        let forge = running.bare_client("mono").with_token(&forge);
        let before = RealEnv::new().now();
        let answer = mint(&forge, "bob", &["mono"], "write", 0).await.unwrap();
        assert_eq!(grants_of(&answer), ["mono:write"]);
        // Fifteen minutes, by the server's clock, to the second.
        let expires = UNIX_EPOCH + Duration::from_millis(answer.expires.try_into().unwrap());
        let ttl = expires.duration_since(before).unwrap();
        assert!(
            ttl <= Duration::from_mins(15) && ttl > Duration::from_mins(14),
            "{ttl:?}"
        );
        let bob = running.bare_client("mono").with_token(&token_of(&answer));
        // Bob approves: the attestation names him, as a writer.
        let approval = AttestationKind::approval();
        let made = bob
            .attest(head, About::Change, &approval, None, None, None)
            .await
            .unwrap();
        assert_eq!((made.by.as_str(), made.writer), ("bob", true));
        // Bob lands his own workspace, and not ada's: the land checks it is his.
        let request = work(&bob, "bob-work", head).await;
        bob.land(request).await.unwrap();
        let ada = mint(&forge, "ada", &["mono"], "write", 0).await.unwrap();
        let ada = running.bare_client("mono").with_token(&token_of(&ada));
        let request = work(&ada, "ada-work", head).await;
        let refused = bob.land(request).await.unwrap_err();
        assert!(
            matches!(&refused, Error::Refused(Refusal::NotOwner { owner, .. }) if owner.as_deref() == Some("ada")),
            "{refused:?}"
        );
        // Rita may only read: asked to write, her token reads, approves as a reader, and
        // neither makes a workspace nor lands.
        let rita = mint(&forge, "rita", &["mono"], "write", 0).await.unwrap();
        assert_eq!(grants_of(&rita), ["mono:read"]);
        let rita = running.bare_client("mono").with_token(&token_of(&rita));
        let made = rita
            .attest(head, About::Change, &approval, None, None, None)
            .await
            .unwrap();
        assert_eq!((made.by.as_str(), made.writer), ("rita", false));
        let workspace = WorkspaceName::new("rita-work".to_owned()).unwrap();
        let refused = rita.make_workspace(&workspace, Some(head), None).await;
        assert_eq!(failure(refused).0, TransportKind::Denied);
        // A token minted to read reads, and writes nothing.
        let reader = mint(&forge, "bob", &["mono"], "read", 0).await.unwrap();
        assert_eq!(grants_of(&reader), ["mono:read"]);
        let reader = running.bare_client("mono").with_token(&token_of(&reader));
        reader.refs(None, 10).await.unwrap();
        assert_eq!(
            failure(reader.put_contents(vec![b"x".to_vec()]).await).0,
            TransportKind::Denied
        );
        running.stop().await;
    });
}

#[test]
fn a_minted_token_holds_the_users_grants_on_what_the_forge_covers_and_nothing_more() {
    run(async {
        let (_scratch, dir, running, _) = served().await;
        let env = RealEnv::new();
        let forge = tokens::mint_right(
            &env,
            &dir,
            "forge",
            &[mono(), Repos::One("docs".to_owned())],
            Duration::from_hours(1),
        )
        .await
        .unwrap();
        let forge = running.bare_client("mono").with_token(&forge);
        // Rita reads both; bob writes mono and has no grant on docs.
        let answer = mint(&forge, "rita", &["mono", "docs"], "write", 0)
            .await
            .unwrap();
        assert_eq!(grants_of(&answer), ["docs:read", "mono:read"]);
        let answer = mint(&forge, "bob", &["docs", "mono"], "write", 0)
            .await
            .unwrap();
        assert_eq!(grants_of(&answer), ["mono:write"]);
        // An admin's token is minted to write at most, with no users right.
        let answer = mint(&forge, "root", &["mono"], "write", 0).await.unwrap();
        assert_eq!(grants_of(&answer), ["mono:write"]);
        let root = running.bare_client("mono").with_token(&token_of(&answer));
        root.refs(None, 10).await.unwrap();
        let refused = root
            .set_ref_rules(&main_ref(), RefRules::default(), 0)
            .await;
        assert_eq!(failure(refused).0, TransportKind::Denied);
        let shown =
            common::signin::list(&running.bare_client("mono").with_token(&token_of(&answer))).await;
        assert_eq!(failure(shown).0, TransportKind::Denied);
        // A minted token mints nothing.
        let again = running.bare_client("mono").with_token(&token_of(&answer));
        assert_eq!(
            failure(mint(&again, "bob", &["mono"], "read", 0).await).0,
            TransportKind::Denied
        );
        running.stop().await;
    });
}

/// The kind and the words of the refusal of a mint.
async fn refused(
    client: &RemoteClient,
    user: &str,
    repos: &[&str],
    op: &str,
    ttl: u32,
) -> (TransportKind, String) {
    failure(mint(client, user, repos, op, ttl).await)
}

#[test]
fn the_server_refuses_a_mint_it_may_not_make_and_says_why() {
    run(async {
        let (_scratch, dir, running, forge) = served().await;
        let env = RealEnv::new();
        let hour = Duration::from_hours(1);
        let client = |token: &Token| running.bare_client("mono").with_token(token);
        // No token, or one of no mint right: an admin's neither.
        let (kind, _) = refused(&running.bare_client("mono"), "bob", &["mono"], "read", 0).await;
        assert_eq!(kind, TransportKind::Unauthenticated);
        for (repos, op) in [(Repos::All, Op::Admin), (mono(), Op::Write)] {
            let token = tokens::mint(&env, &dir, "root", &repos, op, hour)
                .await
                .unwrap();
            let (kind, why) = refused(&client(&token), "bob", &["mono"], "read", 0).await;
            assert_eq!(kind, TransportKind::Denied, "{why}");
            assert!(
                why.contains("does not mint tokens for any of mono"),
                "{why}"
            );
        }
        // A mint right of other repositories.
        let docs = tokens::mint_right(&env, &dir, "forge", &[Repos::One("docs".to_owned())], hour)
            .await
            .unwrap();
        let (kind, why) = refused(&client(&docs), "bob", &["mono"], "read", 0).await;
        assert_eq!(kind, TransportKind::Denied, "{why}");
        // No such user, or no grant there, in that order, after the mint right.
        let forge = client(&forge);
        let (kind, why) = refused(&forge, "nobody", &["mono"], "read", 0).await;
        assert_eq!(kind, TransportKind::Denied);
        assert!(why.contains("there is no user nobody"), "{why}");
        let (_, why) = refused(&client(&docs), "nobody", &["mono"], "read", 0).await;
        assert!(why.contains("does not mint tokens"), "{why}");
        users::add(&env, &dir, "eve", users::PROGRAM).await.unwrap();
        users::grant(
            &env,
            &dir,
            "eve",
            "docs",
            Access::Op(Op::Write),
            users::PROGRAM,
        )
        .await
        .unwrap();
        let (kind, why) = refused(&forge, "eve", &["mono"], "read", 0).await;
        assert_eq!(kind, TransportKind::Denied);
        assert!(
            why.contains("the user eve has no grant on any of mono"),
            "{why}"
        );
        // A request that does not read.
        for (user, repos, op, ttl, words) in [
            ("bob", &["mono"][..], "admin", 0, "op"),
            ("bob", &["mono"], "mint", 0, "op"),
            ("bob", &["mono"], "users", 0, "op"),
            ("bob", &["mono"], "write", 901, "ttl_seconds"),
            ("bob", &[], "read", 0, "1 to 64 repositories"),
            ("bob", &["*"], "read", 0, "repositories"),
            ("bob", &["Mono"], "read", 0, "repositories"),
            ("Bob", &["mono"], "read", 0, "user's name"),
        ] {
            let (kind, why) = refused(&forge, user, repos, op, ttl).await;
            assert_eq!(kind, TransportKind::Rejected, "{op} {ttl} {repos:?}: {why}");
            assert!(why.contains(words), "{why}");
        }
        let many: Vec<String> = (0..65).map(|n| format!("r{n}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(
            refused(&forge, "bob", &many, "read", 0).await.0,
            TransportKind::Rejected
        );
        // An agent named in another form.
        let request = pa::MintRequest {
            user: "bob".to_owned(),
            repositories: vec!["mono".to_owned()],
            op: "read".to_owned(),
            agent: pa::Agent {
                model: "acme,large".to_owned(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        let (kind, why) = failure(mint_with(&forge, request).await);
        assert_eq!(kind, TransportKind::Rejected);
        assert!(why.contains("agent"), "{why}");
        running.stop().await;
    });
}

#[test]
fn revoking_the_token_of_the_mint_right_revokes_what_it_had_minted() {
    run(async {
        let (_scratch, dir, running, forge_token) = served().await;
        let forge = running.bare_client("mono").with_token(&forge_token);
        let answer = mint(&forge, "bob", &["mono"], "write", 0).await.unwrap();
        let bob = running.bare_client("mono").with_token(&token_of(&answer));
        bob.refs(None, 10).await.unwrap();
        let id = &forge_token.ids().unwrap()[0];
        write_file(
            &dir.join(folder::REVOKED_FILE),
            format!("{id} # the forge\n").as_bytes(),
        );
        assert_eq!(running.revocations.reload().await.unwrap(), 1);
        let refused = bob.refs(None, 10).await;
        let (kind, why) = failure(refused);
        assert_eq!(kind, TransportKind::Unauthenticated);
        assert!(why.contains("revoked"), "{why}");
        let (kind, _) = refused_now(&forge).await;
        assert_eq!(kind, TransportKind::Unauthenticated);
        running.stop().await;
    });
}

async fn refused_now(forge: &RemoteClient) -> (TransportKind, String) {
    refused(forge, "bob", &["mono"], "read", 0).await
}

/// An environment whose clock a test sets.
#[derive(Clone)]
struct Clock {
    real: RealEnv,
    now: Arc<Mutex<SystemTime>>,
}

impl Clock {
    fn at(now: SystemTime) -> Self {
        Self {
            real: RealEnv::new(),
            now: Arc::new(Mutex::new(now)),
        }
    }

    fn set(&self, now: SystemTime) {
        *self.now.lock().unwrap() = now;
    }
}

impl Env for Clock {
    type Fs = <RealEnv as Env>::Fs;
    type Net = <RealEnv as Env>::Net;

    fn now(&self) -> SystemTime {
        *self.now.lock().unwrap()
    }

    fn fill_random(&self, buf: &mut [u8]) -> io::Result<()> {
        self.real.fill_random(buf)
    }

    fn fs(&self) -> &Self::Fs {
        self.real.fs()
    }

    fn net(&self) -> &Self::Net {
        self.real.net()
    }

    fn boot(&self) -> io::Result<Boot> {
        self.real.boot()
    }

    fn blocking<T, F>(&self, work: F) -> impl Future<Output = T> + Send
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.real.blocking(work)
    }
}

#[test]
fn a_minted_token_lasts_fifteen_minutes_at_most_by_the_servers_clock() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        people(&dir).await;
        let start = UNIX_EPOCH + Duration::from_secs(1_900_000_000);
        let clock = Clock::at(start);
        let forge = tokens::mint_right(&clock, &dir, "forge", &[mono()], Duration::from_hours(24))
            .await
            .unwrap();
        let server = Server::open(clock.clone(), &dir, Options::default())
            .await
            .unwrap();
        let listener = clock.net().bind(0).await.unwrap();
        let admin = clock.net().bind(0).await.unwrap();
        let url = format!("http://127.0.0.1:{}/mono", listener.local_port().unwrap());
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(server.run(listener, admin, async move {
            drop(stopped.await);
        }));
        let client = |token: &Token| {
            RemoteClient::new(&RealEnv::new(), &url)
                .unwrap()
                .with_token(token)
        };
        let forge = client(&forge);
        // The default: fifteen minutes, good to their last second.
        let answer = mint(&forge, "bob", &["mono"], "read", 0).await.unwrap();
        let fifteen = start + Duration::from_mins(15);
        assert_eq!(
            answer.expires,
            i64::try_from(fifteen.duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap()
        );
        let bob = client(&token_of(&answer));
        bob.refs(None, 10).await.unwrap();
        clock.set(fifteen);
        bob.refs(None, 10).await.unwrap();
        clock.set(fifteen + Duration::from_secs(1));
        let (kind, why) = failure(bob.refs(None, 10).await);
        assert_eq!(kind, TransportKind::Unauthenticated);
        assert!(why.contains("expired"), "{why}");
        // Shorter if asked; longer refused, by a second.
        clock.set(start);
        let answer = mint(&forge, "bob", &["mono"], "read", 60).await.unwrap();
        assert_eq!(
            answer.expires,
            i64::try_from(
                (start + Duration::from_secs(60))
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis()
            )
            .unwrap()
        );
        mint(&forge, "bob", &["mono"], "read", 900).await.unwrap();
        let (kind, _) = failure(mint(&forge, "bob", &["mono"], "read", 901).await);
        assert_eq!(kind, TransportKind::Rejected);
        stop.send(()).ok();
        task.await.unwrap().unwrap();
    });
}
