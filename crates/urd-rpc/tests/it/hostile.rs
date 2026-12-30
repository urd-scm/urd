//! A server trusts no client: a request that does not decode, an id of the wrong length, an
//! object that is not in its canonical encoding, a name that is not one. Each is refused,
//! and the repository is as it was: the same state, the same objects.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::sync::Arc;

use common::{Repo, Server, changeset, content, encoded, path, run, write};
use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use connectrpc::{ConnectError, ErrorCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use urd_engine::state::encode_tag;
use urd_engine::{ChangesetRefusal, Error, Refusal, RepoApi, Tag, WorkspaceName};
use urd_env::{Env, Net, RealEnv, StreamOf};
use urd_proto::v1 as pb;
use urd_types::cbor::DecodeError;
use urd_types::object::ObjectError;

/// A client of the generated code alone, which sends what it is given.
fn raw(server: &Server) -> pb::RepoClient<SharedHttp2Connection> {
    let connection = Http2Connection::lazy_plaintext(
        format!("http://127.0.0.1:{}", server.port).parse().unwrap(),
    )
    .shared(16);
    pb::RepoClient::new(
        connection,
        ClientConfig::new(server.url("mono").parse().unwrap()),
    )
}

/// That `error` is a refusal of the request itself, which carries no repository's error.
fn refused_request(error: &ConnectError) {
    assert_eq!(error.code, ErrorCode::InvalidArgument, "{error:?}");
    assert!(
        error
            .details
            .iter()
            .all(|detail| !detail.type_url.ends_with(urd_proto::ERROR_DETAIL)),
        "{error:?}"
    );
}

/// A repository that holds a changeset, served; and what it holds.
async fn served(env: &RealEnv) -> (Repo<RealEnv>, Server, String) {
    let repo = Repo::new(env.clone()).await;
    repo.engine.put_contents(vec![content(1)]).await.unwrap();
    let (bytes, _) = encoded(&changeset(&[], [(path("a"), write(&content(1)))].into(), 1));
    let workspace = WorkspaceName::default_workspace();
    repo.engine
        .create_changesets(&workspace, vec![bytes], 1)
        .await
        .unwrap();
    let server = Server::start(env, vec![("mono", Arc::clone(&repo.engine))]).await;
    let before = state(&repo).await;
    (repo, server, before)
}

/// All a repository holds, as text.
async fn state(repo: &Repo<RealEnv>) -> String {
    format!("{:?} {}", repo.dump().await, repo.counts())
}

/// The status line of the answer to an HTTP/1.1 request of `body` to the method `method`.
async fn post(stream: &mut StreamOf<RealEnv>, method: &str, body: &[u8]) -> String {
    let head = format!(
        "POST /mono/urd.repo.v1.Repo/{method} HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/proto\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    let answer = String::from_utf8_lossy(&answer);
    answer.lines().next().unwrap_or_default().to_owned()
}

#[test]
fn bytes_that_do_not_decode_are_refused() {
    run(async {
        let env = RealEnv::new();
        let (repo, server, before) = served(&env).await;
        // Sent the same way, a request that decodes but holds an id of two bytes is refused,
        // and one that asks for nothing is answered.
        let mut stream = env.net().connect("127.0.0.1", server.port).await.unwrap();
        let status = post(&mut stream, "HasContents", b"\x0a\x02ab").await;
        assert!(status.starts_with("HTTP/1.1 400"), "{status}");
        let mut stream = env.net().connect("127.0.0.1", server.port).await.unwrap();
        let status = post(&mut stream, "HasContents", b"").await;
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        for (method, body) in [
            ("PutContents", &b"\xff\xff\xff\xff"[..]),
            ("HasContents", &b"\x0a\x80"[..]),
            ("CreateChangesets", &b"\x12\x05ab"[..]),
        ] {
            let mut stream = env.net().connect("127.0.0.1", server.port).await.unwrap();
            let status = post(&mut stream, method, body).await;
            assert!(status.starts_with("HTTP/1.1 400"), "{method}: {status}");
        }
        assert_eq!(state(&repo).await, before);
        server.stop().await;
    });
}

#[test]
fn ids_of_the_wrong_length_are_refused() {
    run(async {
        let env = RealEnv::new();
        let (repo, server, before) = served(&env).await;
        let client = raw(&server);
        for ids in [
            vec![vec![0; 31]],
            vec![vec![0; 33]],
            vec![Vec::new()],
            vec![vec![1; 32], vec![2; 3]],
        ] {
            let request = pb::HasContentsRequest {
                ids,
                ..Default::default()
            };
            refused_request(&client.has_contents(request).await.unwrap_err());
        }
        let request = pb::MakeRefRequest {
            name: "main".into(),
            head: vec![9; 20],
            ..Default::default()
        };
        refused_request(&client.make_ref(request).await.unwrap_err());
        let request = pb::ContentsOfGitBlobsRequest {
            blobs: vec![vec![0; 32]],
            ..Default::default()
        };
        refused_request(&client.contents_of_git_blobs(request).await.unwrap_err());
        let request = pb::DeclareSourceRequest {
            source: "git".into(),
            config: vec![1; 31],
            ..Default::default()
        };
        refused_request(&client.declare_source(request).await.unwrap_err());
        assert_eq!(state(&repo).await, before);
        server.stop().await;
    });
}

#[test]
fn names_and_paths_that_are_not_are_refused() {
    run(async {
        let env = RealEnv::new();
        let (repo, server, before) = served(&env).await;
        let client = raw(&server);
        let request = pb::MakeRefRequest {
            name: "bad..name".into(),
            head: vec![9; 32],
            ..Default::default()
        };
        refused_request(&client.make_ref(request).await.unwrap_err());
        let request = pb::CreateChangesetsRequest {
            workspace: "NOT A WORKSPACE".into(),
            changesets: vec![b"x".to_vec()],
            expected: 1,
            ..Default::default()
        };
        refused_request(&client.create_changesets(request).await.unwrap_err());
        let request = pb::EntryRequest {
            at: vec![0; 32],
            path: "a//b".into(),
            ..Default::default()
        };
        refused_request(&client.entry(request).await.unwrap_err());
        let request = pb::FindChangesetsRequest {
            prefix: "xyz".into(),
            ..Default::default()
        };
        refused_request(&client.find_changesets(request).await.unwrap_err());
        let request = pb::MakeRefRequest {
            name: "main".into(),
            head: vec![9; 32],
            rules: buffa::MessageField::some(pb::RefRules {
                moves: buffa::EnumValue::Unknown(9),
                ..Default::default()
            }),
            ..Default::default()
        };
        refused_request(&client.make_ref(request).await.unwrap_err());
        assert_eq!(state(&repo).await, before);
        server.stop().await;
    });
}

/// The bytes of `changeset`, with its time written in more bytes than it needs: CBOR that
/// is not canonical.
fn not_canonical() -> Vec<u8> {
    let (bytes, _) = encoded(&changeset(
        &[],
        [(path("b"), write(&content(1)))].into(),
        0x1234_5678,
    ));
    let shortest = [0x1a, 0x12, 0x34, 0x56, 0x78];
    let at = bytes
        .windows(shortest.len())
        .position(|window| window == shortest)
        .expect("the time in four bytes");
    let mut longer = bytes[..at].to_vec();
    longer.extend([0x1b, 0, 0, 0, 0, 0x12, 0x34, 0x56, 0x78]);
    longer.extend(&bytes[at + shortest.len()..]);
    longer
}

#[test]
fn objects_that_are_not_in_their_canonical_encoding_are_refused() {
    run(async {
        let env = RealEnv::new();
        let (repo, server, before) = served(&env).await;
        let remote = server.client(&env, "mono");
        let bytes = not_canonical();
        let id = common::encoded_id(&bytes);
        let answer = remote.put_changesets(vec![bytes.clone()]).await;
        let expected = Refusal::Changeset {
            index: 0,
            id,
            why: Box::new(ChangesetRefusal::Undecodable(ObjectError::Cbor(
                DecodeError::NonShortest,
            ))),
        };
        match answer {
            Err(Error::Refused(refusal)) => assert_eq!(refusal, expected),
            other => panic!("{other:?}"),
        }
        let answer = remote.put_change_lists(vec![bytes]).await;
        assert!(
            matches!(
                answer,
                Err(Error::Refused(Refusal::NotAChangeList { index: 0, .. }))
            ),
            "{answer:?}"
        );

        // A tag: its bytes must be the ones the repository keeps for it.
        let client = raw(&server);
        let head = repo
            .engine
            .workspace(&WorkspaceName::default_workspace())
            .await
            .unwrap()
            .unwrap()
            .head
            .unwrap();
        let mut tag = encode_tag(&Tag {
            changeset: head,
            annotation: None,
        });
        tag.push(0);
        let request = pb::MakeTagRequest {
            name: "v1".into(),
            tag,
            ..Default::default()
        };
        refused_request(&client.make_tag(request).await.unwrap_err());
        assert_eq!(state(&repo).await, before);
        server.stop().await;
    });
}
