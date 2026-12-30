//! A changeset decoded counts the files it changes, and history by path finds the
//! changesets that change a path, whether their changes are inline or sharded: a changeset
//! of thousands of files keeps its list of changes in nodes of its own, read in pages.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;

use common::counting::Counting;
use common::{Files, Repo, chain, make, path, run, sharded};
use urd_engine::{HistoryRange, RepoApi};
use urd_types::changeset::FileKind;
use urd_types::id::ChangesetId;
use urd_view::changeset::{FileCounts, changesets};
use urd_view::history;

/// The files of the large tree: `many/f0000` to `many/f1999`, and `x`.
fn large() -> Files {
    let mut files: Files = (0..2000)
        .map(|n| {
            (
                path(&format!("many/f{n:04}")),
                (b"same\n".to_vec(), FileKind::Regular),
            )
        })
        .collect();
    files.insert(path("x"), (b"x\n".to_vec(), FileKind::Regular));
    files
}

/// The ids of the changesets of every page of history from `head` that change `at`, by
/// pages of `limit`.
async fn by_path(repo: &Repo, head: ChangesetId, at: &str, limit: usize) -> Vec<ChangesetId> {
    let at = path(at);
    let (mut include, mut exclude) = (vec![head], Vec::new());
    let mut found = Vec::new();
    loop {
        let page = history::page(&*repo.engine, &include, &exclude, limit, Some(&at))
            .await
            .unwrap();
        assert!(page.changesets.len() <= limit);
        found.extend(page.changesets.iter().map(|decoded| decoded.id));
        let Some(rest) = page.rest else {
            return found;
        };
        (include, exclude) = (rest.include, rest.exclude);
    }
}

#[test]
fn counts_and_paths_of_sharded_changes() {
    run(async {
        let repo = Repo::new().await;
        let tree = large();
        let root = make(&repo.engine, &[], &BTreeMap::new(), &tree).await;
        let mut next = tree.clone();
        next.insert(path("many/f0500"), (b"other\n".to_vec(), FileKind::Regular));
        next.remove(&path("x"));
        next.insert(path("y"), (b"y\n".to_vec(), FileKind::Executable));
        let child = make(&repo.engine, &[root], &tree, &next).await;
        let held = repo.engine.changesets(&[root, child]).await.unwrap();
        assert!(sharded(held[0].as_ref().unwrap()));
        assert!(!sharded(held[1].as_ref().unwrap()));

        let decoded = changesets(
            &*repo.engine,
            &[
                root,
                child,
                ChangesetId::from_hash(urd_types::Hash::from_bytes([3; 32])),
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            decoded[0].as_ref().unwrap().files,
            FileCounts {
                modified: 0,
                added: 2001,
                removed: 0
            }
        );
        assert_eq!(
            decoded[1].as_ref().unwrap().files,
            FileCounts {
                modified: 1,
                added: 1,
                removed: 1
            }
        );
        assert!(decoded[2].is_none());

        for (at, expected) in [
            ("many", vec![child, root]),
            ("many/f0500", vec![child, root]),
            ("many/f1999", vec![root]),
            ("many/f0000", vec![root]),
            // A name that starts others, and is no file.
            ("many/f1", vec![]),
            ("many/f0500/below", vec![]),
            ("x", vec![child, root]),
            ("y", vec![child]),
            ("z", vec![]),
            ("man", vec![]),
        ] {
            for limit in [1, 2, 100] {
                assert_eq!(
                    by_path(&repo, child, at, limit).await,
                    expected,
                    "{at}, {limit}"
                );
            }
        }
    });
}

#[test]
fn history_by_path_reads_past_a_long_run_of_others() {
    run(async {
        let repo = Repo::new().await;
        // One changeset that changes `a`, then many that change `b` only.
        let mut tree = Files::new();
        tree.insert(path("a"), (b"a\n".to_vec(), FileKind::Regular));
        let first = make(&repo.engine, &[], &Files::new(), &tree).await;
        let mut head = first;
        for n in 0..300u32 {
            let mut next = tree.clone();
            next.insert(
                path("b"),
                (format!("{n}\n").into_bytes(), FileKind::Regular),
            );
            head = make(&repo.engine, &[head], &tree, &next).await;
            tree = next;
        }
        assert_eq!(by_path(&repo, head, "a", 1).await, [first]);
        assert_eq!(by_path(&repo, head, "a", 5).await, [first]);
        assert_eq!(by_path(&repo, head, "b", 1000).await.len(), 300);
        // A page that ends on a changeset of the path gives where the rest starts.
        let page = history::page(&*repo.engine, &[head], &[], 2, Some(&path("b")))
            .await
            .unwrap();
        assert_eq!(page.changesets.len(), 2);
        let rest = page.rest.unwrap();
        let expected = repo
            .engine
            .history(&[head], &[], 2)
            .await
            .unwrap()
            .rest
            .unwrap();
        assert_eq!(rest, expected);
    });
}

/// A line of changesets from none, each changing the path it is given; their ids, the first
/// first.
async fn line_of(repo: &Repo, paths: &[&str]) -> Vec<ChangesetId> {
    let mut tree = Files::new();
    let mut ids: Vec<ChangesetId> = Vec::new();
    for (n, at) in paths.iter().enumerate() {
        let mut next = tree.clone();
        next.insert(path(at), (format!("{n}\n").into_bytes(), FileKind::Regular));
        let parents: Vec<ChangesetId> = ids.last().copied().into_iter().collect();
        ids.push(make(&repo.engine, &parents, &tree, &next).await);
        tree = next;
    }
    ids
}

#[test]
fn a_page_by_path_gives_the_rest_right_after_its_last_changeset() {
    run(async {
        let repo = Repo::new().await;
        // Read from the head in chunks of 1, 2 and 4 changesets: the one that changes `a` is
        // the first of the third chunk, and one more follows it there.
        let ids = line_of(&repo, &["b", "a", "b", "b", "b"]).await;
        let counting = Counting::new(&*repo.engine);
        let page = history::page(&counting, &[ids[4]], &[], 1, Some(&path("a")))
            .await
            .unwrap();
        let found: Vec<ChangesetId> = page.changesets.iter().map(|decoded| decoded.id).collect();
        assert_eq!(found, [ids[1]]);
        let after = repo.engine.history(&[ids[4]], &[], 4).await.unwrap().rest;
        assert!(after.is_some());
        assert_eq!(page.rest, after);
        // The chunks, each twice the one before, then the range read again as far as it.
        assert_eq!(counting.take().history, [1, 2, 4, 1]);

        // A page that fills at the end of a chunk takes the chunk's rest: no more reading.
        let page = history::page(&counting, &[ids[4]], &[], 1, Some(&path("b")))
            .await
            .unwrap();
        assert_eq!(page.changesets[0].id, ids[4]);
        assert_eq!(
            page.rest,
            repo.engine.history(&[ids[4]], &[], 1).await.unwrap().rest
        );
        assert_eq!(counting.take().history, [1]);
        // The last chunk, where the page ends with the range.
        let page = history::page(&counting, &[ids[2]], &[], 2, Some(&path("b")))
            .await
            .unwrap();
        let found: Vec<ChangesetId> = page.changesets.iter().map(|decoded| decoded.id).collect();
        assert_eq!(found, [ids[2], ids[0]]);
        assert_eq!(page.rest, None);
        assert_eq!(counting.take().history, [2, 4]);
    });
}

#[test]
fn a_page_by_path_looks_at_so_many_changesets_and_no_more() {
    run(async {
        let repo = Repo::new().await;
        let first = line_of(&repo, &["a"]).await[0];
        // More changesets than a page looks at, that change no file, past the one that
        // changes `a`.
        let above = chain(&repo.engine, Some(first), history::MAX_LOOKED + 1).await;
        let head = *above.last().unwrap();
        let counting = Counting::new(&*repo.engine);
        let page = history::page(&counting, &[head], &[], 1, Some(&path("a")))
            .await
            .unwrap();
        assert_eq!(page.changesets.len(), 0);
        // It looked at all but the last of them: the rest starts there.
        assert_eq!(
            page.rest,
            Some(HistoryRange {
                include: vec![above[0]],
                exclude: Vec::new(),
            })
        );
        // Chunks twice as large each time, up to a page of history, and the last one
        // only as large as what is left to look at.
        let mut chunks: Vec<usize> = (0..10).map(|n| 1 << n).collect();
        chunks.extend([1000; 8]);
        chunks.push(977);
        assert_eq!(chunks.iter().sum::<usize>(), history::MAX_LOOKED);
        assert_eq!(counting.take().history, chunks);
        // The next page goes on from there.
        let rest = page.rest.unwrap();
        let page = history::page(&counting, &rest.include, &rest.exclude, 1, Some(&path("a")))
            .await
            .unwrap();
        assert_eq!(page.changesets[0].id, first);
        assert_eq!(page.rest, None);
    });
}

#[test]
fn a_sharded_list_is_read_no_further_than_the_path() {
    run(async {
        let repo = Repo::new().await;
        let root = make(&repo.engine, &[], &BTreeMap::new(), &large()).await;
        let mut next = large();
        next.insert(path("y"), (b"y\n".to_vec(), FileKind::Regular));
        let child = make(&repo.engine, &[root], &large(), &next).await;
        let counting = Counting::new(&*repo.engine);
        for (at, touched, pages) in [
            // In the first page read from just before the path.
            ("many/f0000", true, 1),
            ("many/f1999", true, 1),
            // Past the path at the first change read, and not below it.
            ("man", false, 1),
            ("many/f0500/below", false, 1),
            // Past the path after the 1000 changes before it, in pages of 64.
            ("many/f1", false, 16),
            // After every change: the 2001 changes in pages of 64, and nothing after them.
            ("z", false, 32),
        ] {
            let page = history::page(&counting, &[root], &[], 1, Some(&path(at)))
                .await
                .unwrap();
            assert_eq!(page.changesets.len(), usize::from(touched), "{at}");
            assert_eq!(counting.take().file_changes, pages, "{at}");
        }
        // How many files a changeset changes takes a page of the files that differ per
        // thousand files, and no more.
        let decoded = changesets(&counting, &[root]).await.unwrap();
        assert_eq!(decoded[0].as_ref().unwrap().files.added, 2001);
        assert_eq!(counting.take().changed_files, 3);
        let decoded = changesets(&counting, &[child]).await.unwrap();
        assert_eq!(decoded[0].as_ref().unwrap().files.added, 1);
        assert_eq!(counting.take().changed_files, 1);
    });
}
