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
//! | [`Scope::Round`] | as asked | as asked, then in each bubble's | set as asked; read as asked, then under each bubble's prefix, or the one expected ([`FindsRecords`]) |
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
use std::sync::atomic::{AtomicUsize, Ordering};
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
    /// A round of lands': reads in the permanent store, then in each of the bubbles of the
    /// workspaces landing; writes in the permanent store.
    Round(Arc<InRound>),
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
            Self::Round(round) => write!(f, "Round({} bubbles)", round.bubbles.len()),
            Self::Named(named) => write!(f, "Named({})", named.name),
            Self::Over(seen) => write!(f, "Over({seen:?})"),
        }
    }
}

/// The bubbles a round of lands reads, and which of them held what it read last. A round
/// reads what its members land one member after the other, and each member's in its
/// workspace's bubble: so a read looks first in the bubble that held the last object
/// found, then in the others, in their order from it. Where an object is found changes
/// nothing of what is read: an object is the same wherever it is.
pub(crate) struct InRound {
    bubbles: Vec<BubbleId>,
    /// The prefix of the records of each of `bubbles`, in their order.
    prefixes: Vec<Vec<u8>>,
    /// The place in `bubbles` of the bubble that last held an object read.
    last: AtomicUsize,
}

impl InRound {
    /// For a round of lands of workspaces whose bubbles are `bubbles`.
    pub(crate) fn new(bubbles: Vec<BubbleId>) -> Self {
        Self {
            prefixes: bubbles.iter().map(bubble_records_prefix).collect(),
            bubbles,
            last: AtomicUsize::new(0),
        }
    }

    /// The prefix of the records of `bubble`, if it is one of its bubbles.
    fn prefix_of(&self, bubble: &BubbleId) -> Option<&[u8]> {
        let at = self.bubbles.iter().position(|one| one == bubble)?;
        self.prefixes.get(at).map(Vec::as_slice)
    }

    /// Its bubbles, the one that held the last object found first, then the others from
    /// there.
    fn in_order(&self) -> impl Iterator<Item = &BubbleId> {
        let at = self.last.load(Ordering::Relaxed).min(self.bubbles.len());
        let (before, from) = self.bubbles.split_at(at);
        from.iter().chain(before)
    }

    /// Notes that an object read was found in `ns`: if it is one of its bubbles', the next
    /// read looks there first.
    fn found_in(&self, ns: &Namespace) {
        let Some(bubble) = ns.bubble() else {
            return;
        };
        if let Some(at) = self.bubbles.iter().position(|one| one == bubble) {
            self.last.store(at, Ordering::Relaxed);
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
            Self::Round(round) => Settled::Round(round.clone()),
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
    Round(Arc<InRound>),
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
            Self::Round(round) => std::iter::once(ns.clone())
                .chain(round.in_order().map(|bubble| ns.in_bubble(*bubble)))
                .collect(),
        }
    }

    /// Notes that what a read looked for was found in `ns`, one of those
    /// [`read_in`](Self::read_in) gave.
    fn found_in(&self, ns: &Namespace) {
        if let Self::Round(round) = self {
            round.found_in(ns);
        }
    }

    /// The key a record `key` is set under.
    fn set_key(&self, key: &[u8]) -> Vec<u8> {
        match self {
            Self::Bubble(bubble) => [&bubble_records_prefix(bubble)[..], key].concat(),
            Self::Permanent | Self::Round(_) => key.to_vec(),
        }
    }

    /// The key a read of the record `key` looks at first.
    fn first_key(&self, key: &[u8]) -> Vec<u8> {
        match self {
            Self::Bubble(bubble) => [&bubble_records_prefix(bubble)[..], key].concat(),
            Self::Permanent | Self::Round(_) => key.to_vec(),
        }
    }

    /// Whether the first look of a read of a record is in the permanent store; the others
    /// are in it if the first is not.
    fn first_is_permanent(&self) -> bool {
        !matches!(self, Self::Bubble(_))
    }

    /// The keys a read of the record `key` looks at after the first, in order, if the first
    /// did not find it. In a round, under the prefix of each of its bubbles; under that of
    /// `expected` alone, if it is one of them: the bubble the caller knows holds the record
    /// if a bubble does ([`FindsRecords`]).
    fn later_keys(&self, key: &[u8], expected: Option<BubbleId>) -> Vec<Vec<u8>> {
        match self {
            Self::Permanent => Vec::new(),
            Self::Bubble(_) => vec![key.to_vec()],
            Self::Round(round) => match expected.and_then(|bubble| round.prefix_of(&bubble)) {
                Some(prefix) => vec![[prefix, key].concat()],
                None => round
                    .prefixes
                    .iter()
                    .map(|prefix| [&prefix[..], key].concat())
                    .collect(),
            },
        }
    }
}

/// A record found, and whether it is the permanent store's, under the key asked, or a
/// bubble's, under its prefix.
pub(crate) struct FoundRecord {
    pub(crate) value: Vec<u8>,
    pub(crate) permanent: bool,
}

/// A store that says where it found each record it reads, and reads, past the permanent
/// store, in the bubble the caller expects: the round's store, which its overlay reads
/// through.
pub(crate) trait FindsRecords: ObjectBackend {
    /// The value of each of `keys`, as [`ObjectBackend::records`] reads it, with where it
    /// was found. In a round of lands, past the permanent store, a key with a bubble in
    /// `expected` (one for each key, or none at all) is looked for under that bubble's
    /// prefix alone: a round reading what a member lands knows the bubble that holds it, and
    /// asks no other for what the permanent store lacks, as a member's stack names only
    /// what its workspace holds.
    fn records_found(
        &self,
        keys: &[Vec<u8>],
        expected: &[Option<BubbleId>],
    ) -> impl Future<Output = Result<Vec<Option<FoundRecord>>, StoreError>> + Send;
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

    /// `inner` in place of its store, through the same scope.
    pub(crate) fn with_inner(&self, inner: O) -> Self {
        Self {
            inner,
            scope: self.scope.clone(),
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
            Settled::Round(round) => round.bubbles.clone(),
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

    /// The object `id` in the first of the namespaces `settled` reads in `ns` that holds it.
    async fn get_first(
        &self,
        settled: &Settled,
        ns: &Namespace,
        id: Hash,
    ) -> Result<Option<Stored>, StoreError> {
        for ns in settled.read_in(ns) {
            if let Some(found) = missing_in_trash(self.inner.get_in(&ns, id).await, None)? {
                settled.found_in(&ns);
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// The frame of the object `id` in the first of the namespaces `settled` reads in `ns`
    /// that holds it.
    async fn frame_first(
        &self,
        settled: &Settled,
        ns: &Namespace,
        id: Hash,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        for ns in settled.read_in(ns) {
            if let Some(found) = missing_in_trash(self.inner.frame_in(&ns, id).await, None)? {
                settled.found_in(&ns);
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// Whether any of the namespaces `settled` reads in `ns` holds `id`.
    async fn has_any(
        &self,
        settled: &Settled,
        ns: &Namespace,
        id: Hash,
    ) -> Result<bool, StoreError> {
        for ns in settled.read_in(ns) {
            if missing_in_trash(self.inner.has_in(&ns, id).await, false)? {
                settled.found_in(&ns);
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether any of the namespaces `settled` reads in `ns` holds each of `ids`: each
    /// namespace asked only for those the ones before it lack.
    async fn has_many_any(
        &self,
        settled: &Settled,
        ns: &Namespace,
        ids: &[Hash],
    ) -> Result<Vec<bool>, StoreError> {
        let mut held = vec![false; ids.len()];
        for ns in settled.read_in(ns) {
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
            let found = missing_in_trash(self.inner.has_many_in(&ns, &missing).await, nothing)?;
            if found.contains(&true) {
                settled.found_in(&ns);
            }
            let mut found = found.into_iter();
            for one in held.iter_mut().filter(|held| !**held) {
                *one = found.next().unwrap_or(false);
            }
        }
        Ok(held)
    }

    /// The value of each of `keys`, read where `settled` says, in order, with where it was
    /// found: the first look of every key in one read of several records, then all the
    /// other looks of those not found in another, each key taking the value of its first
    /// look that holds one. So a round of lands that misses a record asks its bubbles in
    /// one call, not one each; only the bubble `expected` gives a key, if any
    /// ([`FindsRecords`]).
    async fn records_first(
        &self,
        settled: &Settled,
        keys: &[Vec<u8>],
        expected: &[Option<BubbleId>],
    ) -> Result<Vec<Option<FoundRecord>>, StoreError> {
        let first: Vec<Vec<u8>> = keys.iter().map(|key| settled.first_key(key)).collect();
        let permanent = settled.first_is_permanent();
        let found =
            |value: Option<Vec<u8>>, permanent| value.map(|value| FoundRecord { value, permanent });
        let mut values: Vec<Option<FoundRecord>> = self
            .read_records(&first)
            .await?
            .into_iter()
            .map(|value| found(value, permanent))
            .collect();
        let (places, asked): (Vec<usize>, Vec<Vec<u8>>) = keys
            .iter()
            .enumerate()
            .filter(|(place, _)| values[*place].is_none())
            .flat_map(|(place, key)| {
                let expected = expected.get(place).copied().flatten();
                let later = settled.later_keys(key, expected);
                later.into_iter().map(move |key| (place, key))
            })
            .unzip();
        if asked.is_empty() {
            return Ok(values);
        }
        let later = self.read_records(&asked).await?;
        for (place, value) in places.into_iter().zip(later) {
            if values[place].is_none() {
                values[place] = found(value, !permanent);
            }
        }
        Ok(values)
    }

    /// The value of each of `keys` in the store itself, in reads of at most
    /// [`urd_store::MAX_RECORDS_READ`] records; one alone in a read of one record.
    async fn read_records(&self, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        if let [only] = keys {
            return Ok(vec![self.inner.record(only).await?]);
        }
        let mut values = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(urd_store::MAX_RECORDS_READ) {
            values.extend(self.inner.records(chunk).await?);
        }
        Ok(values)
    }
}

impl<O: ObjectBackend> FindsRecords for Scoped<O> {
    async fn records_found(
        &self,
        keys: &[Vec<u8>],
        expected: &[Option<BubbleId>],
    ) -> Result<Vec<Option<FoundRecord>>, StoreError> {
        let settled = self.scope.settled().await?;
        urd_store::check_keys(keys)?;
        self.records_first(&settled, keys, expected).await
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
            settled => self.get_first(&settled, Namespace::PUBLIC, id).await,
        }
    }

    async fn frame(&self, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        match self.scope.settled().await? {
            Settled::Permanent => self.inner.frame(id).await,
            settled => self.frame_first(&settled, Namespace::PUBLIC, id).await,
        }
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        match self.scope.settled().await? {
            Settled::Permanent => self.inner.has(id).await,
            settled => self.has_any(&settled, Namespace::PUBLIC, id).await,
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
        if let Some(value) = self.inner.record(&settled.first_key(key)).await? {
            return Ok(Some(value));
        }
        let rest = settled.later_keys(key, None);
        let values = match (&settled, &rest[..]) {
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
                let found = self.records_first(&settled, keys, &[]).await?;
                Ok(found
                    .into_iter()
                    .map(|found| found.map(|found| found.value))
                    .collect())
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
        let settled = self.scope.settled().await?;
        self.get_first(&settled, ns, id).await
    }

    async fn frame_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let settled = self.scope.settled().await?;
        self.frame_first(&settled, ns, id).await
    }

    async fn has_in(&self, ns: &Namespace, id: Hash) -> Result<bool, StoreError> {
        let settled = self.scope.settled().await?;
        self.has_any(&settled, ns, id).await
    }

    async fn has_many_in(&self, ns: &Namespace, ids: &[Hash]) -> Result<Vec<bool>, StoreError> {
        let settled = self.scope.settled().await?;
        self.has_many_any(&settled, ns, ids).await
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

    fn open_bubbles(
        &self,
        bubbles: &[BubbleId],
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        self.inner.open_bubbles(bubbles)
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
    use std::sync::Arc;

    use proptest::prelude::*;
    use urd_store::{BubbleId, MemObjects, Namespace, ObjectBackend, RegionId, StoreError};
    use urd_types::object::ObjectType;

    use super::{InRound, Scope, Scoped};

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
            _ => Scope::Round(Arc::new(InRound::new(BUBBLES.to_vec()))),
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
