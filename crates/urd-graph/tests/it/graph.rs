//! Specification of `urd_graph::Graph`: adding changesets, lookups, records, queries and
//! errors, on small histories drawn by hand.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_graph::{Graph, GraphError, Range, Record};
use urd_types::id::ChangesetId;

fn id(name: &str) -> ChangesetId {
    ChangesetId::of(name.as_bytes())
}

fn ids(names: &[&str]) -> Vec<ChangesetId> {
    names.iter().map(|name| id(name)).collect()
}

/// A graph of `(name, parents)` pairs, added in order.
fn graph(nodes: &[(&str, &[&str])]) -> Graph {
    let mut graph = Graph::new();
    for (name, parents) in nodes {
        assert!(graph.add(id(name), &ids(parents)).unwrap(), "{name} is new");
    }
    graph
}

/// The nodes `n0` to `n<len - 1>`, each the parent of the next.
fn line(len: usize) -> Graph {
    let mut graph = Graph::new();
    for i in 0..len {
        let parents = if i == 0 {
            vec![]
        } else {
            vec![id(&format!("n{}", i - 1))]
        };
        graph.add(id(&format!("n{i}")), &parents).unwrap();
    }
    graph
}

/// The skip-tree ancestors of `name`, from its skip parent down.
fn skip_ancestors(graph: &Graph, name: &str) -> Vec<ChangesetId> {
    let mut chain = Vec::new();
    let mut next = graph.record(id(name)).unwrap().skip_parent;
    while let Some(node) = next {
        chain.push(node);
        next = graph.record(node).unwrap().skip_parent;
    }
    chain
}

#[test]
fn an_empty_graph() {
    let graph = Graph::new();
    assert_eq!(graph.len(), 0);
    assert!(graph.is_empty());
    assert!(!graph.contains(id("a")));
    assert_eq!(format!("{graph:?}"), "Graph { len: 0, .. }");
    assert_eq!(format!("{:?}", Graph::default()), format!("{graph:?}"));
}

#[test]
fn a_graph_can_be_read_from_several_threads() {
    fn shared<T: Send + Sync + Clone>() {}
    shared::<Graph>();
    shared::<Range<'static>>();
    shared::<GraphError>();
}

#[test]
fn the_seed_changes_no_answer() {
    let nodes: &[(&str, &[&str])] = &[
        ("r", &[]),
        ("a", &["r"]),
        ("b", &["r"]),
        ("m", &["a", "b"]),
        ("n", &["b", "a"]),
        ("t", &["m", "n"]),
    ];
    let plain = graph(nodes);
    for seed in [0, 1, 2, 0x5eed, u64::MAX] {
        let mut seeded = Graph::with_seed(seed);
        for (name, parents) in nodes {
            assert!(seeded.add(id(name), &ids(parents)).unwrap());
        }
        for (name, _) in nodes {
            let id = id(name);
            assert_eq!(seeded.record(id).unwrap(), plain.record(id).unwrap());
            assert_eq!(seeded.parents(id).unwrap(), plain.parents(id).unwrap());
        }
        assert_eq!(
            seeded.merge_bases(id("m"), id("n")).unwrap(),
            plain.merge_bases(id("m"), id("n")).unwrap()
        );
        assert_eq!(
            seeded.range(&[], &[id("t")]).unwrap().collect::<Vec<_>>(),
            plain.range(&[], &[id("t")]).unwrap().collect::<Vec<_>>()
        );
    }
}

#[test]
fn every_seed_finds_every_node_as_the_table_grows() {
    for seed in [0, 1, u64::MAX] {
        let mut graph = Graph::with_seed(seed);
        let names: Vec<String> = (0..500).map(|i| format!("n{i}")).collect();
        for (i, name) in names.iter().enumerate() {
            let parents: Vec<ChangesetId> = i
                .checked_sub(1)
                .map(|p| id(&names[p]))
                .into_iter()
                .collect();
            graph.add(id(name), &parents).unwrap();
            assert!(names[..=i].iter().all(|known| graph.contains(id(known))));
            assert!(!graph.contains(id("absent")));
        }
        assert_eq!(graph.len(), 500);
    }
}

#[test]
fn adding_a_root_and_a_child() {
    let mut graph = Graph::new();
    assert_eq!(graph.add(id("a"), &[]), Ok(true));
    assert_eq!(graph.add(id("b"), &[id("a")]), Ok(true));
    assert_eq!(graph.len(), 2);
    assert!(!graph.is_empty());
    assert!(graph.contains(id("a")));
    assert!(graph.contains(id("b")));
    assert_eq!(graph.parents(id("a")), Ok(vec![]));
    assert_eq!(graph.parents(id("b")), Ok(vec![id("a")]));
}

#[test]
fn adding_the_same_node_again_does_nothing() {
    let mut graph = graph(&[("a", &[]), ("b", &[]), ("m", &["a", "b"])]);
    assert_eq!(graph.add(id("a"), &[]), Ok(false));
    assert_eq!(graph.add(id("m"), &ids(&["a", "b"])), Ok(false));
    assert_eq!(graph.len(), 3);
    assert_eq!(graph.parents(id("m")), Ok(ids(&["a", "b"])));
}

#[test]
fn adding_a_node_again_with_other_parents_is_an_error() {
    let mut graph = graph(&[("a", &[]), ("b", &[]), ("c", &["a"]), ("m", &["a", "b"])]);
    let differ = |name| {
        Err(GraphError::ParentsDiffer {
            changeset: id(name),
        })
    };
    assert_eq!(graph.add(id("a"), &[id("b")]), differ("a"));
    assert_eq!(graph.add(id("c"), &[]), differ("c"));
    assert_eq!(graph.add(id("c"), &[id("b")]), differ("c"));
    assert_eq!(graph.add(id("m"), &[id("a")]), differ("m"));
    // The order of parents is part of a changeset: the first parent is special.
    assert_eq!(graph.add(id("m"), &ids(&["b", "a"])), differ("m"));
    // Even a parent that is not in the graph: the node is known, its parents are not these.
    assert_eq!(graph.add(id("c"), &[id("x")]), differ("c"));
    assert_eq!(graph.len(), 4);
}

#[test]
fn a_missing_parent_is_an_error() {
    let mut graph = graph(&[("a", &[])]);
    let missing = |parent| {
        Err(GraphError::MissingParent {
            changeset: id("b"),
            parent: id(parent),
        })
    };
    assert_eq!(graph.add(id("b"), &[id("x")]), missing("x"));
    assert_eq!(graph.add(id("b"), &ids(&["a", "x"])), missing("x"));
    // The first missing parent is reported.
    assert_eq!(graph.add(id("b"), &ids(&["y", "a", "x"])), missing("y"));
    // A node can't be its own parent: it is not in the graph yet.
    assert_eq!(graph.add(id("b"), &ids(&["a", "b"])), missing("b"));
}

#[test]
fn a_duplicate_parent_is_an_error() {
    let mut graph = graph(&[("a", &[]), ("b", &[])]);
    let duplicate = |parent| {
        Err(GraphError::DuplicateParent {
            changeset: id("m"),
            parent: id(parent),
        })
    };
    assert_eq!(graph.add(id("m"), &ids(&["a", "a"])), duplicate("a"));
    assert_eq!(graph.add(id("m"), &ids(&["a", "b", "a"])), duplicate("a"));
    assert_eq!(graph.add(id("m"), &ids(&["b", "a", "b"])), duplicate("b"));
}

#[test]
fn a_failed_add_changes_nothing() {
    let mut graph = graph(&[("a", &[]), ("b", &["a"])]);
    let before = graph.heap_bytes();
    assert!(graph.add(id("m"), &ids(&["b", "a", "x"])).is_err());
    assert!(graph.add(id("m"), &ids(&["b", "a", "b"])).is_err());
    assert!(graph.add(id("b"), &[]).is_err());
    assert_eq!(graph.len(), 2);
    assert!(!graph.contains(id("m")));
    assert_eq!(graph.heap_bytes(), before);
    // The graph still works: the node can be added with good parents.
    assert_eq!(graph.add(id("m"), &ids(&["b", "a"])), Ok(true));
    assert_eq!(graph.parents(id("m")), Ok(ids(&["b", "a"])));
    assert_eq!(graph.generation(id("m")), Ok(3));
}

#[test]
fn unknown_ids_are_errors() {
    let graph = graph(&[("a", &[])]);
    let unknown = GraphError::UnknownChangeset(id("x"));
    assert_eq!(graph.parents(id("x")), Err(unknown));
    assert_eq!(graph.generation(id("x")), Err(unknown));
    assert_eq!(graph.record(id("x")), Err(unknown));
    assert_eq!(graph.is_ancestor(id("x"), id("a")), Err(unknown));
    assert_eq!(graph.is_ancestor(id("a"), id("x")), Err(unknown));
    assert_eq!(graph.first_parent_ancestor(id("x"), 0), Err(unknown));
    assert_eq!(graph.merge_bases(id("x"), id("a")), Err(unknown));
    assert_eq!(graph.merge_bases(id("a"), id("x")), Err(unknown));
    assert_eq!(graph.range(&[id("x")], &[id("a")]).err(), Some(unknown));
    assert_eq!(graph.range(&[id("a")], &[id("x")]).err(), Some(unknown));
    assert_eq!(graph.range(&[], &[id("a"), id("x")]).err(), Some(unknown));
}

/// The ids `range(exclude, include)` yields.
fn range(graph: &Graph, exclude: &[&str], include: &[&str]) -> Vec<ChangesetId> {
    graph.range(&ids(exclude), &ids(include)).unwrap().collect()
}

#[test]
fn ranges_of_a_fork() {
    //  r ─ a ─ b ─ c
    //       ╲
    //        x ─ y
    let graph = graph(&[
        ("r", &[]),
        ("a", &["r"]),
        ("b", &["a"]),
        ("c", &["b"]),
        ("x", &["a"]),
        ("y", &["x"]),
    ]);
    assert_eq!(range(&graph, &[], &["c"]), ids(&["c", "b", "a", "r"]));
    assert_eq!(range(&graph, &["y"], &["c"]), ids(&["c", "b"]));
    assert_eq!(range(&graph, &["c"], &["y"]), ids(&["y", "x"]));
    assert_eq!(range(&graph, &["a"], &["c"]), ids(&["c", "b"]));
    assert_eq!(range(&graph, &["c"], &["a"]), vec![], "all excluded");
    assert_eq!(range(&graph, &["c"], &["c"]), vec![]);
    assert_eq!(range(&graph, &[], &[]), vec![]);
    assert_eq!(range(&graph, &["c"], &[]), vec![]);
    assert_eq!(
        range(&graph, &["b"], &["c", "y"]),
        in_result_order(&graph, &["c", "y", "x"])
    );
    assert_eq!(range(&graph, &["b", "y"], &["c", "y"]), ids(&["c"]));
    assert_eq!(
        range(&graph, &["r", "r"], &["c", "c", "b"]),
        ids(&["c", "b", "a"]),
        "repeated ids count once"
    );
}

#[test]
fn ranges_order_equal_generations_by_id() {
    let graph = graph(&[
        ("r", &[]),
        ("a1", &["r"]),
        ("b1", &["r"]),
        ("a2", &["a1", "b1"]),
        ("b2", &["b1", "a1"]),
    ]);
    let all = range(&graph, &[], &["a2", "b2"]);
    let mut expected = in_result_order(&graph, &["a2", "b2", "a1", "b1"]);
    expected.push(id("r"));
    assert_eq!(all, expected);
    assert_eq!(
        range(&graph, &["a1"], &["a2", "b2"]),
        in_result_order(&graph, &["a2", "b2", "b1"])
    );
}

#[test]
fn ranges_across_roots() {
    //  r ─ m ─ x
    //     ╱
    //    s ─ y
    let graph = graph(&[
        ("r", &[]),
        ("s", &[]),
        ("m", &["r", "s"]),
        ("x", &["m"]),
        ("y", &["s"]),
    ]);
    assert_eq!(range(&graph, &["y"], &["x"]), ids(&["x", "m", "r"]));
    assert_eq!(
        range(&graph, &["r"], &["x"]),
        in_result_order(&graph, &["x", "m", "s"])
    );
    assert_eq!(range(&graph, &["x"], &["y"]), ids(&["y"]));
}

#[test]
fn a_range_ends_and_stays_ended() {
    let graph = line(5);
    let mut range = graph.range(&[id("n1")], &[id("n4")]).unwrap();
    assert_eq!(range.next(), Some(id("n4")));
    assert_eq!(range.next(), Some(id("n3")));
    assert_eq!(range.next(), Some(id("n2")));
    assert_eq!(range.next(), None);
    assert_eq!(range.next(), None);
    let _: &dyn std::iter::FusedIterator<Item = ChangesetId> = &range;
}

/// The ids of `names`, ordered as results are: generation descending, then id ascending.
fn in_result_order(graph: &Graph, names: &[&str]) -> Vec<ChangesetId> {
    let mut ids = ids(names);
    ids.sort_by_key(|&id| (std::cmp::Reverse(graph.generation(id).unwrap()), id));
    ids
}

#[test]
fn merge_bases_of_a_fork() {
    //  r ─ a ─ b ─ c
    //       ╲
    //        x ─ y
    let graph = graph(&[
        ("r", &[]),
        ("a", &["r"]),
        ("b", &["a"]),
        ("c", &["b"]),
        ("x", &["a"]),
        ("y", &["x"]),
    ]);
    let bases = |a, b| graph.merge_bases(id(a), id(b)).unwrap();
    assert_eq!(bases("c", "y"), ids(&["a"]));
    assert_eq!(bases("y", "c"), ids(&["a"]));
    assert_eq!(bases("b", "x"), ids(&["a"]));
    assert_eq!(bases("c", "c"), ids(&["c"]));
    assert_eq!(
        bases("a", "c"),
        ids(&["a"]),
        "an ancestor is the merge base"
    );
    assert_eq!(bases("c", "r"), ids(&["r"]));
}

#[test]
fn merge_bases_of_a_criss_cross() {
    //  r ─ a1 ─ a2
    //   ╲    ╲ ╱
    //    ╲    ╳
    //     ╲  ╱ ╲
    //      b1 ─ b2
    let graph = graph(&[
        ("r", &[]),
        ("a1", &["r"]),
        ("b1", &["r"]),
        ("a2", &["a1", "b1"]),
        ("b2", &["b1", "a1"]),
    ]);
    let both = in_result_order(&graph, &["a1", "b1"]);
    assert_eq!(graph.merge_bases(id("a2"), id("b2")), Ok(both.clone()));
    assert_eq!(graph.merge_bases(id("b2"), id("a2")), Ok(both));
}

#[test]
fn merge_bases_come_highest_generation_first() {
    //  r ─ p1 ─ p2 ─ a
    //   ╲          ╳
    //    q ─────── b
    let graph = graph(&[
        ("r", &[]),
        ("p1", &["r"]),
        ("p2", &["p1"]),
        ("q", &["r"]),
        ("a", &["p2", "q"]),
        ("b", &["q", "p2"]),
    ]);
    assert_eq!(graph.merge_bases(id("a"), id("b")), Ok(ids(&["p2", "q"])));
}

#[test]
fn merge_bases_across_roots() {
    // Two roots, merged; one line grows from the merge, one from a root.
    //  r ─ m ─ x
    //     ╱
    //    s ─ y
    let graph = graph(&[
        ("r", &[]),
        ("s", &[]),
        ("m", &["r", "s"]),
        ("x", &["m"]),
        ("y", &["s"]),
        ("t", &[]),
    ]);
    let bases = |a, b| graph.merge_bases(id(a), id(b)).unwrap();
    assert_eq!(bases("x", "y"), ids(&["s"]));
    assert_eq!(bases("y", "x"), ids(&["s"]));
    assert_eq!(bases("x", "r"), ids(&["r"]));
    assert_eq!(bases("x", "t"), vec![], "nothing in common");
    assert_eq!(bases("r", "s"), vec![]);
}

#[test]
fn merge_bases_above_the_skip_tree_bound() {
    // The skip parent of b is r, but the merge base of a and b is p, above it.
    //  r ─ p ─ a
    //   ╲   ╲
    //    q ─ b
    let graph = graph(&[
        ("r", &[]),
        ("p", &["r"]),
        ("q", &["r"]),
        ("a", &["p"]),
        ("b", &["q", "p"]),
    ]);
    assert_eq!(graph.record(id("b")).unwrap().skip_parent, Some(id("r")));
    assert_eq!(graph.merge_bases(id("a"), id("b")), Ok(ids(&["p"])));
}

#[test]
fn ancestry() {
    //  r ─ a ─ b ─ m
    //   ╲         ╱
    //    c ──────╯      s ─ t
    let graph = graph(&[
        ("r", &[]),
        ("a", &["r"]),
        ("b", &["a"]),
        ("c", &["r"]),
        ("m", &["b", "c"]),
        ("s", &[]),
        ("t", &["s"]),
    ]);
    let is_ancestor = |a, b| graph.is_ancestor(id(a), id(b)).unwrap();
    assert!(is_ancestor("m", "m"), "a node is its own ancestor");
    assert!(is_ancestor("b", "m"));
    assert!(is_ancestor("c", "m"), "through the second parent");
    assert!(is_ancestor("r", "m"));
    assert!(is_ancestor("r", "c"));
    assert!(!is_ancestor("m", "b"));
    assert!(!is_ancestor("c", "b"), "same generation, other line");
    assert!(!is_ancestor("a", "c"));
    assert!(!is_ancestor("s", "m"), "another root");
    assert!(!is_ancestor("r", "t"));
    assert!(is_ancestor("s", "t"));
}

#[test]
fn first_parent_ancestors() {
    let graph = graph(&[
        ("r", &[]),
        ("a", &["r"]),
        ("b", &["a"]),
        ("c", &["r"]),
        ("m", &["c", "b"]),
        ("n", &["m"]),
    ]);
    let ancestor = |name, n| graph.first_parent_ancestor(id(name), n).unwrap();
    assert_eq!(ancestor("n", 0), Some(id("n")));
    assert_eq!(ancestor("n", 1), Some(id("m")));
    assert_eq!(ancestor("n", 2), Some(id("c")), "the first parent of m");
    assert_eq!(ancestor("n", 3), Some(id("r")));
    assert_eq!(ancestor("n", 4), None);
    assert_eq!(ancestor("n", u64::MAX), None);
    assert_eq!(ancestor("r", 0), Some(id("r")));
    assert_eq!(ancestor("r", 1), None);

    let line = line(100);
    for n in 0..100 {
        assert_eq!(
            line.first_parent_ancestor(id("n99"), n).unwrap(),
            Some(id(&format!("n{}", 99 - n)))
        );
    }
    assert_eq!(line.first_parent_ancestor(id("n99"), 100).unwrap(), None);
}

#[test]
fn parents_keep_their_order() {
    let graph = graph(&[
        ("a", &[]),
        ("b", &[]),
        ("c", &[]),
        ("abc", &["a", "b", "c"]),
        ("cab", &["c", "a", "b"]),
    ]);
    assert_eq!(graph.parents(id("abc")), Ok(ids(&["a", "b", "c"])));
    assert_eq!(graph.parents(id("cab")), Ok(ids(&["c", "a", "b"])));
}

#[test]
fn generation_is_one_more_than_the_highest_parent() {
    let graph = graph(&[
        ("r", &[]),
        ("a", &["r"]),
        ("b", &["a"]),
        ("c", &["r"]),
        ("m", &["c", "b"]),
        ("s", &[]),
        ("t", &["s", "m"]),
    ]);
    let generation = |name| graph.generation(id(name)).unwrap();
    assert_eq!(generation("r"), 1);
    assert_eq!(generation("s"), 1);
    assert_eq!(generation("a"), 2);
    assert_eq!(generation("c"), 2);
    assert_eq!(generation("b"), 3);
    assert_eq!(generation("m"), 4);
    assert_eq!(generation("t"), 5);
}

#[test]
fn records_of_a_line() {
    let graph = line(9);
    // The depth of each node's jump target, from the rule
    // skew(n) = skew(skew(p)) if the two previous jumps are as long, else p.
    let skew_depths = [
        None,
        Some(0),
        Some(1),
        Some(0),
        Some(3),
        Some(4),
        Some(3),
        Some(0),
        Some(7),
    ];
    for (depth, skew_depth) in skew_depths.into_iter().enumerate() {
        let skew = skew_depth.map(|d| id(&format!("n{d}")));
        let depth = u32::try_from(depth).unwrap();
        // On a line, the skip tree is the first-parent chain.
        let expected = Record {
            generation: depth + 1,
            p1_depth: depth,
            p1_skew: skew,
            skip_parent: depth.checked_sub(1).map(|p| id(&format!("n{p}"))),
            skip_depth: depth,
            skip_skew: skew,
        };
        assert_eq!(
            graph.record(id(&format!("n{depth}"))),
            Ok(expected),
            "n{depth}"
        );
    }
}

#[test]
fn the_skip_parent_of_a_merge_is_the_lowest_common_dominator() {
    //  r ─ a ─ b ─ m ─ n
    //   ╲         ╱   ╱
    //    c ──────╯   ╱
    //     ╲         ╱
    //      d ──────╯
    let graph = graph(&[
        ("r", &[]),
        ("a", &["r"]),
        ("b", &["a"]),
        ("c", &["r"]),
        ("d", &["c"]),
        ("m", &["b", "c"]),
        ("n", &["m", "d"]),
    ]);
    assert_eq!(skip_ancestors(&graph, "m"), ids(&["r"]));
    assert_eq!(skip_ancestors(&graph, "n"), ids(&["r"]));
    assert_eq!(skip_ancestors(&graph, "d"), ids(&["c", "r"]));
    let m = graph.record(id("m")).unwrap();
    assert_eq!(m.skip_depth, 1);
    assert_eq!(m.p1_depth, 3);
    // At depth 3, the jump goes down to depth 0, as on a line.
    assert_eq!(m.p1_skew, Some(id("r")));
    assert_eq!(m.skip_skew, Some(id("r")));
}

#[test]
fn a_merge_with_one_parent_below_the_other_sits_on_that_parent() {
    let graph = graph(&[("r", &[]), ("a", &["r"]), ("b", &["a"]), ("m", &["b", "a"])]);
    assert_eq!(skip_ancestors(&graph, "m"), ids(&["a", "r"]));
}

#[test]
fn a_merge_of_separate_histories_starts_a_new_skip_tree() {
    let graph = graph(&[
        ("r", &[]),
        ("a", &["r"]),
        ("s", &[]),
        ("m", &["a", "s"]),
        ("n", &["m"]),
    ]);
    let m = graph.record(id("m")).unwrap();
    assert_eq!(m.skip_parent, None);
    assert_eq!(m.skip_depth, 0);
    assert_eq!(m.skip_skew, None);
    assert_eq!(m.p1_depth, 2);
    assert_eq!(skip_ancestors(&graph, "n"), ids(&["m"]));
    let r = graph.record(id("r")).unwrap();
    assert_eq!((r.p1_skew, r.skip_parent, r.skip_skew), (None, None, None));
}

#[test]
fn errors_display() {
    let a = id("a");
    let b = id("b");
    let cases = [
        (
            GraphError::UnknownChangeset(a),
            format!("unknown changeset {a}"),
        ),
        (
            GraphError::MissingParent {
                changeset: a,
                parent: b,
            },
            format!("changeset {a} has parent {b}, which is not in the graph"),
        ),
        (
            GraphError::DuplicateParent {
                changeset: a,
                parent: b,
            },
            format!("changeset {a} names parent {b} twice"),
        ),
        (
            GraphError::ParentsDiffer { changeset: a },
            format!("changeset {a} is already in the graph with other parents"),
        ),
        (
            GraphError::Full,
            "the graph holds as many changesets as it can".to_owned(),
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
        let _: &dyn std::error::Error = &error;
    }
}

#[test]
fn heap_bytes_grow_with_the_graph() {
    let small = line(10).heap_bytes();
    let large = line(1000).heap_bytes();
    assert!(small > 0);
    assert!(
        large > 10 * small,
        "{large} bytes for 1000 nodes, {small} for 10"
    );
}
