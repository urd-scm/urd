//! The cost of queries on a long line, counted in node records read, not in time.
//!
//! A long line is the common case at its largest: changes land on the main line by
//! rebase. On a line of `n` nodes, each query must read a number of records bounded by a
//! small multiple of log2(n), plus the size of its result.
//!
//! The bounds come from one fact about the jump pointers: a search along them from depth
//! `d` takes at most 3·⌈log2(d + 1)⌉ steps, and at most ⌈log2(d + 1)⌉ to the root
//! (checked exhaustively up to depth 2048, where the worst is 28 steps, and on samples up
//! to depth 2^20, where it is 55). A step reads at most two records: the jump target, and
//! the parent when the search doesn't jump.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::sync::OnceLock;

use urd_graph::{Graph, visits};
use urd_types::Hash;
use urd_types::id::ChangesetId;

/// The length of the line the bounds are asserted on.
const MILLION: u64 = 1_000_000;

/// The length of the side branch, and the node of the line it forks from: far back, a
/// thousand nodes above the root, almost a million below the tip.
const BRANCH: u64 = 8;
const FORK: u64 = 1000;

/// A uniform id for node `i`, from splitmix64: as uniform as a hash, and cheaper.
fn id(i: u64) -> ChangesetId {
    let mut state = i;
    let mut bytes = [0; 32];
    for chunk in bytes.as_chunks_mut::<8>().0 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        *chunk = (z ^ (z >> 31)).to_le_bytes();
    }
    ChangesetId::from_hash(Hash::from_bytes(bytes))
}

/// The line `id(0)` to `id(len - 1)`, each node the parent of the next.
fn line(len: u64) -> Graph {
    let mut graph = Graph::new();
    graph.add(id(0), &[]).unwrap();
    for i in 1..len {
        graph.add(id(i), &[id(i - 1)]).unwrap();
    }
    graph
}

/// The line, and the same line with a short side branch of `BRANCH` nodes
/// `id(len)`, `id(len + 1)`, ... forked from `id(FORK)`.
struct Line {
    len: u64,
    graph: Graph,
}

impl Line {
    fn new(len: u64) -> Self {
        let mut graph = line(len);
        let mut tip = id(FORK);
        for j in 0..BRANCH {
            graph.add(id(len + j), &[tip]).unwrap();
            tip = id(len + j);
        }
        Self { len, graph }
    }

    fn tip(&self) -> ChangesetId {
        id(self.len - 1)
    }

    fn branch_tip(&self) -> ChangesetId {
        id(self.len + BRANCH - 1)
    }

    /// ⌈log2(len)⌉: the depths are below `len`, so every search takes at most this many
    /// steps, three times over.
    fn log(&self) -> u64 {
        u64::from(self.len.next_power_of_two().trailing_zeros())
    }
}

/// The line of a million nodes, built once for all the tests of this file.
fn million() -> &'static Line {
    static LINE: OnceLock<Line> = OnceLock::new();
    LINE.get_or_init(|| Line::new(MILLION))
}

/// Checks the cost of each query on `line` against its bound, and returns the counts.
fn check_costs(line: &Line) -> Vec<(&'static str, u64, u64)> {
    let graph = &line.graph;
    let log = line.log();
    let (root, tip) = (id(0), line.tip());
    let mut costs = Vec::new();
    let mut check = |name: &'static str, visits: u64, bound: u64| {
        assert!(
            visits <= bound,
            "{name}: {visits} records read, bound {bound}"
        );
        costs.push((name, visits, bound));
    };

    // Two reads for the generations; then one search along the skip tree, which on a line
    // is the line itself, from the tip to the root: jumps only, one read each, plus the
    // tip's own record.
    let (answer, visits) = visits::count(|| graph.is_ancestor(root, tip).unwrap());
    assert!(answer);
    check("is_ancestor(root, tip)", visits, log + 3);

    // The generations alone answer.
    let (answer, visits) = visits::count(|| graph.is_ancestor(tip, root).unwrap());
    assert!(!answer);
    check("is_ancestor(tip, root)", visits, 2);

    // A search that stops halfway: at most 3·log steps of two reads.
    let middle = id(line.len / 2 + 12_345);
    let (answer, visits) = visits::count(|| graph.is_ancestor(middle, tip).unwrap());
    assert!(answer);
    check("is_ancestor(middle, tip)", visits, 6 * log + 3);

    // One search along the first-parent chain, to the root: jumps only.
    let (answer, visits) =
        visits::count(|| graph.first_parent_ancestor(tip, line.len - 1).unwrap());
    assert_eq!(answer, Some(root));
    check("first_parent_ancestor(tip, len - 1)", visits, log + 2);

    // Anywhere else on the chain: at most 3·log steps of two reads.
    let (answer, visits) = visits::count(|| graph.first_parent_ancestor(tip, 777_777).unwrap());
    assert_eq!(answer, Some(id(line.len - 1 - 777_777)));
    check("first_parent_ancestor(tip, 777_777)", visits, 6 * log + 2);

    // Three searches, at most 3·log steps of two reads each: the tip down to the depth of
    // the branch, then both up to their nearest common ancestor in the skip tree, then the
    // tip lowered to the generation of the branch. Then the two-colour search walks the
    // branch and the line beside it, down to the fork: two reads per node, for at most
    // BRANCH nodes a side. A few more reads for generations and the result.
    let (answer, visits) = visits::count(|| graph.merge_bases(tip, line.branch_tip()).unwrap());
    assert_eq!(answer, vec![id(FORK)]);
    check(
        "merge_bases(tip, branch tip)",
        visits,
        18 * log + 4 * BRANCH + 16,
    );

    // The result is ten nodes: two reads each, for its parents, and nothing else, since
    // the excluded side is already low enough. Two reads to start.
    let start = graph.first_parent_ancestor(tip, 10).unwrap().unwrap();
    let (answer, visits) =
        visits::count(|| graph.range(&[start], &[tip]).unwrap().collect::<Vec<_>>());
    assert_eq!(
        answer,
        (0..10).map(|i| id(line.len - 1 - i)).collect::<Vec<_>>()
    );
    check("range(tip~10..tip)", visits, 2 + 2 * 10);

    // Empty: the excluded tip is lowered to the included node once, at most 3·log steps of
    // two reads.
    let (answer, visits) = visits::count(|| graph.range(&[tip], &[start]).unwrap().count());
    assert_eq!(answer, 0);
    check("range(tip..tip~10)", visits, 6 * log + 3);

    // A range is lazy: the first ten of a million cost what ten cost.
    let (answer, visits) = visits::count(|| graph.range(&[], &[tip]).unwrap().take(10).count());
    assert_eq!(answer, 10);
    check("range(..tip).take(10)", visits, 1 + 2 * 10);

    costs
}

#[test]
fn queries_on_a_line_of_a_million_read_few_records() {
    let costs = check_costs(million());
    for (name, visits, bound) in costs {
        println!("{name}: {visits} records read (bound {bound})");
    }
}

/// The heap bytes per node of a line of `len` nodes.
fn bytes_per_node(line: &Line) -> f64 {
    let bytes = line.graph.heap_bytes();
    #[allow(clippy::cast_precision_loss, reason = "a measure, not an exact count")]
    let per_node = bytes as f64 / line.graph.len() as f64;
    println!(
        "{} nodes: {bytes} heap bytes, {per_node:.1} per node",
        line.graph.len()
    );
    per_node
}

#[test]
fn a_line_of_a_million_takes_few_bytes_per_node() {
    // A 32-byte record and a 32-byte id per node, plus 4 bytes per slot of the id table,
    // which is at most three quarters full and so has 2^21 slots for a million nodes: 8.4
    // bytes per node. Buffers grow by doubling: a million nodes fill 2^20 places, 5% more.
    // About 75.5 bytes per node in all.
    assert!(bytes_per_node(million()) <= 80.0);
}

#[test]
#[ignore = "builds ten million nodes: run it in release, with --ignored --nocapture"]
fn a_line_of_ten_million() {
    let line = Line::new(10 * MILLION);
    let costs = check_costs(&line);
    for (name, visits, bound) in costs {
        println!("{name}: {visits} records read (bound {bound})");
    }
    // As for a million, but the id table has 2^24 slots for ten million nodes (6.7 bytes
    // per node) and the buffers 2^24 places (68% more than ten million).
    assert!(bytes_per_node(&line) <= 115.0);
}
