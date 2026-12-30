//! Git's tree id of a changeset, through the interface: the tree git writes for its files
//! and for what it keeps outside Urd's tree; derived on the way with its ancestors'; why a
//! tree has none, as an answer; and a changeset not known, a store that fails and a record
//! that is damaged, as errors of their kinds.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;

use common::{Clock, Repo, changes, changeset, content, default_ws, encoded, put_all, run, write};
use urd_derive::{
    ContentInfo, DeriveError, GitTree, RootTree, What, derived, git_tree_key, info_key,
};
use urd_engine::{Damage, Engine, Error, NoGitTree, Oid, RepoApi};
use urd_git::oid::{Kind, oid};
use urd_git::tree::{self, Entry as GitEntry};
use urd_meta::MemMeta;
use urd_store::{Fault, Faulty, MemObjects, ObjectBackend, ObjectBackendExt};
use urd_types::changeset::{Changeset, FileChange, FileKind};
use urd_types::id::ChangesetId;
use urd_types::object::Object as _;

/// Git's id of the tree of these entries, `(mode, name, id)`, in git's order.
fn git_tree(entries: &[(&str, &[u8], Oid)]) -> Oid {
    let mut entries: Vec<GitEntry<'_>> = entries
        .iter()
        .map(|(mode, name, id)| GitEntry::new(mode.as_bytes(), name, *id).unwrap())
        .collect();
    entries.sort_by(tree::order);
    oid(Kind::Tree, &tree::write(&entries)).unwrap()
}

fn git_of(bytes: &[u8]) -> Oid {
    ContentInfo::of(bytes).1.git.unwrap()
}

/// Creates `made` on the default workspace, at its version.
async fn create<A: RepoApi>(engine: &A, made: &Changeset) -> ChangesetId {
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

fn kind(bytes: &[u8], kind: FileKind) -> FileChange {
    let FileChange::Change {
        content,
        size,
        copy_from,
        ..
    } = write(bytes)
    else {
        unreachable!()
    };
    FileChange::Change {
        content,
        size,
        kind,
        copy_from,
    }
}

#[test]
fn the_git_tree_of_a_known_changeset_is_the_one_git_writes() {
    run(async {
        let repo = Repo::new().await;
        let (a, b, c) = (content(1), content(2), content(3));
        put_all(&repo.engine, &[a.clone(), b.clone(), c.clone()]).await;
        // Git sorts the directory `a` as `a/`, after `a-b` and `a.b`.
        let first = changeset(
            &[],
            changes([
                ("a-b", write(&a)),
                ("a.b", kind(&b, FileKind::Executable)),
                ("a/l", kind(&c, FileKind::Symlink)),
            ]),
            1,
        );
        let first = create(&repo.engine, &first).await;
        let inner = git_tree(&[("120000", b"l", git_of(&c))]);
        let expected = git_tree(&[
            ("100644", b"a-b", git_of(&a)),
            ("100755", b"a.b", git_of(&b)),
            ("40000", b"a", inner),
        ]);
        assert_eq!(repo.engine.git_tree(first).await.unwrap(), Ok(expected));
    });
}

#[test]
fn asking_derives_the_git_trees_of_the_ancestors_on_the_way() {
    run(async {
        let repo = Repo::new().await;
        let files: Vec<Vec<u8>> = (0..4).map(content).collect();
        put_all(&repo.engine, &files).await;
        let mut ids = Vec::new();
        let mut parents = Vec::new();
        for (i, bytes) in files.iter().enumerate() {
            let made = changeset(
                &parents,
                changes([(format!("d{i}/f").as_str(), write(bytes))]),
                i64::try_from(i).unwrap(),
            );
            let id = create(&repo.engine, &made).await;
            parents = vec![id];
            ids.push(id);
        }
        for id in &ids {
            assert_eq!(
                derived::<GitTree, _>(&repo.objects, *id).await.unwrap(),
                None
            );
        }
        let last = repo.engine.git_tree(*ids.last().unwrap()).await.unwrap();
        let dir = |i: usize| git_tree(&[("100644", b"f", git_of(&files[i]))]);
        let names: Vec<String> = (0..4).map(|i| format!("d{i}")).collect();
        let entries: Vec<(&str, &[u8], Oid)> = names
            .iter()
            .enumerate()
            .map(|(i, name)| ("40000", name.as_bytes(), dir(i)))
            .collect();
        assert_eq!(last, Ok(git_tree(&entries)));
        for id in &ids {
            let value = derived::<GitTree, _>(&repo.objects, *id).await.unwrap();
            assert!(value.is_some_and(|value| value.id.is_ok()));
        }
    });
}

#[test]
fn what_is_kept_outside_urds_tree_is_in_git_s_tree() {
    run(async {
        let repo = Repo::new().await;
        let a = content(1);
        put_all(&repo.engine, std::slice::from_ref(&a)).await;
        let submodule = Oid::from_hex(b"0123456789abcdef0123456789abcdef01234567").unwrap();
        let mut made = changeset(&[], changes([("a", write(&a))]), 1);
        // A submodule at `s`, as an import writes it.
        made.extra = BTreeMap::from([(
            "import.git.outside".to_owned(),
            urd_types::cbor::encode(&urd_types::cbor::Value::Array(vec![
                urd_types::cbor::Value::Map(vec![
                    (0, urd_types::cbor::Value::Bytes(b"s".to_vec())),
                    (1, urd_types::cbor::Value::Text("160000".to_owned())),
                    (
                        2,
                        urd_types::cbor::Value::Bytes(submodule.as_bytes().to_vec()),
                    ),
                ]),
            ]))
            .unwrap(),
        )]);
        let id = create(&repo.engine, &made).await;
        let expected = git_tree(&[("100644", b"a", git_of(&a)), ("160000", b"s", submodule)]);
        assert_eq!(repo.engine.git_tree(id).await.unwrap(), Ok(expected));
    });
}

#[test]
fn contents_without_a_git_blob_id_are_an_answer() {
    run(async {
        let repo = Repo::new().await;
        let bytes = content(1);
        let id = repo.objects.put_content(bytes.clone()).await.unwrap();
        // No object of git can hold a known collision attack: the info says so by hand.
        let info = ContentInfo {
            size: bytes.len() as u64,
            git: None,
        };
        repo.objects
            .set_record(info_key(id), info.to_bytes())
            .await
            .unwrap();
        let made = create(
            &repo.engine,
            &changeset(&[], changes([("d/f", write(&bytes))]), 1),
        )
        .await;
        assert_eq!(
            repo.engine.git_tree(made).await.unwrap(),
            Err(NoGitTree::NoBlobId {
                path: common::path("d/f"),
                content: id,
            })
        );
    });
}

#[test]
fn a_changeset_not_known_is_unknown() {
    run(async {
        let repo = Repo::new().await;
        let (_, unknown) = encoded(&changeset(&[], changes([]), 7));
        let answer = repo.engine.git_tree(unknown).await;
        assert!(
            matches!(answer, Err(Error::Unknown(id)) if id == unknown),
            "{answer:?}"
        );
    });
}

#[test]
fn a_store_that_fails_is_a_failure_and_a_damaged_record_is_damage() {
    run(async {
        let objects = Faulty::new(MemObjects::new());
        let (engine, _) = Engine::init(Clock::new(), objects.clone(), MemMeta::new())
            .await
            .unwrap();
        let a = content(1);
        put_all(&engine, std::slice::from_ref(&a)).await;
        let made = create(&engine, &changeset(&[], changes([("d/f", write(&a))]), 1)).await;

        // Each call of the derivation fails in turn: a failure, worth a retry.
        let mut failures = 0;
        for n in 0.. {
            objects.heal();
            objects.fail_nth(n, Fault::Before);
            match engine.git_tree(made).await {
                Err(error) => {
                    assert!(error.is_retry(), "{error:?}");
                    failures += 1;
                }
                Ok(answer) => {
                    assert!(answer.is_ok());
                    break;
                }
            }
        }
        assert!(failures > 3, "{failures}");
        objects.heal();

        // The record of the root's git id, damaged: damage, naming the record.
        let made = create(&engine, &changeset(&[made], changes([("e", write(&a))]), 2)).await;
        let RootTree(root) = derived::<RootTree, _>(objects.inner(), made)
            .await
            .unwrap()
            .unwrap();
        objects
            .inner()
            .set_record(git_tree_key(root), vec![1, 2, 3])
            .await
            .unwrap();
        let answer = engine.git_tree(made).await;
        let Err(Error::Damaged(damage)) = answer else {
            panic!("{answer:?}")
        };
        assert!(
            matches!(
                *damage,
                Damage::Derived(DeriveError::Damaged { what: What::GitTreeRecord, id, .. })
                    if id == root.hash()
            ),
            "{damage:?}"
        );
    });
}
