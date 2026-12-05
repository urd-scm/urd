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
//!
//! An update also gives the builder whole nodes of an old layout, by the pointer to each
//! ([`Builder::push_node`]): it keeps one, unread, where it is the node a build of its entries
//! would make. A fresh build keeps none: its type of kept node, [`Infallible`], has no value.

use std::convert::Infallible;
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

impl<M: Map> Item<M> {
    /// The item that points to a node, from the pointer.
    fn pointer(pointer: &M::Pointer) -> Self {
        let value = M::pointer_value(pointer);
        Self {
            key: M::first(pointer).clone(),
            size: encoded_len(&value),
            value,
            totals: M::totals(pointer),
            entries_size: M::entries_size(pointer),
        }
    }
}

/// A node of an old layout that a build keeps whole, known by the pointer to it.
pub(crate) trait Kept<M: Map> {
    /// The pointer to the node.
    fn pointer(&self) -> &M::Pointer;
}

/// A fresh build keeps no node.
impl<M: Map> Kept<M> for Infallible {
    fn pointer(&self) -> &M::Pointer {
        match *self {}
    }
}

/// A node that ended at a cut, not yet stored.
enum Closed<M: Map, K> {
    /// A node made here: its items.
    Made(Vec<Item<M>>),
    /// A node of an old layout, kept whole.
    Kept(K),
}

/// The state of one level.
struct Level<M: Map, K> {
    cutter: Cutter,
    /// The items of the node being filled.
    open: Vec<Item<M>>,
    /// A node that ended at a cut, not yet stored.
    closed: Option<Closed<M, K>>,
    /// Whether the level has more than one node: one of its nodes was stored, or a node
    /// kept whole above it has two or more on this level.
    stored: bool,
}

/// What a finished build gives, besides the shards it stored.
pub(crate) enum Built<M: Map> {
    /// A flat map: its entries, in order. Nothing was stored.
    Flat(Vec<EntryOf<M>>),
    /// A sharded map: the bytes of its root, not yet stored.
    Sharded(Vec<u8>),
}

/// The root of a sharded map, as the builder ends it.
pub(crate) enum Top<K> {
    /// A node made here: the bytes of the root, not yet stored.
    Made(Vec<u8>),
    /// A node of an old layout kept whole, the only one of its level: its bytes as a root
    /// need its items, which the builder never read.
    Kept(K),
}

/// Builds a map of type `M`, giving the shards it makes to the sink `S`. `K` is the type of
/// the nodes of an old layout it may keep whole.
pub(crate) struct Builder<M: Map, S, K = Infallible> {
    params: Params,
    sink: S,
    /// The entries, encoded and not, while they fit in one flat map; `None` once they
    /// don't.
    flat: Option<Vec<(Item<M>, M::Value)>>,
    /// The sum of the sizes of the entries in `flat`.
    flat_size: usize,
    levels: Vec<Level<M, K>>,
    previous: Option<M::Key>,
    totals: M::Totals,
}

impl<M: Map, S: FnMut(NewObject), K: Kept<M>> Builder<M, S, K> {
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

    /// A builder of a map that cuts from its first entry, whatever its size: for an update,
    /// which decides at the end whether the map is flat.
    pub(crate) fn sharded(params: Params, sink: S) -> Self {
        Self {
            flat: None,
            ..Self::new(params, sink)
        }
    }

    /// The totals of the entries so far, not counting those below kept nodes.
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

    /// Makes sure that `level` exists.
    fn reach(&mut self, level: usize) -> Result<(), BuildError> {
        while self.levels.len() <= level {
            let number = u8::try_from(self.levels.len()).map_err(|_| BuildError::TooDeep)?;
            self.levels.push(Level {
                cutter: Cutter::with_params(self.params, number),
                open: Vec::new(),
                closed: None,
                stored: false,
            });
        }
        Ok(())
    }

    /// Adds an item to `level`.
    fn push_item(&mut self, level: usize, item: Item<M>) -> Result<(), BuildError> {
        self.reach(level)?;
        // A node that ended before this item is not the only one of its level: a shard.
        if let Some(node) = self.levels[level].closed.take() {
            let pointer = self.close(level, node);
            self.push_item(level + 1, pointer)?;
        }
        let current = &mut self.levels[level];
        let ends = current
            .cutter
            .push(M::key_bytes(&item.key), item.size)
            .map_err(BuildError::Item)?;
        current.open.push(item);
        if ends {
            current.closed = Some(Closed::Made(mem::take(&mut current.open)));
        }
        Ok(())
    }

    /// Puts a node of `level` of an old layout, kept whole, after what the build holds, if
    /// the build is at the start of a node on every level up to `level` once what it holds
    /// back below has gone up. The next entry is then the node's first, and if the build
    /// takes all the node's entries next, as no edit falls among them, it makes that very
    /// node (see "Updating" in the [module documentation](super)). Else gives the node back,
    /// for the caller to go down into it.
    ///
    /// `closed`: whether the node ends at a cut, as every node but the last of its level
    /// does. A closed node above level 0 has at least two nodes below it on every level.
    pub(crate) fn push_node(
        &mut self,
        level: usize,
        node: K,
        closed: bool,
    ) -> Result<Option<K>, BuildError> {
        if self.flat.is_some() {
            return Ok(Some(node));
        }
        self.reach(level)?;
        let empty = self.is_empty();
        // What is held back below goes up first, in order: the node comes after it. If the
        // node is refused, the caller gives its entries to the build one by one, so these
        // levels get more nodes all the same.
        for below in 0..level {
            if let Some(held) = self.levels[below].closed.take() {
                let pointer = self.close(below, held);
                self.push_item(below + 1, pointer)?;
            }
        }
        if self.levels[..=level]
            .iter()
            .any(|current| !current.open.is_empty())
        {
            return Ok(Some(node));
        }
        if let Some(held) = self.levels[level].closed.take() {
            let pointer = self.close(level, held);
            self.push_item(level + 1, pointer)?;
        }
        // The levels below hold the nodes below this one, unread. If the build held something
        // before, each of them has a node of it too. If not, and the node is the last of its
        // level, they may hold one node each: the root may be below it.
        if closed || !empty {
            for below in &mut self.levels[..level] {
                below.stored = true;
            }
        }
        self.levels[level].closed = Some(Closed::Kept(node));
        Ok(None)
    }

    /// Whether the build holds nothing at all.
    fn is_empty(&self) -> bool {
        self.flat.as_ref().is_none_or(Vec::is_empty)
            && self.levels.iter().all(|current| {
                !current.stored && current.closed.is_none() && current.open.is_empty()
            })
    }

    /// Stores a node of `level` made here as a shard, or takes a kept one as it is, and
    /// returns the pointer to it.
    fn close(&mut self, level: usize, node: Closed<M, K>) -> Item<M> {
        match node {
            Closed::Made(items) => self.store(level, items),
            Closed::Kept(node) => {
                self.levels[level].stored = true;
                Item::pointer(node.pointer())
            }
        }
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
        Item::pointer(&M::pointer(first, hash, totals, entries_size))
    }

    /// Ends every level, from level 0 up, until one above level 0 is a single node: the
    /// root. Levels with no node are passed: an update that kept a node whole and removed
    /// everything else has none below it. `None` if the build holds no node at all.
    fn top(&mut self) -> Result<Option<Top<K>>, BuildError> {
        // Each level above 0 has fewer nodes than the one below (see the rule), so this ends,
        // at the latest when `push_item` refuses a level past 255.
        let mut level = 0;
        while let Some(current) = self.levels.get_mut(level) {
            // A level holds an item not yet stored, or a node closed and held back, unless
            // all its nodes are below kept ones.
            let mut nodes: Vec<Closed<M, K>> = current.closed.take().into_iter().collect();
            if !current.open.is_empty() {
                nodes.push(Closed::Made(mem::take(&mut current.open)));
            }
            if level > 0 && !current.stored && nodes.len() == 1 {
                let number = current.cutter.level();
                return Ok(nodes.pop().map(|node| match node {
                    Closed::Made(items) => {
                        let values = items.into_iter().map(|item| item.value).collect();
                        Top::Made(encode_node(M::ROOT_TYPE, number, values))
                    }
                    Closed::Kept(node) => Top::Kept(node),
                }));
            }
            for node in nodes {
                let pointer = self.close(level, node);
                self.push_item(level + 1, pointer)?;
            }
            level += 1;
        }
        Ok(None)
    }

    /// Ends a build of [`sharded`](Self::sharded): gives the last nodes it made to the sink,
    /// and returns the root, not yet stored, and the sink.
    pub(crate) fn finish_top(mut self) -> Result<(Option<Top<K>>, S), BuildError> {
        let top = self.top()?;
        Ok((top, self.sink))
    }
}

impl<M: Map, S: FnMut(NewObject)> Builder<M, S> {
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
        let built = match self.top()? {
            Some(Top::Made(root)) => Built::Sharded(root),
            Some(Top::Kept(never)) => match never {},
            // Past the limit, the entries fill two nodes of level 0 at least.
            None => Built::Flat(Vec::new()),
        };
        Ok((built, self.sink))
    }
}
