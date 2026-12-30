//! Attestations: a user vouches for the change of a changeset, bound to its patch id so that
//! a clean rebase keeps it, or for its exact tree. Kept by subject, kind and user: the same
//! user attesting the same kind again replaces; revoked, the record stays with who revoked
//! it and when; every attestation and revocation is logged. The author is the user the
//! engine acts for, never one the call names.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use common::bare::Bare;
use common::{
    EPOCH_MILLIS, Repo, changes, changeset, content, copy, encoded, put_all, refusal, run, write,
};
use urd_engine::state::{
    ATTESTATION_LOG_PREFIX, ATTESTATION_PREFIX, attestation_key, decode_attestation,
    encode_attestation,
};
use urd_engine::{
    About, Attestation, AttestationKind, AttestationLogPage, AttestationRefusal, Error, MAX_NOTE,
    Refusal, RepoApi, Revoked, Subject,
};
use urd_meta::{KeyRange, MetaBackend};
use urd_types::Hash;
use urd_types::id::{ChangesetId, PatchId, TreeId};

fn kind(text: &str) -> AttestationKind {
    AttestationKind::new(text).unwrap()
}

/// The contents the changesets of these tests name, put.
async fn put(repo: &Repo) {
    put_all(&repo.engine, &(0..8).map(content).collect::<Vec<_>>()).await;
}

/// A history: `base` writes `a` and `b`; `other` on it writes `c`. Each later changeset of
/// a test goes on one of them.
async fn history(repo: &Repo) -> (ChangesetId, ChangesetId) {
    put(repo).await;
    let base = changeset(
        &[],
        changes([("a", write(&content(0))), ("b", write(&content(1)))]),
        1,
    );
    let (base_bytes, base_id) = encoded(&base);
    let other = changeset(&[base_id], changes([("c", write(&content(2)))]), 2);
    let (other_bytes, other_id) = encoded(&other);
    repo.engine
        .put_changesets(vec![base_bytes, other_bytes])
        .await
        .unwrap();
    (base_id, other_id)
}

/// The changeset on `parent` that writes `d` and copies `a` of `parent` to `e`, at `millis`:
/// made known, with its id and its patch id.
async fn work(repo: &Repo, parent: ChangesetId, millis: i64) -> (ChangesetId, PatchId) {
    let cs = changeset(
        &[parent],
        changes([
            ("d", write(&content(3))),
            ("e", copy(&content(0), "a", parent)),
        ]),
        millis,
    );
    let (bytes, id) = encoded(&cs);
    repo.engine.put_changesets(vec![bytes]).await.unwrap();
    (id, cs.patch_id(|_| None).unwrap())
}

/// The engine of `repo` acting for `user`.
fn as_user(repo: &Repo, user: &str) -> common::MemEngine {
    repo.engine.clone().acting_for(user)
}

#[test]
fn an_approval_of_a_change_is_kept_by_its_patch_id_with_its_author_and_time() {
    run(async {
        let repo = Repo::new().await;
        let (_, other) = history(&repo).await;
        let (work, patch) = work(&repo, other, 3).await;
        let ada = as_user(&repo, "ada");
        repo.clock.set(EPOCH_MILLIS + 10);
        let made = ada
            .attest(
                work,
                About::Change,
                &kind("approval"),
                Some("looks right"),
                None,
                None,
            )
            .await
            .unwrap();
        let expected = Attestation {
            subject: Subject::Change(patch),
            kind: kind("approval"),
            by: "ada".to_owned(),
            made: EPOCH_MILLIS + 10,
            expires: None,
            note: Some("looks right".to_owned()),
            revoked: None,
            writer: true,
            agent: None,
        };
        assert_eq!(made, expected);
        repo.clock.set(EPOCH_MILLIS + 20);
        // Any reader lists it, acting for whoever.
        let listed = repo.engine.attestations(work).await.unwrap();
        assert_eq!(listed.patch, patch);
        assert_eq!(listed.tree, repo.engine.root_tree(work).await.unwrap());
        assert_eq!(listed.of_change, vec![expected]);
        assert_eq!(listed.of_tree, Vec::new());
        assert_eq!(listed.now, EPOCH_MILLIS + 20);
    });
}

#[test]
fn an_attestation_of_a_tree_is_kept_by_the_tree_and_shown_for_every_changeset_of_it() {
    run(async {
        let repo = Repo::new().await;
        let (base, _) = history(&repo).await;
        // Two changesets of one tree and one patch, made at two times: two ids.
        let (first, _) = work(&repo, base, 3).await;
        let (second, _) = work(&repo, base, 4).await;
        assert_ne!(first, second);
        let tree = repo.engine.root_tree(first).await.unwrap();
        let ci = as_user(&repo, "ci");
        let made = ci
            .attest(first, About::Tree, &kind("ci/linux"), None, None, None)
            .await
            .unwrap();
        assert_eq!(made.subject, Subject::Tree(tree));
        assert_eq!(made.by, "ci");
        let listed = repo.engine.attestations(second).await.unwrap();
        assert_eq!(listed.of_tree, vec![made]);
        assert_eq!(listed.of_change, Vec::new());
    });
}

#[test]
fn a_rebased_changeset_shows_the_approvals_of_its_version_before() {
    run(async {
        let repo = Repo::new().await;
        let (base, other) = history(&repo).await;
        // The same work on `base`, then on `other`: its copy names the parent it is on.
        let (before, patch) = work(&repo, base, 3).await;
        let (after, rebased_patch) = work(&repo, other, 3).await;
        assert_eq!(patch, rebased_patch);
        let ada = as_user(&repo, "ada");
        let approval = ada
            .attest(before, About::Change, &kind("approval"), None, None, None)
            .await
            .unwrap();
        ada.attest(before, About::Tree, &kind("ci/linux"), None, None, None)
            .await
            .unwrap();
        let listed = repo.engine.attestations(after).await.unwrap();
        assert_eq!(listed.of_change, vec![approval]);
        // Its tree is another: the pass of the tree before says nothing of it.
        assert_eq!(listed.of_tree, Vec::new());

        // Any change to a file: the approval no longer shows.
        let edited = changeset(
            &[other],
            changes([
                ("d", write(&content(4))),
                ("e", copy(&content(0), "a", other)),
            ]),
            3,
        );
        let (bytes, edited) = encoded(&edited);
        repo.engine.put_changesets(vec![bytes]).await.unwrap();
        let listed = repo.engine.attestations(edited).await.unwrap();
        assert_eq!(listed.of_change, Vec::new());
    });
}

#[test]
fn the_same_user_attesting_the_same_kind_again_replaces_it() {
    run(async {
        let repo = Repo::new().await;
        let (_, other) = history(&repo).await;
        let (work, _) = work(&repo, other, 3).await;
        let ada = as_user(&repo, "ada");
        ada.attest(
            work,
            About::Change,
            &kind("approval"),
            Some("first"),
            None,
            None,
        )
        .await
        .unwrap();
        repo.clock.set(EPOCH_MILLIS + 5);
        let again = ada
            .attest(
                work,
                About::Change,
                &kind("approval"),
                None,
                Some(EPOCH_MILLIS + 99),
                None,
            )
            .await
            .unwrap();
        assert_eq!(again.made, EPOCH_MILLIS + 5);
        assert_eq!(again.note, None);
        assert_eq!(again.expires, Some(EPOCH_MILLIS + 99));
        let listed = repo.engine.attestations(work).await.unwrap();
        assert_eq!(listed.of_change, vec![again]);
    });
}

#[test]
fn attestations_are_listed_by_kind_then_by_user() {
    run(async {
        let repo = Repo::new().await;
        let (_, other) = history(&repo).await;
        let (work, _) = work(&repo, other, 3).await;
        for (user, what) in [
            ("zoe", "approval"),
            ("ada", "security-review"),
            ("bob", "approval"),
            ("ada", "approval"),
        ] {
            as_user(&repo, user)
                .attest(work, About::Change, &kind(what), None, None, None)
                .await
                .unwrap();
        }
        let listed = repo.engine.attestations(work).await.unwrap();
        let order: Vec<(&str, &str)> = listed
            .of_change
            .iter()
            .map(|a| (a.kind.as_str(), a.by.as_str()))
            .collect();
        assert_eq!(
            order,
            [
                ("approval", "ada"),
                ("approval", "bob"),
                ("approval", "zoe"),
                ("security-review", "ada")
            ]
        );
    });
}

#[test]
fn a_revoked_attestation_is_kept_with_who_revoked_it_and_when() {
    run(async {
        let repo = Repo::new().await;
        let (_, other) = history(&repo).await;
        let (work, _) = work(&repo, other, 3).await;
        let ada = as_user(&repo, "ada");
        let made = ada
            .attest(work, About::Change, &kind("approval"), None, None, None)
            .await
            .unwrap();
        repo.clock.set(EPOCH_MILLIS + 7);
        // An admin's engine revokes it: who may is the server's to check.
        let admin = as_user(&repo, "root");
        let revoked = admin
            .revoke(work, About::Change, &kind("approval"), "ada", None)
            .await
            .unwrap();
        let expected = Attestation {
            revoked: Some(Revoked {
                by: "root".to_owned(),
                millis: EPOCH_MILLIS + 7,
            }),
            ..made
        };
        assert_eq!(revoked, expected);
        assert_eq!(
            repo.engine.attestations(work).await.unwrap().of_change,
            vec![expected.clone()]
        );
        // Sent again, it answers with the record as it is, and logs nothing more.
        let log = repo.engine.attestation_log(None, 100).await.unwrap();
        repo.clock.set(EPOCH_MILLIS + 8);
        assert_eq!(
            ada.revoke(work, About::Change, &kind("approval"), "ada", None)
                .await
                .unwrap(),
            expected
        );
        assert_eq!(repo.engine.attestation_log(None, 100).await.unwrap(), log);
        // Attested again, it holds again.
        let again = ada
            .attest(work, About::Change, &kind("approval"), None, None, None)
            .await
            .unwrap();
        assert_eq!(again.revoked, None);
    });
}

#[test]
fn revoking_an_attestation_that_is_not_there_is_refused() {
    run(async {
        let repo = Repo::new().await;
        let (_, other) = history(&repo).await;
        let (work, patch) = work(&repo, other, 3).await;
        let ada = as_user(&repo, "ada");
        ada.attest(work, About::Change, &kind("approval"), None, None, None)
            .await
            .unwrap();
        let missing = |what: &str, by: &str, subject| {
            Refusal::Attestation(AttestationRefusal::Missing {
                subject,
                kind: kind(what),
                by: by.to_owned(),
            })
        };
        assert_eq!(
            refusal(
                ada.revoke(work, About::Change, &kind("approval"), "bob", None)
                    .await
            ),
            missing("approval", "bob", Subject::Change(patch))
        );
        assert_eq!(
            refusal(
                ada.revoke(work, About::Change, &kind("ci/linux"), "ada", None)
                    .await
            ),
            missing("ci/linux", "ada", Subject::Change(patch))
        );
        let tree = repo.engine.root_tree(work).await.unwrap();
        assert_eq!(
            refusal(
                ada.revoke(work, About::Tree, &kind("approval"), "ada", None)
                    .await
            ),
            missing("approval", "ada", Subject::Tree(tree))
        );
    });
}

#[test]
fn an_attestation_past_its_expiry_is_listed_with_it() {
    run(async {
        let repo = Repo::new().await;
        let (_, other) = history(&repo).await;
        let (work, _) = work(&repo, other, 3).await;
        let ada = as_user(&repo, "ada");
        let made = ada
            .attest(
                work,
                About::Change,
                &kind("approval"),
                None,
                Some(EPOCH_MILLIS + 100),
                None,
            )
            .await
            .unwrap();
        let listed = repo.engine.attestations(work).await.unwrap();
        assert!(!listed.of_change[0].is_expired_at(listed.now));
        assert!(listed.of_change[0].holds_at(listed.now));
        repo.clock.set(EPOCH_MILLIS + 100);
        let listed = repo.engine.attestations(work).await.unwrap();
        assert_eq!(listed.of_change, vec![made]);
        assert!(listed.of_change[0].is_expired_at(listed.now));
        assert!(!listed.of_change[0].holds_at(listed.now));
        // One made expired already is kept, and listed expired.
        ada.attest(work, About::Tree, &kind("ci/linux"), None, Some(1), None)
            .await
            .unwrap();
        let listed = repo.engine.attestations(work).await.unwrap();
        assert!(listed.of_tree[0].is_expired_at(listed.now));
    });
}

#[test]
fn a_note_is_at_most_four_kibibytes() {
    run(async {
        let repo = Repo::new().await;
        let (_, other) = history(&repo).await;
        let (work, _) = work(&repo, other, 3).await;
        let ada = as_user(&repo, "ada");
        assert_eq!(MAX_NOTE, 4096);
        let longest = "é".repeat(MAX_NOTE / 2);
        let made = ada
            .attest(
                work,
                About::Change,
                &kind("approval"),
                Some(&longest),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(made.note.as_deref(), Some(longest.as_str()));
        let longer = format!("{longest}x");
        assert_eq!(
            refusal(
                ada.attest(
                    work,
                    About::Change,
                    &kind("approval"),
                    Some(&longer),
                    None,
                    None
                )
                .await
            ),
            Refusal::Attestation(AttestationRefusal::NoteTooLong {
                len: MAX_NOTE + 1,
                max: MAX_NOTE
            })
        );
        // An empty note is none.
        let made = ada
            .attest(work, About::Change, &kind("approval"), Some(""), None, None)
            .await
            .unwrap();
        assert_eq!(made.note, None);
    });
}

#[test]
fn an_engine_acting_for_no_one_attests_and_revokes_nothing() {
    run(async {
        let repo = Repo::new().await;
        let (_, other) = history(&repo).await;
        let (work, _) = work(&repo, other, 3).await;
        let none = Refusal::Attestation(AttestationRefusal::NoUser);
        assert_eq!(
            refusal(
                repo.engine
                    .attest(work, About::Change, &kind("approval"), None, None, None)
                    .await
            ),
            none
        );
        as_user(&repo, "ada")
            .attest(work, About::Change, &kind("approval"), None, None, None)
            .await
            .unwrap();
        assert_eq!(
            refusal(
                repo.engine
                    .revoke(work, About::Change, &kind("approval"), "ada", None)
                    .await
            ),
            none
        );
        // A user whose name breaks the rules of a user.
        let comma = as_user(&repo, "a,b");
        assert_eq!(
            refusal(
                comma
                    .attest(work, About::Change, &kind("approval"), None, None, None)
                    .await
            ),
            Refusal::Attestation(AttestationRefusal::BadUser {
                user: "a,b".to_owned()
            })
        );
    });
}

#[test]
fn an_attestation_names_a_known_changeset() {
    run(async {
        let repo = Repo::new().await;
        history(&repo).await;
        let unknown = ChangesetId::from_hash(Hash::from_bytes([7; 32]));
        let ada = as_user(&repo, "ada");
        for about in [About::Change, About::Tree] {
            assert!(matches!(
                ada.attest(unknown, about, &kind("approval"), None, None, None).await,
                Err(Error::Unknown(id)) if id == unknown
            ));
            assert!(matches!(
                ada.revoke(unknown, about, &kind("approval"), "ada", None).await,
                Err(Error::Unknown(id)) if id == unknown
            ));
        }
        assert!(matches!(
            repo.engine.attestations(unknown).await,
            Err(Error::Unknown(id)) if id == unknown
        ));
    });
}

#[test]
fn the_log_holds_every_attestation_and_revocation_oldest_first_in_pages() {
    run(async {
        let repo = Repo::new().await;
        let (_, other) = history(&repo).await;
        let (work, patch) = work(&repo, other, 3).await;
        let ada = as_user(&repo, "ada");
        let bob = as_user(&repo, "bob");
        let first = ada
            .attest(work, About::Change, &kind("approval"), None, None, None)
            .await
            .unwrap();
        let second = bob
            .attest(
                work,
                About::Tree,
                &kind("ci/linux"),
                Some("green"),
                None,
                None,
            )
            .await
            .unwrap();
        let third = bob
            .revoke(work, About::Change, &kind("approval"), "ada", None)
            .await
            .unwrap();
        let page = repo.engine.attestation_log(None, 100).await.unwrap();
        let logged: Vec<&Attestation> = page.entries.iter().map(|e| &e.attestation).collect();
        assert_eq!(logged, [&first, &second, &third]);
        assert!(!page.more);
        assert_eq!(page.entries[0].attestation.subject, Subject::Change(patch));
        let sequences: Vec<u64> = page.entries.iter().map(|e| e.sequence).collect();
        assert!(sequences.windows(2).all(|pair| pair[0] < pair[1]));

        // In pages: two, then the rest after the last of them.
        let head = repo.engine.attestation_log(None, 2).await.unwrap();
        assert_eq!(head.entries, page.entries[..2]);
        assert!(head.more);
        let rest = repo
            .engine
            .attestation_log(Some(head.entries[1].sequence), 2)
            .await
            .unwrap();
        assert_eq!(
            rest,
            AttestationLogPage {
                entries: page.entries[2..].to_vec(),
                more: false
            }
        );
        assert_eq!(
            refusal(repo.engine.attestation_log(None, 0).await),
            Refusal::ZeroLimit
        );
    });
}

#[test]
fn an_attestation_and_a_revocation_are_one_transaction_each() {
    run(async {
        let repo = Repo::new().await;
        let (_, other) = history(&repo).await;
        let (work, _) = work(&repo, other, 3).await;
        let ada = as_user(&repo, "ada");
        let revision = || async { repo.meta.get(b"engine/format").await.unwrap().revision };
        let before = revision().await;
        ada.attest(work, About::Change, &kind("approval"), None, None, None)
            .await
            .unwrap();
        assert_eq!(revision().await, before + 1);
        ada.revoke(work, About::Change, &kind("approval"), "ada", None)
            .await
            .unwrap();
        assert_eq!(revision().await, before + 2);
    });
}

#[test]
fn the_records_lie_by_subject_kind_and_user_and_decode_only_as_written() {
    run(async {
        let repo = Repo::new().await;
        let (_, other) = history(&repo).await;
        let (work, patch) = work(&repo, other, 3).await;
        let ada = as_user(&repo, "ada");
        let made = ada
            .attest(
                work,
                About::Change,
                &kind("approval"),
                Some("ok"),
                Some(9),
                None,
            )
            .await
            .unwrap();
        let key = attestation_key(&Subject::Change(patch), &kind("approval"), "ada", None);
        let mut expected_key = b"attest/c".to_vec();
        expected_key.extend_from_slice(patch.hash().as_bytes());
        expected_key.extend_from_slice(b"approval\0ada");
        assert_eq!(key, expected_key);
        assert!(key.starts_with(ATTESTATION_PREFIX));
        let records = repo
            .meta
            .scan(KeyRange::prefix(ATTESTATION_PREFIX), 10)
            .await
            .unwrap()
            .value;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, key);
        let bytes = &records[0].1.value;
        assert_eq!(*bytes, encode_attestation(&made));
        assert_eq!(decode_attestation(&key, bytes).unwrap(), made);
        let logged = repo
            .meta
            .scan(KeyRange::prefix(ATTESTATION_LOG_PREFIX), 10)
            .await
            .unwrap()
            .value;
        assert_eq!(logged.len(), 1);
        assert_eq!(logged[0].1.value, *bytes);

        // The bytes, frozen: {0: change, 1: patch id, 2: kind, 3: by, 4: made, 5: expires,
        // 6: note, 9: a writer's}; then a tree's, revoked, by a reader.
        let mut frozen = vec![0xa8, 0x00, 0x00, 0x01, 0x58, 0x20];
        frozen.extend_from_slice(patch.hash().as_bytes());
        frozen.extend_from_slice(&[0x02, 0x68]);
        frozen.extend_from_slice(b"approval");
        frozen.extend_from_slice(&[0x03, 0x63]);
        frozen.extend_from_slice(b"ada");
        frozen.extend_from_slice(&[0x04, 0x1b]);
        frozen.extend_from_slice(&EPOCH_MILLIS.to_be_bytes());
        frozen.extend_from_slice(&[0x05, 0x09, 0x06, 0x62]);
        frozen.extend_from_slice(b"ok");
        frozen.extend_from_slice(&[0x09, 0xf5]);
        assert_eq!(*bytes, frozen);
        let tree = TreeId::from_hash(Hash::from_bytes([3; 32]));
        let revoked = Attestation {
            subject: Subject::Tree(tree),
            kind: kind("ci"),
            by: "b".to_owned(),
            made: -1,
            expires: None,
            note: None,
            revoked: Some(Revoked {
                by: "c".to_owned(),
                millis: 2,
            }),
            writer: false,
            agent: None,
        };
        let mut frozen = vec![0xa7, 0x00, 0x01, 0x01, 0x58, 0x20];
        frozen.extend_from_slice(&[3; 32]);
        frozen.extend_from_slice(&[0x02, 0x62, b'c', b'i', 0x03, 0x61, b'b', 0x04, 0x20]);
        frozen.extend_from_slice(&[0x07, 0x61, b'c', 0x08, 0x02]);
        assert_eq!(encode_attestation(&revoked), frozen);
        let key = attestation_key(&revoked.subject, &revoked.kind, &revoked.by, None);
        assert_eq!(decode_attestation(&key, &frozen).unwrap(), revoked);

        // Refused: a field unknown, out of place, of the wrong type; a revocation half
        // there; a kind or a user that breaks its rules; an empty note.
        let bad = [
            {
                let mut b = [&frozen[..], &[0x0a, 0x00]].concat();
                b[0] = 0xa8;
                b
            },
            {
                let mut b = frozen.clone();
                b[0] = 0xa6;
                b.truncate(b.len() - 2);
                b
            },
            {
                let mut b = frozen.clone();
                b[2] = 0x02;
                b
            },
        ];
        for bytes in bad {
            assert!(decode_attestation(&key, &bytes).is_err(), "{bytes:02x?}");
        }
    });
}

#[test]
fn an_attestation_says_whether_its_author_writes_the_repository() {
    run(async {
        let repo = Repo::new().await;
        let (_, other) = history(&repo).await;
        let (work, patch) = work(&repo, other, 3).await;
        // An engine writes unless it is told its user only reads: a repository in the
        // caller's own process is theirs.
        let ada = as_user(&repo, "ada");
        assert!(ada.writes());
        let made = ada
            .attest(work, About::Change, &kind("approval"), None, None, None)
            .await
            .unwrap();
        assert!(made.writer);
        // A reader's is kept, marked so; made again by the same user as a writer, it is
        // theirs as a writer's.
        let reader = as_user(&repo, "rita").writing(false);
        assert!(!reader.writes());
        let read = reader
            .attest(work, About::Change, &kind("approval"), None, None, None)
            .await
            .unwrap();
        assert!(!read.writer);
        let listed = repo.engine.attestations(work).await.unwrap().of_change;
        assert_eq!(listed, vec![made.clone(), read.clone()]);
        let again = as_user(&repo, "rita")
            .attest(work, About::Change, &kind("approval"), None, None, None)
            .await
            .unwrap();
        assert!(again.writer);
        // A revocation keeps the mark of the attestation it revokes.
        let revoked = as_user(&repo, "root")
            .writing(false)
            .revoke(work, About::Change, &kind("approval"), "ada", None)
            .await
            .unwrap();
        assert!(revoked.writer);
        // A value written before the mark was kept has no field 9: not a writer's. The
        // field is `true` or absent: `false` is not how it is written.
        let key = attestation_key(&Subject::Change(patch), &kind("approval"), "ada", None);
        let mut old = vec![0xa5, 0x00, 0x00, 0x01, 0x58, 0x20];
        old.extend_from_slice(patch.hash().as_bytes());
        old.extend_from_slice(&[0x02, 0x68]);
        old.extend_from_slice(b"approval");
        old.extend_from_slice(&[0x03, 0x63]);
        old.extend_from_slice(b"ada");
        old.extend_from_slice(&[0x04, 0x03]);
        let decoded = decode_attestation(&key, &old).unwrap();
        assert!(!decoded.writer);
        assert_eq!(encode_attestation(&decoded), old);
        let mut written_false = old.clone();
        written_false[0] = 0xa6;
        written_false.extend_from_slice(&[0x09, 0xf4]);
        assert!(decode_attestation(&key, &written_false).is_err());
    });
}

#[test]
fn an_implementation_that_keeps_no_attestations_refuses_every_one() {
    run(async {
        let repo = Repo::new().await;
        let (_, other) = history(&repo).await;
        let (work, _) = work(&repo, other, 3).await;
        let engine = as_user(&repo, "ada");
        let bare = Bare(&engine);
        let refused = Refusal::Attestation(AttestationRefusal::NotKept);
        assert_eq!(
            refusal(
                bare.attest(work, About::Change, &kind("approval"), None, None, None)
                    .await
            ),
            refused
        );
        assert_eq!(refusal(bare.attestations(work).await), refused);
        assert_eq!(
            refusal(
                bare.revoke(work, About::Change, &kind("approval"), "ada", None)
                    .await
            ),
            refused
        );
        assert_eq!(
            bare.attestation_log(None, 10).await.unwrap(),
            AttestationLogPage::default()
        );
        assert_eq!(
            refusal(bare.attestation_log(None, 0).await),
            Refusal::ZeroLimit
        );
    });
}

#[test]
fn a_kind_has_the_rules_of_a_ref_name() {
    for good in ["approval", "ci/linux", "security-review", "a.b_c-1"] {
        assert_eq!(AttestationKind::new(good).unwrap().as_str(), good);
    }
    for bad in [
        "", "Approval", "a//b", "/a", "a/", "a b", "-a", "a..b", "a.lock", "a.",
    ] {
        assert!(AttestationKind::new(bad).is_err(), "{bad:?}");
    }
    assert_eq!(AttestationKind::approval().as_str(), "approval");
    assert_eq!(About::default(), About::Change);
}
