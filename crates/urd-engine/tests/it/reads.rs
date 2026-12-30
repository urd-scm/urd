//! The reads that show what was created: changesets, entries and listings.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;

use common::{
    MemEngine, Repo, build_changes, changes, changeset, content, default_ws, encoded, path,
    put_all, refusal, run, write,
};
use urd_engine::{Error, Listing, MAX_ITEMS, MAX_LISTING, Refusal, RepoApi};
use urd_store::ObjectBackend;
use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::Name;
use urd_types::tree::Entry;

fn name(text: &str) -> Name {
    Name::new(text).unwrap()
}

fn file(bytes: &[u8]) -> Entry {
    Entry::File {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
    }
}

/// A repository at a changeset that writes `files`, each path holding its own name as
/// contents.
async fn at(files: &[&str]) -> (Repo, ChangesetId) {
    let repo = Repo::new().await;
    let contents: Vec<_> = files.iter().map(|p| p.as_bytes().to_vec()).collect();
    put_all(&repo.engine, &contents).await;
    let changes = changes(files.iter().map(|p| (*p, write(p.as_bytes()))));
    let (file_changes, nodes) = build_changes(&[], &changes);
    for chunk in nodes.chunks(1_000) {
        let chunk = chunk.iter().map(|node| node.bytes.clone()).collect();
        repo.engine.put_change_lists(chunk).await.unwrap();
    }
    let mut first = changeset(&[], BTreeMap::new(), 1);
    first.file_changes = file_changes;
    let created = repo
        .engine
        .create_changesets(&default_ws(), vec![first.to_bytes()], 1)
        .await
        .unwrap();
    (repo, created.head)
}

async fn list(
    engine: &MemEngine,
    at: ChangesetId,
    dir: Option<&str>,
    after: Option<&str>,
    limit: usize,
) -> Listing {
    let dir = dir.map(path);
    let after = after.map(name);
    engine
        .list_dir(at, dir.as_ref(), after.as_ref(), limit)
        .await
        .unwrap()
}

fn names(listing: &Listing) -> Vec<&str> {
    listing.entries.iter().map(|(n, _)| n.as_str()).collect()
}

#[test]
fn changesets_are_given_in_order_and_none_for_unknown_ones() {
    run(async {
        let (repo, head) = at(&["f"]).await;
        let stranger = ChangesetId::from_hash(Hash::from_bytes([9; 32]));
        // Stored, never made known.
        let stored = changeset(&[], BTreeMap::new(), 7);
        let (bytes, stored_id) = encoded(&stored);
        repo.objects
            .put(ObjectType::Changeset, stored_id.hash(), bytes)
            .await
            .unwrap();
        let found = repo
            .engine
            .changesets(&[stranger, head, stored_id, head])
            .await
            .unwrap();
        let first = changeset(&[], [(path("f"), write(b"f"))].into(), 1);
        assert_eq!(found, [None, Some(first.clone()), None, Some(first)]);
        assert_eq!(repo.engine.changesets(&[]).await.unwrap(), []);
    });
}

#[test]
fn changesets_take_at_most_1024_ids() {
    run(async {
        let (repo, head) = at(&["f"]).await;
        let found = repo
            .engine
            .changesets(&vec![head; MAX_ITEMS])
            .await
            .unwrap();
        assert_eq!(found.len(), 1024);
        let result = repo.engine.changesets(&vec![head; MAX_ITEMS + 1]).await;
        assert_eq!(
            refusal(result),
            Refusal::TooManyItems {
                count: 1025,
                max: 1024
            }
        );
    });
}

#[test]
fn an_entry_is_a_file_a_directory_or_none() {
    run(async {
        let (repo, head) = at(&["a/b/c", "a/d", "e"]).await;
        let entry = |p: &str| {
            let engine = repo.engine.clone();
            let p = path(p);
            async move { engine.entry(head, &p).await.unwrap() }
        };
        assert_eq!(entry("a/b/c").await, Some(file(b"a/b/c")));
        assert_eq!(entry("e").await, Some(file(b"e")));
        assert!(matches!(entry("a/b").await, Some(Entry::Dir { .. })));
        assert!(matches!(entry("a").await, Some(Entry::Dir { .. })));
        for missing in ["x", "a/x", "a/b/c/d", "e/f", "a/b/x/y"] {
            assert_eq!(entry(missing).await, None, "{missing}");
        }
    });
}

#[test]
fn a_read_at_an_unknown_changeset_is_an_error() {
    run(async {
        let (repo, _) = at(&["f"]).await;
        let stranger = ChangesetId::from_hash(Hash::from_bytes([9; 32]));
        let entry = repo.engine.entry(stranger, &path("f")).await;
        assert!(matches!(entry, Err(Error::Unknown(id)) if id == stranger));
        let listing = repo.engine.list_dir(stranger, None, None, 10).await;
        assert!(matches!(listing, Err(Error::Unknown(id)) if id == stranger));
        assert_eq!(
            listing.unwrap_err().to_string(),
            format!("changeset {stranger} is not known")
        );
    });
}

#[test]
fn a_listing_gives_the_entries_of_a_directory_in_order() {
    run(async {
        let (repo, head) = at(&["a/b/c", "a/d", "e", "f"]).await;
        let root = list(&repo.engine, head, None, None, 100).await;
        assert_eq!(names(&root), ["a", "e", "f"]);
        assert!(!root.more);
        assert_eq!(root.entries[1].1, file(b"e"));
        assert!(matches!(root.entries[0].1, Entry::Dir { .. }));

        let a = list(&repo.engine, head, Some("a"), None, 100).await;
        assert_eq!(names(&a), ["b", "d"]);
        assert_eq!(a.entries[1].1, file(b"a/d"));

        // A file, a missing path, a path below a file: empty.
        for nothing in ["e", "x", "e/x", "a/b/c"] {
            assert_eq!(
                list(&repo.engine, head, Some(nothing), None, 100).await,
                Listing::default(),
                "{nothing}"
            );
        }
    });
}

#[test]
fn a_listing_starts_after_a_name_and_stops_at_its_limit() {
    run(async {
        let (repo, head) = at(&["a", "b", "c", "d"]).await;
        let page = list(&repo.engine, head, None, Some("a"), 2).await;
        assert_eq!(names(&page), ["b", "c"]);
        assert!(page.more);
        let page = list(&repo.engine, head, None, Some("c"), 2).await;
        assert_eq!(names(&page), ["d"]);
        assert!(!page.more);
        // A name between two entries, before them all, after them all.
        let page = list(&repo.engine, head, None, Some("bb"), 10).await;
        assert_eq!(names(&page), ["c", "d"]);
        let page = list(&repo.engine, head, None, Some("0"), 10).await;
        assert_eq!(names(&page), ["a", "b", "c", "d"]);
        let page = list(&repo.engine, head, None, Some("z"), 10).await;
        assert_eq!(page, Listing::default());
        // A limit of exactly what is left: no more.
        let page = list(&repo.engine, head, None, None, 4).await;
        assert_eq!(names(&page), ["a", "b", "c", "d"]);
        assert!(!page.more);
        // A limit of 0 says whether there is anything.
        let page = list(&repo.engine, head, None, None, 0).await;
        assert_eq!(page.entries, []);
        assert!(page.more);
    });
}

#[test]
fn a_large_directory_read_in_pages_gives_every_entry_once() {
    run(async {
        let files: Vec<String> = (0..2500).map(|i| format!("big/f{i:05}")).collect();
        let refs: Vec<&str> = files.iter().map(String::as_str).collect();
        let (repo, head) = at(&refs).await;
        let whole = list(&repo.engine, head, Some("big"), None, usize::MAX).await;
        // Cut to the largest listing.
        assert_eq!(whole.entries.len(), MAX_LISTING);
        assert!(whole.more);
        assert_eq!(MAX_LISTING, 1000);

        let mut seen = Vec::new();
        let mut after: Option<String> = None;
        for page_size in [7, 1000, 333, 1, 999, 5000].into_iter().cycle() {
            let page = list(&repo.engine, head, Some("big"), after.as_deref(), page_size).await;
            seen.extend(names(&page).iter().map(|n| (*n).to_owned()));
            if !page.more {
                break;
            }
            after = seen.last().cloned();
        }
        let expected: Vec<_> = (0..2500).map(|i| format!("f{i:05}")).collect();
        assert_eq!(seen, expected);
        let first = list(&repo.engine, head, Some("big"), None, 1000).await;
        assert_eq!(first.entries[999].1, file(files[999].as_bytes()));
    });
}

/// The id of the directory `dir` in the tree of `at`.
async fn tree_of(engine: &MemEngine, at: ChangesetId, dir: &str) -> TreeId {
    match engine.entry(at, &path(dir)).await.unwrap() {
        Some(Entry::Dir { tree, .. }) => tree,
        other => panic!("{dir} is no directory: {other:?}"),
    }
}

#[test]
fn a_tree_listed_by_its_id_gives_what_its_directory_gives() {
    run(async {
        let mut files = vec!["a/b/c", "a/b/d", "a/e", "a/f/g", "h"];
        let many: Vec<String> = (0..2500).map(|i| format!("big/f{i:05}")).collect();
        files.extend(many.iter().map(String::as_str));
        let (repo, head) = at(&files).await;
        for dir in ["a", "a/b", "a/f", "big"] {
            let tree = tree_of(&repo.engine, head, dir).await;
            for (after, limit) in [
                (None, 100),
                (None, 1),
                (Some("b"), 100),
                (Some("f00999"), MAX_LISTING),
                (None, MAX_LISTING + 5),
                (Some("zzz"), 10),
            ] {
                let by_path = list(&repo.engine, head, Some(dir), after, limit).await;
                let by_id = repo
                    .engine
                    .list_tree(tree, after.map(name).as_ref(), limit)
                    .await
                    .unwrap();
                assert_eq!(by_id, by_path, "{dir} after {after:?}, {limit}");
            }
        }
    });
}

#[test]
fn the_tree_of_a_changeset_is_its_top_directory_listed_by_its_id() {
    run(async {
        let (repo, head) = at(&["a/b/c", "a/d", "e", "f"]).await;
        let root = repo.engine.root_tree(head).await.unwrap();
        for (after, limit) in [(None, 100), (Some("a"), 1), (Some("f"), 10)] {
            let by_path = list(&repo.engine, head, None, after, limit).await;
            let by_id = repo
                .engine
                .list_tree(root, after.map(name).as_ref(), limit)
                .await
                .unwrap();
            assert_eq!(by_id, by_path, "after {after:?}, {limit}");
        }
        // The same tree, the same id: a changeset that changes nothing below `a` keeps its
        // directory, and the top that holds it changes.
        let a = tree_of(&repo.engine, head, "a").await;
        put_all(&repo.engine, &[b"g".to_vec()]).await;
        let next = changeset(&[head], changes([("g", write(b"g"))]), 2);
        let version = repo
            .engine
            .workspace(&default_ws())
            .await
            .unwrap()
            .unwrap()
            .version;
        let created = repo
            .engine
            .create_changesets(&default_ws(), vec![next.to_bytes()], version)
            .await
            .unwrap();
        assert_eq!(tree_of(&repo.engine, created.head, "a").await, a);
        assert_ne!(repo.engine.root_tree(created.head).await.unwrap(), root);
        assert_eq!(repo.engine.root_tree(head).await.unwrap(), root);
    });
}

#[test]
fn the_tree_of_an_unknown_changeset_is_an_error() {
    run(async {
        let (repo, _) = at(&["f"]).await;
        let stranger = ChangesetId::from_hash(Hash::from_bytes([9; 32]));
        let found = repo.engine.root_tree(stranger).await;
        assert!(matches!(found, Err(Error::Unknown(id)) if id == stranger));
    });
}

#[test]
fn a_tree_the_repository_lacks_is_refused() {
    run(async {
        let (repo, _) = at(&["a/b"]).await;
        let stranger = TreeId::from_hash(Hash::from_bytes([9; 32]));
        let listed = repo.engine.list_tree(stranger, None, 10).await;
        assert_eq!(refusal(listed), Refusal::UnknownTree { tree: stranger });
    });
}

#[test]
fn contents_read_back_and_none_when_missing() {
    run(async {
        let (repo, _) = at(&["f"]).await;
        assert_eq!(
            repo.engine.read_content(ContentId::of(b"f")).await.unwrap(),
            Some(b"f".to_vec())
        );
        assert_eq!(
            repo.engine
                .read_content(ContentId::of(&content(1)))
                .await
                .unwrap(),
            None
        );
    });
}
