//! Frontiers of records: sets of changesets that stand for themselves and all their
//! ancestors, lowered through the skip tree.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::Arc;

use urd_types::id::ChangesetId;

use crate::stored::read::{Node, Reader};
use crate::stored::{QueryError, Record, Records};

/// A set of changesets with their records, kept highest generation first, then by id, that
/// stands for the changesets and all their ancestors.
#[derive(Clone, Debug, Default)]
pub(crate) struct Frontier {
    nodes: BTreeMap<(Reverse<u64>, ChangesetId), Arc<Record>>,
}

impl Frontier {
    pub(crate) fn insert(&mut self, node: Node) {
        self.nodes.insert(node.key(), node.record);
    }

    /// Whether `node` is in the frontier itself.
    pub(crate) fn contains(&self, node: &Node) -> bool {
        self.nodes.contains_key(&node.key())
    }

    /// The nodes, highest generation first, then by id.
    pub(crate) fn nodes(&self) -> impl Iterator<Item = Node> + '_ {
        self.nodes.iter().map(|(&(_, id), record)| Node {
            id,
            record: Arc::clone(record),
        })
    }

    /// The node of the highest generation, the first by id among those.
    fn top(&self) -> Option<Node> {
        self.nodes.first_key_value().map(|(&(_, id), record)| Node {
            id,
            record: Arc::clone(record),
        })
    }

    /// Lowers the frontier to `generation`: afterwards no node is above it, and the
    /// ancestors of the frontier at or below it are the same as before.
    ///
    /// Each node above `generation`, highest first, is replaced by its farthest skip-tree
    /// ancestor whose generation is still at least `generation`; if that is the node
    /// itself, by its parents. The first consequence in the [crate documentation](crate#the-skip-tree)
    /// is why this keeps the ancestors at or below `generation`.
    ///
    /// A node leaves the frontier only once what replaces it is read: if the source fails,
    /// the frontier still stands for the same ancestors, partly lowered.
    pub(crate) async fn lower<R: Records>(
        &mut self,
        reader: &mut Reader,
        source: &mut R,
        generation: u64,
    ) -> Result<(), QueryError<R::Error>> {
        while let Some(top) = self.top() {
            if top.generation() <= generation {
                return Ok(());
            }
            let far = reader.climb(source, top.clone(), generation).await?;
            let replacements = if far.id == top.id {
                reader.parents(source, &top).await?
            } else {
                vec![far]
            };
            self.nodes.remove(&top.key());
            for node in replacements {
                self.insert(node);
            }
        }
        Ok(())
    }
}
