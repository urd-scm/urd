//! A changeset that holds a conflict lives in a workspace alone: a creation into a workspace
//! takes it, if its conflict object is there with the files it names, in the namespace of
//! its path; a put, a ref made or moved, and a land refuse it, naming the changeset whose
//! tree holds the conflicts and their paths, and so do they a descendant, even one whose
//! tree resolved them all, since a ref would take the conflicted one with it.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::expect_used,
    reason = "tests, which panic on a failure"
)]

use crate::common;

use common::{EPOCH_MILLIS, Repo, changes, changeset, encoded, path, refusal, write, ws};
use urd_engine::{
    Amend, ChangesetRefusal, CommitFiles, ConflictAt, Contents, Edit, LandRefusal, LandRequest,
    NoGitTree, RefName, RefRules, Refusal, Region, RepoApi,
};
use urd_store::{Namespace, ObjectBackendExt, RegionId};
use urd_types::changeset::{FileChange, FileKind};
use urd_types::conflict::{Conflict, Kind};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::Object;
use urd_types::tree::{Entry, File};

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

fn file_of(bytes: &[u8]) -> File {
    File {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
    }
}

/// The conflict of a file `base` that one side made `ours` and the other `theirs`.
fn both_changed(base: &[u8], ours: &[u8], theirs: &[u8]) -> Conflict {
    Conflict::new(
        Kind::BothChanged,
        Some(file_of(base)),
        Some(file_of(ours)),
        Some(file_of(theirs)),
    )
}

fn conflicted(conflict: &Conflict) -> FileChange {
    FileChange::Conflict {
        conflict: conflict.id(),
    }
}

/// A repository whose `main` is at a first changeset of `a` and `b`, the contents of the
/// conflicts of these tests put, and a workspace `w` at it: the first changeset, and the
/// workspace's version.
async fn repository() -> (Repo, ChangesetId, u64) {
    let repo = Repo::new().await;
    repo.engine
        .put_contents(
            [&b"a\n"[..], b"b\n", b"ours\n", b"theirs\n", b"fixed\n"]
                .iter()
                .map(|bytes| bytes.to_vec())
                .collect(),
        )
        .await
        .unwrap();
    let root = changeset(
        &[],
        changes([("a", write(b"a\n")), ("b", write(b"b\n"))]),
        EPOCH_MILLIS,
    );
    let (bytes, root_id) = encoded(&root);
    repo.engine.put_changesets(vec![bytes]).await.unwrap();
    repo.engine
        .make_ref(&main_ref(), root_id, RefRules::default())
        .await
        .unwrap();
    let info = repo
        .engine
        .make_workspace(&ws("w"), Some(root_id), None)
        .await
        .unwrap();
    (repo, root_id, info.version)
}

/// Creates the changesets `made` in the workspace `w` at `version`: their ids, and the
/// workspace's version after.
async fn create(
    repo: &Repo,
    version: u64,
    made: Vec<urd_types::changeset::Changeset>,
) -> (Vec<ChangesetId>, u64) {
    let (bytes, ids): (Vec<_>, Vec<_>) = made.iter().map(encoded).unzip();
    let created = repo
        .engine
        .create_changesets(&ws("w"), bytes, version)
        .await
        .unwrap();
    (ids, created.version)
}

#[test]
fn a_workspace_takes_a_conflict_and_a_put_refuses_it() {
    common::run(async {
        let (repo, root, version) = repository().await;
        let conflict = both_changed(b"a\n", b"ours\n", b"theirs\n");
        repo.objects.put_object(&conflict).await.unwrap();
        let made = changeset(&[root], changes([("a", conflicted(&conflict))]), 1);
        let (bytes, id) = encoded(&made);

        assert_eq!(
            refusal(repo.engine.put_changesets(vec![bytes]).await),
            Refusal::Changeset {
                index: 0,
                id,
                why: Box::new(ChangesetRefusal::Conflicted { path: path("a") }),
            }
        );

        let (ids, _) = create(&repo, version, vec![made]).await;
        assert_eq!(ids, [id]);
        assert_eq!(
            repo.engine.entry(id, &path("a")).await.unwrap(),
            Some(Entry::Conflict {
                conflict: conflict.id()
            })
        );
        assert_eq!(
            repo.engine.git_tree(id).await.unwrap(),
            Err(NoGitTree::Conflict { path: path("a") })
        );
    });
}

#[test]
fn a_conflict_needs_its_object_and_its_files() {
    common::run(async {
        let (repo, root, version) = repository().await;
        // No object stored for it.
        let absent = both_changed(b"a\n", b"ours\n", b"b\n");
        let made = changeset(&[root], changes([("a", conflicted(&absent))]), 1);
        let (bytes, id) = encoded(&made);
        assert_eq!(
            refusal(
                repo.engine
                    .create_changesets(&ws("w"), vec![bytes], version)
                    .await
            ),
            Refusal::Changeset {
                index: 0,
                id,
                why: Box::new(ChangesetRefusal::MissingConflict {
                    path: path("a"),
                    conflict: absent.id(),
                }),
            }
        );

        // Its object names contents that are not there.
        let unknown = both_changed(b"a\n", b"ours\n", b"never put\n");
        repo.objects.put_object(&unknown).await.unwrap();
        let made = changeset(&[root], changes([("a", conflicted(&unknown))]), 2);
        let (bytes, id) = encoded(&made);
        assert_eq!(
            refusal(
                repo.engine
                    .create_changesets(&ws("w"), vec![bytes], version)
                    .await
            ),
            Refusal::Changeset {
                index: 0,
                id,
                why: Box::new(ChangesetRefusal::MissingContent {
                    path: path("a"),
                    content: ContentId::of(b"never put\n"),
                }),
            }
        );

        // Its object names a size that is not its contents'.
        let mut wrong = both_changed(b"a\n", b"ours\n", b"theirs\n");
        wrong.sides[1] = Some(File {
            size: 99,
            ..file_of(b"theirs\n")
        });
        repo.objects.put_object(&wrong).await.unwrap();
        let made = changeset(&[root], changes([("a", conflicted(&wrong))]), 3);
        let (bytes, id) = encoded(&made);
        assert_eq!(
            refusal(
                repo.engine
                    .create_changesets(&ws("w"), vec![bytes], version)
                    .await
            ),
            Refusal::Changeset {
                index: 0,
                id,
                why: Box::new(ChangesetRefusal::WrongSize {
                    path: path("a"),
                    content: ContentId::of(b"theirs\n"),
                    stated: 99,
                    actual: 7,
                }),
            }
        );
    });
}

#[test]
fn a_conflict_in_a_region_lives_in_its_namespace() {
    common::run(async {
        let (repo, root, version) = repository().await;
        let region = Region::new(RegionId::new("hr").unwrap(), path("people"));
        repo.engine.set_region(&region).await.unwrap();
        let ns = Namespace::Region(RegionId::new("hr").unwrap());
        repo.engine
            .put_contents_in(
                &ns,
                vec![b"a\n".to_vec(), b"ours\n".to_vec(), b"theirs\n".to_vec()],
            )
            .await
            .unwrap();
        let conflict = Conflict::new(
            Kind::AddedTwice,
            None,
            Some(file_of(b"ours\n")),
            Some(file_of(b"theirs\n")),
        );
        // In the public namespace only: not the region's.
        repo.objects.put_object(&conflict).await.unwrap();
        let made = changeset(&[root], changes([("people/x", conflicted(&conflict))]), 1);
        let (bytes, id) = encoded(&made);
        assert_eq!(
            refusal(
                repo.engine
                    .create_changesets(&ws("w"), vec![bytes.clone()], version)
                    .await
            ),
            Refusal::Changeset {
                index: 0,
                id,
                why: Box::new(ChangesetRefusal::MissingConflict {
                    path: path("people/x"),
                    conflict: conflict.id(),
                }),
            }
        );
        repo.objects.put_object_in(&ns, &conflict).await.unwrap();
        repo.engine
            .create_changesets(&ws("w"), vec![bytes], version)
            .await
            .unwrap();
    });
}

#[test]
fn no_ref_takes_a_conflicted_changeset_nor_its_descendants() {
    common::run(async {
        let (repo, root, version) = repository().await;
        let conflict = both_changed(b"a\n", b"ours\n", b"theirs\n");
        repo.objects.put_object(&conflict).await.unwrap();
        let first = changeset(&[root], changes([("a", conflicted(&conflict))]), 1);
        let (_, first_id) = encoded(&first);
        // Above it: one that leaves the conflict, one that resolves it.
        let kept = changeset(&[first_id], changes([("b", write(b"fixed\n"))]), 2);
        let (_, kept_id) = encoded(&kept);
        let resolved = changeset(&[kept_id], changes([("a", write(b"fixed\n"))]), 3);
        let (ids, version) = create(&repo, version, vec![first, kept, resolved]).await;
        let resolved_id = ids[2];

        let named = |changeset| Refusal::Conflicted {
            changeset,
            paths: vec![path("a")],
        };
        let other = RefName::new("other").unwrap();
        assert_eq!(
            refusal(
                repo.engine
                    .make_ref(&other, first_id, RefRules::default())
                    .await
            ),
            named(first_id)
        );
        assert_eq!(
            refusal(repo.engine.move_ref(&main_ref(), kept_id, 1).await),
            named(kept_id)
        );
        // Resolved, but the conflicted ones would come into the ref with it.
        assert_eq!(
            refusal(repo.engine.move_ref(&main_ref(), resolved_id, 1).await),
            named(kept_id)
        );

        for squash in [false, true] {
            let landing = LandRequest {
                workspace: ws("w"),
                expected: version,
                onto: main_ref(),
                squash,
                message: None,
                agent: None,
            };
            assert_eq!(
                refusal(repo.engine.land(landing).await),
                Refusal::Land(Box::new(LandRefusal::Conflicted {
                    changeset: kept_id,
                    paths: vec![path("a")],
                })),
                "squash {squash}"
            );
        }

        // A commit that lands takes the workspace's stack, conflicted, with it.
        let commit = CommitFiles {
            workspace: ws("w"),
            expected: version,
            base: None,
            edits: [(
                path("c"),
                Edit::Put {
                    contents: Contents::Bytes(b"c\n".to_vec()),
                    kind: FileKind::Regular,
                },
            )]
            .into(),
            message: "c".to_owned(),
            author: None,
            land: Some(main_ref()),
            agent: None,
        };
        assert!(
            matches!(
                refusal(repo.engine.commit_files(commit).await),
                Refusal::Land(why) if matches!(*why, LandRefusal::Conflicted { .. })
            ),
            "a commit that lands"
        );
        assert_eq!(
            repo.engine
                .reference(&main_ref())
                .await
                .unwrap()
                .unwrap()
                .head,
            root
        );
    });
}

#[test]
fn a_conflicted_stack_is_refused_before_any_merge() {
    common::run(async {
        let (repo, root, version) = repository().await;
        // The ref moves on and changes `b`, which the stack changes too: a land would merge
        // it, and leave it in conflict.
        let moved = changeset(&[root], changes([("b", write(b"theirs\n"))]), 1);
        let (bytes, moved_id) = encoded(&moved);
        repo.engine.put_changesets(vec![bytes]).await.unwrap();
        let at = repo.engine.reference(&main_ref()).await.unwrap().unwrap();
        repo.engine
            .move_ref(&main_ref(), moved_id, at.version)
            .await
            .unwrap();
        let conflict = both_changed(b"a\n", b"ours\n", b"theirs\n");
        repo.objects.put_object(&conflict).await.unwrap();
        let first = changeset(
            &[root],
            changes([("a", conflicted(&conflict)), ("b", write(b"fixed\n"))]),
            2,
        );
        let (ids, version) = create(&repo, version, vec![first]).await;
        let before = repo.engine.reference(&main_ref()).await.unwrap();

        for squash in [false, true] {
            let landing = LandRequest {
                workspace: ws("w"),
                expected: version,
                onto: main_ref(),
                squash,
                message: None,
                agent: None,
            };
            // Named for its conflict, not for the clash at `b` a merge would find.
            assert_eq!(
                refusal(repo.engine.land(landing).await),
                Refusal::Land(Box::new(LandRefusal::Conflicted {
                    changeset: ids[0],
                    paths: vec![path("a")],
                })),
                "squash {squash}"
            );
        }
        assert_eq!(repo.engine.reference(&main_ref()).await.unwrap(), before);
    });
}

#[test]
fn a_conflict_counts_until_a_changeset_removes_or_replaces_it() {
    common::run(async {
        let (repo, root, version) = repository().await;
        let one = both_changed(b"a\n", b"ours\n", b"theirs\n");
        let two = both_changed(b"b\n", b"ours\n", b"theirs\n");
        repo.objects.put_object(&one).await.unwrap();
        repo.objects.put_object(&two).await.unwrap();
        let first = changeset(
            &[root],
            changes([("a", conflicted(&one)), ("d/e", conflicted(&two))]),
            1,
        );
        let (_, first_id) = encoded(&first);
        // The directory of one replaced by a file; the other taken out.
        let replaced = changeset(&[first_id], changes([("d", write(b"fixed\n"))]), 2);
        let (_, replaced_id) = encoded(&replaced);
        let removed = changeset(&[replaced_id], changes([("a", FileChange::Delete)]), 3);
        let (_, removed_id) = encoded(&removed);
        create(&repo, version, vec![first, replaced, removed]).await;

        let other = RefName::new("other").unwrap();
        assert_eq!(
            refusal(
                repo.engine
                    .make_ref(&other, first_id, RefRules::default())
                    .await
            ),
            Refusal::Conflicted {
                changeset: first_id,
                paths: vec![path("a"), path("d/e")],
            }
        );
        assert_eq!(
            refusal(
                repo.engine
                    .make_ref(&other, replaced_id, RefRules::default())
                    .await
            ),
            Refusal::Conflicted {
                changeset: replaced_id,
                paths: vec![path("a")],
            }
        );
        // None left in its tree: the last that held one is named.
        assert_eq!(
            refusal(
                repo.engine
                    .make_ref(&other, removed_id, RefRules::default())
                    .await
            ),
            Refusal::Conflicted {
                changeset: replaced_id,
                paths: vec![path("a")],
            }
        );
    });
}

#[test]
fn a_conflicted_changeset_is_known_with_its_conflicts_across_batches() {
    common::run(async {
        let (repo, root, version) = repository().await;
        let conflict = both_changed(b"a\n", b"ours\n", b"theirs\n");
        repo.objects.put_object(&conflict).await.unwrap();
        let first = changeset(&[root], changes([("a", conflicted(&conflict))]), 1);
        let (ids, version) = create(&repo, version, vec![first]).await;
        // A put of its child, no conflict of its own, in a batch of its own.
        let child = changeset(&[ids[0]], changes([("b", write(b"fixed\n"))]), 2);
        let (bytes, child_id) = encoded(&child);
        repo.engine.put_changesets(vec![bytes]).await.unwrap();
        assert_eq!(
            refusal(repo.engine.move_ref(&main_ref(), child_id, 1).await),
            Refusal::Conflicted {
                changeset: child_id,
                paths: vec![path("a")],
            }
        );
        // And the workspace takes the child as it took its parent.
        repo.engine
            .create_changesets(&ws("w"), vec![encoded(&child).0], version)
            .await
            .unwrap();
    });
}

#[test]
fn a_tag_refuses_a_conflicted_changeset_and_its_descendants() {
    common::run(async {
        let (repo, root, version) = repository().await;
        let conflict = both_changed(b"a\n", b"ours\n", b"theirs\n");
        repo.objects.put_object(&conflict).await.unwrap();
        let first = changeset(&[root], changes([("a", conflicted(&conflict))]), 1);
        let (_, first_id) = encoded(&first);
        let resolved = changeset(&[first_id], changes([("a", write(b"fixed\n"))]), 2);
        let (ids, _) = create(&repo, version, vec![first, resolved]).await;
        let tag = |changeset| urd_engine::Tag {
            changeset,
            annotation: None,
        };
        let name = RefName::new("v1").unwrap();
        for id in ids {
            assert_eq!(
                refusal(repo.engine.make_tag(&name, tag(id)).await),
                Refusal::Conflicted {
                    changeset: first_id,
                    paths: vec![path("a")],
                }
            );
        }
        assert_eq!(repo.engine.tag(&name).await.unwrap(), None);
        repo.engine.make_tag(&name, tag(root)).await.unwrap();
    });
}

#[test]
fn the_conflicts_of_a_tree_are_listed_with_their_objects() {
    common::run(async {
        let (repo, root, version) = repository().await;
        let one = both_changed(b"a\n", b"ours\n", b"theirs\n");
        let two = both_changed(b"b\n", b"ours\n", b"theirs\n");
        repo.objects.put_object(&one).await.unwrap();
        repo.objects.put_object(&two).await.unwrap();
        let first = changeset(
            &[root],
            changes([("a", conflicted(&one)), ("d/e", conflicted(&two))]),
            1,
        );
        let (_, first_id) = encoded(&first);
        let kept = changeset(&[first_id], changes([("b", write(b"fixed\n"))]), 2);
        let (_, kept_id) = encoded(&kept);
        let resolved = changeset(
            &[kept_id],
            changes([("a", write(b"fixed\n")), ("d/e", FileChange::Delete)]),
            3,
        );
        let (ids, _) = create(&repo, version, vec![first, kept, resolved]).await;

        // No sync held them: none has why.
        let held = |path, conflict| ConflictAt {
            path,
            conflict,
            why: Vec::new(),
        };
        let both = vec![held(path("a"), one.id()), held(path("d/e"), two.id())];
        assert_eq!(repo.engine.conflicts(first_id).await.unwrap(), both);
        assert_eq!(repo.engine.conflicts(kept_id).await.unwrap(), both);
        assert_eq!(repo.engine.conflicts(ids[2]).await.unwrap(), []);
        assert_eq!(repo.engine.conflicts(root).await.unwrap(), []);
        let unknown = ChangesetId::from_hash(urd_types::Hash::from_bytes([7; 32]));
        assert!(matches!(
            repo.engine.conflicts(unknown).await,
            Err(urd_engine::Error::Unknown(id)) if id == unknown
        ));
    });
}

#[test]
fn a_comparison_of_trees_marks_the_paths_conflicts_hold() {
    common::run(async {
        let (repo, root, version) = repository().await;
        let conflict = both_changed(b"a\n", b"ours\n", b"theirs\n");
        repo.objects.put_object(&conflict).await.unwrap();
        let first = changeset(&[root], changes([("a", conflicted(&conflict))]), 1);
        let (_, first_id) = encoded(&first);
        let resolved = changeset(
            &[first_id],
            changes([("a", write(b"fixed\n")), ("b", write(b"fixed\n"))]),
            2,
        );
        let (ids, _) = create(&repo, version, vec![first, resolved]).await;
        let leaf = |bytes: &[u8]| urd_types::tree::Leaf::File(file_of(bytes));
        let held = urd_types::tree::Leaf::Conflict(conflict.id());

        let page = repo
            .engine
            .changed_files(Some(root), Some(first_id), None, 10)
            .await
            .unwrap();
        // File by file, the file went; the conflict that took its place is marked.
        assert_eq!(
            page.files,
            [(
                path("a"),
                urd_types::shard::Change::Removed(file_of(b"a\n"))
            )]
        );
        assert_eq!(
            page.conflicted,
            [(
                path("a"),
                urd_types::shard::Change::Changed {
                    before: leaf(b"a\n"),
                    after: held,
                }
            )]
        );

        let page = repo
            .engine
            .changed_files(Some(first_id), Some(ids[1]), None, 10)
            .await
            .unwrap();
        assert_eq!(page.files.len(), 2);
        assert_eq!(
            page.conflicted,
            [(
                path("a"),
                urd_types::shard::Change::Changed {
                    before: held,
                    after: leaf(b"fixed\n"),
                }
            )]
        );
        // A page of one path: the conflicted path counts once.
        let page = repo
            .engine
            .changed_files(Some(first_id), Some(ids[1]), None, 1)
            .await
            .unwrap();
        assert_eq!(page.files.len(), 1);
        assert_eq!(page.conflicted.len(), 1);
        assert!(page.more);
        let page = repo
            .engine
            .changed_files(Some(first_id), Some(ids[1]), Some(&path("a")), 1)
            .await
            .unwrap();
        assert_eq!(page.files[0].0, path("b"));
        assert_eq!(page.conflicted, []);
        assert!(!page.more);
    });
}

/// A conflict at `people/x`, in the namespace `ns`, of contents put there: the changeset
/// that holds it, made on `root` in the workspace `w` at `version`.
async fn conflict_in_people(
    repo: &Repo,
    ns: &Namespace,
    root: ChangesetId,
    version: u64,
) -> (Conflict, ChangesetId) {
    repo.engine
        .put_contents_in(ns, vec![b"x-ours\n".to_vec(), b"x-theirs\n".to_vec()])
        .await
        .unwrap();
    let conflict = Conflict::new(
        Kind::AddedTwice,
        None,
        Some(file_of(b"x-ours\n")),
        Some(file_of(b"x-theirs\n")),
    );
    repo.objects.put_object_in(ns, &conflict).await.unwrap();
    let made = changeset(&[root], changes([("people/x", conflicted(&conflict))]), 1);
    let (ids, _) = create(repo, version, vec![made]).await;
    (conflict, ids[0])
}

#[test]
fn a_region_declared_over_a_conflict_copies_its_object_and_its_files() {
    common::run(async {
        let (repo, root, version) = repository().await;
        let (conflict, _) = conflict_in_people(&repo, &Namespace::Public, root, version).await;
        let hr = RegionId::new("hr").unwrap();
        let region = Region::new(hr.clone(), path("people")).reading(["ada"]);
        repo.engine.set_region(&region).await.unwrap();
        repo.engine.copy_regions().await.unwrap();

        let ns = Namespace::Region(hr);
        let ada = repo.engine.clone().checked_for("ada");
        assert_eq!(
            ada.read_conflict_in(&ns, conflict.id()).await.unwrap(),
            Some(conflict.clone())
        );
        for side in [b"x-ours\n".as_slice(), b"x-theirs\n"] {
            assert_eq!(
                ada.read_content_in(&ns, ContentId::of(side)).await.unwrap(),
                Some(side.to_vec())
            );
        }
    });
}

#[test]
fn a_region_removed_copies_its_conflicts_out_with_their_files() {
    common::run(async {
        let (repo, root, version) = repository().await;
        let hr = RegionId::new("hr").unwrap();
        let region = Region::new(hr.clone(), path("people"));
        repo.engine.set_region(&region).await.unwrap();
        let ns = Namespace::Region(hr.clone());
        let (conflict, _) = conflict_in_people(&repo, &ns, root, version).await;
        assert_eq!(
            repo.engine
                .read_conflict_in(&Namespace::Public, conflict.id())
                .await
                .unwrap(),
            None
        );
        repo.engine.remove_region(&hr).await.unwrap();
        assert_eq!(
            repo.engine
                .read_conflict_in(&Namespace::Public, conflict.id())
                .await
                .unwrap(),
            Some(conflict)
        );
        for side in [b"x-ours\n".as_slice(), b"x-theirs\n"] {
            assert_eq!(
                repo.engine.read_content(ContentId::of(side)).await.unwrap(),
                Some(side.to_vec())
            );
        }
    });
}

#[test]
fn an_amend_settles_the_conflicts_a_changeset_holds_with_a_file_or_none() {
    common::run(async {
        let (repo, root, version) = repository().await;
        let one = both_changed(b"a\n", b"ours\n", b"theirs\n");
        // Added on both sides: the parent holds no file there.
        let two = Conflict::new(
            Kind::AddedTwice,
            None,
            Some(file_of(b"ours\n")),
            Some(file_of(b"theirs\n")),
        );
        repo.objects.put_object(&one).await.unwrap();
        repo.objects.put_object(&two).await.unwrap();
        let held = changeset(
            &[root],
            changes([
                ("a", conflicted(&one)),
                ("b", write(b"fixed\n")),
                ("n", conflicted(&two)),
            ]),
            1,
        );
        let (_, held_id) = encoded(&held);
        let (_, version) = create(&repo, version, vec![held]).await;

        let amended = repo
            .engine
            .amend(Amend {
                workspace: ws("w"),
                expected: version,
                onto: Some(main_ref()),
                target: held_id,
                edits: [
                    (
                        path("a"),
                        Edit::Put {
                            contents: Contents::Bytes(b"fixed\n".to_vec()),
                            kind: FileKind::Regular,
                        },
                    ),
                    (path("n"), Edit::Delete),
                ]
                .into_iter()
                .collect(),
                message: None,
                committer: None,
                agent: None,
            })
            .await
            .unwrap();
        let fixed = file_of(b"fixed\n");
        for name in ["a", "b"] {
            assert_eq!(
                repo.engine.entry(amended.new, &path(name)).await.unwrap(),
                Some(Entry::File {
                    content: fixed.content,
                    size: fixed.size,
                    kind: fixed.kind,
                }),
                "{name}"
            );
        }
        assert_eq!(
            repo.engine.entry(amended.new, &path("n")).await.unwrap(),
            None
        );
        assert_eq!(repo.engine.conflicts(amended.new).await.unwrap(), []);
        let other = RefName::new("other").unwrap();
        repo.engine
            .make_ref(&other, amended.new, RefRules::default())
            .await
            .unwrap();
    });
}
