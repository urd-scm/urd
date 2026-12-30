//! The records of contents under a store that fails at any call of a put, a creation or a
//! read through the engine: after any sequence of calls, with one call of the store failed
//! before or after it reached the store, every info names a stored content and says the
//! truth about it, every alias names a content whose info holds its git id, the rules of the
//! state hold, and the same call again finishes.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeSet;

use common::rules::{check_contents, check_rules, content_records_of};
use common::{Clock, changeset, default_ws, path, run, write};
use proptest::prelude::*;
use urd_derive::{ContentInfo, blob_content, content_info};
use urd_engine::{Engine, Error, Failure, RepoApi};
use urd_meta::MemMeta;
use urd_store::{Fault, Faulty, InjectedFault, MemObjects, ObjectBackendExt, StoreError};
use urd_types::object::Object;

type FaultyEngine = Engine<Clock, Faulty<MemObjects>, MemMeta>;

const CONTENTS: usize = 8;

/// The contents the calls name, by number: one empty, one past a piece of the one pass.
fn content(n: usize) -> Vec<u8> {
    match n {
        0 => Vec::new(),
        1 => vec![9; 70_000],
        n => format!("contents {n}\n").into_bytes(),
    }
}

#[derive(Clone, Debug)]
enum Op {
    /// Puts these contents in one call.
    Put(Vec<usize>),
    /// Puts content `n` straight into the store, without its records.
    Raw(usize),
    /// Creates a changeset on the head that writes these contents, those stored for sure.
    Create(Vec<usize>),
    /// Asks the infos of these contents.
    Infos(Vec<usize>),
    /// Asks the contents of the git ids of these contents.
    Blobs(Vec<usize>),
}

fn op() -> impl Strategy<Value = Op> {
    let some = || prop::collection::vec(0..CONTENTS, 1..5);
    prop_oneof![
        3 => some().prop_map(Op::Put),
        1 => (0..CONTENTS).prop_map(Op::Raw),
        2 => some().prop_map(Op::Create),
        1 => some().prop_map(Op::Infos),
        1 => some().prop_map(Op::Blobs),
    ]
}

/// What the test knows of the store.
#[derive(Default)]
struct Known {
    /// Contents put with their records.
    whole: BTreeSet<usize>,
    /// Contents stored for sure.
    stored: BTreeSet<usize>,
    /// Contents with their info for sure.
    with_info: BTreeSet<usize>,
    /// Contents a failed call named: stored or not, with records or not.
    touched: BTreeSet<usize>,
    /// The changesets created, the last one the head.
    created: usize,
}

/// Runs `op` through `engine`, and checks its answer against what the test knows.
async fn apply(
    engine: &FaultyEngine,
    objects: &Faulty<MemObjects>,
    known: &mut Known,
    op: &Op,
) -> Result<(), Error> {
    match op {
        Op::Put(numbers) => {
            let ids = engine
                .put_contents(numbers.iter().map(|&n| content(n)).collect())
                .await?;
            for (&n, id) in numbers.iter().zip(ids) {
                let (expected, info) = ContentInfo::of(&content(n));
                assert_eq!(id, expected);
                // Answered, so every record is there, read straight from the store: a write
                // that failed is never answered as done.
                let below = objects.inner();
                assert_eq!(content_info(below, id).await.unwrap(), Some(info), "{op:?}");
                let blob = info.git.unwrap();
                assert_eq!(blob_content(below, blob).await.unwrap(), Some(id), "{op:?}");
                known.whole.insert(n);
                known.stored.insert(n);
                known.with_info.insert(n);
            }
        }
        Op::Raw(n) => {
            objects
                .put_content(content(*n))
                .await
                .map_err(|error| Error::Failed(Failure::Objects(error)))?;
            known.stored.insert(*n);
        }
        Op::Create(numbers) => {
            let named: Vec<usize> = numbers
                .iter()
                .copied()
                .filter(|n| known.stored.contains(n))
                .collect();
            if named.is_empty() {
                return Ok(());
            }
            let now = engine.workspace(&default_ws()).await?.unwrap();
            let changes = named
                .iter()
                .map(|&n| (path(&format!("f{n}")), write(&content(n))))
                .collect();
            let millis = i64::try_from(known.created).unwrap();
            let made = changeset(&now.head.into_iter().collect::<Vec<_>>(), changes, millis);
            engine
                .create_changesets(&default_ws(), vec![made.to_bytes()], now.version)
                .await?;
            known.created += 1;
            // Each content named has its info now: healed if it had none.
            known.with_info.extend(named);
        }
        Op::Infos(numbers) => {
            let ids: Vec<_> = numbers
                .iter()
                .map(|&n| ContentInfo::of(&content(n)).0)
                .collect();
            let found = engine.content_infos(&ids).await?;
            for (&n, found) in numbers.iter().zip(found) {
                let info = ContentInfo::of(&content(n)).1;
                if known.stored.contains(&n) {
                    assert_eq!(found, Some(info), "{op:?}");
                } else if known.touched.contains(&n) {
                    assert!(found.is_none() || found == Some(info), "{op:?}: {found:?}");
                } else {
                    assert_eq!(found, None, "{op:?}");
                }
                if found.is_some() {
                    known.stored.insert(n);
                    known.with_info.insert(n);
                }
            }
        }
        Op::Blobs(numbers) => {
            let blobs: Vec<_> = numbers
                .iter()
                .map(|&n| ContentInfo::of(&content(n)).1.git.unwrap())
                .collect();
            let found = engine.contents_of_git_blobs(&blobs).await?;
            for (&n, found) in numbers.iter().zip(found) {
                let id = ContentInfo::of(&content(n)).0;
                if known.whole.contains(&n) {
                    assert_eq!(found, Some(id), "{op:?}");
                } else if known.with_info.contains(&n) || known.touched.contains(&n) {
                    assert!(found.is_none() || found == Some(id), "{op:?}: {found:?}");
                } else {
                    assert_eq!(found, None, "{op:?}");
                }
            }
        }
    }
    Ok(())
}

fn named(op: &Op) -> Vec<usize> {
    match op {
        Op::Put(numbers) | Op::Create(numbers) | Op::Infos(numbers) | Op::Blobs(numbers) => {
            numbers.clone()
        }
        Op::Raw(n) => vec![*n],
    }
}

/// Checks the rules of the records of contents, and of the state, read straight from the
/// stores below.
async fn check(objects: &Faulty<MemObjects>, meta: &MemMeta) -> Result<(), String> {
    let records = content_records_of(objects.inner(), (0..CONTENTS).map(content))
        .await
        .map_err(|e| e.to_string())?;
    check_contents(objects.inner(), &records, &mut BTreeSet::new())
        .await
        .map_err(|e| e.to_string())?;
    check_rules(objects.inner(), meta).await.map(|_| ())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn the_records_keep_their_rules_whatever_call_fails_and_the_call_again_finishes(
        ops in prop::collection::vec(op(), 1..10),
        n in 0_u64..120,
        after in any::<bool>(),
    ) {
        run(async {
            let objects = Faulty::new(MemObjects::new());
            let meta = MemMeta::new();
            let (engine, _) = Engine::init(Clock::new(), objects.clone(), meta.clone())
                .await
                .unwrap();
            objects.fail_nth(n, if after { Fault::After } else { Fault::Before });
            let mut known = Known::default();
            for op in &ops {
                match apply(&engine, &objects, &mut known, op).await {
                    Ok(()) => {}
                    Err(Error::Failed(Failure::Objects(StoreError::Failed(cause)))) => {
                        assert!(cause.downcast_ref::<InjectedFault>().is_some());
                        known.touched.extend(named(op));
                        check(&objects, &meta)
                            .await
                            .unwrap_or_else(|e| panic!("after {op:?} failed: {e}"));
                        // The same call again finishes.
                        apply(&engine, &objects, &mut known, op).await.unwrap();
                    }
                    Err(error) => panic!("{op:?}: another error: {error:?}"),
                }
            }
            check(&objects, &meta).await.unwrap();
        });
    }
}
