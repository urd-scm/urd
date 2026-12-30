//! The cache of git's ids an engine holds: the answers of git's tree are the same whatever
//! the cache holds (an engine's own, one too small to hold anything, a new engine for each
//! question), and git's; the cache is shared by the engine's clones, learns as it answers,
//! and holds at most its bound.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};

use common::{Clock, MemEngine, changeset, content, encoded, put_all, run, write};
use urd_derive::ContentInfo;
use urd_engine::{Engine, GIT_CACHE_BYTES, GitIdCache, Oid, RepoApi};
use urd_git::oid::{Kind, oid};
use urd_git::tree::{self, Entry as GitEntry};
use urd_meta::MemMeta;
use urd_store::MemObjects;
use urd_types::changeset::FileChange;
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;

/// Git's tree of `files`, each a regular file: built here with `urd-git`.
fn git_tree(files: &BTreeMap<String, Vec<u8>>) -> Oid {
    fn dir(files: &BTreeMap<String, Vec<u8>>, prefix: &str) -> Oid {
        let mut listed: Vec<(&str, Vec<u8>, Oid)> = Vec::new();
        let mut inner: BTreeSet<String> = BTreeSet::new();
        for (path, bytes) in files.range(prefix.to_owned()..) {
            let Some(rest) = path.strip_prefix(prefix) else {
                break;
            };
            match rest.split_once('/') {
                None => listed.push((
                    "100644",
                    rest.as_bytes().to_vec(),
                    ContentInfo::of(bytes).1.git.unwrap(),
                )),
                Some((name, _)) => {
                    inner.insert(name.to_owned());
                }
            }
        }
        for name in &inner {
            let id = dir(files, &format!("{prefix}{name}/"));
            listed.push(("40000", name.as_bytes().to_vec(), id));
        }
        let mut entries: Vec<GitEntry<'_>> = listed
            .iter()
            .map(|(mode, name, id)| GitEntry::new(mode.as_bytes(), name, *id).unwrap())
            .collect();
        entries.sort_by(tree::order);
        oid(Kind::Tree, &tree::write(&entries)).unwrap()
    }
    dir(files, "")
}

/// A line of 40 changesets, made known through `engine`: each writes a few files, now and
/// then deletes one; their ids, and git's tree of each.
async fn line<A: RepoApi>(engine: &A) -> Vec<(ChangesetId, Oid)> {
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut made = Vec::new();
    let mut parents: Vec<ChangesetId> = Vec::new();
    for n in 0..40_u64 {
        let mut changes: BTreeMap<RepoPath, FileChange> = BTreeMap::new();
        for k in 0..=(n % 3) {
            let at = format!("d{}/e{}/f{}", (n + k) % 3, (n * 7 + k) % 4, (n + 3 * k) % 9);
            let bytes = content(n * 10 + k);
            put_all(engine, std::slice::from_ref(&bytes)).await;
            changes.insert(RepoPath::new(&at).unwrap(), write(&bytes));
            files.insert(at, bytes);
        }
        if n % 5 == 4 {
            let gone = files
                .keys()
                .find(|path| !changes.contains_key(&RepoPath::new(path.as_str()).unwrap()))
                .cloned()
                .unwrap();
            files.remove(&gone);
            changes.insert(RepoPath::new(&gone).unwrap(), FileChange::Delete);
        }
        let (bytes, id) = encoded(&changeset(&parents, changes, i64::try_from(n).unwrap()));
        engine.put_changesets(vec![bytes]).await.unwrap();
        made.push((id, git_tree(&files)));
        parents = vec![id];
    }
    made
}

async fn engine_with(objects: &MemObjects, meta: &MemMeta) -> MemEngine {
    Engine::init(Clock::new(), objects.clone(), meta.clone())
        .await
        .unwrap()
        .0
}

#[test]
fn the_answers_are_the_same_whatever_the_cache_holds_and_git_s() {
    run(async {
        // The engine's own cache, asked in order.
        let (objects, meta) = (MemObjects::new(), MemMeta::new());
        let engine = engine_with(&objects, &meta).await;
        let made = line(&engine).await;
        for &(id, tree) in &made {
            assert_eq!(engine.git_tree(id).await.unwrap(), Ok(tree));
        }
        let counts = objects.counts();

        // A cache too small to hold anything, asked at the last changeset first.
        let (objects, meta) = (MemObjects::new(), MemMeta::new());
        let cache = GitIdCache::new(0);
        let engine = engine_with(&objects, &meta)
            .await
            .with_git_cache(cache.clone());
        let made_again = line(&engine).await;
        assert_eq!(made_again, made);
        let (last, last_tree) = *made.last().unwrap();
        assert_eq!(engine.git_tree(last).await.unwrap(), Ok(last_tree));
        for &(id, tree) in &made {
            assert_eq!(engine.git_tree(id).await.unwrap(), Ok(tree));
        }
        assert!(cache.is_empty());
        assert_eq!(objects.counts(), counts, "the same objects and records");

        // A new engine for each question.
        let (objects, meta) = (MemObjects::new(), MemMeta::new());
        line(&engine_with(&objects, &meta).await).await;
        for &(id, tree) in &made {
            let engine = Engine::open(Clock::new(), objects.clone(), meta.clone())
                .await
                .unwrap();
            assert_eq!(engine.git_tree(id).await.unwrap(), Ok(tree));
        }
        assert_eq!(objects.counts(), counts, "the same objects and records");
    });
}

#[test]
fn the_cache_is_shared_by_clones_learns_as_it_answers_and_holds_its_bound() {
    run(async {
        let (objects, meta) = (MemObjects::new(), MemMeta::new());
        let bound = 64 << 10;
        let cache = GitIdCache::new(bound);
        let engine = engine_with(&objects, &meta)
            .await
            .with_git_cache(cache.clone());
        let made = line(&engine).await;
        assert!(cache.is_empty(), "nothing asked yet");
        let clone = engine.clone();
        let (first, _) = made[0];
        clone.git_tree(first).await.unwrap().unwrap();
        // Its one file, and its three directories.
        assert_eq!(cache.len(), 1 + 3);
        assert_eq!(
            cache.blob(urd_types::id::ContentId::of(&content(0))),
            Some(ContentInfo::of(&content(0)).1.git.unwrap())
        );
        for &(id, tree) in &made {
            assert_eq!(engine.git_tree(id).await.unwrap(), Ok(tree));
            assert!(cache.bytes() <= bound, "{} bytes", cache.bytes());
        }
        assert!(cache.len() > 40);
        // The default bound.
        let default = GitIdCache::new(GIT_CACHE_BYTES);
        assert_eq!(default.bound(), 64 << 20);
        assert!(default.capacity() > 1_000_000);
    });
}
