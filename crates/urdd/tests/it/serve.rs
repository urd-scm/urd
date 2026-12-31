//! A data folder made, its repositories made and served on the loopback: what a client
//! writes is there after a restart; two repositories never mix; names that could leave the
//! folder are refused; a local command can't open a repository the server holds; the admin
//! service makes and lists repositories; plain HTTP to the network is refused at the start.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;
use std::error::Error as _;
use std::sync::Arc;
use std::time::Duration;

use common::{Running, commit, content, default_workspace, folder_with, listed_repo, raw, run};
use urd_engine::{Error, RefName, RefRules, RepoApi, TransportKind};
use urd_env::{Env, Fs, RealEnv};
use urd_store::ObjectBackend as _;
use urdd::registry::Registry;
use urdd::{
    AdminClient, CommandError, Config, CreateError, Done, FolderError, InvalidRepoName, Options,
    RepoName, ServeError, Server, admin, folder,
};

#[test]
fn what_a_client_writes_is_there_after_a_restart() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let repo = server.client("mono");
        let (first, version) = commit(&repo, None, 1, "a.txt", b"one\n", 1).await;
        let (second, version) = commit(&repo, Some(first), version, "a.txt", b"two\n", 2).await;
        let main = RefName::new("main").unwrap();
        let made = repo
            .make_ref(&main, first, RefRules::default())
            .await
            .unwrap();
        let moved = repo.move_ref(&main, second, made.version).await.unwrap();
        let ids = repo.put_contents(vec![b"loose\n".to_vec()]).await.unwrap();
        server.stop().await;

        let server = Running::start(&dir).await;
        let repo = server.client("mono");
        let workspace = repo.workspace(&default_workspace()).await.unwrap().unwrap();
        assert_eq!((workspace.head, workspace.version), (Some(second), version));
        assert_eq!(repo.reference(&main).await.unwrap(), Some(moved));
        assert_eq!(
            repo.read_content(ids[0]).await.unwrap().as_deref(),
            Some(&b"loose\n"[..])
        );
        let known = repo.changesets(&[first, second]).await.unwrap();
        assert!(known.iter().all(Option::is_some), "{known:?}");
        server.stop().await;
    });
}

#[test]
fn two_repositories_never_mix() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["a", "team/b"]).await;
        let server = Running::start(&dir).await;
        let (a, b) = (server.client("a"), server.client("team/b"));
        // The same calls on both, with contents of their own.
        let (head_a, _) = commit(&a, None, 1, "f", &content("a", 1), 1).await;
        let (head_b, _) = commit(&b, None, 1, "f", &content("b", 1), 1).await;
        let main = RefName::new("main").unwrap();
        a.make_ref(&main, head_a, RefRules::default())
            .await
            .unwrap();
        b.make_ref(&main, head_b, RefRules::default())
            .await
            .unwrap();

        let ids_a = [urd_types::id::ContentId::of(&content("a", 1))];
        let ids_b = [urd_types::id::ContentId::of(&content("b", 1))];
        assert_eq!(a.has_contents(&ids_a).await.unwrap(), [true]);
        assert_eq!(a.has_contents(&ids_b).await.unwrap(), [false]);
        assert_eq!(b.has_contents(&ids_b).await.unwrap(), [true]);
        assert_eq!(b.has_contents(&ids_a).await.unwrap(), [false]);
        assert_eq!(a.reference(&main).await.unwrap().unwrap().head, head_a);
        assert_eq!(b.reference(&main).await.unwrap().unwrap().head, head_b);
        assert_eq!(a.changesets(&[head_b]).await.unwrap(), [None]);
        server.stop().await;
    });
}

#[test]
fn a_name_the_folder_does_not_hold_is_not_found() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        for name in ["nope", "mono/x", "Mono", "../mono", "a/../mono"] {
            let error = server.client(name).has_contents(&[]).await.expect_err(name);
            assert!(
                matches!(
                    &error,
                    Error::Transport(transport) if transport.kind == TransportKind::NoRepository
                ),
                "{name}: {error:?}"
            );
        }
        server.stop().await;
    });
}

#[test]
fn a_name_refused_says_why() {
    for (bad, why) in [
        ("", "a ref's name can't be empty"),
        (
            "a./b",
            "the component of a repository's name at byte 0 ends with a dot",
        ),
        (
            "a/com1",
            "the component of a repository's name at byte 2 is a name Windows keeps for a \
             device",
        ),
    ] {
        assert_eq!(RepoName::new(bad).unwrap_err().to_string(), why, "{bad:?}");
    }
}

#[test]
fn names_that_could_leave_the_folder_are_refused() {
    let long = "a".repeat(256);
    for bad in [
        "", "../x", "x/..", "./x", "A", "a b", "a\\b", "/a", "a/", &long,
    ] {
        assert!(RepoName::new(bad).is_err(), "{bad:?}");
    }
    for bad in ["con", "nul.txt", "a/com1", "lpt9.x"] {
        assert!(
            matches!(RepoName::new(bad), Err(InvalidRepoName::Device { .. })),
            "{bad:?}"
        );
    }
    assert!(matches!(
        RepoName::new("a./b"),
        Err(InvalidRepoName::DotEnd { position: 0 })
    ));
    for good in [
        "mono",
        "team/project",
        "a.b_c-d",
        "x1/y2/z3",
        "com",
        "console",
    ] {
        assert_eq!(RepoName::new(good).unwrap().as_str(), good);
        assert_eq!(RepoName::new(good).unwrap().to_string(), good);
    }

    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["a/b"]).await;
        let env = RealEnv::new();
        // On the folder, without a server.
        for bad in ["../x", "A", ""] {
            let error = admin::create(&env, &dir, bad).await.unwrap_err();
            assert!(matches!(error, CommandError::InvalidName(_)), "{error:?}");
            assert_eq!(
                error.to_string(),
                RepoName::new(bad).unwrap_err().to_string()
            );
        }
        // A name is no directory: one may be the start of another.
        for name in ["a", "a/b/c"] {
            let done = admin::create(&env, &dir, name).await.unwrap();
            assert_eq!(done, Done::OnFolder, "{name}");
        }
        let exists = "a repository named \"a/b\" is there already";
        let error = admin::create(&env, &dir, "a/b").await.unwrap_err();
        assert!(
            matches!(error, CommandError::Create(CreateError::Exists { .. })),
            "{error:?}"
        );
        assert_eq!(error.to_string(), exists);
        // Nothing more was made.
        let (names, done) = admin::list(&env, &dir).await.unwrap();
        let all = ["a", "a/b", "a/b/c"].map(str::to_owned).to_vec();
        assert_eq!((names, done), (all, Done::OnFolder));

        // Through the server, with the codes of the admin service.
        let server = Running::start(&dir).await;
        let client = server.admin();
        for (name, code) in [
            ("../x", connectrpc::ErrorCode::InvalidArgument),
            ("a", connectrpc::ErrorCode::AlreadyExists),
            ("a/b/c", connectrpc::ErrorCode::AlreadyExists),
        ] {
            assert_eq!(client.create(name).await.unwrap_err().code, code, "{name}");
        }
        // The server's message, with the id an admin may know, then its code.
        let id = Registry::load(&env, &dir)
            .await
            .unwrap()
            .id_of("a/b")
            .unwrap();
        assert_eq!(
            client.create("a/b").await.unwrap_err().to_string(),
            format!("{exists}: {id} (already_exists)")
        );
        server.stop().await;
    });
}

#[test]
fn the_admin_service_makes_repositories_served_at_once() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["first"]).await;
        let env = RealEnv::new();
        let server = Running::start(&dir).await;
        // The command finds the server through the folder, and asks it.
        assert_eq!(
            admin::create(&env, &dir, "second").await.unwrap(),
            Done::ByServer
        );
        assert_eq!(
            admin::create(&env, &dir, "group/third").await.unwrap(),
            Done::ByServer
        );
        let (names, done) = admin::list(&env, &dir).await.unwrap();
        assert_eq!(done, Done::ByServer);
        assert_eq!(names, ["first", "group/third", "second"]);
        // Served without a restart.
        commit(&server.client("group/third"), None, 1, "f", b"x\n", 1).await;
        // Pages of the list.
        assert_eq!(server.admin().list().await.unwrap(), names);
        server.stop().await;
        // Once the server is stopped, the command works on the folder.
        let (after, done) = admin::list(&env, &dir).await.unwrap();
        assert_eq!((after, done), (names, Done::OnFolder));
    });
}

#[test]
fn the_admin_client_lists_every_repository_page_after_page() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &[]).await;
        // One more than a page.
        let names: Vec<String> = (0..=admin::MAX_PAGE).map(|n| format!("r{n:04}")).collect();
        for name in &names {
            listed_repo(&dir, name);
        }
        let server = Running::start(&dir).await;
        let listed = tokio::time::timeout(Duration::from_secs(30), server.admin().list())
            .await
            .expect("the list never ended")
            .unwrap();
        assert_eq!(listed, names);
        server.stop().await;
    });
}

#[test]
fn the_admin_service_is_not_on_the_address_of_the_repositories() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let client = AdminClient::new(&RealEnv::new(), &format!("127.0.0.1:{}", server.port))
            .unwrap()
            .with_token(&server.token);
        let error = client.list().await.unwrap_err();
        assert_ne!(error.code, connectrpc::ErrorCode::Unknown, "{error}");
        server.stop().await;
    });
}

#[test]
fn a_folder_is_served_by_one_server_at_a_time() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &[]).await;
        let server = Running::start(&dir).await;
        let error = Server::open(RealEnv::new(), &dir, Options::default())
            .await
            .unwrap_err();
        assert!(
            matches!(error, ServeError::Folder(FolderError::Busy { .. })),
            "{error:?}"
        );
        // The error of the folder is its source, and says what it is.
        let source = error
            .source()
            .and_then(|source| source.downcast_ref::<FolderError>())
            .expect("the error of the folder");
        assert!(matches!(source, FolderError::Busy { .. }), "{source:?}");
        assert_eq!(error.to_string(), source.to_string());
        assert!(
            error
                .to_string()
                .starts_with("another server, or a command, holds the data folder's lock, "),
            "{error}"
        );
        server.stop().await;
        // Free again once stopped.
        drop(
            Server::open(RealEnv::new(), &dir, Options::default())
                .await
                .unwrap(),
        );
        let error = folder::init(&RealEnv::new(), &dir, &Config::default())
            .await
            .unwrap_err();
        assert!(matches!(error, FolderError::Exists { .. }), "{error:?}");
    });
}

#[test]
fn healthz_answers_while_the_server_accepts_calls() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &[]).await;
        let server = Running::start(&dir).await;
        for port in [server.port, server.admin_port] {
            let answer = raw(
                port,
                b"GET /healthz HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n",
                Duration::from_secs(10),
            )
            .await;
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            assert!(answer.ends_with("ok\n"), "{answer}");
        }
        server.stop().await;
    });
}

#[test]
fn plain_http_to_the_network_is_refused_at_the_start() {
    run(async {
        let config = Config {
            listen: "0.0.0.0:7700".parse().unwrap(),
            ..Config::default()
        };
        let (_scratch, dir) = folder_with(&config, &[]).await;
        let error = Server::open(RealEnv::new(), &dir, Options::default())
            .await
            .unwrap_err();
        assert!(
            matches!(error, ServeError::PlainNotLoopback { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("--insecure-plain"), "{error}");
        // Asked for, it starts (and is not bound here).
        let server = Server::open(
            RealEnv::new(),
            &dir,
            Options {
                insecure_plain: true,
            },
        )
        .await
        .unwrap();
        drop(server);
        // On the loopback, plain HTTP needs nothing.
        for listen in ["127.0.0.1:7700", "[::1]:7700"] {
            let config = Config {
                listen: listen.parse().unwrap(),
                ..Config::default()
            };
            let (_scratch, dir) = folder_with(&config, &[]).await;
            drop(
                Server::open(RealEnv::new(), &dir, Options::default())
                    .await
                    .unwrap(),
            );
        }
    });
}

#[test]
fn a_configuration_is_read_whole_or_refused() {
    let config = Config {
        listen: "10.0.0.5:443".parse().unwrap(),
        tls: Some(urdd::Tls {
            cert: "certs/c\u{1}ert\u{7f}.pem".into(),
            key: "/etc/urdd/key \"x\" \\ é.pem".into(),
        }),
        limits: urdd::Limits {
            connections: 9,
            calls: 7,
            calls_per_connection: 3,
            calls_without_token_per_address: 5,
            request_bytes: 1 << 30,
            call_time: Duration::from_millis(2500),
            stop_time: Duration::from_secs(4),
        },
        ..Config::default()
    };
    assert_eq!(Config::parse(&config.to_toml()).unwrap(), config);
    // Control characters escaped, the others as they are.
    let text = config.to_toml();
    assert!(
        text.contains("cert = \"certs/c\\u0001ert\\u007F.pem\"\n"),
        "{text}"
    );
    assert!(
        text.contains("key = \"/etc/urdd/key \\\"x\\\" \\\\ é.pem\"\n"),
        "{text}"
    );
    assert_eq!(
        Config::parse(&Config::default().to_toml()).unwrap(),
        Config::default()
    );
    assert_eq!(Config::parse("").unwrap(), Config::default());
    for (text, key) in [
        ("listn = \"127.0.0.1:1\"", "listn"),
        ("[limits]\ncals = 3", "limits.cals"),
        ("[limits]\ncalls = 0", "limits.calls"),
        ("[limits]\nconnections = 0", "limits.connections"),
        ("[limits]\ncalls = 1048577", "limits.calls"),
        ("[limits]\ncalls = -1", "limits.calls"),
        ("[limits]\ncalls = \"3\"", "limits.calls"),
        ("listen = \"localhost:1\"", "listen"),
        ("admin = \"0.0.0.0:7701\"", "admin"),
        ("[tls]\ncert = \"c.pem\"", "tls.key"),
        ("[tls]\nkey = \"k.pem\"", "tls.cert"),
    ] {
        let error = Config::parse(text).unwrap_err();
        assert_eq!(error.key.as_deref(), Some(key), "{text}: {error}");
        assert_eq!(error.to_string(), format!("`{key}`: {}", error.why));
    }
    assert_eq!(
        Config::parse("[limits]\ncalls = 1048576\ncalls_per_connection = 1048576")
            .unwrap()
            .limits
            .calls,
        1 << 20
    );
    let error = Config::parse("listen = ").unwrap_err();
    assert_eq!(error.key, None);
    assert_eq!(error.to_string(), error.why);
}

#[test]
fn the_committer_and_the_bounds_of_lands_are_read_whole_or_refused() {
    let config = Config {
        committer: urd_types::changeset::Person {
            name: "Land Server \"x\" é".to_owned(),
            email: "land@example.com".to_owned(),
        },
        land: urdd::Land {
            max_file_bytes: 1 << 20,
            max_files: 5,
            batch: 8,
            merge_time: Duration::from_millis(2_500),
            spares: 0,
        },
        ..Config::default()
    };
    let text = config.to_toml();
    assert_eq!(Config::parse(&text).unwrap(), config);
    assert!(
        text.contains("committer = \"Land Server \\\"x\\\" é <land@example.com>\"\n"),
        "{text}"
    );
    let default = Config::default();
    assert_eq!(default.committer.name, "urd");
    assert_eq!(default.committer.email, "urd@localhost");
    assert_eq!(default.land.batch, 64);
    assert_eq!(default.land.max_file_bytes, 2 << 30);
    assert_eq!(default.land.max_files, 1_000_000);
    assert_eq!(default.land.merge_time, Duration::from_secs(10));
    assert_eq!(default.land.spares, 2);
    // A section of lands with no key gives the defaults.
    assert_eq!(Config::parse("[land]\n").unwrap().land, default.land);
    assert_eq!(Config::parse("[land]\nspares = 0").unwrap().land.spares, 0);
    assert_eq!(
        Config::parse("[land]\nmerge_ms = 30000")
            .unwrap()
            .land
            .merge_time,
        Duration::from_secs(30)
    );
    assert_eq!(
        Config::parse("[server]\ncommitter = \"  Ada   <ada@example.com>\"")
            .unwrap()
            .committer
            .name,
        "Ada"
    );
    for (text, key) in [
        ("[server]\ncommitter = \"Ada\"", "server.committer"),
        (
            "[server]\ncommitter = \"<ada@example.com>\"",
            "server.committer",
        ),
        ("[server]\ncommitter = \"Ada <>\"", "server.committer"),
        ("[server]\ncommitter = \"Ada <a<b>\"", "server.committer"),
        (
            "[server]\ncommitter = \"A\\nda <ada@example.com>\"",
            "server.committer",
        ),
        ("[server]\ncommitter = 3", "server.committer"),
        ("[server]\nname = \"x\"", "server.name"),
        ("[land]\nbatch = 0", "land.batch"),
        ("[land]\nbatch = 201", "land.batch"),
        ("[land]\nmax_files = 0", "land.max_files"),
        ("[land]\nmax_file_bytes = -1", "land.max_file_bytes"),
        ("[land]\nsize = 1", "land.size"),
        ("[land]\nmerge_ms = 0", "land.merge_ms"),
        ("[land]\nspares = -1", "land.spares"),
        ("[land]\nspares = 17", "land.spares"),
    ] {
        let error = Config::parse(text).unwrap_err();
        assert_eq!(error.key.as_deref(), Some(key), "{text}: {error}");
    }
    assert_eq!(
        Config::parse("[land]\nbatch = 200").unwrap().land.batch,
        200
    );
}

#[test]
fn the_trash_of_bubbles_and_the_bound_on_their_open_stores_are_read_or_refused() {
    let default = Config::default();
    assert_eq!(default.bubbles.trash_days, 7);
    assert_eq!(default.bubbles.open_stores, urd_local::OPEN_BUBBLES);
    let config = Config {
        bubbles: urdd::Bubbles {
            trash_days: 30,
            open_stores: 64,
        },
        ..Config::default()
    };
    assert_eq!(Config::parse(&config.to_toml()).unwrap(), config);
    assert_eq!(
        Config::parse(
            "[bubbles]
"
        )
        .unwrap()
        .bubbles,
        default.bubbles
    );
    let read = Config::parse(
        "[bubbles]
open_stores = 1",
    )
    .unwrap();
    assert_eq!(read.bubbles.open_stores, 1);
    for (text, key) in [
        (
            "[bubbles]
trash_days = 0",
            "bubbles.trash_days",
        ),
        (
            "[bubbles]
trash_days = 3651",
            "bubbles.trash_days",
        ),
        (
            "[bubbles]
open_stores = 0",
            "bubbles.open_stores",
        ),
        (
            "[bubbles]
open_stores = 1048577",
            "bubbles.open_stores",
        ),
        (
            "[bubbles]
open = 1",
            "bubbles.open",
        ),
    ] {
        let error = Config::parse(text).unwrap_err();
        assert_eq!(error.key.as_deref(), Some(key), "{text}: {error}");
    }
}

#[test]
fn lands_at_once_through_the_server_each_land_once_committed_as_its_committer() {
    run(async {
        let config = Config {
            committer: urd_types::changeset::Person {
                name: "Land Server".to_owned(),
                email: "land@example.com".to_owned(),
            },
            ..Config::default()
        };
        let (_scratch, dir) = folder_with(&config, &["mono"]).await;
        let server = Running::start(&dir).await;
        let repo = Arc::new(server.client("mono"));
        let (base, _) = commit(&*repo, None, 1, "f", b"0\n", 0).await;
        let main = RefName::new("main").unwrap();
        repo.make_ref(&main, base, RefRules::default())
            .await
            .unwrap();
        // Each lander's workspace holds one changeset on the base, of a file of its own; the
        // last writes the file of the first.
        let mut requests = Vec::new();
        for n in 0..25_u64 {
            let workspace = urd_engine::WorkspaceName::new(format!("w{n}")).unwrap();
            let info = repo
                .make_workspace(&workspace, Some(base), None)
                .await
                .unwrap();
            let file = if n == 24 {
                "g0".to_owned()
            } else {
                format!("g{n}")
            };
            let bytes = content("land", n);
            repo.put_contents(vec![bytes.clone()]).await.unwrap();
            let (encoded, _) = common::encoded(&common::changeset(&[base], &file, &bytes, 1));
            let created = repo
                .create_changesets(&workspace, vec![encoded], info.version)
                .await
                .unwrap();
            requests.push(urd_engine::LandRequest {
                workspace,
                expected: created.version,
                onto: main.clone(),
                squash: false,
                message: None,
                agent: None,
            });
        }
        // The first lands alone, then the others at once.
        let first = repo.land(requests.remove(0)).await.unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        for request in requests {
            let client = server.client("mono");
            tasks.spawn(async move { client.land(request).await });
        }
        let mut landed = vec![first];
        let mut refused = 0;
        while let Some(answer) = tasks.join_next().await {
            match answer.unwrap() {
                Ok(one) => landed.push(one),
                Err(Error::Refused(urd_engine::Refusal::Land(why))) => {
                    assert!(
                        matches!(*why, urd_engine::LandRefusal::Conflicts(_)),
                        "{why:?}"
                    );
                    refused += 1;
                }
                Err(error) => panic!("{error:?}"),
            }
        }
        assert_eq!((landed.len(), refused), (24, 1));
        // The ref is at the last tip; each file is there; each rebased changeset is
        // committed by the server.
        let head = repo.reference(&main).await.unwrap().unwrap().head;
        let tips: Vec<urd_types::id::ChangesetId> =
            landed.iter().filter_map(urd_engine::Landed::tip).collect();
        assert!(tips.contains(&head));
        for n in 0..24 {
            let entry = repo
                .entry(
                    head,
                    &urd_types::path::RepoPath::new(format!("g{n}")).unwrap(),
                )
                .await
                .unwrap();
            assert!(entry.is_some(), "g{n}");
        }
        let rebased: Vec<urd_types::id::ChangesetId> = landed
            .iter()
            .flat_map(|one| one.landed.iter())
            .filter(|(original, made)| original != made)
            .map(|&(_, made)| made)
            .collect();
        assert_ne!(rebased.len(), 0, "some lands were rebased");
        for changeset in repo.changesets(&rebased).await.unwrap() {
            let changeset = changeset.unwrap();
            assert_eq!(changeset.committer, Some(config.committer.clone()));
        }
        server.stop().await;
    });
}

#[test]
fn moves_of_a_ref_stay_compare_and_swap() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let repo = Arc::new(server.client("mono"));
        let (base, _) = commit(&*repo, None, 1, "f", b"0\n", 0).await;
        let main = RefName::new("main").unwrap();
        let made = repo
            .make_ref(&main, base, RefRules::default())
            .await
            .unwrap();
        // Children of the head, one per mover, all made known first.
        let mut children = Vec::new();
        for n in 1..=16_u8 {
            let bytes = content("c", u64::from(n));
            repo.put_contents(vec![bytes.clone()]).await.unwrap();
            let child = common::changeset(&[base], "f", &bytes, i64::from(n));
            let (encoded, id) = common::encoded(&child);
            assert_eq!(repo.put_changesets(vec![encoded]).await.unwrap(), [id]);
            children.push(id);
        }
        let movers = children.iter().map(|child| {
            let (repo, main, child) = (Arc::clone(&repo), main.clone(), *child);
            tokio::spawn(async move { repo.move_ref(&main, child, made.version).await })
        });
        let mut won = Vec::new();
        for mover in movers.collect::<Vec<_>>() {
            match mover.await.unwrap() {
                Ok(moved) => won.push(moved),
                Err(Error::RefMoved { .. }) => {}
                Err(other) => panic!("not a lost race: {other:?}"),
            }
        }
        assert_eq!(won.len(), 1, "{won:?}");
        assert_eq!(repo.reference(&main).await.unwrap(), Some(won[0].clone()));
        server.stop().await;
    });
}

#[test]
fn a_watch_of_refs_sees_each_move_and_ends_at_the_stop() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let repo = server.client("mono");
        let (base, version) = commit(&repo, None, 1, "f", b"0\n", 0).await;
        let main = RefName::new("main").unwrap();
        let mut watch = repo.watch_refs(&[]).await.unwrap();
        let heads = watch.next().await.unwrap().unwrap();
        assert!(heads.current && heads.refs.is_empty(), "{heads:?}");
        let made = repo
            .make_ref(&main, base, RefRules::default())
            .await
            .unwrap();
        let (child, _) = commit(&repo, Some(base), version, "f", b"1\n", 1).await;
        let moved = repo.move_ref(&main, child, made.version).await.unwrap();
        let mut seen = Vec::new();
        while seen.last() != Some(&moved) {
            let part = watch.next().await.unwrap().unwrap();
            seen.extend(part.refs.into_iter().map(|(_, now)| now.unwrap()));
        }
        assert_eq!(seen, [made, moved]);
        // A watch lasts until it is ended: the server's stop ends it, and does not wait
        // for it as long as it waits for a call under way.
        let start = tokio::time::Instant::now();
        server.stop().await;
        assert!(
            start.elapsed() < Config::default().limits.stop_time,
            "the stop waited {:?} for the watch",
            start.elapsed()
        );
        while let Ok(Some(part)) = watch.next().await {
            assert!(part.refs.is_empty(), "{part:?}");
        }
    });
}

#[test]
fn a_local_command_on_a_served_repository_is_refused_with_a_clear_message() {
    run(async {
        let (scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let env = RealEnv::new();
        // A working copy whose `.urd` is the served repository.
        let top = scratch.dir.join("wc");
        env.fs().create_dir_all(&top).unwrap();
        let target = folder::find(&env, &dir, &RepoName::new("mono").unwrap())
            .await
            .unwrap()
            .unwrap();
        match env.fs().symlink(&target, &top.join(".urd")) {
            Ok(()) => {}
            // Windows refuses links to accounts without the privilege.
            Err(error) if cfg!(windows) && error.raw_os_error() == Some(1314) => return,
            Err(error) => panic!("can't make a link: {error}"),
        }
        let urd = |args: &[&str]| {
            let call = urd_cli::Call {
                args: args.iter().map(Into::into).collect(),
                cwd: top.clone(),
                vars: BTreeMap::new(),
                stdout_is_terminal: false,
                stderr_is_terminal: false,
                utc_offset: || Some(0),
                stdin: urd_cli::Stdin::new(|| Box::new(std::io::empty())),
            };
            let env = env.clone();
            async move {
                let (mut out, mut err) = (Vec::new(), Vec::new());
                let exit = urd_cli::run(env, call, &mut out, &mut err).await;
                (exit, String::from_utf8(err).unwrap())
            }
        };
        // Before the server holds it, the local command opens it.
        let (exit, err) = urd(&["log"]).await;
        assert_eq!(exit.code(), 0, "{err}");

        let server = Running::start(&dir).await;
        // The server opens a repository at its first call, and holds it from then on.
        server.client("mono").has_contents(&[]).await.unwrap();
        let (exit, err) = urd(&["log"]).await;
        assert_ne!(exit.code(), 0);
        assert!(err.contains("served by urdd"), "{err}");
        assert!(err.contains("stop the server"), "{err}");
        server.stop().await;

        // Free once the server stopped.
        let (exit, err) = urd(&["log"]).await;
        assert_eq!(exit.code(), 0, "{err}");
    });
}

#[test]
fn the_objects_of_a_repository_are_served_as_stored_and_fetched_whole() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono", "web"]).await;
        let server = Running::start(&dir).await;
        let repo = server.client("mono");
        let (first, _) = commit(&repo, None, 1, "a/b.txt", b"one\n", 1).await;
        let root = repo.root_tree(first).await.unwrap();
        let objects = repo.objects();
        // A fetch into an empty store gives the tree whole: its nodes and its content.
        let store = urd_store::MemObjects::new();
        let fetched = objects
            .fetch(root, &store, urd_rpc::Trees::Auto)
            .await
            .unwrap();
        assert_eq!((fetched.trees, fetched.contents), (2, 1), "{fetched:?}");
        let content = urd_types::id::ContentId::of(b"one\n");
        assert!(store.has(content.hash()).await.unwrap());
        // What a client stores goes through the checks of the repository: the content has its
        // information, as one put through it.
        let bytes = b"stored as a frame\n".to_vec();
        let id = urd_types::object::ObjectType::Content.hash(&bytes);
        let mut frame = Vec::new();
        urd_types::frame::encode(
            &urd_types::frame::Frame {
                id,
                tag: urd_types::object::ObjectType::Content.tag(),
                codec: urd_types::frame::Codec::None,
                raw_len: u32::try_from(bytes.len()).unwrap(),
                payload: &bytes,
            },
            &mut frame,
        )
        .unwrap();
        objects.put(vec![frame]).await.unwrap();
        let info = repo
            .content_infos(&[urd_types::id::ContentId::from_hash(id)])
            .await
            .unwrap();
        assert_eq!(info[0].unwrap().size, bytes.len() as u64);
        assert_eq!(
            objects.has(&[id, content.hash()]).await.unwrap(),
            [true, true]
        );
        // Another repository holds none of it.
        let web = server.client("web").objects();
        assert_eq!(
            web.has(&[id, content.hash()]).await.unwrap(),
            [false, false]
        );
        server.stop().await;
    });
}

#[test]
fn a_server_without_regions_refuses_every_call_that_names_one() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let repo = server.client("mono");
        let (first, _) = commit(&repo, None, 1, "people/a.txt", b"one\n", 1).await;
        let root = repo.root_tree(first).await.unwrap();
        let content = urd_types::id::ContentId::of(b"one\n");
        let hr = urd_store::Namespace::Region(urd_store::RegionId::new("hr").unwrap());
        let unknown = |error: &Error| {
            matches!(
                error,
                Error::Refused(urd_engine::Refusal::UnknownRegion { region })
                    if region.as_str() == "hr"
            )
        };
        let refused = |result: Result<Vec<urd_rpc::Part>, urd_rpc::ObjectsError>| match result {
            Err(urd_rpc::ObjectsError::Remote(error)) => {
                assert!(error.to_string().contains("hr"), "{error}");
                unknown(&error)
            }
            other => panic!("{other:?}"),
        };
        let objects = repo.objects();
        let parts = |answer: Result<urd_rpc::Answer, urd_rpc::ObjectsError>| async move {
            let mut answer = answer?;
            let mut parts = Vec::new();
            while let Some(part) = answer.next().await? {
                parts.push(part);
            }
            Ok(parts)
        };
        assert!(refused(
            parts(objects.get_in(&hr, &[content.hash()]).await).await
        ));
        let region = urd_store::RegionId::new("hr").unwrap();
        assert!(refused(
            parts(objects.expand_in(root, None, Some(100), &[region]).await).await
        ));
        let has = objects.has_in(&hr, &[content.hash()]).await;
        assert!(matches!(&has, Err(urd_rpc::ObjectsError::Remote(e)) if unknown(e)));
        let put = objects.put_in(&hr, Vec::new()).await;
        assert!(matches!(&put, Err(urd_rpc::ObjectsError::Remote(e)) if unknown(e)));
        for error in [
            repo.read_content_in(&hr, content).await.unwrap_err(),
            repo.has_contents_in(&hr, &[content]).await.unwrap_err(),
            repo.put_contents_in(&hr, vec![b"two\n".to_vec()])
                .await
                .unwrap_err(),
            repo.content_infos_in(&hr, &[content]).await.unwrap_err(),
            repo.contents_of_git_blobs_in(&hr, &[]).await.unwrap_err(),
        ] {
            assert!(unknown(&error), "{error:?}");
        }
        // The public namespace as before: the contents are there.
        assert_eq!(
            repo.read_content(content).await.unwrap().as_deref(),
            Some(&b"one\n"[..])
        );
        assert_eq!(objects.has(&[content.hash()]).await.unwrap(), [true]);
        server.stop().await;
    });
}

#[test]
fn a_graft_and_its_land_in_the_same_call_are_committed_as_the_server() {
    run(async {
        let config = Config {
            committer: urd_types::changeset::Person {
                name: "Ops Server".to_owned(),
                email: "ops@example.com".to_owned(),
            },
            ..Config::default()
        };
        let (_scratch, dir) = folder_with(&config, &["mono"]).await;
        let server = Running::start(&dir).await;
        let repo = server.client("mono");
        let (base, version) = commit(&repo, None, 1, "f", b"0\n", 0).await;
        let (fix, _) = commit(&repo, Some(base), version, "g", b"fix\n", 1).await;
        let main = RefName::new("main").unwrap();
        repo.make_ref(&main, base, RefRules::default())
            .await
            .unwrap();
        // main moves on with a file of its own, by files committed and landed at once.
        let other = urd_engine::WorkspaceName::new("other").unwrap();
        let info = repo.make_workspace(&other, Some(base), None).await.unwrap();
        let edits = BTreeMap::from([(
            common::path("h"),
            urd_engine::Edit::Put {
                contents: urd_engine::Contents::Bytes(b"h\n".to_vec()),
                kind: urd_types::changeset::FileKind::Regular,
            },
        )]);
        let committed = repo
            .commit_files(urd_engine::CommitFiles {
                workspace: other,
                expected: info.version,
                base: None,
                edits,
                message: "h".to_owned(),
                author: None,
                land: Some(main.clone()),
                agent: None,
            })
            .await
            .unwrap();
        let landed = committed.landed.unwrap();
        assert_eq!(landed.landed, [(committed.head, committed.head)]);

        // The fix grafted on a workspace at the base, and landed onto main, rebased past
        // `h`: the graft and the changeset landed are both committed by the server.
        let pick = urd_engine::WorkspaceName::new("pick").unwrap();
        let info = repo.make_workspace(&pick, Some(base), None).await.unwrap();
        let grafted = repo
            .graft(urd_engine::Graft {
                workspace: pick.clone(),
                expected: info.version,
                changeset: fix,
                parent: None,
                land: Some(main.clone()),
            })
            .await
            .unwrap();
        let landed = grafted.landed.unwrap();
        let tip = landed.landed[0].1;
        assert_ne!(tip, grafted.head);
        assert_eq!(repo.reference(&main).await.unwrap().unwrap().head, tip);
        assert_eq!(repo.workspace(&pick).await.unwrap(), Some(landed.workspace));
        // The graft stays in its workspace's bubble: it reads there; what landed reads with
        // no workspace's context.
        let in_pick = repo.clone().in_workspace(&pick);
        let made = [
            in_pick.changesets(&[grafted.head]).await.unwrap(),
            repo.changesets(&[tip]).await.unwrap(),
        ];
        for changeset in made.into_iter().flatten() {
            assert_eq!(changeset.unwrap().committer, Some(config.committer.clone()));
        }
        server.stop().await;
    });
}
