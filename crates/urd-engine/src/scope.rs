//! The store of objects as an engine sees it: through the bubble of the workspace it acts
//! in, if any.
//!
//! A workspace made with a bubble keeps its unlanded objects there (see
//! [Bubbles](crate#bubbles)). An engine acting in such a workspace reads and writes through
//! [`Scoped`], which turns the namespaces of its calls into the bubble's:
//!
//! | Scope | A put in the public namespace, or a region's | A read there | A record |
//! |---|---|---|---|
//! | [`Scope::Permanent`] | as asked | as asked | as asked |
//! | [`Scope::Bubble`] | in the bubble's namespace of it | in the bubble's, then as asked | set under the bubble's prefix; read there, then as asked |
//! | [`Scope::Round`] | as asked | as asked, then in each bubble's | set as asked; read as asked, then under each bubble's prefix |
//!
//! A call that names a bubble's namespace itself is handed on as it is, and so is every
//! call on regions and bubbles whole: only what a workspace writes moves. A read in a
//! bubble in the trash finds nothing there, and goes on to the permanent store; a put there
//! is refused by the store ([`StoreError::InTrash`]).
//!
//! [`Scope::Named`] is the scope of a workspace named before its record is read: the first
//! call that needs the bubble reads the record, once for the engine and its clones.
//!
//! A scope also says which bubbles' changesets an engine knows (see
//! `Engine::sees_bubble`). A store over another that reads through a scope already, as the
//! overlay of a round of lands is, hands its calls on as they are and knows the changesets
//! of the bubbles that one reads ([`Scoped::over`]).

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use urd_store::{
    BubbleId, Namespace, ObjectBackend, Put, RegionId, SetOnce, StoreError, Stored,
    bubble_records_prefix,
};
use urd_types::Hash;
use urd_types::object::ObjectType;

use crate::WorkspaceName;

/// How the bubble of a workspace named is found: its record's, `None` if it has none.
pub(crate) type Resolve = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Option<BubbleId>, StoreError>> + Send>>
        + Send
        + Sync,
>;

/// Whose objects an engine reads and writes.
#[derive(Clone)]
pub(crate) enum Scope {
    /// Nobody's in particular: the permanent store alone.
    Permanent,
    /// A workspace's, whose bubble is this.
    Bubble(BubbleId),
    /// A round of lands': reads in the permanent store, then in each of these bubbles,
    /// those of the workspaces landing; writes in the permanent store.
    Round(Arc<[BubbleId]>),
    /// A workspace's, by its name: its bubble is read from its record when first needed.
    Named(Arc<Named>),
    /// A store over another that reads through this scope already, as the overlay of a
    /// round of lands: its calls go as asked, as in the permanent store's, and it sees the
    /// bubbles this scope reads (see [`Scoped::over`]).
    Over(Arc<Scope>),
}

impl fmt::Debug for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Permanent => f.write_str("Permanent"),
            Self::Bubble(bubble) => write!(f, "Bubble({bubble})"),
            Self::Round(bubbles) => write!(f, "Round({} bubbles)", bubbles.len()),
            Self::Named(named) => write!(f, "Named({})", named.name),
            Self::Over(seen) => write!(f, "Over({seen:?})"),
        }
    }
}

/// A workspace named, and its bubble once found.
pub(crate) struct Named {
    name: WorkspaceName,
    resolve: Resolve,
    found: OnceLock<Option<BubbleId>>,
}

impl Scope {
    /// The scope of the workspace `name`, whose bubble `resolve` finds.
    pub(crate) fn named(name: WorkspaceName, resolve: Resolve) -> Self {
        Self::Named(Arc::new(Named {
            name,
            resolve,
            found: OnceLock::new(),
        }))
    }

    /// The scope of a workspace whose bubble is `bubble`: the permanent store for one made
    /// without a bubble.
    pub(crate) fn of(bubble: Option<BubbleId>) -> Self {
        bubble.map_or(Self::Permanent, Self::Bubble)
    }

    /// Whether it is the permanent store's alone.
    pub(crate) fn is_permanent(&self) -> bool {
        matches!(self, Self::Permanent)
    }

    /// Whether it is the scope of the workspace `name`, by its name.
    pub(crate) fn names(&self, name: &WorkspaceName) -> bool {
        matches!(self, Self::Named(named) if named.name == *name)
    }

    /// What it reads and writes through, the bubble of a workspace named found.
    async fn settled(&self) -> Result<Settled, StoreError> {
        Ok(match self {
            Self::Permanent | Self::Over(_) => Settled::Permanent,
            Self::Bubble(bubble) => Settled::Bubble(*bubble),
            Self::Round(bubbles) => Settled::Round(bubbles.clone()),
            Self::Named(named) => {
                let found = if let Some(found) = named.found.get() {
                    *found
                } else {
                    let found = (named.resolve)().await?;
                    // Two calls at once may both read it: the record says the same.
                    *named.found.get_or_init(|| found)
                };
                found.map_or(Settled::Permanent, Settled::Bubble)
            }
        })
    }
}

/// A scope whose bubble is known.
enum Settled {
    Permanent,
    Bubble(BubbleId),
    Round(Arc<[BubbleId]>),
}

impl Settled {
    /// Where a put in `ns` goes.
    fn put_in(&self, ns: &Namespace) -> Namespace {
        match self {
            Self::Bubble(bubble) if ns.bubble().is_none() => ns.in_bubble(*bubble),
            _ => ns.clone(),
        }
    }

    /// Where a read in `ns` looks, in order.
    fn read_in(&self, ns: &Namespace) -> Vec<Namespace> {
        if ns.bubble().is_some() {
            return vec![ns.clone()];
        }
        match self {
            Self::Permanent => vec![ns.clone()],
            Self::Bubble(bubble) => vec![ns.in_bubble(*bubble), ns.clone()],
            Self::Round(bubbles) => std::iter::once(ns.clone())
                .chain(bubbles.iter().map(|bubble| ns.in_bubble(*bubble)))
                .collect(),
        }
    }

    /// The key a record `key` is set under.
    fn set_key(&self, key: &[u8]) -> Vec<u8> {
        match self {
            Self::Bubble(bubble) => [&bubble_records_prefix(bubble)[..], key].concat(),
            Self::Permanent | Self::Round(_) => key.to_vec(),
        }
    }

    /// The keys a read of the record `key` looks at, in order.
    fn read_keys(&self, key: &[u8]) -> Vec<Vec<u8>> {
        let under = |bubble: &BubbleId| [&bubble_records_prefix(bubble)[..], key].concat();
        match self {
            Self::Permanent => vec![key.to_vec()],
            Self::Bubble(bubble) => vec![under(bubble), key.to_vec()],
            Self::Round(bubbles) => std::iter::once(key.to_vec())
                .chain(bubbles.iter().map(under))
                .collect(),
        }
    }
}

/// A read that finds nothing in a bubble in the trash: the permanent store may still hold
/// the object.
fn missing_in_trash<T>(answer: Result<T, StoreError>, nothing: T) -> Result<T, StoreError> {
    match answer {
        Err(StoreError::InTrash { .. }) => Ok(nothing),
        answer => answer,
    }
}

/// The store `O` through a [`Scope`]: see the [module documentation](self).
#[derive(Clone)]
pub(crate) struct Scoped<O> {
    inner: O,
    scope: Scope,
}

impl<O: ObjectBackend> Scoped<O> {
    /// `inner`, seen by nobody in particular.
    pub(crate) fn permanent(inner: O) -> Self {
        Self {
            inner,
            scope: Scope::Permanent,
        }
    }

    /// `inner`, a store that reads through `seen` already, as the overlay of a round of
    /// lands reads through the round's scope: its calls go to `inner` as they are, and it
    /// sees the bubbles `seen` reads ([`Scope::Over`]). So the round's checks know the
    /// changesets of the stacks they read in those bubbles, and what the round writes goes
    /// where `inner` puts it.
    pub(crate) fn over(inner: O, seen: Scope) -> Self {
        Self {
            inner,
            scope: Scope::Over(Arc::new(seen)),
        }
    }

    /// The same store, through `scope`.
    pub(crate) fn with_scope(&self, scope: Scope) -> Self {
        Self {
            inner: self.inner.clone(),
            scope,
        }
    }

    /// Its scope.
    pub(crate) fn scope(&self) -> &Scope {
        &self.scope
    }

    /// The store itself, with no scope: the permanent store, and every bubble by its
    /// namespaces.
    pub(crate) fn inner(&self) -> &O {
        &self.inner
    }

    /// The bubbles it sees: that of the workspace it acts in, or those of the workspaces of
    /// the round of lands; none for the permanent store.
    pub(crate) async fn sees(&self) -> Result<Vec<BubbleId>, StoreError> {
        let seen = match &self.scope {
            Scope::Over(seen) => seen,
            scope => scope,
        };
        Ok(match seen.settled().await? {
            Settled::Permanent => Vec::new(),
            Settled::Bubble(own) => vec![own],
            Settled::Round(bubbles) => bubbles.to_vec(),
        })
    }

    /// The bubble it writes in: that of the workspace it acts in, found; `None` for the
    /// permanent store, a round of lands, or a workspace without a bubble.
    pub(crate) async fn bubble(&self) -> Result<Option<BubbleId>, StoreError> {
        Ok(match self.scope.settled().await? {
            Settled::Bubble(bubble) => Some(bubble),
            Settled::Permanent | Settled::Round(_) => None,
        })
    }

    /// The object `id` in the first of `spaces` that holds it.
    async fn get_first(
        &self,
        spaces: &[Namespace],
        id: Hash,
    ) -> Result<Option<Stored>, StoreError> {
        for ns in spaces {
            if let Some(found) = missing_in_trash(self.inner.get_in(ns, id).await, None)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// The frame of the object `id` in the first of `spaces` that holds it.
    async fn frame_first(
        &self,
        spaces: &[Namespace],
        id: Hash,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        for ns in spaces {
            if let Some(found) = missing_in_trash(self.inner.frame_in(ns, id).await, None)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// Whether any of `spaces` holds `id`.
    async fn has_any(&self, spaces: &[Namespace], id: Hash) -> Result<bool, StoreError> {
        for ns in spaces {
            if missing_in_trash(self.inner.has_in(ns, id).await, false)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether any of `spaces` holds each of `ids`: each namespace asked only for those the
    /// ones before it lack.
    async fn has_many_any(
        &self,
        spaces: &[Namespace],
        ids: &[Hash],
    ) -> Result<Vec<bool>, StoreError> {
        let mut held = vec![false; ids.len()];
        for ns in spaces {
            let missing: Vec<Hash> = ids
                .iter()
                .zip(&held)
                .filter(|(_, held)| !**held)
                .map(|(id, _)| *id)
                .collect();
            if missing.is_empty() {
                break;
            }
            let nothing = vec![false; missing.len()];
            let found = missing_in_trash(self.inner.has_many_in(ns, &missing).await, nothing)?;
            let mut found = found.into_iter();
            for one in held.iter_mut().filter(|held| !**held) {
                *one = found.next().unwrap_or(false);
            }
        }
        Ok(held)
    }

    /// The value of each of `keys`, read where `settled` says, in order: the first look
    /// of every key in one read of several records, then all the other looks of those not
    /// found in another, each key taking the value of its first look that holds one. So a
    /// round of lands that misses a record asks its bubbles in one call, not one each.
    async fn records_first(
        &self,
        settled: &Settled,
        keys: &[Vec<u8>],
    ) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let looks: Vec<Vec<Vec<u8>>> = keys.iter().map(|key| settled.read_keys(key)).collect();
        let first: Vec<Vec<u8>> = looks
            .iter()
            .map(|look| look.first().cloned().unwrap_or_default())
            .collect();
        let mut found = self.read_records(&first).await?;
        let (places, asked): (Vec<usize>, Vec<Vec<u8>>) = looks
            .iter()
            .enumerate()
            .filter(|(place, _)| found[*place].is_none())
            .flat_map(|(place, look)| look.iter().skip(1).map(move |key| (place, key.clone())))
            .unzip();
        let values = self.read_records(&asked).await?;
        for (place, value) in places.into_iter().zip(values) {
            if found[place].is_none() {
                found[place] = value;
            }
        }
        Ok(found)
    }

    /// The value of each of `keys` in the store itself, in reads of at most
    /// [`urd_store::MAX_RECORDS_READ`] records.
    async fn read_records(&self, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let mut values = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(urd_store::MAX_RECORDS_READ) {
            values.extend(self.inner.records(chunk).await?);
        }
        Ok(values)
    }
}

impl<O: ObjectBackend> ObjectBackend for Scoped<O> {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        match self.scope.settled().await?.put_in(Namespace::PUBLIC) {
            Namespace::Public => self.inner.put(ty, id, bytes).await,
            ns => self.inner.put_in(&ns, ty, id, bytes).await,
        }
    }

    async fn put_frame(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) -> Result<Put, StoreError> {
        match self.scope.settled().await?.put_in(Namespace::PUBLIC) {
            Namespace::Public => self.inner.put_frame(ty, id, bytes, frame).await,
            ns => self.inner.put_frame_in(&ns, ty, id, bytes, frame).await,
        }
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        match self.scope.settled().await? {
            Settled::Permanent => self.inner.get(id).await,
            settled => {
                self.get_first(&settled.read_in(Namespace::PUBLIC), id)
                    .await
            }
        }
    }

    async fn frame(&self, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        match self.scope.settled().await? {
            Settled::Permanent => self.inner.frame(id).await,
            settled => {
                self.frame_first(&settled.read_in(Namespace::PUBLIC), id)
                    .await
            }
        }
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        match self.scope.settled().await? {
            Settled::Permanent => self.inner.has(id).await,
            settled => self.has_any(&settled.read_in(Namespace::PUBLIC), id).await,
        }
    }

    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        let key = self.scope.settled().await?.set_key(&key);
        self.inner.set_record(key, value).await
    }

    async fn set_records(
        &self,
        records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<SetOnce>, StoreError> {
        let settled = self.scope.settled().await?;
        let records = records
            .into_iter()
            .map(|(key, value)| (settled.set_key(&key), value))
            .collect();
        self.inner.set_records(records).await
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let settled = self.scope.settled().await?;
        let looks = settled.read_keys(key);
        let Some((first, rest)) = looks.split_first() else {
            return Ok(None);
        };
        if let Some(value) = self.inner.record(first).await? {
            return Ok(Some(value));
        }
        let values = match (&settled, rest) {
            (_, []) => return Ok(None),
            // A round of lands looks in all its bubbles in one read.
            (Settled::Round(_), rest) => self.read_records(rest).await?,
            // A workspace's, in the permanent store.
            (_, [only]) => vec![self.inner.record(only).await?],
            (_, rest) => self.read_records(rest).await?,
        };
        Ok(values.into_iter().flatten().next())
    }

    async fn records(&self, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        match self.scope.settled().await? {
            Settled::Permanent => self.inner.records(keys).await,
            settled => {
                urd_store::check_keys(keys)?;
                self.records_first(&settled, keys).await
            }
        }
    }

    async fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> Result<Put, StoreError> {
        let ns = self.scope.settled().await?.put_in(ns);
        self.inner.put_in(&ns, ty, id, bytes).await
    }

    async fn put_frame_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) -> Result<Put, StoreError> {
        let ns = self.scope.settled().await?.put_in(ns);
        self.inner.put_frame_in(&ns, ty, id, bytes, frame).await
    }

    async fn get_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Stored>, StoreError> {
        let spaces = self.scope.settled().await?.read_in(ns);
        self.get_first(&spaces, id).await
    }

    async fn frame_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let spaces = self.scope.settled().await?.read_in(ns);
        self.frame_first(&spaces, id).await
    }

    async fn has_in(&self, ns: &Namespace, id: Hash) -> Result<bool, StoreError> {
        let spaces = self.scope.settled().await?.read_in(ns);
        self.has_any(&spaces, id).await
    }

    async fn has_many_in(&self, ns: &Namespace, ids: &[Hash]) -> Result<Vec<bool>, StoreError> {
        let spaces = self.scope.settled().await?.read_in(ns);
        self.has_many_any(&spaces, ids).await
    }

    fn regions_held(&self) -> impl Future<Output = Result<Vec<RegionId>, StoreError>> + Send {
        self.inner.regions_held()
    }

    fn drop_region(
        &self,
        region: &RegionId,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        self.inner.drop_region(region)
    }

    fn make_bubble(
        &self,
        bubble: &BubbleId,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        self.inner.make_bubble(bubble)
    }

    fn drop_bubbles(
        &self,
        bubbles: &[BubbleId],
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        self.inner.drop_bubbles(bubbles)
    }

    fn restore_bubble(
        &self,
        bubble: &BubbleId,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.restore_bubble(bubble)
    }

    fn remove_bubbles(
        &self,
        bubbles: &[BubbleId],
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        self.inner.remove_bubbles(bubbles)
    }

    fn bubbles_in_trash(&self) -> impl Future<Output = Result<Vec<BubbleId>, StoreError>> + Send {
        self.inner.bubbles_in_trash()
    }

    fn bubble_bytes(
        &self,
        bubble: &BubbleId,
    ) -> impl Future<Output = Result<u64, StoreError>> + Send {
        self.inner.bubble_bytes(bubble)
    }
}

#[cfg(test)]
mod tests {
    //! The model of namespaces: random puts, reads and records through each scope, with
    //! bubbles dropped and restored between them, against sets that say what each scope
    //! must see.

    #![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

    use std::collections::{BTreeMap, BTreeSet};

    use proptest::prelude::*;
    use urd_store::{BubbleId, MemObjects, Namespace, ObjectBackend, RegionId, StoreError};
    use urd_types::object::ObjectType;

    use super::{Scope, Scoped};

    /// The bubbles of the model.
    const BUBBLES: [BubbleId; 2] = [BubbleId::from_bytes([1; 16]), BubbleId::from_bytes([2; 16])];

    /// What a step does.
    #[derive(Clone, Debug)]
    enum Step {
        /// Puts the object `n` in the region if `region`, else the public namespace.
        Put { scope: usize, region: bool, n: u8 },
        /// Reads the object `n` there.
        Get { scope: usize, region: bool, n: u8 },
        /// Sets the record `n`.
        Set { scope: usize, n: u8 },
        /// Reads the record `n`.
        Record { scope: usize, n: u8 },
        /// Drops the bubble `b`.
        Drop { b: usize },
        /// Restores the bubble `b`.
        Restore { b: usize },
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            (0..4usize, any::<bool>(), 0..6u8).prop_map(|(scope, region, n)| Step::Put {
                scope,
                region,
                n
            }),
            (0..4usize, any::<bool>(), 0..6u8).prop_map(|(scope, region, n)| Step::Get {
                scope,
                region,
                n
            }),
            (0..4usize, 0..4u8).prop_map(|(scope, n)| Step::Set { scope, n }),
            (0..4usize, 0..4u8).prop_map(|(scope, n)| Step::Record { scope, n }),
            (0..2usize).prop_map(|b| Step::Drop { b }),
            (0..2usize).prop_map(|b| Step::Restore { b }),
        ]
    }

    /// The scopes of the model: the permanent store's, each bubble's, and a round's of both.
    fn scope(n: usize) -> Scope {
        match n {
            0 => Scope::Permanent,
            1 | 2 => Scope::Bubble(BUBBLES[n - 1]),
            _ => Scope::Round(BUBBLES.to_vec().into()),
        }
    }

    /// The bubbles a scope reads, permanent store aside, and the one it writes to.
    fn bubbles_of(n: usize) -> (Vec<usize>, Option<usize>) {
        match n {
            0 => (vec![], None),
            1 | 2 => (vec![n - 1], Some(n - 1)),
            _ => (vec![0, 1], None),
        }
    }

    /// What the model holds: the objects and records of the permanent store, and of each
    /// bubble, by where they are (`None` for the permanent store); the bubbles in the trash.
    #[derive(Default)]
    struct Model {
        objects: BTreeSet<(Option<usize>, bool, u8)>,
        records: BTreeMap<(Option<usize>, u8), Vec<u8>>,
        trash: BTreeSet<usize>,
    }

    fn object(n: u8) -> (urd_types::Hash, Vec<u8>) {
        let bytes = vec![n; 3];
        (ObjectType::Content.hash(&bytes), bytes)
    }

    fn ns(region: bool) -> Namespace {
        if region {
            Namespace::Region(RegionId::new("r").unwrap())
        } else {
            Namespace::Public
        }
    }

    async fn run(steps: Vec<Step>) {
        let store = MemObjects::new();
        let mut model = Model::default();
        for step in steps {
            match step {
                Step::Put {
                    scope: s,
                    region,
                    n,
                } => {
                    let scoped = Scoped::permanent(store.clone()).with_scope(scope(s));
                    let (id, bytes) = object(n);
                    let put = scoped
                        .put_in(&ns(region), ObjectType::Content, id, bytes)
                        .await;
                    match bubbles_of(s).1 {
                        Some(b) if model.trash.contains(&b) => {
                            assert!(matches!(put, Err(StoreError::InTrash { .. })), "{put:?}");
                        }
                        into => {
                            put.unwrap();
                            model.objects.insert((into, region, n));
                        }
                    }
                }
                Step::Get {
                    scope: s,
                    region,
                    n,
                } => {
                    let scoped = Scoped::permanent(store.clone()).with_scope(scope(s));
                    let (id, _) = object(n);
                    let found = scoped.get_in(&ns(region), id).await.unwrap().is_some();
                    let held = scoped.has_in(&ns(region), id).await.unwrap();
                    let many = scoped.has_many_in(&ns(region), &[id]).await.unwrap();
                    let expected = model.objects.contains(&(None, region, n))
                        || bubbles_of(s).0.iter().any(|b| {
                            !model.trash.contains(b)
                                && model.objects.contains(&(Some(*b), region, n))
                        });
                    assert_eq!((found, held, many), (expected, expected, vec![expected]));
                }
                Step::Set { scope: s, n } => {
                    let scoped = Scoped::permanent(store.clone()).with_scope(scope(s));
                    let key = format!("model/{n}").into_bytes();
                    let at = bubbles_of(s).1;
                    let value = vec![n, u8::from(at.is_some())];
                    scoped.set_record(key, value.clone()).await.unwrap();
                    model.records.entry((at, n)).or_insert(value);
                }
                Step::Record { scope: s, n } => {
                    let scoped = Scoped::permanent(store.clone()).with_scope(scope(s));
                    let key = format!("model/{n}").into_bytes();
                    let found = scoped.record(&key).await.unwrap();
                    let (reads, writes) = bubbles_of(s);
                    // A bubble's own first, then the permanent store, then a round's
                    // bubbles in order.
                    let expected = match writes {
                        Some(b) => model
                            .records
                            .get(&(Some(b), n))
                            .or(model.records.get(&(None, n))),
                        None => model.records.get(&(None, n)).or_else(|| {
                            reads.iter().find_map(|b| model.records.get(&(Some(*b), n)))
                        }),
                    };
                    assert_eq!(found.as_ref(), expected);
                }
                Step::Drop { b } => {
                    store.drop_bubbles(&[BUBBLES[b]]).await.unwrap();
                    model.trash.insert(b);
                }
                Step::Restore { b } => {
                    let back = store.restore_bubble(&BUBBLES[b]).await.unwrap();
                    assert_eq!(back, model.trash.remove(&b));
                }
            }
        }
        // Without a scope, never a bubble's object.
        for (at, region, n) in &model.objects {
            let (id, _) = object(*n);
            let public = store.has_in(&ns(*region), id).await.unwrap();
            assert_eq!(
                public,
                at.is_none() || model.objects.contains(&(None, *region, *n))
            );
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

        #[test]
        fn each_scope_sees_what_the_model_says(steps in proptest::collection::vec(step(), 1..60)) {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(run(steps));
        }
    }
}
