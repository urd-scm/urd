//! The graph of changesets, in memory.
//!
//! A [`Graph`] holds changesets and their parents, and nothing else: no files, no
//! metadata. It is the structure a server keeps for the history it serves often, and it
//! performs no I/O.
//!
//! # The model
//!
//! A node is a changeset, named by its [`ChangesetId`](urd_types::id::ChangesetId), with an
//! ordered list of distinct parents. The first parent is special: it is the line the
//! changeset continues, and the others are what it merges. A node may have any number of
//! parents. One without parents is a *root*, and a history may have several roots:
//! imported histories do.
//!
//! Nodes are added one at a time with [`Graph::add`], parents before children, and are
//! never removed. Inside, they are numbered in the order they come, and ids appear only at
//! the boundary. A node with one parent takes its fixed record, its id and a slot in the
//! map from ids, and nothing more.
//!
//! Parents are *below* their children: history grows upwards, and the roots are at the
//! bottom.
//!
//! # What each node records
//!
//! When a node is added, the graph computes these from its parents' records, once:
//!
//! | Field | Meaning |
//! |---|---|
//! | `generation` | 1 for a root, else 1 + the largest generation among the parents |
//! | `p1_depth` | the length of the first-parent chain from the node down to its root |
//! | `p1_skew` | a jump pointer along the first-parent chain |
//! | `skip_parent` | the node's parent in the skip tree, if any |
//! | `skip_depth` | its depth in the skip tree |
//! | `skip_skew` | a jump pointer along the skip tree |
//!
//! Generations strictly decrease along every path down, so a node is never an ancestor of
//! a node of the same or a lower generation.
//!
//! The records are a function of the graph alone: adding the same graph in another valid
//! order gives the same records, which [`Graph::record`] shows with ids in place of
//! internal numbers. So they can one day be stored as facts that never change.
//!
//! # Jump pointers
//!
//! Take a tree in which each node has a parent and a depth, 0 at a root. Each node keeps
//! one more pointer, to an ancestor, set when the node is added below its parent `p`:
//!
//! ```text
//! skew(n) = skew(skew(p))   if depth(p) − depth(skew(p)) == depth(skew(p)) − depth(skew(skew(p)))
//!           p               otherwise
//! ```
//!
//! where a root's pointer is the root itself (shown as `None` in a [`Record`]). This is the
//! skew-binary random-access list (Myers, *An applicative random-access stack*, 1983;
//! Okasaki, *Purely functional random-access lists*, 1995): written as a sum of numbers
//! of the form 2^k − 1, in which only the smallest term may repeat, the depth of a node
//! loses its smallest term along its jump. So the depth of `skew(n)` depends only on the
//! depth of `n`. On a line, the nodes at depths 1 to 8 jump to depths 0, 1, 0, 3, 4, 3, 0
//! and 7.
//!
//! - **An ancestor at a given depth `d`**: from `n`, jump to `skew(n)` when its depth is
//!   still at least `d`, else step to the parent. This takes at most about 3 log2(depth)
//!   steps (checked exhaustively up to depth 2048, where the worst is 28 steps, and on
//!   samples up to depth 2^20, where it is 55), and at most log2(depth + 1) to reach the
//!   root.
//! - **The farthest ancestor on which a test holds**, when the test holds on every node of
//!   a path up from `n` and fails beyond it: the same search, jumping when the test holds
//!   on the jump target, else stepping to the parent if the test holds there.
//! - **The nearest common ancestor** of two nodes (often called the lowest, with trees
//!   drawn root on top): bring both to the same depth, then climb both at once. When their
//!   jump targets differ, the common ancestor is beyond both targets, so both jump; when
//!   they are the same node, it is at most that far, so both step to their parent. Both
//!   stay at the same depth, because the depth of a jump target depends only on the depth.
//!   If both reach a root and still differ, they sit in different trees.
//!
//! The graph uses jump pointers on two trees: the **first-parent tree**, where each node's
//! parent is its first parent, and the skip tree.
//!
//! # The skip tree
//!
//! The skip tree turns the graph into a tree on the same nodes:
//!
//! - a node with one parent has that parent as its skip parent;
//! - a node with several parents has as skip parent the nearest common ancestor of its
//!   parents in the skip tree, or none if they sit in different skip trees;
//! - a root has none.
//!
//! **A node's skip-tree ancestors are exactly its dominators**: the nodes that every path
//! from it down to a root passes through. Here both include the node itself.
//!
//! *Proof*, by induction in the order nodes are added. A root's only path down is itself,
//! and it has no skip parent. Otherwise, every path from a node `n` down to a root goes on
//! through one of its parents, and every path from a parent down to a root extends to one
//! from `n`. So the dominators of `n` are `n` itself and the nodes that dominate every
//! parent: by induction, the nodes that are skip-tree ancestors of every parent. With one
//! parent, these are the parent's skip-tree ancestors. With several, they are the nodes
//! the parents' paths up the skip tree all share: the skip-tree ancestors of the parents'
//! nearest common ancestor, or none at all when the parents sit in different skip trees.
//! In each case they are the skip-tree ancestors of the skip parent of `n`.
//!
//! A skip parent is an ancestor, so generations strictly decrease along the skip tree too.
//! Two consequences make the skip tree useful:
//!
//! 1. **Jumping is safe.** Let `s` be a skip-tree ancestor of `n`. Every ancestor `x` of
//!    `n` whose generation is at most that of `s` is `s` itself or an ancestor of `s`.
//!    *Proof*: a path from `n` down to `x`, continued down to a root, passes through `s`.
//!    If `s` came after `x` on it, `s` would be an ancestor of `x`, of a lower generation
//!    than `x`, which is at most that of `s`: impossible. So `s` comes first, or is `x`,
//!    and `x` is `s` or below it. Hence a search that only cares about the ancestors of
//!    `n` at or below a generation `g` may replace `n` by its farthest skip-tree ancestor
//!    whose generation is still at least `g`, found with the jump pointers of the skip
//!    tree. If that is `n` itself, the search replaces `n` by its parents instead.
//! 2. **Merge bases are bounded.** Let `L` be the nearest common ancestor of `a` and `b`
//!    in the skip tree, when there is one. `L` dominates both, so it is a common ancestor.
//!    A common ancestor of a generation at most that of `L` is `L` or below `L`, by the
//!    first consequence. A common ancestor `c` of a higher generation has `L` below it:
//!    a path from `a` down through `c`, continued to a root, passes through `L`, after `c`
//!    because of their generations. So the merge bases are either `L` alone, or all
//!    strictly above the generation of `L`, and a search for them never needs to go below
//!    it. When `a` and `b` sit in different skip trees there is no such bound, and they may
//!    still share ancestors: two roots merged, then one line growing from the merge and one
//!    from one of the roots.
//!
//! # Queries
//!
//! Queries take ids and return ids. An id the graph doesn't hold is an error value, never
//! a panic. A query's cost is the number of node records it reads.
//!
//! - [`Graph::first_parent_ancestor`] (`id~n`) finds the ancestor at first-parent depth
//!   `p1_depth(id) − n` with the jump pointers of the first-parent tree.
//! - [`Graph::is_ancestor`]`(a, b)` is false at once when the generation of `a` is not
//!   below that of `b` (unless `a` is `b`). Otherwise a *frontier* starts as `{b}` and is
//!   *lowered* to the generation `g` of `a`: each node above `g`, highest first, is
//!   replaced by its farthest skip-tree ancestor whose generation is still at least `g`
//!   (the first consequence above), or by its parents when that is the node itself. The
//!   frontier holds each node once. When no node is left above `g`, `a` is an ancestor of
//!   `b` exactly when the frontier holds it, since no other node of the frontier can
//!   reach a node of generation `g`. On a line the frontier is a single node, and lowering
//!   it is one search along the skip tree.
//! - [`Graph::merge_bases`]`(a, b)` finds `L`, the nearest common ancestor of `a` and `b`
//!   in the skip tree, and answers `[L]` at once when `L` is `a` or `b`. Otherwise it
//!   lowers `{a}` and `{b}` to the lower of their two generations, since no common
//!   ancestor is above either, and runs the classic two-colour search from both frontiers:
//!   nodes are taken highest generation first and pass their colours to their parents; a
//!   node taken with both colours is a merge base unless it is *stale*, reached from a
//!   merge base already found, and it passes its colours on as stale. Taking nodes in
//!   generation order means a node is taken only after every node that can reach it, with
//!   all the colours it will ever get: so a common ancestor below another one is always
//!   stale when it is taken, and a maximal one never is. The search leaves out every node at or below the generation of `L` (the second
//!   consequence), and stops early once no waiting node carries one of the colours
//!   without being stale. If it finds nothing, the merge base is `L`, or there is none.
//! - [`Graph::range`]`(exclude, include)` walks the included side with a queue ordered like
//!   its result, generation descending then id ascending, and keeps the excluded side as
//!   a frontier lowered to the generation of each node the queue gives. A node is
//!   excluded exactly when the lowered frontier holds it; it is then skipped and its
//!   parents are not queued. Otherwise it is yielded and its parents are queued. The
//!   [`Range`] is lazy: each step does only the work its node needs.
//!
//! All the results are ordered by generation and id, never by the order of a hash map or
//! of internal numbers, so they are a function of the graph alone too.
//!
//! # Cost and memory
//!
//! On a line of `n` nodes, the common case at its largest, each query reads a number of
//! records bounded by a small multiple of log2(n), plus the size of its result. With the
//! `count-visits` feature, the `visits` module counts the records queries read, and the
//! tests of this crate assert these bounds on a line of a million nodes. Without the
//! feature, nothing is counted.
//!
//! A node takes a 32-byte record and its 32-byte id. Ids map to nodes through a table of
//! 4-byte indexes, at most three quarters full, and a merge takes 4 bytes for each parent
//! beyond the first. A line of a million nodes takes about 76 bytes per node, buffers
//! included: [`Graph::heap_bytes`] measures it.
//!
//! # Records as bytes
//!
//! The records of a changeset are a function of the graph alone, so they can be stored
//! once, beside the changeset, and never changed. A [`stored::Record`] is what is stored:
//! the changeset's parents and its records, with 64-bit counts, since a stored history is
//! not bounded by what one process numbers.
//!
//! Its bytes are canonical CBOR, as [`urd_types::cbor`] writes it: a map with integer
//! keys, a field left out when it is empty, zero or `None`. There is no envelope: a record
//! is not an object, and what stores it versions it.
//!
//! | Key | Field | Value |
//! |---:|---|---|
//! | 0 | `parents` | list of 32-byte ids, in order |
//! | 1 | `generation` | unsigned |
//! | 2 | `p1_depth` | unsigned |
//! | 3 | `p1_skew` | 32 bytes |
//! | 4 | `skip_parent` | 32 bytes |
//! | 5 | `skip_depth` | unsigned |
//! | 6 | `skip_skew` | 32 bytes |
//!
//! So a root is `a1 01 01`: a map of one entry, generation 1. A changeset with one
//! parent, which is a root, writes all seven: its parent, generation 2, first-parent depth
//! 1 and the jump to its parent, then its parent again as skip parent, skip depth 1 and
//! the jump to its parent.
//!
//! Decoding is strict. It refuses bytes that are not canonical, an unknown key, a value of
//! the wrong type, a field written although it is empty, and a record that contradicts
//! itself: [`stored::Record::check`] lists what a record alone can show. So a record that
//! decodes encodes back to the bytes it came from.
//!
//! # Queries over a source
//!
//! A [`Graph`] suits a server that keeps the history it serves often. A command that
//! starts, asks one question and exits should not load a million changesets to learn
//! whether one is an ancestor of another. So the queries also run over a **source** of
//! records, [`stored::Records`], which gives the stored record of one changeset at a time:
//! a store on disk or across a network, a map in memory, or a [`Graph`] itself, so that
//! one code can answer both ways. A source answers with a future, since it may wait for a
//! disk or a network; the queries are `async`, need no executor of their own, and give
//! futures that are `Send` when the source is.
//!
//! [`stored::is_ancestor`], [`stored::first_parent_ancestor`], [`stored::merge_bases`] and
//! [`stored::range`] take a source and ids, and give ids. They run the algorithms above,
//! whose proofs do not depend on how nodes are numbered: for any graph and any arguments,
//! each gives exactly what the same query of a [`Graph`] gives, in the same order. A
//! [`stored::Range`] is lazy, and does not hold the source: each step takes one. Its state
//! can be put down and taken up again, by another process if need be: the changesets
//! waiting on the included side and the frontier of the excluded side, two lists of ids,
//! are the arguments of a range that gives the rest. [`stored::new_record`]
//! gives the record of a new changeset from its parents' records, which the caller holds
//! already, reading from the source only what else it needs. Computed this way, parents
//! before children, in any order that puts parents first, the records are those of the
//! graph.
//!
//! A query reads each record at most once, and keeps what it read while it runs. Nothing is
//! kept from one query to the next: a cache across queries is the caller's, and a source
//! can be one. The depth of a jump target depends only on the depth (see
//! [jump pointers](#jump-pointers)), so a search along the jump pointers to a given depth
//! needs no record to choose between jumping and stepping: it reads only the nodes it goes
//! to. A search to a generation reads the jump target to test it, and the parent when it
//! does not jump.
//!
//! **Cost**, in records read from the source, on a line of `n` changesets, with `L` for
//! ⌈log2(n)⌉; the tests assert these bounds on a line of a million:
//!
//! | Query | Records read |
//! |---|---|
//! | `new_record`, one parent | at most 2: on each tree, the jump target of the parent, when the new jump goes past it; 1 on a line, where the two trees are one |
//! | `new_record`, a merge | the walks to the nearest common ancestor of the parents in the skip tree: one parent brought down to the depth of the other, at most 3·L steps of one record, then both up together, two records a step; and the jump target of that ancestor |
//! | `is_ancestor` | the two arguments, then one search along the skip tree: at most 3·L steps of two records, and L to the root |
//! | `first_parent_ancestor` | the argument, then one search along the first-parent tree: at most 3·L steps of one record, and L to the root |
//! | `merge_bases` | the two arguments; their nearest common ancestor in the skip tree, as for a merge; each side lowered to the lower generation, at most 3·L steps of two records; then one record per changeset the two-colour search takes |
//! | `range` | the changesets given; then for each step, the parents of the changeset it gives, and what lowering the excluded side to it reads, at most 3·L steps of two records |
//!
//! # Why any source ends
//!
//! Records come from a disk or a network, and may be wrong. A query checks each record it
//! reads ([`stored::Record::check`]), and each hop it makes, with what the two records say:
//!
//! - a step to a parent goes to a lower generation, and the highest parent is exactly one
//!   below; a step up a tree goes one level up;
//! - a jump goes to a lower generation, and to the depth that the depth gives.
//!
//! Otherwise the query fails with [`stored::QueryError::Inconsistent`]. So every hop of
//! every query goes strictly down, to a lower generation, and on a tree to a lower depth: a
//! query never meets a changeset twice on one path, whatever the records say, and a search
//! along a tree takes at most about 3·64 steps. A query reads each record at most once:
//! over a source of `k` records, it reads at most `k`, and ends, with an error or an
//! answer. A range forgets the records above the generation it has reached; it could read
//! one of them again only through a hop that goes up, which then fails. It gives each
//! changeset at most once. An answer from wrong records may be wrong; it only ends. A
//! source that makes up records without end could make a query read as many records as
//! the generations it is given say.

mod ancestry;
mod error;
mod frontier;
mod graph;
mod index;
mod merge;
mod range;
pub mod stored;
#[cfg(feature = "count-visits")]
pub mod visits;

pub use error::GraphError;
pub use graph::{Graph, Record};
pub use range::Range;
