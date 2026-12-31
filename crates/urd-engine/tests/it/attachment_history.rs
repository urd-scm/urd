//! The history of an attachment: every version it had, as the transaction that wrote it
//! left it, listed newest first a page at a time and read back byte for byte. A removal and
//! a redaction are versions of it too, but no contents to read; a removed attachment keeps
//! its history, and a new set continues it. A redaction scrubs it as it scrubs the log; a
//! workspace deleted takes the history of its attachments with it.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use common::{EPOCH_MILLIS, Repo, put_all, refusal, run};
use urd_engine::{
    AttachSubject, Attachment, AttachmentAction, AttachmentHistoryPage, AttachmentKind,
    AttachmentName, AttachmentRefusal, AttachmentVersion, Redaction, Refusal, RepoApi,
    WorkspaceName,
};
use urd_types::id::{ChangeId, ContentId};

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

/// Bytes to attach, numbered `n`.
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

/// The whole history of the attachment `kind` `name` of `subject`, newest first, read a
/// page of `limit` at a time; each page holds `limit` versions but the last.
async fn history(
    repo: &Repo,
    subject: &AttachSubject,
    kind: &AttachmentKind,
    name: &AttachmentName,
    limit: usize,
) -> Vec<AttachmentVersion> {
    let mut versions: Vec<AttachmentVersion> = Vec::new();
    loop {
        let before = versions.last().map(|v| v.version);
        let page = repo
            .engine
            .attachment_history(subject, kind, name, before, limit)
            .await
            .unwrap();
        assert!(page.versions.len() <= limit);
        if page.more {
            assert_eq!(
                page.versions.len(),
                limit,
                "a page that is not full says more"
            );
        }
        let more = page.more;
        versions.extend(page.versions);
        if !more {
            return versions;
        }
    }
}

/// The version of an attachment set: what its history says of the set.
fn set_version(set: &Attachment) -> AttachmentVersion {
    AttachmentVersion {
        version: set.version,
        action: AttachmentAction::Set,
        by: set.by.clone(),
        millis: set.millis,
        content: Some(set.content),
        size: Some(set.size),
        redaction: None,
    }
}

/// The sequence of the last entry of the log, which names what the last write did.
async fn last_logged(repo: &Repo) -> u64 {
    let mut after = None;
    let mut last = 0;
    loop {
        let page = repo.engine.attachment_log(after, 100).await.unwrap();
        if let Some(entry) = page.entries.last() {
            last = entry.sequence;
            after = Some(last);
        }
        if !page.more {
            return last;
        }
    }
}

// ---------------------------------------------------------------------------------------
// Versions listed and read.

#[test]
fn every_version_of_an_attachment_is_listed_newest_first_and_read_byte_for_byte() {
    run(async {
        let repo = Repo::new().await;
        let subject = AttachSubject::Change(ChangeId::from_bytes([3; 16]));
        let (plan_kind, plan_name) = (kind("plan"), name("plan.md"));
        let mut sets = Vec::new();
        let mut expected = None;
        for n in 1..=3 {
            let user = if n == 2 { "bob" } else { "ada" };
            repo.clock.set(EPOCH_MILLIS + i64::try_from(n).unwrap());
            let content = put(&repo, &plan(n)).await;
            let set = as_user(&repo, user)
                .set_attachment(&subject, &plan_kind, &plan_name, content, expected)
                .await
                .unwrap();
            expected = Some(set.version);
            sets.push(set);
        }
        // Newest first, each as the set wrote it.
        let listed = history(&repo, &subject, &plan_kind, &plan_name, 10).await;
        let wanted: Vec<AttachmentVersion> = sets.iter().rev().map(set_version).collect();
        assert_eq!(listed, wanted);
        assert!(listed.windows(2).all(|w| w[0].version > w[1].version));
        // Each version reads as the attachment was then, its bytes those of then.
        for (n, set) in (1..).zip(&sets) {
            let read = repo
                .engine
                .attachment_version(&subject, &plan_kind, &plan_name, set.version)
                .await
                .unwrap();
            assert_eq!(read, *set);
            assert_eq!(
                repo.engine.read_content(read.content).await.unwrap(),
                Some(plan(n))
            );
        }
        // The log names the same versions.
        let log = repo.engine.attachment_log(None, 100).await.unwrap();
        let logged: Vec<u64> = log
            .entries
            .iter()
            .map(|entry| {
                assert_eq!(entry.attachments.len(), 1);
                assert_eq!(entry.attachments[0].version, entry.sequence);
                entry.attachments[0].version
            })
            .collect();
        let versions: Vec<u64> = sets.iter().map(|set| set.version).collect();
        assert_eq!(logged, versions);
        // Another attachment of the subject has a history of its own.
        let other = history(&repo, &subject, &kind("notes"), &plan_name, 10).await;
        assert_eq!(other, []);
    });
}

#[test]
fn a_removed_attachment_keeps_its_history_and_a_new_set_continues_it() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let subject = AttachSubject::Repo;
        let (k, n) = (kind("notes"), name("rules.md"));
        let first = put(&repo, &plan(1)).await;
        let set = ada
            .set_attachment(&subject, &k, &n, first, None)
            .await
            .unwrap();
        repo.clock.set(EPOCH_MILLIS + 7);
        ada.remove_attachment(&subject, &k, &n, Some(set.version))
            .await
            .unwrap();
        let removal = last_logged(&repo).await;
        let removed = AttachmentVersion {
            version: removal,
            action: AttachmentAction::Removed,
            by: "ada".to_owned(),
            millis: EPOCH_MILLIS + 7,
            content: Some(first),
            size: Some(plan(1).len() as u64),
            redaction: None,
        };
        assert_eq!(
            history(&repo, &subject, &k, &n, 10).await,
            vec![removed.clone(), set_version(&set)]
        );
        // Removed, its old version still reads; the removal is no version to read.
        assert_eq!(
            repo.engine
                .attachment_version(&subject, &k, &n, set.version)
                .await
                .unwrap(),
            set
        );
        assert_eq!(
            attachment_refused(
                repo.engine
                    .attachment_version(&subject, &k, &n, removal)
                    .await
            ),
            AttachmentRefusal::NoSuchVersion { version: removal }
        );
        // Set again, its versions go on growing.
        let second = put(&repo, &plan(2)).await;
        let again = ada
            .set_attachment(&subject, &k, &n, second, None)
            .await
            .unwrap();
        assert!(again.version > removal);
        assert_eq!(
            history(&repo, &subject, &k, &n, 10).await,
            vec![set_version(&again), removed, set_version(&set)]
        );
    });
}

#[test]
fn a_page_of_history_starts_before_the_version_given() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let subject = AttachSubject::Change(ChangeId::from_bytes([9; 16]));
        let (k, n) = (kind("plan"), name("p"));
        let mut versions = Vec::new();
        let mut expected = None;
        for step in 1..=7 {
            let content = put(&repo, &plan(step)).await;
            let set = ada
                .set_attachment(&subject, &k, &n, content, expected)
                .await
                .unwrap();
            expected = Some(set.version);
            versions.push(set.version);
            // Writes of other attachments between, whose versions are not this one's.
            let other = put(&repo, &plan(100 + step)).await;
            ada.set_attachment(
                &subject,
                &kind("notes"),
                &name(&format!("n{step}")),
                other,
                None,
            )
            .await
            .unwrap();
        }
        versions.reverse();
        let page = |before, limit| {
            let engine = repo.engine.clone();
            let (subject, k, n) = (subject.clone(), k.clone(), n.clone());
            async move {
                engine
                    .attachment_history(&subject, &k, &n, before, limit)
                    .await
            }
        };
        let numbers = |page: &AttachmentHistoryPage| -> Vec<u64> {
            page.versions.iter().map(|v| v.version).collect()
        };
        let first = page(None, 3).await.unwrap();
        assert_eq!(numbers(&first), versions[..3]);
        assert!(first.more);
        let second = page(Some(versions[2]), 3).await.unwrap();
        assert_eq!(numbers(&second), versions[3..6]);
        assert!(second.more);
        let last = page(Some(versions[5]), 3).await.unwrap();
        assert_eq!(numbers(&last), versions[6..]);
        assert!(!last.more);
        // A page that ends at the oldest says no more.
        let exact = page(Some(versions[3]), 3).await.unwrap();
        assert_eq!(numbers(&exact), versions[4..]);
        assert!(!exact.more);
        // A page past the largest is cut to it.
        let all = page(None, 100_000).await.unwrap();
        assert_eq!(numbers(&all), versions);
        // A version that is not one of its history starts no page.
        let stranger = versions[0] + 1;
        assert_eq!(
            attachment_refused(page(Some(stranger), 3).await),
            AttachmentRefusal::NoSuchVersion { version: stranger }
        );
        assert_eq!(refusal(page(None, 0).await), Refusal::ZeroLimit);
        // An attachment never set has none.
        let never = repo
            .engine
            .attachment_history(&subject, &k, &name("never"), None, 10)
            .await
            .unwrap();
        assert_eq!(never, AttachmentHistoryPage::default());
    });
}

#[test]
fn a_version_of_another_attachment_or_of_none_is_no_version_of_this_one() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let subject = AttachSubject::Repo;
        let content = put(&repo, &plan(1)).await;
        let one = ada
            .set_attachment(&subject, &kind("plan"), &name("one"), content, None)
            .await
            .unwrap();
        let other_subject = AttachSubject::Change(ChangeId::from_bytes([1; 16]));
        let two = ada
            .set_attachment(&other_subject, &kind("plan"), &name("one"), content, None)
            .await
            .unwrap();
        for (subject, k, n, version) in [
            (&subject, kind("plan"), name("two"), one.version),
            (&subject, kind("notes"), name("one"), one.version),
            (&subject, kind("plan"), name("one"), two.version),
            (&other_subject, kind("plan"), name("one"), one.version),
            (&subject, kind("plan"), name("one"), 0),
            (&subject, kind("plan"), name("one"), u64::MAX),
        ] {
            assert_eq!(
                attachment_refused(
                    repo.engine
                        .attachment_version(subject, &k, &n, version)
                        .await
                ),
                AttachmentRefusal::NoSuchVersion { version },
                "{subject:?} {k} {n} {version}"
            );
        }
    });
}

// ---------------------------------------------------------------------------------------
// Redaction.

/// Checks that `contents`, redacted, read by their ids no more, and that no value of a key of
/// attachments names them.
async fn gone(repo: &Repo, contents: &[ContentId]) {
    for content in contents {
        assert_eq!(repo.engine.read_content(*content).await.unwrap(), None);
    }
    for (key, value, _) in repo.dump().await {
        if key.starts_with(b"attach") {
            for content in contents {
                let bytes = content.hash();
                assert!(
                    !value.windows(32).any(|w| w == bytes.as_bytes()),
                    "{key:?} names a redacted content"
                );
            }
        }
    }
}

#[test]
fn after_a_redaction_no_version_reads_and_the_history_lists_each_without_contents() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let subject = AttachSubject::Change(ChangeId::from_bytes([5; 16]));
        let (k, n) = (kind("context"), name("session"));
        let first = put(&repo, b"token=hunter2\n").await;
        let second = put(&repo, b"token=hunter3\n").await;
        let one = ada
            .set_attachment(&subject, &k, &n, first, None)
            .await
            .unwrap();
        let two = ada
            .set_attachment(&subject, &k, &n, second, Some(one.version))
            .await
            .unwrap();
        repo.clock.set(EPOCH_MILLIS + 50);
        as_user(&repo, "root")
            .redact_attachment(&subject, &k, &n, "a token in a transcript")
            .await
            .unwrap();
        let redaction = last_logged(&repo).await;
        let stamp = Redaction {
            by: "root".to_owned(),
            millis: EPOCH_MILLIS + 50,
            reason: "a token in a transcript".to_owned(),
        };
        let scrubbed = |set: &Attachment| AttachmentVersion {
            content: None,
            size: None,
            redaction: Some(stamp.clone()),
            ..set_version(set)
        };
        let redacted = AttachmentVersion {
            version: redaction,
            action: AttachmentAction::Redacted,
            by: "root".to_owned(),
            millis: EPOCH_MILLIS + 50,
            content: None,
            size: None,
            redaction: Some(stamp.clone()),
        };
        assert_eq!(
            history(&repo, &subject, &k, &n, 2).await,
            vec![redacted.clone(), scrubbed(&two), scrubbed(&one)]
        );
        // No version reads: each says who redacted it, when and why.
        for set in [&one, &two] {
            assert_eq!(
                attachment_refused(
                    repo.engine
                        .attachment_version(&subject, &k, &n, set.version)
                        .await
                ),
                AttachmentRefusal::Redacted(stamp.clone())
            );
        }
        assert_eq!(
            attachment_refused(
                repo.engine
                    .attachment_version(&subject, &k, &n, redaction)
                    .await
            ),
            AttachmentRefusal::NoSuchVersion { version: redaction }
        );
        gone(&repo, &[first, second]).await;
        // Set again with new bytes, the new version reads, the old ones still don't.
        let third = put(&repo, b"no secret here\n").await;
        let three = ada
            .set_attachment(&subject, &k, &n, third, None)
            .await
            .unwrap();
        assert_eq!(
            history(&repo, &subject, &k, &n, 10).await,
            vec![
                set_version(&three),
                redacted,
                scrubbed(&two),
                scrubbed(&one)
            ]
        );
        assert_eq!(
            repo.engine
                .attachment_version(&subject, &k, &n, three.version)
                .await
                .unwrap(),
            three
        );
        assert_eq!(
            attachment_refused(
                repo.engine
                    .attachment_version(&subject, &k, &n, one.version)
                    .await
            ),
            AttachmentRefusal::Redacted(stamp)
        );
    });
}

#[test]
fn a_redaction_of_a_removed_attachment_scrubs_its_removal_too() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let subject = AttachSubject::Repo;
        let (k, n) = (kind("plan"), name("p"));
        let secret = put(&repo, b"password=swordfish\n").await;
        let set = ada
            .set_attachment(&subject, &k, &n, secret, None)
            .await
            .unwrap();
        ada.remove_attachment(&subject, &k, &n, None).await.unwrap();
        let removal = last_logged(&repo).await;
        as_user(&repo, "root")
            .redact_attachment(&subject, &k, &n, "a password")
            .await
            .unwrap();
        let listed = history(&repo, &subject, &k, &n, 10).await;
        let actions: Vec<(u64, AttachmentAction)> =
            listed.iter().map(|v| (v.version, v.action)).collect();
        assert_eq!(
            actions[1..],
            [
                (removal, AttachmentAction::Removed),
                (set.version, AttachmentAction::Set)
            ]
        );
        assert_eq!(actions[0].1, AttachmentAction::Redacted);
        for version in &listed {
            assert_eq!(version.content, None, "{version:?}");
            assert_eq!(version.size, None, "{version:?}");
            assert_eq!(version.redaction.as_ref().unwrap().reason, "a password");
        }
    });
}

// ---------------------------------------------------------------------------------------
// Workspaces.

#[test]
fn the_history_of_a_workspaces_attachments_goes_with_it_and_the_log_keeps_its_record() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let feature = ws("feature");
        ada.make_workspace(&feature, None, None).await.unwrap();
        let subject = AttachSubject::Workspace(feature.clone());
        let (k, n) = (kind("plan"), name("plan.md"));
        let mut expected = None;
        let mut sets = Vec::new();
        for step in 1..=3 {
            let content = put(&repo, &plan(step)).await;
            let set = ada
                .set_attachment(&subject, &k, &n, content, expected)
                .await
                .unwrap();
            expected = Some(set.version);
            sets.push(set);
        }
        // One removed before, whose history goes too.
        let notes = put(&repo, &plan(9)).await;
        ada.set_attachment(&subject, &kind("notes"), &n, notes, None)
            .await
            .unwrap();
        ada.remove_attachment(&subject, &kind("notes"), &n, None)
            .await
            .unwrap();
        assert_eq!(history(&repo, &subject, &k, &n, 10).await.len(), 3);
        let info = repo.engine.workspace_info(&feature).await.unwrap().unwrap();
        ada.delete_workspace(&feature, info.version).await.unwrap();
        // Gone: no history, no version reads.
        assert_eq!(history(&repo, &subject, &k, &n, 10).await, []);
        assert_eq!(history(&repo, &subject, &kind("notes"), &n, 10).await, []);
        for set in &sets {
            assert_eq!(
                attachment_refused(
                    repo.engine
                        .attachment_version(&subject, &k, &n, set.version)
                        .await
                ),
                AttachmentRefusal::NoSuchVersion {
                    version: set.version
                }
            );
        }
        // No key of its history is left.
        let feature_keys = |dump: Vec<(Vec<u8>, Vec<u8>, u64)>| {
            dump.into_iter()
                .filter(|(key, _, _)| {
                    key.starts_with(b"attachver/w") || key.starts_with(b"attachgen/")
                })
                .map(|(key, _, _)| String::from_utf8_lossy(&key).into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(feature_keys(repo.dump().await), Vec::<String>::new());
        // The log keeps its record, each entry naming the version it made.
        let log = repo.engine.attachment_log(None, 100).await.unwrap();
        let sequences: Vec<u64> = log
            .entries
            .iter()
            .filter(|e| e.action == AttachmentAction::Set && e.attachments[0].kind == k)
            .map(|e| e.attachments[0].version)
            .collect();
        let versions: Vec<u64> = sets.iter().map(|set| set.version).collect();
        assert_eq!(sequences, versions);
        // A workspace made again under the name starts with no history.
        ada.make_workspace(&feature, None, None).await.unwrap();
        assert_eq!(history(&repo, &subject, &k, &n, 10).await, []);
        let content = put(&repo, &plan(4)).await;
        let fresh = ada
            .set_attachment(&subject, &k, &n, content, None)
            .await
            .unwrap();
        assert_eq!(
            history(&repo, &subject, &k, &n, 10).await,
            vec![set_version(&fresh)]
        );
        assert_eq!(
            attachment_refused(
                repo.engine
                    .attachment_version(&subject, &k, &n, sets[0].version)
                    .await
            ),
            AttachmentRefusal::NoSuchVersion {
                version: sets[0].version
            }
        );
        // A redaction still finds the log of the first workspace's, and strips it.
        as_user(&repo, "root")
            .redact_attachment(&subject, &k, &n, "an old secret")
            .await
            .unwrap();
        for content in sets.iter().map(|set| set.content) {
            assert_eq!(repo.engine.read_content(content).await.unwrap(), None);
        }
        let listed = history(&repo, &subject, &k, &n, 10).await;
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].action, AttachmentAction::Redacted);
        assert_eq!(listed[1].version, fresh.version);
        assert_eq!(listed[1].content, None);
    });
}

#[test]
fn a_workspace_whose_history_outgrows_one_transaction_is_deleted_whole() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let big = ws("big");
        ada.make_workspace(&big, None, None).await.unwrap();
        let subject = AttachSubject::Workspace(big.clone());
        let (k, n) = (kind("plan"), name("p"));
        let contents = [put(&repo, &plan(1)).await, put(&repo, &plan(2)).await];
        let mut expected = None;
        // More versions than the keys one transaction may write.
        for step in 0..1_200 {
            let set = ada
                .set_attachment(&subject, &k, &n, contents[step % 2], expected)
                .await
                .unwrap();
            expected = Some(set.version);
        }
        assert_eq!(history(&repo, &subject, &k, &n, 1_000).await.len(), 1_200);
        let info = repo.engine.workspace_info(&big).await.unwrap().unwrap();
        ada.delete_workspace(&big, info.version).await.unwrap();
        assert_eq!(history(&repo, &subject, &k, &n, 1_000).await, []);
        let left = repo
            .dump()
            .await
            .into_iter()
            .filter(|(key, _, _)| key.starts_with(b"attachver/w"))
            .count();
        assert_eq!(left, 0);
    });
}

#[test]
fn a_redaction_of_more_versions_than_one_transaction_rewrites_scrubs_each() {
    run(async {
        let repo = Repo::new().await;
        let ada = as_user(&repo, "ada");
        let subject = AttachSubject::Change(ChangeId::from_bytes([3; 16]));
        let (k, n) = (kind("plan"), name("p"));
        let mut expected = None;
        let mut contents = Vec::new();
        // More versions, and more contents, than one transaction of a redaction rewrites.
        for step in 0..600_u64 {
            let content = put(&repo, &plan(step % 200)).await;
            contents.push(content);
            let set = ada
                .set_attachment(&subject, &k, &n, content, expected)
                .await
                .unwrap();
            expected = Some(set.version);
        }
        let root = as_user(&repo, "root");
        let redacted = root
            .redact_attachment(&subject, &k, &n, "too much")
            .await
            .unwrap();
        assert_eq!(redacted.entries, 600);
        let versions = history(&repo, &subject, &k, &n, 1_000).await;
        assert_eq!(versions.len(), 601);
        assert_eq!(versions[0].action, AttachmentAction::Redacted);
        for version in &versions {
            assert_eq!((version.content, version.size), (None, None));
            let stamp = version.redaction.as_ref().unwrap();
            assert_eq!(
                (stamp.by.as_str(), stamp.reason.as_str()),
                ("root", "too much")
            );
        }
        for version in versions.iter().skip(1).step_by(37) {
            assert!(matches!(
                attachment_refused(
                    repo.engine
                        .attachment_version(&subject, &k, &n, version.version)
                        .await
                ),
                AttachmentRefusal::Redacted(_)
            ));
        }
        for content in contents.iter().step_by(41) {
            assert_eq!(repo.engine.read_content(*content).await.unwrap(), None);
        }
    });
}
