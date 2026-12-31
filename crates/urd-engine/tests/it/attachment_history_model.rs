//! The history of attachments against a model: plain maps, which know nothing of stores.
//! Random sets, replacements, removals, new sets after a removal, redactions, and deletions
//! of a workspace made again after, over a few attachments of three subjects, some of them
//! sharing contents. After each step the history of every attachment, read a page at a
//! time, is the model's; every version of it that has contents reads as the model says,
//! its bytes too, unless a redaction of an attachment that held the same bytes deleted
//! them; and the versions of one attachment only grow.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use common::{EPOCH_MILLIS, MemEngine, Repo, put_all, run};
use proptest::prelude::*;
use proptest::test_runner::{TestRng, TestRunner};
use urd_engine::{
    AttachSubject, Attachment, AttachmentAction, AttachmentKind, AttachmentName, AttachmentRefusal,
    AttachmentVersion, Error, Redaction, Refusal, RepoApi, WorkspaceName,
};
use urd_types::id::{ChangeId, ContentId};

/// The workspace of the model, deleted and made again.
const WORKSPACE: &str = "w";

/// The attachments of each subject: two kinds of one name, and another name.
const ATTACHMENTS: [(&str, &str); 3] = [("plan", "p"), ("notes", "p"), ("plan", "q")];

/// How many contents there are to set.
const CONTENTS: usize = 4;

/// The users who write.
const USERS: [&str; 2] = ["ada", "bob"];

fn subject(n: usize) -> AttachSubject {
    match n {
        0 => AttachSubject::Repo,
        1 => AttachSubject::Workspace(WorkspaceName::new(WORKSPACE).unwrap()),
        _ => AttachSubject::Change(ChangeId::from_bytes([1; 16])),
    }
}

fn kind_name(n: usize) -> (AttachmentKind, AttachmentName) {
    let (kind, name) = ATTACHMENTS[n];
    (
        AttachmentKind::new(kind).unwrap(),
        AttachmentName::new(name).unwrap(),
    )
}

/// The bytes of the contents numbered `n`.
fn bytes(n: usize) -> Vec<u8> {
    format!("contents {n}\n").into_bytes()
}

fn id(n: usize) -> ContentId {
    ContentId::of(&bytes(n))
}

#[derive(Clone, Debug)]
enum Op {
    Set {
        subject: usize,
        attachment: usize,
        content: usize,
        user: usize,
    },
    Remove {
        subject: usize,
        attachment: usize,
    },
    Redact {
        subject: usize,
        attachment: usize,
    },
    DeleteWorkspace,
    MakeWorkspace,
}

fn op() -> impl Strategy<Value = Op> {
    let at = || (0..3_usize, 0..ATTACHMENTS.len());
    prop_oneof![
        10 => (at(), 0..CONTENTS, 0..USERS.len()).prop_map(|((subject, attachment), content, user)| {
            Op::Set { subject, attachment, content, user }
        }),
        3 => at().prop_map(|(subject, attachment)| Op::Remove { subject, attachment }),
        2 => at().prop_map(|(subject, attachment)| Op::Redact { subject, attachment }),
        1 => Just(Op::DeleteWorkspace),
        1 => Just(Op::MakeWorkspace),
    ]
}

/// A version of an attachment, as the model keeps it.
#[derive(Clone, Debug)]
struct Record {
    version: u64,
    action: AttachmentAction,
    by: String,
    millis: i64,
    /// The contents, by number; `None` once redacted, and for a redaction.
    content: Option<usize>,
    redaction: Option<Redaction>,
}

/// An attachment of a subject, as the model keeps it.
#[derive(Clone, Debug, Default)]
struct Slot {
    /// The attachment there: its contents, version, author and time.
    current: Option<(usize, u64, String, i64)>,
    /// Its history, the oldest first: since its workspace was made, for one of a workspace.
    history: Vec<Record>,
    /// The contents its entries of the log name, that no redaction stripped yet: of every
    /// workspace of the name, for one of a workspace.
    logged: BTreeSet<usize>,
    /// Whether an entry of the log ever named it.
    noted: bool,
    /// Its greatest version so far.
    newest: u64,
}

#[derive(Debug)]
struct Model {
    slots: BTreeMap<(usize, usize), Slot>,
    workspace: bool,
    /// The contents a redaction deleted, until they are put again.
    withdrawn: BTreeSet<usize>,
}

/// The outcomes a run saw, by kind.
type Seen = Mutex<BTreeMap<&'static str, usize>>;

fn note(seen: &Seen, kind: &'static str) {
    *seen.lock().unwrap().entry(kind).or_default() += 1;
}

/// The refusal of a call on attachments.
fn attachment_refused<T: std::fmt::Debug>(result: Result<T, Error>) -> AttachmentRefusal {
    match result {
        Err(Error::Refused(Refusal::Attachment(why))) => why,
        other => panic!("not a refusal of attachments: {other:?}"),
    }
}

/// The sequence of the last entry of the log.
async fn last_logged(engine: &MemEngine) -> u64 {
    let mut after = None;
    let mut last = 0;
    loop {
        let page = engine.attachment_log(after, 1000).await.unwrap();
        if let Some(entry) = page.entries.last() {
            last = entry.sequence;
            after = Some(last);
        }
        if !page.more {
            return last;
        }
    }
}

impl Model {
    fn slot(&mut self, subject: usize, attachment: usize) -> &mut Slot {
        self.slots.entry((subject, attachment)).or_default()
    }

    /// How many attachments other than `(subject, attachment)` hold the contents `content`.
    fn holders(&self, content: usize, but: (usize, usize)) -> usize {
        self.slots
            .iter()
            .filter(|(at, slot)| {
                **at != but && slot.current.as_ref().is_some_and(|c| c.0 == content)
            })
            .count()
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one step of the model, each op in turn"
)]
async fn step(repo: &Repo, model: &mut Model, seen: &Seen, op: &Op, millis: i64) {
    repo.clock.set(millis);
    match *op {
        Op::Set {
            subject: s,
            attachment: a,
            content,
            user,
        } => {
            let engine = repo.engine.clone().acting_for(USERS[user]);
            put_all(&repo.engine, &[bytes(content)]).await;
            model.withdrawn.remove(&content);
            let (kind, name) = kind_name(a);
            let expected = model.slot(s, a).current.as_ref().map(|c| c.1);
            let set = engine
                .set_attachment(&subject(s), &kind, &name, id(content), expected)
                .await;
            if s == 1 && !model.workspace {
                assert_eq!(
                    attachment_refused(set),
                    AttachmentRefusal::NoWorkspace {
                        name: WorkspaceName::new(WORKSPACE).unwrap()
                    }
                );
                note(seen, "set: no workspace");
                return;
            }
            let set = set.unwrap();
            let slot = model.slot(s, a);
            assert!(
                set.version > slot.newest,
                "{} after {}",
                set.version,
                slot.newest
            );
            note(
                seen,
                match (&slot.current, slot.history.last().map(|r| r.action)) {
                    (Some(_), _) => "set: again",
                    (None, Some(AttachmentAction::Removed)) => "set: after a removal",
                    (None, Some(AttachmentAction::Redacted)) => "set: after a redaction",
                    (None, _) => "set: new",
                },
            );
            slot.newest = set.version;
            slot.current = Some((content, set.version, USERS[user].to_owned(), millis));
            slot.history.push(Record {
                version: set.version,
                action: AttachmentAction::Set,
                by: USERS[user].to_owned(),
                millis,
                content: Some(content),
                redaction: None,
            });
            slot.logged.insert(content);
            slot.noted = true;
        }
        Op::Remove {
            subject: s,
            attachment: a,
        } => {
            let engine = repo.engine.clone().acting_for("ada");
            let (kind, name) = kind_name(a);
            let removed = engine
                .remove_attachment(&subject(s), &kind, &name, None)
                .await;
            let slot = model.slot(s, a);
            let Some((content, ..)) = slot.current.clone() else {
                assert!(matches!(
                    attachment_refused(removed),
                    AttachmentRefusal::Missing { .. }
                ),);
                note(seen, "remove: missing");
                return;
            };
            removed.unwrap();
            let version = last_logged(&repo.engine).await;
            assert!(version > slot.newest);
            slot.newest = version;
            slot.current = None;
            slot.history.push(Record {
                version,
                action: AttachmentAction::Removed,
                by: "ada".to_owned(),
                millis,
                content: Some(content),
                redaction: None,
            });
            note(seen, "remove: removed");
        }
        Op::Redact {
            subject: s,
            attachment: a,
        } => {
            let engine = repo.engine.clone().acting_for("root");
            let (kind, name) = kind_name(a);
            let reason = format!("redacted at {millis}");
            let before = last_logged(&repo.engine).await;
            let redacted = engine
                .redact_attachment(&subject(s), &kind, &name, &reason)
                .await;
            let slot = model.slot(s, a).clone();
            if !slot.noted && slot.current.is_none() {
                assert!(matches!(
                    attachment_refused(redacted),
                    AttachmentRefusal::Missing { .. }
                ));
                note(seen, "redact: missing");
                return;
            }
            redacted.unwrap();
            let mut contents: BTreeSet<usize> = slot.logged.clone();
            contents.extend(slot.current.as_ref().map(|c| c.0));
            if contents.is_empty() {
                // Nothing left to redact: nothing changes.
                assert_eq!(last_logged(&repo.engine).await, before);
                note(seen, "redact: nothing left");
                return;
            }
            for &content in &contents {
                if model.holders(content, (s, a)) == 0 {
                    model.withdrawn.insert(content);
                } else {
                    note(seen, "redact: contents kept");
                }
            }
            let stamp = Redaction {
                by: "root".to_owned(),
                millis,
                reason,
            };
            let version = last_logged(&repo.engine).await;
            let slot = model.slot(s, a);
            assert!(version > slot.newest);
            slot.newest = version;
            note(
                seen,
                if slot.current.is_some() {
                    "redact: there"
                } else if slot.history.is_empty() {
                    "redact: with no history"
                } else {
                    "redact: removed before"
                },
            );
            slot.current = None;
            slot.logged.clear();
            let had_history = !slot.history.is_empty();
            for record in &mut slot.history {
                if record.content.is_some() {
                    record.content = None;
                    record.redaction = Some(stamp.clone());
                }
            }
            if had_history {
                slot.history.push(Record {
                    version,
                    action: AttachmentAction::Redacted,
                    by: "root".to_owned(),
                    millis,
                    content: None,
                    redaction: Some(stamp),
                });
            }
        }
        Op::DeleteWorkspace => {
            let name = WorkspaceName::new(WORKSPACE).unwrap();
            let Some(info) = repo.engine.workspace_info(&name).await.unwrap() else {
                assert!(!model.workspace);
                return;
            };
            assert!(model.workspace);
            repo.engine
                .clone()
                .acting_for("bob")
                .delete_workspace(&name, info.version)
                .await
                .unwrap();
            model.workspace = false;
            let mut went = false;
            for a in 0..ATTACHMENTS.len() {
                let slot = model.slot(1, a);
                if slot.current.take().is_some() {
                    went = true;
                }
                slot.history.clear();
            }
            note(
                seen,
                if went {
                    "delete: with attachments"
                } else {
                    "delete: without"
                },
            );
            if went {
                let version = last_logged(&repo.engine).await;
                for a in 0..ATTACHMENTS.len() {
                    let slot = model.slot(1, a);
                    if slot.noted {
                        slot.newest = slot.newest.max(version);
                    }
                }
            }
        }
        Op::MakeWorkspace => {
            if model.workspace {
                return;
            }
            repo.engine
                .clone()
                .acting_for("ada")
                .make_workspace(&WorkspaceName::new(WORKSPACE).unwrap(), None, None)
                .await
                .unwrap();
            model.workspace = true;
            note(seen, "make: again");
        }
    }
}

/// The version `record` of an attachment, as its history says it.
fn listed(record: &Record) -> AttachmentVersion {
    AttachmentVersion {
        version: record.version,
        action: record.action,
        by: record.by.clone(),
        millis: record.millis,
        content: record.content.map(id),
        size: record.content.map(|c| bytes(c).len() as u64),
        redaction: record.redaction.clone(),
    }
}

/// Checks every attachment of the model against the repository: its history, a page of
/// `limit` at a time, every version of it, and the attachment there.
async fn check_all(repo: &Repo, model: &Model, seen: &Seen, limit: usize) {
    for s in 0..3 {
        for a in 0..ATTACHMENTS.len() {
            let (kind, name) = kind_name(a);
            let subject = subject(s);
            let empty = Slot::default();
            let slot = model.slots.get(&(s, a)).unwrap_or(&empty);
            let mut found: Vec<AttachmentVersion> = Vec::new();
            loop {
                let before = found.last().map(|v| v.version);
                let page = repo
                    .engine
                    .attachment_history(&subject, &kind, &name, before, limit)
                    .await
                    .unwrap();
                let more = page.more;
                found.extend(page.versions);
                if !more {
                    break;
                }
            }
            let wanted: Vec<AttachmentVersion> = slot.history.iter().rev().map(listed).collect();
            assert_eq!(found, wanted, "the history of {subject:?} {kind} {name}");
            assert!(found.windows(2).all(|w| w[0].version > w[1].version));
            for record in &slot.history {
                let read = repo
                    .engine
                    .attachment_version(&subject, &kind, &name, record.version)
                    .await;
                match (record.action, record.content, &record.redaction) {
                    (AttachmentAction::Set, Some(content), _) => {
                        let read = read.unwrap();
                        assert_eq!(
                            read,
                            Attachment {
                                subject: subject.clone(),
                                kind: kind.clone(),
                                name: name.clone(),
                                content: id(content),
                                size: bytes(content).len() as u64,
                                version: record.version,
                                by: record.by.clone(),
                                millis: record.millis,
                            }
                        );
                        let back = repo.engine.read_content(id(content)).await.unwrap();
                        if model.withdrawn.contains(&content) {
                            assert_eq!(back, None);
                            note(seen, "read: bytes another redaction deleted");
                        } else {
                            assert_eq!(back, Some(bytes(content)));
                        }
                    }
                    (AttachmentAction::Set, None, Some(stamp)) => {
                        assert_eq!(
                            attachment_refused(read),
                            AttachmentRefusal::Redacted(stamp.clone())
                        );
                        note(seen, "read: redacted");
                    }
                    _ => {
                        assert_eq!(
                            attachment_refused(read),
                            AttachmentRefusal::NoSuchVersion {
                                version: record.version
                            }
                        );
                    }
                }
            }
            let there = repo
                .engine
                .attachment(&subject, &kind, &name)
                .await
                .unwrap();
            assert_eq!(
                there.map(|t| (t.content, t.version, t.by, t.millis)),
                slot.current
                    .as_ref()
                    .map(|(c, v, by, millis)| (id(*c), *v, by.clone(), *millis))
            );
        }
    }
}

async fn check(ops: Vec<Op>, seen: &Seen) {
    let repo = Repo::new().await;
    repo.engine
        .clone()
        .acting_for("ada")
        .make_workspace(&WorkspaceName::new(WORKSPACE).unwrap(), None, None)
        .await
        .unwrap();
    let mut model = Model {
        slots: BTreeMap::new(),
        workspace: true,
        withdrawn: BTreeSet::new(),
    };
    for (n, op) in (1..).zip(&ops) {
        step(&repo, &mut model, seen, op, EPOCH_MILLIS + n).await;
        let limit = 1 + usize::try_from(n % 3).unwrap();
        check_all(&repo, &model, seen, limit).await;
    }
}

/// Every outcome the model must see.
const KINDS: &[&str] = &[
    "set: new",
    "set: again",
    "set: after a removal",
    "set: after a redaction",
    "set: no workspace",
    "remove: removed",
    "remove: missing",
    "redact: there",
    "redact: removed before",
    "redact: nothing left",
    "redact: contents kept",
    "redact: missing",
    "delete: with attachments",
    "make: again",
    "read: redacted",
    "read: bytes another redaction deleted",
];

#[test]
fn the_history_of_attachments_answers_as_the_model() {
    let config = ProptestConfig {
        cases: 64,
        ..ProptestConfig::default()
    };
    let ops = prop::collection::vec(op(), 10..50);
    // Every outcome must come: the cases that must show each are drawn from a fixed seed,
    // the same on every machine and every run; then as many drawn at random check further.
    let fixed = TestRng::deterministic_rng(config.rng_algorithm);
    let fixed = TestRunner::new_with_rng(config.clone(), fixed);
    let (seen, others) = (Seen::default(), Seen::default());
    for (mut runner, seen) in [(fixed, &seen), (TestRunner::new(config), &others)] {
        let result = runner.run(&ops, |ops| {
            run(check(ops, seen));
            Ok(())
        });
        if let Err(error) = result {
            panic!("{error}");
        }
    }
    let seen = seen.lock().unwrap();
    eprintln!("the outcomes: {seen:#?}");
    for kind in KINDS {
        assert!(seen.contains_key(kind), "never: {kind}");
    }
}
