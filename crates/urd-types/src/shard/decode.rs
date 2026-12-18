//! Decoding a node straight from its bytes: each item read once, into what it holds, and the
//! rules of one node (see "What one object proves" in the [module documentation](super))
//! checked from what the reading saw. Nothing is decoded to a generic value first, and
//! nothing is encoded again.
//!
//! **Canonical form, checked while reading.** The bytes of a valid node are its only
//! encoding. The reader of CBOR ([`Reader`]) refuses a head that is not the shortest, an
//! indefinite length, and anything outside the subset; this decoder refuses a map key out of
//! order or unknown, a field written empty (the list of items), an item of the wrong shape
//! or with an element too many or too few, and items whose keys are not strictly increasing.
//! What is left has one encoding, so the bytes need not be encoded again to be compared.
//!
//! **Sizes, from the bytes.** The size of an item is the length of its encoding, which for a
//! canonical item is the bytes it was read from: the decoder measures each by how far the
//! reader moved. The cut rule, the limit, and the size of the entries a node holds use those.
//!
//! **What an update reuses.** The decoder gives, besides the node, the size of each item,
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

use std::num::NonZeroU8;
use std::ops::Range;

use super::{Cutter, EntryOf, ITEMS, LEVEL, Map, Node, Params, Role, ShardError, entries_size};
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

/// A node, decoded alone and checked, with what its bytes showed of it besides its items.
pub(crate) struct Decoded<M: Map> {
    /// The node.
    pub(crate) node: Node<M>,
    /// The sum of the sizes of the entries in and below the node: of its entries, as their
    /// bytes measured them, or as its pointers carry it, saturating.
    pub(crate) entries_size: u64,
    /// Whether the cut rule ends the node at its last item, as it ends every node but the
    /// last of its level. A flat map is not cut: for it, `false`.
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

/// Decodes the node of type `ty` whose bytes are `bytes`, alone, and checks the rules of one
/// node with the constants `params`. `what` names it in errors.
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
    let payload = object::payload(bytes, ty)?;
    // Where the payload starts in the bytes: the place of an item there is its place in them.
    let envelope = bytes.len() - payload.len();
    let mut reader = Reader::new(payload);
    let mut items = Items::<M>::default();
    let mut level = None;
    let fields = schema::read_map(&mut reader, what)?;
    let mut previous = None;
    for _ in 0..fields {
        let key = schema::read_key(&mut reader, previous)?;
        previous = Some(key);
        match key {
            ITEMS => items.read(&mut reader, payload.len(), what)?,
            LEVEL => level = Some(read_level(&mut reader)?),
            _ => return Err(ObjectError::UnknownField { what, key }),
        }
    }
    if !reader.is_empty() {
        return Err(DecodeError::TrailingBytes.into());
    }

    let Items {
        entries,
        pointers,
        sizes,
        size,
        mixed,
        place,
    } = items;
    let items = place.start + envelope..place.end + envelope;
    let node = match level {
        None if mixed || !pointers.is_empty() => {
            return Err(ShardError::PointerAtLevelZero.into());
        }
        None => Node::Entries(entries),
        Some(_) if mixed || !entries.is_empty() => {
            return Err(ShardError::EntryAboveLevelZero.into());
        }
        Some(level) => Node::Pointers(level, pointers),
    };
    let entries_size = match &node {
        Node::Entries(_) => u64::try_from(size).unwrap_or(u64::MAX),
        Node::Pointers(_, pointers) => entries_size::<M>(pointers),
    };
    let role = match &node {
        _ if !flat_root => Role::Node,
        Node::Entries(_) => Role::Flat,
        Node::Pointers(..) => Role::Root { entries_size },
    };
    let count = sizes.len();
    match role {
        Role::Root { .. } if count < 2 => return Err(ShardError::TooFewPointers.into()),
        Role::Root { entries_size } if entries_size <= params.flat as u64 => {
            return Err(ShardError::TooSmall { size: entries_size }.into());
        }
        Role::Node if count == 0 => return Err(ShardError::Empty.into()),
        Role::Flat if size > params.flat => check_one_node(params, &node, &sizes)?,
        Role::Flat | Role::Root { .. } | Role::Node => {}
    }
    if size > params.limit {
        return Err(ShardError::TooLarge { size }.into());
    }
    let mut tested = Vec::new();
    let closed = role != Role::Flat && {
        tested.reserve_exact(count);
        let cut = match &node {
            Node::Entries(entries) => {
                let keys = entries.iter().map(|(key, _)| M::key_bytes(key));
                cuts(
                    params,
                    0,
                    keys.zip(sizes.iter().copied()),
                    Some(&mut tested),
                )?
            }
            Node::Pointers(level, pointers) => {
                let keys = pointers
                    .iter()
                    .map(|pointer| M::key_bytes(M::first(pointer)));
                let items = keys.zip(sizes.iter().copied());
                cuts(params, level.get(), items, Some(&mut tested))?
            }
        };
        match cut {
            Some(index) if index + 1 < count => {
                return Err(ShardError::EarlyCut { index }.into());
            }
            cut => cut.is_some(),
        }
    };
    if let Node::Entries(entries) = &node {
        M::check_entries(entries)?;
    }
    Ok(Decoded {
        node,
        entries_size,
        closed,
        sizes,
        items,
        tested,
    })
}

/// Checks that the cut rule makes one node of the entries of a flat map `node`, of the sizes
/// `sizes`: no cut before the last. What a flat map past the flat limit must be. (Past the
/// limit, it is too large, which the caller says.)
///
/// # Errors
///
/// [`ShardError::EarlyCut`], or an entry the rule does not bound.
fn check_one_node<M: Map>(
    params: Params,
    node: &Node<M>,
    sizes: &[usize],
) -> Result<(), ShardError> {
    let Node::Entries(entries) = node else {
        return Ok(());
    };
    if sizes.iter().sum::<usize>() > params.limit {
        return Ok(());
    }
    let keys = entries.iter().map(|(key, _)| M::key_bytes(key));
    match cuts(params, 0, keys.zip(sizes.iter().copied()), None)? {
        Some(index) if index + 1 < entries.len() => Err(ShardError::EarlyCut { index }),
        _ => Ok(()),
    }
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
    /// The entries, if the first item is one.
    entries: Vec<EntryOf<M>>,
    /// The pointers, if the first item is one.
    pointers: Vec<M::Pointer>,
    /// The size of each item kept, in order.
    sizes: Vec<usize>,
    /// Their sum.
    size: usize,
    /// Whether an item of the other kind than the first came: the node is refused once its
    /// level says which kind is wrong.
    mixed: bool,
    /// Where the items are in the payload.
    place: Range<usize>,
}

impl<M: Map> Default for Items<M> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            pointers: Vec::new(),
            sizes: Vec::new(),
            size: 0,
            mixed: false,
            place: 0..0,
        }
    }
}

impl<M: Map> Items<M> {
    /// Reads the list of items of a payload of `len` bytes.
    fn read(
        &mut self,
        reader: &mut Reader<'_>,
        len: usize,
        what: &'static str,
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
        self.sizes.reserve(room);
        let first = len - reader.remaining();
        for _ in 0..count {
            let start = reader.remaining();
            let item = M::read_item(reader)?;
            let size = start - reader.remaining();
            self.push(item, size, room)?;
        }
        self.place = first..len - reader.remaining();
        Ok(())
    }

    /// Takes the next item, of `size` bytes, checking that its key comes after the last one.
    fn push(&mut self, item: Item<M>, size: usize, room: usize) -> Result<(), ObjectError> {
        match item {
            Item::Entry(key, value) => {
                if !self.pointers.is_empty() {
                    self.mixed = true;
                    return Ok(());
                }
                if self.entries.last().is_some_and(|(last, _)| *last >= key) {
                    return Err(ObjectError::NotCanonical);
                }
                if self.entries.is_empty() {
                    self.entries.reserve(room);
                }
                self.entries.push((key, value));
            }
            Item::Pointer(pointer) => {
                if !self.entries.is_empty() {
                    self.mixed = true;
                    return Ok(());
                }
                if self
                    .pointers
                    .last()
                    .is_some_and(|last| M::first(last) >= M::first(&pointer))
                {
                    return Err(ObjectError::NotCanonical);
                }
                if M::count(M::totals(&pointer)) == 0 {
                    return Err(ShardError::ZeroCount.into());
                }
                if self.pointers.is_empty() {
                    self.pointers.reserve(room);
                }
                self.pointers.push(pointer);
            }
        }
        self.sizes.push(size);
        self.size += size;
        Ok(())
    }
}
