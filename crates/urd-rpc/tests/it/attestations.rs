//! The attestations over the wire, `urd.attest.v1.Attestations`: on a server that checks
//! tokens and whose repository acts for each caller, an attestation is the token's user's
//! whatever the call holds, any token that reads attests, lists and reads the log, and an
//! attestation is revoked by its author or an admin alone; each attestation says whether
//! its token wrote the repository; and every answer and refusal is the engine's, as a
//! client in the server's process would have it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use common::{MemEngine, Server, changeset, content, encoded, path, run, write};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use urd_auth::{Grant, Op, Repos, RootKey, Token, Verifier};
use urd_engine::{
    About, Attestation, AttestationKind, AttestationRefusal, Attestations, Engine, Error, MAX_NOTE,
    Refusal, RepoApi, Subject, Transport, TransportKind, WorkspaceName,
};
use urd_env::{Env, Net, RealEnv};
use urd_meta::MemMeta;
use urd_rpc::{Guard, RemoteClient, Resolve, ServiceOptions};
use urd_store::MemObjects;
use urd_types::agent::{Agent, AgentId, AgentProgram, Model};
use urd_types::id::ChangesetId;

/// The repository `mono`, served to each caller as an engine that acts for them, and knows
/// whether they write it as the guard said, as the daemon serves it.
struct Acting {
    engine: Arc<MemEngine<RealEnv>>,
}

impl Resolve for Acting {
    type Repo = MemEngine<RealEnv>;

    fn resolve(&self, name: &str) -> Option<Arc<Self::Repo>> {
        (name == "mono").then(|| Arc::clone(&self.engine))
    }

    fn resolve_for(&self, name: &str, extensions: &http::Extensions) -> Option<Arc<Self::Repo>> {
        let engine = self.resolve(name)?;
        Some(match extensions.get::<urd_auth::Caller>() {
            Some(caller) => {
                let writes = extensions
                    .get::<urd_rpc::Writes>()
                    .is_some_and(|writes| writes.0);
                Arc::new(
                    (*engine)
                        .clone()
                        .checked_for(caller.user.clone())
                        .writing(writes),
                )
            }
            None => engine,
        })
    }
}

/// A server of `mono` that checks the tokens of its key, with a first changeset.
struct Checked {
    env: RealEnv,
    key: RootKey,
    engine: Arc<MemEngine<RealEnv>>,
    head: ChangesetId,
    server: Server,
}

impl Checked {
    async fn start() -> Self {
        let env = RealEnv::new();
        let key = RootKey::generate(&env).unwrap();
        let verifier = Arc::new(Verifier::new(key.public()));
        let (engine, _) = Engine::init(env.clone(), MemObjects::new(), MemMeta::new())
            .await
            .unwrap();
        let head = first_changeset(&engine).await;
        let engine = Arc::new(engine);
        let options = ServiceOptions::default().with_interceptor(Arc::new(Guard::repositories(
            env.clone(),
            Arc::clone(&verifier),
        )));
        let acting = Acting {
            engine: Arc::clone(&engine),
        };
        let server = Server::with_router(&env, urd_rpc::router_with(acting, &options)).await;
        Self {
            env,
            key,
            engine,
            head,
            server,
        }
    }

    /// A token of `user` for `repo` that allows `op`.
    fn token(&self, user: &str, repo: &str, op: Op) -> Token {
        self.key
            .mint(
                &self.env,
                &Grant {
                    user: user.to_owned(),
                    repos: Repos::One(repo.to_owned()),
                    op,
                    expires: self.env.now() + Duration::from_hours(1),
                },
            )
            .unwrap()
    }

    /// A client of `mono` with a token of `user` that allows `op`.
    fn client(&self, user: &str, op: Op) -> RemoteClient {
        let token = self.token(user, "mono", op);
        self.server.client(&self.env, "mono").with_token(&token)
    }
}

/// A first changeset in the default workspace of `engine`, with two files.
async fn first_changeset(engine: &MemEngine<RealEnv>) -> ChangesetId {
    engine
        .put_contents(vec![content(1), content(2)])
        .await
        .unwrap();
    let changes = BTreeMap::from([
        (path("README"), write(&content(1))),
        (path("src/lib.rs"), write(&content(2))),
    ]);
    let (bytes, head) = encoded(&changeset(&[], changes, 1_767_225_600_000));
    engine
        .create_changesets(&WorkspaceName::default_workspace(), vec![bytes], 1)
        .await
        .unwrap();
    head
}

fn kind(text: &str) -> AttestationKind {
    AttestationKind::new(text).unwrap()
}

/// The refusal of a call of a repository.
fn refused<T: std::fmt::Debug>(result: Result<T, Error>) -> Refusal {
    match result {
        Err(Error::Refused(refusal)) => refusal,
        other => panic!("not a refusal: {other:?}"),
    }
}

/// The refusal of a call on attestations.
fn attestation_refused<T: std::fmt::Debug>(result: Result<T, Error>) -> AttestationRefusal {
    match refused(result) {
        Refusal::Attestation(why) => why,
        other => panic!("not a refusal of attestations: {other:?}"),
    }
}

/// The kind of the failure of a call that failed on its way.
fn transport<T: std::fmt::Debug>(result: Result<T, Error>) -> TransportKind {
    match result {
        Err(Error::Transport(Transport { kind, .. })) => kind,
        other => panic!("not a failure on the way: {other:?}"),
    }
}

/// `listed` with the time it was read left out, which two reads never share.
fn timeless(listed: &Attestations) -> Attestations {
    Attestations {
        now: 0,
        ..listed.clone()
    }
}

#[test]
fn an_attestation_over_the_wire_is_the_token_users() {
    run(async {
        let checked = Checked::start().await;
        let head = checked.head;
        let ada = checked.client("ada", Op::Read);
        let made = ada
            .attest(
                head,
                About::Change,
                &AttestationKind::approval(),
                Some("looks right"),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(made.by, "ada");
        assert_eq!(made.note.as_deref(), Some("looks right"));
        let ci = checked.client("ci", Op::Write);
        let passed = ci
            .attest(head, About::Tree, &kind("ci/linux"), None, None, None)
            .await
            .unwrap();
        assert_eq!(passed.by, "ci");
        // What the repository keeps is what each was answered.
        let kept = checked.engine.attestations(head).await.unwrap();
        assert_eq!(kept.of_change, std::slice::from_ref(&made));
        assert_eq!(kept.of_tree, std::slice::from_ref(&passed));
        assert_eq!(kept.patch, {
            let Subject::Change(patch) = made.subject else {
                panic!("{made:?}")
            };
            patch
        });
        assert_eq!(passed.subject, Subject::Tree(kept.tree));
        // A request that names an author is read without it: the server stamps the token's
        // user.
        let token = checked.token("ada", "mono", Op::Read);
        let body = format!(
            r#"{{"changeset":"{}","kind":"security-review","by":"mallory"}}"#,
            base64(head.hash().as_bytes())
        );
        let answer = call_json(&checked, "Attest", &body, token.as_str()).await;
        let listed = checked.engine.attestations(head).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        let review = listed
            .of_change
            .iter()
            .find(|a| a.kind.as_str() == "security-review")
            .unwrap();
        assert_eq!(review.by, "ada");
        assert!(listed.of_change.iter().all(|a| a.by == "ada"));
        checked.server.stop().await;
    });
}

#[test]
fn an_agents_attestation_crosses_the_wire_with_its_agent_and_keeps_its_own_place() {
    run(async {
        let checked = Checked::start().await;
        let head = checked.head;
        let approval = AttestationKind::approval();
        let ada = checked.client("ada", Op::Write);
        let agent = Agent {
            model: Model::new("acme,large,2.1-rc").unwrap(),
            id: Some(AgentId::new("run-7").unwrap()),
            program: Some(AgentProgram::new("acme-cli/3.1").unwrap()),
        };
        let person = ada
            .attest(head, About::Change, &approval, None, None, None)
            .await
            .unwrap();
        let made = ada
            .attest(head, About::Change, &approval, None, None, Some(&agent))
            .await
            .unwrap();
        assert_eq!(made.by, "ada");
        assert_eq!(made.agent.as_ref(), Some(&agent));
        let tree = ada
            .attest_tree(
                checked.engine.root_tree(head).await.unwrap(),
                &kind("ci"),
                None,
                None,
                Some(&agent),
            )
            .await
            .unwrap();
        assert_eq!(tree.agent.as_ref(), Some(&agent));
        // Kept as answered, beside the person's.
        let kept = checked.engine.attestations(head).await.unwrap();
        assert_eq!(kept.of_change, [person.clone(), made.clone()]);
        assert_eq!(
            timeless(&ada.attestations(head).await.unwrap()),
            timeless(&kept)
        );
        // Revoked by its model and id, whatever program the call names: the person's stays.
        let named = Agent {
            program: None,
            ..agent.clone()
        };
        let revoked = ada
            .revoke(head, About::Change, &approval, "ada", Some(&named))
            .await
            .unwrap();
        assert_eq!(revoked.agent.as_ref(), Some(&agent));
        let kept = checked.engine.attestations(head).await.unwrap();
        assert!(kept.of_change[0].revoked.is_none());
        assert!(kept.of_change[1].revoked.is_some());
        // A model that breaks its form, in a request, is a bad request.
        let token = checked.token("ada", "mono", Op::Write);
        let body = format!(
            r#"{{"changeset":"{}","kind":"approval","agent":{{"model":"acme,large"}}}}"#,
            base64(head.hash().as_bytes())
        );
        let answer = call_json(&checked, "Attest", &body, token.as_str()).await;
        assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
        assert!(answer.contains("no version"), "{answer}");
        checked.server.stop().await;
    });
}

#[test]
fn an_attestation_over_the_wire_says_whether_its_token_writes_the_repository() {
    run(async {
        let checked = Checked::start().await;
        let head = checked.head;
        let approval = AttestationKind::approval();
        let mut marks = Vec::new();
        for (user, op) in [("rita", Op::Read), ("bob", Op::Write), ("root", Op::Admin)] {
            let made = checked
                .client(user, op)
                .attest(head, About::Change, &approval, None, None, None)
                .await
                .unwrap();
            marks.push((made.by.clone(), made.writer));
        }
        let expected = [
            ("rita".to_owned(), false),
            ("bob".to_owned(), true),
            ("root".to_owned(), true),
        ];
        assert_eq!(marks, expected);
        // Kept so, and listed so to any reader.
        let listed = checked
            .client("ada", Op::Read)
            .attestations(head)
            .await
            .unwrap();
        let mut kept: Vec<(String, bool)> = listed
            .of_change
            .iter()
            .map(|made| (made.by.clone(), made.writer))
            .collect();
        kept.sort();
        let mut sorted = expected.to_vec();
        sorted.sort();
        assert_eq!(kept, sorted);
        assert_eq!(
            checked.engine.attestations(head).await.unwrap().of_change,
            listed.of_change
        );
        // A tree's too, and the request has no say: a reader's call that claims to write
        // is kept as a reader's.
        let token = checked.token("rita", "mono", Op::Read);
        let body = format!(
            r#"{{"changeset":"{}","about":"ABOUT_TREE","kind":"ci","writer":true}}"#,
            base64(head.hash().as_bytes())
        );
        let answer = call_json(&checked, "Attest", &body, token.as_str()).await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(!answer.contains("\"writer\""), "{answer}");
        let tree = checked.engine.attestations(head).await.unwrap().of_tree;
        assert_eq!(tree.len(), 1);
        assert!(!tree[0].writer);
        checked.server.stop().await;
    });
}

#[test]
fn a_token_that_reads_attests_lists_reads_the_log_and_revokes_its_own() {
    run(async {
        let checked = Checked::start().await;
        let head = checked.head;
        let ada = checked.client("ada", Op::Read);
        let made = ada
            .attest(
                head,
                About::Change,
                &AttestationKind::approval(),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let listed = ada.attestations(head).await.unwrap();
        assert_eq!(listed.of_change, std::slice::from_ref(&made));
        let revoked = ada
            .revoke(
                head,
                About::Change,
                &AttestationKind::approval(),
                "ada",
                None,
            )
            .await
            .unwrap();
        let by = revoked.revoked.as_ref().map(|r| r.by.as_str());
        assert_eq!(by, Some("ada"));
        let log = ada.attestation_log(None, 10).await.unwrap();
        let logged: Vec<&Attestation> = log.entries.iter().map(|e| &e.attestation).collect();
        assert_eq!(logged, [&made, &revoked]);
        assert!(!log.more);
        checked.server.stop().await;
    });
}

#[test]
fn an_attestation_is_revoked_by_its_author_or_an_admin_alone() {
    run(async {
        let checked = Checked::start().await;
        let head = checked.head;
        let approval = AttestationKind::approval();
        let ada = checked.client("ada", Op::Read);
        ada.attest(head, About::Change, &approval, None, None, None)
            .await
            .unwrap();
        // A writer is no admin: another's attestation is not theirs to revoke.
        let paul = checked.client("paul", Op::Write);
        let refusal = attestation_refused(
            paul.revoke(head, About::Change, &approval, "ada", None)
                .await,
        );
        assert_eq!(
            refusal,
            AttestationRefusal::NotAuthor {
                by: "ada".to_owned()
            }
        );
        let kept = checked.engine.attestations(head).await.unwrap();
        assert!(kept.of_change[0].revoked.is_none());
        // An admin revokes any, and is named as who did.
        let grace = checked.client("grace", Op::Admin);
        let revoked = grace
            .revoke(head, About::Change, &approval, "ada", None)
            .await
            .unwrap();
        assert_eq!(revoked.by, "ada");
        let by = revoked.revoked.as_ref().map(|r| r.by.as_str());
        assert_eq!(by, Some("grace"));
        // An attestation that is not there is missing, to an admin as to its author.
        let refusal = attestation_refused(
            grace
                .revoke(head, About::Tree, &approval, "ada", None)
                .await,
        );
        assert!(
            matches!(refusal, AttestationRefusal::Missing { ref by, .. } if by == "ada"),
            "{refusal:?}"
        );
        checked.server.stop().await;
    });
}

#[test]
fn a_call_without_a_token_that_reads_the_repository_attests_nothing() {
    run(async {
        let checked = Checked::start().await;
        let head = checked.head;
        let approval = AttestationKind::approval();
        let anonymous = checked.server.client(&checked.env, "mono");
        assert_eq!(
            transport(
                anonymous
                    .attest(head, About::Change, &approval, None, None, None)
                    .await
            ),
            TransportKind::Unauthenticated
        );
        let token = checked.token("ada", "other", Op::Admin);
        let elsewhere = checked
            .server
            .client(&checked.env, "mono")
            .with_token(&token);
        assert_eq!(
            transport(
                elsewhere
                    .attest(head, About::Change, &approval, None, None, None)
                    .await
            ),
            TransportKind::NoRepository
        );
        assert_eq!(
            transport(elsewhere.attestations(head).await),
            TransportKind::NoRepository
        );
        assert_eq!(
            transport(elsewhere.attestation_log(None, 1).await),
            TransportKind::NoRepository
        );
        assert_eq!(
            transport(
                elsewhere
                    .revoke(head, About::Change, &approval, "ada", None)
                    .await
            ),
            TransportKind::NoRepository
        );
        let kept = checked.engine.attestations(head).await.unwrap();
        assert!(kept.of_change.is_empty() && kept.of_tree.is_empty());
        checked.server.stop().await;
    });
}

#[test]
fn the_answers_and_refusals_over_the_wire_are_the_engines() {
    run(async {
        let env = RealEnv::new();
        let (engine, _) = Engine::init(env.clone(), MemObjects::new(), MemMeta::new())
            .await
            .unwrap();
        let head = first_changeset(&engine).await;
        let local = Arc::new(engine.acting_for("ada"));
        let server = Server::start(&env, vec![("mono", Arc::clone(&local))]).await;
        let remote = server.client(&env, "mono");
        let approval = AttestationKind::approval();
        // Made over the wire, as the engine keeps it.
        let made = remote
            .attest(
                head,
                About::Change,
                &approval,
                Some("fine"),
                Some(4_102_444_800_000),
                None,
            )
            .await
            .unwrap();
        let listed = remote.attestations(head).await.unwrap();
        assert_eq!(
            timeless(&listed),
            timeless(&local.attestations(head).await.unwrap())
        );
        assert_eq!(listed.of_change, [made]);
        remote
            .attest(head, About::Tree, &kind("ci/linux"), None, Some(1), None)
            .await
            .unwrap();
        let listed = remote.attestations(head).await.unwrap();
        assert!(listed.of_tree[0].is_expired_at(listed.now));
        remote
            .revoke(head, About::Tree, &kind("ci/linux"), "ada", None)
            .await
            .unwrap();
        // The log, page by page, as the engine's.
        for limit in [1, 2, 10] {
            let mut after = None;
            loop {
                let here = remote.attestation_log(after, limit).await.unwrap();
                assert_eq!(here, local.attestation_log(after, limit).await.unwrap());
                match (here.more, here.entries.last()) {
                    (true, Some(last)) => after = Some(last.sequence),
                    _ => break,
                }
            }
        }
        // Each refusal, as the engine gives it.
        let unknown = ChangesetId::from_hash(urd_types::Hash::from_bytes([7; 32]));
        let long = "n".repeat(MAX_NOTE + 1);
        let calls: Vec<(Result<Attestation, Error>, Result<Attestation, Error>)> = vec![
            (
                remote
                    .attest(unknown, About::Change, &approval, None, None, None)
                    .await,
                local
                    .attest(unknown, About::Change, &approval, None, None, None)
                    .await,
            ),
            (
                remote
                    .attest(head, About::Change, &approval, Some(&long), None, None)
                    .await,
                local
                    .attest(head, About::Change, &approval, Some(&long), None, None)
                    .await,
            ),
            (
                remote
                    .revoke(head, About::Change, &approval, "grace", None)
                    .await,
                local
                    .revoke(head, About::Change, &approval, "grace", None)
                    .await,
            ),
            (
                remote
                    .revoke(unknown, About::Tree, &approval, "ada", None)
                    .await,
                local
                    .revoke(unknown, About::Tree, &approval, "ada", None)
                    .await,
            ),
        ];
        for (remote, local) in calls {
            assert_eq!(format!("{remote:?}"), format!("{local:?}"));
            assert!(remote.is_err());
        }
        assert_eq!(
            format!("{:?}", remote.attestations(unknown).await),
            format!("{:?}", local.attestations(unknown).await)
        );
        assert_eq!(
            refused(remote.attestation_log(None, 0).await),
            Refusal::ZeroLimit
        );
        server.stop().await;
    });
}

#[test]
fn a_server_whose_repository_acts_for_no_one_attests_nothing() {
    run(async {
        let env = RealEnv::new();
        let (engine, _) = Engine::init(env.clone(), MemObjects::new(), MemMeta::new())
            .await
            .unwrap();
        let head = first_changeset(&engine).await;
        let server = Server::start(&env, vec![("mono", Arc::new(engine))]).await;
        let remote = server.client(&env, "mono");
        let approval = AttestationKind::approval();
        assert_eq!(
            attestation_refused(
                remote
                    .attest(head, About::Change, &approval, None, None, None)
                    .await
            ),
            AttestationRefusal::NoUser
        );
        assert_eq!(
            attestation_refused(
                remote
                    .revoke(head, About::Change, &approval, "ada", None)
                    .await
            ),
            AttestationRefusal::NoUser
        );
        server.stop().await;
    });
}

/// The bytes `bytes` in base64, as JSON writes bytes.
fn base64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// The answer to a Connect call in JSON of `method` of the attestations of `mono`, of the
/// message `body`, with the bearer `token`: its status line and the rest.
async fn call_json(checked: &Checked, method: &str, body: &str, token: &str) -> String {
    let mut stream = checked
        .env
        .net()
        .connect("127.0.0.1", checked.server.port)
        .await
        .unwrap();
    let head = format!(
        "POST /mono/{}/{method} HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\
         Authorization: Bearer {token}\r\nConnection: close\r\n\r\n{body}",
        urd_proto::ATTEST_SERVICE,
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    String::from_utf8_lossy(&answer).into_owned()
}
