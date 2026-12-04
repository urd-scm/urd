//! The graph: its nodes, their records, and walks along the first-parent tree and the skip
//! tree.

use std::collections::BTreeSet;
use std::fmt;

use urd_types::id::ChangesetId;

use crate::error::GraphError;
use crate::index::IdIndex;

/// No node: the first parent of a root, the skip parent of the root of a skip tree.
pub(crate) const NONE: u32 = u32::MAX;

/// What the graph keeps for each node, by index: 32 bytes. Parents beyond the first are
/// kept apart, in [`Graph::more_parents`], so that a node with one parent needs nothing
/// more.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Node {
    pub(crate) generation: u32,
    /// The first parent, or [`NONE`] for a root.
    p1: u32,
    p1_depth: u32,
    /// The jump pointer along the first-parent tree. A root points to itself.
    p1_skew: u32,
    /// The parent in the skip tree, or [`NONE`] for the root of a skip tree.
    skip_parent: u32,
    skip_depth: u32,
    /// The jump pointer along the skip tree. The root of a skip tree points to itself.
    skip_skew: u32,
    /// Where the node's other parents start in [`Graph::more_parents`]. They end where
    /// the next node's start.
    more: u32,
}

/// One of the two trees the records describe on the nodes of the graph.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Tree {
    /// Each node's parent is its first parent.
    FirstParent,
    /// Each node's parent is its skip parent: see the [crate documentation](crate).
    Skip,
}

impl Node {
    /// The node's parent in `tree`, or [`NONE`].
    pub(crate) fn up(&self, tree: Tree) -> u32 {
        match tree {
            Tree::FirstParent => self.p1,
            Tree::Skip => self.skip_parent,
        }
    }

    pub(crate) fn depth(&self, tree: Tree) -> u32 {
        match tree {
            Tree::FirstParent => self.p1_depth,
            Tree::Skip => self.skip_depth,
        }
    }

    pub(crate) fn skew(&self, tree: Tree) -> u32 {
        match tree {
            Tree::FirstParent => self.p1_skew,
            Tree::Skip => self.skip_skew,
        }
    }
}

/// The records of a node, as [`Graph::record`] gives them.
///
/// They are computed once, when the node is added, from its parents' records, and they
/// are a function of the graph alone: adding the same graph in another order, parents
/// always before children, gives the same records. The [crate documentation](crate)
/// explains each field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Record {
    /// 1 for a root, else 1 + the largest generation among the parents.
    pub generation: u32,
    /// The length of the first-parent chain from the node down to its root: 0 for a root.
    pub p1_depth: u32,
    /// The jump pointer along the first-parent chain; `None` for a root.
    pub p1_skew: Option<ChangesetId>,
    /// The parent in the skip tree: the node's first dominator below itself. `None` for
    /// the root of a skip tree.
    pub skip_parent: Option<ChangesetId>,
    /// The depth in the skip tree: 0 for the root of a skip tree.
    pub skip_depth: u32,
    /// The jump pointer along the skip tree; `None` for the root of a skip tree.
    pub skip_skew: Option<ChangesetId>,
}

/// The graph of changesets, in memory. See the [crate documentation](crate).
#[derive(Clone)]
pub struct Graph {
    /// The id of each node, by index.
    ids: Vec<ChangesetId>,
    /// The records of each node, by index.
    nodes: Vec<Node>,
    /// The parents of merges, beyond the first, node after node.
    more_parents: Vec<u32>,
    /// The index of each id.
    index: IdIndex,
}

impl Default for Graph {
    fn default() -> Self {
        Self::new()
    }
}

/// Shows the number of nodes only.
impl fmt::Debug for Graph {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Graph")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl Graph {
    /// An empty graph, with a fixed seed: see [`Graph::with_seed`].
    pub fn new() -> Self {
        Self::with_seed(0)
    }

    /// An empty graph whose table of ids is seeded with `seed`.
    ///
    /// No answer depends on the seed. It only decides where ids sit in the table, so that
    /// ids crafted to sit in the same place under one seed don't under another. A server
    /// that adds changesets it doesn't trust passes a random seed, and so keeps lookups
    /// fast whatever the ids.
    pub fn with_seed(seed: u64) -> Self {
        Self {
            ids: Vec::new(),
            nodes: Vec::new(),
            more_parents: Vec::new(),
            index: IdIndex::new(seed),
        }
    }

    /// The number of changesets in the graph.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether the graph holds no changeset.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Adds changeset `id` with its `parents`, first parent first. Returns whether it was
    /// new.
    ///
    /// Adding a changeset that is already in the graph with the same parents, in the same
    /// order, does nothing and returns `false`.
    ///
    /// # Errors
    ///
    /// [`GraphError::ParentsDiffer`] if `id` is already in the graph with other parents;
    /// [`GraphError::MissingParent`] if a parent is not in the graph (parents come before
    /// their children); [`GraphError::DuplicateParent`] if `parents` names one twice;
    /// [`GraphError::Full`] if the graph can't count more nodes. On error, the graph is
    /// unchanged.
    pub fn add(&mut self, id: ChangesetId, parents: &[ChangesetId]) -> Result<bool, GraphError> {
        if let Some(existing) = self.index.find(&self.ids, id) {
            let same = self
                .parent_indexes(existing)
                .map(|parent| self.id(parent))
                .eq(parents.iter().copied());
            return if same {
                Ok(false)
            } else {
                Err(GraphError::ParentsDiffer { changeset: id })
            };
        }

        let resolve = |&parent: &ChangesetId| {
            self.index
                .find(&self.ids, parent)
                .ok_or(GraphError::MissingParent {
                    changeset: id,
                    parent,
                })
        };
        let p1 = parents.first().map(resolve).transpose()?;
        // Empty, and so not allocated, unless the node is a merge.
        let more: Vec<u32> = parents
            .iter()
            .skip(1)
            .map(resolve)
            .collect::<Result<_, _>>()?;
        if !more.is_empty() {
            let mut seen = BTreeSet::new();
            for (&parent, &index) in parents.iter().zip(p1.iter().chain(&more)) {
                if !seen.insert(index) {
                    return Err(GraphError::DuplicateParent {
                        changeset: id,
                        parent,
                    });
                }
            }
        }

        // Indexes are below NONE, and so are the ends of the parents of merges.
        let index = u32::try_from(self.nodes.len())
            .ok()
            .filter(|&index| index != NONE)
            .ok_or(GraphError::Full)?;
        let more_start = u32::try_from(self.more_parents.len()).map_err(|_| GraphError::Full)?;
        u32::try_from(self.more_parents.len() + more.len()).map_err(|_| GraphError::Full)?;

        let node = self.new_node(index, p1, &more, more_start);
        self.ids.push(id);
        self.nodes.push(node);
        self.more_parents.extend_from_slice(&more);
        self.index.insert(&self.ids, index);
        Ok(true)
    }

    /// The records of a new node at `index`, from its parents' records.
    fn new_node(&self, index: u32, p1: Option<u32>, more: &[u32], more_start: u32) -> Node {
        // Generations are at most the number of nodes, which is below `u32::MAX`.
        let generation = p1
            .iter()
            .chain(more)
            .map(|&parent| self.node(parent).generation)
            .max()
            .map_or(1, |highest| highest + 1);

        let (p1_depth, p1_skew) = match p1 {
            None => (0, index),
            Some(parent) => (
                self.node(parent).p1_depth + 1,
                self.child_skew(Tree::FirstParent, parent),
            ),
        };

        // One parent: that parent. Several: their nearest common ancestor in the skip tree,
        // if they sit in one skip tree. A root: none.
        let skip_parent = p1.map_or(NONE, |first| {
            more.iter()
                .try_fold(first, |nearest, &parent| {
                    self.nearest_common_ancestor(Tree::Skip, nearest, parent)
                })
                .unwrap_or(NONE)
        });
        let (skip_depth, skip_skew) = if skip_parent == NONE {
            (0, index)
        } else {
            (
                self.node(skip_parent).skip_depth + 1,
                self.child_skew(Tree::Skip, skip_parent),
            )
        };

        Node {
            generation,
            p1: p1.unwrap_or(NONE),
            p1_depth,
            p1_skew,
            skip_parent,
            skip_depth,
            skip_skew,
            more: more_start,
        }
    }

    /// Whether changeset `id` is in the graph.
    pub fn contains(&self, id: ChangesetId) -> bool {
        self.index.find(&self.ids, id).is_some()
    }

    /// The parents of changeset `id`, first parent first.
    ///
    /// # Errors
    ///
    /// [`GraphError::UnknownChangeset`] if `id` is not in the graph.
    pub fn parents(&self, id: ChangesetId) -> Result<Vec<ChangesetId>, GraphError> {
        let index = self.find(id)?;
        Ok(self
            .parent_indexes(index)
            .map(|parent| self.id(parent))
            .collect())
    }

    /// The generation of changeset `id`: 1 for a root, else 1 + the largest generation
    /// among its parents.
    ///
    /// # Errors
    ///
    /// [`GraphError::UnknownChangeset`] if `id` is not in the graph.
    pub fn generation(&self, id: ChangesetId) -> Result<u32, GraphError> {
        Ok(self.node(self.find(id)?).generation)
    }

    /// The records of changeset `id`.
    ///
    /// # Errors
    ///
    /// [`GraphError::UnknownChangeset`] if `id` is not in the graph.
    pub fn record(&self, id: ChangesetId) -> Result<Record, GraphError> {
        let node = self.node(self.find(id)?);
        let pointer = |parent: u32, target: u32| (parent != NONE).then(|| self.id(target));
        Ok(Record {
            generation: node.generation,
            p1_depth: node.p1_depth,
            p1_skew: pointer(node.p1, node.p1_skew),
            skip_parent: pointer(node.skip_parent, node.skip_parent),
            skip_depth: node.skip_depth,
            skip_skew: pointer(node.skip_parent, node.skip_skew),
        })
    }

    /// The bytes of heap memory the graph holds, counting what its buffers have reserved.
    pub fn heap_bytes(&self) -> usize {
        self.ids.capacity() * size_of::<ChangesetId>()
            + self.nodes.capacity() * size_of::<Node>()
            + self.more_parents.capacity() * size_of::<u32>()
            + self.index.heap_bytes()
    }

    /// The index of `id`.
    pub(crate) fn find(&self, id: ChangesetId) -> Result<u32, GraphError> {
        self.index
            .find(&self.ids, id)
            .ok_or(GraphError::UnknownChangeset(id))
    }

    /// The id of the node at `index`.
    pub(crate) fn id(&self, index: u32) -> ChangesetId {
        self.ids[index as usize]
    }

    /// The records of the node at `index`. Queries read records only through here and
    /// [`Self::parent_indexes`], which count each read when visits are counted.
    pub(crate) fn node(&self, index: u32) -> &Node {
        #[cfg(feature = "count-visits")]
        crate::visits::visit();
        &self.nodes[index as usize]
    }

    /// The parents of the node at `index`, first parent first.
    pub(crate) fn parent_indexes(&self, index: u32) -> impl Iterator<Item = u32> + '_ {
        let i = index as usize;
        let node = self.node(index);
        let end = self
            .nodes
            .get(i + 1)
            .map_or(self.more_parents.len(), |next| next.more as usize);
        let more = &self.more_parents[node.more as usize..end];
        (node.p1 != NONE)
            .then_some(node.p1)
            .into_iter()
            .chain(more.iter().copied())
    }

    /// The jump pointer of a new child of `parent` in `tree`:
    ///
    /// ```text
    /// skew(n) = skew(skew(p))   if depth(p) − depth(skew(p)) == depth(skew(p)) − depth(skew(skew(p)))
    ///           p               otherwise
    /// ```
    fn child_skew(&self, tree: Tree, parent: u32) -> u32 {
        let p = self.node(parent);
        let skew = p.skew(tree);
        let s = self.node(skew);
        let skew_skew = s.skew(tree);
        let ss = self.node(skew_skew);
        // Jump targets are ancestors, so the depths decrease.
        if p.depth(tree) - s.depth(tree) == s.depth(tree) - ss.depth(tree) {
            skew_skew
        } else {
            parent
        }
    }

    /// The ancestor of `start` at `depth` in `tree`, which is at most the depth of
    /// `start`.
    ///
    /// Jumps when the jump stays at or above `depth`, else steps to the parent: at most
    /// about 3 log2(depth of `start`) steps.
    pub(crate) fn ancestor_at_depth(&self, tree: Tree, start: u32, depth: u32) -> u32 {
        let mut at = start;
        let mut node = self.node(at);
        while node.depth(tree) > depth {
            let skew = node.skew(tree);
            let skew_node = self.node(skew);
            if skew_node.depth(tree) >= depth {
                (at, node) = (skew, skew_node);
            } else {
                at = node.up(tree);
                node = self.node(at);
            }
        }
        at
    }

    /// The farthest ancestor of `start` in `tree` such that `keep` holds on it and on every
    /// node between it and `start`, with its records. `keep` must hold on `start`.
    ///
    /// The same search as [`Self::ancestor_at_depth`], with `keep` in place of the depth
    /// test, so it takes as many steps.
    pub(crate) fn climb_while(
        &self,
        tree: Tree,
        start: u32,
        keep: impl Fn(&Node) -> bool,
    ) -> (u32, &Node) {
        let mut at = start;
        let mut node = self.node(at);
        loop {
            let up = node.up(tree);
            if up == NONE {
                return (at, node);
            }
            // `keep` holds on a path up from `start`, so if it holds on the jump target it
            // holds on every node the jump passes over.
            let skew = node.skew(tree);
            let skew_node = self.node(skew);
            if keep(skew_node) {
                (at, node) = (skew, skew_node);
                continue;
            }
            if skew == up {
                return (at, node);
            }
            let up_node = self.node(up);
            if !keep(up_node) {
                return (at, node);
            }
            (at, node) = (up, up_node);
        }
    }

    /// The nearest common ancestor of `a` and `b` in `tree` (often called the lowest, with
    /// trees drawn root on top), or `None` if they sit in different trees.
    ///
    /// Brings both to the same depth, then climbs both at once: when their jump targets
    /// differ, the common ancestor is above both targets, so both jump; when they are the
    /// same, it is at most that high, so both step to their parent. The depth of a jump
    /// target depends only on the depth of the node, so both stay at the same depth.
    pub(crate) fn nearest_common_ancestor(&self, tree: Tree, a: u32, b: u32) -> Option<u32> {
        let depth = self.node(a).depth(tree).min(self.node(b).depth(tree));
        let mut a = self.ancestor_at_depth(tree, a, depth);
        let mut b = self.ancestor_at_depth(tree, b, depth);
        while a != b {
            let (a_node, b_node) = (self.node(a), self.node(b));
            if a_node.up(tree) == NONE {
                // Two different roots.
                return None;
            }
            let (a_skew, b_skew) = (a_node.skew(tree), b_node.skew(tree));
            (a, b) = if a_skew == b_skew {
                (a_node.up(tree), b_node.up(tree))
            } else {
                (a_skew, b_skew)
            };
        }
        Some(a)
    }
}
