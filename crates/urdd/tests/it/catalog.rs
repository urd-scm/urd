//! The service of repositories, through a real server: the create right makes a repository
//! with its first grants and administers nothing; its first grants give `write` at most
//! unless the caller administers every repository; a making again of a name gives the id to
//! its maker alone; the `created` scope of a right or of a key reaches what its user made,
//! after the right or the key too, and never what another made; `read` on `created` follows
//! and lists what its user made; public is set by the repository's admin or its users
//! right.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::time::Duration;

use common::keys::TestKey;
use common::signin::{
    add, add_key, create_repo, failure, grant, list_repos, mint, set_public, sign_in,
};
use common::{Running, folder_with, run};
use connectrpc::ErrorCode;
use urd_auth::{Op, Repos, Rights, Token};
use urd_engine::{RepoApi, TransportKind};
use urd_env::{Env as _, RealEnv};
use urd_proto::auth::v1 as pa;
use urd_rpc::RemoteClient;
use urdd::users;
use urdd::{Config, folder};

/// A token of `user`, signed by the folder `dir`'s key, with `rights` filled in.
async fn token(dir: &std::path::Path, user: &str, fill: impl FnOnce(&mut Rights)) -> Token {
    let env = RealEnv::new();
    let mut rights = Rights {
        user: user.to_owned(),
        grants: vec![],
        users: vec![],
        mint: vec![],
        manage: Vec::new(),
        create: false,
        by: None,
        expires: env.now() + Duration::from_hours(1),
    };
    fill(&mut rights);
    folder::read_key(&env, dir)
        .await
        .unwrap()
        .mint_rights(&env, &rights)
        .unwrap()
}

/// The token of a service acting for people that makes repositories, as a forge holds: the
/// create right, and `read`, the users right and the mint right on what it made.
async fn forge(dir: &std::path::Path, user: &str) -> Token {
    token(dir, user, |rights| {
        rights.create = true;
        rights.grants = vec![(Repos::Created, Op::Read)];
        rights.users = vec![Repos::Created];
        rights.mint = vec![Repos::Created];
    })
    .await
}

/// A token of the create right alone.
async fn maker(dir: &std::path::Path, user: &str) -> Token {
    token(dir, user, |rights| rights.create = true).await
}

/// A served folder with `mono`, made by the server's admin, and the users ada and bob.
async fn served() -> (common::Scratch, std::path::PathBuf, Running) {
    let (scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
    let env = RealEnv::new();
    for user in ["ada", "bob"] {
        users::add(&env, &dir, user, "urdd").await.unwrap();
    }
    let running = Running::start_known(&dir).await;
    (scratch, dir, running)
}

/// A client of the server's repository `repo` with `token`.
fn with(running: &Running, repo: &str, token: &Token) -> RemoteClient {
    running.bare_client(repo).with_token(token)
}

/// The kind of failure of a call.
fn kind<T: std::fmt::Debug>(result: Result<T, urd_engine::Error>) -> TransportKind {
    failure(result).0
}

/// The grant of `repo` to `user`, as the server's files say.
async fn granted(dir: &std::path::Path, user: &str, repo: &str) -> Option<Op> {
    let name = users::UserName::new(user).unwrap();
    let found = users::read(&RealEnv::new(), dir, &name).await.unwrap();
    found.unwrap().grants.get(repo).copied()
}

#[test]
fn the_create_right_makes_a_repository_with_its_grants_and_administers_nothing() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let maker = maker(&dir, "maker").await;
        let as_maker = with(&running, "mono", &maker);
        let id = create_repo(
            &as_maker,
            "ada/web",
            false,
            &[("ada", "write"), ("bob", "read")],
        )
        .await
        .unwrap();
        assert_eq!(id.len(), 32);
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert_eq!(granted(&dir, "ada", "ada/web").await, Some(Op::Write));
        assert_eq!(granted(&dir, "bob", "ada/web").await, Some(Op::Read));
        // Served at once, to an admin.
        let admin = running.client("ada/web");
        admin.refs(None, 10).await.unwrap();
        // The maker neither reads nor writes nor administers what it made.
        let made = with(&running, "ada/web", &maker);
        assert_eq!(kind(made.refs(None, 10).await), TransportKind::NoRepository);
        assert_eq!(
            kind(made.put_contents(vec![b"x".to_vec()]).await),
            TransportKind::NoRepository
        );
        let refused = set_public(&as_maker, "ada/web", true).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::NotFound);
        assert_eq!(
            kind(grant(&as_maker, "ada", "ada/web", "admin").await),
            TransportKind::Denied
        );
        assert_eq!(kind(add(&as_maker, "carol").await), TransportKind::Denied);
        // Nor the admin service, nor a list beyond what is public.
        assert_eq!(list_repos(&as_maker, false).await.unwrap(), []);
        // A first grant to a user who is not there makes nothing.
        let refused = create_repo(&as_maker, "lost", false, &[("nobody", "read")])
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::NotFound, "{refused:?}");
        let names: Vec<String> = list_repos(&running.client("mono"), false)
            .await
            .unwrap()
            .into_iter()
            .map(|repo| repo.name)
            .collect();
        assert_eq!(names, ["ada/web", "mono"]);
    });
}

#[test]
fn a_first_grant_of_admin_needs_a_token_that_administers_every_repository() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let forge = forge(&dir, "forge").await;
        let as_forge = with(&running, "mono", &forge);
        let refused = create_repo(&as_forge, "web", false, &[("ada", "admin")])
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::PermissionDenied, "{refused:?}");
        assert_eq!(granted(&dir, "ada", "web").await, None);
        let admin = running.client("mono");
        assert!(
            list_repos(&admin, false)
                .await
                .unwrap()
                .iter()
                .all(|repo| repo.name != "web")
        );
        // An admin of every repository gives it, and makes a repository without the right.
        create_repo(&admin, "web", false, &[("ada", "admin")])
            .await
            .unwrap();
        assert_eq!(granted(&dir, "ada", "web").await, Some(Op::Admin));
        // A token with neither makes nothing.
        let reader = token(&dir, "ada", |rights| {
            rights.grants = vec![(Repos::All, Op::Write)];
        })
        .await;
        let refused = create_repo(&with(&running, "mono", &reader), "docs", false, &[])
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::PermissionDenied, "{refused:?}");
        let refused = create_repo(&running.bare_client("mono"), "docs", false, &[])
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::Unauthenticated, "{refused:?}");
    });
}

#[test]
fn a_making_again_of_a_name_gives_the_id_to_its_maker_alone() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let as_forge = with(&running, "mono", &forge(&dir, "forge").await);
        let id = create_repo(&as_forge, "web", false, &[]).await.unwrap();
        // Its maker asks again, as after a lost answer: the id.
        let again = create_repo(&as_forge, "web", true, &[("ada", "write")])
            .await
            .unwrap_err();
        assert_eq!(again.code, ErrorCode::AlreadyExists);
        assert!(again.takes(true, &id), "{again:?}");
        assert!(again.message.contains(&id));
        // Nothing changed by the second.
        assert_eq!(granted(&dir, "ada", "web").await, None);
        // Any other caller learns that the name is taken, and nothing more.
        let other = with(&running, "mono", &forge(&dir, "other").await);
        for caller in [&other, &running.client("mono")] {
            let taken = create_repo(caller, "web", false, &[]).await.unwrap_err();
            assert_eq!(taken.code, ErrorCode::AlreadyExists);
            assert!(taken.takes(false, ""), "{taken:?}");
            assert!(!taken.message.contains(&id), "{taken:?}");
        }
        // A repository made by no one, as by the admin's command, is no one's.
        let taken = create_repo(&as_forge, "mono", false, &[])
            .await
            .unwrap_err();
        assert!(taken.takes(false, ""), "{taken:?}");
    });
}

#[test]
fn the_created_scope_reaches_what_its_user_makes_after_and_never_another_makers() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let as_forge = with(&running, "mono", &forge(&dir, "forge").await);
        // The forge makes carol and her key before any repository: the key reaches what
        // the forge makes, not the list of the moment.
        add(&as_forge, "carol").await.unwrap();
        let key = TestKey::new(7, "carol@laptop");
        let added = add_key(&as_forge, "carol", &key.line(), None)
            .await
            .unwrap();
        assert_eq!(added.scope, ["+created:forge"]);
        assert_eq!(added.max_op, "write");
        create_repo(&as_forge, "web", false, &[("carol", "write")])
            .await
            .unwrap();
        let other = with(&running, "mono", &forge(&dir, "other").await);
        create_repo(&other, "elsewhere", false, &[]).await.unwrap();
        // The forge grants on what it made, and not on another's.
        grant(&as_forge, "carol", "web", "write").await.unwrap();
        assert_eq!(
            kind(grant(&as_forge, "carol", "elsewhere", "write").await),
            TransportKind::Denied
        );
        let admin = running.client("mono");
        grant(&admin, "carol", "elsewhere", "write").await.unwrap();
        let signed = sign_in(&running.bare_client("mono"), "carol", &key)
            .await
            .unwrap();
        let carol: Token = signed.token.parse().unwrap();
        with(&running, "web", &carol)
            .put_contents(vec![b"carol".to_vec()])
            .await
            .unwrap();
        // Granted by the admin, yet out of her key's scope.
        assert_eq!(
            kind(with(&running, "elsewhere", &carol).refs(None, 10).await),
            TransportKind::NoRepository
        );
        // A repository the forge makes later is reached by the same token.
        create_repo(&as_forge, "later", false, &[("carol", "read")])
            .await
            .unwrap();
        with(&running, "later", &carol)
            .refs(None, 10)
            .await
            .unwrap();
        // Its mint right reaches what it made, and not another's.
        let asked = |repo: &str| pa::MintRequest {
            user: "carol".to_owned(),
            repositories: vec![repo.to_owned()],
            op: "read".to_owned(),
            ..Default::default()
        };
        let minted = mint(&as_forge, asked("later")).await.unwrap();
        let minted: Token = minted.token.parse().unwrap();
        with(&running, "later", &minted)
            .refs(None, 10)
            .await
            .unwrap();
        assert_eq!(
            kind(mint(&as_forge, asked("elsewhere")).await),
            TransportKind::Denied
        );
    });
}

#[test]
fn read_on_created_follows_what_its_user_made_and_lists_exactly_that() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let forge_token = forge(&dir, "forge").await;
        let as_forge = with(&running, "mono", &forge_token);
        let web = create_repo(&as_forge, "web", false, &[]).await.unwrap();
        let docs = create_repo(&as_forge, "docs", true, &[]).await.unwrap();
        let other = with(&running, "mono", &forge(&dir, "other").await);
        create_repo(&other, "elsewhere", false, &[]).await.unwrap();
        create_repo(&other, "open", true, &[]).await.unwrap();
        let made = list_repos(&as_forge, true).await.unwrap();
        let listed: Vec<(&str, &str, bool, bool)> = made
            .iter()
            .map(|repo| (repo.name.as_str(), repo.id.as_str(), repo.public, repo.made))
            .collect();
        assert_eq!(
            listed,
            [
                ("docs", docs.as_str(), true, true),
                ("web", web.as_str(), false, true)
            ]
        );
        assert!(made.iter().all(|repo| repo.created > 1_700_000_000_000));
        // Without `made`: what it reads, public ones of others included.
        let names: Vec<String> = list_repos(&as_forge, false)
            .await
            .unwrap()
            .into_iter()
            .map(|repo| repo.name)
            .collect();
        assert_eq!(names, ["docs", "open", "web"]);
        // It reads what it made, a private one too, and watches its workspaces.
        let reader = with(&running, "web", &forge_token);
        reader.workspaces(None, None, 10).await.unwrap();
        assert_eq!(
            kind(reader.put_contents(vec![b"x".to_vec()]).await),
            TransportKind::Denied
        );
        assert_eq!(
            kind(
                with(&running, "elsewhere", &forge_token)
                    .workspaces(None, None, 10)
                    .await
            ),
            TransportKind::NoRepository
        );
    });
}

#[test]
fn public_is_set_by_the_admin_of_the_repository_or_its_users_right() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let as_forge = with(&running, "mono", &forge(&dir, "forge").await);
        create_repo(&as_forge, "web", false, &[("ada", "write")])
            .await
            .unwrap();
        let writer = token(&dir, "ada", |rights| {
            rights.grants = vec![(Repos::One("web".to_owned()), Op::Write)];
        })
        .await;
        let refused = set_public(&with(&running, "mono", &writer), "web", true)
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::PermissionDenied, "{refused:?}");
        let stranger = token(&dir, "bob", |rights| {
            rights.grants = vec![(Repos::One("mono".to_owned()), Op::Admin)];
        })
        .await;
        let refused = set_public(&with(&running, "mono", &stranger), "web", true)
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::NotFound);
        assert_eq!(refused.message, "no repository named \"web\"");
        set_public(&as_forge, "web", true).await.unwrap();
        let listed = list_repos(&with(&running, "mono", &stranger), false)
            .await
            .unwrap();
        assert!(listed.iter().any(|repo| repo.name == "web" && repo.public));
        let owner = token(&dir, "ada", |rights| {
            rights.grants = vec![(Repos::One("web".to_owned()), Op::Admin)];
        })
        .await;
        set_public(&with(&running, "mono", &owner), "web", false)
            .await
            .unwrap();
        let admin = running.client("mono");
        let refused = set_public(&admin, "nothing", true).await.unwrap_err();
        assert_eq!(refused.message, "no repository named \"nothing\"");
        // The record says it, for the next start.
        let registry = urdd::registry::Registry::load(&RealEnv::new(), &dir)
            .await
            .unwrap();
        assert!(!registry.is_public("web"));
        assert_eq!(registry.found("web").unwrap().record.made_by, "forge");
    });
}
