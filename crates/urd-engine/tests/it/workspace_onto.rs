//! The ref a workspace works toward: given at its making, kept through the moves of its
//! head, read with it and in its lists; absent from a record written before it was kept,
//! which reads as none; and set again as one move of the workspace's log, told once, on the
//! condition of the version read.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use common::rules::check_rules;
use common::{EPOCH_MILLIS, MemEngine, Repo, changeset, encoded, run, ws};
use urd_engine::state::{
    Cause, Move, StateError, StateProblem, WorkspaceRecord, decode_workspace, encode_workspace,
};
use urd_engine::{Error, LogEntry, RefName, RepoApi, Workspace, WorkspaceName};
use urd_types::Hash;
use urd_types::id::ChangesetId;

fn reference(name: &str) -> RefName {
    RefName::new(name).unwrap()
}

fn id(byte: u8) -> ChangesetId {
    ChangesetId::from_hash(Hash::from_bytes([byte; 32]))
}

/// The bytes of a CBOR byte string of 32 bytes `byte`.
fn id_bytes(byte: u8) -> Vec<u8> {
    [&[0x58, 0x20][..], &[byte; 32]].concat()
}

/// A changeset on `parent`, made known; its id.
async fn known(engine: &MemEngine, parent: Option<ChangesetId>, millis: i64) -> ChangesetId {
    let made = changeset(
        &parent.into_iter().collect::<Vec<_>>(),
        BTreeMap::new(),
        millis,
    );
    let (bytes, id) = encoded(&made);
    engine.put_changesets(vec![bytes]).await.unwrap();
    id
}

/// The whole log of `name`, newest first.
async fn whole_log(engine: &MemEngine, name: &WorkspaceName) -> Vec<LogEntry> {
    let mut entries = Vec::new();
    let mut before = None;
    loop {
        let page = engine.workspace_log(name, before, 10).await.unwrap();
        entries.extend(page.entries.iter().cloned());
        if !page.more {
            return entries;
        }
        before = page.entries.last().map(|entry| entry.version);
    }
}

#[test]
fn a_workspace_made_with_a_ref_keeps_it_through_the_moves_of_its_head() {
    run(async {
        let repo = Repo::new().await;
        let base = known(&repo.engine, None, EPOCH_MILLIS).await;
        let ada = repo.engine.clone().acting_for("ada");
        let release = reference("release/1.0");

        let made = ada
            .make_workspace(&ws("w"), Some(base), Some(&release))
            .await
            .unwrap();
        assert_eq!(made.onto, Some(release.clone()));
        assert_eq!((made.head, made.base), (Some(base), Some(base)));
        assert_eq!(
            ada.workspace_info(&ws("w")).await.unwrap(),
            Some(made.clone())
        );
        // In the lists, all and the owner's.
        for owner in [None, Some("ada")] {
            let page = ada.workspaces(owner, None, 10).await.unwrap();
            let (_, listed) = page
                .workspaces
                .iter()
                .find(|(name, _)| *name == ws("w"))
                .unwrap();
            assert_eq!(listed.onto, Some(release.clone()), "{owner:?}");
        }
        // The making's entry is the log's first, as for any workspace.
        let log = whole_log(&ada, &ws("w")).await;
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].moved.cause, Cause::Made);

        // A commit, then a restore, move the head and keep the ref.
        let next = changeset(&[base], BTreeMap::new(), EPOCH_MILLIS + 1);
        let (bytes, next) = encoded(&next);
        let created = ada
            .create_changesets(&ws("w"), vec![bytes], made.version)
            .await
            .unwrap();
        assert_eq!(created.head, next);
        let info = ada.workspace_info(&ws("w")).await.unwrap().unwrap();
        assert_eq!(info.onto, Some(release.clone()));
        let restored = ada
            .restore_workspace(&ws("w"), made.version, created.version)
            .await
            .unwrap();
        assert_eq!(restored.head, Some(base));
        assert_eq!(restored.onto, Some(release.clone()));

        // Made without one: none.
        let plain = ada
            .make_workspace(&ws("plain"), Some(base), None)
            .await
            .unwrap();
        assert_eq!(plain.onto, None);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_record_written_before_the_ref_was_kept_reads_as_none() {
    // `{0: head, 1: "ada"}`: what a workspace made before holds.
    let old = [
        &[0xa2, 0x00][..],
        &id_bytes(7),
        &[0x01, 0x63, b'a', b'd', b'a'],
    ]
    .concat();
    let read = decode_workspace(b"ws/a", &old).unwrap();
    assert_eq!(read.onto, None);
    assert_eq!(read.head, Some(id(7)));
    assert_eq!(encode_workspace(&read), old);

    // The ref is the text at key 5, after the times.
    let record = WorkspaceRecord {
        head: Some(id(7)),
        moved: Some(0),
        onto: Some(reference("release")),
        ..WorkspaceRecord::default()
    };
    let bytes = [
        &[0xa3, 0x00][..],
        &id_bytes(7),
        &[0x04, 0x00, 0x05, 0x67],
        b"release",
    ]
    .concat();
    assert_eq!(encode_workspace(&record), bytes);
    assert_eq!(decode_workspace(b"ws/a", &bytes), Ok(record));

    // A key 5 that is not a ref's name, or not a text, is not a workspace's.
    let problem = |bytes: &[u8]| {
        decode_workspace(b"ws/a", bytes)
            .err()
            .map(|error: StateError| error.problem)
    };
    assert_eq!(
        problem(&[0xa1, 0x05, 0x63, b'A', b'/', b'b']),
        Some(StateProblem::Malformed(5))
    );
    assert_eq!(
        problem(&[0xa1, 0x05, 0x01]),
        Some(StateProblem::Malformed(5))
    );
}

#[test]
fn setting_the_ref_is_one_move_of_the_log_told_once_on_the_version_read() {
    run(async {
        let repo = Repo::new().await;
        let told = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&told);
        let engine =
            repo.engine
                .clone()
                .on_workspace_move(move |name: &WorkspaceName, entry: &LogEntry| {
                    kept.lock().unwrap().push((name.clone(), entry.clone()));
                });
        let base = known(&engine, None, EPOCH_MILLIS).await;
        let ada = engine.clone().acting_for("ada");
        let made = ada
            .make_workspace(&ws("w"), Some(base), None)
            .await
            .unwrap();
        assert_eq!(made.onto, None);
        told.lock().unwrap().clear();

        // Set by another than the owner: the engine checks no owner, a server does.
        let release = reference("release");
        repo.clock.set(EPOCH_MILLIS + 9);
        let bob = engine.clone().acting_for("bob");
        let set = bob
            .set_workspace_onto(&ws("w"), Some(&release), made.version)
            .await
            .unwrap();
        assert_eq!(set.onto, Some(release.clone()));
        assert!(set.version > made.version);
        // The head, the owner, the base and the times are as they were: the head did not
        // move.
        assert_eq!(
            (set.head, &set.owner, set.base, set.made, set.moved),
            (made.head, &made.owner, made.base, made.made, made.moved)
        );
        assert_eq!(
            ada.workspace_info(&ws("w")).await.unwrap(),
            Some(set.clone())
        );
        let entry = LogEntry {
            version: set.version,
            moved: Move {
                before: Some(base),
                after: Some(base),
                millis: EPOCH_MILLIS + 9,
                cause: Cause::Retargeted,
                by: Some("bob".to_owned()),
                previous: Some(made.version),
            },
        };
        let log = whole_log(&ada, &ws("w")).await;
        assert_eq!(log.len(), 2);
        assert_eq!(log[0], entry);
        assert_eq!(*told.lock().unwrap(), [(ws("w"), entry)]);

        // The same ref again changes nothing: no entry, the same version.
        let again = ada
            .set_workspace_onto(&ws("w"), Some(&release), set.version)
            .await
            .unwrap();
        assert_eq!(again, set);
        assert_eq!(whole_log(&ada, &ws("w")).await.len(), 2);
        assert_eq!(told.lock().unwrap().len(), 1);

        // On a version no longer current: the lost race, and nothing changes.
        let main = reference("main");
        match ada
            .set_workspace_onto(&ws("w"), Some(&main), made.version)
            .await
        {
            Err(Error::Moved { now }) => assert_eq!(
                now,
                Some(Workspace {
                    head: Some(base),
                    version: set.version,
                })
            ),
            other => panic!("not a lost race: {other:?}"),
        }
        assert_eq!(
            ada.workspace_info(&ws("w")).await.unwrap().unwrap().onto,
            Some(release.clone())
        );
        // Of no workspace: the lost race, with none.
        match ada.set_workspace_onto(&ws("none"), Some(&main), 1).await {
            Err(Error::Moved { now: None }) => {}
            other => panic!("not a lost race: {other:?}"),
        }

        // Taken away: none again, one more move.
        let cleared = ada
            .set_workspace_onto(&ws("w"), None, set.version)
            .await
            .unwrap();
        assert_eq!(cleared.onto, None);
        assert!(cleared.version > set.version);
        let log = whole_log(&ada, &ws("w")).await;
        assert_eq!(log.len(), 3);
        assert_eq!(log[0].moved.cause, Cause::Retargeted);
        assert_eq!(log[0].moved.previous, Some(set.version));
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}
