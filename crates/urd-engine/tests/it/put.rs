//! Changesets made known without moving a head: the checks of a creation, in its order,
//! and nothing moved.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;

use common::rules::check_rules;
use common::{
    Repo, changes, changeset, content, default_ws, encoded, refusal, refused, run, write,
};
use urd_engine::{ChangesetRefusal, Created, Found, MAX_BATCH, Refusal, RepoApi, Workspace};
use urd_types::id::{ChangesetId, ContentId, IdPrefix};
use urd_types::object::Object;

#[test]
fn a_put_makes_changesets_known_and_moves_nothing() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        engine
            .put_contents(vec![content(1), content(2)])
            .await
            .unwrap();
        let a = changeset(&[], changes([("f", write(&content(1)))]), 1);
        let (a_bytes, a_id) = encoded(&a);
        let b = changeset(&[a_id], changes([("g/h", write(&content(2)))]), 2);
        let (b_bytes, b_id) = encoded(&b);
        let ids = engine
            .put_changesets(vec![a_bytes, b_bytes.clone()])
            .await
            .unwrap();
        assert_eq!(ids, [a_id, b_id]);
        // No head moved, and no workspace was made.
        let before = Workspace {
            head: None,
            version: 1,
        };
        assert_eq!(engine.workspace(&default_ws()).await.unwrap(), Some(before));
        // Known: read, found by a prefix, in history, with their trees.
        assert_eq!(
            engine.changesets(&[a_id, b_id]).await.unwrap(),
            [Some(a), Some(b)]
        );
        let prefix: IdPrefix = b_id.to_string()[..12].parse().unwrap();
        assert_eq!(
            engine.find_changesets(&prefix).await.unwrap(),
            Found::One(b_id)
        );
        assert!(engine.is_ancestor(a_id, b_id).await.unwrap());
        let entry = engine
            .entry(b_id, &common::path("f"))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(entry, urd_types::tree::Entry::File { .. }));
        let state = check_rules(&repo.objects, &repo.meta).await.unwrap();
        assert!(state.index.contains(&a_id) && state.index.contains(&b_id));
        // A creation whose last changeset is known moves the head to it, and checks nothing
        // again.
        let created = engine
            .create_changesets(&default_ws(), vec![b_bytes], 1)
            .await
            .unwrap();
        assert_eq!(created.head, b_id);
    });
}

#[test]
fn a_put_sent_twice_gives_the_same_ids() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        let a = changeset(&[], BTreeMap::new(), 1);
        let (a_bytes, a_id) = encoded(&a);
        let b = changeset(&[a_id], BTreeMap::new(), 2);
        let (b_bytes, b_id) = encoded(&b);
        let batch = vec![a_bytes, b_bytes];
        for _ in 0..2 {
            let ids = engine.put_changesets(batch.clone()).await.unwrap();
            assert_eq!(ids, [a_id, b_id]);
        }
        // And a creation of what a put made known.
        let Created { head, .. } = engine
            .create_changesets(&default_ws(), batch.clone(), 1)
            .await
            .unwrap();
        assert_eq!(head, b_id);
        assert_eq!(engine.put_changesets(batch).await.unwrap(), [a_id, b_id]);
    });
}

#[test]
fn an_empty_or_too_long_put_is_refused() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        assert_eq!(
            refusal(engine.put_changesets(Vec::new()).await),
            Refusal::EmptyBatch
        );
        let one = changeset(&[], BTreeMap::new(), 1).to_bytes();
        assert_eq!(
            refusal(engine.put_changesets(vec![one; MAX_BATCH + 1]).await),
            Refusal::TooManyItems {
                count: MAX_BATCH + 1,
                max: MAX_BATCH
            }
        );
    });
}

#[test]
fn a_put_refuses_as_a_creation_does_and_keeps_what_it_made_known() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        engine.put_contents(vec![content(1)]).await.unwrap();
        let a = changeset(&[], changes([("f", write(&content(1)))]), 1);
        let (a_bytes, a_id) = encoded(&a);
        // Contents never put.
        let b = changeset(&[a_id], changes([("g", write(&content(9)))]), 2);
        let (b_bytes, b_id) = encoded(&b);
        let found = refusal(engine.put_changesets(vec![a_bytes, b_bytes.clone()]).await);
        let expected = refused(
            1,
            b_id,
            ChangesetRefusal::MissingContent {
                path: common::path("g"),
                content: ContentId::of(&content(9)),
            },
        );
        assert_eq!(found, expected);
        // As a creation refuses it, and the first is known all the same.
        let created = engine
            .create_changesets(&default_ws(), vec![b_bytes], 1)
            .await;
        assert_eq!(
            refusal(created),
            refused(
                0,
                b_id,
                match expected {
                    Refusal::Changeset { why, .. } => *why,
                    other => panic!("{other:?}"),
                }
            )
        );
        assert_eq!(engine.changesets(&[a_id]).await.unwrap(), [Some(a)]);
        // A parent no one made.
        let stranger = ChangesetId::from_hash(urd_types::Hash::from_bytes([0xee; 32]));
        let c = changeset(&[stranger], BTreeMap::new(), 3);
        let (c_bytes, c_id) = encoded(&c);
        assert_eq!(
            refusal(engine.put_changesets(vec![c_bytes]).await),
            refused(0, c_id, ChangesetRefusal::UnknownParent(stranger))
        );
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}
