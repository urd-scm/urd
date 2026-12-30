//! Queries over sources that fail, that lack records, or that give wrong ones.
//!
//! A source that fails at its `n`th read makes a query fail with that error and no other,
//! for every `n` the query reaches, and reads nothing more. A source without a record makes
//! a query fail with [`QueryError::Unknown`] for an argument and [`QueryError::Missing`] for
//! a record another names. And no source, however wrong, makes a query loop or read
//! without bound: every hop is checked to go down, so every query ends, with an error or
//! an answer.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::histories;
use crate::sources;

use std::collections::BTreeMap;

use proptest::collection::vec;
use proptest::prelude::*;
use urd_graph::stored::{
    QueryError, Record, Records, first_parent_ancestor, is_ancestor, merge_bases, range,
};
use urd_types::id::ChangesetId;

use histories::{Case, case, criss_cross, merge_heavy, several_roots, side_branches};
use sources::{Capped, FailAt, Failed, Map, Strict, Without, now, stored};

/// One query, with its arguments.
#[derive(Clone, Debug)]
enum Query {
    IsAncestor(ChangesetId, ChangesetId),
    FirstParentAncestor(ChangesetId, u64),
    MergeBases(ChangesetId, ChangesetId),
    Range(Vec<ChangesetId>, Vec<ChangesetId>),
}

/// What a query answers. A range gives its changesets, and whether it ended within the
/// steps it was allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Answer {
    Bool(bool),
    One(Option<ChangesetId>),
    Many(Vec<ChangesetId>),
    Range(Vec<ChangesetId>, bool),
}

impl Query {
    /// The changesets given to the query.
    fn arguments(&self) -> Vec<ChangesetId> {
        match self {
            Self::IsAncestor(a, b) | Self::MergeBases(a, b) => vec![*a, *b],
            Self::FirstParentAncestor(id, _) => vec![*id],
            Self::Range(exclude, include) => exclude.iter().chain(include).copied().collect(),
        }
    }

    /// Runs the query over `source`; a range takes at most `steps` steps.
    fn run<R: Records>(&self, mut source: R, steps: usize) -> Result<Answer, QueryError<R::Error>> {
        now(async {
            Ok(match self {
                Self::IsAncestor(a, b) => Answer::Bool(is_ancestor(&mut source, *a, *b).await?),
                Self::FirstParentAncestor(id, n) => {
                    Answer::One(first_parent_ancestor(&mut source, *id, *n).await?)
                }
                Self::MergeBases(a, b) => Answer::Many(merge_bases(&mut source, *a, *b).await?),
                Self::Range(exclude, include) => {
                    let mut range = range(&mut source, exclude, include).await?;
                    let mut ids = Vec::new();
                    let mut ended = false;
                    while !ended && ids.len() < steps {
                        let next = range.next(&mut source).await?;
                        ended = next.is_none();
                        ids.extend(next);
                    }
                    Answer::Range(ids, ended)
                }
            })
        })
    }
}

/// The queries to try on `case`: each kind, on arguments from the picks.
fn queries(case: &Case) -> Vec<Query> {
    (0..4)
        .flat_map(|k| {
            let (a, b) = (case.pick(k), case.pick(k + 4));
            let n = u64::from(case.picks[k % case.picks.len()] % 8);
            [
                Query::IsAncestor(a, b),
                Query::IsAncestor(b, a),
                Query::FirstParentAncestor(a, n),
                Query::MergeBases(a, b),
                Query::Range(vec![b], vec![a, case.pick(k + 8)]),
                Query::Range(vec![], vec![a]),
            ]
        })
        .collect()
}

/// For each `n` up to the number of records a query reads, a source that fails at its
/// `n`th read makes the query fail with that error, after `n` reads; past that number, the
/// query answers as over a source that never fails.
fn check_failing_sources(case: &Case) -> Result<(), TestCaseError> {
    let graph = case.graph();
    for query in queries(case) {
        let mut strict = Strict::new(&graph);
        let answer = query.run(&mut strict, usize::MAX).unwrap();
        let reads = strict.read.len();
        for n in 1..=reads {
            let mut failing = FailAt::new(&graph, n);
            prop_assert_eq!(
                query.run(&mut failing, usize::MAX),
                Err(QueryError::Source(Failed(n))),
                "{:?}, failing at read {}",
                query,
                n
            );
            prop_assert_eq!(failing.reads, n, "{:?} read after the failure", query);
        }
        let mut failing = FailAt::new(&graph, reads + 1);
        prop_assert_eq!(query.run(&mut failing, usize::MAX), Ok(answer));
    }
    Ok(())
}

/// A range whose step fails takes it again, with the same source, and gives what a range
/// that never failed gives.
fn check_ranges_after_a_failure(case: &Case) -> Result<(), TestCaseError> {
    let graph = case.graph();
    for query in queries(case) {
        let Query::Range(exclude, include) = &query else {
            continue;
        };
        let mut strict = Strict::new(&graph);
        let Answer::Range(expected, true) = query.run(&mut strict, usize::MAX).unwrap() else {
            unreachable!("a range over the graph ends");
        };
        for n in 1..=strict.read.len() {
            // Fails once, at its `n`th read, then answers.
            let mut source = FailAt::new(&graph, n);
            let mut walk = match now(range(&mut source, exclude, include)) {
                Ok(walk) => walk,
                Err(error) => {
                    prop_assert_eq!(error, QueryError::Source(Failed(n)));
                    now(range(&mut source, exclude, include)).unwrap()
                }
            };
            let mut given = Vec::new();
            let mut failed = false;
            loop {
                match now(walk.next(&mut source)) {
                    Ok(Some(id)) => given.push(id),
                    Ok(None) => break,
                    Err(error) => {
                        prop_assert_eq!(error, QueryError::Source(Failed(n)));
                        prop_assert!(!failed, "failed twice");
                        failed = true;
                    }
                }
            }
            prop_assert_eq!(&given, &expected, "failing at read {}", n);
        }
    }
    Ok(())
}

/// Whether the record of `by` names `id`: as a parent or a pointer.
fn names(record: &Record, id: ChangesetId) -> bool {
    record.parents.contains(&id)
        || [record.p1_skew, record.skip_parent, record.skip_skew].contains(&Some(id))
}

/// Without any one record a query reads, the query fails: [`QueryError::Unknown`] if it
/// was given that changeset, else [`QueryError::Missing`], with a changeset whose record
/// names it.
fn check_missing_records(case: &Case) -> Result<(), TestCaseError> {
    let graph = case.graph();
    for query in queries(case) {
        let mut strict = Strict::new(&graph);
        query.run(&mut strict, usize::MAX).unwrap();
        for &missing in &strict.read {
            let source = Without {
                inner: &graph,
                missing,
            };
            let error = query.run(source, usize::MAX).unwrap_err();
            if query.arguments().contains(&missing) {
                prop_assert_eq!(error, QueryError::Unknown(missing), "{:?}", query);
            } else {
                let QueryError::Missing { id, needed_by } = error else {
                    return Err(TestCaseError::fail(format!("{query:?}: {error:?}")));
                };
                prop_assert_eq!(id, missing);
                prop_assert!(names(&stored(&graph, needed_by), id), "{:?}", query);
            }
        }
    }
    Ok(())
}

/// The records of `graph`, with fields changed by `changes`: each picks a changeset, a
/// field and a value, as `(changeset, field, value)`. Pointers and parents are changed to
/// other changesets of the graph, so cycles, pointers that go up and depths that lie all
/// come up.
fn corrupted(case: &Case, changes: &[(usize, u8, u64)]) -> Map {
    let graph = case.graph();
    let mut records: BTreeMap<ChangesetId, Record> = case
        .ids
        .iter()
        .map(|&id| (id, stored(&graph, id)))
        .collect();
    let pick = |value: u64| case.ids[usize::try_from(value).unwrap() % case.ids.len()];
    for &(at, field, value) in changes {
        let record = records.get_mut(&case.ids[at % case.ids.len()]).unwrap();
        match field % 8 {
            0 => {
                if let Some(parent) = record.parents.first_mut() {
                    *parent = pick(value);
                }
            }
            1 => {
                if let Some(parent) = record.parents.last_mut() {
                    *parent = pick(value);
                }
            }
            2 => record.generation = value % 64,
            3 => record.p1_depth = value % 64,
            4 => record.p1_skew = Some(pick(value)),
            5 => record.skip_parent = Some(pick(value)),
            6 => record.skip_depth = value % 64,
            _ => record.skip_skew = Some(pick(value)),
        }
    }
    Map(records)
}

/// Over a source with wrong records, every query ends, with an error or an answer, having
/// read each record at most once (a range, which forgets records, at most twice).
fn check_wrong_records(case: &Case, changes: &[(usize, u8, u64)]) -> Result<(), TestCaseError> {
    let map = corrupted(case, changes);
    let records = map.0.len();
    for query in queries(case) {
        let cap = if matches!(query, Query::Range(..)) {
            2 * records + 2
        } else {
            records
        };
        let mut source = Capped::new(map.clone(), cap);
        if let Ok(Answer::Range(given, ended)) = query.run(&mut source, records + 1) {
            prop_assert!(
                ended,
                "{:?} gave {} changesets of {}",
                query,
                given.len(),
                records
            );
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn failing_sources_fail_queries_with_their_error(
        case in prop_oneof![case(side_branches()), case(criss_cross()), case(several_roots())],
    ) {
        check_failing_sources(&case)?;
    }

    #[test]
    fn a_range_takes_a_failed_step_again(
        case in prop_oneof![case(side_branches()), case(merge_heavy()), case(several_roots())],
    ) {
        check_ranges_after_a_failure(&case)?;
    }

    #[test]
    fn missing_records_fail_queries_with_both_ids(
        case in prop_oneof![case(side_branches()), case(criss_cross()), case(several_roots())],
    ) {
        check_missing_records(&case)?;
    }
}

proptest! {
    #[test]
    fn every_query_over_wrong_records_ends(
        case in prop_oneof![case(merge_heavy()), case(criss_cross()), case(several_roots())],
        changes in vec((any::<usize>(), any::<u8>(), any::<u64>()), 1..6),
    ) {
        check_wrong_records(&case, &changes)?;
    }
}

/// The id of a hand-made record.
fn id(name: &str) -> ChangesetId {
    ChangesetId::of(name.as_bytes())
}

/// The record of a changeset with one parent, `parent`, at `generation` and at `depth` in
/// both trees, with the jump pointers `skew`.
fn child(parent: &str, generation: u64, depth: u64, skew: &str) -> Record {
    Record {
        parents: vec![id(parent)],
        generation,
        p1_depth: depth,
        p1_skew: Some(id(skew)),
        skip_parent: Some(id(parent)),
        skip_depth: depth,
        skip_skew: Some(id(skew)),
    }
}

/// Every query that has to read past `start` over `records` fails with
/// [`QueryError::Inconsistent`], at `wrong`; `root` is a root of `records`, below `start`.
fn assert_inconsistent(records: &[(&str, Record)], start: &str, root: &str, wrong: &str) {
    let map = Map(records
        .iter()
        .map(|(name, record)| (id(name), record.clone()))
        .collect());
    let (start, root) = (id(start), id(root));
    let inconsistent = Err(QueryError::Inconsistent { id: id(wrong) });
    for query in [
        Query::IsAncestor(root, start),
        Query::FirstParentAncestor(start, 1),
        Query::MergeBases(start, root),
        Query::Range(vec![], vec![start]),
        Query::Range(vec![start], vec![root]),
    ] {
        let mut source = Capped::new(map.clone(), records.len());
        assert_eq!(
            query.run(&mut source, records.len() + 1),
            inconsistent,
            "{query:?}"
        );
    }
}

#[test]
fn a_cycle_is_inconsistent() {
    // `x` and `y` are each other's parent, and both claim generation 3; the root `r` is
    // another root, so the queries have to go down from `x`.
    assert_inconsistent(
        &[
            ("r", Record::ROOT),
            ("x", child("y", 3, 1, "y")),
            ("y", child("x", 3, 1, "x")),
        ],
        "x",
        "r",
        "x",
    );
}

#[test]
fn a_pointer_that_goes_up_is_inconsistent() {
    // `x` at generation 2 has `p` as its parent, which claims generation 5.
    assert_inconsistent(
        &[
            ("r", Record::ROOT),
            ("q", child("r", 4, 1, "r")),
            (
                "p",
                Record {
                    parents: vec![id("q")],
                    ..child("q", 5, 1, "q")
                },
            ),
            ("x", child("p", 2, 1, "p")),
        ],
        "x",
        "r",
        "x",
    );
}

#[test]
fn a_parent_of_a_higher_generation_is_inconsistent_whatever_its_depth() {
    // `x` is at depth 3 and its parent `p` at depth 2, as it must be, but `p` claims a
    // generation above that of `x`. The jump of `x` goes to the root, past `p`: its first
    // parent is reached by the step up alone, which must check the generation itself.
    let records = [
        ("r", Record::ROOT),
        ("q", child("r", 2, 1, "r")),
        ("p", child("q", 9, 2, "q")),
        ("x", child("p", 5, 3, "r")),
    ];
    let map = Map(records
        .iter()
        .map(|(name, record)| (id(name), record.clone()))
        .collect());
    for (name, record) in &records {
        assert_eq!(record.check(), Ok(()), "`{name}` agrees with itself");
    }
    let mut source = Capped::new(map, records.len());
    assert_eq!(
        Query::FirstParentAncestor(id("x"), 1).run(&mut source, records.len() + 1),
        Err(QueryError::Inconsistent { id: id("x") })
    );
}

#[test]
fn a_generation_that_is_not_one_above_the_parents_is_inconsistent() {
    // `x` claims generation 7 over its only parent `p`, of generation 2: lower, as a step
    // up must be, but not the one below. Its depths are right, and each record agrees with
    // itself. A range lists the parents of `x`, and must refuse it there: it is the rule
    // that keeps a walk over parents going down, one generation at a time.
    let records = [
        ("r", Record::ROOT),
        ("p", child("r", 2, 1, "r")),
        ("x", child("p", 7, 2, "p")),
    ];
    let map = Map(records
        .iter()
        .map(|(name, record)| (id(name), record.clone()))
        .collect());
    for (name, record) in &records {
        assert_eq!(record.check(), Ok(()), "`{name}` agrees with itself");
    }
    let mut source = Capped::new(map, records.len());
    assert_eq!(
        Query::Range(vec![], vec![id("x")]).run(&mut source, records.len() + 1),
        Err(QueryError::Inconsistent { id: id("x") })
    );
}

#[test]
fn a_depth_that_lies_is_inconsistent() {
    // `x` is at depth 2, but its parent `p` claims depth 4, two levels too deep, though its
    // generation is below that of `x`. Each record agrees with itself; `p` lies about `q`
    // too, but no query gets that far.
    let p = Record {
        parents: vec![id("q")],
        generation: 9,
        p1_depth: 4,
        p1_skew: Some(id("q")),
        skip_parent: Some(id("q")),
        skip_depth: 4,
        skip_skew: Some(id("q")),
    };
    assert_inconsistent(
        &[
            ("r", Record::ROOT),
            ("q", child("r", 8, 1, "r")),
            ("p", p),
            ("x", child("p", 10, 2, "p")),
        ],
        "x",
        "r",
        "x",
    );
}

#[test]
fn a_record_that_contradicts_itself_is_inconsistent() {
    // `p` has a parent but the generation of a root.
    let p = Record {
        generation: 1,
        ..child("r", 2, 1, "r")
    };
    assert_inconsistent(
        &[("r", Record::ROOT), ("p", p), ("x", child("p", 3, 2, "p"))],
        "x",
        "r",
        "p",
    );
}
