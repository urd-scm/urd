//! The questions on history, by hand: changesets found by the first digits of their ids,
//! ancestry, merge bases, first parents, and ranges of history in pages, each bound at its
//! edge, each answer and each error exact.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};

use common::history::History;
use common::{MemEngine, Repo, changeset, default_ws, encoded, refusal, run};
use urd_derive::{GraphRecord, RootTree, derive};
use urd_engine::state::INDEX_PREFIX;
use urd_engine::{
    Damage, Error, Found, HistoryPage, HistoryRange, MAX_MATCHES, MAX_PAGE, MAX_RANGE, Refusal,
    RepoApi,
};
use urd_meta::{MetaBackend, Txn, Write};
use urd_store::ObjectBackend;
use urd_types::Hash;
use urd_types::id::{ChangesetId, IdPrefix};
use urd_types::object::ObjectType;

fn prefix(text: &str) -> IdPrefix {
    text.parse().unwrap()
}

/// Creates the changesets `batch` on the default workspace, in calls of a thousand, and
/// gives their ids.
async fn create_all(
    engine: &MemEngine,
    batch: Vec<urd_types::changeset::Changeset>,
) -> Vec<ChangesetId> {
    let mut ids = Vec::new();
    for chunk in batch.chunks(1_000) {
        let version = engine
            .workspace(&default_ws())
            .await
            .unwrap()
            .unwrap()
            .version;
        let bytes = chunk.iter().map(|c| encoded(c).0).collect();
        engine
            .create_changesets(&default_ws(), bytes, version)
            .await
            .unwrap();
        ids.extend(chunk.iter().map(|c| encoded(c).1));
    }
    ids
}

/// A repository of `count` roots that change no file, each at its own time.
async fn roots(count: i64) -> (Repo, Vec<ChangesetId>) {
    let repo = Repo::new().await;
    let batch = (0..count)
        .map(|millis| changeset(&[], BTreeMap::new(), millis))
        .collect();
    let ids = create_all(&repo.engine, batch).await;
    (repo, ids)
}

/// What [`RepoApi::find_changesets`] must answer for `prefix` among `ids`, by filtering them
/// all.
fn expected(ids: &[ChangesetId], prefix: &IdPrefix) -> Found {
    let mut matches: Vec<_> = ids
        .iter()
        .copied()
        .filter(|id| prefix.matches(&id.hash()))
        .collect();
    matches.sort();
    match matches.len() {
        0 => Found::None,
        1 => Found::One(matches[0]),
        n => Found::Several {
            first: matches[..n.min(MAX_MATCHES)].to_vec(),
            more: n > MAX_MATCHES,
        },
    }
}

/// The text of the first `digits` hex digits of `hash`.
fn digits_of(hash: &Hash, digits: usize) -> String {
    hash.to_string()[..digits].to_owned()
}

#[test]
fn every_prefix_of_one_two_and_three_digits_finds_what_filtering_finds() {
    run(async {
        let (repo, ids) = roots(4_096).await;
        // How many prefixes of each length gave each number of matches.
        let mut counts: BTreeMap<(usize, usize), usize> = BTreeMap::new();
        for digits in 1..=3 {
            for n in 0..16_usize.pow(u32::try_from(digits).unwrap()) {
                let text = format!("{n:0digits$x}");
                let prefix = prefix(&text);
                let found = repo.engine.find_changesets(&prefix).await.unwrap();
                assert_eq!(found, expected(&ids, &prefix), "{text}");
                let matches = ids.iter().filter(|id| prefix.matches(&id.hash())).count();
                *counts.entry((digits, matches)).or_default() += 1;
            }
        }
        eprintln!("(digits, matches): prefixes {counts:?}");
        // One digit: hundreds each. Three: none, one or a few.
        assert!(
            counts
                .keys()
                .all(|&(digits, n)| digits != 1 || n > MAX_MATCHES + 1)
        );
        for n in [0, 1, 2] {
            assert!(
                counts.contains_key(&(3, n)),
                "no prefix of 3 digits with {n}"
            );
        }
        // Two digits, about 16 each: exactly ten, and exactly eleven, are among them.
        assert!(
            counts.contains_key(&(2, MAX_MATCHES)),
            "none of exactly ten"
        );
        assert!(
            counts.contains_key(&(2, MAX_MATCHES + 1)),
            "none of exactly eleven"
        );
    });
}

#[test]
fn exactly_ten_matches_are_all_given_and_eleven_say_there_are_more() {
    run(async {
        let (repo, ids) = roots(4_096).await;
        let with = |count: usize| {
            (0..256)
                .map(|n| prefix(&format!("{n:02x}")))
                .find(|p| ids.iter().filter(|id| p.matches(&id.hash())).count() == count)
                .unwrap()
        };
        let ten = with(10);
        let Found::Several { first, more } = repo.engine.find_changesets(&ten).await.unwrap()
        else {
            panic!("not several");
        };
        assert_eq!((first.len(), more), (10, false));
        let eleven = with(11);
        let Found::Several { first, more } = repo.engine.find_changesets(&eleven).await.unwrap()
        else {
            panic!("not several");
        };
        let mut all: Vec<_> = ids
            .iter()
            .copied()
            .filter(|id| eleven.matches(&id.hash()))
            .collect();
        all.sort();
        assert_eq!(first, all[..10]);
        assert!(more);
    });
}

#[test]
fn odd_and_even_prefixes_and_a_whole_id() {
    run(async {
        let (repo, ids) = roots(64).await;
        let id = ids[17];
        let hash = id.hash();
        // Every length of the id's text finds it, alone once the prefix is long enough.
        for digits in 1..=64 {
            let prefix = prefix(&digits_of(&hash, digits));
            let found = repo.engine.find_changesets(&prefix).await.unwrap();
            assert_eq!(found, expected(&ids, &prefix), "{digits} digits");
            if digits >= 8 {
                assert_eq!(found, Found::One(id), "{digits} digits");
            }
        }
        // Upper case is the same prefix.
        let upper = prefix(&digits_of(&hash, 9).to_uppercase());
        assert_eq!(
            repo.engine.find_changesets(&upper).await.unwrap(),
            Found::One(id)
        );

        // An odd prefix names the ids whose next half byte is anything: its last digit
        // with each of the sixteen after it.
        let text = digits_of(&hash, 7);
        let low = format!("{text}0");
        let high = format!("{text}f");
        assert_eq!(prefix(&text).first(), prefix(&low).first());
        assert_eq!(prefix(&text).last(), prefix(&high).last());

        // A whole id that is no changeset's, and a prefix that matches nothing.
        let mut other = *hash.as_bytes();
        other[31] ^= 1;
        let other = Hash::from_bytes(other);
        assert_eq!(
            repo.engine
                .find_changesets(&prefix(&other.to_string()))
                .await
                .unwrap(),
            Found::None
        );
        let unused = (0..4096)
            .map(|n| format!("{n:03x}"))
            .find(|t| ids.iter().all(|id| !id.hash().to_string().starts_with(t)))
            .unwrap();
        assert_eq!(
            repo.engine.find_changesets(&prefix(&unused)).await.unwrap(),
            Found::None
        );
    });
}

#[test]
fn an_odd_prefix_finds_ids_whose_next_digit_is_any() {
    run(async {
        let (repo, ids) = roots(4_096).await;
        // The ids that share a prefix of 3 digits, and differ in the fourth.
        let mut by_three: BTreeMap<String, Vec<ChangesetId>> = BTreeMap::new();
        for &id in &ids {
            by_three
                .entry(digits_of(&id.hash(), 3))
                .or_default()
                .push(id);
        }
        let (text, mut shared) = by_three
            .into_iter()
            .find(|(_, ids)| {
                ids.len() >= 2
                    && ids
                        .iter()
                        .any(|id| digits_of(&id.hash(), 4) != digits_of(&ids[0].hash(), 4))
            })
            .unwrap();
        shared.sort();
        let found = repo.engine.find_changesets(&prefix(&text)).await.unwrap();
        assert_eq!(
            found,
            Found::Several {
                first: shared.clone(),
                more: false
            },
            "{text}"
        );
    });
}

#[test]
fn a_repository_without_history_finds_nothing() {
    run(async {
        let repo = Repo::new().await;
        for text in ["0", "f", "ab", "123", &"e".repeat(64)] {
            assert_eq!(
                repo.engine.find_changesets(&prefix(text)).await.unwrap(),
                Found::None,
                "{text}"
            );
        }
    });
}

#[test]
fn a_whole_id_finds_a_changeset_known_without_its_index_entry() {
    run(async {
        let repo = Repo::new().await;
        // Stored and derived, and not indexed: what a creation stopped between the two
        // leaves. Every question takes it as known; its whole id finds it too.
        let lost = changeset(&[], BTreeMap::new(), 1);
        let (bytes, id) = encoded(&lost);
        repo.objects
            .put(ObjectType::Changeset, id.hash(), bytes)
            .await
            .unwrap();
        derive::<RootTree, _>(&repo.objects, id).await.unwrap();
        derive::<GraphRecord, _>(&repo.objects, id).await.unwrap();
        assert!(repo.engine.is_ancestor(id, id).await.unwrap());
        let whole = prefix(&id.hash().to_string());
        let short = prefix(&digits_of(&id.hash(), 8));
        assert_eq!(
            repo.engine.find_changesets(&whole).await.unwrap(),
            Found::One(id)
        );
        // A shorter prefix reads the index: it finds the changeset once it has its entry,
        // as a child of it gives it.
        assert_eq!(
            repo.engine.find_changesets(&short).await.unwrap(),
            Found::None
        );
        create_all(&repo.engine, vec![changeset(&[id], BTreeMap::new(), 2)]).await;
        assert_eq!(
            repo.engine.find_changesets(&short).await.unwrap(),
            Found::One(id)
        );
    });
}

#[test]
fn a_key_of_the_index_that_is_no_id_is_damage() {
    run(async {
        let (repo, ids) = roots(4).await;
        let first = ids[0].hash().as_bytes()[0];
        // An entry of the index whose key is one byte short of an id, among the ids of the
        // first digit of `first`.
        let mut key = INDEX_PREFIX.to_vec();
        key.extend_from_slice(&ids[0].hash().as_bytes()[..31]);
        repo.meta
            .txn(Txn::new(
                Vec::new(),
                vec![Write::Put(key.clone(), Vec::new())],
            ))
            .await
            .unwrap();
        let text = format!("{:x}", first >> 4);
        let error = repo
            .engine
            .find_changesets(&prefix(&text))
            .await
            .unwrap_err();
        match &error {
            Error::Damaged(damage) => {
                assert!(matches!(&**damage, Damage::IndexKey { key: found } if *found == key));
            }
            other => panic!("not damage: {other:?}"),
        }
        assert!(!error.is_retry());
        assert_eq!(
            error.to_string(),
            format!(
                "the repository is damaged: the key \"{}\" of the index of changesets is not \
                 that of an id",
                key.escape_ascii()
            )
        );
        // The full id is not among the keys the short one shares a range with.
        assert_eq!(
            repo.engine
                .find_changesets(&prefix(&ids[1].hash().to_string()))
                .await
                .unwrap(),
            Found::One(ids[1])
        );
    });
}

/// A history with two roots, a line, a merge of a branch, a merge of unrelated histories and
/// a merge of three parents, two of them merges. Its first-parent line is 0, 1, 2, 4, 7, 8,
/// 10, 11. `3`, a child of `0`, is merged by `4`; `6`, a child of the second root `5`, by
/// `7`; `9` is a child of `3`; `10` merges `8`, `9` and `6`.
fn shape() -> Vec<Vec<usize>> {
    vec![
        vec![],
        vec![0],
        vec![1],
        vec![0],
        vec![2, 3],
        vec![],
        vec![5],
        vec![4, 6],
        vec![7],
        vec![3],
        vec![8, 9, 6],
        vec![10],
    ]
}

/// A repository holding the history `shape`, each changeset changing no file, made in one
/// batch: its ids, in the order of `shape`, and the history.
async fn shaped(shape: &[Vec<usize>]) -> (Repo, Vec<ChangesetId>, History) {
    let repo = Repo::new().await;
    let mut ids: Vec<ChangesetId> = Vec::new();
    let mut batch = Vec::new();
    let mut history = History::new();
    for (i, parents) in shape.iter().enumerate() {
        let parents: Vec<_> = parents.iter().map(|&p| ids[p]).collect();
        let made = changeset(&parents, BTreeMap::new(), i64::try_from(i).unwrap());
        let id = encoded(&made).1;
        assert!(history.add(id, &parents));
        ids.push(id);
        batch.push(made);
    }
    create_all(&repo.engine, batch).await;
    (repo, ids, history)
}

fn stranger(n: u8) -> ChangesetId {
    ChangesetId::from_hash(Hash::from_bytes([n; 32]))
}

/// The changeset that is not known in `result`.
fn unknown<T: std::fmt::Debug>(result: Result<T, Error>) -> ChangesetId {
    match result {
        Err(Error::Unknown(id)) => id,
        other => panic!("not an unknown changeset: {other:?}"),
    }
}

#[test]
fn ancestry_merge_bases_and_first_parents_are_the_definitions() {
    run(async {
        let (repo, ids, history) = shaped(&shape()).await;
        for &a in &ids {
            for &b in &ids {
                assert_eq!(
                    repo.engine.is_ancestor(a, b).await.unwrap(),
                    history.is_ancestor(a, b),
                    "{a} {b}"
                );
                assert_eq!(
                    repo.engine.merge_bases(a, b).await.unwrap(),
                    history.merge_bases(a, b),
                    "{a} {b}"
                );
            }
            for n in 0..10 {
                assert_eq!(
                    repo.engine.first_parent_ancestor(a, n).await.unwrap(),
                    history.first_parent_ancestor(a, n),
                    "{a}~{n}"
                );
            }
        }
    });
}

#[test]
fn ancestry_by_hand() {
    run(async {
        let (repo, ids, _) = shaped(&shape()).await;
        let engine = &repo.engine;
        // A changeset is its own ancestor; a child is not its parent's.
        assert!(engine.is_ancestor(ids[4], ids[4]).await.unwrap());
        assert!(engine.is_ancestor(ids[3], ids[11]).await.unwrap());
        assert!(!engine.is_ancestor(ids[11], ids[3]).await.unwrap());
        // The two roots: neither is the other's; both under the merge of three.
        assert!(!engine.is_ancestor(ids[0], ids[6]).await.unwrap());
        assert!(engine.is_ancestor(ids[5], ids[10]).await.unwrap());
        // `~n`: the line 11, 10, 8, 7, 4, 2, 1, 0, then nothing.
        let line = [11, 10, 8, 7, 4, 2, 1, 0];
        for (n, &at) in line.iter().enumerate() {
            let n = u64::try_from(n).unwrap();
            assert_eq!(
                engine.first_parent_ancestor(ids[11], n).await.unwrap(),
                Some(ids[at])
            );
        }
        assert_eq!(
            engine.first_parent_ancestor(ids[11], 8).await.unwrap(),
            None
        );
        assert_eq!(
            engine
                .first_parent_ancestor(ids[11], u64::MAX)
                .await
                .unwrap(),
            None
        );
        // Merge bases: the fork, a changeset with itself, unrelated roots, and the nearer of
        // two common ancestors.
        assert_eq!(engine.merge_bases(ids[2], ids[9]).await.unwrap(), [ids[0]]);
        assert_eq!(engine.merge_bases(ids[7], ids[7]).await.unwrap(), [ids[7]]);
        assert_eq!(engine.merge_bases(ids[1], ids[6]).await.unwrap(), []);
        assert_eq!(engine.merge_bases(ids[9], ids[7]).await.unwrap(), [ids[3]]);
    });
}

/// Two criss-crosses: `4` and `5` both merge `2` and `3`, of generations 2 and 1; `6` and
/// `7` both merge `1` and `3`, both of generation 1.
fn criss_cross() -> Vec<Vec<usize>> {
    vec![
        vec![],
        vec![0],
        vec![1],
        vec![0],
        vec![2, 3],
        vec![3, 2],
        vec![1, 3],
        vec![3, 1],
    ]
}

#[test]
fn a_criss_cross_has_several_merge_bases_the_highest_generation_first() {
    run(async {
        let (repo, ids, history) = shaped(&criss_cross()).await;
        let engine = &repo.engine;
        assert_eq!(
            engine.merge_bases(ids[4], ids[5]).await.unwrap(),
            [ids[2], ids[3]]
        );
        assert_eq!(
            engine.merge_bases(ids[5], ids[4]).await.unwrap(),
            [ids[2], ids[3]]
        );
        // The same generation: the smaller id first.
        let mut same = vec![ids[1], ids[3]];
        same.sort();
        assert_eq!(engine.merge_bases(ids[6], ids[7]).await.unwrap(), same);
        for &a in &ids {
            for &b in &ids {
                assert_eq!(
                    engine.merge_bases(a, b).await.unwrap(),
                    history.merge_bases(a, b),
                    "{a} {b}"
                );
            }
        }
    });
}

#[test]
fn a_question_on_an_unknown_changeset_names_it() {
    run(async {
        let (repo, ids, _) = shaped(&shape()).await;
        let engine = &repo.engine;
        let (x, y) = (stranger(0xee), stranger(0x11));
        let known = ids[4];
        assert_eq!(unknown(engine.is_ancestor(x, known).await), x);
        assert_eq!(unknown(engine.is_ancestor(known, x).await), x);
        assert_eq!(unknown(engine.is_ancestor(x, y).await), x);
        assert_eq!(unknown(engine.is_ancestor(x, x).await), x);
        assert_eq!(unknown(engine.merge_bases(x, known).await), x);
        assert_eq!(unknown(engine.merge_bases(known, y).await), y);
        assert_eq!(unknown(engine.merge_bases(y, x).await), y);
        assert_eq!(unknown(engine.first_parent_ancestor(x, 0).await), x);
        assert_eq!(unknown(engine.first_parent_ancestor(y, 5).await), y);
        let error = engine.merge_bases(known, y).await.unwrap_err();
        assert!(!error.is_retry());
        assert_eq!(error.to_string(), format!("changeset {y} is not known"));
        // Stored, its tree derived, its graph record not: not known.
        let stored = changeset(&[ids[11]], BTreeMap::new(), 99);
        let (bytes, stored_id) = encoded(&stored);
        repo.objects
            .put(ObjectType::Changeset, stored_id.hash(), bytes)
            .await
            .unwrap();
        derive::<RootTree, _>(&repo.objects, stored_id)
            .await
            .unwrap();
        assert_eq!(
            unknown(engine.is_ancestor(ids[0], stored_id).await),
            stored_id
        );
    });
}

/// The ids of a page of history.
fn ids_of(page: &HistoryPage) -> Vec<ChangesetId> {
    page.changesets.iter().map(|(id, _)| *id).collect()
}

/// The pages of the range `include` minus `exclude` of at most `limit` each, chained
/// through their rests; fails unless each page but the last is full, and each gives only
/// changesets no page before it gave: so the pages end.
async fn pages(
    engine: &MemEngine,
    include: &[ChangesetId],
    exclude: &[ChangesetId],
    limit: usize,
) -> Vec<HistoryPage> {
    let mut pages = Vec::new();
    let mut given = BTreeSet::new();
    let mut range = HistoryRange {
        include: include.to_vec(),
        exclude: exclude.to_vec(),
    };
    loop {
        let page = engine
            .history(&range.include, &range.exclude, limit)
            .await
            .unwrap();
        for id in ids_of(&page) {
            assert!(given.insert(id), "{id} given twice, by {limit}");
        }
        // Only the first page of an empty range is empty: a rest has something.
        assert!(
            !page.changesets.is_empty() || pages.is_empty(),
            "a rest that gives nothing, by {limit}"
        );
        let rest = page.rest.clone();
        pages.push(page);
        let Some(rest) = rest else { break };
        assert_eq!(pages.last().unwrap().changesets.len(), limit.min(MAX_PAGE));
        range = rest;
    }
    pages
}

#[test]
fn history_is_the_range_by_its_definition_in_every_size_of_page() {
    run(async {
        let (repo, ids, history) = shaped(&shape()).await;
        let questions: Vec<(Vec<usize>, Vec<usize>)> = vec![
            (vec![11], vec![]),
            (vec![11], vec![4]),
            (vec![11], vec![9, 6]),
            (vec![8, 9], vec![2]),
            (vec![7, 9], vec![7]),
            (vec![6], vec![11]),
            (vec![], vec![]),
            (vec![0, 5], vec![]),
            (vec![11, 11, 4], vec![3, 3]),
        ];
        for (include, exclude) in questions {
            let include: Vec<_> = include.iter().map(|&i| ids[i]).collect();
            let exclude: Vec<_> = exclude.iter().map(|&i| ids[i]).collect();
            let expected = history.range(&include, &exclude);
            for limit in 1..=expected.len() + 1 {
                let pages = pages(&repo.engine, &include, &exclude, limit).await;
                let found: Vec<_> = pages.iter().flat_map(ids_of).collect();
                assert_eq!(found, expected, "{include:?} - {exclude:?}, by {limit}");
            }
        }
    });
}

#[test]
fn each_changeset_comes_with_its_object() {
    run(async {
        let (repo, ids, _) = shaped(&shape()).await;
        let page = repo.engine.history(&[ids[4]], &[], 10).await.unwrap();
        for (id, changeset) in &page.changesets {
            assert_eq!(encoded(changeset).1, *id);
        }
        assert_eq!(ids_of(&page), [ids[4], ids[2], ids[3], ids[1], ids[0]]);
    });
}

#[test]
fn the_rest_of_a_page_is_a_range_of_its_own() {
    run(async {
        // A line of 50: the rest is one changeset to start from.
        let line: Vec<Vec<usize>> = (0..50)
            .map(|i| if i == 0 { vec![] } else { vec![i - 1] })
            .collect();
        let (repo, ids, _) = shaped(&line).await;
        let page = repo.engine.history(&[ids[49]], &[], 5).await.unwrap();
        assert_eq!(
            ids_of(&page),
            ids[45..50].iter().rev().copied().collect::<Vec<_>>()
        );
        assert_eq!(
            page.rest,
            Some(HistoryRange {
                include: vec![ids[44]],
                exclude: vec![],
            })
        );
        // With a side excluded, the rest keeps it.
        let page = repo
            .engine
            .history(&[ids[49]], &[ids[10]], 5)
            .await
            .unwrap();
        assert_eq!(
            page.rest,
            Some(HistoryRange {
                include: vec![ids[44]],
                exclude: vec![ids[10]],
            })
        );
        // The page that ends at the excluded side is full, and nothing follows it.
        let page = repo
            .engine
            .history(&[ids[49]], &[ids[44]], 5)
            .await
            .unwrap();
        assert_eq!(page.changesets.len(), 5);
        assert_eq!(page.rest, None);
        let page = repo.engine.history(&[ids[4]], &[], 5).await.unwrap();
        assert_eq!(page.changesets.len(), 5);
        assert_eq!(page.rest, None);
        // Nothing to start from, or everything excluded: an empty page.
        let empty = HistoryPage::default();
        assert_eq!(repo.engine.history(&[], &[], 5).await.unwrap(), empty);
        assert_eq!(
            repo.engine.history(&[ids[3]], &[ids[3]], 5).await.unwrap(),
            empty
        );
        assert_eq!(
            repo.engine.history(&[ids[3]], &[ids[30]], 5).await.unwrap(),
            empty
        );
    });
}

#[test]
fn the_rest_waits_with_what_is_left_on_both_sides() {
    run(async {
        // From 11 without 6: 11, 10 and 8 first. 10 queued its three parents, 8 its first;
        // the excluded side is 6, below them all.
        let (repo, ids, history) = shaped(&shape()).await;
        let page = repo.engine.history(&[ids[11]], &[ids[6]], 3).await.unwrap();
        assert_eq!(ids_of(&page), [ids[11], ids[10], ids[8]]);
        let rest = page.rest.clone().unwrap();
        assert_eq!(
            rest,
            HistoryRange {
                include: vec![ids[7], ids[9], ids[6]],
                exclude: vec![ids[6]],
            }
        );
        let next = repo
            .engine
            .history(&rest.include, &rest.exclude, 100)
            .await
            .unwrap();
        let mut found = ids_of(&page);
        found.extend(ids_of(&next));
        assert_eq!(found, history.range(&[ids[11]], &[ids[6]]));
        assert_eq!(next.rest, None);
    });
}

#[test]
fn a_question_of_history_on_an_unknown_changeset_names_the_first() {
    run(async {
        let (repo, ids, _) = shaped(&shape()).await;
        let engine = &repo.engine;
        let (x, y) = (stranger(0xee), stranger(0x11));
        // The excluded side first, then the included, each in order.
        assert_eq!(unknown(engine.history(&[x], &[], 5).await), x);
        assert_eq!(unknown(engine.history(&[ids[1], y, x], &[], 5).await), y);
        assert_eq!(unknown(engine.history(&[ids[1]], &[ids[0], x], 5).await), x);
        assert_eq!(unknown(engine.history(&[y], &[x], 5).await), x);
        assert_eq!(
            unknown(engine.history(&[y, x], &[ids[2], x, y], 5).await),
            x
        );
    });
}

#[test]
fn a_page_of_history_holds_at_most_a_thousand_and_a_limit_of_zero_is_refused() {
    run(async {
        let (repo, ids) = roots(1_001).await;
        let engine = &repo.engine;
        assert_eq!(MAX_PAGE, 1000);
        // A thousand roots in a page of a thousand: all, and nothing follows.
        let page = engine.history(&ids[..1_000], &[], 1_000).await.unwrap();
        assert_eq!(page.changesets.len(), 1_000);
        assert_eq!(page.rest, None);
        // A thousand and one: the limit is cut, and one follows.
        let page = engine.history(&ids, &[], usize::MAX).await.unwrap();
        assert_eq!(page.changesets.len(), 1_000);
        let rest = page.rest.unwrap();
        assert_eq!(rest.include.len(), 1);
        let last = engine
            .history(&rest.include, &rest.exclude, 1)
            .await
            .unwrap();
        assert_eq!(last.changesets.len(), 1);
        assert_eq!(last.rest, None);
        // A limit of 0 says nothing.
        let error = engine.history(&ids[..1], &[], 0).await.unwrap_err();
        assert!(
            matches!(error, Error::Refused(Refusal::ZeroLimit)),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "refused: a limit of 0: a page holds at least one item"
        );
    });
}

#[test]
fn a_range_names_at_most_16384_changesets_on_each_side() {
    run(async {
        let (repo, ids) = roots(2).await;
        let engine = &repo.engine;
        assert_eq!(MAX_RANGE, 16_384);
        let many = vec![ids[0]; MAX_RANGE];
        let page = engine.history(&many, &[], 10).await.unwrap();
        assert_eq!(ids_of(&page), [ids[0]]);
        let page = engine.history(&ids[1..], &many, 10).await.unwrap();
        assert_eq!(ids_of(&page), [ids[1]]);
        let too_many = vec![ids[0]; MAX_RANGE + 1];
        for (include, exclude) in [(&too_many[..], &[][..]), (&ids[..], &too_many[..])] {
            assert_eq!(
                refusal(engine.history(include, exclude, 10).await),
                Refusal::TooManyItems {
                    count: 16_385,
                    max: 16_384
                }
            );
        }
        // Refused before anything is read: an unknown changeset there is not named.
        let mut strangers = vec![stranger(1); MAX_RANGE + 1];
        strangers[0] = stranger(2);
        assert!(matches!(
            engine.history(&strangers, &[], 10).await,
            Err(Error::Refused(Refusal::TooManyItems { .. }))
        ));
    });
}

/// `count` roots, and a merge of the first two: a page of history that gives the merge,
/// the highest of them all, leaves its two parents to start from.
async fn roots_and_a_merge(count: i64) -> (Repo, Vec<ChangesetId>, ChangesetId) {
    let (repo, ids) = roots(count).await;
    let merge = changeset(&ids[..2], BTreeMap::new(), count);
    let merged = create_all(&repo.engine, vec![merge]).await[0];
    (repo, ids, merged)
}

#[test]
fn a_history_too_wide_to_page_is_refused_with_the_bound() {
    run(async {
        // The merge and 16,383 roots: 16,384 to start from, the most a range may hold.
        // The page gives the merge, and its two parents join the rest: 16,385.
        let (repo, ids, merge) = roots_and_a_merge(16_387).await;
        let engine = &repo.engine;
        let mut include = vec![merge];
        include.extend(&ids[2..16_385]);
        assert_eq!(include.len(), MAX_RANGE);
        let error = engine.history(&include, &[], 1).await.unwrap_err();
        assert_eq!(
            refusal(Err::<(), _>(error.clone())),
            Refusal::TooWide {
                include: 16_385,
                exclude: 0,
                max: 16_384
            }
        );
        assert_eq!(
            error.to_string(),
            "refused: the rest of the history is too wide to page: 16385 changesets to \
             start from and 0 to stop at, more than 16384 on one side"
        );
        // One root less: 16,384 left, and the rest gives them.
        let page = engine
            .history(&include[..MAX_RANGE - 1], &[], 1)
            .await
            .unwrap();
        assert_eq!(ids_of(&page), [merge]);
        let rest = page.rest.unwrap();
        assert_eq!(rest.include.len(), MAX_RANGE);
        let next = engine
            .history(&rest.include, &rest.exclude, 1_000)
            .await
            .unwrap();
        assert_eq!(next.changesets.len(), 1_000);

        // The same on the excluded side: lowered below the merge, it is its two parents
        // and 16,383 roots.
        let mut exclude = vec![merge];
        exclude.extend(&ids[2..16_385]);
        let start = [ids[16_385], ids[16_386]];
        assert_eq!(
            refusal(engine.history(&start, &exclude, 1).await),
            Refusal::TooWide {
                include: 1,
                exclude: 16_385,
                max: 16_384
            }
        );
        let page = engine
            .history(&start, &exclude[..MAX_RANGE - 1], 1)
            .await
            .unwrap();
        assert_eq!(page.rest.unwrap().exclude.len(), MAX_RANGE);
        // A page that ends the range gives no rest, however wide the frontier.
        let page = engine.history(&start, &exclude, 2).await.unwrap();
        assert_eq!(page.changesets.len(), 2);
        assert_eq!(page.rest, None);
    });
}
