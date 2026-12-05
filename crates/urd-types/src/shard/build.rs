//! Building a sharded map from its entries, given in order.
//!
//! The builder runs the cut rule on every level at once, as the entries come. While the
//! entries fit in [`LIMIT`](super::LIMIT) they are only kept: the map may turn out flat. Past
//! it, they go to level 0, and each node that ends there becomes a pointer of level 1, and so
//! on up.
//!
//! A node that ends is not stored at once: if no item follows on its level, it is the only
//! node of the level, and so the root, stored with the root's type. It is stored as a shard
//! when the next item of its level arrives. So each level keeps at most two nodes in memory,
//! the closed one and the open one, and the memory of a build is in proportion to its depth.

use std::mem;

use super::{BuildError, Cutter, EntryOf, Map, NewObject, Params, encode_node, encoded_len};
use crate::cbor::Value;

/// An item of a level, encoded: an entry, or a pointer to a node of the level below.
struct Item<M: Map> {
    key: M::Key,
    value: Value,
    /// The size of the item itself.
    size: usize,
    /// The totals of the entries below it, or of the entry.
    totals: M::Totals,
    /// The sum of the sizes of the entries below it, or the size of the entry.
    entries_size: u64,
}

/// The state of one level.
struct Level<M: Map> {
    cutter: Cutter,
    /// The items of the node being filled.
    open: Vec<Item<M>>,
    /// A node that ended at a cut, not yet stored.
    closed: Option<Vec<Item<M>>>,
    /// Whether a node of this level was stored: the level then has more than one.
    stored: bool,
}

/// What a finished build gives, besides the shards it stored.
pub(crate) enum Built<M: Map> {
    /// A flat map: its entries, in order. Nothing was stored.
    Flat(Vec<EntryOf<M>>),
    /// A sharded map: the bytes of its root, not yet stored.
    Sharded(Vec<u8>),
}

/// Builds a map of type `M`, giving the shards it makes to the sink `S`.
pub(crate) struct Builder<M: Map, S> {
    params: Params,
    sink: S,
    /// The entries, encoded and not, while they fit in one flat map; `None` once they
    /// don't.
    flat: Option<Vec<(Item<M>, M::Value)>>,
    /// The sum of the sizes of the entries in `flat`.
    flat_size: usize,
    levels: Vec<Level<M>>,
    previous: Option<M::Key>,
    totals: M::Totals,
}

impl<M: Map, S: FnMut(NewObject)> Builder<M, S> {
    /// A builder of an empty map.
    pub(crate) fn new(params: Params, sink: S) -> Self {
        Self {
            params,
            sink,
            flat: Some(Vec::new()),
            flat_size: 0,
            levels: Vec::new(),
            previous: None,
            totals: M::Totals::default(),
        }
    }

    /// The totals of the entries so far.
    pub(crate) fn totals(&self) -> M::Totals {
        self.totals
    }

    /// Checks that `key` may come next.
    pub(crate) fn check_order(&self, key: &M::Key) -> Result<(), BuildError> {
        match &self.previous {
            Some(previous) if previous >= key => Err(BuildError::OutOfOrder {
                previous: previous.to_string(),
                key: key.to_string(),
            }),
            _ => Ok(()),
        }
    }

    /// Adds the next entry.
    pub(crate) fn push(&mut self, key: M::Key, value: M::Value) -> Result<(), BuildError> {
        self.check_order(&key)?;
        let encoded = M::entry_value(&key, &value);
        let size = encoded_len(&encoded);
        self.params
            .check_item(M::key_bytes(&key), size)
            .map_err(BuildError::Item)?;
        let totals = M::entry_totals(&value);
        self.totals = M::add(self.totals, totals);
        self.previous = Some(key.clone());
        let item = Item {
            key,
            value: encoded,
            size,
            totals,
            entries_size: size as u64,
        };
        if let Some(flat) = &mut self.flat {
            self.flat_size += size;
            flat.push((item, value));
            if self.flat_size > self.params.limit {
                // Too large for one object: from now on, cut.
                for (item, _) in self.flat.take().into_iter().flatten() {
                    self.push_item(0, item)?;
                }
            }
            return Ok(());
        }
        self.push_item(0, item)
    }

    /// Adds an item to `level`.
    fn push_item(&mut self, level: usize, item: Item<M>) -> Result<(), BuildError> {
        if level == self.levels.len() {
            let number = u8::try_from(level).map_err(|_| BuildError::TooDeep)?;
            self.levels.push(Level {
                cutter: Cutter::with_params(self.params, number),
                open: Vec::new(),
                closed: None,
                stored: false,
            });
        }
        // A node that ended before this item is not the only one of its level: a shard.
        if let Some(node) = self.levels[level].closed.take() {
            let pointer = self.store(level, node);
            self.push_item(level + 1, pointer)?;
        }
        let current = &mut self.levels[level];
        let ends = current
            .cutter
            .push(M::key_bytes(&item.key), item.size)
            .map_err(BuildError::Item)?;
        current.open.push(item);
        if ends {
            current.closed = Some(mem::take(&mut current.open));
        }
        Ok(())
    }

    /// Stores a node of `level` as a shard, and returns the pointer to it.
    fn store(&mut self, level: usize, items: Vec<Item<M>>) -> Item<M> {
        let current = &mut self.levels[level];
        current.stored = true;
        let number = current.cutter.level();
        // Nodes are never empty: one ends at an item, or holds the last ones of its level.
        let first = items[0].key.clone();
        let totals = items
            .iter()
            .fold(M::Totals::default(), |sum, item| M::add(sum, item.totals));
        let entries_size = items
            .iter()
            .fold(0, |sum: u64, item| sum.saturating_add(item.entries_size));
        let values = items.into_iter().map(|item| item.value).collect();
        let bytes = encode_node(M::SHARD_TYPE, number, values);
        let hash = M::SHARD_TYPE.hash(&bytes);
        (self.sink)(NewObject {
            ty: M::SHARD_TYPE,
            hash,
            bytes,
        });
        let value = M::pointer_value(&M::pointer(first.clone(), hash, totals, entries_size));
        Item {
            key: first,
            size: encoded_len(&value),
            value,
            totals,
            entries_size,
        }
    }

    /// Ends every level, from level 0 up, until one is a single node: the root. Gives the sink
    /// back, for the caller to store the root or the flat map.
    pub(crate) fn finish(mut self) -> Result<(Built<M>, S), BuildError> {
        if let Some(flat) = self.flat.take() {
            let entries = flat
                .into_iter()
                .map(|(item, value)| (item.key, value))
                .collect();
            return Ok((Built::Flat(entries), self.sink));
        }
        // Each level above 0 has fewer nodes than the one below (see the rule), so this ends,
        // at the latest when `push_item` refuses a level past 255.
        let mut level = 0;
        loop {
            let current = &mut self.levels[level];
            // A level always holds an item not yet stored: the one that made the previous node
            // stored, or the first one.
            let mut nodes: Vec<Vec<Item<M>>> = current.closed.take().into_iter().collect();
            if !current.open.is_empty() {
                nodes.push(mem::take(&mut current.open));
            }
            if level > 0 && !current.stored && nodes.len() == 1 {
                let number = current.cutter.level();
                let values = nodes.into_iter().flatten().map(|item| item.value).collect();
                let root = encode_node(M::ROOT_TYPE, number, values);
                return Ok((Built::Sharded(root), self.sink));
            }
            for node in nodes {
                let pointer = self.store(level, node);
                self.push_item(level + 1, pointer)?;
            }
            level += 1;
        }
    }
}
