//! The rules of the records of contents, under a store that fails at any call: after any
//! sequence of puts, healings and reads, with one call failed before or after it reached the
//! store, every info names a stored content and says the truth about it, and every alias
//! names a content whose info holds its git id; and the same call again finishes.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::BTreeSet;

use common::run;
use proptest::prelude::*;
use urd_derive::{
    ContentError, ContentInfo, alias_key, blob_content, content_info, decode_alias, healed_info,
    info_key, put_content,
};
use urd_store::{Fault, Faulty, InjectedFault, MemObjects, ObjectBackend, ObjectBackendExt};

/// The contents the operations name, by number: of every few sizes, one past a piece of the
/// one pass.
fn content(n: usize) -> Vec<u8> {
    match n {
        0 => Vec::new(),
        1 => b"hello\n".to_vec(),
        2 => vec![7; 70_000],
        n => format!("contents {n}\n").into_bytes(),
    }
}

const CONTENTS: usize = 6;

#[derive(Clone, Copy, Debug)]
enum Op {
    /// Puts content `n` with its records.
    Put(usize),
    /// Puts content `n` straight into the store, without its records.
    Raw(usize),
    /// Asks the info of content `n`, healed if missing.
    Heal(usize),
    /// Asks the info of content `n`, from its record alone.
    Info(usize),
    /// Asks which content the git id of content `n` names.
    Blob(usize),
}

fn op() -> impl Strategy<Value = Op> {
    let n = 0..CONTENTS;
    prop_oneof![
        3 => n.clone().prop_map(Op::Put),
        1 => n.clone().prop_map(Op::Raw),
        2 => n.clone().prop_map(Op::Heal),
        1 => n.clone().prop_map(Op::Info),
        1 => n.prop_map(Op::Blob),
    ]
}

/// Checks the two rules on what `store` holds, read straight from it, over the records the
/// contents of the test can have.
async fn check_rules(store: &MemObjects) -> Result<(), String> {
    for n in 0..CONTENTS {
        let (id, made) = ContentInfo::of(&content(n));
        let key = info_key(id);
        if let Some(bytes) = store.record(&key).await.unwrap() {
            let info = ContentInfo::decode(&key, &bytes).map_err(|e| e.to_string())?;
            let Some(stored) = store.get_content(id).await.unwrap() else {
                return Err(format!("the info of {id} names a content not stored"));
            };
            // The truth, from the bytes stored.
            let (_, actual) = ContentInfo::of(&stored);
            if info != actual {
                return Err(format!("the info of {id} says {info:?}, not {actual:?}"));
            }
        }
        let blob = made.git.unwrap();
        let key = alias_key(blob);
        if let Some(bytes) = store.record(&key).await.unwrap() {
            let named = decode_alias(&key, &bytes).map_err(|e| e.to_string())?;
            let info = match store.record(&info_key(named)).await.unwrap() {
                Some(bytes) => ContentInfo::decode(&info_key(named), &bytes).unwrap(),
                None => return Err(format!("the alias of {blob} names {named}, with no info")),
            };
            if info.git != Some(blob) {
                return Err(format!(
                    "the alias of {blob} names {named}, whose info is {info:?}"
                ));
            }
        }
    }
    Ok(())
}

/// What the test knows of the store, to check the answers.
#[derive(Default)]
struct Known {
    /// Contents put with their records.
    whole: BTreeSet<usize>,
    /// Contents with their info: put whole, or healed (an info may have no alias yet).
    with_info: BTreeSet<usize>,
    /// Contents stored, with or without their records.
    stored: BTreeSet<usize>,
    /// Contents a failed call touched: stored or not, with records or not.
    touched: BTreeSet<usize>,
}

impl Known {
    fn may_be_stored(&self, n: usize) -> bool {
        self.stored.contains(&n) || self.touched.contains(&n)
    }

    fn may_have_records(&self, n: usize) -> bool {
        self.with_info.contains(&n) || self.touched.contains(&n)
    }
}

/// Runs `op`, and checks its answer against what the test knows.
async fn apply(store: &Faulty<MemObjects>, known: &mut Known, op: Op) -> Result<(), ContentError> {
    match op {
        Op::Put(n) => {
            let id = put_content(store, content(n)).await?;
            assert_eq!(id, ContentInfo::of(&content(n)).0);
            known.whole.insert(n);
            known.with_info.insert(n);
            known.stored.insert(n);
        }
        Op::Raw(n) => {
            store
                .put_content(content(n))
                .await
                .map_err(ContentError::Store)?;
            known.stored.insert(n);
        }
        Op::Heal(n) => {
            let (_, info) = ContentInfo::of(&content(n));
            let found = healed_info(store, ContentInfo::of(&content(n)).0).await?;
            if known.stored.contains(&n) {
                assert_eq!(found, Some(info), "{op:?}");
            } else if known.may_be_stored(n) {
                assert!(found.is_none() || found == Some(info), "{op:?}: {found:?}");
            } else {
                assert_eq!(found, None, "{op:?}");
            }
            if found.is_some() {
                known.with_info.insert(n);
                known.stored.insert(n);
            }
        }
        Op::Info(n) => {
            let (id, info) = ContentInfo::of(&content(n));
            let found = content_info(store, id).await?;
            if known.with_info.contains(&n) {
                assert_eq!(found, Some(info), "{op:?}");
            } else if known.may_have_records(n) {
                assert!(found.is_none() || found == Some(info), "{op:?}: {found:?}");
            } else {
                assert_eq!(found, None, "{op:?}");
            }
        }
        Op::Blob(n) => {
            let (id, info) = ContentInfo::of(&content(n));
            let found = blob_content(store, info.git.unwrap()).await?;
            if known.whole.contains(&n) {
                assert_eq!(found, Some(id), "{op:?}");
            } else if known.may_have_records(n) {
                assert!(found.is_none() || found == Some(id), "{op:?}: {found:?}");
            } else {
                assert_eq!(found, None, "{op:?}");
            }
        }
    }
    Ok(())
}

fn touched(op: Op) -> usize {
    match op {
        Op::Put(n) | Op::Raw(n) | Op::Heal(n) | Op::Info(n) | Op::Blob(n) => n,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn the_records_keep_their_rules_whatever_call_fails_and_the_call_again_finishes(
        ops in prop::collection::vec(op(), 1..12),
        n in 0_u64..24,
        after in any::<bool>(),
    ) {
        run(async {
            let store = Faulty::new(MemObjects::new());
            let fault = if after { Fault::After } else { Fault::Before };
            store.fail_nth(n, fault);
            let mut known = Known::default();
            for op in ops {
                match apply(&store, &mut known, op).await {
                    Ok(()) => {}
                    Err(ContentError::Store(urd_store::StoreError::Failed(cause))) => {
                        assert!(cause.downcast_ref::<InjectedFault>().is_some());
                        known.touched.insert(touched(op));
                        check_rules(store.inner())
                            .await
                            .unwrap_or_else(|e| panic!("after {op:?} failed: {e}"));
                        // The same call again finishes.
                        apply(&store, &mut known, op).await.unwrap();
                    }
                    Err(error) => panic!("{op:?}: another kind of error: {error:?}"),
                }
            }
            check_rules(store.inner()).await.unwrap();
            // Every content put whole has both records.
            for &n in &known.whole {
                let (id, info) = ContentInfo::of(&content(n));
                assert_eq!(content_info(store.inner(), id).await.unwrap(), Some(info));
                assert_eq!(
                    blob_content(store.inner(), info.git.unwrap()).await.unwrap(),
                    Some(id)
                );
            }
        });
    }
}
