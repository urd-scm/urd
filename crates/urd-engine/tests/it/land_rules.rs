//! The rules a ref sets for what lands on it: kept as keys of its value, absent meaning off;
//! changed on the condition of its version, and logged; checked by the land inside the round
//! that moves the ref, against the rules read with its head. `tested` needs an attestation
//! of the tree the ref moves to; approvals need attestations of each changeset's patch id by
//! users other than its author, and refuse a merge inside a file; `strict` refuses any file
//! both sides changed; a squash may be required. A ref with such rules moves only by a land.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::sync::Arc;

use common::rules::check_rules;
use common::stores::Paused;
use common::{
    Clock, EPOCH_MILLIS, MemEngine, Repo, changes, changeset, content, default_ws, encoded, path,
    put_all, refusal, run, write, ws,
};
use urd_engine::state::{
    LANDED_PREFIX, REF_PREFIX, RefLogEntry, RefRulesChange, decode_ref, encode_ref, ref_log_prefix,
};
use urd_engine::{
    About, Approvals, ApproveBy, Approver, AttestationKind, Conflict, ConflictKind, Counting,
    Engine, Error, LandRefusal, LandRequest, Landed, MAX_APPROVAL_PATHS, MAX_APPROVALS,
    MAX_RULE_MODELS, MAX_RULE_USERS, Moves, NoSyntax, NotCounted, Ref, RefName, RefRules,
    RefRulesRefusal, Refusal, RepoApi, Tested, Unapproved,
};
use urd_meta::{KeyRange, MetaBackend};
use urd_types::agent::{Agent, AgentId, Model, ModelPattern};
use urd_types::changeset::{Changeset, FileChange, Person};
use urd_types::id::{ChangeId, ChangesetId, ContentId, PatchId, TreeId};

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

fn kind(text: &str) -> AttestationKind {
    AttestationKind::new(text).unwrap()
}

/// The server's identity in these tests.
fn server() -> Person {
    Person {
        name: "Land Server".to_owned(),
        email: "land@example.com".to_owned(),
    }
}

/// When the lands of these tests happen.
const LAND_MILLIS: i64 = EPOCH_MILLIS + 86_400_000;

/// A repository whose `main` is at a first changeset of `a`, `b`, `notes.txt` and `dir/x`,
/// with no rules, the engine committing as [`server`].
async fn repository() -> (Repo, ChangesetId) {
    let mut repo = Repo::new().await;
    repo.engine = repo.engine.clone().with_committer(server());
    put_all(&repo.engine, &(0..100).map(content).collect::<Vec<_>>()).await;
    put_all(
        &repo.engine,
        &[NOTES.to_vec(), OURS.to_vec(), THEIRS.to_vec()],
    )
    .await;
    let root = changeset(
        &[],
        changes([
            ("a", write(&content(1))),
            ("b", write(&content(2))),
            ("notes.txt", write(NOTES)),
            ("dir/x", write(&content(4))),
        ]),
        EPOCH_MILLIS,
    );
    let (bytes, root_id) = encoded(&root);
    let version = repo
        .engine
        .workspace(&default_ws())
        .await
        .unwrap()
        .unwrap()
        .version;
    repo.engine
        .create_changesets(&default_ws(), vec![bytes], version)
        .await
        .unwrap();
    repo.engine
        .make_ref(&main_ref(), root_id, RefRules::default())
        .await
        .unwrap();
    repo.clock.set(LAND_MILLIS);
    (repo, root_id)
}

/// A file of five lines, and two changes to it that a merge by lines settles: the first line
/// on the stack's side, the last on the ref's.
const NOTES: &[u8] = b"a\nb\nc\nd\ne\n";
const OURS: &[u8] = b"A\nb\nc\nd\ne\n";
const THEIRS: &[u8] = b"a\nb\nc\nd\nE\n";

/// A changeset on `parent` of `files`, at `millis`, with a change id of its own.
fn work(parent: ChangesetId, files: Vec<(&str, FileChange)>, millis: i64) -> Changeset {
    let mut made = changeset(&[parent], changes(files), millis);
    made.message = format!("work at {millis}");
    let mut id = [0; 16];
    id[..8].copy_from_slice(&millis.to_be_bytes());
    made.change_id = Some(ChangeId::from_bytes(id));
    made
}

/// Makes the workspace `name` at `base` through `api`, and creates `stack` on it: the ids
/// of its changesets, and the workspace's version.
async fn stack<A: RepoApi>(
    api: &A,
    name: &str,
    base: ChangesetId,
    stack: Vec<Vec<(&str, FileChange)>>,
    millis: i64,
) -> (Vec<ChangesetId>, u64) {
    let info = api
        .make_workspace(&ws(name), Some(base), None)
        .await
        .unwrap();
    let mut parent = base;
    let mut ids = Vec::new();
    let mut batch = Vec::new();
    for (n, files) in stack.into_iter().enumerate() {
        let (bytes, id) = encoded(&work(parent, files, millis + i64::try_from(n).unwrap()));
        batch.push(bytes);
        ids.push(id);
        parent = id;
    }
    let created = api
        .create_changesets(&ws(name), batch, info.version)
        .await
        .unwrap();
    (ids, created.version)
}

/// The ref `main` as it is.
async fn main_now(engine: &MemEngine) -> Ref {
    engine.reference(&main_ref()).await.unwrap().unwrap()
}

/// Sets the rules of `main` to `rules`, at the version it is at.
async fn set_rules(engine: &MemEngine, rules: RefRules) -> Ref {
    let now = main_now(engine).await;
    engine
        .set_ref_rules(&main_ref(), rules, now.version)
        .await
        .unwrap()
}

/// Moves `main` forward by a changeset of `files` made elsewhere: what landed meanwhile. A
/// ref with rules of lands moves only by a land, so its rules are taken off for the move
/// and set again, as an admin would.
async fn advance(engine: &MemEngine, files: Vec<(&str, FileChange)>, millis: i64) -> ChangesetId {
    let now = main_now(engine).await;
    let rules = now.rules.clone();
    if rules.has_land_rules() {
        set_rules(engine, RefRules::default()).await;
    }
    let now = main_now(engine).await;
    let (bytes, id) = encoded(&work(now.head, files, millis));
    engine.put_changesets(vec![bytes]).await.unwrap();
    engine.move_ref(&main_ref(), id, now.version).await.unwrap();
    if rules.has_land_rules() {
        set_rules(engine, rules).await;
    }
    id
}

fn request(name: &str, expected: u64) -> LandRequest {
    LandRequest {
        workspace: ws(name),
        expected,
        onto: main_ref(),
        squash: false,
        message: None,
        agent: None,
    }
}

fn squashed(name: &str, expected: u64) -> LandRequest {
    LandRequest {
        squash: true,
        ..request(name, expected)
    }
}

/// The refusal of a land, which must be one of a land.
fn land_refusal(result: Result<Landed, Error>) -> LandRefusal {
    match refusal(result) {
        Refusal::Land(why) => common::without_context(*why),
        other => panic!("not a refusal of a land: {other:?}"),
    }
}

/// The tree a land refused as untested names.
fn untested(result: Result<Landed, Error>) -> TreeId {
    match land_refusal(result) {
        LandRefusal::Untested { tree, kind } => {
            assert_eq!(kind.as_str(), "ci");
            tree
        }
        other => panic!("not untested: {other:?}"),
    }
}

/// The changesets a land refused as unapproved names.
fn unapproved(result: Result<Landed, Error>) -> Vec<Unapproved> {
    match land_refusal(result) {
        LandRefusal::Unapproved { changesets, .. } => changesets,
        other => panic!("not unapproved: {other:?}"),
    }
}

/// The conflicts of a refused land.
fn conflicts(result: Result<Landed, Error>) -> Vec<Conflict> {
    match land_refusal(result) {
        LandRefusal::Conflicts(conflicts) => conflicts,
        other => panic!("not conflicts: {other:?}"),
    }
}

/// The patch id of changeset `id`, which is inline.
async fn patch_id(engine: &MemEngine, id: ChangesetId) -> PatchId {
    let changeset = engine.changesets(&[id]).await.unwrap().remove(0).unwrap();
    changeset.patch_id(|_| None).unwrap()
}

/// Approves the change of `id` as `user`, of the kind `approval`.
async fn approve(repo: &Repo, id: ChangesetId, user: &str) {
    repo.engine
        .clone()
        .acting_for(user)
        .attest(id, About::Change, &kind("approval"), None, None, None)
        .await
        .unwrap();
}

/// Attests the tree `tree` as `user`, of the kind `which`, until `expires`.
async fn attest_tree(repo: &Repo, tree: TreeId, user: &str, which: &str, expires: Option<i64>) {
    repo.engine
        .clone()
        .acting_for(user)
        .attest_tree(tree, &kind(which), None, expires, None)
        .await
        .unwrap();
}

/// The rule of a tested tree, attested as `ci` by `ci-bot`.
fn tested() -> RefRules {
    tested_by(&["ci-bot"])
}

/// The rule of a tested tree, attested as `ci` by one of `users`.
fn tested_by(users: &[&str]) -> RefRules {
    RefRules {
        tested: Some(Box::new(Tested {
            kind: kind("ci"),
            by: users.iter().map(|user| (*user).to_owned()).collect(),
        })),
        ..RefRules::default()
    }
}

fn approvals(count: u32, paths: &[&str]) -> RefRules {
    approved_by(count, paths, &[])
}

/// The rule of `count` approvals of the changesets that change `paths`, by writers among
/// `approvers` (any writer, if none).
fn approved_by(count: u32, paths: &[&str], approvers: &[&str]) -> RefRules {
    RefRules {
        approvals: Some(Box::new(Approvals {
            count,
            kind: kind("approval"),
            paths: paths.iter().map(|text| path(text)).collect(),
            approvers: approvers.iter().map(|user| (*user).to_owned()).collect(),
            refuse_self: false,
            by: Vec::new(),
            counting: Counting::PerIdentity,
        })),
        ..RefRules::default()
    }
}

/// Attests the change of `id` as `user`, of the kind `approval`, through an engine for a
/// caller who reads the repository and does not write it.
async fn approve_as_reader(repo: &Repo, id: ChangesetId, user: &str) {
    let made = repo
        .engine
        .clone()
        .acting_for(user)
        .writing(false)
        .attest(id, About::Change, &kind("approval"), None, None, None)
        .await
        .unwrap();
    assert!(!made.writer);
}

/// The entries of the log of `main`, oldest first.
async fn main_log(repo: &Repo) -> Vec<RefLogEntry> {
    repo.meta
        .scan(KeyRange::prefix(&ref_log_prefix(&main_ref())), usize::MAX)
        .await
        .unwrap()
        .value
        .into_iter()
        .map(|(key, entry)| RefLogEntry::decode(&key, &entry.value).unwrap())
        .collect()
}

// ---------------------------------------------------------------------------------------
// The rules, as a ref keeps them.

#[test]
fn rules_of_lands_are_kept_in_the_ref_and_read_with_it() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let all = RefRules {
            moves: Moves::Forward,
            // Users and paths kept in their order, each once.
            tested: Some(Box::new(Tested {
                kind: kind("ci/linux"),
                by: vec![
                    "ci-mac".to_owned(),
                    "ci-bot".to_owned(),
                    "ci-mac".to_owned(),
                ],
            })),
            approvals: Some(Box::new(Approvals {
                count: 2,
                kind: kind("review"),
                paths: vec![path("src"), path("api/v1"), path("src")],
                approvers: vec!["cleo".to_owned(), "bob".to_owned(), "bob".to_owned()],
                refuse_self: false,
                by: Vec::new(),
                counting: Counting::PerIdentity,
            })),
            strict: true,
            squash: true,
        };
        let name = RefName::new("release").unwrap();
        let made = engine.make_ref(&name, root, all.clone()).await.unwrap();
        let kept = RefRules {
            tested: Some(Box::new(Tested {
                kind: kind("ci/linux"),
                by: vec!["ci-bot".to_owned(), "ci-mac".to_owned()],
            })),
            approvals: Some(Box::new(Approvals {
                count: 2,
                kind: kind("review"),
                paths: vec![path("api/v1"), path("src")],
                approvers: vec!["bob".to_owned(), "cleo".to_owned()],
                refuse_self: false,
                by: Vec::new(),
                counting: Counting::PerIdentity,
            })),
            ..all.clone()
        };
        assert_eq!(made.rules, kept);
        assert!(made.rules.has_land_rules() && !made.rules.merges());
        assert_eq!(engine.reference(&name).await.unwrap().unwrap(), made);
        let page = engine.refs(None, 10).await.unwrap();
        assert_eq!(page.refs[1], (name.clone(), made.clone()));
        // Made again with the same rules: the answer, as it is.
        assert_eq!(engine.make_ref(&name, root, all).await.unwrap(), made);
        // A ref without them has none, and merges.
        let main = main_now(engine).await;
        assert_eq!(main.rules, RefRules::default());
        assert!(!main.rules.has_land_rules() && main.rules.merges());
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn rules_change_on_the_condition_of_the_version_and_the_log_says_who_when_and_what() {
    run(async {
        let (repo, root) = repository().await;
        let admin = repo.engine.clone().acting_for("root");
        let before = main_now(&admin).await;
        let rules = RefRules {
            squash: true,
            ..tested()
        };
        repo.clock.set(LAND_MILLIS + 5);
        let set = admin
            .set_ref_rules(&main_ref(), rules.clone(), before.version)
            .await
            .unwrap();
        assert_eq!(set.head, root);
        assert_eq!(set.rules, rules);
        assert!(set.version > before.version);
        assert_eq!(main_now(&admin).await, set);
        let log = main_log(&repo).await;
        assert_eq!(
            log.last(),
            Some(&RefLogEntry::Rules(RefRulesChange {
                head: root,
                millis: LAND_MILLIS + 5,
                previous: before.version,
                by: Some("root".to_owned()),
                before: RefRules::default(),
                after: rules.clone(),
            }))
        );
        // Sent again, the version it named gone: the ref as it is, nothing logged.
        let again = admin
            .set_ref_rules(&main_ref(), rules.clone(), before.version)
            .await
            .unwrap();
        assert_eq!(again, set);
        assert_eq!(main_log(&repo).await.len(), log.len());
        // Other rules at a version gone: the lost race, with the ref as it is.
        assert!(matches!(
            admin
                .set_ref_rules(&main_ref(), RefRules::default(), before.version)
                .await,
            Err(Error::RefMoved { now: Some(now) }) if now == set
        ));
        // No such ref.
        assert!(matches!(
            admin
                .set_ref_rules(&RefName::new("nothing").unwrap(), rules, 1)
                .await,
            Err(Error::RefMoved { now: None })
        ));
        // Taken off again: the ref is as a ref without rules.
        let off = admin
            .set_ref_rules(&main_ref(), RefRules::default(), set.version)
            .await
            .unwrap();
        assert_eq!(off.rules, RefRules::default());
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn rules_that_break_a_bound_are_refused() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let version = main_now(engine).await.version;
        let refused = |rules: RefRules| async move {
            let set = refusal(
                engine
                    .set_ref_rules(&main_ref(), rules.clone(), version)
                    .await,
            );
            let name = RefName::new("other").unwrap();
            let made = refusal(engine.make_ref(&name, root, rules).await);
            assert_eq!(set, made);
            set
        };
        assert_eq!(
            refused(approvals(0, &[])).await,
            Refusal::RefRules(RefRulesRefusal::Approvals {
                count: 0,
                max: MAX_APPROVALS,
            })
        );
        assert_eq!(
            refused(approvals(MAX_APPROVALS + 1, &[])).await,
            Refusal::RefRules(RefRulesRefusal::Approvals {
                count: MAX_APPROVALS + 1,
                max: MAX_APPROVALS,
            })
        );
        let many: Vec<String> = (0..=MAX_APPROVAL_PATHS).map(|n| format!("p{n}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(
            refused(approvals(1, &many)).await,
            Refusal::RefRules(RefRulesRefusal::TooManyPaths {
                count: MAX_APPROVAL_PATHS + 1,
                max: MAX_APPROVAL_PATHS,
            })
        );
        // As many paths as may be, each as long as may be: kept.
        let long: Vec<String> = (0..MAX_APPROVAL_PATHS)
            .map(|n| format!("{n:02}/{}", vec!["x".repeat(250); 16].join("/")))
            .collect();
        let long: Vec<&str> = long.iter().map(String::as_str).collect();
        let name = RefName::new("long").unwrap();
        let made = engine
            .make_ref(&name, root, approvals(1, &long))
            .await
            .unwrap();
        assert_eq!(
            made.rules.approvals.unwrap().paths.len(),
            MAX_APPROVAL_PATHS
        );
        // Nothing changed.
        assert_eq!(main_now(engine).await.rules, RefRules::default());
        assert_eq!(
            engine
                .reference(&RefName::new("other").unwrap())
                .await
                .unwrap(),
            None
        );
        assert_eq!(main_log(&repo).await.len(), 1);
    });
}

#[test]
fn rules_that_name_users_name_one_to_64_good_ones() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let version = main_now(engine).await.version;
        let refused = |rules: RefRules| async move {
            let set = refusal(
                engine
                    .set_ref_rules(&main_ref(), rules.clone(), version)
                    .await,
            );
            let name = RefName::new("other").unwrap();
            let made = refusal(engine.make_ref(&name, root, rules).await);
            assert_eq!(set, made);
            set
        };
        // A tested tree that no one may attest.
        assert_eq!(
            refused(tested_by(&[])).await,
            Refusal::RefRules(RefRulesRefusal::NoTesters)
        );
        let many: Vec<String> = (0..=MAX_RULE_USERS).map(|n| format!("u{n}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let too_many = Refusal::RefRules(RefRulesRefusal::TooManyUsers {
            count: MAX_RULE_USERS + 1,
            max: MAX_RULE_USERS,
        });
        assert_eq!(refused(tested_by(&many)).await, too_many);
        assert_eq!(refused(approved_by(1, &[], &many)).await, too_many);
        let bad = Refusal::RefRules(RefRulesRefusal::BadUser {
            user: "a,b".to_owned(),
        });
        assert_eq!(refused(tested_by(&["ci-bot", "a,b"])).await, bad);
        assert_eq!(refused(approved_by(1, &[], &["a,b"])).await, bad);
        // As many as may be, named twice: kept, each once.
        let name = RefName::new("many").unwrap();
        let twice: Vec<&str> = many[..MAX_RULE_USERS]
            .iter()
            .chain(&many[..MAX_RULE_USERS])
            .copied()
            .collect();
        let made = engine
            .make_ref(&name, root, tested_by(&twice))
            .await
            .unwrap();
        assert_eq!(made.rules.tested.unwrap().by.len(), MAX_RULE_USERS);
        // Nothing else changed.
        assert_eq!(main_now(engine).await.rules, RefRules::default());
        assert_eq!(main_log(&repo).await.len(), 1);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_ref_with_rules_of_lands_moves_only_by_a_land() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let (bytes, next) = encoded(&work(
            root,
            vec![("a", write(&content(9)))],
            EPOCH_MILLIS + 1,
        ));
        engine.put_changesets(vec![bytes]).await.unwrap();
        for rules in [
            tested(),
            approvals(1, &[]),
            RefRules {
                strict: true,
                ..RefRules::default()
            },
            RefRules {
                squash: true,
                ..RefRules::default()
            },
        ] {
            let now = set_rules(engine, rules).await;
            assert_eq!(
                refusal(engine.move_ref(&main_ref(), next, now.version).await),
                Refusal::RefRules(RefRulesRefusal::LandsOnly { name: main_ref() })
            );
            assert_eq!(main_now(engine).await.head, root);
        }
        // How it moves is no rule of lands.
        let now = set_rules(
            engine,
            RefRules {
                moves: Moves::Anywhere,
                ..RefRules::default()
            },
        )
        .await;
        let moved = engine
            .move_ref(&main_ref(), next, now.version)
            .await
            .unwrap();
        assert_eq!(moved.head, next);
    });
}

// ---------------------------------------------------------------------------------------
// Each rule.

#[test]
fn a_ref_that_takes_squashed_lands_refuses_others() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        set_rules(
            engine,
            RefRules {
                squash: true,
                ..RefRules::default()
            },
        )
        .await;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![
                vec![("a", write(&content(10)))],
                vec![("b", write(&content(11)))],
            ],
            EPOCH_MILLIS + 10,
        )
        .await;
        let before = main_now(engine).await;
        assert_eq!(
            land_refusal(engine.land(request("w", version)).await),
            LandRefusal::SquashRequired
        );
        assert_eq!(main_now(engine).await, before);
        let landed = engine.land(squashed("w", version)).await.unwrap();
        assert!(landed.squashed);
        assert_eq!(landed.landed.len(), ids.len());
        assert_eq!(main_now(engine).await.head, landed.tip().unwrap());
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn strict_refuses_a_file_both_changed_even_where_the_merger_would_settle_it() {
    run(async {
        let (repo, root) = repository().await;
        let engine = repo.engine.clone().with_merger(Arc::new(NoSyntax));
        // Without the rule, the merger settles the file.
        let (_, version) = stack(
            &engine,
            "merged",
            root,
            vec![vec![("notes.txt", write(OURS))]],
            EPOCH_MILLIS + 10,
        )
        .await;
        advance(
            &engine,
            vec![("notes.txt", write(THEIRS))],
            EPOCH_MILLIS + 20,
        )
        .await;
        let landed = engine.land(request("merged", version)).await.unwrap();
        assert_eq!(landed.merged.len(), 1);

        // With it, the same both-sided change is refused, as is a deletion against a change.
        let head = set_rules(
            &engine,
            RefRules {
                strict: true,
                ..RefRules::default()
            },
        )
        .await
        .head;
        let (_, version) = stack(
            &engine,
            "strict",
            head,
            vec![vec![("notes.txt", write(OURS)), ("a", write(&content(30)))]],
            EPOCH_MILLIS + 30,
        )
        .await;
        let landed_there = advance(
            &engine,
            vec![("notes.txt", write(NOTES))],
            EPOCH_MILLIS + 40,
        )
        .await;
        let found = conflicts(engine.land(request("strict", version)).await);
        assert_eq!(
            found,
            vec![Conflict {
                path: path("notes.txt"),
                kind: ConflictKind::BothChanged,
                landed: vec![landed_there],
                tried: Vec::new(),
                context: None,
            }]
        );
        // A stack that changes other files than what landed lands, rebased.
        let (_, version) = stack(
            &engine,
            "apart",
            head,
            vec![vec![("dir/y", write(&content(31)))]],
            EPOCH_MILLIS + 50,
        )
        .await;
        let landed = engine.land(request("apart", version)).await.unwrap();
        assert_eq!(landed.merged, Vec::new());
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn approvals_count_once_per_user_other_than_the_author_if_refused_and_only_while_they_hold() {
    run(async {
        let (repo, root) = repository().await;
        let refused = approvals_of(2, true, Vec::new(), Counting::PerIdentity);
        set_rules(&repo.engine, refused).await;
        // The workspace is carol's, the stack written by Ada, and dave lands it.
        let carol = repo.engine.clone().acting_for("carol");
        let (ids, version) = stack(
            &carol,
            "w",
            root,
            vec![vec![("a", write(&content(10)))]],
            EPOCH_MILLIS + 10,
        )
        .await;
        let dave = repo.engine.clone().acting_for("dave");
        let patch = patch_id(&repo.engine, ids[0]).await;
        let lacking = |approvals| (ids[0], patch, approvals, 2);
        let unapproved = |result| {
            let found = unapproved(result);
            assert_eq!(found.len(), 1);
            (
                found[0].id,
                found[0].patch,
                found[0].approvals,
                found[0].needed,
            )
        };
        assert_eq!(
            unapproved(dave.land(request("w", version)).await),
            lacking(0)
        );
        // The author, by name or email, the owner of the workspace, who lands it: none
        // counts.
        for user in ["Ada", "ada@example.com", "carol", "dave"] {
            approve(&repo, ids[0], user).await;
        }
        assert_eq!(
            unapproved(dave.land(request("w", version)).await),
            lacking(0)
        );
        // Bob's counts, once, however often he approves.
        approve(&repo, ids[0], "bob").await;
        approve(&repo, ids[0], "bob").await;
        assert_eq!(
            unapproved(dave.land(request("w", version)).await),
            lacking(1)
        );
        // Expired, revoked, or of another kind: none counts.
        repo.engine
            .clone()
            .acting_for("erin")
            .attest(
                ids[0],
                About::Change,
                &kind("approval"),
                None,
                Some(LAND_MILLIS),
                None,
            )
            .await
            .unwrap();
        approve(&repo, ids[0], "frank").await;
        repo.engine
            .clone()
            .acting_for("frank")
            .revoke(ids[0], About::Change, &kind("approval"), "frank", None)
            .await
            .unwrap();
        repo.engine
            .clone()
            .acting_for("gina")
            .attest(ids[0], About::Change, &kind("review"), None, None, None)
            .await
            .unwrap();
        assert_eq!(
            unapproved(dave.land(request("w", version)).await),
            lacking(1)
        );
        // A second user: it lands.
        approve(&repo, ids[0], "hana").await;
        let landed = dave.land(request("w", version)).await.unwrap();
        assert_eq!(landed.landed, vec![(ids[0], ids[0])]);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn approvals_count_only_by_users_who_write_the_repository() {
    run(async {
        let (repo, root) = repository().await;
        set_rules(&repo.engine, approvals(1, &[])).await;
        let dave = repo.engine.clone().acting_for("dave");
        let (ids, version) = stack(
            &dave,
            "w",
            root,
            vec![vec![("a", write(&content(10)))]],
            EPOCH_MILLIS + 10,
        )
        .await;
        let patch = patch_id(&repo.engine, ids[0]).await;
        // A reader's approval is kept, and does not count.
        approve_as_reader(&repo, ids[0], "rita").await;
        assert_eq!(
            unapproved(dave.land(request("w", version)).await),
            vec![Unapproved {
                id: ids[0],
                patch,
                approvals: 0,
                needed: 1,
                uncounted: vec![urd_engine::Uncounted {
                    by: "rita".to_owned(),
                    agent: None,
                    why: NotCounted::NotWriter,
                }],
            }]
        );
        // The same user's, once they write: it counts.
        approve(&repo, ids[0], "rita").await;
        let landed = dave.land(request("w", version)).await.unwrap();
        assert_eq!(landed.landed, vec![(ids[0], ids[0])]);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_list_of_approvers_narrows_whose_approvals_count() {
    run(async {
        let (repo, root) = repository().await;
        set_rules(&repo.engine, approved_by(1, &[], &["bob", "cleo"])).await;
        let dave = repo.engine.clone().acting_for("dave");
        let (ids, version) = stack(
            &dave,
            "w",
            root,
            vec![vec![("a", write(&content(10)))]],
            EPOCH_MILLIS + 10,
        )
        .await;
        // A writer it does not name; a reader it names: neither counts.
        approve(&repo, ids[0], "hana").await;
        approve_as_reader(&repo, ids[0], "cleo").await;
        assert_eq!(
            unapproved(dave.land(request("w", version)).await)[0].approvals,
            0
        );
        // A writer it names: it lands.
        approve(&repo, ids[0], "bob").await;
        dave.land(request("w", version)).await.unwrap();
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn path_prefixes_choose_the_changesets_that_need_approvals() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        set_rules(engine, approvals(1, &["dir"])).await;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![
                vec![("a", write(&content(10)))],
                // `dirt` is not below `dir`.
                vec![("dirt/z", write(&content(11)))],
                vec![("dir/y", write(&content(12)))],
                vec![("dir/x", FileChange::Delete), ("b", write(&content(13)))],
            ],
            EPOCH_MILLIS + 10,
        )
        .await;
        let lacking: Vec<ChangesetId> = unapproved(engine.land(request("w", version)).await)
            .iter()
            .map(|one| one.id)
            .collect();
        assert_eq!(lacking, vec![ids[2], ids[3]]);
        approve(&repo, ids[2], "bob").await;
        approve(&repo, ids[3], "bob").await;
        engine.land(request("w", version)).await.unwrap();
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_clean_rebase_keeps_approvals_and_a_merge_inside_a_file_is_refused() {
    run(async {
        let (repo, root) = repository().await;
        let engine = repo.engine.clone().with_merger(Arc::new(NoSyntax));
        set_rules(&engine, approvals(1, &[])).await;
        let (ids, version) = stack(
            &engine,
            "clean",
            root,
            vec![
                vec![("a", write(&content(10)))],
                vec![("dir/y", write(&content(11)))],
            ],
            EPOCH_MILLIS + 10,
        )
        .await;
        let (merging, merging_version) = stack(
            &engine,
            "merging",
            root,
            vec![vec![("notes.txt", write(OURS))]],
            EPOCH_MILLIS + 20,
        )
        .await;
        for id in ids.iter().chain(&merging) {
            approve(&repo, *id, "bob").await;
        }
        let landed_there = advance(
            &engine,
            vec![("b", write(&content(12))), ("notes.txt", write(THEIRS))],
            EPOCH_MILLIS + 30,
        )
        .await;
        // Rebased onto what landed, each changeset keeps its patch id, and its approval.
        let landed = engine.land(request("clean", version)).await.unwrap();
        assert_eq!(landed.landed.len(), 2);
        for (original, made) in &landed.landed {
            assert_ne!(original, made);
            assert_eq!(
                patch_id(&engine, *original).await,
                patch_id(&engine, *made).await
            );
        }
        // A file both changed would be merged, landing lines nobody approved: refused.
        let found = conflicts(engine.land(request("merging", merging_version)).await);
        assert_eq!(
            found,
            vec![Conflict {
                path: path("notes.txt"),
                kind: ConflictKind::BothChanged,
                landed: vec![landed_there],
                tried: Vec::new(),
                context: None,
            }]
        );
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn with_a_squash_each_changeset_of_the_stack_still_needs_its_approvals() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        set_rules(engine, approvals(1, &[])).await;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![
                vec![("a", write(&content(10)))],
                vec![("b", write(&content(11)))],
            ],
            EPOCH_MILLIS + 10,
        )
        .await;
        approve(&repo, ids[0], "bob").await;
        let lacking: Vec<ChangesetId> = unapproved(engine.land(squashed("w", version)).await)
            .iter()
            .map(|one| one.id)
            .collect();
        assert_eq!(lacking, vec![ids[1]]);
        approve(&repo, ids[1], "bob").await;
        let landed = engine.land(squashed("w", version)).await.unwrap();
        assert!(landed.squashed);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_tested_ref_lands_once_the_tree_it_moves_to_is_attested() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        set_rules(engine, tested()).await;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![
                vec![("a", write(&content(10)))],
                vec![("dir/y", write(&content(11)))],
            ],
            EPOCH_MILLIS + 10,
        )
        .await;
        advance(engine, vec![("b", write(&content(12)))], EPOCH_MILLIS + 20).await;
        let before = main_now(engine).await;
        let tree = untested(engine.land(request("w", version)).await);
        assert_eq!(main_now(engine).await, before);
        // The tree is stored: CI reads it by its id.
        let listing = engine.list_tree(tree, None, 100).await.unwrap();
        let names: Vec<&str> = listing
            .entries
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(names, ["a", "b", "dir", "notes.txt"]);
        // Attested of another kind: no.
        attest_tree(&repo, tree, "ci-bot", "build", None).await;
        assert_eq!(untested(engine.land(request("w", version)).await), tree);
        // Attested as CI: the same land lands, the ref at that tree.
        attest_tree(&repo, tree, "ci-bot", "ci", None).await;
        let landed = engine.land(request("w", version)).await.unwrap();
        assert_eq!(landed.landed.len(), ids.len());
        assert_eq!(engine.root_tree(landed.after.head).await.unwrap(), tree);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_tree_is_tested_only_by_the_users_the_rule_names() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        set_rules(engine, tested_by(&["ci-bot", "ci-mac"])).await;
        let dave = engine.clone().acting_for("dave");
        let (_, version) = stack(
            &dave,
            "w",
            root,
            vec![vec![("a", write(&content(10)))]],
            EPOCH_MILLIS + 10,
        )
        .await;
        let tree = untested(dave.land(request("w", version)).await);
        // A reader's, a writer's it does not name, the lander's own: none counts.
        let made = engine
            .clone()
            .acting_for("rita")
            .writing(false)
            .attest_tree(tree, &kind("ci"), None, None, None)
            .await
            .unwrap();
        assert!(!made.writer);
        attest_tree(&repo, tree, "erin", "ci", None).await;
        attest_tree(&repo, tree, "dave", "ci", None).await;
        assert_eq!(untested(dave.land(request("w", version)).await), tree);
        // One of the users it names: it lands.
        attest_tree(&repo, tree, "ci-mac", "ci", None).await;
        let landed = dave.land(request("w", version)).await.unwrap();
        assert_eq!(engine.root_tree(landed.after.head).await.unwrap(), tree);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn the_ref_moving_meanwhile_makes_a_new_tree_which_is_refused_again() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        set_rules(engine, tested()).await;
        let (_, version) = stack(
            engine,
            "w",
            root,
            vec![vec![("a", write(&content(10)))]],
            EPOCH_MILLIS + 10,
        )
        .await;
        advance(engine, vec![("b", write(&content(12)))], EPOCH_MILLIS + 20).await;
        let tree = untested(engine.land(request("w", version)).await);
        attest_tree(&repo, tree, "ci-bot", "ci", None).await;
        advance(
            engine,
            vec![("dir/z", write(&content(13)))],
            EPOCH_MILLIS + 30,
        )
        .await;
        let again = untested(engine.land(request("w", version)).await);
        assert_ne!(again, tree);
        attest_tree(&repo, again, "ci-bot", "ci", None).await;
        engine.land(request("w", version)).await.unwrap();
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_revoked_or_expired_attestation_of_the_tree_does_not_count() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        set_rules(engine, tested_by(&["ci-bot", "ci-new", "ci-old"])).await;
        let (_, version) = stack(
            engine,
            "w",
            root,
            vec![vec![("a", write(&content(10)))]],
            EPOCH_MILLIS + 10,
        )
        .await;
        advance(engine, vec![("b", write(&content(12)))], EPOCH_MILLIS + 20).await;
        let tree = untested(engine.land(request("w", version)).await);
        // Expired: it held until a minute before the land.
        attest_tree(&repo, tree, "ci-old", "ci", Some(LAND_MILLIS - 60_000)).await;
        assert_eq!(untested(engine.land(request("w", version)).await), tree);
        // Revoked.
        attest_tree(&repo, tree, "ci-bot", "ci", None).await;
        repo.engine
            .clone()
            .acting_for("ci-bot")
            .revoke_tree(tree, &kind("ci"), "ci-bot", None)
            .await
            .unwrap();
        assert_eq!(untested(engine.land(request("w", version)).await), tree);
        // Holding until after the land: it lands.
        attest_tree(&repo, tree, "ci-new", "ci", Some(LAND_MILLIS + 60_000)).await;
        engine.land(request("w", version)).await.unwrap();
    });
}

#[test]
fn a_fast_forward_onto_a_tested_ref_needs_the_tree_of_the_stack_head_attested() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        set_rules(engine, tested()).await;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![
                vec![("a", write(&content(10)))],
                vec![("b", write(&content(11)))],
            ],
            EPOCH_MILLIS + 10,
        )
        .await;
        let tree = untested(engine.land(request("w", version)).await);
        assert_eq!(tree, engine.root_tree(ids[1]).await.unwrap());
        // Attested through the changeset, of its tree.
        repo.engine
            .clone()
            .acting_for("ci-bot")
            .attest(ids[1], About::Tree, &kind("ci"), None, None, None)
            .await
            .unwrap();
        let landed = engine.land(request("w", version)).await.unwrap();
        assert_eq!(landed.landed, vec![(ids[0], ids[0]), (ids[1], ids[1])]);
    });
}

#[test]
fn the_tree_a_land_makes_is_the_same_whatever_the_time_merged_or_not() {
    run(async {
        let (repo, root) = repository().await;
        let engine = repo.engine.clone().with_merger(Arc::new(NoSyntax));
        set_rules(&engine, tested()).await;
        let (_, rebased) = stack(
            &engine,
            "rebased",
            root,
            vec![
                vec![("a", write(&content(10)))],
                vec![("dir/y", write(&content(11)))],
            ],
            EPOCH_MILLIS + 10,
        )
        .await;
        let (_, merged) = stack(
            &engine,
            "merged",
            root,
            vec![vec![("notes.txt", write(OURS))]],
            EPOCH_MILLIS + 20,
        )
        .await;
        advance(
            &engine,
            vec![("b", write(&content(12))), ("notes.txt", write(THEIRS))],
            EPOCH_MILLIS + 30,
        )
        .await;
        let first = untested(engine.land(request("rebased", rebased)).await);
        let first_merged = untested(engine.land(request("merged", merged)).await);
        // An hour later, with another committer time: the same trees.
        repo.clock.set(LAND_MILLIS + 3_600_000);
        assert_eq!(
            untested(engine.land(request("rebased", rebased)).await),
            first
        );
        assert_eq!(
            untested(engine.land(request("merged", merged)).await),
            first_merged
        );
        // Attested, the merged land lands, at that tree, its file merged.
        attest_tree(&repo, first_merged, "ci-bot", "ci", None).await;
        let landed = engine.land(request("merged", merged)).await.unwrap();
        assert_eq!(landed.merged.len(), 1);
        assert_eq!(
            engine.root_tree(landed.after.head).await.unwrap(),
            first_merged
        );
        let Some(urd_types::tree::Entry::File { content, .. }) = engine
            .entry(landed.after.head, &path("notes.txt"))
            .await
            .unwrap()
        else {
            panic!("no notes");
        };
        assert_eq!(content, ContentId::of(b"A\nb\nc\nd\nE\n"));
    });
}

// ---------------------------------------------------------------------------------------
// The rules together, and against a change of them.

#[test]
fn every_rule_together_lets_through_a_land_that_meets_them_all() {
    run(async {
        let (repo, root) = repository().await;
        let engine = repo.engine.clone().with_merger(Arc::new(NoSyntax));
        set_rules(
            &engine,
            RefRules {
                tested: tested().tested,
                strict: true,
                squash: true,
                ..approvals(1, &[])
            },
        )
        .await;
        let (ids, version) = stack(
            &engine,
            "w",
            root,
            vec![
                vec![("a", write(&content(10)))],
                vec![("notes.txt", write(OURS))],
            ],
            EPOCH_MILLIS + 10,
        )
        .await;
        advance(
            &engine,
            vec![("notes.txt", write(THEIRS))],
            EPOCH_MILLIS + 20,
        )
        .await;
        // Not squashed; then a file both changed; once synced, unapproved; then untested.
        assert_eq!(
            land_refusal(engine.land(request("w", version)).await),
            LandRefusal::SquashRequired
        );
        assert_eq!(
            conflicts(engine.land(squashed("w", version)).await)[0].path,
            path("notes.txt")
        );
        let head = main_now(&engine).await.head;
        let (synced, version) = stack(
            &engine,
            "synced",
            head,
            vec![
                vec![("a", write(&content(10)))],
                vec![("dir/y", write(&content(11)))],
            ],
            EPOCH_MILLIS + 30,
        )
        .await;
        assert_eq!(
            unapproved(engine.land(squashed("synced", version)).await).len(),
            2
        );
        approve(&repo, synced[0], "bob").await;
        approve(&repo, synced[1], "bob").await;
        let tree = untested(engine.land(squashed("synced", version)).await);
        attest_tree(&repo, tree, "ci-bot", "ci", None).await;
        let landed = engine.land(squashed("synced", version)).await.unwrap();
        assert!(landed.squashed);
        assert_eq!(engine.root_tree(landed.after.head).await.unwrap(), tree);
        assert_ne!(ids, synced);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_change_of_the_rules_while_a_land_is_about_to_move_the_ref_sends_it_round_again() {
    run(async {
        let (repo, root) = repository().await;
        let (_, version) = stack(
            &repo.engine,
            "w",
            root,
            vec![vec![("a", write(&content(10)))]],
            EPOCH_MILLIS + 10,
        )
        .await;
        // The land's transaction waits, once it is reached, its checks passed under no rule.
        let (paused, reached, go) = Paused::on(repo.meta.clone(), LANDED_PREFIX);
        let lander = Engine::open(Clock::new(), repo.objects.clone(), paused)
            .await
            .unwrap()
            .with_committer(server());
        let (answer, ()) = tokio::join!(lander.land(request("w", version)), async {
            reached.await.unwrap();
            set_rules(
                &repo.engine,
                RefRules {
                    squash: true,
                    ..RefRules::default()
                },
            )
            .await;
            go.send(()).unwrap();
        });
        // Its transaction lost to the change; the next round read the new rules.
        assert_eq!(land_refusal(answer), LandRefusal::SquashRequired);
        assert_eq!(main_now(&repo.engine).await.head, root);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_land_while_a_change_of_the_rules_is_about_to_be_written_wins_and_the_change_loses() {
    run(async {
        let (repo, root) = repository().await;
        let (ids, version) = stack(
            &repo.engine,
            "w",
            root,
            vec![vec![("a", write(&content(10)))]],
            EPOCH_MILLIS + 10,
        )
        .await;
        let before = main_now(&repo.engine).await;
        // The change of the rules waits, once its transaction is reached.
        let (paused, reached, go) = Paused::on(repo.meta.clone(), REF_PREFIX);
        let admin = Engine::open(Clock::new(), repo.objects.clone(), paused)
            .await
            .unwrap();
        let main = main_ref();
        let (set, ()) = tokio::join!(
            admin.set_ref_rules(&main, tested(), before.version),
            async {
                reached.await.unwrap();
                let landed = repo.engine.land(request("w", version)).await.unwrap();
                assert_eq!(landed.landed, vec![(ids[0], ids[0])]);
                go.send(()).unwrap();
            }
        );
        // The land, judged by the rules the ref had, moved it; the change named a version
        // gone.
        let now = main_now(&repo.engine).await;
        assert_eq!(now.head, ids[0]);
        assert_eq!(now.rules, RefRules::default());
        assert!(matches!(set, Err(Error::RefMoved { now: Some(found) }) if found == now));
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

// ---------------------------------------------------------------------------------------
// Agents beside their person, and the approvals of a changeset's own people.

/// An agent of `model`, with the id `id` if given.
fn agent(model: &str, id: Option<&str>) -> Agent {
    Agent {
        model: Model::new(model).unwrap(),
        id: id.map(|id| AgentId::new(id).unwrap()),
        program: None,
    }
}

/// Approves the change of `id` as `user`, with `agent` if given.
async fn approve_with(repo: &Repo, id: ChangesetId, user: &str, agent: Option<&Agent>) {
    repo.engine
        .clone()
        .acting_for(user)
        .attest(id, About::Change, &kind("approval"), None, None, agent)
        .await
        .unwrap();
}

/// What a rule of who approves says for `user` (everyone, if none).
fn by(user: Option<&str>, approver: Approver, models: &[&str]) -> ApproveBy {
    ApproveBy {
        user: user.map(str::to_owned),
        approver,
        models: models
            .iter()
            .map(|text| ModelPattern::new(text).unwrap())
            .collect(),
    }
}

/// The rule of `count` approvals of every changeset, with the rest as given.
fn approvals_of(count: u32, refuse_self: bool, by: Vec<ApproveBy>, counting: Counting) -> RefRules {
    RefRules {
        approvals: Some(Box::new(Approvals {
            refuse_self,
            by,
            counting,
            ..Approvals::new(count, kind("approval"))
        })),
        ..RefRules::default()
    }
}

/// A stack of one changeset on `root`, written by Ada, in the workspace `name` of carol:
/// its id and the workspace's version.
async fn carols(repo: &Repo, root: ChangesetId, name: &str, millis: i64) -> (ChangesetId, u64) {
    let carol = repo.engine.clone().acting_for("carol");
    let (ids, version) = stack(
        &carol,
        name,
        root,
        vec![vec![(
            "a",
            write(&content(u64::try_from(millis - EPOCH_MILLIS).unwrap())),
        )]],
        millis,
    )
    .await;
    (ids[0], version)
}

/// An agent as its model and its id, if it has one.
type AgentText = (String, Option<String>);

/// What did not count, as (who, which agent's model and id, why).
fn whys(found: &Unapproved) -> Vec<(String, Option<AgentText>, NotCounted)> {
    found
        .uncounted
        .iter()
        .map(|one| {
            let agent = one.agent.as_ref().map(|agent| {
                (
                    agent.model.to_string(),
                    agent.id.as_ref().map(ToString::to_string),
                )
            });
            (one.by.clone(), agent, one.why)
        })
        .collect()
}

#[test]
fn approvals_by_the_changesets_own_people_count_by_default_and_not_once_refused() {
    run(async {
        let (repo, root) = repository().await;
        set_rules(&repo.engine, approvals(1, &[])).await;
        let carol = repo.engine.clone().acting_for("carol");
        // The owner, who lands it, approves her own stack: it counts, and it lands.
        let (one, version) = carols(&repo, root, "own", EPOCH_MILLIS + 10).await;
        approve(&repo, one, "carol").await;
        carol.land(request("own", version)).await.unwrap();

        // Refused by the rule: the author by name or email, the owner and the lander, and
        // their agents, count for none.
        let refused = approvals_of(1, true, Vec::new(), Counting::PerIdentity);
        set_rules(&repo.engine, refused).await;
        let main = main_now(&repo.engine).await.head;
        let (two, version) = carols(&repo, main, "refused", EPOCH_MILLIS + 20).await;
        let helper = agent("acme,large,2.1", None);
        for user in ["Ada", "ada@example.com", "carol"] {
            approve_with(&repo, two, user, None).await;
            approve_with(&repo, two, user, Some(&helper)).await;
        }
        let found = unapproved(carol.land(request("refused", version)).await);
        assert_eq!(found[0].approvals, 0);
        let model = || Some(("acme,large,2.1".to_owned(), None));
        assert_eq!(
            whys(&found[0]),
            vec![
                ("Ada".to_owned(), None, NotCounted::Own),
                ("Ada".to_owned(), model(), NotCounted::Own),
                ("ada@example.com".to_owned(), None, NotCounted::Own),
                ("ada@example.com".to_owned(), model(), NotCounted::Own),
                ("carol".to_owned(), None, NotCounted::Own),
                ("carol".to_owned(), model(), NotCounted::Own),
            ]
        );
        approve(&repo, two, "bob").await;
        carol.land(request("refused", version)).await.unwrap();
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_rule_says_per_user_or_for_everyone_whether_the_person_or_an_agent_approves() {
    run(async {
        let (repo, root) = repository().await;
        // Agents for everyone; bob as a person alone; cleo either.
        let rules = approvals_of(
            1,
            false,
            vec![
                by(None, Approver::Agent, &[]),
                by(Some("bob"), Approver::Person, &[]),
                by(Some("cleo"), Approver::Either, &[]),
            ],
            Counting::PerIdentity,
        );
        set_rules(&repo.engine, rules).await;
        let carol = repo.engine.clone().acting_for("carol");
        let helper = agent("acme,large,2.1", Some("x"));
        let (one, version) = carols(&repo, root, "w", EPOCH_MILLIS + 10).await;
        approve_with(&repo, one, "erin", None).await;
        approve_with(&repo, one, "bob", Some(&helper)).await;
        let found = unapproved(carol.land(request("w", version)).await);
        let with = || Some(("acme,large,2.1".to_owned(), Some("x".to_owned())));
        assert_eq!(
            whys(&found[0]),
            vec![
                ("bob".to_owned(), with(), NotCounted::AgentRefused),
                ("erin".to_owned(), None, NotCounted::PersonRefused),
            ]
        );
        // Erin's agent counts.
        approve_with(&repo, one, "erin", Some(&helper)).await;
        let landed = carol.land(request("w", version)).await.unwrap();
        assert_eq!(landed.landed.len(), 1);

        // Bob as a person counts; cleo as either.
        let main = main_now(&repo.engine).await.head;
        let (two, version) = carols(&repo, main, "w2", EPOCH_MILLIS + 20).await;
        approve_with(&repo, two, "bob", None).await;
        carol.land(request("w2", version)).await.unwrap();
        let main = main_now(&repo.engine).await.head;
        let (three, version) = carols(&repo, main, "w3", EPOCH_MILLIS + 30).await;
        approve_with(&repo, three, "cleo", None).await;
        carol.land(request("w3", version)).await.unwrap();
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_list_of_models_takes_those_of_their_family_from_their_version() {
    run(async {
        let (repo, root) = repository().await;
        // Agents of acme,large from 5.6 or acme,small from 2, for everyone; persons too.
        let models = ["acme,large,5.6+", "acme,small,2+"];
        let rules = approvals_of(
            1,
            false,
            vec![by(None, Approver::Either, &models)],
            Counting::PerIdentity,
        );
        set_rules(&repo.engine, rules).await;
        let carol = repo.engine.clone().acting_for("carol");
        let (one, version) = carols(&repo, root, "w", EPOCH_MILLIS + 10).await;
        for (user, model) in [
            ("erin", "acme,large,5.5"),
            ("frank", "other,large,9"),
            ("gina", "acme,small,1.9"),
            ("hana", "acme,medium,9"),
        ] {
            approve_with(&repo, one, user, Some(&agent(model, None))).await;
        }
        let found = unapproved(carol.land(request("w", version)).await);
        assert_eq!(found[0].approvals, 0);
        assert!(
            found[0]
                .uncounted
                .iter()
                .all(|one| one.why == NotCounted::ModelRefused),
            "{found:?}"
        );
        assert_eq!(found[0].uncounted.len(), 4);
        // 5.10 is later than 5.6.
        approve_with(&repo, one, "ivan", Some(&agent("acme,large,5.10", None))).await;
        carol.land(request("w", version)).await.unwrap();
        // A person, with `either`, counts whatever the models.
        let main = main_now(&repo.engine).await.head;
        let (two, version) = carols(&repo, main, "w2", EPOCH_MILLIS + 20).await;
        approve_with(&repo, two, "erin", None).await;
        carol.land(request("w2", version)).await.unwrap();
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn approvals_count_per_identity_by_default_and_per_person_if_the_rule_says_so() {
    run(async {
        let (repo, root) = repository().await;
        set_rules(&repo.engine, approvals(10, &[])).await;
        let carol = repo.engine.clone().acting_for("carol");
        let (one, version) = carols(&repo, root, "w", EPOCH_MILLIS + 10).await;
        let counted = || async { unapproved(carol.land(request("w", version)).await)[0].approvals };
        let model = "acme,large,2.1";
        // The person, and their agent: two.
        approve_with(&repo, one, "erin", None).await;
        approve_with(&repo, one, "erin", Some(&agent(model, None))).await;
        assert_eq!(counted().await, 2);
        // The same model with no id again: nothing tells the two apart, still two.
        approve_with(&repo, one, "erin", Some(&agent(model, None))).await;
        assert_eq!(counted().await, 2);
        // With an id, then another: one more each.
        approve_with(&repo, one, "erin", Some(&agent(model, Some("a")))).await;
        assert_eq!(counted().await, 3);
        approve_with(&repo, one, "erin", Some(&agent(model, Some("b")))).await;
        assert_eq!(counted().await, 4);
        // Another family: one more.
        approve_with(&repo, one, "erin", Some(&agent("acme,small,1", None))).await;
        assert_eq!(counted().await, 5);

        // One per person: erin once, whoever gave it; the others said why.
        let per_person = approvals_of(10, false, Vec::new(), Counting::PerPerson);
        set_rules(&repo.engine, per_person).await;
        let found = unapproved(carol.land(request("w", version)).await);
        assert_eq!(found[0].approvals, 1);
        assert_eq!(found[0].uncounted.len(), 4);
        assert!(
            found[0]
                .uncounted
                .iter()
                .all(|one| one.why == NotCounted::SamePerson && one.by == "erin")
        );
        approve_with(&repo, one, "frank", Some(&agent(model, None))).await;
        assert_eq!(counted().await, 2);
    });
}

#[test]
fn an_unapproved_refusal_says_which_approvals_did_not_count_and_why() {
    run(async {
        let (repo, root) = repository().await;
        let rules = RefRules {
            approvals: Some(Box::new(Approvals {
                approvers: ["bob", "erin", "frank", "rita"].map(str::to_owned).to_vec(),
                ..Approvals::new(2, kind("approval"))
            })),
            ..RefRules::default()
        };
        set_rules(&repo.engine, rules).await;
        let carol = repo.engine.clone().acting_for("carol");
        let (one, version) = carols(&repo, root, "w", EPOCH_MILLIS + 10).await;
        // Bob's counts. Erin's expired, frank's revoked, rita's a reader's, zoe not an
        // approver.
        approve(&repo, one, "bob").await;
        repo.engine
            .clone()
            .acting_for("erin")
            .attest(
                one,
                About::Change,
                &kind("approval"),
                None,
                Some(LAND_MILLIS),
                None,
            )
            .await
            .unwrap();
        approve(&repo, one, "frank").await;
        repo.engine
            .clone()
            .acting_for("frank")
            .revoke(one, About::Change, &kind("approval"), "frank", None)
            .await
            .unwrap();
        approve_as_reader(&repo, one, "rita").await;
        approve(&repo, one, "zoe").await;
        let found = unapproved(carol.land(request("w", version)).await);
        assert_eq!(found[0].approvals, 1);
        assert_eq!(found[0].needed, 2);
        assert_eq!(
            whys(&found[0]),
            vec![
                ("erin".to_owned(), None, NotCounted::Expired),
                ("frank".to_owned(), None, NotCounted::Revoked),
                ("rita".to_owned(), None, NotCounted::NotWriter),
                ("zoe".to_owned(), None, NotCounted::NotApprover),
            ]
        );
        // The refusal's text says it too.
        let text = LandRefusal::Unapproved {
            kind: kind("approval"),
            changesets: found,
        }
        .to_string();
        assert!(text.contains("zoe"), "{text}");
        assert!(text.contains("expired"), "{text}");
    });
}

#[test]
fn rules_of_who_approves_are_kept_in_their_order_and_read_back() {
    run(async {
        let (repo, root) = repository().await;
        let given = approvals_of(
            2,
            true,
            vec![
                by(
                    Some("zoe"),
                    Approver::Agent,
                    &["acme,small,2+", "acme,large,5.6+"],
                ),
                by(None, Approver::Person, &[]),
                by(Some("bob"), Approver::Either, &["acme,large,1"]),
            ],
            Counting::PerPerson,
        );
        let made = repo
            .engine
            .make_ref(&RefName::new("release").unwrap(), root, given)
            .await
            .unwrap();
        let kept = made.rules.approvals.as_ref().unwrap();
        assert!(kept.refuse_self);
        assert_eq!(kept.counting, Counting::PerPerson);
        assert_eq!(
            kept.by,
            vec![
                by(None, Approver::Person, &[]),
                by(Some("bob"), Approver::Either, &["acme,large,1"]),
                by(
                    Some("zoe"),
                    Approver::Agent,
                    &["acme,large,5.6+", "acme,small,2+"]
                ),
            ]
        );
        assert_eq!(
            repo.engine
                .reference(&RefName::new("release").unwrap())
                .await
                .unwrap()
                .unwrap(),
            made
        );
        // The same, in its bytes.
        let bytes = encode_ref(made.head, &made.rules);
        assert_eq!(decode_ref(b"ref/release", &bytes).unwrap().1, made.rules);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_rule_of_approvals_written_before_agents_reads_with_the_defaults() {
    // `{0: forward, 2: {0: 1, 1: "approval"}}`, as a ref with one approval was written.
    let head = ChangesetId::from_hash(urd_types::Hash::from_bytes([1; 32]));
    let old = RefRules {
        approvals: Some(Box::new(Approvals {
            count: 1,
            kind: kind("approval"),
            paths: Vec::new(),
            approvers: Vec::new(),
            refuse_self: false,
            by: Vec::new(),
            counting: Counting::PerIdentity,
        })),
        ..RefRules::default()
    };
    let bytes = encode_ref(head, &old);
    let mut written = vec![0xa2, 0x00, 0x58, 0x20];
    written.extend_from_slice(&[1; 32]);
    written.extend_from_slice(&[0x01, 0xa2, 0x00, 0x00, 0x02, 0xa2, 0x00, 0x01, 0x01]);
    written.extend_from_slice(&[0x68]);
    written.extend_from_slice(b"approval");
    assert_eq!(bytes, written);
    let (_, read) = decode_ref(b"ref/main", &written).unwrap();
    assert_eq!(read, old);
    assert_eq!(Approvals::new(1, kind("approval")), *old.approvals.unwrap());
}

#[test]
fn rules_of_who_approves_that_break_a_bound_are_refused() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let refused = |rules: RefRules| async move {
            let name = RefName::new("other").unwrap();
            refusal(engine.make_ref(&name, root, rules).await)
        };
        let rules = |by: Vec<ApproveBy>| approvals_of(1, false, by, Counting::PerIdentity);
        let many: Vec<String> = (0..=MAX_RULE_USERS).map(|n| format!("u{n}")).collect();
        assert_eq!(
            refused(rules(
                many.iter()
                    .map(|user| by(Some(user), Approver::Agent, &[]))
                    .collect()
            ))
            .await,
            Refusal::RefRules(RefRulesRefusal::TooManyUsers {
                count: MAX_RULE_USERS + 1,
                max: MAX_RULE_USERS,
            })
        );
        let models: Vec<String> = (0..=MAX_RULE_MODELS)
            .map(|n| format!("acme,large,{n}+"))
            .collect();
        let models: Vec<&str> = models.iter().map(String::as_str).collect();
        assert_eq!(
            refused(rules(vec![by(None, Approver::Agent, &models)])).await,
            Refusal::RefRules(RefRulesRefusal::TooManyModels {
                count: MAX_RULE_MODELS + 1,
                max: MAX_RULE_MODELS,
            })
        );
        assert_eq!(
            refused(rules(vec![by(
                Some("bob"),
                Approver::Person,
                &["acme,large,1+"]
            )]))
            .await,
            Refusal::RefRules(RefRulesRefusal::ModelsForPerson {
                user: Some("bob".to_owned())
            })
        );
        assert_eq!(
            refused(rules(vec![
                by(Some("bob"), Approver::Person, &[]),
                by(Some("bob"), Approver::Agent, &[]),
            ]))
            .await,
            Refusal::RefRules(RefRulesRefusal::TwiceInApproveBy {
                user: Some("bob".to_owned())
            })
        );
        assert_eq!(
            refused(rules(vec![by(Some("a,b"), Approver::Agent, &[])])).await,
            Refusal::RefRules(RefRulesRefusal::BadUser {
                user: "a,b".to_owned()
            })
        );
        // As many as may be, each with as many models: kept.
        let users: Vec<ApproveBy> = many[..MAX_RULE_USERS]
            .iter()
            .map(|user| by(Some(user), Approver::Agent, &models[..MAX_RULE_MODELS]))
            .collect();
        let name = RefName::new("many").unwrap();
        let made = engine.make_ref(&name, root, rules(users)).await.unwrap();
        assert_eq!(made.rules.approvals.unwrap().by.len(), MAX_RULE_USERS);
    });
}
