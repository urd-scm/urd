//! Reading a sharded map back from its root, checking on the way what one object can't show
//! (see the [module documentation](super)).
//!
//! A reader walks down from the root. For each node it reads, it knows what the pointer to it
//! says, whether the node is the last of its level (it was reached through last pointers
//! only), and the first key of the next node, if any: everything needed to check that the
//! node has its place in the layout.
//!
//! A node read is a [`View`]: its bytes, checked alone, and where its items are in them
//! ([`Layout`]). A reader compares keys as bytes, finds one by binary search, follows a
//! pointer by reading it again from its bytes without building it, and builds only the entries
//! it gives out.
//!
//! A reader may start in the middle, after a key ([`Start`]). It walks down the same
//! way, but in each node it reads on the way down it moves to its place first: past the
//! entries before it, or to the pointer whose node holds it, the last one whose key is not
//! after the start. The nodes of the pointers before that one hold only keys before the
//! start, and are not read. Every node read is still reached through the pointer to it, with
//! the same place, and checked the same way.
//!
//! Each reader is written once, `async`, over a [`Fetch`]. The readers that take a function
//! returning the bytes at once run the same code with a [`Ready`] store, whose futures are
//! ready at their first poll.

use std::cmp::Ordering;

use super::{
    Checked, Decoded, EntryOf, Fetch, FetchError, Item, Layout, LayoutError, Map, Params,
    ReadError, Ready, ShardError, infallible, now,
};
use crate::Hash;
use crate::object::{ObjectError, ObjectType};

/// The bytes of the object `hash`, fetched and checked against it.
pub(crate) async fn fetch_object<F: Fetch>(
    fetch: &mut F,
    hash: Hash,
    ty: ObjectType,
) -> Result<Vec<u8>, FetchError<F::Error>> {
    let bytes = fetch
        .fetch(hash)
        .await
        .map_err(FetchError::Fetch)?
        .ok_or(ReadError::Missing(hash))?;
    if ty.hash(&bytes) == hash {
        Ok(bytes)
    } else {
        Err(ReadError::WrongHash(hash).into())
    }
}

/// [`fetch_object`] from a function that has the bytes at hand.
pub(crate) fn read_object<R: FnMut(Hash) -> Option<Vec<u8>>>(
    read: &mut R,
    hash: Hash,
    ty: ObjectType,
) -> Result<Vec<u8>, ReadError> {
    now(fetch_object(&mut Ready(read), hash, ty)).map_err(infallible)
}

/// A node read: its hash, its bytes, checked alone, and where its items are in them.
pub(crate) struct View<M: Map> {
    hash: Hash,
    bytes: Vec<u8>,
    layout: Layout<M>,
}

impl<M: Map> View<M> {
    /// The node's level.
    pub(crate) fn level(&self) -> u8 {
        self.layout.level()
    }

    /// The number of items.
    pub(crate) fn len(&self) -> usize {
        self.layout.len()
    }

    /// The key of item `i`, as bytes.
    pub(crate) fn key(&self, i: usize) -> &[u8] {
        self.layout.key(&self.bytes, i)
    }

    /// The bytes of item `i`: two items of one map are equal exactly when these are.
    pub(crate) fn item(&self, i: usize) -> &[u8] {
        self.layout.item(&self.bytes, i)
    }

    /// The key of the first item.
    fn first_key(&self) -> Option<&[u8]> {
        (self.len() > 0).then(|| self.key(0))
    }

    /// The key of the last item.
    fn last_key(&self) -> Option<&[u8]> {
        self.len().checked_sub(1).map(|last| self.key(last))
    }

    /// An error of a node that decoding checked: none happens.
    fn wrong(&self, error: impl Into<ObjectError>) -> ReadError {
        ReadError::Object {
            hash: self.hash,
            error: error.into(),
        }
    }

    /// Entry `i`, built.
    pub(crate) fn entry(&self, i: usize) -> Result<EntryOf<M>, ReadError> {
        match self.layout.read(&self.bytes, i) {
            Ok(Item::Entry(key, value)) => Ok((key, value)),
            // Decoding refused a pointer in a node of level 0.
            Ok(Item::Pointer(_)) => Err(self.wrong(ShardError::PointerAtLevelZero)),
            Err(error) => Err(self.wrong(error)),
        }
    }

    /// The value of entry `i`, built.
    fn value(&self, i: usize) -> Result<M::Value, ReadError> {
        self.entry(i).map(|(_, value)| value)
    }

    /// What pointer `i` says of the node it names, read again from its bytes.
    pub(crate) fn pointer(&self, i: usize) -> Result<Pointing<'_, M>, ReadError> {
        let skim = self
            .layout
            .skim(&self.bytes, i)
            .map_err(|error| self.wrong(error))?;
        // Decoding refused an entry in a node above level 0.
        let (id, entries_size) = skim
            .pointer
            .ok_or_else(|| self.wrong(ShardError::EntryAboveLevelZero))?;
        Ok(Pointing {
            first: self.key(i),
            id,
            totals: skim.totals,
            entries_size,
        })
    }
}

/// What a pointer says of the node it names: what reading that node checks.
pub(crate) struct Pointing<'a, M: Map> {
    /// The first key of the node, as bytes.
    pub(crate) first: &'a [u8],
    /// The node.
    pub(crate) id: Hash,
    /// The totals of the entries below.
    pub(crate) totals: M::Totals,
    /// The sum of the sizes of the entries below.
    pub(crate) entries_size: u64,
}

impl<'a, M: Map> Pointing<'a, M> {
    /// What `pointer` says.
    pub(crate) fn of(pointer: &'a M::Pointer) -> Self {
        Self {
            first: M::key_bytes(M::first(pointer)),
            id: M::id(pointer),
            totals: M::totals(pointer),
            entries_size: M::entries_size(pointer),
        }
    }
}

/// Decodes the node `hash`, whose bytes `fetch` gave and which hash to it, alone, with
/// `decode`: checked in full, and noted as checked to `fetch`, unless `fetch` remembers that
/// it was. A node it remembers is decoded without being checked alone again (see
/// [Nodes checked once](super::Fetch#nodes-checked-once)).
///
/// Why it is safe: the bytes were compared with `hash` before they came here, so they are
/// the bytes that were checked in full, which those checks would find right again.
fn decode_node<M: Map, F: Fetch>(
    fetch: &mut F,
    hash: Hash,
    decode: impl FnOnce(Option<Checked>) -> Result<Layout<M>, ObjectError>,
) -> Result<Layout<M>, ReadError> {
    let known = fetch.checked(hash);
    let layout = decode(known).map_err(|error| ReadError::Object { hash, error })?;
    if known.is_none() {
        fetch.note_checked(hash, layout.checked());
    }
    Ok(layout)
}

/// Reads and decodes the object a root id names, alone. If the map is never flat, checks what
/// the root of a tree shows alone, since a node of the same type may break it: that the root
/// has a level and two pointers, which carry more than the flat limit of entries.
///
/// With `record`, the layout keeps what the hash test said of each item.
pub(crate) async fn load_root<M: Map, F: Fetch>(
    params: Params,
    root: Hash,
    fetch: &mut F,
    record: bool,
) -> Result<View<M>, FetchError<F::Error>> {
    let bytes = fetch_object(fetch, root, M::ROOT_TYPE).await?;
    let layout = decode_node(fetch, root, |known| {
        M::layout_root(&bytes, params, record, known)
    })?;
    check_root::<M>(
        params,
        root,
        layout.level(),
        layout.len(),
        layout.entries_size,
    )?;
    Ok(View {
        hash: root,
        bytes,
        layout,
    })
}

/// Checks what the root `root` of a map that is never flat shows alone, from its level, its
/// number of items and the size of the entries below.
fn check_root<M: Map>(
    params: Params,
    root: Hash,
    level: u8,
    len: usize,
    entries_size: u64,
) -> Result<(), ReadError> {
    let wrong = |error| Err(ReadError::Layout { hash: root, error });
    match level {
        0 if !M::FLAT_ROOT => wrong(LayoutError::Flat),
        1.. if !M::FLAT_ROOT && len < 2 => wrong(LayoutError::TooFewPointers),
        1.. if !M::FLAT_ROOT && entries_size <= params.flat as u64 => wrong(LayoutError::Flat),
        _ => Ok(()),
    }
}

/// [`load_root`], giving the bytes of the root and the node whole, with all that decoding it
/// showed.
pub(crate) async fn load_root_decoded<M: Map, F: Fetch>(
    params: Params,
    root: Hash,
    fetch: &mut F,
) -> Result<(Vec<u8>, Decoded<M>), FetchError<F::Error>> {
    let bytes = fetch_object(fetch, root, M::ROOT_TYPE).await?;
    let decoded =
        M::decode_root(&bytes, params).map_err(|error| ReadError::Object { hash: root, error })?;
    let level = decoded.node.level();
    let len = decoded.sizes.len();
    check_root::<M>(params, root, level, len, decoded.entries_size)?;
    Ok((bytes, decoded))
}

/// Where a node sits, as the walk from the root knows it.
pub(crate) struct Place<'a> {
    /// The level of the node holding the pointer.
    pub(crate) parent_level: u8,
    /// Whether the node is the last of its level.
    pub(crate) last: bool,
    /// The first key of the next node of the level, as bytes, if any.
    pub(crate) upper: Option<&'a [u8]>,
}

/// Reads the node a pointer names, and decodes it alone, without checking its place: see
/// [`check_place`]. With `record`, the layout keeps what the hash test said of each item.
pub(crate) async fn fetch_node<M: Map, F: Fetch>(
    params: Params,
    fetch: &mut F,
    id: Hash,
    record: bool,
) -> Result<View<M>, FetchError<F::Error>> {
    let bytes = fetch_object(fetch, id, M::SHARD_TYPE).await?;
    let layout = decode_node(fetch, id, |known| {
        M::layout_shard(&bytes, params, record, known)
    })?;
    Ok(View {
        hash: id,
        bytes,
        layout,
    })
}

/// Checks a node read through a pointer against what the pointer says and its place.
pub(crate) fn check_place<M: Map>(
    node: &View<M>,
    pointer: &Pointing<'_, M>,
    place: &Place<'_>,
) -> Result<(), ReadError> {
    let wrong = |error| {
        Err(ReadError::Layout {
            hash: node.hash,
            error,
        })
    };
    // A node with pointers has a level of at least 1.
    let expected = place.parent_level.saturating_sub(1);
    if node.level() != expected {
        return wrong(LayoutError::Level {
            expected,
            found: node.level(),
        });
    }
    if node.first_key() != Some(pointer.first) {
        return wrong(LayoutError::FirstKey);
    }
    if node.layout.totals != pointer.totals || node.layout.entries_size != pointer.entries_size {
        return wrong(LayoutError::Totals);
    }
    // Decoding found where the cut rule ends the node, if it does: at its last item, since a
    // cut before it is refused.
    if !place.last && !node.layout.closed {
        return wrong(LayoutError::NotClosed);
    }
    if let Some(upper) = place.upper
        && node
            .last_key()
            .is_some_and(|last| M::compare_key_bytes(last, upper) != Ordering::Less)
    {
        return wrong(LayoutError::OutOfOrder);
    }
    Ok(())
}

/// Reads the node a pointer names, and checks it against the pointer and its place.
pub(crate) async fn descend<M: Map, F: Fetch>(
    params: Params,
    fetch: &mut F,
    pointer: &Pointing<'_, M>,
    place: &Place<'_>,
    record: bool,
) -> Result<View<M>, FetchError<F::Error>> {
    let node = fetch_node::<M, F>(params, fetch, pointer.id, record).await?;
    check_place(&node, pointer, place)?;
    Ok(node)
}

/// [`descend`] through an owned pointer, giving the node whole, with all that decoding it
/// showed.
pub(crate) async fn descend_decoded<M: Map, F: Fetch>(
    params: Params,
    fetch: &mut F,
    pointer: &M::Pointer,
    place: &Place<'_>,
) -> Result<Decoded<M>, FetchError<F::Error>> {
    let hash = M::id(pointer);
    let bytes = fetch_object(fetch, hash, M::SHARD_TYPE).await?;
    let (layout, node) =
        M::layout_shard_built(&bytes, params).map_err(|error| ReadError::Object { hash, error })?;
    let view = View {
        hash,
        bytes,
        layout,
    };
    check_place(&view, &Pointing::of(pointer), place)?;
    Ok(view.layout.into_decoded(node))
}

/// Finds the entry whose key is `key`, as bytes, in the map whose root is `root`, reading
/// one node per level and checking each against the pointer to it.
pub(crate) async fn lookup_async<M: Map, F: Fetch>(
    params: Params,
    root: Hash,
    key: &[u8],
    mut fetch: F,
) -> Result<Option<M::Value>, FetchError<F::Error>> {
    let mut node = load_root::<M, F>(params, root, &mut fetch, false).await?;
    let mut last = true;
    let mut upper: Option<Vec<u8>> = None;
    loop {
        if node.level() == 0 {
            return match node.layout.search(&node.bytes, key) {
                Ok(i) => Ok(Some(node.value(i)?)),
                Err(_) => Ok(None),
            };
        }
        // The last pointer whose first key is at most `key`.
        let next = node.layout.not_after(&node.bytes, key);
        let Some(i) = next.checked_sub(1) else {
            return Ok(None);
        };
        last = last && next == node.len();
        if next < node.len() {
            upper = Some(node.key(next).to_vec());
        }
        let pointer = node.pointer(i)?;
        let place = Place {
            parent_level: node.level(),
            last,
            upper: upper.as_deref(),
        };
        let below = descend::<M, F>(params, &mut fetch, &pointer, &place, false).await?;
        node = below;
    }
}

/// [`lookup_async`] with a function that has the bytes at hand.
pub(crate) fn lookup<M: Map, R: FnMut(Hash) -> Option<Vec<u8>>>(
    params: Params,
    root: Hash,
    key: &[u8],
    read: R,
) -> Result<Option<M::Value>, ReadError> {
    now(lookup_async::<M, Ready<R>>(params, root, key, Ready(read))).map_err(infallible)
}

/// One node on the path from the root to the entries being read.
pub(crate) struct Frame<M: Map> {
    /// The node.
    pub(crate) node: View<M>,
    /// The next item to give, or to follow.
    pub(crate) next: usize,
    /// Whether the node is the last of its level.
    pub(crate) last: bool,
    /// The first key of the next node of its level, if any: the key of the item
    /// `upper.1` of the frame at depth `upper.0` of the stack, below this one.
    pub(crate) upper: Option<(usize, usize)>,
}

impl<M: Map> Frame<M> {
    /// The frame of a node just read, which is the last of its level or not, and is followed
    /// on its level by a node whose first key is the one `upper` names.
    pub(crate) fn new(node: View<M>, last: bool, upper: Option<(usize, usize)>) -> Self {
        Self {
            node,
            next: 0,
            last,
            upper,
        }
    }

    /// Moves the frame of a node just read to the place of `start`: past its entries before
    /// it, or to the last pointer whose key is not after the start's, whose node holds the
    /// place. The nodes of the pointers before it end before that pointer's key, so they hold
    /// only keys before the start.
    ///
    /// Says whether all that is left in the frame comes at or after the start: then nothing
    /// below it is before the start either, and the reader is at its place.
    pub(crate) fn seek(&mut self, start: &Start<M::Key>) -> bool {
        let key = M::key_bytes(start.key());
        if self.node.level() == 0 {
            let before =
                (self.node.layout).partition(&self.node.bytes, |key| !start.admits::<M>(key));
            self.next = self.next.max(before);
            true
        } else {
            let not_after = self.node.layout.not_after(&self.node.bytes, key);
            self.next = not_after.saturating_sub(1);
            not_after == 0
        }
    }

    /// What follows the item `i` of this frame, at depth `depth` of its stack, on its
    /// level: whether the node it names is the last of its level, and what names the first
    /// key of the next node.
    pub(crate) fn below(&self, depth: usize, i: usize) -> (bool, Option<(usize, usize)>) {
        let next = i + 1;
        if next < self.node.len() {
            (false, Some((depth, next)))
        } else {
            (self.last, self.upper)
        }
    }
}

/// The key that `upper` names in `stack`, as bytes: see [`Frame::upper`].
pub(crate) fn upper_key<M: Map>(
    stack: &[Frame<M>],
    upper: Option<(usize, usize)>,
) -> Option<&[u8]> {
    upper.map(|(depth, i)| stack[depth].node.key(i))
}

/// Where a reader that does not start at the first key of a map starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Start<K> {
    /// At this key, or at the first after it if the map does not have it.
    At(K),
    /// At the first key after this one.
    After(K),
}

impl<K: Ord> Start<K> {
    /// The key the start is defined by.
    fn key(&self) -> &K {
        match self {
            Self::At(key) | Self::After(key) => key,
        }
    }

    /// Whether an entry with the key whose bytes are `key` is at or past the start.
    fn admits<M: Map<Key = K>>(&self, key: &[u8]) -> bool {
        let order = M::compare_key_bytes(key, M::key_bytes(self.key()));
        match self {
            Self::At(_) => order != Ordering::Less,
            Self::After(_) => order == Ordering::Greater,
        }
    }
}

/// Moves `frame`, just read, to the place of `start`, if the reader is not there yet; once it
/// is, there is nothing more to move to.
pub(crate) fn seek<M: Map>(start: &mut Option<Start<M::Key>>, frame: &mut Frame<M>) {
    if let Some(place) = start
        && frame.seek(place)
    {
        *start = None;
    }
}

/// The entries of a map in order, read from its root through a [`Fetch`]. It holds one node
/// per level. An iterator can't wait, so this is a type with an `async` [`next`](Self::next);
/// [`Walk`] is the iterator over it.
pub(crate) struct AsyncWalk<M: Map, F> {
    params: Params,
    fetch: F,
    root: Hash,
    /// Where the walk starts, until it is there.
    start: Option<Start<M::Key>>,
    /// `None` until the root is read.
    stack: Option<Vec<Frame<M>>>,
    /// Set after the last entry or the first error.
    done: bool,
}

impl<M: Map, F: Fetch> AsyncWalk<M, F> {
    /// A walk over the map whose root is `root`.
    pub(crate) fn new(params: Params, root: Hash, fetch: F) -> Self {
        Self::starting(params, root, None, fetch)
    }

    /// A walk over the entries of the map whose root is `root` that come at or after `start`,
    /// or all of them.
    pub(crate) fn starting(
        params: Params,
        root: Hash,
        start: Option<Start<M::Key>>,
        fetch: F,
    ) -> Self {
        Self {
            params,
            fetch,
            root,
            start,
            stack: None,
            done: false,
        }
    }

    /// The next entry, `None` at the end. After an error, `None`.
    pub(crate) async fn next(&mut self) -> Option<Result<EntryOf<M>, FetchError<F::Error>>> {
        if self.done {
            return None;
        }
        let step = self.step().await;
        if !matches!(step, Ok(Some(_))) {
            self.done = true;
        }
        step.transpose()
    }

    /// The next entry, or `None` at the end.
    async fn step(&mut self) -> Result<Option<EntryOf<M>>, FetchError<F::Error>> {
        let stack = if let Some(stack) = &mut self.stack {
            stack
        } else {
            let root = load_root::<M, F>(self.params, self.root, &mut self.fetch, false).await?;
            let mut frame = Frame::new(root, true, None);
            seek(&mut self.start, &mut frame);
            self.stack.insert(vec![frame])
        };
        // The flat rule needs no check here. Each pointer read was checked to carry the size
        // of its node, which a node of level 0 measures and a node above sums from its
        // pointers: so the root's pointers carry the size of all the entries, and a sharded
        // root that carries at most the flat limit was refused. And the first node of level 0
        // was checked to be closed, not being the last: the rule makes two nodes of the
        // entries at least.
        loop {
            let depth = stack.len().wrapping_sub(1);
            let Some(frame) = stack.last_mut() else {
                return Ok(None);
            };
            let i = frame.next;
            if i >= frame.node.len() {
                stack.pop();
                continue;
            }
            frame.next += 1;
            let frame = &stack[depth];
            if frame.node.level() == 0 {
                return Ok(Some(frame.node.entry(i)?));
            }
            let (last, upper) = frame.below(depth, i);
            let pointer = frame.node.pointer(i)?;
            let place = Place {
                parent_level: frame.node.level(),
                last,
                upper: upper_key(stack, upper),
            };
            let node =
                descend::<M, F>(self.params, &mut self.fetch, &pointer, &place, false).await?;
            let mut frame = Frame::new(node, last, upper);
            seek(&mut self.start, &mut frame);
            stack.push(frame);
        }
    }
}

/// The entries of a map in order, read from its root with a function that has the bytes at
/// hand: an [`AsyncWalk`] whose every step is ready at once.
pub(crate) struct Walk<M: Map, R> {
    walk: AsyncWalk<M, Ready<R>>,
}

impl<M: Map, R: FnMut(Hash) -> Option<Vec<u8>>> Walk<M, R> {
    /// A walk over the map whose root is `root`.
    pub(crate) fn new(params: Params, root: Hash, read: R) -> Self {
        Self::starting(params, root, None, read)
    }

    /// A walk over the entries of the map whose root is `root` that come at or after `start`,
    /// or all of them.
    pub(crate) fn starting(
        params: Params,
        root: Hash,
        start: Option<Start<M::Key>>,
        read: R,
    ) -> Self {
        Self {
            walk: AsyncWalk::starting(params, root, start, Ready(read)),
        }
    }
}

impl<M: Map, R: FnMut(Hash) -> Option<Vec<u8>>> Iterator for Walk<M, R> {
    type Item = Result<EntryOf<M>, ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        now(self.walk.next()).map(|entry| entry.map_err(infallible))
    }
}
