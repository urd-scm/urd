//! Attachments: named contents tied to the repository, a workspace or a change, outside every
//! tree and every hash. Kept by subject, kind and name, each with a version that a write
//! compares; set, read, listed and removed; bounded in size and in number; logged with who
//! did what. Those of a change follow its change id through amends and rebases; those of a
//! workspace go with it. A redaction removes one, keeps who, when and why in its log entries
//! without its contents, and deletes the contents unless something else holds them.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use common::stores::Paused;
use common::{
    EPOCH_MILLIS, Repo, changes, changeset, content, encoded, put_all, refusal, run, write,
};
use urd_engine::state::{ATTACHMENT_PREFIX, ATTACHMENT_USE_PREFIX, WITHDRAWN_PREFIX};
use urd_engine::{
    AttachSubject, Attachment, AttachmentAction, AttachmentKind, AttachmentName, AttachmentRefusal,
    Engine, KeepAttachments, KeptBy, LoggedAttachment, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENTS,
    Redaction, Refusal, RepoApi, WorkspaceName, keep_attachments,
};
use urd_types::id::{ChangeId, ChangesetId, ContentId};

fn kind(text: &str) -> AttachmentKind {
    AttachmentKind::new(text).unwrap()
}

fn name(text: &str) -> AttachmentName {
    AttachmentName::new(text).unwrap()
}

fn ws(text: &str) -> WorkspaceName {
    WorkspaceName::new(text).unwrap()
}

/// The engine of `repo` acting for `user`.
fn as_user(repo: &Repo, user: &str) -> common::MemEngine {
    repo.engine.clone().acting_for(user)
}

/// The bytes of a plan numbered `n`.
fn plan(n: u64) -> Vec<u8> {
    format!("# plan {n}\n\n1. write the tests\n2. make them pass\n").into_bytes()
}

/// `bytes` put in the repository, and their id.
async fn put(repo: &Repo, bytes: &[u8]) -> ContentId {
    put_all(&repo.engine, &[bytes.to_vec()]).await;
    ContentId::of(bytes)
}

/// The refusal of a call on attachments.
fn attachment_refused<T: std::fmt::Debug>(
    result: Result<T, urd_engine::Error>,
) -> AttachmentRefusal {
    match refusal(result) {
        Refusal::Attachment(why) => why,
        other => panic!("not a refusal of attachments: {other:?}"),
    }
}

/// A change id made of `n`.
fn change(n: u8) -> ChangeId {
    ChangeId::from_bytes([n; ChangeId::LEN])
}

/// A changeset on `parents` that writes `file` with `bytes`, at `millis`, a version of the
/// change `change`: made known, with its id.
async fn version_of(
    repo: &Repo,
    parents: &[ChangesetId],
    change: ChangeId,
    file: &str,
    bytes: &[u8],
    millis: i64,
) -> ChangesetId {
    put_all(&repo.engine, &[bytes.to_vec()]).await;
    let mut cs = changeset(parents, changes([(file, write(bytes))]), millis);
    cs.change_id = Some(change);
    let (bytes, id) = encoded(&cs);
    repo.engine.put_changesets(vec![bytes]).await.unwrap();
    id
}

/// The change id of the known changeset `id`.
async fn change_of(repo: &Repo, id: ChangesetId) -> ChangeId {
    let found = repo.engine.changesets(&[id]).await.unwrap();
    found[0].as_ref().unwrap().change_id.unwrap()
}

// ---------------------------------------------------------------------------------------
// Set, get, list, remove.

#[test]
fn an_attachment_of_each_subject_is_set_read_listed_and_removed() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let content = put(&repo, &plan(1)).await;
        let subjects = [
            AttachSubject::Repo,
            AttachSubject::Workspace(WorkspaceName::default_workspace()),
            AttachSubject::Change(change(7)),
        ];
        for (step, subject) in subjects.iter().enumerate() {
            let millis = EPOCH_MILLIS + 10 * i64::try_from(step).unwrap();
            repo.clock.set(millis);
            let set = ada
                .set_attachment(subject, &kind("plan"), &name("plan.md"), content, None)
                .await
                .unwrap();
            assert_eq!(set.subject, *subject);
            assert_eq!(set.kind, kind("plan"));
            assert_eq!(set.name, name("plan.md"));
            assert_eq!(set.content, content);
            assert_eq!(set.size, plan(1).len() as u64);
            assert_eq!(set.by, "ada");
            assert_eq!(set.millis, millis);
            // Any reader reads it, acting for whoever.
            let got = repo
                .engine
                .attachment(subject, &kind("plan"), &name("plan.md"))
                .await
                .unwrap();
            assert_eq!(got, Some(set.clone()));
            assert_eq!(
                repo.engine.attachments(subject, None).await.unwrap(),
                vec![set.clone()]
            );
            // Removed, it is gone, and the answer is what it was.
            let removed = ada
                .remove_attachment(subject, &kind("plan"), &name("plan.md"), Some(set.version))
                .await
                .unwrap();
            assert_eq!(removed, set);
            assert_eq!(
                repo.engine
                    .attachment(subject, &kind("plan"), &name("plan.md"))
                    .await
                    .unwrap(),
                None
            );
            assert_eq!(repo.engine.attachments(subject, None).await.unwrap(), []);
        }
    });
}

#[test]
fn the_attachments_of_a_subject_are_listed_by_kind_then_name_and_filtered_by_kind() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let content = put(&repo, &plan(1)).await;
        let subject = AttachSubject::Change(change(1));
        for (k, n) in [
            ("plan", "b"),
            ("notes", "z"),
            ("plan", "a/b.md"),
            ("context", "x"),
        ] {
            ada.set_attachment(&subject, &kind(k), &name(n), content, None)
                .await
                .unwrap();
        }
        // Another subject's are not among them.
        ada.set_attachment(
            &AttachSubject::Change(change(2)),
            &kind("plan"),
            &name("c"),
            content,
            None,
        )
        .await
        .unwrap();
        let listed: Vec<(String, String)> = repo
            .engine
            .attachments(&subject, None)
            .await
            .unwrap()
            .into_iter()
            .map(|a| (a.kind.to_string(), a.name.to_string()))
            .collect();
        let pairs = |list: &[(&str, &str)]| {
            list.iter()
                .map(|(k, n)| ((*k).to_owned(), (*n).to_owned()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            listed,
            pairs(&[
                ("context", "x"),
                ("notes", "z"),
                ("plan", "a/b.md"),
                ("plan", "b")
            ])
        );
        let plans: Vec<String> = repo
            .engine
            .attachments(&subject, Some(&kind("plan")))
            .await
            .unwrap()
            .into_iter()
            .map(|a| a.name.to_string())
            .collect();
        assert_eq!(plans, vec!["a/b.md".to_owned(), "b".to_owned()]);
    });
}

#[test]
fn kinds_and_names_keep_to_their_rules() {
    assert!(AttachmentKind::new("plan").is_ok());
    assert!(AttachmentKind::new("ci-notes.v2").is_ok());
    assert!(AttachmentKind::new("").is_err());
    assert!(AttachmentKind::new("Plan").is_err());
    assert!(AttachmentKind::new("a/b").is_err());
    assert!(AttachmentKind::new("-plan").is_err());
    assert!(AttachmentKind::new("k".repeat(64)).is_ok());
    assert!(AttachmentKind::new("k".repeat(65)).is_err());
    assert!(AttachmentName::new("plan.md").is_ok());
    assert!(AttachmentName::new("plans/2026/first.md").is_ok());
    assert!(AttachmentName::new("Notes and Things.txt").is_ok());
    assert!(AttachmentName::new("").is_err());
    assert!(AttachmentName::new("/plan.md").is_err());
    assert!(AttachmentName::new("plan/").is_err());
    assert!(AttachmentName::new("a//b").is_err());
    assert!(AttachmentName::new("a/../b").is_err());
    assert!(AttachmentName::new("a\0b").is_err());
    assert!(AttachmentName::new("n".repeat(255)).is_ok());
    assert!(AttachmentName::new("n".repeat(256)).is_err());
}

// ---------------------------------------------------------------------------------------
// Versions.

#[test]
fn a_set_compares_the_version_it_expects_and_a_conflict_names_the_one_found() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let first = put(&repo, &plan(1)).await;
        let second = put(&repo, &plan(2)).await;
        let subject = AttachSubject::Repo;
        let set = ada
            .set_attachment(&subject, &kind("plan"), &name("p"), first, None)
            .await
            .unwrap();
        // "Absent" when it is there.
        assert_eq!(
            attachment_refused(
                ada.set_attachment(&subject, &kind("plan"), &name("p"), second, None)
                    .await
            ),
            AttachmentRefusal::Conflict {
                expected: None,
                found: Some(set.version),
            }
        );
        // The version read: a new version.
        let again = ada
            .set_attachment(
                &subject,
                &kind("plan"),
                &name("p"),
                second,
                Some(set.version),
            )
            .await
            .unwrap();
        assert!(again.version > set.version);
        assert_eq!(again.content, second);
        // An old version.
        assert_eq!(
            attachment_refused(
                ada.set_attachment(
                    &subject,
                    &kind("plan"),
                    &name("p"),
                    first,
                    Some(set.version)
                )
                .await
            ),
            AttachmentRefusal::Conflict {
                expected: Some(set.version),
                found: Some(again.version),
            }
        );
        // A version of one that is not there.
        assert_eq!(
            attachment_refused(
                ada.set_attachment(&subject, &kind("plan"), &name("q"), first, Some(3))
                    .await
            ),
            AttachmentRefusal::Conflict {
                expected: Some(3),
                found: None,
            }
        );
        // A removal compares too, or takes whatever is there.
        assert_eq!(
            attachment_refused(
                ada.remove_attachment(&subject, &kind("plan"), &name("p"), Some(set.version))
                    .await
            ),
            AttachmentRefusal::Conflict {
                expected: Some(set.version),
                found: Some(again.version),
            }
        );
        let removed = ada
            .remove_attachment(&subject, &kind("plan"), &name("p"), None)
            .await
            .unwrap();
        assert_eq!(removed, again);
        assert_eq!(
            attachment_refused(
                ada.remove_attachment(&subject, &kind("plan"), &name("p"), None)
                    .await
            ),
            AttachmentRefusal::Missing {
                subject,
                kind: kind("plan"),
                name: name("p"),
            }
        );
    });
}

// ---------------------------------------------------------------------------------------
// Limits and refusals.

#[test]
fn contents_past_four_mebibytes_are_refused_and_four_are_taken() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let max = usize::try_from(MAX_ATTACHMENT_BYTES).unwrap();
        assert_eq!(max, 4 << 20);
        let whole = put(&repo, &vec![b'x'; max]).await;
        let over = put(&repo, &vec![b'y'; max + 1]).await;
        let subject = AttachSubject::Change(change(1));
        let set = ada
            .set_attachment(&subject, &kind("context"), &name("big"), whole, None)
            .await
            .unwrap();
        assert_eq!(set.size, MAX_ATTACHMENT_BYTES);
        assert_eq!(
            attachment_refused(
                ada.set_attachment(&subject, &kind("context"), &name("bigger"), over, None)
                    .await
            ),
            AttachmentRefusal::TooLarge {
                size: MAX_ATTACHMENT_BYTES + 1,
                max: MAX_ATTACHMENT_BYTES,
            }
        );
    });
}

#[test]
fn a_subject_holds_sixty_four_attachments_and_refuses_one_more_but_takes_a_new_version() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let content = put(&repo, &plan(1)).await;
        let other = put(&repo, &plan(2)).await;
        let subject = AttachSubject::Workspace(WorkspaceName::default_workspace());
        let mut last = None;
        for n in 0..MAX_ATTACHMENTS {
            last = Some(
                ada.set_attachment(
                    &subject,
                    &kind("notes"),
                    &name(&format!("n{n}")),
                    content,
                    None,
                )
                .await
                .unwrap(),
            );
        }
        assert_eq!(
            attachment_refused(
                ada.set_attachment(&subject, &kind("notes"), &name("one-more"), content, None)
                    .await
            ),
            AttachmentRefusal::TooMany {
                max: MAX_ATTACHMENTS,
            }
        );
        let last = last.unwrap();
        ada.set_attachment(
            &subject,
            &kind("notes"),
            &last.name,
            other,
            Some(last.version),
        )
        .await
        .unwrap();
        // Another subject has room of its own; one removed makes room.
        ada.set_attachment(
            &AttachSubject::Repo,
            &kind("notes"),
            &name("one-more"),
            content,
            None,
        )
        .await
        .unwrap();
        ada.remove_attachment(&subject, &kind("notes"), &name("n0"), None)
            .await
            .unwrap();
        ada.set_attachment(&subject, &kind("notes"), &name("one-more"), content, None)
            .await
            .unwrap();
        assert_eq!(
            repo.engine.attachments(&subject, None).await.unwrap().len(),
            MAX_ATTACHMENTS
        );
    });
}

#[test]
fn contents_the_repository_lacks_a_missing_workspace_and_no_author_are_refused() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let content = put(&repo, &plan(1)).await;
        let lacked = ContentId::of(b"never put");
        assert_eq!(
            attachment_refused(
                ada.set_attachment(
                    &AttachSubject::Repo,
                    &kind("plan"),
                    &name("p"),
                    lacked,
                    None
                )
                .await
            ),
            AttachmentRefusal::MissingContent { content: lacked }
        );
        assert_eq!(
            attachment_refused(
                ada.set_attachment(
                    &AttachSubject::Workspace(ws("nowhere")),
                    &kind("plan"),
                    &name("p"),
                    content,
                    None
                )
                .await
            ),
            AttachmentRefusal::NoWorkspace {
                name: ws("nowhere")
            }
        );
        // An attachment names who set it.
        assert_eq!(
            attachment_refused(
                repo.engine
                    .set_attachment(
                        &AttachSubject::Repo,
                        &kind("plan"),
                        &name("p"),
                        content,
                        None
                    )
                    .await
            ),
            AttachmentRefusal::NoUser
        );
        // Nothing was kept or logged.
        assert_eq!(
            repo.engine
                .attachments(&AttachSubject::Repo, None)
                .await
                .unwrap(),
            []
        );
        assert_eq!(
            repo.engine.attachment_log(None, 10).await.unwrap().entries,
            []
        );
    });
}

// ---------------------------------------------------------------------------------------
// Changes and workspaces.

#[test]
fn an_attachment_of_a_change_follows_its_change_id_through_an_amend_and_a_rebase() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let base = version_of(&repo, &[], change(1), "README", &content(0), 1).await;
        let other = version_of(&repo, &[base], change(2), "other", &content(1), 2).await;
        let work = version_of(&repo, &[base], change(3), "work", &content(2), 3).await;
        let id = change_of(&repo, work).await;
        let plan_id = put(&repo, &plan(1)).await;
        let set = ada
            .set_attachment(
                &AttachSubject::Change(id),
                &kind("plan"),
                &name("plan.md"),
                plan_id,
                None,
            )
            .await
            .unwrap();
        // Amended: other files, the same change id; then landed: rebased onto `other`.
        let amended = version_of(&repo, &[base], id, "work", &content(3), 4).await;
        let landed = version_of(&repo, &[other], id, "work", &content(3), 5).await;
        for version in [amended, landed] {
            let id = change_of(&repo, version).await;
            assert_eq!(
                repo.engine
                    .attachments(&AttachSubject::Change(id), None)
                    .await
                    .unwrap(),
                vec![set.clone()]
            );
        }
    });
}

#[test]
fn the_attachments_of_a_workspace_go_with_it_and_its_log_says_so() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let feature = ws("feature");
        ada.make_workspace(&feature, None, None).await.unwrap();
        let subject = AttachSubject::Workspace(feature.clone());
        let first = put(&repo, &plan(1)).await;
        let second = put(&repo, &plan(2)).await;
        ada.set_attachment(&subject, &kind("plan"), &name("plan.md"), first, None)
            .await
            .unwrap();
        ada.set_attachment(&subject, &kind("notes"), &name("n"), second, None)
            .await
            .unwrap();
        // Another workspace's stay.
        let kept = ada
            .set_attachment(
                &AttachSubject::Workspace(WorkspaceName::default_workspace()),
                &kind("plan"),
                &name("plan.md"),
                first,
                None,
            )
            .await
            .unwrap();
        let info = repo.engine.workspace_info(&feature).await.unwrap().unwrap();
        let bob = as_user(&repo, "bob");
        repo.clock.set(EPOCH_MILLIS + 99);
        bob.delete_workspace(&feature, info.version).await.unwrap();
        assert_eq!(repo.engine.attachments(&subject, None).await.unwrap(), []);
        assert_eq!(
            repo.engine
                .attachments(
                    &AttachSubject::Workspace(WorkspaceName::default_workspace()),
                    None
                )
                .await
                .unwrap(),
            vec![kept]
        );
        // One entry, with every attachment that went.
        let log = repo.engine.attachment_log(None, 100).await.unwrap();
        let last = log.entries.last().unwrap();
        assert_eq!(last.action, AttachmentAction::WentWithWorkspace);
        assert_eq!(last.subject, subject);
        assert_eq!(last.by.as_deref(), Some("bob"));
        assert_eq!(last.millis, EPOCH_MILLIS + 99);
        assert_eq!(
            last.attachments,
            vec![
                LoggedAttachment {
                    kind: kind("notes"),
                    name: name("n"),
                    version: last.sequence,
                    content: Some(second),
                    redaction: None,
                },
                LoggedAttachment {
                    kind: kind("plan"),
                    name: name("plan.md"),
                    version: last.sequence,
                    content: Some(first),
                    redaction: None,
                },
            ]
        );
        // A workspace made again under the name starts with none.
        ada.make_workspace(&feature, None, None).await.unwrap();
        assert_eq!(repo.engine.attachments(&subject, None).await.unwrap(), []);
        // And the room of the old one is free again.
        ada.set_attachment(&subject, &kind("plan"), &name("plan.md"), first, None)
            .await
            .unwrap();
    });
}

#[test]
fn keeping_attachments_copies_a_workspaces_plans_or_all_to_a_change_kind_and_name_kept() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let feature = ws("feature");
        ada.make_workspace(&feature, None, None).await.unwrap();
        let from = AttachSubject::Workspace(feature.clone());
        let first = put(&repo, &plan(1)).await;
        let second = put(&repo, &plan(2)).await;
        ada.set_attachment(&from, &kind("plan"), &name("plan.md"), first, None)
            .await
            .unwrap();
        ada.set_attachment(&from, &kind("notes"), &name("n"), second, None)
            .await
            .unwrap();
        // The plans alone, the default.
        let kept = keep_attachments(&ada, &feature, change(4), KeepAttachments::Plans)
            .await
            .unwrap();
        let to = AttachSubject::Change(change(4));
        assert_eq!(repo.engine.attachments(&to, None).await.unwrap(), kept);
        assert_eq!(kept.len(), 1);
        assert_eq!(
            (
                kept[0].kind.as_str(),
                kept[0].name.as_str(),
                kept[0].content
            ),
            ("plan", "plan.md", first)
        );
        // Every one, a plan kept already given a new version.
        let all = keep_attachments(&ada, &feature, change(4), KeepAttachments::All)
            .await
            .unwrap();
        let pairs: Vec<(&str, &str, ContentId)> = all
            .iter()
            .map(|a| (a.kind.as_str(), a.name.as_str(), a.content))
            .collect();
        assert_eq!(
            pairs,
            vec![("notes", "n", second), ("plan", "plan.md", first)]
        );
        assert!(all[1].version > kept[0].version);
        // The workspace goes; the change keeps them.
        let info = repo.engine.workspace_info(&feature).await.unwrap().unwrap();
        ada.delete_workspace(&feature, info.version).await.unwrap();
        assert_eq!(repo.engine.attachments(&to, None).await.unwrap(), all);
    });
}

// ---------------------------------------------------------------------------------------
// The log.

#[test]
fn every_set_and_removal_is_logged_with_who_when_and_what_a_page_at_a_time() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let bob = as_user(&repo, "bob");
        let first = put(&repo, &plan(1)).await;
        let second = put(&repo, &plan(2)).await;
        let subject = AttachSubject::Change(change(9));
        repo.clock.set(EPOCH_MILLIS + 1);
        let set = ada
            .set_attachment(&subject, &kind("plan"), &name("p"), first, None)
            .await
            .unwrap();
        repo.clock.set(EPOCH_MILLIS + 2);
        let again = bob
            .set_attachment(
                &subject,
                &kind("plan"),
                &name("p"),
                second,
                Some(set.version),
            )
            .await
            .unwrap();
        repo.clock.set(EPOCH_MILLIS + 3);
        bob.remove_attachment(&subject, &kind("plan"), &name("p"), None)
            .await
            .unwrap();
        let log = repo.engine.attachment_log(None, 100).await.unwrap();
        assert!(!log.more);
        let summary: Vec<(AttachmentAction, Option<&str>, i64, Option<ContentId>)> = log
            .entries
            .iter()
            .map(|entry| {
                assert_eq!(entry.subject, subject);
                assert_eq!(entry.attachments.len(), 1);
                assert_eq!(entry.attachments[0].kind, kind("plan"));
                assert_eq!(entry.attachments[0].name, name("p"));
                (
                    entry.action,
                    entry.by.as_deref(),
                    entry.millis,
                    entry.attachments[0].content,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    AttachmentAction::Set,
                    Some("ada"),
                    EPOCH_MILLIS + 1,
                    Some(first)
                ),
                (
                    AttachmentAction::Set,
                    Some("bob"),
                    EPOCH_MILLIS + 2,
                    Some(second)
                ),
                (
                    AttachmentAction::Removed,
                    Some("bob"),
                    EPOCH_MILLIS + 3,
                    Some(second)
                ),
            ]
        );
        // The sequence of a set is the version it gave.
        assert_eq!(log.entries[0].sequence, set.version);
        assert_eq!(log.entries[1].sequence, again.version);
        // Paged.
        let page = repo.engine.attachment_log(None, 2).await.unwrap();
        assert_eq!(page.entries, log.entries[..2]);
        assert!(page.more);
        let rest = repo
            .engine
            .attachment_log(Some(page.entries[1].sequence), 2)
            .await
            .unwrap();
        assert_eq!(rest.entries, log.entries[2..]);
        assert!(!rest.more);
        assert_eq!(
            refusal(repo.engine.attachment_log(None, 0).await),
            Refusal::ZeroLimit
        );
    });
}

// ---------------------------------------------------------------------------------------
// Redaction.

/// The attachment of a plan whose bytes hold a secret, set twice by ada on the change 5 (the
/// second version over the first), with the ids of both contents.
async fn secret_plan(repo: &Repo) -> (Attachment, ContentId, ContentId) {
    let ada = as_user(repo, "ada");
    let first = put(repo, b"token=hunter2\n").await;
    let second = put(repo, b"token=hunter3\n").await;
    let subject = AttachSubject::Change(change(5));
    let set = ada
        .set_attachment(&subject, &kind("context"), &name("session"), first, None)
        .await
        .unwrap();
    let set = ada
        .set_attachment(
            &subject,
            &kind("context"),
            &name("session"),
            second,
            Some(set.version),
        )
        .await
        .unwrap();
    (set, first, second)
}

#[test]
fn a_redaction_removes_the_attachment_strips_its_log_and_deletes_its_contents() {
    run(async {
        let repo = Repo::new().await;
        let (set, first, second) = secret_plan(&repo).await;
        let root = as_user(&repo, "root");
        repo.clock.set(EPOCH_MILLIS + 50);
        let redacted = root
            .redact_attachment(
                &set.subject,
                &set.kind,
                &set.name,
                "a token in a transcript",
            )
            .await
            .unwrap();
        assert_eq!(redacted.attachment, Some(set.clone()));
        assert_eq!(redacted.entries, 2);
        let mut contents: Vec<(ContentId, Option<KeptBy>)> = redacted
            .contents
            .iter()
            .map(|c| (c.content, c.kept))
            .collect();
        contents.sort();
        let mut expected = vec![(first, None), (second, None)];
        expected.sort();
        assert_eq!(contents, expected);
        // Gone.
        assert_eq!(
            repo.engine
                .attachment(&set.subject, &set.kind, &set.name)
                .await
                .unwrap(),
            None
        );
        // Its bytes can't be read back by id, in any way.
        for content in [first, second] {
            assert_eq!(repo.engine.read_content(content).await.unwrap(), None);
            assert_eq!(
                repo.engine.has_contents(&[content]).await.unwrap(),
                vec![false]
            );
            assert_eq!(
                repo.engine.content_infos(&[content]).await.unwrap(),
                vec![None]
            );
        }
        // Its entries keep who and when, and say who redacted it, when and why, without the
        // contents; one more says the redaction.
        let stamp = Redaction {
            by: "root".to_owned(),
            millis: EPOCH_MILLIS + 50,
            reason: "a token in a transcript".to_owned(),
        };
        let log = repo.engine.attachment_log(None, 100).await.unwrap();
        assert_eq!(log.entries.len(), 3);
        for entry in &log.entries[..2] {
            assert_eq!(entry.action, AttachmentAction::Set);
            assert_eq!(entry.by.as_deref(), Some("ada"));
            assert_eq!(entry.attachments[0].content, None);
            assert_eq!(entry.attachments[0].redaction, Some(stamp.clone()));
        }
        let last = &log.entries[2];
        assert_eq!(last.action, AttachmentAction::Redacted);
        assert_eq!(last.by.as_deref(), Some("root"));
        assert_eq!(last.millis, EPOCH_MILLIS + 50);
        assert_eq!(
            last.attachments,
            vec![LoggedAttachment {
                kind: set.kind.clone(),
                name: set.name.clone(),
                version: last.sequence,
                content: None,
                redaction: Some(stamp),
            }]
        );
        // No log entry anywhere names a redacted content.
        let dump = repo.dump().await;
        for (key, value, _) in dump {
            if key.starts_with(b"attach") {
                for content in [first, second] {
                    let bytes = content.hash();
                    assert!(
                        !value.windows(32).any(|w| w == bytes.as_bytes()),
                        "{key:?} names a redacted content"
                    );
                }
            }
        }
        // Sent again, nothing is left to redact, and nothing changes.
        let again = root
            .redact_attachment(&set.subject, &set.kind, &set.name, "again")
            .await
            .unwrap();
        assert_eq!(again.attachment, None);
        assert_eq!(again.entries, 0);
        assert_eq!(again.contents, []);
        assert_eq!(repo.engine.attachment_log(None, 100).await.unwrap(), log);
    });
}

#[test]
fn contents_another_attachment_or_a_file_holds_are_kept_and_the_answer_says_why() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let shared = put(&repo, &plan(1)).await;
        let filed = put(&repo, &content(4)).await;
        // A file of the history holds `filed`; another attachment holds `shared`.
        let base = version_of(&repo, &[], change(1), "notes.txt", &content(4), 1).await;
        let _ = base;
        let subject = AttachSubject::Change(change(6));
        ada.set_attachment(&subject, &kind("plan"), &name("a"), shared, None)
            .await
            .unwrap();
        ada.set_attachment(
            &AttachSubject::Repo,
            &kind("plan"),
            &name("b"),
            shared,
            None,
        )
        .await
        .unwrap();
        ada.set_attachment(&subject, &kind("notes"), &name("c"), filed, None)
            .await
            .unwrap();
        let root = as_user(&repo, "root");
        let one = root
            .redact_attachment(&subject, &kind("plan"), &name("a"), "by mistake")
            .await
            .unwrap();
        assert_eq!(one.contents.len(), 1);
        assert_eq!(one.contents[0].content, shared);
        assert_eq!(one.contents[0].kept, Some(KeptBy::Attachments(1)));
        assert_eq!(
            repo.engine.read_content(shared).await.unwrap(),
            Some(plan(1))
        );
        let two = root
            .redact_attachment(&subject, &kind("notes"), &name("c"), "by mistake")
            .await
            .unwrap();
        assert_eq!(two.contents[0].kept, Some(KeptBy::Files));
        assert_eq!(
            repo.engine.read_content(filed).await.unwrap(),
            Some(content(4))
        );
        // The last attachment of `shared` redacted, its bytes go.
        let three = root
            .redact_attachment(
                &AttachSubject::Repo,
                &kind("plan"),
                &name("b"),
                "by mistake",
            )
            .await
            .unwrap();
        assert_eq!(three.contents[0].kept, None);
        assert_eq!(repo.engine.read_content(shared).await.unwrap(), None);
        // Whoever puts the bytes again has them.
        put(&repo, &plan(1)).await;
        assert_eq!(
            repo.engine.read_content(shared).await.unwrap(),
            Some(plan(1))
        );
    });
}

#[test]
fn a_redacted_content_is_refused_to_a_new_attachment_until_its_bytes_are_put_again() {
    run(async {
        let repo = Repo::new().await;
        let (set, _, second) = secret_plan(&repo).await;
        let root = as_user(&repo, "root");
        root.redact_attachment(&set.subject, &set.kind, &set.name, "secret")
            .await
            .unwrap();
        let ada = as_user(&repo, "ada");
        assert_eq!(
            attachment_refused(
                ada.set_attachment(
                    &AttachSubject::Repo,
                    &kind("plan"),
                    &name("p"),
                    second,
                    None
                )
                .await
            ),
            AttachmentRefusal::MissingContent { content: second }
        );
        put(&repo, b"token=hunter3\n").await;
        ada.set_attachment(
            &AttachSubject::Repo,
            &kind("plan"),
            &name("p"),
            second,
            None,
        )
        .await
        .unwrap();
    });
}

#[test]
fn a_redaction_of_an_attachment_removed_before_still_strips_its_log() {
    run(async {
        let repo = Repo::new().await;
        let (set, first, second) = secret_plan(&repo).await;
        let ada = as_user(&repo, "ada");
        ada.remove_attachment(&set.subject, &set.kind, &set.name, None)
            .await
            .unwrap();
        let root = as_user(&repo, "root");
        let redacted = root
            .redact_attachment(&set.subject, &set.kind, &set.name, "secret")
            .await
            .unwrap();
        assert_eq!(redacted.attachment, None);
        assert_eq!(redacted.entries, 3);
        assert_eq!(redacted.contents.len(), 2);
        assert_eq!(repo.engine.read_content(first).await.unwrap(), None);
        assert_eq!(repo.engine.read_content(second).await.unwrap(), None);
    });
}

#[test]
fn a_redaction_needs_a_reason_an_author_and_something_to_redact() {
    run(async {
        let repo = Repo::new().await;
        let (set, _, _) = secret_plan(&repo).await;
        let root = as_user(&repo, "root");
        assert_eq!(
            attachment_refused(
                root.redact_attachment(&set.subject, &set.kind, &set.name, "")
                    .await
            ),
            AttachmentRefusal::NoReason
        );
        let long = "r".repeat(urd_engine::MAX_REASON + 1);
        assert_eq!(
            attachment_refused(
                root.redact_attachment(&set.subject, &set.kind, &set.name, &long)
                    .await
            ),
            AttachmentRefusal::ReasonTooLong {
                len: urd_engine::MAX_REASON + 1,
                max: urd_engine::MAX_REASON,
            }
        );
        assert_eq!(
            attachment_refused(
                repo.engine
                    .redact_attachment(&set.subject, &set.kind, &set.name, "why")
                    .await
            ),
            AttachmentRefusal::NoUser
        );
        assert_eq!(
            attachment_refused(
                root.redact_attachment(&AttachSubject::Repo, &kind("plan"), &name("never"), "why")
                    .await
            ),
            AttachmentRefusal::Missing {
                subject: AttachSubject::Repo,
                kind: kind("plan"),
                name: name("never"),
            }
        );
        // Nothing was redacted.
        assert!(
            repo.engine
                .attachment(&set.subject, &set.kind, &set.name)
                .await
                .unwrap()
                .is_some()
        );
    });
}

// ---------------------------------------------------------------------------------------
// Races.

#[test]
fn writes_of_one_subject_at_once_never_pass_its_limit() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let content = put(&repo, &plan(1)).await;
        let subject = AttachSubject::Change(change(3));
        let mut sets = tokio::task::JoinSet::new();
        for n in 0..MAX_ATTACHMENTS + 6 {
            let ada = ada.clone();
            let subject = subject.clone();
            sets.spawn(async move {
                ada.set_attachment(
                    &subject,
                    &kind("notes"),
                    &name(&format!("n{n}")),
                    content,
                    None,
                )
                .await
            });
        }
        let answers = sets.join_all().await;
        let set = answers.iter().filter(|answer| answer.is_ok()).count();
        for answer in answers.into_iter().filter(Result::is_err) {
            match refusal(answer) {
                Refusal::Attachment(AttachmentRefusal::TooMany { .. })
                | Refusal::ChangedDuringCall => {}
                other => panic!("not a refusal of a full subject: {other:?}"),
            }
        }
        let listed = repo.engine.attachments(&subject, None).await.unwrap();
        assert_eq!(listed.len(), set);
        assert!(set <= MAX_ATTACHMENTS);
    });
}

#[test]
fn a_workspace_deleted_while_an_attachment_is_set_takes_that_one_too() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let feature = ws("feature");
        ada.make_workspace(&feature, None, None).await.unwrap();
        let subject = AttachSubject::Workspace(feature.clone());
        let content = put(&repo, &plan(1)).await;
        let other = put(&repo, &plan(2)).await;
        // Held by the repository too: the deletion puts the count of its holders, and waits
        // there.
        ada.set_attachment(
            &AttachSubject::Repo,
            &kind("plan"),
            &name("p"),
            content,
            None,
        )
        .await
        .unwrap();
        ada.set_attachment(&subject, &kind("plan"), &name("first"), content, None)
            .await
            .unwrap();
        let info = repo.engine.workspace_info(&feature).await.unwrap().unwrap();
        let (paused, reached, go) = Paused::on(repo.meta.clone(), ATTACHMENT_USE_PREFIX);
        let deleting = Engine::open(repo.clock.clone(), repo.objects.clone(), paused)
            .await
            .unwrap()
            .acting_for("bob");
        let (deleted, ()) =
            tokio::join!(deleting.delete_workspace(&feature, info.version), async {
                reached.await.unwrap();
                ada.set_attachment(&subject, &kind("plan"), &name("second"), other, None)
                    .await
                    .unwrap();
                go.send(()).unwrap();
            });
        deleted.unwrap();
        assert_eq!(repo.engine.attachments(&subject, None).await.unwrap(), []);
        let log = repo.engine.attachment_log(None, 100).await.unwrap();
        let last = log.entries.last().unwrap();
        assert_eq!(last.action, AttachmentAction::WentWithWorkspace);
        let names: Vec<&str> = last.attachments.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["first", "second"]);
        // The repository's still holds the contents.
        let root = as_user(&repo, "root");
        let redacted = root
            .redact_attachment(&subject, &kind("plan"), &name("first"), "check")
            .await
            .unwrap();
        assert_eq!(redacted.contents[0].kept, Some(KeptBy::Attachments(1)));
    });
}

#[test]
fn a_redaction_keeps_contents_an_attachment_came_to_hold_while_it_ran() {
    run(async {
        let repo = Repo::new().await;
        let (set, first, second) = secret_plan(&repo).await;
        let (paused, reached, go) = Paused::on(repo.meta.clone(), WITHDRAWN_PREFIX);
        let root = Engine::open(repo.clock.clone(), repo.objects.clone(), paused)
            .await
            .unwrap()
            .acting_for("root");
        let ada = as_user(&repo, "ada");
        // The contents of its first version, which it no longer holds.
        let (redacted, ()) = tokio::join!(
            root.redact_attachment(&set.subject, &set.kind, &set.name, "secret"),
            async {
                reached.await.unwrap();
                ada.set_attachment(
                    &AttachSubject::Repo,
                    &kind("context"),
                    &name("copy"),
                    first,
                    None,
                )
                .await
                .unwrap();
                go.send(()).unwrap();
            }
        );
        let mut kept: Vec<(ContentId, Option<KeptBy>)> = redacted
            .unwrap()
            .contents
            .iter()
            .map(|c| (c.content, c.kept))
            .collect();
        kept.sort();
        let mut expected = vec![(first, Some(KeptBy::Attachments(1))), (second, None)];
        expected.sort();
        assert_eq!(kept, expected);
        assert_eq!(
            repo.engine.read_content(first).await.unwrap(),
            Some(b"token=hunter2\n".to_vec())
        );
        assert_eq!(repo.engine.read_content(second).await.unwrap(), None);
    });
}

#[test]
fn a_redaction_keeps_contents_a_changeset_made_while_it_ran_holds() {
    run(async {
        let repo = Repo::new().await;
        let (set, first, second) = secret_plan(&repo).await;
        let (paused, reached, go) = Paused::on(repo.meta.clone(), WITHDRAWN_PREFIX);
        let root = Engine::open(repo.clock.clone(), repo.objects.clone(), paused)
            .await
            .unwrap()
            .acting_for("root");
        let (redacted, ()) = tokio::join!(
            root.redact_attachment(&set.subject, &set.kind, &set.name, "secret"),
            async {
                reached.await.unwrap();
                version_of(&repo, &[], change(8), "leaked.txt", b"token=hunter3\n", 9).await;
                go.send(()).unwrap();
            }
        );
        let mut kept: Vec<(ContentId, Option<KeptBy>)> = redacted
            .unwrap()
            .contents
            .iter()
            .map(|c| (c.content, c.kept))
            .collect();
        kept.sort();
        let mut expected = vec![(first, None), (second, Some(KeptBy::Files))];
        expected.sort();
        assert_eq!(kept, expected);
        assert_eq!(repo.engine.read_content(first).await.unwrap(), None);
        assert!(repo.engine.read_content(second).await.unwrap().is_some());
    });
}

#[test]
fn a_set_whose_contents_a_redaction_deleted_while_it_ran_is_refused() {
    run(async {
        let repo = Repo::new().await;
        let (set, first, _) = secret_plan(&repo).await;
        // The set reads the contents of the first version, held by no attachment, then waits.
        let (paused, reached, go) = Paused::on(repo.meta.clone(), ATTACHMENT_PREFIX);
        let ada = Engine::open(repo.clock.clone(), repo.objects.clone(), paused)
            .await
            .unwrap()
            .acting_for("ada");
        let root = as_user(&repo, "root");
        let (context, copy) = (kind("context"), name("copy"));
        let (answer, ()) = tokio::join!(
            ada.set_attachment(&AttachSubject::Repo, &context, &copy, first, None),
            async {
                reached.await.unwrap();
                root.redact_attachment(&set.subject, &set.kind, &set.name, "secret")
                    .await
                    .unwrap();
                go.send(()).unwrap();
            }
        );
        assert_eq!(
            attachment_refused(answer),
            AttachmentRefusal::MissingContent { content: first }
        );
        assert_eq!(repo.engine.read_content(first).await.unwrap(), None);
    });
}
