//! A changeset decoded counts the files it changes, and history by path finds the
//! changesets that change a path, whether their changes are inline or sharded: a changeset
//! of thousands of files keeps its list of changes in nodes of its own, read in pages.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

mod common;

use std::collections::BTreeMap;

use common::{Files, Repo, make, path, run, sharded};
use urd_engine::RepoApi;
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
