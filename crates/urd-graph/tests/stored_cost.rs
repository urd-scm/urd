//! The cost of computing records over a source of records, counted in records read from
//! the source.
//!
//! The record of a changeset with one parent reads at most two records beyond the parent's
//! own, and that of a merge a small multiple of log2 of the depth. Each record is read at
//! most once, and the source of these tests fails the test on a second read. The depth of a
//! jump target depends only on the depth, so a search along the jump pointers to a given
//! depth reads only the nodes it goes to, one record per step.
//!
//! A search along the jump pointers from depth `d` takes at most 3·⌈log2(d + 1)⌉ steps, and
//! at most ⌈log2(d + 1)⌉ to the root.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod sources;

use std::sync::OnceLock;

use urd_graph::Graph;
use urd_graph::stored::{Record, new_record};
use urd_types::Hash;
use urd_types::id::ChangesetId;

use sources::{Strict, now, stored};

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

/// The line `id(0)` to `id(len - 1)`, each node the parent of the next, with a short side
/// branch of `BRANCH` nodes `id(len)`, `id(len + 1)`, ... forked from `id(FORK)`.
struct Line {
    len: u64,
    graph: Graph,
}

impl Line {
    fn new(len: u64) -> Self {
        let mut graph = Graph::new();
        graph.add(id(0), &[]).unwrap();
        for i in 1..len {
            graph.add(id(i), &[id(i - 1)]).unwrap();
        }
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

/// The costs measured, with their bounds, and a check that each is within its bound.
#[derive(Default)]
struct Costs(Vec<(String, u64, u64)>);

impl Costs {
    fn check(&mut self, name: &str, reads: u64, bound: u64) {
        assert!(
            reads <= bound,
            "{name}: {reads} records read, bound {bound}"
        );
        self.0.push((name.to_owned(), reads, bound));
    }

    fn print(&self) {
        for (name, reads, bound) in &self.0 {
            println!("{name}: {reads} records read (bound {bound})");
        }
    }
}

/// The record of a new changeset with `parents`, from the records of `graph`, with the
/// records read beyond the parents' own.
fn new_record_cost(graph: &Graph, parents: &[ChangesetId]) -> (Record, u64) {
    let parents: Vec<(ChangesetId, Record)> = parents
        .iter()
        .map(|&parent| (parent, stored(graph, parent)))
        .collect();
    let mut source = Strict::new(graph);
    let record = now(new_record(&mut source, &parents)).unwrap();
    (record, source.count())
}

/// Checks the cost of the records of new changesets on `line` against their bounds.
fn check_costs(line: &Line) -> Costs {
    let log = line.log();
    let tip = line.tip();
    let mut costs = Costs::default();

    // One parent: at most the jump target of the parent on each tree. On a line the two
    // trees are one, and so are the two jump targets: one read.
    let (_, reads) = new_record_cost(&line.graph, &[tip]);
    costs.check("new_record(child of tip)", reads, 1);
    let (_, reads) = new_record_cost(&line.graph, &[line.branch_tip()]);
    costs.check("new_record(child of branch tip)", reads, 1);

    // A merge: the nearest common ancestor of its parents in the skip tree, the tip brought
    // down to the depth of the branch, at most 3·log steps of one read, here fewer than
    // 2·log; then both up a few steps of two reads, to the fork; then the jump target of
    // the fork. 43 reads, measured.
    for parents in [[tip, line.branch_tip()], [line.branch_tip(), tip]] {
        let (record, reads) = new_record_cost(&line.graph, &parents);
        assert_eq!(record.skip_parent, Some(id(FORK)));
        costs.check(
            "new_record(merge of tip and branch tip)",
            reads,
            2 * log + 8,
        );
    }
    costs
}

#[test]
fn new_records_on_a_line_of_a_million_read_few_records() {
    check_costs(million()).print();
}

#[test]
fn the_records_of_a_line_of_a_million_cost_one_read_each() {
    // Each node's record computed from its parent's, as the graph's own: every node of the
    // first 2^16, then every 61st.
    let line = million();
    let mut worst = 0;
    for i in (1..1 << 16).chain((1 << 16..line.len).step_by(61)) {
        let (record, reads) = new_record_cost(&line.graph, &[id(i - 1)]);
        assert_eq!(record, stored(&line.graph, id(i)), "the record of node {i}");
        worst = worst.max(reads);
    }
    // On a line the two trees are one, and so are the jump targets of the parent.
    println!("the worst record of a node with one parent read {worst} records");
    assert_eq!(worst, 1);
}

/// A main line of `len` changesets, in which every 64th merges a branch of two changesets,
/// forked from the main line further and further back: 1, 2, 4, ... up to 2^16 changesets
/// below, then again. Each changeset with its parents, parents first.
fn ladder(len: u64) -> Vec<(ChangesetId, Vec<ChangesetId>)> {
    let branch = |k: u64| id((1 << 40) + k);
    let mut nodes = vec![(id(0), vec![])];
    let mut forks = 0;
    for i in 1..len {
        if i % 64 != 0 {
            nodes.push((id(i), vec![id(i - 1)]));
            continue;
        }
        let back = (1 << (forks % 17)).min(i);
        forks += 1;
        nodes.push((branch(2 * i), vec![id(i - back)]));
        nodes.push((branch(2 * i + 1), vec![branch(2 * i)]));
        let parents = if forks % 2 == 0 {
            vec![id(i - 1), branch(2 * i + 1)]
        } else {
            vec![branch(2 * i + 1), id(i - 1)]
        };
        nodes.push((id(i), parents));
    }
    nodes
}

#[test]
fn the_records_of_merges_read_a_few_times_log2_of_the_depth() {
    // Each record computed from the graph's records of its parents, as the graph's own. A
    // merge reads at most 3·log steps of one read down one side, then two reads a step for
    // both sides together, where log is the number of bits of the deepest skip depth among
    // its parents: here the worst is 41 reads, for 9 bits.
    let nodes = ladder(1 << 17);
    let mut graph = Graph::new();
    for (node, parents) in &nodes {
        graph.add(*node, parents).unwrap();
    }
    let mut worst = 0;
    for (node, parents) in &nodes {
        let (record, reads) = new_record_cost(&graph, parents);
        assert_eq!(record, stored(&graph, *node));
        let depth = parents
            .iter()
            .map(|&parent| stored(&graph, parent).skip_depth)
            .max()
            .unwrap_or(0);
        let log = u64::from(depth.bit_width());
        let bound = if parents.len() > 1 { 5 * log + 2 } else { 2 };
        assert!(reads <= bound, "{reads} records read, bound {bound}");
        if parents.len() > 1 {
            worst = worst.max(reads);
        }
    }
    println!("the worst record of a merge read {worst} records");
}

#[test]
#[ignore = "builds ten million nodes: run it in release, with --ignored --nocapture"]
fn a_line_of_ten_million() {
    check_costs(&Line::new(10 * MILLION)).print();
}
