//! Building a sharded map from its entries, given in order.
//!
//! The builder runs the cut rule on every level at once, as the entries come. While the
//! entries fit in the flat limit they are only kept: the map may turn out flat. Past it, they
//! go to level 0, and each node that ends there becomes a pointer of level 1, and so on up.
//!
//! A node that ends is not stored at once: if no item follows on its level, it is the only
//! node of the level, and so the root, stored with the root's type. It is stored as a shard
//! when the next item of its level arrives. So each level keeps at most two nodes in memory,
//! the closed one and the open one, and the memory of a build is in proportion to its depth.
//! A tree whose level 0 is one node, with nothing above it, is flat: that node, written with
//! the root's type at level 0, is the flat tree.
//!
//! An update also gives the builder whole nodes of an old layout, by the pointer to each
//! ([`Builder::push_node`]): it keeps one, unread, where it is the node a build of its entries
//! would make. A fresh build keeps none: its type of kept node, [`Infallible`], has no value.
//!
//! **Bytes.** Each item is written once, straight to bytes, when it comes to its level: its
//! size, which the cut rule needs, is computed from its parts, not measured by encoding it.
//! A node being filled holds its items as the bytes they will have in the object, one after
//! the other, with what its pointer will carry: its first key, its totals, the size of the
//! entries below it. Storing it writes the object around those bytes. Of its items, only the
//! first key is kept as a key: a key is copied once per node, not once per item. The buffer
//! of a node stored is the buffer of the next node of its level, so a level fills two
//! buffers in turn, however many nodes it has.

use std::convert::Infallible;
use std::mem;

use super::{BuildError, Cutter, EntryOf, Map, NewObject, Params, write_node};
use crate::object::ObjectType;

/// An item that comes to a level, and what the hash test of the cut rule says of its key at
/// that level, if a run of the rule over the same key at the same level found it before: an
/// update gives the items of the nodes it read with what decoding them found.
struct Item<'a, M: Map> {
    what: What<'a, M>,
    tested: Option<bool>,
}

/// What an item is.
enum What<'a, M: Map> {
    /// An entry, with its size, and its encoding when it was written before.
    Entry {
        key: &'a M::Key,
        value: &'a M::Value,
        size: usize,
        written: Option<&'a [u8]>,
    },
    /// A pointer to a node of the level below.
    Pointer(&'a M::Pointer),
}

impl<'a, M: Map> Item<'a, M> {
    /// An entry of `size` bytes, not written yet.
    fn entry(key: &'a M::Key, value: &'a M::Value, size: usize, tested: Option<bool>) -> Self {
        Self {
            what: What::Entry {
                key,
                value,
                size,
                written: None,
            },
            tested,
        }
    }

    /// A pointer.
    fn pointer(pointer: &'a M::Pointer, tested: Option<bool>) -> Self {
        Self {
            what: What::Pointer(pointer),
            tested,
        }
    }

    /// The key of the item.
    fn key(&self) -> &M::Key {
        match self.what {
            What::Entry { key, .. } => key,
            What::Pointer(pointer) => M::first(pointer),
        }
    }

    /// The size of the item: the length of its encoding.
    fn size(&self) -> usize {
        match self.what {
            What::Entry { size, .. } => size,
            What::Pointer(pointer) => M::pointer_size(pointer),
        }
    }

    /// The totals of the entries below the item, or of the entry, and the sum of their
    /// sizes, or the size of the entry.
    fn totals(&self) -> (M::Totals, u64) {
        match self.what {
            What::Entry { value, size, .. } => (M::entry_totals(value), size as u64),
            What::Pointer(pointer) => (M::totals(pointer), M::entries_size(pointer)),
        }
    }

    /// Writes the encoding of the item after what `out` holds.
    fn write(&self, out: &mut Vec<u8>) {
        match self.what {
            What::Entry {
                written: Some(bytes),
                ..
            } => out.extend_from_slice(bytes),
            What::Entry {
                key,
                value,
                written: None,
                ..
            } => M::write_entry(out, key, value),
            What::Pointer(pointer) => M::write_pointer(out, pointer),
        }
    }
}

/// A node made here, not stored yet: its items written, and what its pointer carries. It
/// holds an item at least.
struct Made<M: Map> {
    /// The key of its first item.
    first: M::Key,
    /// Its items, encoded, one after the other.
    bytes: Vec<u8>,
    /// The number of its items.
    count: usize,
    /// The totals of the entries in and below it.
    totals: M::Totals,
    /// The sum of the sizes of the entries in and below it, saturating.
    entries_size: u64,
}

impl<M: Map> Made<M> {
    /// A node whose first item is `item`, written into `buffer`, which is empty.
    fn new(item: &Item<'_, M>, buffer: Vec<u8>) -> Self {
        let mut made = Self {
            first: item.key().clone(),
            bytes: buffer,
            count: 0,
            totals: M::Totals::default(),
            entries_size: 0,
        };
        made.add(item);
        made
    }

    /// Adds `item` after the others.
    fn add(&mut self, item: &Item<'_, M>) {
        item.write(&mut self.bytes);
        self.count += 1;
        let (totals, entries_size) = item.totals();
        self.totals = M::add(self.totals, totals);
        self.entries_size = self.entries_size.saturating_add(entries_size);
    }

    /// The bytes of the node as an object of `ty` at `level`. Gives back its buffer, empty,
    /// for the next node.
    fn write(&mut self, ty: ObjectType, level: u8) -> (Vec<u8>, Vec<u8>) {
        let bytes = mem::take(&mut self.bytes);
        let object = write_node(ty, level, self.count, bytes.len(), |out| {
            out.extend_from_slice(&bytes);
        });
        let mut buffer = bytes;
        buffer.clear();
        (object, buffer)
    }
}

/// A node of an old layout that a build keeps whole, known by the pointer to it.
pub(crate) trait Kept<M: Map> {
    /// The pointer to the node.
    fn pointer(&self) -> &M::Pointer;

    /// What the hash test of the cut rule says of the pointer's key at the level of the
    /// pointer, if reading the old node that holds it found it.
    fn tested(&self) -> Option<bool>;
}

/// A fresh build keeps no node.
impl<M: Map> Kept<M> for Infallible {
    fn pointer(&self) -> &M::Pointer {
        match *self {}
    }

    fn tested(&self) -> Option<bool> {
        match *self {}
    }
}

/// A node that ended at a cut, not yet stored.
enum Closed<M: Map, K> {
    /// A node made here.
    Made(Made<M>),
    /// A node of an old layout, kept whole.
    Kept(K),
}

/// The state of one level.
struct Level<M: Map, K> {
    cutter: Cutter,
    /// The node being filled, once it has an item.
    open: Option<Made<M>>,
    /// A node that ended at a cut, not yet stored.
    closed: Option<Closed<M, K>>,
    /// Whether the level has more than one node: one of its nodes was stored, or a node
    /// kept whole above it has two or more on this level.
    stored: bool,
    /// The buffer of the next node to open: the buffer of the last node stored, emptied.
    spare: Vec<u8>,
}

/// The entries of a map while they fit in one flat map.
struct Flat<M: Map> {
    /// The entries, in order.
    entries: Vec<EntryOf<M>>,
    /// Their encodings, one after the other: the sum of their sizes is its length.
    bytes: Vec<u8>,
}

/// What a finished build gives, besides the shards it stored.
pub(crate) enum Built<M: Map> {
    /// A flat map: its entries, in order, and their encodings one after the other. Nothing
    /// was stored.
    Flat {
        /// The entries.
        entries: Vec<EntryOf<M>>,
        /// Their encodings.
        bytes: Vec<u8>,
    },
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
    /// The entries while they fit in one flat map; `None` once they don't.
    flat: Option<Flat<M>>,
    levels: Vec<Level<M, K>>,
    /// The bytes of the key of the previous entry, if any: a buffer kept from entry to
    /// entry, so that no key is copied to be compared with the next.
    previous: Option<Vec<u8>>,
    totals: M::Totals,
}

impl<M: Map, S: FnMut(NewObject), K: Kept<M>> Builder<M, S, K> {
    /// A builder of an empty map.
    pub(crate) fn new(params: Params, sink: S) -> Self {
        Self {
            params,
            sink,
            flat: Some(Flat {
                entries: Vec::new(),
                bytes: Vec::new(),
            }),
            levels: Vec::new(),
            previous: None,
            totals: M::Totals::default(),
        }
    }

    /// A builder of a map that cuts from its first entry, whatever its size: for an update,
    /// which decides at the end whether the map is flat, and for a map known to be too large
    /// to be flat.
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
            Some(previous) if M::compare_key_bytes(previous, M::key_bytes(key)).is_ge() => {
                Err(BuildError::OutOfOrder {
                    previous: String::from_utf8_lossy(previous).into_owned(),
                    key: key.to_string(),
                })
            }
            _ => Ok(()),
        }
    }

    /// Adds the next entry.
    pub(crate) fn push(&mut self, key: M::Key, value: M::Value) -> Result<(), BuildError> {
        self.push_tested(key, value, None)
    }

    /// Adds the next entry, with what the hash test of the cut rule says of its key at level
    /// 0 if that is known.
    pub(crate) fn push_tested(
        &mut self,
        key: M::Key,
        value: M::Value,
        tested: Option<bool>,
    ) -> Result<(), BuildError> {
        let size = self.admit(&key, &value)?;
        match &mut self.flat {
            Some(flat) => {
                M::write_entry(&mut flat.bytes, &key, &value);
                flat.entries.push((key, value));
                self.overflow()
            }
            None => self.push_item(0, &Item::entry(&key, &value, size, tested)),
        }
    }

    /// Adds the next entry, which the caller keeps. It is copied only while the map may be
    /// flat; past that, the builder keeps no entry but the first of each node, and that one's
    /// key only.
    pub(crate) fn push_ref(&mut self, key: &M::Key, value: &M::Value) -> Result<(), BuildError> {
        let size = self.admit(key, value)?;
        match &mut self.flat {
            Some(flat) => {
                M::write_entry(&mut flat.bytes, key, value);
                flat.entries.push((key.clone(), value.clone()));
                self.overflow()
            }
            None => self.push_item(0, &Item::entry(key, value, size, None)),
        }
    }

    /// Checks that an entry may come next and that the rule bounds it, and counts it: its
    /// size. The builder is unchanged if it may not.
    fn admit(&mut self, key: &M::Key, value: &M::Value) -> Result<usize, BuildError> {
        self.check_order(key)?;
        let size = M::entry_size(key, value);
        self.params
            .check_item(M::key_bytes(key), size)
            .map_err(BuildError::Item)?;
        self.totals = M::add(self.totals, M::entry_totals(value));
        let previous = self.previous.get_or_insert_with(Vec::new);
        previous.clear();
        previous.extend_from_slice(M::key_bytes(key));
        Ok(size)
    }

    /// If the entries kept flat pass the flat limit, cuts them from the first. (A tree past it
    /// that the rule makes one node of is flat all the same: the root is then that node, see
    /// [`top`](Self::top).)
    fn overflow(&mut self) -> Result<(), BuildError> {
        if self
            .flat
            .as_ref()
            .is_none_or(|flat| flat.bytes.len() <= self.params.flat)
        {
            return Ok(());
        }
        let Some(Flat { entries, bytes }) = self.flat.take() else {
            return Ok(());
        };
        // Each entry was written already: its bytes are reused.
        let mut at = 0;
        for (key, value) in &entries {
            let size = M::entry_size(key, value);
            let written = bytes.get(at..at + size);
            at += size;
            let what = What::Entry {
                key,
                value,
                size,
                written,
            };
            self.push_item(0, &Item { what, tested: None })?;
        }
        Ok(())
    }

    /// Makes sure that `level` exists.
    fn reach(&mut self, level: usize) -> Result<(), BuildError> {
        while self.levels.len() <= level {
            let number = u8::try_from(self.levels.len()).map_err(|_| BuildError::TooDeep)?;
            self.levels.push(Level {
                cutter: Cutter::with_params(self.params, number),
                open: None,
                closed: None,
                stored: false,
                spare: Vec::new(),
            });
        }
        Ok(())
    }

    /// Adds an item to `level`.
    fn push_item(&mut self, level: usize, item: &Item<'_, M>) -> Result<(), BuildError> {
        self.reach(level)?;
        // A node that ended before this item is not the only one of its level: a shard.
        if let Some(node) = self.levels[level].closed.take() {
            self.close(level, node)?;
        }
        let current = &mut self.levels[level];
        let (ends, _) = current
            .cutter
            .push_known(M::key_bytes(item.key()), item.size(), item.tested)
            .map_err(BuildError::Item)?;
        match &mut current.open {
            Some(open) => open.add(item),
            None => current.open = Some(Made::new(item, mem::take(&mut current.spare))),
        }
        if ends {
            current.closed = current.open.take().map(Closed::Made);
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
                self.close(below, held)?;
            }
        }
        if self.levels[..=level]
            .iter()
            .any(|current| current.open.is_some())
        {
            return Ok(Some(node));
        }
        if let Some(held) = self.levels[level].closed.take() {
            self.close(level, held)?;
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
        self.flat
            .as_ref()
            .is_none_or(|flat| flat.entries.is_empty())
            && self.levels.iter().all(|current| {
                !current.stored && current.closed.is_none() && current.open.is_none()
            })
    }

    /// Stores a node of `level` made here as a shard, or takes a kept one as it is, and adds
    /// the pointer to it to the level above.
    fn close(&mut self, level: usize, node: Closed<M, K>) -> Result<(), BuildError> {
        match node {
            Closed::Made(made) => {
                let pointer = self.store(level, made);
                self.push_item(level + 1, &Item::pointer(&pointer, None))
            }
            Closed::Kept(node) => {
                self.levels[level].stored = true;
                self.push_item(level + 1, &Item::pointer(node.pointer(), node.tested()))
            }
        }
    }

    /// Stores a node of `level` as a shard, and returns the pointer to it.
    fn store(&mut self, level: usize, mut made: Made<M>) -> M::Pointer {
        let current = &mut self.levels[level];
        current.stored = true;
        let (bytes, buffer) = made.write(M::SHARD_TYPE, current.cutter.level());
        current.spare = buffer;
        let hash = M::SHARD_TYPE.hash(&bytes);
        (self.sink)(NewObject {
            ty: M::SHARD_TYPE,
            hash,
            bytes,
        });
        M::pointer(made.first, hash, made.totals, made.entries_size)
    }

    /// Ends every level, from level 0 up, until one above level 0 is a single node: the
    /// root. Levels with no node are passed: an update that kept a node whole and removed
    /// everything else has none below it. `None` if the build holds no node at all.
    ///
    /// For a map whose root may be flat (a tree), a level 0 of one node with nothing above it
    /// is the root too: the map is flat, and that node, with the root's type at level 0, is
    /// its flat root.
    fn top(&mut self) -> Result<Option<Top<K>>, BuildError> {
        let alone = M::FLAT_ROOT
            && self
                .levels
                .iter()
                .skip(1)
                .all(|above| !above.stored && above.closed.is_none() && above.open.is_none());
        // Each level above 0 has fewer nodes than the one below (see the rule), so this ends,
        // at the latest when `push_item` refuses a level past 255.
        let mut level = 0;
        while let Some(current) = self.levels.get_mut(level) {
            // A level holds an item not yet stored, or a node closed and held back, unless
            // all its nodes are below kept ones.
            let closed = current.closed.take();
            let open = current.open.take().map(Closed::Made);
            let single = (level > 0 || alone) && !current.stored;
            match (closed, open) {
                (Some(node), None) | (None, Some(node)) if single => {
                    let number = current.cutter.level();
                    return Ok(Some(match node {
                        Closed::Made(mut made) => Top::Made(made.write(M::ROOT_TYPE, number).0),
                        Closed::Kept(node) => Top::Kept(node),
                    }));
                }
                (closed, open) => {
                    for node in closed.into_iter().chain(open) {
                        self.close(level, node)?;
                    }
                }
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
        if let Some(Flat { entries, bytes }) = self.flat.take() {
            return Ok((Built::Flat { entries, bytes }, self.sink));
        }
        let built = match self.top()? {
            Some(Top::Made(root)) => Built::Sharded(root),
            Some(Top::Kept(never)) => match never {},
            // Past the flat limit, the entries fill one node of level 0 at least.
            None => Built::Flat {
                entries: Vec::new(),
                bytes: Vec::new(),
            },
        };
        Ok((built, self.sink))
    }
}
