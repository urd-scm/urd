//! Counting the node records queries read, to bound the cost of queries in tests.
//!
//! Only built with the `count-visits` feature. Without it, nothing is counted, and
//! counting costs nothing.
//!
//! Every read of a node's record counts once, each time: a node read twice counts twice.
//! The count is kept per thread, so tests that run at the same time don't mix their
//! counts.
//!
//! ```
//! use urd_graph::{Graph, visits};
//! use urd_types::id::ChangesetId;
//!
//! let mut graph = Graph::new();
//! let (a, b) = (ChangesetId::of(b"a"), ChangesetId::of(b"b"));
//! graph.add(a, &[]).unwrap();
//! graph.add(b, &[a]).unwrap();
//! let (answer, read) = visits::count(|| graph.is_ancestor(a, b).unwrap());
//! assert!(answer);
//! assert!(read > 0);
//! ```

use std::cell::Cell;

thread_local! {
    static VISITS: Cell<u64> = const { Cell::new(0) };
}

/// Counts one read of a node's record.
pub(crate) fn visit() {
    VISITS.with(|visits| visits.set(visits.get().wrapping_add(1)));
}

/// Runs `f`, and returns its result with the number of node records that graph queries
/// read on this thread while it ran.
pub fn count<R>(f: impl FnOnce() -> R) -> (R, u64) {
    let before = VISITS.with(Cell::get);
    let result = f();
    let after = VISITS.with(Cell::get);
    (result, after.wrapping_sub(before))
}
