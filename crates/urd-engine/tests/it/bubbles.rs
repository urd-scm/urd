//! Bubbles: a workspace made now keeps what it writes in a bubble of its own, a land
//! promotes what lands into the permanent store, and a workspace dropped, deleted or past
//! the expiry someone set, goes through the trash, from which an undeletion brings it back
//! until a sweep removes it. A workspace made before bubbles writes the permanent store,
//! as it always did. Every check of what a ref names reads the store with no workspace's
//! context.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::expect_used,
    reason = "tests, which panic on a failure"
)]

use crate::common;

use std::collections::BTreeSet;

use common::files::walk;
use common::{EPOCH_MILLIS, MemEngine, Repo, path, refusal, ws};
use urd_derive::{RootTree, derived};
use urd_engine::state::{WorkspaceRecord, decode_workspace, encode_workspace, workspace_key};
use urd_engine::{
    CommitFiles, Contents, Edit, Error, LandRequest, RefName, RefRules, Refusal, Region, RepoApi,
    WorkspaceName,
};
use urd_meta::{MetaBackend, Txn, Write};
use urd_store::{BubbleId, MemObjects, Namespace, ObjectBackend, RegionId};
use urd_types::changeset::FileKind;
use urd_types::id::{ChangesetId, ContentId};

/// A day, in milliseconds.
const DAY: i64 = 24 * 60 * 60 * 1000;

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// The edits that write each of `files`, a path and its text.
fn puts(files: &[(&str, &str)]) -> std::collections::BTreeMap<urd_types::path::RepoPath, Edit> {
    files
        .iter()
        .map(|(at, text)| {
            (
                path(at),
                Edit::Put {
                    contents: Contents::Bytes(text.as_bytes().to_vec()),
                    kind: FileKind::Regular,
                },
            )
        })
        .collect()
}

/// Commits `files` in the workspace `name` at version `expected`, through `engine`.
async fn commit(
    engine: &MemEngine,
    name: &WorkspaceName,
    expected: u64,
    files: &[(&str, &str)],
) -> Result<urd_engine::Committed, Error> {
    engine
        .commit_files(CommitFiles {
            workspace: name.clone(),
            expected,
            base: None,
            edits: puts(files),
            message: "work".to_owned(),
            author: None,
            land: None,
            agent: None,
        })
        .await
}

/// Lands the workspace `name` at version `expected` onto main, through `engine`.
async fn land(
    engine: &MemEngine,
    name: &WorkspaceName,
    expected: u64,
) -> Result<urd_engine::Landed, Error> {
    engine
        .land(LandRequest {
            workspace: name.clone(),
            expected,
            onto: main_ref(),
            squash: false,
            message: None,
            agent: None,
        })
        .await
}

/// A repository whose ref main holds a first changeset of a few files, made in the
/// permanent store; and a workspace `w` made on it.
async fn repository() -> (Repo, u64) {
    let repo = Repo::new().await;
    let first = commit(
        &repo.engine,
        &ws("start"),
        0,
        &[("readme", "hello\n"), ("src/lib.rs", "fn a() {}\n")],
    )
    .await
    .unwrap();
    repo.engine
        .make_ref(&main_ref(), first.head, RefRules::default())
        .await
        .unwrap();
    let made = repo
        .engine
        .make_workspace(&ws("w"), Some(first.head), Some(&main_ref()))
        .await
        .unwrap();
    (repo, made.version)
}

/// The bubble of the workspace `name`.
async fn bubble_of(repo: &Repo, name: &str) -> BubbleId {
    let info = repo
        .engine
        .workspace_info(&ws(name))
        .await
        .unwrap()
        .unwrap();
    info.bubble.expect("a workspace made now has a bubble")
}

/// Every object reachable from the ref main, read with no workspace's context, straight
/// from the store: each changeset of its history, its tree, and each content of its tree,
/// in the namespace `regions` put its path in. Panics naming the first missing.
async fn check_ref_is_permanent(repo: &Repo, regions: &[(&str, RegionId)]) {
    let head = repo
        .engine
        .reference(&main_ref())
        .await
        .unwrap()
        .unwrap()
        .head;
    let mut seen = BTreeSet::new();
    let mut next = vec![head];
    while let Some(id) = next.pop() {
        if !seen.insert(id) {
            continue;
        }
        assert!(
            repo.objects.has(id.hash()).await.unwrap(),
            "the permanent store lacks changeset {id}"
        );
        let RootTree(tree) = derived::<RootTree, MemObjects>(&repo.objects, id)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("the permanent store lacks the tree record of {id}"));
        let files = walk(&repo.objects, tree)
            .await
            .unwrap_or_else(|problem| panic!("the tree of {id} is not whole: {problem:?}"));
        for (at, file) in files {
            let ns = regions
                .iter()
                .find(|(folder, _)| at.as_str().starts_with(&format!("{folder}/")))
                .map_or(Namespace::Public, |(_, region)| {
                    Namespace::Region(region.clone())
                });
            assert!(
                repo.objects.has_in(&ns, file.content.hash()).await.unwrap(),
                "the permanent store lacks the contents of {at} in {ns}"
            );
        }
        let changeset = repo.engine.changesets(&[id]).await.unwrap().pop().unwrap();
        next.extend(changeset.unwrap().parents);
    }
}

#[test]
fn a_workspace_made_now_has_a_bubble_and_its_info_counts_its_bytes() {
    common::run(async {
        let (repo, version) = repository().await;
        let bubble = bubble_of(&repo, "w").await;
        let other = repo
            .engine
            .make_workspace(&ws("other"), None, None)
            .await
            .unwrap();
        assert_ne!(other.bubble, Some(bubble), "each workspace has its own");
        let inside = repo.engine.in_workspace(&ws("w"));
        commit(
            &inside,
            &ws("w"),
            version,
            &[("new", "a file of the workspace\n")],
        )
        .await
        .unwrap();
        // A page of the workspaces counts the bytes of each bubble.
        let page = repo.engine.workspaces(None, None, 10).await.unwrap();
        let sizes: Vec<(String, Option<u64>)> = page
            .workspaces
            .iter()
            .map(|(name, info)| (name.to_string(), info.bytes))
            .collect();
        let of = |name: &str| sizes.iter().find(|(n, _)| n == name).unwrap().1;
        assert!(of("w").unwrap() > 0, "{sizes:?}");
        assert_eq!(of("other"), Some(0), "{sizes:?}");
        let info = repo.engine.workspace_info(&ws("w")).await.unwrap().unwrap();
        assert_eq!(info.expires, None, "no expiry unless someone sets one");
    });
}

#[test]
fn what_a_workspace_writes_stays_in_its_bubble_until_it_lands() {
    common::run(async {
        let (repo, version) = repository().await;
        let bubble = bubble_of(&repo, "w").await;
        let inside = repo.engine.in_workspace(&ws("w"));
        let made = commit(&inside, &ws("w"), version, &[("new", "unlanded\n")])
            .await
            .unwrap();
        let content = ContentId::of(b"unlanded\n");
        // Without the workspace's context, nothing of it is seen.
        assert_eq!(repo.engine.changesets(&[made.head]).await.unwrap(), [None]);
        assert!(!repo.objects.has(made.head.hash()).await.unwrap());
        assert!(!repo.objects.has(content.hash()).await.unwrap());
        // In it, all of it.
        assert!(inside.changesets(&[made.head]).await.unwrap()[0].is_some());
        let in_bubble = Namespace::Public.in_bubble(bubble);
        assert!(
            repo.objects
                .has_in(&in_bubble, made.head.hash())
                .await
                .unwrap()
        );
        assert!(
            repo.objects
                .has_in(&in_bubble, content.hash())
                .await
                .unwrap()
        );
        // A ref never names it.
        let refused = repo
            .engine
            .move_ref(&main_ref(), made.head, 1)
            .await
            .unwrap_err();
        assert!(
            matches!(refused, Error::Refused(Refusal::UnknownChangeset(id)) if id == made.head),
            "{refused:?}"
        );
    });
}

#[test]
fn a_land_promotes_all_it_lands_and_it_stays_after_the_bubble_is_swept() {
    common::run(async {
        let (repo, version) = repository().await;
        let inside = repo.engine.in_workspace(&ws("w"));
        let files: Vec<(String, String)> = (0..10)
            .map(|n| (format!("dir{}/file{n}", n % 3), format!("contents {n}\n")))
            .collect();
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(at, text)| (at.as_str(), text.as_str()))
            .collect();
        let first = commit(&inside, &ws("w"), version, &files[..5])
            .await
            .unwrap();
        let second = commit(&inside, &ws("w"), first.version, &files[5..])
            .await
            .unwrap();
        let landed = land(&inside, &ws("w"), second.version).await.unwrap();
        assert_eq!(
            landed.after.head, second.head,
            "a stack on the head lands as it is"
        );
        check_ref_is_permanent(&repo, &[]).await;
        // Dropped, and swept once its days in the trash are over: the ref loses nothing.
        let now = repo.engine.workspace_info(&ws("w")).await.unwrap().unwrap();
        repo.engine
            .delete_workspace(&ws("w"), now.version)
            .await
            .unwrap();
        repo.clock.set(EPOCH_MILLIS + 8 * DAY);
        assert_eq!(repo.engine.sweep_trash().await.unwrap(), 1);
        check_ref_is_permanent(&repo, &[]).await;
    });
}

#[test]
fn a_ref_moved_in_a_workspace_to_its_work_promotes_all_the_ref_then_names() {
    common::run(async {
        let (repo, version) = repository().await;
        let inside = repo.engine.in_workspace(&ws("w"));
        let first = commit(&inside, &ws("w"), version, &[("a/one", "one\n")])
            .await
            .unwrap();
        let second = commit(&inside, &ws("w"), first.version, &[("b/two", "two\n")])
            .await
            .unwrap();
        // Moved by a caller in the workspace, the ref takes its two changesets, which the
        // permanent store holds from then on, as a tag of the first does.
        let main = repo.engine.reference(&main_ref()).await.unwrap().unwrap();
        inside
            .move_ref(&main_ref(), second.head, main.version)
            .await
            .unwrap();
        check_ref_is_permanent(&repo, &[]).await;
        let tag = urd_engine::Tag {
            changeset: first.head,
            annotation: None,
        };
        inside
            .make_tag(&RefName::new("v1").unwrap(), tag)
            .await
            .unwrap();
        let now = repo.engine.workspace_info(&ws("w")).await.unwrap().unwrap();
        repo.engine
            .delete_workspace(&ws("w"), now.version)
            .await
            .unwrap();
        repo.clock.set(EPOCH_MILLIS + 8 * DAY);
        assert_eq!(repo.engine.sweep_trash().await.unwrap(), 1);
        check_ref_is_permanent(&repo, &[]).await;
        assert!(repo.objects.has(first.head.hash()).await.unwrap());
    });
}

#[test]
fn a_rebased_land_promotes_the_contents_of_its_stack() {
    common::run(async {
        let (repo, version) = repository().await;
        // Another lands first: the stack of w is rebased onto it.
        let start = repo.engine.reference(&main_ref()).await.unwrap().unwrap();
        let other = repo
            .engine
            .make_workspace(&ws("other"), Some(start.head), Some(&main_ref()))
            .await
            .unwrap();
        let other_in = repo.engine.in_workspace(&ws("other"));
        let first = commit(
            &other_in,
            &ws("other"),
            other.version,
            &[("src/other.rs", "b\n")],
        )
        .await
        .unwrap();
        land(&other_in, &ws("other"), first.version).await.unwrap();
        let inside = repo.engine.in_workspace(&ws("w"));
        let mine = commit(
            &inside,
            &ws("w"),
            version,
            &[("src/mine.rs", "c\n"), ("notes/new/deep/file", "d\n")],
        )
        .await
        .unwrap();
        let landed = land(&inside, &ws("w"), mine.version).await.unwrap();
        assert_ne!(landed.after.head, mine.head, "rebased");
        check_ref_is_permanent(&repo, &[]).await;
        for name in ["w", "other"] {
            let now = repo
                .engine
                .workspace_info(&ws(name))
                .await
                .unwrap()
                .unwrap();
            repo.engine
                .delete_workspace(&ws(name), now.version)
                .await
                .unwrap();
        }
        repo.clock.set(EPOCH_MILLIS + 8 * DAY);
        assert_eq!(repo.engine.sweep_trash().await.unwrap(), 2);
        check_ref_is_permanent(&repo, &[]).await;
    });
}

#[test]
fn a_squashed_land_reads_its_stack_in_the_bubble_and_promotes_the_squash() {
    common::run(async {
        let (repo, version) = repository().await;
        let inside = repo.engine.in_workspace(&ws("w"));
        let first = commit(&inside, &ws("w"), version, &[("src/a.rs", "a\n")])
            .await
            .unwrap();
        let second = commit(&inside, &ws("w"), first.version, &[("src/b.rs", "b\n")])
            .await
            .unwrap();
        let landed = inside
            .land(LandRequest {
                workspace: ws("w"),
                expected: second.version,
                onto: main_ref(),
                squash: true,
                message: None,
                agent: None,
            })
            .await
            .unwrap();
        assert_ne!(landed.after.head, second.head, "squashed into one");
        check_ref_is_permanent(&repo, &[]).await;
    });
}

/// Makes the workspace `name` on the head of main, and commits `files` in it: the engine in
/// it, and the workspace's version after.
async fn work(repo: &Repo, name: &str, files: &[(&str, &str)]) -> (MemEngine, u64) {
    let start = repo.engine.reference(&main_ref()).await.unwrap().unwrap();
    let made = repo
        .engine
        .make_workspace(&ws(name), Some(start.head), Some(&main_ref()))
        .await
        .unwrap();
    let inside = repo.engine.in_workspace(&ws(name));
    let committed = commit(&inside, &ws(name), made.version, files)
        .await
        .unwrap();
    (inside, committed.version)
}

/// A file of twelve lines, `first` the first and `last` the last.
fn twelve(first: &str, last: &str) -> String {
    format!("{first}\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\n{last}\n")
}

#[test]
fn a_merge_whose_result_a_bubble_holds_already_lands_it_in_the_permanent_store() {
    common::run(async {
        let (repo, _) = repository().await;
        let (base_in, base) = work(&repo, "base", &[("notes", &twelve("a", "l"))]).await;
        land(&base_in, &ws("base"), base).await.unwrap();
        let start = repo.engine.reference(&main_ref()).await.unwrap().unwrap();
        let mine = repo
            .engine
            .make_workspace(&ws("mine"), Some(start.head), Some(&main_ref()))
            .await
            .unwrap();
        let (theirs_in, theirs) =
            work(&repo, "theirs", &[("notes", &twelve("a of theirs", "l"))]).await;
        land(&theirs_in, &ws("theirs"), theirs).await.unwrap();
        // Mine changes the last line, and its bubble holds the bytes the merge makes,
        // which no changeset of it names.
        let mine_in = repo.engine.in_workspace(&ws("mine"));
        let merged = twelve("a of theirs", "l of mine");
        mine_in
            .put_contents(vec![merged.clone().into_bytes()])
            .await
            .unwrap();
        let committed = commit(
            &mine_in,
            &ws("mine"),
            mine.version,
            &[("notes", &twelve("a", "l of mine"))],
        )
        .await
        .unwrap();
        // Landed by an engine that merges what both sides changed.
        let merging = repo
            .engine
            .clone()
            .with_merger(std::sync::Arc::new(urd_engine::NoSyntax))
            .in_workspace(&ws("mine"));
        let landed = land(&merging, &ws("mine"), committed.version)
            .await
            .unwrap();
        assert_eq!(landed.merged.len(), 1, "{landed:?}");
        check_ref_is_permanent(&repo, &[]).await;
        assert!(
            repo.objects
                .has(ContentId::of(merged.as_bytes()).hash())
                .await
                .unwrap()
        );
    });
}

/// Makes, in the workspace `name` at `version`, the changeset on `parent` that writes
/// [`SAME`]: the same changeset, with the same id, in every workspace that makes it on
/// the same parent. Returns it and the workspace's version after.
async fn create_same(
    repo: &Repo,
    name: &str,
    version: u64,
    parent: ChangesetId,
) -> (ChangesetId, u64) {
    let inside = repo.engine.in_workspace(&ws(name));
    inside.put_contents(vec![SAME.to_vec()]).await.unwrap();
    let made = common::changeset(
        &[parent],
        common::changes([("src/same.rs", common::write(SAME))]),
        1_000,
    );
    let (bytes, id) = common::encoded(&made);
    let created = inside
        .create_changesets(&ws(name), vec![bytes], version)
        .await
        .unwrap();
    assert_eq!(created.head, id);
    (id, created.version)
}

/// Makes the workspace `name` on the head of main, as `w` was, and in it the changeset of
/// [`create_same`] on that head.
async fn commit_same(repo: &Repo, name: &str) -> (ChangesetId, u64) {
    let start = repo.engine.reference(&main_ref()).await.unwrap().unwrap();
    let made = repo
        .engine
        .make_workspace(&ws(name), Some(start.head), Some(&main_ref()))
        .await
        .unwrap();
    create_same(repo, name, made.version, start.head).await
}

/// What the changeset of [`create_same`] writes at `src/same.rs`.
const SAME: &[u8] = b"the same\n";

#[test]
fn a_changeset_landed_then_made_again_in_a_workspace_stays_known_to_all() {
    common::run(async {
        let (repo, _) = repository().await;
        let (landed, version) = commit_same(&repo, "first").await;
        let inside = repo.engine.in_workspace(&ws("first"));
        land(&inside, &ws("first"), version).await.unwrap();
        // The same changeset, made again in a workspace on the old head: it was landed,
        // and stays so for every caller.
        let start = repo.engine.reference(&main_ref()).await.unwrap().unwrap();
        assert_eq!(start.head, landed);
        let parent = repo.engine.changesets(&[landed]).await.unwrap()[0]
            .clone()
            .unwrap()
            .parents[0];
        let again = repo
            .engine
            .make_workspace(&ws("again"), Some(parent), Some(&main_ref()))
            .await
            .unwrap();
        let (made, _) = create_same(&repo, "again", again.version, parent).await;
        assert_eq!(made, landed, "the same changeset");
        assert!(repo.engine.changesets(&[landed]).await.unwrap()[0].is_some());
        check_ref_is_permanent(&repo, &[]).await;
        // A workspace made on it, with no workspace's context: it is known.
        repo.engine
            .make_workspace(&ws("after"), Some(landed), Some(&main_ref()))
            .await
            .unwrap();
        // Its maker dropped and swept: still known.
        let now = repo
            .engine
            .workspace_info(&ws("again"))
            .await
            .unwrap()
            .unwrap();
        repo.engine
            .delete_workspace(&ws("again"), now.version)
            .await
            .unwrap();
        repo.clock.set(EPOCH_MILLIS + 8 * DAY);
        repo.engine.sweep_trash().await.unwrap();
        assert!(repo.engine.changesets(&[landed]).await.unwrap()[0].is_some());
        check_ref_is_permanent(&repo, &[]).await;
    });
}

#[test]
fn the_same_changeset_made_in_two_workspaces_lands_from_either() {
    for lands in ["one", "two"] {
        common::run(async {
            let (repo, _) = repository().await;
            let (one, one_version) = commit_same(&repo, "one").await;
            let (two, two_version) = commit_same(&repo, "two").await;
            assert_eq!(one, two, "the same changeset");
            // Each sees it in its workspace.
            for name in ["one", "two"] {
                let inside = repo.engine.in_workspace(&ws(name));
                assert!(
                    inside.changesets(&[one]).await.unwrap()[0].is_some(),
                    "{name} sees it"
                );
            }
            let version = if lands == "one" {
                one_version
            } else {
                two_version
            };
            // Squashed: the land reads the stack's changesets as the round sees them, in
            // the bubbles of the workspaces landing.
            let inside = repo.engine.in_workspace(&ws(lands));
            inside
                .land(LandRequest {
                    workspace: ws(lands),
                    expected: version,
                    onto: main_ref(),
                    squash: true,
                    message: None,
                    agent: None,
                })
                .await
                .unwrap_or_else(|error| panic!("{lands} lands: {error:?}"));
            check_ref_is_permanent(&repo, &[]).await;
        });
    }
}

#[test]
fn a_changeset_a_sync_makes_again_after_a_land_made_it_stays_known_to_all() {
    common::run(async {
        let (repo, _) = repository().await;
        let (made, mine) = commit_same(&repo, "mine").await;
        let (_, twin) = commit_same(&repo, "twin").await;
        // Another lands first, and the ref side stays where it put main.
        let start = repo.engine.reference(&main_ref()).await.unwrap().unwrap();
        let other = repo
            .engine
            .make_workspace(&ws("other"), Some(start.head), Some(&main_ref()))
            .await
            .unwrap();
        let other_in = repo.engine.in_workspace(&ws("other"));
        let first = commit(&other_in, &ws("other"), other.version, &[("x", "x\n")])
            .await
            .unwrap();
        let theirs = land(&other_in, &ws("other"), first.version).await.unwrap();
        let side = RefName::new("side").unwrap();
        repo.engine
            .make_ref(&side, theirs.after.head, RefRules::default())
            .await
            .unwrap();
        // The stack of mine lands, rebased onto theirs.
        let inside = repo.engine.in_workspace(&ws("mine"));
        let landed = land(&inside, &ws("mine"), mine).await.unwrap();
        let rebased = landed.after.head;
        assert_ne!(rebased, made);
        // Its twin syncs onto side, by the same committer at the same time: the sync
        // makes the changeset the land made, which stays landed for every caller.
        let twin_in = repo.engine.in_workspace(&ws("twin"));
        let synced = twin_in
            .sync(urd_engine::SyncRequest {
                workspace: ws("twin"),
                expected: twin,
                onto: urd_engine::SyncOnto::Ref(side),
                committer: Some(repo.engine.committer().clone()),
            })
            .await
            .unwrap();
        assert_eq!(synced.rebased, [(made, rebased)], "the same changeset");
        assert!(repo.engine.changesets(&[rebased]).await.unwrap()[0].is_some());
        check_ref_is_permanent(&repo, &[]).await;
    });
}

#[test]
fn a_workspace_never_expires_unless_someone_says_so() {
    common::run(async {
        let (repo, version) = repository().await;
        let inside = repo.engine.in_workspace(&ws("w"));
        let made = commit(&inside, &ws("w"), version, &[("kept", "for a year\n")])
            .await
            .unwrap();
        repo.clock.set(EPOCH_MILLIS + 365 * DAY);
        assert_eq!(
            repo.engine.drop_expired().await.unwrap(),
            Vec::<WorkspaceName>::new()
        );
        assert_eq!(repo.engine.sweep_trash().await.unwrap(), 0);
        let info = repo.engine.workspace_info(&ws("w")).await.unwrap().unwrap();
        assert_eq!(info.head, Some(made.head));
        assert!(inside.changesets(&[made.head]).await.unwrap()[0].is_some());
    });
}

#[test]
fn a_set_expiry_drops_the_workspace_once_it_passes() {
    common::run(async {
        let (repo, version) = repository().await;
        let inside = repo.engine.in_workspace(&ws("w"));
        let made = commit(&inside, &ws("w"), version, &[("soon", "gone\n")])
            .await
            .unwrap();
        let set = repo
            .engine
            .set_workspace_expiry(&ws("w"), Some(EPOCH_MILLIS + 30 * DAY), made.version)
            .await
            .unwrap();
        assert_eq!(set.expires, Some(EPOCH_MILLIS + 30 * DAY));
        repo.clock.set(EPOCH_MILLIS + 29 * DAY);
        assert_eq!(
            repo.engine.drop_expired().await.unwrap(),
            Vec::<WorkspaceName>::new()
        );
        repo.clock.set(EPOCH_MILLIS + 31 * DAY);
        assert_eq!(repo.engine.drop_expired().await.unwrap(), [ws("w")]);
        assert_eq!(repo.engine.workspace_info(&ws("w")).await.unwrap(), None);
        // Dropped: every call on it is refused as such.
        let refused = commit(&inside, &ws("w"), set.version, &[("more", "x\n")]).await;
        assert!(
            matches!(
                refusal(refused),
                Refusal::WorkspaceDropped { removed: false, .. }
            ),
            "a commit in a workspace dropped"
        );
        let refused = land(&repo.engine, &ws("w"), set.version).await;
        assert!(matches!(refusal(refused), Refusal::WorkspaceDropped { .. }));
        // Its expiry taken away by an undeletion, which brings it back as it was.
        let back = repo.engine.undelete_workspace(&ws("w")).await.unwrap();
        assert_eq!(back.head, Some(made.head));
        assert_eq!(back.expires, None, "an expiry that passed goes");
        assert!(inside.changesets(&[made.head]).await.unwrap()[0].is_some());
        repo.clock.set(EPOCH_MILLIS + 400 * DAY);
        assert_eq!(
            repo.engine.drop_expired().await.unwrap(),
            Vec::<WorkspaceName>::new()
        );
    });
}

#[test]
fn many_workspaces_past_their_expiry_drop_together_and_one_moved_meanwhile_stays() {
    // More than one transaction holds, so that they go in several.
    const MANY: usize = 150;
    common::run(async {
        let (repo, _) = repository().await;
        let mut versions = Vec::new();
        for n in 0..MANY {
            let name = ws(&format!("e{n:03}"));
            let made = repo.engine.make_workspace(&name, None, None).await.unwrap();
            let set = repo
                .engine
                .set_workspace_expiry(&name, Some(EPOCH_MILLIS + DAY), made.version)
                .await
                .unwrap();
            versions.push(set.version);
        }
        let kept = repo
            .engine
            .set_workspace_expiry(&ws("e000"), None, versions[0])
            .await
            .unwrap();
        repo.clock.set(EPOCH_MILLIS + 2 * DAY);
        let dropped = repo.engine.drop_expired().await.unwrap();
        let expected: Vec<WorkspaceName> = (1..MANY).map(|n| ws(&format!("e{n:03}"))).collect();
        assert_eq!(dropped, expected);
        assert_eq!(
            repo.engine.workspace_info(&ws("e000")).await.unwrap(),
            Some(kept),
            "a workspace whose expiry was taken away stays"
        );
        assert_eq!(
            repo.objects.bubbles_in_trash().await.unwrap().len(),
            MANY - 1,
            "the bubble of each workspace dropped is in the trash"
        );
        assert_eq!(
            repo.engine.drop_expired().await.unwrap(),
            Vec::<WorkspaceName>::new()
        );
        let back = repo.engine.undelete_workspace(&ws("e149")).await.unwrap();
        assert_eq!(back.expires, None);
    });
}

#[test]
fn a_deleted_workspace_comes_back_whole_within_its_days_in_the_trash() {
    common::run(async {
        let (repo, version) = repository().await;
        let inside = repo.engine.in_workspace(&ws("w"));
        let made = commit(&inside, &ws("w"), version, &[("work", "of a day\n")])
            .await
            .unwrap();
        let bubble = bubble_of(&repo, "w").await;
        repo.engine
            .delete_workspace(&ws("w"), made.version)
            .await
            .unwrap();
        assert_eq!(repo.engine.workspace_info(&ws("w")).await.unwrap(), None);
        assert_eq!(repo.objects.bubbles_in_trash().await.unwrap(), [bubble]);
        repo.clock.set(EPOCH_MILLIS + 6 * DAY);
        assert_eq!(
            repo.engine.sweep_trash().await.unwrap(),
            0,
            "not before its days"
        );
        let back = repo.engine.undelete_workspace(&ws("w")).await.unwrap();
        assert_eq!(back.head, Some(made.head));
        assert_eq!(back.bubble, Some(bubble));
        assert_eq!(
            repo.objects.bubbles_in_trash().await.unwrap(),
            Vec::<BubbleId>::new()
        );
        assert!(inside.changesets(&[made.head]).await.unwrap()[0].is_some());
        // And it goes on: committed in, landed.
        let more = commit(&inside, &ws("w"), back.version, &[("more", "work\n")])
            .await
            .unwrap();
        land(&inside, &ws("w"), more.version).await.unwrap();
        check_ref_is_permanent(&repo, &[]).await;
        // Nothing is swept that a workspace there is holds.
        repo.clock.set(EPOCH_MILLIS + 30 * DAY);
        assert_eq!(repo.engine.sweep_trash().await.unwrap(), 0);
        assert!(inside.changesets(&[more.head]).await.unwrap()[0].is_some());
    });
}

#[test]
fn the_sweep_removes_a_bubble_after_its_days_and_an_undeletion_is_refused_after() {
    common::run(async {
        let (repo, version) = repository().await;
        let inside = repo.engine.in_workspace(&ws("w"));
        let made = commit(&inside, &ws("w"), version, &[("work", "forgotten\n")])
            .await
            .unwrap();
        let bubble = bubble_of(&repo, "w").await;
        repo.engine
            .delete_workspace(&ws("w"), made.version)
            .await
            .unwrap();
        repo.clock.set(EPOCH_MILLIS + 7 * DAY + 1);
        let refused = repo.engine.undelete_workspace(&ws("w")).await;
        assert!(
            matches!(
                refusal(refused),
                Refusal::WorkspaceDropped { removed: true, .. }
            ),
            "past its days, even before a sweep"
        );
        assert_eq!(repo.engine.sweep_trash().await.unwrap(), 1);
        assert_eq!(
            repo.objects.bubbles_in_trash().await.unwrap(),
            Vec::<BubbleId>::new()
        );
        let in_bubble = Namespace::Public.in_bubble(bubble);
        assert!(
            !repo
                .objects
                .has_in(&in_bubble, made.head.hash())
                .await
                .unwrap()
        );
        let refused = repo.engine.undelete_workspace(&ws("w")).await;
        assert!(matches!(
            refusal(refused),
            Refusal::WorkspaceDropped { removed: true, .. }
        ));
        assert_eq!(repo.engine.sweep_trash().await.unwrap(), 0, "once");
    });
}

#[test]
fn an_undeletion_is_refused_where_a_workspace_has_the_name_again() {
    common::run(async {
        let (repo, version) = repository().await;
        repo.engine
            .delete_workspace(&ws("w"), version)
            .await
            .unwrap();
        let bubble_before = repo.objects.bubbles_in_trash().await.unwrap();
        repo.engine
            .make_workspace(&ws("w"), None, None)
            .await
            .unwrap();
        let refused = repo.engine.undelete_workspace(&ws("w")).await;
        assert!(matches!(refusal(refused), Refusal::WorkspaceExists { .. }));
        // The dropped one's bubble stays in the trash, for the sweep.
        assert_eq!(
            repo.objects.bubbles_in_trash().await.unwrap(),
            bubble_before
        );
    });
}

#[test]
fn a_region_keeps_its_rights_inside_a_bubble_and_its_contents_land_in_it() {
    common::run(async {
        let (repo, version) = repository().await;
        let region = RegionId::new("secret").unwrap();
        let mut made = Region::new(region.clone(), path("secret"));
        made.readers.insert("alice".to_owned());
        made.writers.insert("alice".to_owned());
        repo.engine.set_region(&made).await.unwrap();
        let bubble = bubble_of(&repo, "w").await;
        let inside = repo.engine.in_workspace(&ws("w"));
        let done = commit(&inside, &ws("w"), version, &[("secret/key", "hidden\n")])
            .await
            .unwrap();
        let content = ContentId::of(b"hidden\n");
        let in_region = Namespace::Region(region.clone());
        assert!(
            repo.objects
                .has_in(&in_region.in_bubble(bubble), content.hash())
                .await
                .unwrap(),
            "in the bubble's part of the region"
        );
        assert!(
            !repo
                .objects
                .has_in(&Namespace::Public.in_bubble(bubble), content.hash())
                .await
                .unwrap(),
            "not in its public part"
        );
        // A user who does not read the region does not read it in the bubble either.
        let bob = repo
            .engine
            .clone()
            .checked_for("bob")
            .in_workspace(&ws("w"));
        let refused = bob.read_content_in(&in_region, content).await;
        assert!(matches!(refusal(refused), Refusal::NotReader { .. }));
        let alice = repo
            .engine
            .clone()
            .checked_for("alice")
            .in_workspace(&ws("w"));
        assert!(
            alice
                .read_content_in(&in_region, content)
                .await
                .unwrap()
                .is_some()
        );
        land(&inside, &ws("w"), done.version).await.unwrap();
        assert!(
            repo.objects
                .has_in(&in_region, content.hash())
                .await
                .unwrap()
        );
        assert!(
            !repo.objects.has(content.hash()).await.unwrap(),
            "never public"
        );
        check_ref_is_permanent(&repo, &[("secret", region)]).await;
    });
}

#[test]
fn a_region_removed_by_a_caller_in_a_workspace_moves_its_contents_in_the_permanent_store() {
    common::run(async {
        let repo = Repo::new().await;
        let region = RegionId::new("code").unwrap();
        let declared = Region::new(region.clone(), path("lib"));
        repo.engine.set_region(&declared).await.unwrap();
        let first = commit(&repo.engine, &ws("start"), 0, &[("lib/x", "only there\n")])
            .await
            .unwrap();
        repo.engine
            .make_ref(&main_ref(), first.head, RefRules::default())
            .await
            .unwrap();
        let main = Some(&main_ref());
        repo.engine
            .make_workspace(&ws("w"), Some(first.head), main)
            .await
            .unwrap();
        let bubble = bubble_of(&repo, "w").await;
        // Removed by a caller in a workspace, the region's contents go to the permanent
        // store's public namespace, never to the bubble the caller acts in.
        let inside = repo.engine.in_workspace(&ws("w"));
        inside.remove_region(&region).await.unwrap();
        let content = ContentId::of(b"only there\n");
        assert!(repo.objects.has(content.hash()).await.unwrap());
        let in_bubble = Namespace::Public.in_bubble(bubble);
        assert!(
            !repo
                .objects
                .has_in(&in_bubble, content.hash())
                .await
                .unwrap()
        );
        check_ref_is_permanent(&repo, &[]).await;
    });
}

#[test]
fn a_workspace_made_before_bubbles_writes_the_permanent_store_as_it_did() {
    common::run(async {
        let (repo, version) = repository().await;
        // The record as a server before bubbles wrote it: no bubble.
        let key = workspace_key(&ws("w"));
        let entry = repo.meta.get(&key).await.unwrap().value.unwrap();
        let record = WorkspaceRecord {
            bubble: None,
            ..decode_workspace(&key, &entry.value).unwrap()
        };
        let txn = Txn::new(
            vec![],
            vec![Write::Put(key.clone(), encode_workspace(&record))],
        );
        repo.meta.txn(txn).await.unwrap();
        let version = version + 1;
        let info = repo.engine.workspace_info(&ws("w")).await.unwrap().unwrap();
        assert_eq!((info.bubble, info.version), (None, version));
        let inside = repo.engine.in_workspace(&ws("w"));
        let made = commit(&inside, &ws("w"), version, &[("old", "style\n")])
            .await
            .unwrap();
        assert!(repo.objects.has(made.head.hash()).await.unwrap());
        assert!(repo.engine.changesets(&[made.head]).await.unwrap()[0].is_some());
        let landed = land(&inside, &ws("w"), made.version).await.unwrap();
        check_ref_is_permanent(&repo, &[]).await;
        repo.engine
            .delete_workspace(&ws("w"), landed.workspace.version)
            .await
            .unwrap();
        let back = repo.engine.undelete_workspace(&ws("w")).await.unwrap();
        assert_eq!((back.head, back.bubble), (Some(made.head), None));
    });
}
