//! The attachments over the wire, `urd.attach.v1.Attachments`: on a server that checks
//! tokens and whose repository acts for each caller, an attachment is set by the token's
//! user; any token that reads reads them, their history, their old versions and their log;
//! a token that writes writes those of a change, those of a workspace its owner or an
//! admin, those of the repository an admin alone, and an admin alone redacts; every answer
//! and refusal is the engine's, as a client in the server's process would have it; and a
//! server of an earlier version, which keeps no history, is read as one.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::sync::Arc;
use std::time::Duration;

use common::{MemEngine, Server, run};
use urd_auth::{Grant, Op, Repos, RootKey, Token, Verifier};
use urd_engine::{
    AttachSubject, Attachment, AttachmentAction, AttachmentKind, AttachmentName, AttachmentRefusal,
    Engine, Error, KeptBy, MAX_ATTACHMENT_BYTES, Refusal, RepoApi, Transport, TransportKind,
    WorkspaceName,
};
use urd_env::{Env, RealEnv};
use urd_meta::MemMeta;
use urd_proto::attach::v1 as pt;
use urd_rpc::{Guard, RemoteClient, Resolve, ServiceOptions};
use urd_store::MemObjects;
use urd_types::id::{ChangeId, ContentId};

/// The repository `mono`, served to each caller as an engine that acts for them, as the
/// daemon serves it.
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
            Some(caller) => Arc::new((*engine).clone().checked_for(caller.user.clone())),
            None => engine,
        })
    }
}

/// A server of `mono` that checks the tokens of its key, with the workspace `feature` of
/// ada.
struct Checked {
    env: RealEnv,
    key: RootKey,
    engine: Arc<MemEngine<RealEnv>>,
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
        engine
            .clone()
            .acting_for("ada")
            .make_workspace(&feature(), None, None)
            .await
            .unwrap();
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

fn feature() -> WorkspaceName {
    WorkspaceName::new("feature").unwrap()
}

fn kind(text: &str) -> AttachmentKind {
    AttachmentKind::new(text).unwrap()
}

fn name(text: &str) -> AttachmentName {
    AttachmentName::new(text).unwrap()
}

fn change(n: u8) -> AttachSubject {
    AttachSubject::Change(ChangeId::from_bytes([n; 16]))
}

/// `bytes` put through `api`, and their id.
async fn put<A: RepoApi>(api: &A, bytes: &[u8]) -> ContentId {
    api.put_contents(vec![bytes.to_vec()]).await.unwrap();
    ContentId::of(bytes)
}

/// The refusal of a call of a repository.
fn refused<T: std::fmt::Debug>(result: Result<T, Error>) -> Refusal {
    match result {
        Err(Error::Refused(refusal)) => refusal,
        other => panic!("not a refusal: {other:?}"),
    }
}

/// The refusal of a call on attachments.
fn attachment_refused<T: std::fmt::Debug>(result: Result<T, Error>) -> AttachmentRefusal {
    match refused(result) {
        Refusal::Attachment(why) => why,
        other => panic!("not a refusal of attachments: {other:?}"),
    }
}

/// The kind of the failure of a call that failed on its way.
fn transport<T: std::fmt::Debug>(result: Result<T, Error>) -> TransportKind {
    match result {
        Err(Error::Transport(Transport { kind, .. })) => kind,
        other => panic!("not a failure on the way: {other:?}"),
    }
}

#[test]
fn an_attachment_over_the_wire_is_the_token_users_and_any_reader_reads_it() {
    run(async {
        let checked = Checked::start().await;
        let ci = checked.client("ci", Op::Write);
        let content = put(&ci, b"# plan\n").await;
        let set = ci
            .set_attachment(&change(1), &kind("plan"), &name("plan.md"), content, None)
            .await
            .unwrap();
        assert_eq!(set.by, "ci");
        assert_eq!(set.size, 7);
        // Kept as the repository keeps it, and read by any reader.
        let reader = checked.client("grace", Op::Read);
        assert_eq!(
            reader
                .attachment(&change(1), &kind("plan"), &name("plan.md"))
                .await
                .unwrap(),
            Some(set.clone())
        );
        assert_eq!(
            checked.engine.attachments(&change(1), None).await.unwrap(),
            std::slice::from_ref(&set)
        );
        assert_eq!(
            reader
                .attachments(&change(1), Some(&kind("plan")))
                .await
                .unwrap(),
            std::slice::from_ref(&set)
        );
        let log = reader.attachment_log(None, 10).await.unwrap();
        assert_eq!(log.entries.len(), 1);
        assert_eq!(log.entries[0].by.as_deref(), Some("ci"));
        assert_eq!(log.entries[0].action, AttachmentAction::Set);
        // A reader writes none.
        assert_eq!(
            transport(
                reader
                    .set_attachment(&change(1), &kind("plan"), &name("other"), content, None)
                    .await
            ),
            TransportKind::Denied
        );
        assert_eq!(
            transport(
                reader
                    .remove_attachment(&change(1), &kind("plan"), &name("plan.md"), None)
                    .await
            ),
            TransportKind::Denied
        );
        let removed = ci
            .remove_attachment(
                &change(1),
                &kind("plan"),
                &name("plan.md"),
                Some(set.version),
            )
            .await
            .unwrap();
        assert_eq!(removed, set);
        checked.server.stop().await;
    });
}

#[test]
fn a_workspaces_attachments_are_written_by_its_owner_or_an_admin_alone() {
    run(async {
        let checked = Checked::start().await;
        let subject = AttachSubject::Workspace(feature());
        let ada = checked.client("ada", Op::Write);
        let bob = checked.client("bob", Op::Write);
        let root = checked.client("root", Op::Admin);
        let content = put(&ada, b"notes\n").await;
        let set = ada
            .set_attachment(&subject, &kind("notes"), &name("n"), content, None)
            .await
            .unwrap();
        assert_eq!(
            refused(
                bob.set_attachment(&subject, &kind("notes"), &name("b"), content, None)
                    .await
            ),
            Refusal::NotOwner {
                name: feature(),
                owner: Some("ada".to_owned()),
            }
        );
        assert_eq!(
            refused(
                bob.remove_attachment(&subject, &kind("notes"), &name("n"), None)
                    .await
            ),
            Refusal::NotOwner {
                name: feature(),
                owner: Some("ada".to_owned()),
            }
        );
        // The default workspace has no owner: any writer writes its attachments.
        let default = AttachSubject::Workspace(WorkspaceName::default_workspace());
        bob.set_attachment(&default, &kind("notes"), &name("b"), content, None)
            .await
            .unwrap();
        // An admin writes any.
        let replaced = root
            .set_attachment(
                &subject,
                &kind("notes"),
                &name("n"),
                content,
                Some(set.version),
            )
            .await
            .unwrap();
        assert_eq!(replaced.by, "root");
        // A workspace not there is the repository's to refuse.
        let missing = AttachSubject::Workspace(WorkspaceName::new("gone").unwrap());
        assert_eq!(
            attachment_refused(
                bob.set_attachment(&missing, &kind("notes"), &name("b"), content, None)
                    .await
            ),
            AttachmentRefusal::NoWorkspace {
                name: WorkspaceName::new("gone").unwrap()
            }
        );
        assert_eq!(
            checked
                .engine
                .attachments(&subject, None)
                .await
                .unwrap()
                .len(),
            1
        );
        checked.server.stop().await;
    });
}

#[test]
fn the_repositorys_attachments_are_written_by_an_admin_and_an_admin_alone_redacts() {
    run(async {
        let checked = Checked::start().await;
        let ada = checked.client("ada", Op::Write);
        let root = checked.client("root", Op::Admin);
        let content = put(&ada, b"house rules\n").await;
        assert_eq!(
            attachment_refused(
                ada.set_attachment(
                    &AttachSubject::Repo,
                    &kind("rules"),
                    &name("r"),
                    content,
                    None
                )
                .await
            ),
            AttachmentRefusal::NotAdmin
        );
        let set = root
            .set_attachment(
                &AttachSubject::Repo,
                &kind("rules"),
                &name("r"),
                content,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            attachment_refused(
                ada.remove_attachment(&AttachSubject::Repo, &kind("rules"), &name("r"), None)
                    .await
            ),
            AttachmentRefusal::NotAdmin
        );
        assert_eq!(
            transport(
                ada.redact_attachment(&AttachSubject::Repo, &kind("rules"), &name("r"), "no")
                    .await
            ),
            TransportKind::Denied
        );
        assert_eq!(
            checked
                .engine
                .attachments(&AttachSubject::Repo, None)
                .await
                .unwrap(),
            [set]
        );
        checked.server.stop().await;
    });
}

#[test]
fn redacted_bytes_are_read_back_by_no_one_over_the_wire_unless_shared() {
    run(async {
        let checked = Checked::start().await;
        let ada = checked.client("ada", Op::Write);
        let root = checked.client("root", Op::Admin);
        let secret = put(&ada, b"token=hunter2\n").await;
        let shared = put(&ada, b"shared notes\n").await;
        let subject = change(4);
        ada.set_attachment(&subject, &kind("context"), &name("session"), secret, None)
            .await
            .unwrap();
        ada.set_attachment(&subject, &kind("context"), &name("notes"), shared, None)
            .await
            .unwrap();
        ada.set_attachment(&change(5), &kind("context"), &name("notes"), shared, None)
            .await
            .unwrap();
        let redacted = root
            .redact_attachment(&subject, &kind("context"), &name("session"), "a secret")
            .await
            .unwrap();
        assert_eq!(redacted.entries, 1);
        assert_eq!(redacted.contents.len(), 1);
        assert_eq!(redacted.contents[0].content, secret);
        assert_eq!(redacted.contents[0].kept, None);
        assert_eq!(ada.read_content(secret).await.unwrap(), None);
        assert_eq!(ada.has_contents(&[secret]).await.unwrap(), [false]);
        // The log keeps who and why, and no longer names the contents.
        let log = ada.attachment_log(None, 10).await.unwrap();
        let first = &log.entries[0].attachments[0];
        assert_eq!(first.content, None);
        let redaction = first.redaction.as_ref().unwrap();
        assert_eq!(
            (redaction.by.as_str(), redaction.reason.as_str()),
            ("root", "a secret")
        );
        assert_eq!(
            log.entries.last().unwrap().action,
            AttachmentAction::Redacted
        );
        // Contents another attachment holds are kept, and the answer says so.
        let kept = root
            .redact_attachment(&subject, &kind("context"), &name("notes"), "noise")
            .await
            .unwrap();
        assert_eq!(kept.contents[0].kept, Some(KeptBy::Attachments(1)));
        assert_eq!(
            ada.read_content(shared).await.unwrap(),
            Some(b"shared notes\n".to_vec())
        );
        checked.server.stop().await;
    });
}

#[test]
fn a_call_without_a_token_that_reads_the_repository_reads_and_writes_no_attachment() {
    run(async {
        let checked = Checked::start().await;
        let anonymous = checked.server.client(&checked.env, "mono");
        let id = ContentId::of(b"x");
        assert_eq!(
            transport(anonymous.attachments(&change(1), None).await),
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
                    .set_attachment(&change(1), &kind("plan"), &name("p"), id, None)
                    .await
            ),
            TransportKind::NoRepository
        );
        assert_eq!(
            transport(
                elsewhere
                    .attachment(&change(1), &kind("plan"), &name("p"))
                    .await
            ),
            TransportKind::NoRepository
        );
        assert_eq!(
            transport(elsewhere.attachments(&change(1), None).await),
            TransportKind::NoRepository
        );
        assert_eq!(
            transport(elsewhere.attachment_log(None, 1).await),
            TransportKind::NoRepository
        );
        assert_eq!(
            transport(
                elsewhere
                    .redact_attachment(&change(1), &kind("plan"), &name("p"), "r")
                    .await
            ),
            TransportKind::NoRepository
        );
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
        let local = Arc::new(engine.acting_for("ada"));
        local.make_workspace(&feature(), None, None).await.unwrap();
        let server = Server::start(&env, vec![("mono", Arc::clone(&local))]).await;
        let remote = server.client(&env, "mono");
        let content = put(&remote, b"# plan\n").await;
        let subjects = [
            AttachSubject::Repo,
            AttachSubject::Workspace(feature()),
            change(9),
        ];
        let mut sets: Vec<Attachment> = Vec::new();
        for subject in &subjects {
            let set = remote
                .set_attachment(subject, &kind("plan"), &name("dir/plan.md"), content, None)
                .await
                .unwrap();
            assert_eq!(
                remote.attachments(subject, None).await.unwrap(),
                local.attachments(subject, None).await.unwrap()
            );
            assert_eq!(
                remote
                    .attachment(subject, &kind("plan"), &name("dir/plan.md"))
                    .await
                    .unwrap(),
                Some(set.clone())
            );
            sets.push(set);
        }
        remote
            .remove_attachment(&subjects[0], &kind("plan"), &name("dir/plan.md"), None)
            .await
            .unwrap();
        let redacted = remote
            .redact_attachment(&subjects[2], &kind("plan"), &name("dir/plan.md"), "why")
            .await
            .unwrap();
        assert_eq!(redacted.attachment, Some(sets[2].clone()));
        assert_eq!(redacted.contents[0].kept, Some(KeptBy::Attachments(1)));
        local
            .delete_workspace(
                &feature(),
                local
                    .workspace_info(&feature())
                    .await
                    .unwrap()
                    .unwrap()
                    .version,
            )
            .await
            .unwrap();
        // The log, page by page, as the engine's.
        for limit in [1, 2, 10] {
            let mut after = None;
            loop {
                let here = remote.attachment_log(after, limit).await.unwrap();
                assert_eq!(here, local.attachment_log(after, limit).await.unwrap());
                match (here.more, here.entries.last()) {
                    (true, Some(last)) => after = Some(last.sequence),
                    _ => break,
                }
            }
        }
        refusals_are_the_engines(&remote, &*local, content).await;
        server.stop().await;
    });
}

/// Each refusal of `remote`, as the engine `local` it serves gives it: `content` is put.
async fn refusals_are_the_engines<A: RepoApi>(
    remote: &RemoteClient,
    local: &A,
    content: ContentId,
) {
    let huge = vec![b'x'; usize::try_from(MAX_ATTACHMENT_BYTES).unwrap() + 1];
    let too_large = put(remote, &huge).await;
    let absent = ContentId::of(b"never put");
    let gone = AttachSubject::Workspace(feature());
    let calls: Vec<(Result<Attachment, Error>, Result<Attachment, Error>)> = vec![
        (
            remote
                .set_attachment(&change(9), &kind("plan"), &name("p"), absent, None)
                .await,
            local
                .set_attachment(&change(9), &kind("plan"), &name("p"), absent, None)
                .await,
        ),
        (
            remote
                .set_attachment(&change(9), &kind("plan"), &name("p"), too_large, None)
                .await,
            local
                .set_attachment(&change(9), &kind("plan"), &name("p"), too_large, None)
                .await,
        ),
        (
            remote
                .set_attachment(&gone, &kind("plan"), &name("p"), content, None)
                .await,
            local
                .set_attachment(&gone, &kind("plan"), &name("p"), content, None)
                .await,
        ),
        (
            remote
                .set_attachment(&change(9), &kind("plan"), &name("q"), content, Some(3))
                .await,
            local
                .set_attachment(&change(9), &kind("plan"), &name("q"), content, Some(3))
                .await,
        ),
        (
            remote
                .remove_attachment(&change(9), &kind("plan"), &name("q"), None)
                .await,
            local
                .remove_attachment(&change(9), &kind("plan"), &name("q"), None)
                .await,
        ),
    ];
    for (remote, local) in calls {
        assert_eq!(format!("{remote:?}"), format!("{local:?}"));
        assert!(remote.is_err());
    }
    let reasons = [String::new(), "r".repeat(urd_engine::MAX_REASON + 1)];
    for reason in &reasons {
        assert_eq!(
            format!(
                "{:?}",
                remote
                    .redact_attachment(&change(9), &kind("plan"), &name("q"), reason)
                    .await
            ),
            format!(
                "{:?}",
                local
                    .redact_attachment(&change(9), &kind("plan"), &name("q"), reason)
                    .await
            )
        );
    }
    assert_eq!(
        refused(remote.attachment_log(None, 0).await),
        Refusal::ZeroLimit
    );
}

#[test]
fn a_server_whose_repository_acts_for_no_one_writes_no_attachment() {
    run(async {
        let env = RealEnv::new();
        let (engine, _) = Engine::init(env.clone(), MemObjects::new(), MemMeta::new())
            .await
            .unwrap();
        let server = Server::start(&env, vec![("mono", Arc::new(engine))]).await;
        let remote = server.client(&env, "mono");
        let content = put(&remote, b"x").await;
        assert_eq!(
            attachment_refused(
                remote
                    .set_attachment(&change(1), &kind("plan"), &name("p"), content, None)
                    .await
            ),
            AttachmentRefusal::NoUser
        );
        server.stop().await;
    });
}

/// Every version `local` keeps of the attachment `kind` `name` of `subject`, and every page
/// of its history, read through `remote` as `local` reads them.
async fn history_is_the_engines<A: RepoApi>(
    remote: &RemoteClient,
    local: &A,
    subject: &AttachSubject,
    kind: &AttachmentKind,
    name: &AttachmentName,
) -> usize {
    let mut all = Vec::new();
    for limit in [1, 2, 10] {
        let mut before = None;
        let mut read = Vec::new();
        loop {
            let here = remote
                .attachment_history(subject, kind, name, before, limit)
                .await
                .unwrap();
            assert_eq!(
                here,
                local
                    .attachment_history(subject, kind, name, before, limit)
                    .await
                    .unwrap()
            );
            read.extend(here.versions.iter().map(|v| v.version));
            match (here.more, here.versions.last()) {
                (true, Some(last)) => before = Some(last.version),
                _ => break,
            }
        }
        all = read;
    }
    // Each version, and one of none, read as the engine reads it, or refused as it refuses.
    let none = all.first().map_or(1, |newest| newest + 1);
    for version in all.iter().copied().chain([none]) {
        assert_eq!(
            format!(
                "{:?}",
                remote
                    .attachment_version(subject, kind, name, version)
                    .await
            ),
            format!(
                "{:?}",
                local.attachment_version(subject, kind, name, version).await
            )
        );
    }
    all.len()
}

/// Sets the plan `plan` of `subject` three times, and its notes `notes` once, through
/// `remote`.
async fn set_thrice_and_once(
    remote: &RemoteClient,
    subject: &AttachSubject,
    plan: &AttachmentName,
    notes: &AttachmentName,
) {
    let mut version = None;
    for n in 0..3_u8 {
        let content = put(remote, &[b'a' + n; 10]).await;
        let set = remote
            .set_attachment(subject, &kind("plan"), plan, content, version)
            .await
            .unwrap();
        version = Some(set.version);
    }
    let content = put(remote, b"notes\n").await;
    remote
        .set_attachment(subject, &kind("notes"), notes, content, None)
        .await
        .unwrap();
}

#[test]
fn the_history_and_the_old_versions_over_the_wire_are_the_engines() {
    run(async {
        let env = RealEnv::new();
        let (engine, _) = Engine::init(env.clone(), MemObjects::new(), MemMeta::new())
            .await
            .unwrap();
        let local = Arc::new(engine.acting_for("ada"));
        local.make_workspace(&feature(), None, None).await.unwrap();
        let server = Server::start(&env, vec![("mono", Arc::clone(&local))]).await;
        let remote = server.client(&env, "mono");
        let (plan, notes) = (name("dir/plan.md"), name("notes.md"));
        let subjects = [
            AttachSubject::Repo,
            AttachSubject::Workspace(feature()),
            change(9),
        ];
        for subject in &subjects {
            set_thrice_and_once(&remote, subject, &plan, &notes).await;
        }
        // Removed, set again; redacted; and gone with its workspace.
        remote
            .remove_attachment(&subjects[0], &kind("plan"), &plan, None)
            .await
            .unwrap();
        let content = put(&remote, b"again\n").await;
        remote
            .set_attachment(&subjects[0], &kind("plan"), &plan, content, None)
            .await
            .unwrap();
        remote
            .redact_attachment(&subjects[2], &kind("plan"), &plan, "a key in it")
            .await
            .unwrap();
        assert_eq!(
            history_is_the_engines(&remote, &*local, &subjects[0], &kind("plan"), &plan).await,
            5
        );
        assert_eq!(
            history_is_the_engines(&remote, &*local, &subjects[2], &kind("plan"), &plan).await,
            4
        );
        assert_eq!(
            history_is_the_engines(&remote, &*local, &subjects[1], &kind("notes"), &notes).await,
            1
        );
        // A redacted version, refused as the engine refuses it.
        let redacted = remote
            .attachment_history(&subjects[2], &kind("plan"), &plan, None, 10)
            .await
            .unwrap();
        let first = redacted.versions.last().unwrap();
        assert!(first.content.is_none() && first.redaction.is_some());
        assert!(matches!(
            attachment_refused(
                remote
                    .attachment_version(&subjects[2], &kind("plan"), &plan, first.version)
                    .await
            ),
            AttachmentRefusal::Redacted(redaction) if redaction.reason == "a key in it"
        ));
        local
            .delete_workspace(
                &feature(),
                local
                    .workspace_info(&feature())
                    .await
                    .unwrap()
                    .unwrap()
                    .version,
            )
            .await
            .unwrap();
        assert_eq!(
            history_is_the_engines(&remote, &*local, &subjects[1], &kind("plan"), &plan).await,
            0
        );
        // The log names the version each entry made, as the engine's.
        let log = remote.attachment_log(None, 100).await.unwrap();
        assert_eq!(log, local.attachment_log(None, 100).await.unwrap());
        assert!(log.entries.iter().all(|entry| {
            entry
                .attachments
                .iter()
                .all(|a| a.version == entry.sequence)
        }));
        assert_eq!(
            refused(
                remote
                    .attachment_history(&subjects[0], &kind("plan"), &plan, None, 0)
                    .await
            ),
            Refusal::ZeroLimit
        );
        server.stop().await;
    });
}

#[test]
fn the_history_and_the_old_versions_are_read_with_a_token_that_reads() {
    run(async {
        let checked = Checked::start().await;
        let ci = checked.client("ci", Op::Write);
        let content = put(&ci, b"# plan\n").await;
        let set = ci
            .set_attachment(&change(1), &kind("plan"), &name("plan.md"), content, None)
            .await
            .unwrap();
        let reader = checked.client("grace", Op::Read);
        let history = reader
            .attachment_history(&change(1), &kind("plan"), &name("plan.md"), None, 10)
            .await
            .unwrap();
        assert_eq!(history.versions.len(), 1);
        assert_eq!(history.versions[0].version, set.version);
        assert_eq!(history.versions[0].by, "ci");
        assert_eq!(
            reader
                .attachment_version(&change(1), &kind("plan"), &name("plan.md"), set.version)
                .await
                .unwrap(),
            set
        );
        // Without a token, or with one of another repository, which is not told the
        // repository is there: neither.
        let anonymous = checked.server.client(&checked.env, "mono");
        let token = checked.token("ada", "other", Op::Admin);
        let elsewhere = checked
            .server
            .client(&checked.env, "mono")
            .with_token(&token);
        for (client, refused) in [
            (&anonymous, TransportKind::Unauthenticated),
            (&elsewhere, TransportKind::NoRepository),
        ] {
            assert_eq!(
                transport(
                    client
                        .attachment_history(&change(1), &kind("plan"), &name("plan.md"), None, 1)
                        .await
                ),
                refused
            );
            assert_eq!(
                transport(
                    client
                        .attachment_version(
                            &change(1),
                            &kind("plan"),
                            &name("plan.md"),
                            set.version
                        )
                        .await
                ),
                refused
            );
        }
        checked.server.stop().await;
    });
}

/// The attachments of a server of an earlier version: it does not read the version a `Get`
/// asks for, and answers with `attachment`, the attachment as it is now, or none; and it
/// does not know `History`, which its guard of tokens, when it has one, has no class for.
struct Earlier {
    attachment: Option<(u64, String)>,
}

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl pt::Attachments for Earlier {
    fn set(
        &self,
        _: connectrpc::RequestContext,
        _: connectrpc::ServiceRequest<'_, pt::SetRequest>,
    ) -> impl Future<Output = connectrpc::ServiceResult<pt::SetResponse>> + Send {
        std::future::ready(Err(connectrpc::ConnectError::unimplemented("not told")))
    }

    fn get(
        &self,
        _: connectrpc::RequestContext,
        request: connectrpc::ServiceRequest<'_, pt::GetRequest>,
    ) -> impl Future<Output = connectrpc::ServiceResult<pt::GetResponse>> + Send {
        let request = request.to_owned_message();
        let attachment = self
            .attachment
            .as_ref()
            .map(|(version, by)| pt::Attachment {
                subject: request.subject.clone(),
                kind: request.kind.clone(),
                name: request.name.clone(),
                content: ContentId::of(b"now").hash().as_bytes().to_vec(),
                size: 3,
                version: *version,
                by: by.clone(),
                millis: 1,
                ..Default::default()
            });
        std::future::ready(connectrpc::Response::ok(pt::GetResponse {
            attachment: attachment
                .map_or_else(buffa::MessageField::none, buffa::MessageField::some),
            ..Default::default()
        }))
    }

    fn list(
        &self,
        _: connectrpc::RequestContext,
        _: connectrpc::ServiceRequest<'_, pt::ListRequest>,
    ) -> impl Future<Output = connectrpc::ServiceResult<pt::ListResponse>> + Send {
        std::future::ready(Err(connectrpc::ConnectError::unimplemented("not told")))
    }

    fn remove(
        &self,
        _: connectrpc::RequestContext,
        _: connectrpc::ServiceRequest<'_, pt::RemoveRequest>,
    ) -> impl Future<Output = connectrpc::ServiceResult<pt::RemoveResponse>> + Send {
        std::future::ready(Err(connectrpc::ConnectError::unimplemented("not told")))
    }

    fn redact(
        &self,
        _: connectrpc::RequestContext,
        _: connectrpc::ServiceRequest<'_, pt::RedactRequest>,
    ) -> impl Future<Output = connectrpc::ServiceResult<pt::RedactResponse>> + Send {
        std::future::ready(Err(connectrpc::ConnectError::unimplemented("not told")))
    }

    fn log(
        &self,
        _: connectrpc::RequestContext,
        _: connectrpc::ServiceRequest<'_, pt::LogRequest>,
    ) -> impl Future<Output = connectrpc::ServiceResult<pt::LogResponse>> + Send {
        std::future::ready(Err(connectrpc::ConnectError::unimplemented("not told")))
    }

    // What the guard of tokens of a server of an earlier version answers.
    fn history(
        &self,
        _: connectrpc::RequestContext,
        _: connectrpc::ServiceRequest<'_, pt::HistoryRequest>,
    ) -> impl Future<Output = connectrpc::ServiceResult<pt::HistoryResponse>> + Send {
        std::future::ready(Err(connectrpc::ConnectError::permission_denied(
            "no token allows urd.attach.v1.Attachments/History, which has no class",
        )))
    }
}

#[test]
fn a_server_of_an_earlier_version_keeps_no_history_and_no_old_version() {
    run(async {
        let env = RealEnv::new();
        let (plan, notes) = (kind("plan"), name("plan.md"));
        for attachment in [Some((7, "ada".to_owned())), None] {
            let service = || {
                connectrpc::ConnectRpcService::new(pt::AttachmentsServer::new(Earlier {
                    attachment: attachment.clone(),
                }))
            };
            // One that routes `Get` alone, as one that does not know `History`; and one
            // whose guard refuses it.
            let routes_get = axum::Router::new().nest_service(
                "/mono",
                axum::Router::new().route_service("/urd.attach.v1.Attachments/Get", service()),
            );
            let guarded = axum::Router::new().nest_service("/mono", service());
            for router in [routes_get, guarded] {
                let server = Server::with_router(&env, router).await;
                let remote = server.client(&env, "mono");
                assert_eq!(
                    attachment_refused(
                        remote
                            .attachment_history(&change(1), &plan, &notes, None, 10)
                            .await
                    ),
                    AttachmentRefusal::NotKept
                );
                // An earlier version than the attachment's: an earlier server reads none.
                assert_eq!(
                    attachment_refused(
                        remote
                            .attachment_version(&change(1), &plan, &notes, 3)
                            .await
                    ),
                    AttachmentRefusal::NotKept
                );
                // Its version now: what the earlier server answers is that version.
                let now = remote
                    .attachment_version(&change(1), &plan, &notes, 7)
                    .await;
                match &attachment {
                    Some(_) => assert_eq!(now.unwrap().version, 7),
                    None => assert_eq!(attachment_refused(now), AttachmentRefusal::NotKept),
                }
                // The attachment as it is now reads as before.
                assert_eq!(
                    remote
                        .attachment(&change(1), &plan, &notes)
                        .await
                        .unwrap()
                        .map(|a| a.version),
                    attachment.as_ref().map(|(version, _)| *version)
                );
                server.stop().await;
            }
        }
    });
}
