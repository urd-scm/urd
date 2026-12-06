//! Reading records for one query: each record at most once, each checked against the record
//! that names it, and the walks along the first-parent tree and the skip tree over them.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use urd_types::Hash;
use urd_types::id::ChangesetId;

use crate::graph::Tree;
use crate::stored::record::jump_depth;
use crate::stored::{QueryError, Record, Records};

/// A changeset with its record, as a query holds it.
#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub(crate) id: ChangesetId,
    pub(crate) record: Arc<Record>,
}

impl Node {
    pub(crate) fn generation(&self) -> u64 {
        self.record.generation
    }

    /// The node's place in the order of results: generation descending, then id ascending.
    pub(crate) fn key(&self) -> (Reverse<u64>, ChangesetId) {
        (Reverse(self.generation()), self.id)
    }

    fn depth(&self, tree: Tree) -> u64 {
        self.record.depth(tree)
    }
}

/// The smallest changeset id, to bound ranges of ids.
const FIRST_ID: ChangesetId = ChangesetId::from_hash(Hash::from_bytes([0; Hash::LEN]));

/// The records one query has read, so that it reads each at most once.
#[derive(Clone, Debug, Default)]
pub(crate) struct Reader {
    records: BTreeMap<ChangesetId, Arc<Record>>,
    /// The same changesets, by generation, so that a range can forget the records it can no
    /// longer need.
    by_generation: BTreeSet<(u64, ChangesetId)>,
}

impl Reader {
    /// Keeps `node`, which the caller read, as if this reader had read it.
    pub(crate) fn keep(&mut self, node: &Node) {
        self.records.insert(node.id, Arc::clone(&node.record));
        self.by_generation.insert((node.generation(), node.id));
    }

    /// Forgets the records of changesets above `generation`.
    pub(crate) fn forget_above(&mut self, generation: u64) {
        let Some(above) = generation.checked_add(1) else {
            return;
        };
        for (_, id) in self.by_generation.split_off(&(above, FIRST_ID)) {
            self.records.remove(&id);
        }
    }

    /// The record of `id`, read from `source` unless this reader has it; `None` if the
    /// source has none.
    ///
    /// A record that contradicts itself is [`QueryError::Inconsistent`], so a query only
    /// holds records that [`Record::check`] accepts.
    async fn read<R: Records>(
        &mut self,
        source: &mut R,
        id: ChangesetId,
    ) -> Result<Option<Node>, QueryError<R::Error>> {
        if let Some(record) = self.records.get(&id) {
            let record = Arc::clone(record);
            return Ok(Some(Node { id, record }));
        }
        let Some(record) = source.record(id).await.map_err(QueryError::Source)? else {
            return Ok(None);
        };
        if record.check().is_err() {
            return Err(QueryError::Inconsistent { id });
        }
        let node = Node {
            id,
            record: Arc::new(record),
        };
        self.keep(&node);
        Ok(Some(node))
    }

    /// The record of `id`, given to the query: [`QueryError::Unknown`] if it has none.
    pub(crate) async fn argument<R: Records>(
        &mut self,
        source: &mut R,
        id: ChangesetId,
    ) -> Result<Node, QueryError<R::Error>> {
        self.read(source, id).await?.ok_or(QueryError::Unknown(id))
    }

    /// The record of `id`, which the record of `needed_by` names: [`QueryError::Missing`]
    /// if it has none.
    async fn named<R: Records>(
        &mut self,
        source: &mut R,
        id: ChangesetId,
        needed_by: ChangesetId,
    ) -> Result<Node, QueryError<R::Error>> {
        self.read(source, id)
            .await?
            .ok_or(QueryError::Missing { id, needed_by })
    }

    /// The parent of `node` in `tree`, checked: of a lower generation, one level up the
    /// tree. `node` is not the root of its tree.
    pub(crate) async fn up<R: Records>(
        &mut self,
        source: &mut R,
        tree: Tree,
        node: &Node,
    ) -> Result<Node, QueryError<R::Error>> {
        let inconsistent = || QueryError::Inconsistent { id: node.id };
        let up = node.record.up(tree).ok_or_else(inconsistent)?;
        let next = self.named(source, up, node.id).await?;
        let down = next.generation() < node.generation()
            && node.depth(tree).checked_sub(1) == Some(next.depth(tree));
        if down { Ok(next) } else { Err(inconsistent()) }
    }

    /// The jump target of `node` in `tree`, checked: of a lower generation, at the depth
    /// that the depth of `node` gives. `node` is not the root of its tree.
    pub(crate) async fn jump<R: Records>(
        &mut self,
        source: &mut R,
        tree: Tree,
        node: &Node,
    ) -> Result<Node, QueryError<R::Error>> {
        let inconsistent = || QueryError::Inconsistent { id: node.id };
        let skew = node.record.skew(tree).ok_or_else(inconsistent)?;
        let next = self.named(source, skew, node.id).await?;
        let down = next.generation() < node.generation()
            && next.depth(tree) == jump_depth(node.depth(tree));
        if down { Ok(next) } else { Err(inconsistent()) }
    }

    /// The parents of `node`, first parent first, checked: each of a lower generation, the
    /// highest exactly one below, and the first one level up the first-parent tree.
    pub(crate) async fn parents<R: Records>(
        &mut self,
        source: &mut R,
        node: &Node,
    ) -> Result<Vec<Node>, QueryError<R::Error>> {
        let mut parents = Vec::with_capacity(node.record.parents.len());
        for &parent in &node.record.parents {
            parents.push(self.named(source, parent, node.id).await?);
        }
        let generation = parents
            .iter()
            .map(Node::generation)
            .max()
            .map_or(Some(1), |highest| highest.checked_add(1));
        let first_down = parents.first().is_none_or(|first| {
            node.depth(Tree::FirstParent).checked_sub(1) == Some(first.depth(Tree::FirstParent))
        });
        if generation == Some(node.generation()) && first_down {
            Ok(parents)
        } else {
            Err(QueryError::Inconsistent { id: node.id })
        }
    }

    /// The ancestor of `start` at `depth` in `tree`, which is at most the depth of `start`.
    ///
    /// Jumps when the jump stays at or above `depth`, else steps to the parent. The depth
    /// of a jump target depends only on the depth, so the search reads only the nodes it
    /// goes to: at most about 3 log2(depth of `start`).
    pub(crate) async fn ancestor_at_depth<R: Records>(
        &mut self,
        source: &mut R,
        tree: Tree,
        start: Node,
        depth: u64,
    ) -> Result<Node, QueryError<R::Error>> {
        let mut at = start;
        while at.depth(tree) > depth {
            at = if jump_depth(at.depth(tree)) >= depth {
                self.jump(source, tree, &at).await?
            } else {
                self.up(source, tree, &at).await?
            };
        }
        Ok(at)
    }

    /// The farthest ancestor of `start` in the skip tree whose generation is at least
    /// `floor`, as are all the nodes between them. The generation of `start` is at least
    /// `floor`.
    ///
    /// The search of [`Self::ancestor_at_depth`], with the test on generations in place of
    /// the one on depths: it reads the jump target to test it, and the parent when it does
    /// not jump.
    pub(crate) async fn climb<R: Records>(
        &mut self,
        source: &mut R,
        start: Node,
        floor: u64,
    ) -> Result<Node, QueryError<R::Error>> {
        let mut at = start;
        loop {
            let Some(up) = at.record.skip_parent else {
                return Ok(at);
            };
            // Generations decrease along the tree, so the test holds on a path up from
            // `start`: if it holds on the jump target, it holds on every node in between.
            let skew = self.jump(source, Tree::Skip, &at).await?;
            if skew.generation() >= floor {
                at = skew;
                continue;
            }
            if skew.id == up {
                return Ok(at);
            }
            let parent = self.up(source, Tree::Skip, &at).await?;
            if parent.generation() < floor {
                return Ok(at);
            }
            at = parent;
        }
    }

    /// The nearest common ancestor of `a` and `b` in `tree`, or `None` if they sit in
    /// different trees.
    ///
    /// Brings both to the same depth, then climbs both at once: both jump when their jump
    /// targets differ, else both step to their parent. Every hop is checked to go to the
    /// depth the depth gives, so both stay at the same depth.
    pub(crate) async fn nearest_common_ancestor<R: Records>(
        &mut self,
        source: &mut R,
        tree: Tree,
        a: Node,
        b: Node,
    ) -> Result<Option<Node>, QueryError<R::Error>> {
        let depth = a.depth(tree).min(b.depth(tree));
        let mut a = self.ancestor_at_depth(source, tree, a, depth).await?;
        let mut b = self.ancestor_at_depth(source, tree, b, depth).await?;
        while a.id != b.id {
            if a.depth(tree) == 0 {
                // Two different roots.
                return Ok(None);
            }
            (a, b) = if a.record.skew(tree) == b.record.skew(tree) {
                let a = self.up(source, tree, &a).await?;
                (a, self.up(source, tree, &b).await?)
            } else {
                let a = self.jump(source, tree, &a).await?;
                (a, self.jump(source, tree, &b).await?)
            };
        }
        Ok(Some(a))
    }
}
