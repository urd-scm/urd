//! What a commit records is what the working copy held, by property, in the simulation:
//! random trees and random edits, a commit after each round, and the tree of the head read
//! back through the engine.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use proptest::prelude::*;
use support::{executable, identity, in_sim, init, urd};
use urd_cli::git::IgnoreRules;
use urd_cli::repository::Location;
use urd_cli::{Exit, repo};
use urd_engine::{MAX_LISTING, RepoApi, WorkspaceName};
use urd_env::sim::SimEnv;
use urd_env::{EntryKind, Env, File, Fs, OpenOptions};
use urd_types::changeset::{FileChange, FileChanges, FileChangesBuilder, FileKind};
use urd_types::id::ChangesetId;
use urd_types::path::{Name, RepoPath};
use urd_types::tree::Entry;
use urd_wc::Change;

/// A file of the working copy: what it holds, and its kind. A link holds its target.
type Files = BTreeMap<String, (Vec<u8>, FileKind)>;

/// An edit of the working copy, at a path drawn from a small set so that edits meet.
#[derive(Clone, Debug)]
enum Edit {
    /// Writes a file there, making its parents; what was there and below is removed first.
    Write(String, Vec<u8>, FileKind),
    /// Removes what is there, at any depth.
    Remove(String),
}

fn path() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(vec!["a", "b", "c"]), 1..=3)
        .prop_map(|names| names.join("/"))
}

fn kind() -> impl Strategy<Value = FileKind> {
    prop_oneof![
        3 => Just(FileKind::Regular),
        1 => Just(FileKind::Executable),
        1 => Just(FileKind::Symlink),
    ]
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        3 => (path(), prop::collection::vec(b'a'..=b'd', 0..4), kind())
            .prop_map(|(path, bytes, kind)| Edit::Write(path, bytes, kind)),
        1 => path().prop_map(Edit::Remove),
    ]
}

/// The system path of `path` under `w`.
fn at(w: &Path, path: &str) -> PathBuf {
    path.split('/')
        .fold(w.to_path_buf(), |dir, name| dir.join(name))
}

/// Removes what is at `path`, at any depth, if anything is.
async fn remove_tree(env: &SimEnv, path: &Path) {
    let (fs, path) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || {
        let mut todo = vec![(path, false)];
        while let Some((path, entered)) = todo.pop() {
            match fs.metadata(&path) {
                Err(_) => {}
                Ok(found) if found.kind == EntryKind::Dir => {
                    if entered {
                        fs.remove_dir(&path).unwrap();
                    } else {
                        todo.push((path.clone(), true));
                        for entry in fs.read_dir(&path).unwrap() {
                            todo.push((path.join(&entry.name), false));
                        }
                    }
                }
                Ok(_) => fs.remove_file(&path).unwrap(),
            }
        }
    })
    .await;
}

/// Applies `edit` to the working copy `w`.
async fn apply(env: &SimEnv, w: &Path, edit: &Edit) {
    match edit {
        Edit::Remove(path) => remove_tree(env, &at(w, path)).await,
        Edit::Write(path, bytes, kind) => {
            let full = at(w, path);
            // A file on the way is removed, and what is at the path.
            let names: Vec<&str> = path.split('/').collect();
            for end in 1..names.len() {
                let above = at(w, &names[..end].join("/"));
                let (fs, here) = (env.fs().clone(), above.clone());
                let found = env.blocking(move || fs.metadata(&here)).await;
                if found.is_ok_and(|found| found.kind != EntryKind::Dir) {
                    remove_tree(env, &above).await;
                }
            }
            remove_tree(env, &full).await;
            if *kind == FileKind::Symlink {
                let target = String::from_utf8(bytes.clone()).unwrap();
                let target = if target.is_empty() {
                    "t".to_owned()
                } else {
                    target
                };
                assert!(support::symlink(env, Path::new(&target), &full).await);
            } else {
                support::write(env, &full, bytes).await;
                executable(env, &full, *kind == FileKind::Executable).await;
            }
        }
    }
}

/// The files of the working copy `w`, but its repository.
async fn files(env: &SimEnv, w: &Path) -> Files {
    let (fs, w) = (env.fs().clone(), w.to_path_buf());
    env.blocking(move || {
        let mut found = Files::new();
        let mut todo = vec![String::new()];
        while let Some(dir) = todo.pop() {
            let full = if dir.is_empty() {
                w.clone()
            } else {
                at(&w, &dir)
            };
            for entry in fs.read_dir(&full).unwrap() {
                let name = entry.name.to_str().unwrap().to_owned();
                if dir.is_empty() && name == ".urd" {
                    continue;
                }
                let path = if dir.is_empty() {
                    name
                } else {
                    format!("{dir}/{name}")
                };
                let full = at(&w, &path);
                let meta = fs.metadata(&full).unwrap();
                match meta.kind {
                    EntryKind::Dir => todo.push(path),
                    EntryKind::Symlink => {
                        let target = fs.read_link(&full).unwrap();
                        let target = target.to_str().unwrap().as_bytes().to_vec();
                        found.insert(path, (target, FileKind::Symlink));
                    }
                    _ => {
                        let file = fs.open(&full, &OpenOptions::read_only()).unwrap();
                        let mut bytes = vec![0; usize::try_from(file.len().unwrap()).unwrap()];
                        file.read_exact_at(&mut bytes, 0).unwrap();
                        let kind = if meta.executable == Some(true) {
                            FileKind::Executable
                        } else {
                            FileKind::Regular
                        };
                        found.insert(path, (bytes, kind));
                    }
                }
            }
        }
        found
    })
    .await
}

/// The files of the tree of `head`, read through the engine: every directory, page after
/// page, and every content.
async fn tree<A: RepoApi>(api: &A, head: ChangesetId) -> Files {
    let mut found = Files::new();
    let mut todo: Vec<Option<RepoPath>> = vec![None];
    while let Some(dir) = todo.pop() {
        let mut after: Option<Name> = None;
        loop {
            let listing = api
                .list_dir(head, dir.as_ref(), after.as_ref(), MAX_LISTING)
                .await
                .unwrap();
            for (name, entry) in &listing.entries {
                let path = match &dir {
                    Some(dir) => dir.join(name).unwrap(),
                    None => RepoPath::from(name.clone()),
                };
                match entry {
                    Entry::Dir { .. } => todo.push(Some(path)),
                    Entry::Conflict { .. } => panic!("a conflict at {path}"),
                    Entry::File {
                        content,
                        size,
                        kind,
                    } => {
                        let bytes = api.read_content(*content).await.unwrap().unwrap();
                        assert_eq!(bytes.len() as u64, *size);
                        found.insert(path.as_str().to_owned(), (bytes, *kind));
                    }
                }
            }
            after = listing.entries.last().map(|(name, _)| name.clone());
            if !listing.more {
                break;
            }
        }
    }
    found
}

/// The file changes a commit of `changes` records, by the rule of changesets: a change for
/// each file added or modified, a deletion for each file removed, but for those below a
/// path that becomes a file, which writing that file removes.
fn expected(parents: &[ChangesetId], changes: &[Change]) -> FileChanges {
    let mut builder = FileChangesBuilder::new(parents, |_| {});
    let mut written: Option<RepoPath> = None;
    for change in changes {
        let file_change = match change.now() {
            Some(now) => {
                written = Some(change.path().clone());
                FileChange::Change {
                    content: now.content,
                    size: now.size,
                    kind: now.kind,
                    copy_from: None,
                }
            }
            None if written
                .as_ref()
                .is_some_and(|file| file.is_ancestor_of(change.path())) =>
            {
                continue;
            }
            None => FileChange::Delete,
        };
        builder.push(change.path().clone(), file_change).unwrap();
    }
    builder.finish().unwrap().file_changes
}

/// Runs the rounds `rounds` of edits in a new repository: after each, a status, a commit,
/// and the checks. Returns whether a list of changes was sharded.
async fn rounds(env: SimEnv, rounds: Vec<Vec<Edit>>) -> bool {
    let w = PathBuf::from("/w");
    init(&env, &w).await;
    let location = Location::of_top(w.clone());
    let mut sharded = false;
    for edits in rounds {
        for edit in &edits {
            apply(&env, &w, edit).await;
        }
        // Settled, so that the status after the commit trusts the cache.
        tokio::time::sleep(Duration::from_secs(150)).await;
        let opened = repo::open(&env, &location).await.unwrap();
        let mut warnings = Vec::new();
        let before = repo::scan(
            &env,
            &opened.engine,
            &location,
            &IgnoreRules::urd(),
            &mut warnings,
        )
        .await
        .unwrap();
        opened.local.close().await.unwrap();
        let ran = urd(&env, &w, &identity(), &["commit", "-m", "round"]).await;
        if before.status.changes.is_empty() {
            assert_eq!(ran.exit, Exit::Error, "{ran:?}");
            continue;
        }
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        let opened = repo::open(&env, &location).await.unwrap();
        let head = opened
            .engine
            .workspace(&WorkspaceName::default_workspace())
            .await
            .unwrap()
            .unwrap()
            .head
            .unwrap();
        let made = opened.engine.changesets(&[head]).await.unwrap()[0]
            .clone()
            .unwrap();
        let parents: Vec<ChangesetId> = before.workspace.head.into_iter().collect();
        assert_eq!(made.parents, parents);
        assert_eq!(
            made.file_changes,
            expected(&parents, &before.status.changes)
        );
        sharded |= matches!(made.file_changes, FileChanges::Sharded(_));
        assert_eq!(tree(&opened.engine, head).await, files(&env, &w).await);
        let mut warnings = Vec::new();
        let after = repo::scan(
            &env,
            &opened.engine,
            &location,
            &IgnoreRules::urd(),
            &mut warnings,
        )
        .await
        .unwrap();
        opened.local.close().await.unwrap();
        assert_eq!(after.status.changes, []);
        assert_eq!(after.status.stats.read, 0);
    }
    sharded
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, ..ProptestConfig::default() })]

    #[test]
    fn what_is_committed_is_what_was_there(
        rounds_of_edits in prop::collection::vec(prop::collection::vec(edit(), 1..8), 1..5)
    ) {
        in_sim(|env| rounds(env, rounds_of_edits));
    }
}

/// The name of the file `n` of the large commit: long, so that fewer files fill the list of
/// changes past what one object holds.
fn long_name(n: usize) -> String {
    format!(
        "dir{}/a-file-with-a-long-name-so-that-each-change-is-large-{n:04}",
        n % 7
    )
}

/// Enough files in one commit that the list of changes is sharded, then edits across it.
#[test]
fn a_commit_large_enough_to_shard_its_list_of_changes() {
    let mut first = Vec::new();
    for n in 0..800 {
        first.push(Edit::Write(
            long_name(n),
            format!("{n}").into_bytes(),
            if n % 5 == 0 {
                FileKind::Executable
            } else {
                FileKind::Regular
            },
        ));
    }
    let mut second = Vec::new();
    for n in (0..800).step_by(3) {
        second.push(Edit::Remove(long_name(n)));
    }
    second.push(Edit::Write(
        "dir1".to_owned(),
        b"now a file".to_vec(),
        FileKind::Regular,
    ));
    let sharded = in_sim(|env| rounds(env, vec![first, second]));
    assert!(sharded);
}
