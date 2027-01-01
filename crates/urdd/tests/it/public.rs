//! Public repositories and what a caller learns of the others, through a real server: a
//! public repository is read by anyone, with a token or without one, as no one, who never
//! writes it, reads no region's folders and attests nothing; going private stops a reader
//! with no token at its next call; a repository the caller may not read answers as one that
//! is not there, byte for byte; and what each caller may do, by call.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::path::Path;
use std::time::Duration;

use common::signin::{create_repo, failure, list_repos, set_public};
use common::{Running, changeset_of, default_workspace, folder_with, raw, run};
use urd_auth::{Op, Repos, Rights, Token};
use urd_engine::{Error, RefName, RefRules, Refusal, Region, RepoApi, TransportKind};
use urd_env::{Env as _, RealEnv};
use urd_rpc::RemoteClient;
use urd_store::{Namespace, RegionId};
use urd_types::id::ContentId;
use urd_types::path::RepoPath;
use urdd::Config;

/// A token of `user`, signed by the folder `dir`'s key, with `rights` filled in.
async fn token(dir: &Path, user: &str, fill: impl FnOnce(&mut Rights)) -> Token {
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
    urdd::folder::read_key(&env, dir)
        .await
        .unwrap()
        .mint_rights(&env, &rights)
        .unwrap()
}

/// A token of `user` that allows `op` on `repo`.
async fn on(dir: &Path, user: &str, repo: &str, op: Op) -> Token {
    token(dir, user, |rights| {
        rights.grants = vec![(Repos::One(repo.to_owned()), op)];
    })
    .await
}

fn hr() -> Namespace {
    Namespace::Region(RegionId::new("hr").unwrap())
}

const README: &[u8] = b"hello\n";
const WAGES: &[u8] = b"wages\n";

/// A served folder with `mono`, and the public repository `open`, made by the admin, with
/// `readme` on `main`, and the region `hr` over `people`, read by ada and written by grace,
/// which holds `people/pay.csv`.
async fn served() -> (common::Scratch, std::path::PathBuf, Running) {
    let (scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
    let running = Running::start_known(&dir).await;
    let admin = running.client("open");
    create_repo(&admin, "open", true, &[]).await.unwrap();
    let region = Region::new(
        RegionId::new("hr").unwrap(),
        RepoPath::new("people").unwrap(),
    )
    .reading(["ada"])
    .writing(["grace"]);
    admin.set_region(&region).await.unwrap();
    let grace = running
        .bare_client("open")
        .with_token(&on(&dir, "grace", "open", Op::Write).await);
    admin.put_contents(vec![README.to_vec()]).await.unwrap();
    grace
        .put_contents_in(&hr(), vec![WAGES.to_vec()])
        .await
        .unwrap();
    let bytes = changeset_of(&[], &[("readme", README), ("people/pay.csv", WAGES)], 1_000);
    let version = grace
        .workspace(&default_workspace())
        .await
        .unwrap()
        .map_or(0, |workspace| workspace.version);
    let head = grace
        .create_changesets(&default_workspace(), vec![bytes], version)
        .await
        .unwrap()
        .head;
    admin
        .make_ref(&main(), head, RefRules::default())
        .await
        .unwrap();
    (scratch, dir, running)
}

fn main() -> RefName {
    RefName::new("main").unwrap()
}

fn kind<T: std::fmt::Debug>(result: Result<T, Error>) -> TransportKind {
    failure(result).0
}

/// What `client` reads of `open`: its readme, and the wages of the region, or why not.
async fn reads(client: &RemoteClient) -> (Option<Vec<u8>>, Result<Option<Vec<u8>>, Error>) {
    let readme = client.read_content(ContentId::of(README)).await.unwrap();
    let wages = client.read_content_in(&hr(), ContentId::of(WAGES)).await;
    (readme, wages)
}

#[test]
fn anyone_reads_a_public_repository_as_no_one_and_never_writes_it() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let visitor = running.bare_client("open");
        let stranger = running
            .bare_client("open")
            .with_token(&on(&dir, "bob", "mono", Op::Admin).await);
        for caller in [&visitor, &stranger] {
            let refs = caller.refs(None, 10).await.unwrap();
            assert_eq!(refs.refs.len(), 1);
            let (readme, wages) = reads(caller).await;
            assert_eq!(readme.as_deref(), Some(README));
            match wages {
                Err(Error::Refused(Refusal::NotReader { .. })) => {}
                other => panic!("{other:?}"),
            }
            assert_eq!(caller.caller().await.unwrap(), None);
        }
        // Writes: none, nor an attestation, which records who calls.
        assert_eq!(
            kind(visitor.put_contents(vec![b"x".to_vec()]).await),
            TransportKind::Unauthenticated
        );
        assert_eq!(
            kind(stranger.put_contents(vec![b"x".to_vec()]).await),
            TransportKind::Denied
        );
        let attest = "POST /open/urd.attest.v1.Attestations/Attest HTTP/1.1\r\n\
                      Host: 127.0.0.1\r\nContent-Type: application/json\r\n\
                      Content-Length: 2\r\nConnection: close\r\n\r\n{}";
        let answer = raw(running.port, attest.as_bytes(), Duration::from_secs(5)).await;
        assert!(answer.contains("unauthenticated"), "{answer}");
        // A reader of the region by a token of its own reads it, as itself.
        let ada = running
            .bare_client("open")
            .with_token(&on(&dir, "ada", "open", Op::Read).await);
        assert_eq!(reads(&ada).await.1.unwrap().as_deref(), Some(WAGES));
        assert_eq!(ada.caller().await.unwrap().as_deref(), Some("ada"));
    });
}

#[test]
fn going_private_stops_a_reader_without_a_token_at_its_next_call() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let visitor = running.bare_client("open");
        let stranger = running
            .bare_client("open")
            .with_token(&on(&dir, "bob", "mono", Op::Admin).await);
        visitor.refs(None, 10).await.unwrap();
        let admin = running.client("mono");
        set_public(&admin, "open", false).await.unwrap();
        assert_eq!(
            kind(visitor.refs(None, 10).await),
            TransportKind::Unauthenticated
        );
        assert_eq!(
            kind(stranger.refs(None, 10).await),
            TransportKind::NoRepository
        );
        set_public(&admin, "open", true).await.unwrap();
        visitor.refs(None, 10).await.unwrap();
    });
}

/// The status line and the body of the answer to a call of `method` of `service` on the
/// repository `repo`, with the token `token` if given.
async fn answer(
    running: &Running,
    repo: &str,
    call: (&str, &str),
    token: Option<&Token>,
) -> String {
    let (service, method) = call;
    let authorization = token.map_or_else(String::new, |token| {
        format!("Authorization: Bearer {}\r\n", token.as_str())
    });
    let request = format!(
        "POST /{repo}/{service}/{method} HTTP/1.1\r\nHost: 127.0.0.1\r\n{authorization}\
         Content-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
    );
    let answer = raw(running.port, request.as_bytes(), Duration::from_secs(5)).await;
    let status = answer.lines().next().unwrap_or_default().to_owned();
    let body = answer.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    format!("{status}\n{body}")
}

#[test]
fn a_repository_the_caller_may_not_read_answers_as_one_that_is_not_there() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let stranger = on(&dir, "bob", "mono", Op::Admin).await;
        let calls = [
            ("urd.repo.v1.Repo", "Refs"),
            ("urd.repo.v1.Repo", "PutContents"),
            ("urd.repo.v1.Repo", "SetRefRules"),
            ("urd.watch.v1.Watch", "WatchWorkspaces"),
        ];
        let mut before = Vec::new();
        for call in calls {
            before.push(answer(&running, "secret", call, Some(&stranger)).await);
            before.push(answer(&running, "secret", call, None).await);
        }
        assert!(before[0].contains("not_found"), "{}", before[0]);
        assert!(
            before[0].contains("no repository named \\\"secret\\\""),
            "{}",
            before[0]
        );
        assert!(before[1].contains("unauthenticated"), "{}", before[1]);
        create_repo(&running.client("mono"), "secret", false, &[])
            .await
            .unwrap();
        let mut after = Vec::new();
        for call in calls {
            after.push(answer(&running, "secret", call, Some(&stranger)).await);
            after.push(answer(&running, "secret", call, None).await);
        }
        assert_eq!(before, after);
        // A reader learns it is there: a write it may not do is denied.
        let reader = on(&dir, "ada", "secret", Op::Read).await;
        let denied = answer(&running, "secret", calls[1], Some(&reader)).await;
        assert!(denied.contains("permission_denied"), "{denied}");
    });
}

/// What a call answered, in a word: `ok` for an answer of the repository, a refusal of its
/// own included; otherwise the refusal of the call before it.
fn word<T: std::fmt::Debug>(result: Result<T, Error>) -> &'static str {
    match result {
        Err(Error::Transport(transport)) => match transport.kind {
            TransportKind::Unauthenticated => "unauthenticated",
            TransportKind::Denied => "denied",
            TransportKind::NoRepository => "not found",
            kind => panic!("{kind:?}: {}", transport.detail),
        },
        _ => "ok",
    }
}

/// The word of a call of the service of repositories.
fn said<T>(result: Result<T, common::signin::Refused>) -> &'static str {
    match result.map_err(|refused| refused.code) {
        Ok(_) => "ok",
        Err(connectrpc::ErrorCode::Unauthenticated) => "unauthenticated",
        Err(connectrpc::ErrorCode::PermissionDenied) => "denied",
        Err(connectrpc::ErrorCode::NotFound) => "not found",
        Err(code) => panic!("{code:?}"),
    }
}

#[test]
fn what_each_caller_may_do_by_call() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let forge = token(&dir, "forge", |rights| {
            rights.create = true;
            rights.grants = vec![(Repos::Created, Op::Read)];
            rights.users = vec![Repos::Created];
            rights.mint = vec![Repos::Created];
        })
        .await;
        let as_forge = running.bare_client("mono").with_token(&forge);
        create_repo(&as_forge, "shut", false, &[]).await.unwrap();
        create_repo(&as_forge, "seen", true, &[]).await.unwrap();
        let callers: Vec<(&str, Option<Token>)> = vec![
            ("visitor", None),
            ("stranger", Some(on(&dir, "bob", "mono", Op::Admin).await)),
            (
                "reader",
                Some(token(&dir, "ada", |r| r.grants = reader()).await),
            ),
            (
                "writer",
                Some(token(&dir, "ada", |r| r.grants = writer()).await),
            ),
            (
                "owner",
                Some(token(&dir, "ada", |r| r.grants = owner()).await),
            ),
            ("forge", Some(forge)),
            ("admin", Some(running.token.clone())),
        ];
        let mut table = Vec::new();
        for (who, token) in &callers {
            for repo in ["shut", "seen"] {
                let client = match token {
                    Some(token) => running.bare_client(repo).with_token(token),
                    None => running.bare_client(repo),
                };
                let read = word(client.refs(None, 10).await);
                let write = word(client.put_contents(vec![b"x".to_vec()]).await);
                let admin = word(client.set_ref_rules(&main(), RefRules::default(), 0).await);
                let public = repo == "seen";
                let set = said(set_public(&client, repo, public).await);
                let listed = match list_repos(&client, false).await {
                    Ok(listed) => listed.iter().any(|listed| listed.name == repo).to_string(),
                    Err(refused) => format!("{:?}", refused.code),
                };
                table.push(format!(
                    "{who} {repo}: {read}, {write}, {admin}, {set}, {listed}"
                ));
            }
            let client = match token {
                Some(token) => running.bare_client("mono").with_token(token),
                None => running.bare_client("mono"),
            };
            let made = said(create_repo(&client, &format!("by-{who}"), false, &[]).await);
            table.push(format!("{who} makes: {made}"));
        }
        let expected = [
            "visitor shut: unauthenticated, unauthenticated, unauthenticated, unauthenticated, Unauthenticated",
            "visitor seen: ok, unauthenticated, unauthenticated, unauthenticated, Unauthenticated",
            "visitor makes: unauthenticated",
            "stranger shut: not found, not found, not found, not found, false",
            "stranger seen: ok, denied, denied, denied, true",
            "stranger makes: denied",
            "reader shut: ok, denied, denied, denied, true",
            "reader seen: ok, denied, denied, denied, true",
            "reader makes: denied",
            "writer shut: ok, ok, denied, denied, true",
            "writer seen: ok, ok, denied, denied, true",
            "writer makes: denied",
            "owner shut: ok, ok, ok, ok, true",
            "owner seen: ok, ok, ok, ok, true",
            "owner makes: denied",
            "forge shut: ok, denied, denied, ok, true",
            "forge seen: ok, denied, denied, ok, true",
            "forge makes: ok",
            "admin shut: ok, ok, ok, ok, true",
            "admin seen: ok, ok, ok, ok, true",
            "admin makes: ok",
        ];
        assert_eq!(table, expected);
    });
}

fn reader() -> Vec<(Repos, Op)> {
    vec![
        (Repos::One("shut".to_owned()), Op::Read),
        (Repos::One("seen".to_owned()), Op::Read),
    ]
}

fn writer() -> Vec<(Repos, Op)> {
    vec![
        (Repos::One("shut".to_owned()), Op::Write),
        (Repos::One("seen".to_owned()), Op::Write),
    ]
}

fn owner() -> Vec<(Repos, Op)> {
    vec![
        (Repos::One("shut".to_owned()), Op::Admin),
        (Repos::One("seen".to_owned()), Op::Admin),
    ]
}
