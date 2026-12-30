//! What changed, by hand: the file changes a changeset lists, inline and sharded, and the
//! files that differ between two changesets, in pages, with each bound at its edge and each
//! error exact.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;

use common::{
    MemEngine, Repo, build_changes, changes, changeset, content, default_ws, encoded, path,
    put_all, refusal, run, write,
};
use urd_engine::{ChangesPage, Error, FilesPage, MAX_PAGE, Refusal, RepoApi};
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::Object;
use urd_types::path::RepoPath;
use urd_types::shard::Change;
use urd_types::tree::File;

fn stranger() -> ChangesetId {
    ChangesetId::from_hash(Hash::from_bytes([0xee; 32]))
}

/// The file of contents `bytes`, as a tree holds it.
fn file(bytes: &[u8]) -> File {
    File {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
    }
}

/// Creates `made` on the default workspace, after its list's nodes if it is sharded, and
/// gives its id.
async fn create(engine: &MemEngine, made: &Changeset) -> ChangesetId {
    let version = engine
        .workspace(&default_ws())
        .await
        .unwrap()
        .unwrap()
        .version;
    engine
        .create_changesets(&default_ws(), vec![made.to_bytes()], version)
        .await
        .unwrap()
        .head
}

/// A changeset on `parents` whose changes are `changes`, sharded if they are many, with
/// their nodes put.
async fn listing(
    engine: &MemEngine,
    parents: &[ChangesetId],
    changes: &BTreeMap<RepoPath, FileChange>,
    millis: i64,
) -> Changeset {
    let (file_changes, nodes) = build_changes(parents, changes);
    for chunk in nodes.chunks(1_000) {
        let chunk = chunk.iter().map(|node| node.bytes.clone()).collect();
        engine.put_change_lists(chunk).await.unwrap();
    }
    let mut made = changeset(parents, BTreeMap::new(), millis);
    made.file_changes = file_changes;
    made
}

/// `count` files `d/f00000`, ... each with its own contents numbered from `first`.
fn many(count: u64, first: u64) -> BTreeMap<RepoPath, FileChange> {
    (0..count)
        .map(|i| (path(&format!("d/f{i:05}")), write(&content(first + i))))
        .collect()
}

/// Every page of the changes of `at`, of `limit` each, chained through their last paths;
/// each must start after the page before, and be full unless it is the last.
async fn changes_pages(engine: &MemEngine, at: ChangesetId, limit: usize) -> Vec<ChangesPage> {
    let mut pages: Vec<ChangesPage> = Vec::new();
    let mut after: Option<RepoPath> = None;
    loop {
        let page = engine
            .file_changes(at, after.as_ref(), limit)
            .await
            .unwrap();
        if let (Some(after), Some((first, _))) = (&after, page.changes.first()) {
            assert!(first > after, "{first} is not after {after}");
        }
        let more = page.more;
        after = page.changes.last().map(|(p, _)| p.clone());
        pages.push(page);
        if !more {
            return pages;
        }
        assert_eq!(pages.last().unwrap().changes.len(), limit.min(MAX_PAGE));
    }
}

/// Every page of the files that differ from `from` to `to`, as [`changes_pages`].
async fn files_pages(
    engine: &MemEngine,
    from: Option<ChangesetId>,
    to: Option<ChangesetId>,
    limit: usize,
) -> Vec<FilesPage> {
    let mut pages: Vec<FilesPage> = Vec::new();
    let mut after: Option<RepoPath> = None;
    loop {
        let page = engine
            .changed_files(from, to, after.as_ref(), limit)
            .await
            .unwrap();
        if let (Some(after), Some((first, _))) = (&after, page.files.first()) {
            assert!(first > after, "{first} is not after {after}");
        }
        let more = page.more;
        after = page.files.last().map(|(p, _)| p.clone());
        pages.push(page);
        if !more {
            return pages;
        }
        assert_eq!(pages.last().unwrap().files.len(), limit.min(MAX_PAGE));
    }
}

#[test]
fn the_changes_of_a_changeset_inline_in_pages() {
    run(async {
        let repo = Repo::new().await;
        put_all(&repo.engine, &(1..=4).map(content).collect::<Vec<_>>()).await;
        let first = changeset(
            &[],
            changes([("a", write(&content(1))), ("d/b", write(&content(2)))]),
            1,
        );
        let first = create(&repo.engine, &first).await;
        let second = changeset(
            &[first],
            changes([
                ("a", FileChange::Delete),
                ("d/b", write(&content(3))),
                ("d/c", write(&content(4))),
            ]),
            2,
        );
        let listed = second.file_changes.clone();
        let second = create(&repo.engine, &second).await;
        let FileChanges::Inline(listed) = listed else {
            panic!("not inline");
        };
        let all: Vec<_> = listed.into_iter().collect();

        let page = repo.engine.file_changes(second, None, 10).await.unwrap();
        assert_eq!(
            page,
            ChangesPage {
                changes: all.clone(),
                more: false
            }
        );
        // Exactly full: nothing more.
        let page = repo.engine.file_changes(second, None, 3).await.unwrap();
        assert_eq!(
            page,
            ChangesPage {
                changes: all.clone(),
                more: false
            }
        );
        let page = repo.engine.file_changes(second, None, 2).await.unwrap();
        assert_eq!(
            page,
            ChangesPage {
                changes: all[..2].to_vec(),
                more: true
            }
        );
        // After a path: strictly after it, whether it is listed or not.
        let after = |p: &str| {
            let engine = repo.engine.clone();
            let p = path(p);
            async move { engine.file_changes(second, Some(&p), 10).await.unwrap() }
        };
        assert_eq!(after("a").await.changes, all[1..]);
        assert_eq!(after("d").await.changes, all[1..]);
        assert_eq!(after("d/b").await.changes, all[2..]);
        assert_eq!(after("d/c").await, ChangesPage::default());
        assert_eq!(after("0").await.changes, all);
        for limit in 1..=4 {
            let pages = changes_pages(&repo.engine, second, limit).await;
            let found: Vec<_> = pages.into_iter().flat_map(|p| p.changes).collect();
            assert_eq!(found, all, "by {limit}");
        }
        // The root lists its own two.
        let page = repo.engine.file_changes(first, None, 10).await.unwrap();
        assert_eq!(page.changes.len(), 2);
    });
}

#[test]
fn the_changes_of_a_sharded_list_in_pages_of_any_size() {
    run(async {
        let repo = Repo::new().await;
        let changes = many(2_500, 0);
        put_all(&repo.engine, &(0..2_500).map(content).collect::<Vec<_>>()).await;
        let made = listing(&repo.engine, &[], &changes, 1).await;
        assert!(matches!(made.file_changes, FileChanges::Sharded(_)));
        let id = create(&repo.engine, &made).await;
        let all: Vec<_> = changes.into_iter().collect();
        // Cut to a page.
        let page = repo
            .engine
            .file_changes(id, None, usize::MAX)
            .await
            .unwrap();
        assert_eq!(page.changes, all[..1_000]);
        assert!(page.more);
        for limit in [1_000, 7, 333, 2_500, 1_250] {
            let pages = changes_pages(&repo.engine, id, limit).await;
            let found: Vec<_> = pages.into_iter().flat_map(|p| p.changes).collect();
            assert_eq!(found, all, "by {limit}");
        }
        // The last page exactly full: 2,500 in pages of 500.
        let pages = changes_pages(&repo.engine, id, 500).await;
        assert_eq!(pages.len(), 5);
        assert!(!pages[4].more);
        let after = path("d/f01999");
        let page = repo.engine.file_changes(id, Some(&after), 2).await.unwrap();
        assert_eq!(page.changes, all[2_000..2_002]);
    });
}

/// A repository of two changesets, and the files that differ from the first to the second.
///
/// The first holds `a`, `d/b`, `d/e/f` and `g`. In the second, `d/e` goes from a directory
/// to a file; `a` is deleted, `d/b` changed, `g` written again, the same; `h` is new.
async fn two_changesets() -> (
    Repo,
    ChangesetId,
    ChangesetId,
    Vec<(RepoPath, Change<File>)>,
) {
    let repo = Repo::new().await;
    put_all(&repo.engine, &(1..=6).map(content).collect::<Vec<_>>()).await;
    let first = changeset(
        &[],
        changes([
            ("a", write(&content(1))),
            ("d/b", write(&content(2))),
            ("d/e/f", write(&content(3))),
            ("g", write(&content(4))),
        ]),
        1,
    );
    let first = create(&repo.engine, &first).await;
    let second = changeset(
        &[first],
        changes([
            ("a", FileChange::Delete),
            ("d/b", write(&content(5))),
            ("d/e", write(&content(6))),
            ("g", write(&content(4))),
            ("h", write(&content(1))),
        ]),
        2,
    );
    let second = create(&repo.engine, &second).await;
    let all = vec![
        (path("a"), Change::Removed(file(&content(1)))),
        (
            path("d/b"),
            Change::Changed {
                before: file(&content(2)),
                after: file(&content(5)),
            },
        ),
        (path("d/e"), Change::Added(file(&content(6)))),
        (path("d/e/f"), Change::Removed(file(&content(3)))),
        (path("h"), Change::Added(file(&content(1)))),
    ];
    (repo, first, second, all)
}

#[test]
fn the_files_that_differ_between_two_changesets() {
    run(async {
        let (repo, first, second, all) = two_changesets().await;
        let page = repo
            .engine
            .changed_files(Some(first), Some(second), None, 10)
            .await
            .unwrap();
        assert_eq!(
            page,
            FilesPage {
                files: all.clone(),
                conflicted: Vec::new(),
                more: false
            }
        );
        // The other way: each side swapped.
        let back = repo
            .engine
            .changed_files(Some(second), Some(first), None, 10)
            .await
            .unwrap();
        let swapped: Vec<_> = all
            .iter()
            .map(|(p, change)| {
                let change = match change.clone() {
                    Change::Added(f) => Change::Removed(f),
                    Change::Removed(f) => Change::Added(f),
                    Change::Changed { before, after } => Change::Changed {
                        before: after,
                        after: before,
                    },
                };
                (p.clone(), change)
            })
            .collect();
        assert_eq!(back.files, swapped);
        // After a path: `d/e` is followed by the files below it.
        let after = path("d/e");
        let page = repo
            .engine
            .changed_files(Some(first), Some(second), Some(&after), 10)
            .await
            .unwrap();
        assert_eq!(page.files, all[3..]);
        for limit in 1..=6 {
            let pages = files_pages(&repo.engine, Some(first), Some(second), limit).await;
            let found: Vec<_> = pages.into_iter().flat_map(|p| p.files).collect();
            assert_eq!(found, all, "by {limit}");
        }
    });
}

#[test]
fn the_files_that_differ_from_or_to_the_tree_of_no_file_or_a_tree_and_itself() {
    run(async {
        let (repo, first, second, _) = two_changesets().await;
        // From nothing: every file added; to nothing: every file removed.
        let page = repo
            .engine
            .changed_files(None, Some(first), None, 10)
            .await
            .unwrap();
        let added: Vec<_> = page.files.iter().map(|(p, _)| p.to_string()).collect();
        assert_eq!(added, ["a", "d/b", "d/e/f", "g"]);
        assert!(
            page.files
                .iter()
                .all(|(_, c)| matches!(c, Change::Added(_)))
        );
        let page = repo
            .engine
            .changed_files(Some(second), None, None, 10)
            .await
            .unwrap();
        assert!(
            page.files
                .iter()
                .all(|(_, c)| matches!(c, Change::Removed(_)))
        );
        assert_eq!(page.files.len(), 4);
        // One changeset twice, and nothing twice: nothing differs.
        for (from, to) in [(Some(first), Some(first)), (None, None)] {
            assert_eq!(
                repo.engine.changed_files(from, to, None, 10).await.unwrap(),
                FilesPage::default()
            );
        }
    });
}

#[test]
fn the_files_of_a_large_tree_in_pages() {
    run(async {
        let repo = Repo::new().await;
        let changes = many(2_500, 0);
        put_all(&repo.engine, &(0..2_600).map(content).collect::<Vec<_>>()).await;
        let made = listing(&repo.engine, &[], &changes, 1).await;
        let first = create(&repo.engine, &made).await;
        // Every hundredth file written again with other contents.
        let rewritten: BTreeMap<_, _> = (0..2_500)
            .step_by(100)
            .map(|i| {
                (
                    path(&format!("d/f{i:05}")),
                    write(&content(2_500 + i / 100)),
                )
            })
            .collect();
        let second = changeset(&[first], rewritten.clone(), 2);
        let second = create(&repo.engine, &second).await;
        let pages = files_pages(&repo.engine, Some(first), Some(second), 7).await;
        let found: Vec<_> = pages.into_iter().flat_map(|p| p.files).collect();
        let paths: Vec<_> = found.iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(paths, rewritten.keys().cloned().collect::<Vec<_>>());
        // From nothing: every file, cut to a page.
        let page = repo
            .engine
            .changed_files(None, Some(second), None, usize::MAX)
            .await
            .unwrap();
        assert_eq!(page.files.len(), MAX_PAGE);
        assert!(page.more);
        for limit in [1_000, 2_500, 500, 999] {
            let pages = files_pages(&repo.engine, None, Some(second), limit).await;
            let count: usize = pages.iter().map(|p| p.files.len()).sum();
            assert_eq!(count, 2_500, "by {limit}");
        }
    });
}

#[test]
fn a_limit_of_zero_and_an_unknown_changeset_are_errors() {
    run(async {
        let repo = Repo::new().await;
        put_all(&repo.engine, &[content(1)]).await;
        let first = changeset(&[], changes([("a", write(&content(1)))]), 1);
        let first = create(&repo.engine, &first).await;
        let engine = &repo.engine;
        let x = stranger();
        let zero = Refusal::ZeroLimit;
        assert_eq!(refusal(engine.file_changes(first, None, 0).await), zero);
        assert_eq!(
            refusal(engine.changed_files(None, Some(first), None, 0).await),
            zero
        );
        // The limit is looked at first.
        assert_eq!(refusal(engine.file_changes(x, None, 0).await), zero);
        assert_eq!(
            refusal(engine.changed_files(Some(x), Some(x), None, 0).await),
            zero
        );
        let unknown = |result: Result<_, Error>| match result {
            Err(Error::Unknown(id)) => id,
            other => panic!("not unknown: {other:?}"),
        };
        assert_eq!(
            unknown(engine.file_changes(x, None, 5).await.map(|_| ())),
            x
        );
        // The first side first; one unknown changeset twice is unknown, not "nothing".
        let y = ChangesetId::from_hash(Hash::from_bytes([0x11; 32]));
        for (from, to, culprit) in [
            (Some(x), Some(first), x),
            (Some(first), Some(x), x),
            (None, Some(x), x),
            (Some(x), None, x),
            (Some(y), Some(x), y),
            (Some(x), Some(x), x),
        ] {
            let found = unknown(engine.changed_files(from, to, None, 5).await.map(|_| ()));
            assert_eq!(found, culprit, "{from:?} {to:?}");
        }
        let error = engine.file_changes(x, None, 5).await.unwrap_err();
        assert_eq!(error.to_string(), format!("changeset {x} is not known"));
        // Stored but not known: unknown.
        let stored = changeset(&[], BTreeMap::new(), 9);
        let (bytes, stored_id) = encoded(&stored);
        urd_store::ObjectBackend::put(
            &repo.objects,
            urd_types::object::ObjectType::Changeset,
            stored_id.hash(),
            bytes,
        )
        .await
        .unwrap();
        assert_eq!(
            unknown(engine.file_changes(stored_id, None, 5).await.map(|_| ())),
            stored_id
        );
    });
}
