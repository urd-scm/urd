//! Decoding a node straight from its bytes: each item read once, checked without being built,
//! and the rules of one node (see "What one object proves" in the [module documentation](super))
//! checked from what the reading saw. Nothing is decoded to a generic value first, and
//! nothing is encoded again.
//!
//! **A layout, not a list.** What decoding gives is a [`Layout`]: where each item is in the
//! node's bytes, and where its key is, with the facts of the node (its level, the size and
//! totals of the entries in and below it, whether the cut rule ends it at its last item). An
//! item is checked as it is read, its name or path included, but not built: no key is
//! allocated, no value made. A reader builds only the items it gives out ([`Layout::read`]),
//! compares keys as bytes, and finds a key by binary search over them; a lookup builds one
//! entry, a comparison only the entries that differ. [`decode`] builds every item, for the
//! callers that want the node whole: the checks are the same, made once, by the same code.
//!
//! **Canonical form, checked while reading.** The bytes of a valid node are its only
//! encoding. The reader of CBOR ([`Reader`]) refuses a head that is not the shortest, an
//! indefinite length, and anything outside the subset; this decoder refuses a map key out of
//! order or unknown, a field written empty (the list of items), an item of the wrong shape
//! or with an element too many or too few, and items whose keys are not strictly increasing.
//! What is left has one encoding, so the bytes need not be encoded again to be compared; and
//! two items of one map are equal exactly when their bytes are.
//!
//! **Sizes, from the bytes.** The size of an item is the length of its encoding, which for a
//! canonical item is the bytes it was read from: the decoder measures each by how far the
//! reader moved. The cut rule, the limit, and the size of the entries a node holds use those.
//!
//! **What an update reuses.** [`decode`] gives, besides the node, the size of each item,
//! where the items lie in the bytes, and what the hash test of the cut rule said of each item
//! where checking the cuts ran it: an update that makes a node again from the items it read
//! copies their bytes or reuses those tests instead of doing the work again.
//!
//! **The level comes last.** A node is the map `{0: [items], 1: level}`: its items are read
//! before its level. So an item is read by its own shape, as an entry or a pointer, which
//! each map tells apart by its first elements; the first item says which the node holds.
//! Once the level is read, entries at a level above 0, or pointers at level 0, or both, are
//! refused, as they are when the level is known first. The cut rule needs the level, so it
//! runs over the keys and sizes once the items are read.

use std::cmp::Ordering;
use std::num::NonZeroU8;
use std::ops::Range;

use super::{Checked, Cutter, EntryOf, ITEMS, LEVEL, Map, Node, Params, Role, ShardError};
use crate::Hash;
use crate::cbor::{DecodeError, Reader};
use crate::object::{self, ObjectError, ObjectType};
use crate::schema;

/// An item of a node, read alone: an entry or a pointer, as its shape says.
pub(crate) enum Item<M: Map> {
    /// An entry.
    Entry(M::Key, M::Value),
    /// A pointer to a node of the level below.
    Pointer(M::Pointer),
}

/// What reading an item without building it shows: where its key is, what it counts, and,
/// for a pointer, what it says of the node it names.
pub(crate) struct Skim<M: Map> {
    /// Where its key is in the input of the reader that read it.
    pub(crate) key: Range<usize>,
    /// Its totals: those of the entry, or those the pointer carries.
    pub(crate) totals: M::Totals,
    /// For a pointer, the node it names and the size of the entries below it; `None` for an
    /// entry.
    pub(crate) pointer: Option<(Hash, u64)>,
}

/// A node, decoded alone and checked, its items built, with what its bytes showed of it
/// besides its items.
pub(crate) struct Decoded<M: Map> {
    /// The node.
    pub(crate) node: Node<M>,
    /// The sum of the sizes of the entries in and below the node: of its entries, as their
    /// bytes measured them, or as its pointers carry it, saturating.
    pub(crate) entries_size: u64,
    /// Whether the cut rule ends the node at its last item, as it ends every node but the
    /// last of its level. A flat map is not cut: for it, `false`.
    #[cfg(test)]
    pub(crate) closed: bool,
    /// The size of each item, in order: the length of the bytes it was read from.
    pub(crate) sizes: Vec<usize>,
    /// Where the items are in the object's bytes, one after the other: from the first byte
    /// of the first to the last byte of the last. Empty for a node with no item.
    pub(crate) items: Range<usize>,
    /// What the hash test of the cut rule said of each item, in order, where checking the
    /// node's cuts ran it; `None` where the rule ended the node or not without it, and for
    /// every item of a flat map, which is not cut. An update that makes the node again from
    /// the same items need not run it again.
    pub(crate) tested: Vec<Option<bool>>,
}

/// The items of a node, built as decoding reads them: entries or pointers, as the first is.
pub(crate) struct Built<M: Map> {
    entries: Vec<EntryOf<M>>,
    pointers: Vec<M::Pointer>,
}

/// Where an item is in the bytes of its node.
#[derive(Clone, Copy, Debug)]
struct Place {
    /// Its first byte. It ends where the next item starts, the last where the items end.
    start: usize,
    /// Its key: from this byte...
    key_start: usize,
    /// ...to this one, excluded.
    key_end: usize,
}

/// A node decoded alone and checked, its items left in its bytes: where each one is, with
/// the facts of the node. Its positions are those of the bytes it was decoded from, which
/// every method takes again.
pub(crate) struct Layout<M: Map> {
    /// The level: 0 for a node of entries, or a flat map.
    level: u8,
    places: Vec<Place>,
    /// Where the items are, one after the other. Empty for a node with no item.
    items: Range<usize>,
    /// As [`Decoded::entries_size`].
    pub(crate) entries_size: u64,
    /// As [`Decoded::closed`].
    pub(crate) closed: bool,
    /// The totals of the entries in and below the node: summed over its entries, or over
    /// what its pointers carry.
    pub(crate) totals: M::Totals,
    /// As [`Decoded::tested`], when decoding was asked to keep it; else empty.
    pub(crate) tested: Vec<Option<bool>>,
}

impl<M: Map> Layout<M> {
    /// The node's level.
    pub(crate) fn level(&self) -> u8 {
        self.level
    }

    /// What checking the node alone found, besides that it is right, for a reader that reads
    /// it again: see [`Checked`].
    pub(crate) fn checked(&self) -> Checked {
        Checked {
            closed: self.closed,
        }
    }

    /// The number of items.
    pub(crate) fn len(&self) -> usize {
        self.places.len()
    }

    /// Where the items are in the node's bytes, one after the other: from the first byte of
    /// the first to the last byte of the last. Empty for a node with no item.
    pub(crate) fn items(&self) -> Range<usize> {
        self.items.clone()
    }

    /// Where item `i` is.
    fn range(&self, i: usize) -> Range<usize> {
        let end = self
            .places
            .get(i + 1)
            .map_or(self.items.end, |next| next.start);
        self.places[i].start..end
    }

    /// The bytes of item `i`, in the node's bytes `bytes`.
    pub(crate) fn item<'a>(&self, bytes: &'a [u8], i: usize) -> &'a [u8] {
        &bytes[self.range(i)]
    }

    /// The key of item `i`, as bytes.
    pub(crate) fn key<'a>(&self, bytes: &'a [u8], i: usize) -> &'a [u8] {
        let place = self.places[i];
        &bytes[place.key_start..place.key_end]
    }

    /// The size of item `i`: the length of its bytes.
    pub(crate) fn size(&self, i: usize) -> usize {
        self.range(i).len()
    }

    /// The index of the first item whose key is not before `key`, in the order of keys: the
    /// item at `key`, if any, or where it would be.
    pub(crate) fn search(&self, bytes: &[u8], key: &[u8]) -> Result<usize, usize> {
        self.places.binary_search_by(|place| {
            M::compare_key_bytes(&bytes[place.key_start..place.key_end], key)
        })
    }

    /// The number of items whose key is at most `key`.
    pub(crate) fn not_after(&self, bytes: &[u8], key: &[u8]) -> usize {
        self.partition(bytes, |item| {
            M::compare_key_bytes(item, key) != Ordering::Greater
        })
    }

    /// The number of items, from the first, whose key passes `test`, which holds of the keys
    /// up to some item and of none after: the place where it stops holding.
    pub(crate) fn partition(&self, bytes: &[u8], test: impl Fn(&[u8]) -> bool) -> usize {
        self.places
            .partition_point(|place| test(&bytes[place.key_start..place.key_end]))
    }

    /// Item `i`, built from its bytes, which decoding checked.
    pub(crate) fn read(&self, bytes: &[u8], i: usize) -> Result<Item<M>, ObjectError> {
        Ok(M::read_item(&mut Reader::new(self.item(bytes, i)))?.1)
    }

    /// What item `i` says, read again from its bytes without building it.
    pub(crate) fn skim(&self, bytes: &[u8], i: usize) -> Result<Skim<M>, ObjectError> {
        M::skim_item(&mut Reader::new(self.item(bytes, i)))
    }

    /// The node of this layout, whose items, built in order, are `built`.
    fn node(&self, built: Built<M>) -> Node<M> {
        // Decoding refused the items of the other kind than its level says.
        debug_assert!(built.entries.is_empty() || built.pointers.is_empty());
        match NonZeroU8::new(self.level) {
            None => Node::Entries(built.entries),
            Some(level) => Node::Pointers(level, built.pointers),
        }
    }

    /// The decoded node `node`, with the facts of this layout.
    pub(crate) fn into_decoded(self, node: Node<M>) -> Decoded<M> {
        Decoded {
            node,
            entries_size: self.entries_size,
            #[cfg(test)]
            closed: self.closed,
            sizes: (0..self.len()).map(|i| self.size(i)).collect(),
            items: self.items(),
            tested: self.tested,
        }
    }
}

/// Decodes the node of type `ty` whose bytes are `bytes`, alone, checks the rules of one node
/// with the constants `params`, and builds its items. `what` names it in errors.
///
/// `flat_root`: the node is the object a root id names, in a map whose root may be flat (a
/// tree): flat at level 0, the root of a sharded map above. Else it is a node of the rule
/// alone: a shard, or a node of a list of file changes, the top one included.
pub(crate) fn decode<M: Map>(
    bytes: &[u8],
    ty: ObjectType,
    what: &'static str,
    params: Params,
    flat_root: bool,
) -> Result<Decoded<M>, ObjectError> {
    let (layout, node) = layout_built::<M>(bytes, ty, what, params, flat_root)?;
    Ok(layout.into_decoded(node))
}

/// [`decode`], giving the layout of the node beside it.
pub(crate) fn layout_built<M: Map>(
    bytes: &[u8],
    ty: ObjectType,
    what: &'static str,
    params: Params,
    flat_root: bool,
) -> Result<(Layout<M>, Node<M>), ObjectError> {
    let mut built = Built {
        entries: Vec::new(),
        pointers: Vec::new(),
    };
    let layout = read::<M>(
        bytes,
        ty,
        what,
        params,
        flat_root,
        true,
        None,
        Some(&mut built),
    )?;
    let node = layout.node(built);
    Ok((layout, node))
}

/// Decodes the node of type `ty` whose bytes are `bytes`, alone, and checks the rules of one
/// node with the constants `params`, as [`decode`] does, without building its items: where
/// they are. With `record`, it keeps what the hash test said of each item.
///
/// `known`: what checking these bytes in full found before, if a reader did, with the same
/// type and constants (see [Nodes checked once](super::Fetch#nodes-checked-once)). Then,
/// unless `record` asks for the hash tests, the checks that only refuse are not run again:
/// the cut rule over the items, and what the entries of a map obey besides
/// ([`Map::check_entries`]); whether the node ends at a cut is taken from `known`. Those
/// checks depend only on the bytes, the type and the constants, so they would find the
/// same again. The items are read as always, to know where they are, with what they count.
pub(crate) fn layout<M: Map>(
    bytes: &[u8],
    ty: ObjectType,
    what: &'static str,
    params: Params,
    flat_root: bool,
    record: bool,
    known: Option<Checked>,
) -> Result<Layout<M>, ObjectError> {
    read::<M>(bytes, ty, what, params, flat_root, record, known, None)
}

/// [`layout`], building the items it keeps into `built`, if given.
#[allow(
    clippy::too_many_arguments,
    reason = "the constants, the role and what is known of a node, as a reader knows them"
)]
fn read<M: Map>(
    bytes: &[u8],
    ty: ObjectType,
    what: &'static str,
    params: Params,
    flat_root: bool,
    record: bool,
    known: Option<Checked>,
    built: Option<&mut Built<M>>,
) -> Result<Layout<M>, ObjectError> {
    let payload = object::payload(bytes, ty)?;
    // Where the payload starts in the bytes: the place of an item there is its place in them.
    let envelope = bytes.len() - payload.len();
    let mut reader = Reader::new(payload);
    let mut items = Items::<M>::new(envelope);
    let mut built = built;
    let mut level = None;
    let fields = schema::read_map(&mut reader, what)?;
    let mut previous = None;
    for _ in 0..fields {
        let key = schema::read_key(&mut reader, previous)?;
        previous = Some(key);
        match key {
            ITEMS => items.read(&mut reader, bytes, what, built.as_deref_mut())?,
            LEVEL => level = Some(read_level(&mut reader)?),
            _ => return Err(ObjectError::UnknownField { what, key }),
        }
    }
    if !reader.is_empty() {
        return Err(DecodeError::TrailingBytes.into());
    }

    let Items {
        places,
        pointers,
        mixed,
        size,
        totals,
        carried,
        place,
        ..
    } = items;
    let level = match level {
        None if mixed || pointers == Some(true) => {
            return Err(ShardError::PointerAtLevelZero.into());
        }
        None => 0,
        Some(_) if mixed || pointers == Some(false) => {
            return Err(ShardError::EntryAboveLevelZero.into());
        }
        Some(level) => level.get(),
    };
    let entries_size = if level == 0 {
        u64::try_from(size).unwrap_or(u64::MAX)
    } else {
        carried
    };
    let role = match level {
        _ if !flat_root => Role::Node,
        0 => Role::Flat,
        _ => Role::Root { entries_size },
    };
    let count = places.len();
    match role {
        Role::Root { .. } if count < 2 => return Err(ShardError::TooFewPointers.into()),
        Role::Root { entries_size } if entries_size <= params.flat as u64 => {
            return Err(ShardError::TooSmall { size: entries_size }.into());
        }
        Role::Node if count == 0 => return Err(ShardError::Empty.into()),
        Role::Flat | Role::Root { .. } | Role::Node => {}
    }
    if size > params.limit {
        return Err(ShardError::TooLarge { size }.into());
    }
    let mut layout = Layout {
        level,
        places,
        items: place.start + envelope..place.end + envelope,
        entries_size,
        closed: false,
        totals,
        tested: Vec::new(),
    };
    // Checked in full before, these bytes keep every rule of one node: no cut before their
    // last item, nothing their entries break besides. Whether they end at a cut was found
    // then.
    if let Some(known) = known
        && !record
    {
        layout.closed = known.closed;
        return Ok(layout);
    }
    // Past the flat limit, a flat map is one node of the rule: no cut before its last item
    // either. It is not cut, so what the hash test said of its items is not kept.
    let checked = role != Role::Flat || size > params.flat;
    if checked {
        let mut tested = Vec::new();
        let record = (record && role != Role::Flat).then(|| {
            tested.reserve_exact(count);
            &mut tested
        });
        let keys = (0..count).map(|i| layout.key(bytes, i));
        let sizes = (0..count).map(|i| layout.size(i));
        match cuts(params, level, keys.zip(sizes), record)? {
            Some(index) if index + 1 < count => {
                return Err(ShardError::EarlyCut { index }.into());
            }
            cut => layout.closed = role != Role::Flat && cut.is_some(),
        }
        layout.tested = tested;
    }
    if level == 0 {
        M::check_entries((0..count).map(|i| layout.item(bytes, i)))?;
    }
    Ok(layout)
}

/// The position of the first item at which the cut rule ends a node of `level` that starts
/// with `items`, given by their keys and sizes, if any.
///
/// # Errors
///
/// An item the rule does not bound (see [`Cutter::push`]), among the items up to the cut.
#[cfg(test)]
pub(crate) fn first_cut<'a>(
    params: Params,
    level: u8,
    items: impl IntoIterator<Item = (&'a [u8], usize)>,
) -> Result<Option<usize>, ShardError> {
    cuts(params, level, items, None)
}

/// The position of the first item at which the cut rule ends a node of `level` that starts
/// with `items`, if any, noting in `tested`, if given, what the hash test said of each item
/// up to the cut, where the rule ran it.
///
/// # Errors
///
/// An item the rule does not bound (see [`Cutter::push`]), among the items up to the cut.
fn cuts<'a>(
    params: Params,
    level: u8,
    items: impl IntoIterator<Item = (&'a [u8], usize)>,
    mut tested: Option<&mut Vec<Option<bool>>>,
) -> Result<Option<usize>, ShardError> {
    let mut cutter = Cutter::with_params(params, level);
    for (index, (key, size)) in items.into_iter().enumerate() {
        let (ends, test) = cutter.push_known(key, size, None)?;
        if let Some(tested) = &mut tested {
            tested.push(test);
        }
        if ends {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

/// The level of a node, as written: 1 to 255.
fn read_level(reader: &mut Reader<'_>) -> Result<NonZeroU8, ObjectError> {
    let level = schema::read_unsigned(reader, "node level")?;
    let written = u8::try_from(level).ok().and_then(NonZeroU8::new);
    Ok(written.ok_or(ShardError::Level(level))?)
}

/// The items of a node, as they are read.
struct Items<M: Map> {
    /// Where the payload starts in the object's bytes.
    envelope: usize,
    /// Where each item kept is, in the object's bytes.
    places: Vec<Place>,
    /// Whether the items kept are pointers (else entries), once the first is read.
    pointers: Option<bool>,
    /// Whether an item of the other kind than the first came: the node is refused once its
    /// level says which kind is wrong.
    mixed: bool,
    /// The sum of the sizes of the items kept.
    size: usize,
    /// The sum of their totals.
    totals: M::Totals,
    /// The sum of the sizes of the entries the pointers kept carry, saturating.
    carried: u64,
    /// Where the items are in the payload.
    place: Range<usize>,
}

impl<M: Map> Items<M> {
    fn new(envelope: usize) -> Self {
        Self {
            envelope,
            places: Vec::new(),
            pointers: None,
            mixed: false,
            size: 0,
            totals: M::Totals::default(),
            carried: 0,
            place: 0..0,
        }
    }

    /// Reads the list of items of the payload `reader` reads, in the object `bytes`, building
    /// those it keeps into `built`, if given.
    fn read(
        &mut self,
        reader: &mut Reader<'_>,
        bytes: &[u8],
        what: &'static str,
        mut built: Option<&mut Built<M>>,
    ) -> Result<(), ObjectError> {
        let count = schema::read_array(reader, what)?;
        if count == 0 {
            // An empty list is written as no list.
            return Err(ObjectError::NotCanonical);
        }
        // Room for the items the rest of the input can hold, never more than it claims: a
        // claim is not proof.
        let room = usize::try_from(count)
            .unwrap_or(usize::MAX)
            .min(reader.remaining() / M::SMALLEST_ITEM);
        self.places.reserve(room);

        let first = reader.offset();
        for _ in 0..count {
            let start = reader.offset();
            if let Some(built) = built.as_deref_mut() {
                let (skim, item) = M::read_item(reader)?;
                let size = reader.offset() - start;
                if self.push(bytes, start, size, &skim)? {
                    match item {
                        Item::Entry(key, value) => {
                            built.entries.reserve(room);
                            built.entries.push((key, value));
                        }
                        Item::Pointer(pointer) => {
                            built.pointers.reserve(room);
                            built.pointers.push(pointer);
                        }
                    }
                }
            } else {
                let skim = M::skim_item(reader)?;
                let size = reader.offset() - start;
                self.push(bytes, start, size, &skim)?;
            }
        }
        self.place = first..reader.offset();
        Ok(())
    }

    /// Takes the next item, which starts at `start` in the payload and takes `size` bytes,
    /// checking that its key comes after the last one. Says whether it keeps it: not an item
    /// of the other kind than the first.
    fn push(
        &mut self,
        bytes: &[u8],
        start: usize,
        size: usize,
        skim: &Skim<M>,
    ) -> Result<bool, ObjectError> {
        let pointer = skim.pointer.is_some();
        if self.pointers.is_some_and(|kept| kept != pointer) {
            self.mixed = true;
            return Ok(false);
        }
        let place = Place {
            start: start + self.envelope,
            key_start: skim.key.start + self.envelope,
            key_end: skim.key.end + self.envelope,
        };
        if let Some(last) = self.places.last() {
            let last = &bytes[last.key_start..last.key_end];
            let key = &bytes[place.key_start..place.key_end];
            if M::compare_key_bytes(last, key) != Ordering::Less {
                return Err(ObjectError::NotCanonical);
            }
        }
        if let Some((_, carried)) = skim.pointer {
            if M::count(skim.totals) == 0 {
                return Err(ShardError::ZeroCount.into());
            }
            self.carried = self.carried.saturating_add(carried);
        }
        self.pointers = Some(pointer);
        self.totals = M::add(self.totals, skim.totals);
        self.places.push(place);
        self.size += size;
        Ok(true)
    }
}
