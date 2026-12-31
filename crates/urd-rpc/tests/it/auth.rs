//! A server that checks a token on every call: before the body of the call is read, against
//! the call's repository and what the call needs, with the two failures kept apart.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::{Repo, Server, content, run};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use urd_auth::{Grant, Narrowing, Op, Repos, Revoked, RootKey, Token, Verifier};
use urd_engine::{Error, RefName, RepoApi, Transport, TransportKind};
use urd_env::{Env, File as _, Fs, Net, OpenOptions, RealEnv};
use urd_rpc::{CLASSES, Guard, OWNED, RemoteClient, ServiceOptions};
use urd_types::id::ContentId;

/// A server of two repositories, `mono` and `web`, that checks the tokens of `key`.
struct Checked {
    env: RealEnv,
    key: RootKey,
    verifier: Arc<Verifier>,
    mono: Repo<RealEnv>,
    server: Server,
}

impl Checked {
    async fn start() -> Self {
        let env = RealEnv::new();
        let key = RootKey::generate(&env).unwrap();
        let verifier = Arc::new(Verifier::new(key.public()));
        let mono = Repo::new(env.clone()).await;
        let web = Repo::new(env.clone()).await;
        let repos: BTreeMap<String, _> = [
            ("mono".to_owned(), Arc::clone(&mono.engine)),
            ("web".to_owned(), Arc::clone(&web.engine)),
        ]
        .into();
        let options = ServiceOptions::default().with_interceptor(Arc::new(Guard::repositories(
            env.clone(),
            Arc::clone(&verifier),
        )));
        let router = urd_rpc::router_with(move |name: &str| repos.get(name).cloned(), &options);
        let server = Server::with_router(&env, router).await;
        Self {
            env,
            key,
            verifier,
            mono,
            server,
        }
    }

    /// A token of `user` for `repos`, that allows `op`, for an hour.
    fn token(&self, repos: Repos, op: Op) -> Token {
        self.key
            .mint(
                &self.env,
                &Grant {
                    user: "ada".to_owned(),
                    repos,
                    op,
                    expires: self.env.now() + Duration::from_hours(1),
                },
            )
            .unwrap()
    }

    /// A client of `repo` with no token.
    fn client(&self, repo: &str) -> RemoteClient {
        self.server.client(&self.env, repo)
    }

    /// All `mono` holds, as text.
    async fn state(&self) -> String {
        format!("{:?} {}", self.mono.dump().await, self.mono.counts())
    }
}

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

/// A read and a write of `client`: the kinds of their failures, if they failed so.
async fn read_and_write(client: &RemoteClient) -> (TransportKind, TransportKind) {
    let read = kind(client.has_contents(&[ContentId::of(b"x")]).await);
    let write = kind(client.put_contents(vec![content(7)]).await);
    (read, write)
}

#[test]
fn a_call_without_a_good_token_is_unauthenticated_and_changes_nothing() {
    run(async {
        let checked = Checked::start().await;
        let before = checked.state().await;
        let foreign = {
            let other = RootKey::generate(&checked.env).unwrap();
            other
                .mint(
                    &checked.env,
                    &Grant {
                        user: "ada".to_owned(),
                        repos: Repos::All,
                        op: Op::Admin,
                        expires: checked.env.now() + Duration::from_hours(1),
                    },
                )
                .unwrap()
        };
        let expired = checked
            .key
            .mint(
                &checked.env,
                &Grant {
                    user: "ada".to_owned(),
                    repos: Repos::All,
                    op: Op::Admin,
                    expires: checked.env.now() - Duration::from_secs(2),
                },
            )
            .unwrap();
        let good = checked.token(Repos::All, Op::Admin);
        let mut tampered = good.as_str().to_owned().into_bytes();
        let middle = tampered.len() / 2;
        tampered[middle] = if tampered[middle] == b'A' { b'B' } else { b'A' };
        let tampered: Token = String::from_utf8(tampered).unwrap().parse().unwrap();
        let garbage: Token = "AAAAAAAA".parse().unwrap();

        let none = checked.client("mono");
        assert_eq!(
            read_and_write(&none).await,
            (
                TransportKind::Unauthenticated,
                TransportKind::Unauthenticated
            )
        );
        for (what, token) in [
            ("garbage", &garbage),
            ("another server's", &foreign),
            ("expired", &expired),
            ("tampered", &tampered),
        ] {
            let client = checked.client("mono").with_token(token);
            assert_eq!(
                read_and_write(&client).await,
                (
                    TransportKind::Unauthenticated,
                    TransportKind::Unauthenticated
                ),
                "{what}"
            );
        }
        // A good token under another scheme than `Bearer` is no token.
        let token = good.as_str().to_owned();
        let basic = checked.client("mono").with_headers(move |headers| {
            let value = format!("Basic {token}").try_into().unwrap();
            headers.insert(http::header::AUTHORIZATION, value);
        });
        assert_eq!(
            read_and_write(&basic).await,
            (
                TransportKind::Unauthenticated,
                TransportKind::Unauthenticated
            )
        );
        // An unknown repository is not told apart from a known one without a token.
        let elsewhere = checked.client("nowhere");
        assert_eq!(
            kind(elsewhere.has_contents(&[]).await),
            TransportKind::Unauthenticated
        );
        assert_eq!(checked.state().await, before);
        // The good token is good: the refusals were the tokens'.
        let client = checked.client("mono").with_token(&good);
        client.put_contents(vec![content(7)]).await.unwrap();
        assert_ne!(checked.state().await, before);
        checked.server.stop().await;
    });
}

#[test]
fn a_good_token_that_does_not_allow_the_call_is_denied_and_changes_nothing() {
    run(async {
        let checked = Checked::start().await;
        let before = checked.state().await;
        let reader = checked
            .client("mono")
            .with_token(&checked.token(mono(), Op::Read));
        reader.has_contents(&[ContentId::of(b"x")]).await.unwrap();
        assert_eq!(
            kind(reader.put_contents(vec![content(7)]).await),
            TransportKind::Denied
        );
        let main = RefName::new("main").unwrap();
        assert_eq!(
            kind(
                reader
                    .make_ref(
                        &main,
                        common::encoded_id(b"x"),
                        urd_engine::RefRules::default()
                    )
                    .await
            ),
            TransportKind::Denied
        );
        // A token that does not read the repository learns nothing of it: the answer of a
        // repository that is not there.
        let other = checked
            .client("mono")
            .with_token(&checked.token(Repos::One("web".to_owned()), Op::Admin));
        assert_eq!(
            read_and_write(&other).await,
            (TransportKind::NoRepository, TransportKind::NoRepository)
        );
        assert_eq!(checked.state().await, before);
        // Neither failure is worth a retry: the same token gets the same answer.
        let error = reader.put_contents(vec![content(7)]).await.unwrap_err();
        assert!(!error.is_retry(), "{error}");
        let error = checked.client("mono").has_contents(&[]).await.unwrap_err();
        assert!(!error.is_retry(), "{error}");
        checked.server.stop().await;
    });
}

#[test]
fn a_token_is_checked_before_the_body_of_a_call_is_read() {
    run(async {
        let checked = Checked::start().await;
        let reader = checked.token(mono(), Op::Read);
        // Each request says a body of 100 MiB is coming, and sends none: the answer must
        // come all the same, from the head alone.
        for (method, token, status) in [
            ("PutContents", None, "401"),
            ("HasContents", Some("AAAA"), "401"),
            ("PutContents", Some(reader.as_str()), "403"),
        ] {
            let answer = post_head(&checked, method, token, 100 << 20).await;
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status}")),
                "{method}: {answer}"
            );
        }
        checked.server.stop().await;
    });
}

/// The status line of the answer to a Connect call of `method` of `mono` that says its body
/// is `length` bytes, with the bearer `token`, and sends no byte of the body; empty if no
/// answer came in ten seconds.
async fn post_head(checked: &Checked, method: &str, token: Option<&str>, length: u64) -> String {
    let mut stream = checked
        .env
        .net()
        .connect("127.0.0.1", checked.server.port)
        .await
        .unwrap();
    let authorization = token.map_or_else(String::new, |token| {
        format!("Authorization: Bearer {token}\r\n")
    });
    let head = format!(
        "POST /mono/urd.repo.v1.Repo/{method} HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/proto\r\nContent-Length: {length}\r\n{authorization}\r\n"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut answer = vec![0; 4096];
    let read = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut answer)).await;
    let n = read.map_or(0, |read| read.unwrap_or(0));
    String::from_utf8_lossy(&answer[..n])
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// The package of the daemon of a machine, whose service no server of repositories serves:
/// the daemon's secret guards it, not a token.
const NODE_PACKAGE: &str = "urd.node.";

/// The packages of the services of the server itself, whose calls name no repository: a
/// sign-in needs no token, and the services of users and of repositories check the token of
/// each call themselves.
const SERVER_PACKAGES: [&str; 3] = ["urd.auth.", "urd.users.", "urd.repos."];

/// Every method of every service of a repository the definitions in `urd-proto` declare,
/// as `(package.Service, Method)`: those of [`NODE_PACKAGE`] and [`SERVER_PACKAGES`] left
/// out.
fn declared_methods() -> BTreeSet<(String, String)> {
    let env = RealEnv::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../urd-proto/proto");
    let mut methods = BTreeSet::new();
    let mut dirs = vec![root];
    while let Some(dir) = dirs.pop() {
        for entry in env.fs().read_dir(&dir).unwrap() {
            let path = dir.join(&entry.name);
            if entry.kind == urd_env::EntryKind::Dir {
                dirs.push(path);
                continue;
            }
            if path
                .extension()
                .is_none_or(|extension| extension != "proto")
            {
                continue;
            }
            let file = env.fs().open(&path, &OpenOptions::read_only()).unwrap();
            let mut bytes = vec![0; usize::try_from(file.len().unwrap()).unwrap()];
            file.read_exact_at(&mut bytes, 0).unwrap();
            let text = String::from_utf8(bytes).unwrap();
            let mut package = String::new();
            let mut service = String::new();
            for line in text.lines().map(str::trim) {
                if let Some(rest) = line.strip_prefix("package ") {
                    rest.trim_end_matches(';').trim().clone_into(&mut package);
                } else if let Some(rest) = line.strip_prefix("service ") {
                    rest.trim_end_matches('{').trim().clone_into(&mut service);
                } else if let Some(rest) = line.strip_prefix("rpc ")
                    && !package.starts_with(NODE_PACKAGE)
                    && !SERVER_PACKAGES
                        .iter()
                        .any(|server| package.starts_with(server))
                {
                    let method = rest.split('(').next().unwrap().trim().to_owned();
                    methods.insert((format!("{package}.{service}"), method));
                }
            }
        }
    }
    methods
}

/// Setting the rules of a ref is an admin's: the one call of an admin of the services but
/// those of regions and attachments, whose verbs the table of classes below does not judge.
#[test]
fn the_rules_of_a_ref_are_an_admins_to_set() {
    let admins: Vec<(&str, &str)> = CLASSES
        .iter()
        .filter(|(service, _, op)| {
            *op == Op::Admin
                && ![urd_proto::REGIONS_SERVICE, urd_proto::ATTACH_SERVICE].contains(service)
        })
        .map(|(service, method, _)| (*service, *method))
        .collect();
    assert_eq!(admins, [(urd_proto::SERVICE, "SetRefRules")]);
    let repo = CLASSES
        .iter()
        .filter(|(service, _, _)| *service == urd_proto::SERVICE)
        .count();
    assert_eq!(repo, 55);
    let rules = CLASSES
        .iter()
        .find(|(service, name, _)| *service == urd_proto::SERVICE && *name == "SetRefRules")
        .map(|(_, _, op)| *op);
    assert_eq!(rules, Some(Op::Admin));
}

#[test]
fn every_method_of_every_service_has_a_class() {
    let declared = declared_methods();
    let classed: BTreeSet<(String, String)> = CLASSES
        .iter()
        .map(|(service, method, _)| ((*service).to_owned(), (*method).to_owned()))
        .collect();
    let unclassed: Vec<_> = declared.difference(&classed).collect();
    assert!(
        unclassed.is_empty(),
        "methods without a class: {unclassed:?}"
    );
    let unknown: Vec<_> = classed.difference(&declared).collect();
    assert!(unknown.is_empty(), "classes of no method: {unknown:?}");
    assert_eq!(classed.len(), CLASSES.len(), "a method classed twice");
    // A method that writes a workspace, whose owner it checks, is a write of the service.
    for method in OWNED {
        let class = CLASSES
            .iter()
            .find(|(service, name, _)| *service == urd_proto::SERVICE && name == method)
            .map(|(_, _, op)| *op);
        assert_eq!(class, Some(Op::Write), "{method}");
    }
    // The views read, and only read.
    let views: Vec<Op> = CLASSES
        .iter()
        .filter(|(service, _, _)| *service == urd_proto::VIEW_SERVICE)
        .map(|(_, _, op)| *op)
        .collect();
    assert_eq!(views, [Op::Read; 4]);
    // The objects are read by id, looked for, and stored.
    let objects: Vec<(&str, Op)> = CLASSES
        .iter()
        .filter(|(service, _, _)| *service == urd_proto::OBJECTS_SERVICE)
        .map(|(_, method, op)| (*method, *op))
        .collect();
    assert_eq!(
        objects,
        [
            ("Get", Op::Read),
            ("Expand", Op::Read),
            ("Has", Op::Read),
            ("Put", Op::Write)
        ]
    );
    // The map of the regions is read by any reader; changing it and its log are an
    // admin's.
    let regions: Vec<(&str, Op)> = CLASSES
        .iter()
        .filter(|(service, _, _)| *service == urd_proto::REGIONS_SERVICE)
        .map(|(_, method, op)| (*method, *op))
        .collect();
    assert_eq!(
        regions,
        [
            ("List", Op::Read),
            ("Show", Op::Read),
            ("Set", Op::Admin),
            ("Remove", Op::Admin),
            ("Log", Op::Admin)
        ]
    );
    // The attachments, their log and their history are read by any reader, set and
    // removed by a writer, whose right to the subject the handler checks, and redacted by
    // an admin.
    let attachments: Vec<(&str, Op)> = CLASSES
        .iter()
        .filter(|(service, _, _)| *service == urd_proto::ATTACH_SERVICE)
        .map(|(_, method, op)| (*method, *op))
        .collect();
    assert_eq!(
        attachments,
        [
            ("Set", Op::Write),
            ("Get", Op::Read),
            ("List", Op::Read),
            ("Remove", Op::Write),
            ("Redact", Op::Admin),
            ("Log", Op::Read),
            ("History", Op::Read)
        ]
    );
    for (service, method, op) in CLASSES {
        assert_eq!(urd_rpc::class(service, method), Some(*op));
        if [urd_proto::REGIONS_SERVICE, urd_proto::ATTACH_SERVICE].contains(service)
            || *method == "SetRefRules"
        {
            continue;
        }
        // The writes are the methods whose names begin with a verb that writes: a table
        // edited by mistake, or a write named as one and classed a read, shows here.
        let verb: String = method
            .chars()
            .enumerate()
            .take_while(|(i, c)| *i == 0 || c.is_lowercase())
            .map(|(_, c)| c)
            .collect();
        let writes = [
            "Put", "Create", "Make", "Move", "Declare", "Map", "Restore", "Delete", "Land",
            "Commit", "Revert", "Graft", "Amend", "Sync", "Set", "Undelete",
        ]
        .contains(&verb.as_str());
        assert_eq!(
            *op,
            if writes { Op::Write } else { Op::Read },
            "{service}/{method}"
        );
    }
    assert_eq!(urd_rpc::class(urd_proto::SERVICE, "Unknown"), None);
}

#[test]
fn a_token_calls_every_method_its_op_allows_and_no_other() {
    run(async {
        let checked = Checked::start().await;
        let tokens = Op::ALL.map(|op| (op, checked.token(mono(), op)));
        let reads = CLASSES.iter().filter(|(_, _, op)| *op == Op::Read).count();
        assert!(reads > 10 && reads < CLASSES.len(), "{reads}");
        for (service, method, needed) in CLASSES {
            for (op, token) in &tokens {
                let answer = call_json(&checked, service, method, token.as_str()).await;
                if op >= needed {
                    assert!(
                        !answer.starts_with("HTTP/1.1 401") && !answer.starts_with("HTTP/1.1 403"),
                        "{method}, a {needed}, refused to a {op} token: {answer}"
                    );
                } else {
                    assert!(
                        answer.starts_with("HTTP/1.1 403"),
                        "{method}, a {needed}, not denied to a {op} token: {answer}"
                    );
                }
            }
        }
        checked.server.stop().await;
    });
}

/// The status line of the answer to a Connect call in JSON of `method` of `service` on
/// `mono`, of an empty message, with the bearer `token`.
async fn call_json(checked: &Checked, service: &str, method: &str, token: &str) -> String {
    let mut stream = checked
        .env
        .net()
        .connect("127.0.0.1", checked.server.port)
        .await
        .unwrap();
    let head = format!(
        "POST /mono/{service}/{method} HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/json\r\nContent-Length: 2\r\n\
         Authorization: Bearer {token}\r\nConnection: close\r\n\r\n{{}}"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), stream.read_to_end(&mut answer))
        .await
        .unwrap()
        .unwrap();
    String::from_utf8_lossy(&answer)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn a_token_narrowed_by_its_holder_is_honoured_as_it_is() {
    run(async {
        let checked = Checked::start().await;
        let wide = checked.token(Repos::All, Op::Write);
        let narrow = wide
            .narrow(
                &checked.env,
                &[
                    Narrowing::AtMost(Op::Read),
                    Narrowing::Repo("mono".to_owned()),
                ],
            )
            .unwrap();
        let mono = checked.client("mono").with_token(&narrow);
        mono.has_contents(&[ContentId::of(b"x")]).await.unwrap();
        assert_eq!(
            kind(mono.put_contents(vec![content(7)]).await),
            TransportKind::Denied
        );
        let web = checked.client("web").with_token(&narrow);
        assert_eq!(
            kind(web.has_contents(&[]).await),
            TransportKind::NoRepository
        );
        // The token it came from still writes both.
        for repo in ["mono", "web"] {
            let client = checked.client(repo).with_token(&wide);
            client.put_contents(vec![content(7)]).await.unwrap();
        }
        checked.server.stop().await;
    });
}

#[test]
fn a_revoked_token_is_refused_from_the_next_call() {
    run(async {
        let checked = Checked::start().await;
        let token = checked.token(mono(), Op::Read);
        let client = checked.client("mono").with_token(&token);
        client.has_contents(&[]).await.unwrap();
        checked
            .verifier
            .revoke(Revoked::none().with(&token.ids().unwrap()[0]).unwrap());
        assert_eq!(
            kind(client.has_contents(&[]).await),
            TransportKind::Unauthenticated
        );
        checked.verifier.revoke(Revoked::none());
        client.has_contents(&[]).await.unwrap();
        checked.server.stop().await;
    });
}

#[test]
fn the_failures_read_as_people_read_them() {
    for (kind, words) in [
        (TransportKind::Unauthenticated, "token"),
        (TransportKind::Denied, "allow"),
    ] {
        let text = Error::Transport(Transport {
            kind,
            detail: String::new(),
        })
        .to_string();
        assert!(text.contains(words), "{text}");
        assert!(!kind.is_retry());
    }
}
