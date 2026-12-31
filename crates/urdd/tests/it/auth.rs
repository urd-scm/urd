//! The tokens of a server: its key made with its data folder, tokens minted on the folder,
//! every call checked, the admin service for admin tokens alone, revoked tokens refused
//! once the list is read again; an attestation records whether its token wrote the
//! repository.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::error::Error as _;
use std::time::Duration;

use common::{Running, commit, folder_with, run, write_file};
use connectrpc::ErrorCode;
use urd_auth::{Op, Repos, RootKey, TokenError};
use urd_engine::{About, AttestationKind, Error, RepoApi, Transport, TransportKind};
use urd_env::{Env, Fs as _, RealEnv};
use urd_types::id::ContentId;
use urdd::{
    AdminClient, Config, FolderError, InvalidRepoName, MintError, RepoName, admin, folder, tokens,
};

fn mono() -> Repos {
    Repos::One("mono".to_owned())
}

/// The kind of the failure of a call that failed on its way.
fn kind<T: std::fmt::Debug>(result: Result<T, Error>) -> TransportKind {
    match result {
        Err(Error::Transport(Transport { kind, .. })) => kind,
        other => panic!("not a failure on the way: {other:?}"),
    }
}

#[test]
fn a_data_folder_has_a_key_its_owner_alone_reads() {
    run(async {
        let env = RealEnv::new();
        let (_scratch, dir) = folder_with(&Config::default(), &[]).await;
        let key = folder::read_key(&env, &dir).await.unwrap();
        assert_eq!(tokens::public_key(&env, &dir).await.unwrap(), key.public());
        let text =
            String::from_utf8(common::read_file(&dir.join(folder::KEY_FILE)).unwrap()).unwrap();
        assert_eq!(RootKey::from_text(&text).unwrap().public(), key.public());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            #[allow(
                clippy::disallowed_methods,
                reason = "the test reads the mode the real file system gave the key"
            )]
            let mode = std::fs::metadata(dir.join(folder::KEY_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        }
        // Each folder has a key of its own.
        let (_other_scratch, other) = folder_with(&Config::default(), &[]).await;
        assert_ne!(
            folder::read_key(&env, &other).await.unwrap().public(),
            key.public()
        );
        // A folder made before keys were, or whose key was lost, says so.
        let (_lost_scratch, lost) = folder_with(&Config::default(), &[]).await;
        env.fs().remove_file(&lost.join(folder::KEY_FILE)).unwrap();
        let error = folder::read_key(&env, &lost).await.unwrap_err();
        assert!(error.to_string().contains(folder::KEY_FILE), "{error}");
        write_file(&lost.join(folder::KEY_FILE), b"not a key\n");
        let error = folder::read_key(&env, &lost).await.unwrap_err();
        assert!(matches!(error, FolderError::Invalid { .. }), "{error:?}");
    });
}

#[test]
fn a_token_minted_on_the_folder_is_checked_on_every_call() {
    run(async {
        let env = RealEnv::new();
        let (_scratch, dir) = folder_with(&Config::default(), &["mono", "web"]).await;
        let server = Running::start(&dir).await;
        let hour = Duration::from_hours(1);
        let reader = tokens::mint(&env, &dir, "ada", &mono(), Op::Read, hour)
            .await
            .unwrap();
        let client = server.bare_client("mono").with_token(&reader);
        client.has_contents(&[ContentId::of(b"x")]).await.unwrap();
        assert_eq!(
            kind(client.put_contents(vec![b"x".to_vec()]).await),
            TransportKind::Denied
        );
        let web = server.bare_client("web").with_token(&reader);
        assert_eq!(
            kind(web.has_contents(&[]).await),
            TransportKind::NoRepository
        );
        let none = server.bare_client("mono");
        assert_eq!(
            kind(none.has_contents(&[]).await),
            TransportKind::Unauthenticated
        );
        // A token of another folder's key.
        let (_other_scratch, other) = folder_with(&Config::default(), &[]).await;
        let foreign = tokens::mint(&env, &other, "ada", &Repos::All, Op::Admin, hour)
            .await
            .unwrap();
        let client = server.bare_client("mono").with_token(&foreign);
        assert_eq!(
            kind(client.has_contents(&[]).await),
            TransportKind::Unauthenticated
        );
        // A writer writes.
        let writer = tokens::mint(&env, &dir, "ada", &mono(), Op::Write, hour)
            .await
            .unwrap();
        let client = server.bare_client("mono").with_token(&writer);
        client.put_contents(vec![b"x".to_vec()]).await.unwrap();
        server.stop().await;
    });
}

#[test]
fn an_attestation_records_whether_its_token_writes_the_repository() {
    run(async {
        let env = RealEnv::new();
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let (head, _) = commit(&server.client("mono"), None, 1, "a.txt", b"one\n", 1).await;
        let hour = Duration::from_hours(1);
        let approval = AttestationKind::approval();
        let mut marks = Vec::new();
        for (user, op) in [("rita", Op::Read), ("bob", Op::Write), ("root", Op::Admin)] {
            let token = tokens::mint(&env, &dir, user, &mono(), op, hour)
                .await
                .unwrap();
            let client = server.bare_client("mono").with_token(&token);
            let made = client
                .attest(head, About::Change, &approval, None, None, None)
                .await
                .unwrap();
            marks.push((made.by, made.writer));
        }
        let expected = [
            ("rita".to_owned(), false),
            ("bob".to_owned(), true),
            ("root".to_owned(), true),
        ];
        assert_eq!(marks, expected);
        // Kept so.
        let listed = server.client("mono").attestations(head).await.unwrap();
        let mut kept: Vec<(String, bool)> = listed
            .of_change
            .into_iter()
            .map(|made| (made.by, made.writer))
            .collect();
        kept.sort();
        let mut sorted = expected.to_vec();
        sorted.sort();
        assert_eq!(kept, sorted);
        server.stop().await;
    });
}

#[test]
fn a_mint_takes_names_of_repositories_and_lifetimes_that_are_ones() {
    run(async {
        let env = RealEnv::new();
        let (_scratch, dir) = folder_with(&Config::default(), &[]).await;
        let hour = Duration::from_hours(1);
        for repos in [Repos::All, mono(), Repos::One("team/web".to_owned())] {
            tokens::mint(&env, &dir, "ada", &repos, Op::Read, hour)
                .await
                .unwrap();
        }
        for name in ["../x", "Mono", "a//b", "/a"] {
            let repos = Repos::One(name.to_owned());
            assert!(
                tokens::mint(&env, &dir, "ada", &repos, Op::Read, hour)
                    .await
                    .is_err(),
                "{name}"
            );
        }
        assert!(
            tokens::mint(&env, &dir, "", &mono(), Op::Read, hour)
                .await
                .is_err()
        );
        assert!(
            tokens::mint(&env, &dir, "ada", &mono(), Op::Read, Duration::ZERO)
                .await
                .is_err()
        );

        // What each refusal says, and what it comes from.
        let error = tokens::mint(
            &env,
            &dir,
            "ada",
            &Repos::One("A".to_owned()),
            Op::Read,
            hour,
        )
        .await
        .unwrap_err();
        let name = RepoName::new("A").unwrap_err();
        assert!(
            matches!(error, MintError::Name(why) if why == name),
            "{error:?}"
        );
        assert_eq!(error.to_string(), name.to_string());
        assert_eq!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<InvalidRepoName>()),
            Some(&name)
        );
        let error = tokens::mint(&env, &dir, "ada", &mono(), Op::Read, Duration::ZERO)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "a token needs a lifetime");
        assert!(error.source().is_none());
        let error = tokens::mint(&env, &dir, "", &mono(), Op::Read, hour)
            .await
            .unwrap_err();
        let MintError::Token(why) = &error else {
            panic!("{error:?}");
        };
        assert_eq!(error.to_string(), why.to_string());
        assert!(
            error
                .source()
                .is_some_and(<dyn std::error::Error>::is::<TokenError>)
        );
        let error = tokens::mint(&env, &dir.join("none"), "ada", &mono(), Op::Read, hour)
            .await
            .unwrap_err();
        let MintError::Folder(folder) = &error else {
            panic!("{error:?}");
        };
        assert_eq!(error.to_string(), folder.to_string());
        assert!(
            error
                .source()
                .is_some_and(<dyn std::error::Error>::is::<FolderError>)
        );
    });
}

#[test]
fn lifetimes_read_in_seconds_minutes_hours_and_days() {
    for (text, seconds) in [
        ("90s", 90),
        ("15m", 900),
        ("8h", 28_800),
        ("7d", 604_800),
        ("1d12h", 129_600),
        ("1h30m", 5_400),
    ] {
        assert_eq!(
            tokens::parse_ttl(text).unwrap(),
            Duration::from_secs(seconds),
            "{text}"
        );
    }
    for bad in [
        "",
        "0s",
        "10",
        "h",
        "1y",
        "-1h",
        "1h-",
        "99999999999999999999d",
        "1.5h",
    ] {
        assert!(tokens::parse_ttl(bad).is_err(), "{bad:?}");
    }
    // Ten years of leap years at most.
    assert_eq!(tokens::parse_ttl("3660d").unwrap(), tokens::MAX_TTL);
    assert_eq!(
        tokens::parse_ttl("3659d23h59m60s").unwrap(),
        tokens::MAX_TTL
    );
    for (text, why) in [
        ("3660d1s", "too long"),
        ("1y", "not a unit"),
        ("0s", "no time"),
        ("h", "a unit without a number"),
        ("10", "a number without a unit"),
    ] {
        assert_eq!(
            tokens::parse_ttl(text).unwrap_err().to_string(),
            format!(
                "{text:?}: {why}: a lifetime is numbers each followed by s, m, h or d, such as \
                 90s, 8h or 1d12h"
            )
        );
    }
}

#[test]
fn the_admin_service_needs_an_admin_token_for_every_repository() {
    run(async {
        let env = RealEnv::new();
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let address = format!("127.0.0.1:{}", server.admin_port);
        let hour = Duration::from_hours(1);

        // On the loopback, with no token: no longer enough.
        let bare = AdminClient::new(&env, &address).unwrap();
        assert_eq!(
            bare.list().await.unwrap_err().code,
            ErrorCode::Unauthenticated
        );
        for (repos, op) in [(Repos::All, Op::Write), (mono(), Op::Admin)] {
            let token = tokens::mint(&env, &dir, "ada", &repos, op, hour)
                .await
                .unwrap();
            let client = AdminClient::new(&env, &address).unwrap().with_token(&token);
            assert_eq!(
                client.create("other").await.unwrap_err().code,
                ErrorCode::PermissionDenied,
                "{repos} {op}"
            );
        }
        let admin_token = tokens::mint(&env, &dir, "root", &Repos::All, Op::Admin, hour)
            .await
            .unwrap();
        let client = AdminClient::new(&env, &address)
            .unwrap()
            .with_token(&admin_token);
        client.create("other").await.unwrap();
        assert_eq!(client.list().await.unwrap(), ["mono", "other"]);
        // The commands on the folder mint their own token from the folder's key.
        admin::create(&env, &dir, "third").await.unwrap();
        let (names, _) = admin::list(&env, &dir).await.unwrap();
        assert_eq!(names, ["mono", "other", "third"]);
        server.stop().await;
    });
}

#[test]
fn a_revoked_token_is_refused_once_the_list_is_read_again() {
    run(async {
        let env = RealEnv::new();
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let hour = Duration::from_hours(1);
        let early = tokens::mint(&env, &dir, "ada", &mono(), Op::Read, hour)
            .await
            .unwrap();
        // Revoked before the start: refused from the first call.
        let listed = format!("# ada's first token\n{}\n", early.ids().unwrap()[0]);
        write_file(&dir.join(folder::REVOKED_FILE), listed.as_bytes());
        let server = Running::start(&dir).await;
        let client = server.bare_client("mono").with_token(&early);
        assert_eq!(
            kind(client.has_contents(&[]).await),
            TransportKind::Unauthenticated
        );

        let token = tokens::mint(&env, &dir, "ada", &mono(), Op::Read, hour)
            .await
            .unwrap();
        let client = server.bare_client("mono").with_token(&token);
        client.has_contents(&[]).await.unwrap();
        let both = format!("{listed}{}\n", token.ids().unwrap()[0]);
        write_file(&dir.join(folder::REVOKED_FILE), both.as_bytes());
        // Not until the list is read again.
        client.has_contents(&[]).await.unwrap();
        assert_eq!(server.revocations.reload().await.unwrap(), 2);
        assert_eq!(
            kind(client.has_contents(&[]).await),
            TransportKind::Unauthenticated
        );
        // A list that does not read is refused, and the one before stays.
        write_file(&dir.join(folder::REVOKED_FILE), b"not an id\n");
        assert!(server.revocations.reload().await.is_err());
        assert_eq!(
            kind(client.has_contents(&[]).await),
            TransportKind::Unauthenticated
        );
        // A list emptied gives the token back.
        env.fs()
            .remove_file(&dir.join(folder::REVOKED_FILE))
            .unwrap();
        assert_eq!(server.revocations.reload().await.unwrap(), 0);
        client.has_contents(&[]).await.unwrap();
        server.stop().await;
    });
}
