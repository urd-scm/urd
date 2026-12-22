//! Reading a sharded map back from its root, checking on the way what one object can't show
//! (see the [module documentation](super)).
//!
//! A reader walks down from the root. For each node it reads, it knows what the pointer to it
//! says, whether the node is the last of its level (it was reached through last pointers
//! only), and the first key of the next node, if any: everything needed to check that the
//! node has its place in the layout.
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

use std::borrow::Borrow;
use std::vec;

use super::{
    Decoded, EntryOf, Fetch, FetchError, LayoutError, Map, Node, Params, ReadError, Ready,
    infallible, now,
};
use crate::Hash;
use crate::object::ObjectType;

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

/// Reads and decodes the object a root id names. If the map is never flat, checks what the
/// root of a tree shows alone, since a node of the same type may break it: that the root has
/// a level and two pointers, which carry more than the flat limit of entries.
pub(crate) async fn load_root<M: Map, F: Fetch>(
    params: Params,
    root: Hash,
    fetch: &mut F,
) -> Result<Node<M>, FetchError<F::Error>> {
    Ok(load_root_decoded(params, root, fetch).await?.1.node)
}

/// [`load_root`], giving the bytes of the root and all that decoding them showed.
pub(crate) async fn load_root_decoded<M: Map, F: Fetch>(
    params: Params,
    root: Hash,
    fetch: &mut F,
) -> Result<(Vec<u8>, Decoded<M>), FetchError<F::Error>> {
    let bytes = fetch_object(fetch, root, M::ROOT_TYPE).await?;
    let decoded =
        M::decode_root(&bytes, params).map_err(|error| ReadError::Object { hash: root, error })?;
    let wrong = |error| Err(ReadError::Layout { hash: root, error }.into());
    match &decoded.node {
        Node::Entries(_) if !M::FLAT_ROOT => wrong(LayoutError::Flat),
        Node::Pointers(_, pointers) if !M::FLAT_ROOT && pointers.len() < 2 => {
            wrong(LayoutError::TooFewPointers)
        }
        Node::Pointers(..) if !M::FLAT_ROOT && decoded.entries_size <= params.flat as u64 => {
            wrong(LayoutError::Flat)
        }
        Node::Entries(_) | Node::Pointers(..) => Ok((bytes, decoded)),
    }
}

/// Where a node sits, as the walk from the root knows it.
pub(crate) struct Place<'a, K> {
    /// The level of the node holding the pointer.
    pub(crate) parent_level: u8,
    /// Whether the node is the last of its level.
    pub(crate) last: bool,
    /// The first key of the next node of the level, if any.
    pub(crate) upper: Option<&'a K>,
}

/// Reads the node a pointer names, and checks it against the pointer and its place.
pub(crate) async fn descend<M: Map, F: Fetch>(
    params: Params,
    fetch: &mut F,
    pointer: &M::Pointer,
    place: &Place<'_, M::Key>,
) -> Result<Node<M>, FetchError<F::Error>> {
    Ok(descend_decoded(params, fetch, pointer, place).await?.node)
}

/// [`descend`], giving all that decoding the node showed.
pub(crate) async fn descend_decoded<M: Map, F: Fetch>(
    params: Params,
    fetch: &mut F,
    pointer: &M::Pointer,
    place: &Place<'_, M::Key>,
) -> Result<Decoded<M>, FetchError<F::Error>> {
    let hash = M::id(pointer);
    let bytes = fetch_object(fetch, hash, M::SHARD_TYPE).await?;
    let decoded =
        M::decode_shard(&bytes, params).map_err(|error| ReadError::Object { hash, error })?;
    let Decoded {
        node,
        entries_size,
        closed,
        ..
    } = &decoded;
    let (entries_size, closed) = (*entries_size, *closed);
    let wrong = |error| Err(ReadError::Layout { hash, error }.into());

    // A node with pointers has a level of at least 1.
    let expected = place.parent_level.saturating_sub(1);
    if node.level() != expected {
        return wrong(LayoutError::Level {
            expected,
            found: node.level(),
        });
    }
    if node.first_key() != Some(M::first(pointer)) {
        return wrong(LayoutError::FirstKey);
    }
    if node.totals() != M::totals(pointer) || entries_size != M::entries_size(pointer) {
        return wrong(LayoutError::Totals);
    }
    // Decoding found where the cut rule ends the node, if it does: at its last item, since a
    // cut before it is refused.
    if !place.last && !closed {
        return wrong(LayoutError::NotClosed);
    }
    if let Some(upper) = place.upper
        && node.last_key().is_some_and(|last| last >= upper)
    {
        return wrong(LayoutError::OutOfOrder);
    }
    Ok(decoded)
}

/// Finds the entry `key` of the map whose root is `root`, reading one node per level and
/// checking each against the pointer to it.
pub(crate) async fn lookup_async<M, Q, F>(
    params: Params,
    root: Hash,
    key: &Q,
    mut fetch: F,
) -> Result<Option<M::Value>, FetchError<F::Error>>
where
    M: Map,
    M::Key: Borrow<Q>,
    Q: Ord + ?Sized,
    F: Fetch,
{
    let mut node = load_root::<M, F>(params, root, &mut fetch).await?;
    let mut last = true;
    let mut upper: Option<M::Key> = None;
    loop {
        let (level, pointers) = match node {
            Node::Entries(mut entries) => {
                let found = entries.binary_search_by(|(k, _)| k.borrow().cmp(key));
                return Ok(found.ok().map(|i| entries.swap_remove(i).1));
            }
            Node::Pointers(level, pointers) => (level.get(), pointers),
        };
        // The last pointer whose first key is at most `key`.
        let next = pointers.partition_point(|pointer| M::first(pointer).borrow() <= key);
        let Some(pointer) = next.checked_sub(1).and_then(|i| pointers.get(i)) else {
            return Ok(None);
        };
        last = last && next == pointers.len();
        upper = pointers
            .get(next)
            .map(|pointer| M::first(pointer).clone())
            .or(upper);
        let place = Place {
            parent_level: level,
            last,
            upper: upper.as_ref(),
        };
        node = descend::<M, F>(params, &mut fetch, pointer, &place).await?;
    }
}

/// [`lookup_async`] with a function that has the bytes at hand.
pub(crate) fn lookup<M, Q, R>(
    params: Params,
    root: Hash,
    key: &Q,
    read: R,
) -> Result<Option<M::Value>, ReadError>
where
    M: Map,
    M::Key: Borrow<Q>,
    Q: Ord + ?Sized,
    R: FnMut(Hash) -> Option<Vec<u8>>,
{
    now(lookup_async::<M, Q, Ready<R>>(
        params,
        root,
        key,
        Ready(read),
    ))
    .map_err(infallible)
}

/// One node on the path from the root to the entries being read.
pub(crate) enum Frame<M: Map> {
    /// The entries of a node of level 0, still to give.
    Entries(vec::IntoIter<(M::Key, M::Value)>),
    /// The pointers of a node above, and the next one to follow.
    Pointers {
        /// The node's level.
        level: u8,
        pointers: Vec<M::Pointer>,
        /// The next pointer to follow.
        next: usize,
        /// Whether the node is the last of its level.
        last: bool,
        /// The first key of the next node of its level, if any.
        upper: Option<M::Key>,
    },
}

impl<M: Map> Frame<M> {
    /// The frame of a node just read, which is the last of its level or not, and is followed
    /// on its level by a node whose first key is `upper`.
    pub(crate) fn new(node: Node<M>, last: bool, upper: Option<M::Key>) -> Self {
        match node {
            Node::Entries(entries) => Self::Entries(entries.into_iter()),
            Node::Pointers(level, pointers) => Self::Pointers {
                level: level.get(),
                pointers,
                next: 0,
                last,
                upper,
            },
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
        match self {
            Self::Entries(entries) => {
                let before = entries
                    .as_slice()
                    .partition_point(|(key, _)| !start.admits(key));
                if let Some(last_before) = before.checked_sub(1) {
                    entries.nth(last_before);
                }
                true
            }
            Self::Pointers { pointers, next, .. } => {
                let not_after =
                    pointers.partition_point(|pointer| M::first(pointer) <= start.key());
                *next = not_after.saturating_sub(1);
                not_after == 0
            }
        }
    }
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

    /// Whether an entry with key `key` is at or past the start.
    fn admits(&self, key: &K) -> bool {
        match self {
            Self::At(start) => key >= start,
            Self::After(start) => key > start,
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

/// What to do next in a walk.
enum Step<M: Map> {
    Give(M::Key, M::Value),
    Pop,
    Descend(M::Pointer, u8, bool, Option<M::Key>),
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
            let root = load_root::<M, F>(self.params, self.root, &mut self.fetch).await?;
            let mut frame = Frame::new(root, true, None);
            seek(&mut self.start, &mut frame);
            self.stack.insert(vec![frame])
        };
        loop {
            let step: Step<M> = match stack.last_mut() {
                // The flat rule needs no check here. Each pointer read was checked to carry the
                // size of its node, which a node of level 0 measures and a node above sums from
                // its pointers: so the root's pointers carry the size of all the entries, and a
                // sharded root that carries at most the flat limit was refused. And the first
                // node of level 0 was checked to be closed, not being the last: the rule makes
                // two nodes of the entries at least.
                None => return Ok(None),
                Some(Frame::Entries(entries)) => match entries.next() {
                    Some((key, value)) => Step::Give(key, value),
                    None => Step::Pop,
                },
                Some(Frame::Pointers {
                    level,
                    pointers,
                    next,
                    last,
                    upper,
                }) => match pointers.get(*next) {
                    None => Step::Pop,
                    Some(pointer) => {
                        let pointer = pointer.clone();
                        *next += 1;
                        let child_upper = pointers
                            .get(*next)
                            .map(|pointer| M::first(pointer).clone())
                            .or_else(|| upper.clone());
                        Step::Descend(
                            pointer,
                            *level,
                            *last && *next == pointers.len(),
                            child_upper,
                        )
                    }
                },
            };
            match step {
                Step::Give(key, value) => return Ok(Some((key, value))),
                Step::Pop => {
                    stack.pop();
                }
                Step::Descend(pointer, level, last, upper) => {
                    let place = Place {
                        parent_level: level,
                        last,
                        upper: upper.as_ref(),
                    };
                    let node =
                        descend::<M, F>(self.params, &mut self.fetch, &pointer, &place).await?;
                    let mut frame = Frame::new(node, last, upper);
                    seek(&mut self.start, &mut frame);
                    stack.push(frame);
                }
            }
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
