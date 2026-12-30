//! Two callers at once on one ref, one tag, one source or one map, through two engines over
//! the same stores: no lock, and exactly one winner where two writes can't both hold.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;

use common::rules::check_rules;
use common::stores::Gated;
use common::{Clock, changeset, encoded, run};
use urd_engine::{
    Engine, Error, Moves, RefName, RefRules, Refusal, RepoApi, SourceId, SourceName, Tag,
};
use urd_meta::MemMeta;
use urd_store::MemObjects;
use urd_types::Hash;
use urd_types::id::ChangesetId;

type GatedEngine = Engine<Clock, MemObjects, Gated>;

/// Two engines over the same stores, whose transactions that put a key under `prefix` wait
/// for each other; and three changesets known, on a line.
async fn two(
    prefix: &'static [u8],
) -> (
    GatedEngine,
    GatedEngine,
    MemObjects,
    Gated,
    Vec<ChangesetId>,
) {
    let (objects, meta) = (MemObjects::new(), MemMeta::new());
    let (engine, _) = Engine::init(Clock::new(), objects.clone(), meta.clone())
        .await
        .unwrap();
    let mut ids = Vec::new();
    let mut batch = Vec::new();
    for n in 0..3 {
        let parents: Vec<_> = ids.last().copied().into_iter().collect();
        let (bytes, id) = encoded(&changeset(&parents, BTreeMap::new(), n));
        batch.push(bytes);
        ids.push(id);
    }
    engine.put_changesets(batch).await.unwrap();
    let gated = Gated::on(meta, prefix);
    let one = Engine::open(Clock::new(), objects.clone(), gated.clone())
        .await
        .unwrap();
    let other = Engine::open(Clock::new(), objects.clone(), gated.clone())
        .await
        .unwrap();
    (one, other, objects, gated, ids)
}

fn name(text: &str) -> RefName {
    RefName::new(text).unwrap()
}

/// The winner and the loser of two answers: exactly one is `Ok`.
fn one_wins<T: std::fmt::Debug>(first: Result<T, Error>, second: Result<T, Error>) -> (T, Error) {
    match (first, second) {
        (Ok(won), Err(lost)) | (Err(lost), Ok(won)) => (won, lost),
        other => panic!("not one winner: {other:?}"),
    }
}

#[test]
fn two_moves_of_one_ref_from_one_version_one_wins() {
    run(async {
        let (one, other, objects, gated, c) = two(b"ref/").await;
        let main = name("main");
        let rules = RefRules {
            moves: Moves::Anywhere,
            ..RefRules::default()
        };
        let made = gated_make(&one, &other, &main, c[0], rules).await;
        let (first, second) = tokio::join!(
            one.move_ref(&main, c[1], made.version),
            other.move_ref(&main, c[2], made.version)
        );
        let (won, lost) = one_wins(first, second);
        assert!(won.head == c[1] || won.head == c[2]);
        match lost {
            Error::RefMoved { now } => assert_eq!(now, Some(won)),
            other => panic!("not a lost race: {other:?}"),
        }
        let state = check_rules(&objects, &gated.inner).await.unwrap();
        assert_eq!(state.ref_logs["main"].len(), 2);
    });
}

/// Makes `ref_name` at `head` through `one`, while `other` makes `other-<name>`: the gate
/// lets two transactions through at a time.
async fn gated_make(
    one: &GatedEngine,
    other: &GatedEngine,
    ref_name: &RefName,
    head: ChangesetId,
    rules: RefRules,
) -> urd_engine::Ref {
    let beside = name(&format!("other-{ref_name}"));
    let (made, _) = tokio::join!(
        one.make_ref(ref_name, head, rules.clone()),
        other.make_ref(&beside, head, rules)
    );
    made.unwrap()
}

#[test]
fn the_same_move_sent_by_two_callers_at_once_succeeds_for_both() {
    run(async {
        let (one, other, objects, gated, c) = two(b"ref/").await;
        let main = name("main");
        let made = gated_make(&one, &other, &main, c[0], RefRules::default()).await;
        let (first, second) = tokio::join!(
            one.move_ref(&main, c[2], made.version),
            other.move_ref(&main, c[2], made.version)
        );
        assert_eq!(first.unwrap(), second.unwrap());
        let state = check_rules(&objects, &gated.inner).await.unwrap();
        assert_eq!(state.ref_logs["main"].len(), 2);
    });
}

#[test]
fn two_makings_of_one_ref_one_wins() {
    run(async {
        let (one, other, _, _, c) = two(b"ref/").await;
        let main = name("main");
        let (first, second) = tokio::join!(
            one.make_ref(&main, c[0], RefRules::default()),
            other.make_ref(&main, c[1], RefRules::default())
        );
        let (won, lost) = one_wins(first, second);
        match lost {
            Error::RefMoved { now } => assert_eq!(now, Some(won)),
            other => panic!("not a lost race: {other:?}"),
        }
    });
}

#[test]
fn a_ref_and_its_directory_made_at_once_one_wins() {
    for (a, b) in [("a", "a/b"), ("a/b/c", "a")] {
        run(async {
            let (one, other, objects, gated, c) = two(b"ref/").await;
            let (name_a, name_b) = (name(a), name(b));
            let (first, second) = tokio::join!(
                one.make_ref(&name_a, c[0], RefRules::default()),
                other.make_ref(&name_b, c[0], RefRules::default())
            );
            let (won, lost) = one_wins(first, second);
            assert_eq!(won.head, c[0]);
            let (winner, loser) = if has_ref(&gated, a).await {
                (a, b)
            } else {
                (b, a)
            };
            match lost {
                Error::Refused(Refusal::RefClash { name: n, other: o }) => {
                    assert_eq!((n, o), (name(loser), name(winner)));
                }
                other => panic!("not a clash: {other:?}"),
            }
            let state = check_rules(&objects, &gated.inner).await.unwrap();
            assert_eq!(state.refs.len(), 1);
        });
    }
}

/// Whether the ref `text` exists.
async fn has_ref(gated: &Gated, text: &str) -> bool {
    use urd_meta::MetaBackend;
    let key = urd_engine::state::ref_key(&name(text));
    gated.inner.get(&key).await.unwrap().value.is_some()
}

#[test]
fn two_tags_of_one_name_at_once_one_wins() {
    run(async {
        let (one, other, objects, gated, c) = two(b"tag/").await;
        let v1 = name("v1");
        let tag = |at: ChangesetId| Tag {
            changeset: at,
            annotation: None,
        };
        let (first, second) =
            tokio::join!(one.make_tag(&v1, tag(c[0])), other.make_tag(&v1, tag(c[1])));
        let ((), lost) = one_wins(first, second);
        let there = one.tag(&v1).await.unwrap().unwrap();
        match lost {
            Error::Refused(Refusal::TagExists {
                name: n,
                there: found,
            }) => {
                assert_eq!((n, *found), (v1, there));
            }
            other => panic!("not refused: {other:?}"),
        }
        check_rules(&objects, &gated.inner).await.unwrap();
    });
}

#[test]
fn two_declarations_of_one_source_at_once_one_wins() {
    run(async {
        let (one, other, _, _, _) = two(b"src/").await;
        let git = SourceName::new("git").unwrap();
        let (first, second) = tokio::join!(
            one.declare_source(&git, Hash::from_bytes([1; 32])),
            other.declare_source(&git, Hash::from_bytes([2; 32]))
        );
        let ((), lost) = one_wins(first, second);
        let recorded = one.declaration(&git).await.unwrap().unwrap();
        match lost {
            Error::Refused(Refusal::SourceDeclared {
                source,
                recorded: found,
            }) => {
                assert_eq!((source, found), (git, recorded));
            }
            other => panic!("not refused: {other:?}"),
        }
    });
}

#[test]
fn two_writes_of_one_entry_with_two_changesets_one_wins() {
    run(async {
        let (one, other, objects, gated, c) = two(b"map/").await;
        let git = SourceName::new("git").unwrap();
        one.declare_source(&git, Hash::from_bytes([1; 32]))
            .await
            .unwrap();
        let id = SourceId::new(b"commit".to_vec()).unwrap();
        let (first, second) = tokio::join!(
            one.map_ids(&git, vec![(id.clone(), c[0])]),
            other.map_ids(&git, vec![(id.clone(), c[1])])
        );
        let ((), lost) = one_wins(first, second);
        let mapped = one
            .mapped_ids(&git, std::slice::from_ref(&id))
            .await
            .unwrap()[0]
            .unwrap();
        let given = if mapped == c[0] { c[1] } else { c[0] };
        match lost {
            Error::Refused(Refusal::MapConflict {
                index,
                id: found,
                mapped: was,
                given: sent,
            }) => assert_eq!((index, found, was, sent), (0, id, mapped, given)),
            other => panic!("not refused: {other:?}"),
        }
        check_rules(&objects, &gated.inner).await.unwrap();
    });
}

#[test]
fn two_writes_of_one_entry_with_one_changeset_both_succeed() {
    run(async {
        let (one, other, _, _, c) = two(b"map/").await;
        let git = SourceName::new("git").unwrap();
        one.declare_source(&git, Hash::from_bytes([1; 32]))
            .await
            .unwrap();
        let id = SourceId::new(b"commit".to_vec()).unwrap();
        let (first, second) = tokio::join!(
            one.map_ids(&git, vec![(id.clone(), c[2])]),
            other.map_ids(&git, vec![(id.clone(), c[2])])
        );
        first.unwrap();
        second.unwrap();
        assert_eq!(one.mapped_ids(&git, &[id]).await.unwrap(), [Some(c[2])]);
    });
}
