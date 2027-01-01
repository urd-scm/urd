//! Stores around the stores in memory: they count, wait, fail or hide on purpose.

use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use tokio::sync::{Barrier, oneshot};
use urd_meta::{Entry, Key, KeyRange, MemMeta, MetaBackend, MetaError, Outcome, Read, Txn, Write};
use urd_store::{Namespace, ObjectBackend, Put, SetOnce, StoreError, Stored};
use urd_types::Hash;
use urd_types::object::ObjectType;

/// What a [`Counting`] store saw.
#[derive(Clone, Debug, Default)]
pub struct Log {
    /// The objects read, in order, with the type of what was found.
    pub gets: Vec<(Hash, Option<ObjectType>)>,
    /// Of them, those read in a region's namespace, with the region.
    pub region_gets: Vec<(Namespace, Hash)>,
    /// Of them, those read in a namespace of a bubble, found or not.
    pub bubble_gets: usize,
    /// The objects written, in order.
    pub puts: Vec<(ObjectType, Hash)>,
    /// The calls to `has`.
    pub has: usize,
    /// The keys of the records read, in order, one at a time or several together.
    pub records: Vec<Vec<u8>>,
    /// The calls that read one record.
    pub record_calls: usize,
    /// The keys they read, in order.
    pub single_records: Vec<Vec<u8>>,
    /// The calls that read several records together.
    pub records_calls: usize,
    /// The keys of the records written, in order, one at a time or several together.
    pub set_records: Vec<Vec<u8>>,
    /// The calls that wrote one record.
    pub set_record_calls: usize,
    /// The calls that wrote several records together.
    pub set_records_calls: usize,
}

impl Log {
    /// The objects of type `ty` read.
    pub fn gets_of(&self, ty: ObjectType) -> usize {
        self.gets.iter().filter(|(_, t)| *t == Some(ty)).count()
    }

    /// The records read whose keys start with `prefix`.
    pub fn records_of(&self, prefix: &[u8]) -> usize {
        self.records
            .iter()
            .filter(|k| k.starts_with(prefix))
            .count()
    }
}

/// A store that keeps a log of the calls made to it.
#[derive(Clone)]
pub struct Counting<B> {
    pub inner: B,
    log: Arc<Mutex<Log>>,
}

impl<B> Counting<B> {
    pub fn new(inner: B) -> Self {
        Self {
            inner,
            log: Arc::default(),
        }
    }

    /// What it saw since the last call.
    pub fn take(&self) -> Log {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

impl<B: ObjectBackend> ObjectBackend for Counting<B> {
    fn put(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        self.log.lock().unwrap().puts.push((ty, id));
        self.inner.put(ty, id, bytes)
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        let got = self.inner.get(id).await;
        let ty = got.as_ref().ok().and_then(|got| got.as_ref().map(|s| s.ty));
        self.log.lock().unwrap().gets.push((id, ty));
        got
    }

    fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.log.lock().unwrap().has += 1;
        self.inner.has(id)
    }

    fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        self.log.lock().unwrap().puts.push((ty, id));
        self.inner.put_in(ns, ty, id, bytes)
    }

    async fn get_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Stored>, StoreError> {
        let got = self.inner.get_in(ns, id).await;
        let ty = got.as_ref().ok().and_then(|got| got.as_ref().map(|s| s.ty));
        let mut log = self.log.lock().unwrap();
        log.gets.push((id, ty));
        if !ns.is_public() {
            log.region_gets.push((ns.clone(), id));
        }
        if ns.bubble().is_some() {
            log.bubble_gets += 1;
        }
        got
    }

    fn has_in(
        &self,
        ns: &Namespace,
        id: Hash,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.log.lock().unwrap().has += 1;
        self.inner.has_in(ns, id)
    }

    fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<SetOnce, StoreError>> + Send {
        let mut log = self.log.lock().unwrap();
        log.set_records.push(key.clone());
        log.set_record_calls += 1;
        self.inner.set_record(key, value)
    }

    fn set_records(
        &self,
        records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> impl Future<Output = Result<Vec<SetOnce>, StoreError>> + Send {
        let mut log = self.log.lock().unwrap();
        log.set_records
            .extend(records.iter().map(|(key, _)| key.clone()));
        log.set_records_calls += 1;
        self.inner.set_records(records)
    }

    fn record(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        let mut log = self.log.lock().unwrap();
        log.records.push(key.to_vec());
        log.single_records.push(key.to_vec());
        log.record_calls += 1;
        self.inner.record(key)
    }

    fn records(
        &self,
        keys: &[Vec<u8>],
    ) -> impl Future<Output = Result<Vec<Option<Vec<u8>>>, StoreError>> + Send {
        let mut log = self.log.lock().unwrap();
        log.records.extend(keys.iter().cloned());
        log.records_calls += 1;
        self.inner.records(keys)
    }
}

/// A future that is not ready at its first poll, and is at its second.
struct Once(bool);

impl Future for Once {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            Poll::Ready(())
        } else {
            self.0 = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

/// A store whose puts and writes of records wait once before they reach the store below,
/// and that counts those in flight at once: writes made at the same time all wait together.
#[derive(Clone)]
pub struct InFlight<B> {
    pub inner: B,
    /// The puts in flight, and the most so far.
    counts: Arc<Mutex<(usize, usize)>>,
    /// The writes of records in flight, and the most so far.
    records: Arc<Mutex<(usize, usize)>>,
}

impl<B> InFlight<B> {
    pub fn new(inner: B) -> Self {
        Self {
            inner,
            counts: Arc::default(),
            records: Arc::default(),
        }
    }

    /// The most puts in flight at once so far; and starts counting again.
    pub fn take_most(&self) -> usize {
        std::mem::take(&mut self.counts.lock().unwrap().1)
    }

    /// The most writes of records in flight at once so far; and starts counting again.
    pub fn take_most_records(&self) -> usize {
        std::mem::take(&mut self.records.lock().unwrap().1)
    }
}

/// Waits once, counted in flight in `counts` meanwhile, then gives what `call` gives.
async fn in_flight<T>(counts: &Mutex<(usize, usize)>, call: impl Future<Output = T>) -> T {
    {
        let mut counts = counts.lock().unwrap();
        counts.0 += 1;
        counts.1 = counts.1.max(counts.0);
    }
    Once(false).await;
    let answer = call.await;
    counts.lock().unwrap().0 -= 1;
    answer
}

impl<B: ObjectBackend> ObjectBackend for InFlight<B> {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        in_flight(&self.counts, async { self.inner.put(ty, id, bytes).await }).await
    }

    fn get(&self, id: Hash) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send {
        self.inner.get(id)
    }

    fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.has(id)
    }

    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        in_flight(&self.records, async {
            self.inner.set_record(key, value).await
        })
        .await
    }

    fn record(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        self.inner.record(key)
    }

    async fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> Result<Put, StoreError> {
        in_flight(&self.counts, async {
            self.inner.put_in(ns, ty, id, bytes).await
        })
        .await
    }

    fn get_in(
        &self,
        ns: &Namespace,
        id: Hash,
    ) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send {
        self.inner.get_in(ns, id)
    }

    fn has_in(
        &self,
        ns: &Namespace,
        id: Hash,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.has_in(ns, id)
    }

    fn regions_held(
        &self,
    ) -> impl Future<Output = Result<Vec<urd_store::RegionId>, StoreError>> + Send {
        self.inner.regions_held()
    }

    fn drop_region(
        &self,
        region: &urd_store::RegionId,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        self.inner.drop_region(region)
    }
}

/// How a call of a [`FaultyMeta`] fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetaFault {
    /// The call fails before it reaches the store: nothing happened.
    Before,
    /// The call happens in the store, and its answer is lost: the caller gets an error.
    After,
}

#[derive(Default)]
struct MetaFaults {
    calls: u64,
    /// The number of the call to fail, and how.
    next: Option<(u64, MetaFault)>,
}

/// A metadata store in memory that fails the call a test chooses, by its number: before it
/// reaches the store, or after, losing its answer. The error is [`MetaError::Io`].
#[derive(Clone, Default)]
pub struct FaultyMeta {
    pub inner: MemMeta,
    faults: Arc<Mutex<MetaFaults>>,
}

impl FaultyMeta {
    pub fn new(inner: MemMeta) -> Self {
        Self {
            inner,
            faults: Arc::default(),
        }
    }

    /// Fails the `n`-th call from now, as `fault` says: `0` is the next call.
    pub fn fail_nth(&self, n: u64, fault: MetaFault) {
        let mut faults = self.faults.lock().unwrap();
        faults.next = Some((faults.calls + n, fault));
    }

    /// Forgets the fault to come.
    pub fn heal(&self) {
        self.faults.lock().unwrap().next = None;
    }

    /// The number of calls so far.
    pub fn calls(&self) -> u64 {
        self.faults.lock().unwrap().calls
    }

    fn decide(&self) -> Option<MetaFault> {
        let mut faults = self.faults.lock().unwrap();
        let number = faults.calls;
        faults.calls += 1;
        match faults.next {
            Some((n, fault)) if n == number => {
                faults.next = None;
                Some(fault)
            }
            _ => None,
        }
    }
}

fn injected() -> MetaError {
    MetaError::Io(Arc::new(io::Error::other("failed on purpose")))
}

/// The answer of `call`, unless `fault` says it fails: before, `call` is not made.
fn faulty<T>(
    fault: Option<MetaFault>,
    call: impl FnOnce() -> T,
) -> impl Future<Output = Result<T::Output, MetaError>> + Send
where
    T: Future + Send,
{
    let answer = match fault {
        Some(MetaFault::Before) => None,
        _ => Some(call()),
    };
    async move {
        let answer = match answer {
            None => return Err(injected()),
            Some(answer) => answer.await,
        };
        match fault {
            Some(_) => Err(injected()),
            None => Ok(answer),
        }
    }
}

impl MetaBackend for FaultyMeta {
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        let fault = self.decide();
        let answer = faulty(fault, move || self.inner.txn(txn));
        async move { answer.await? }
    }

    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send {
        let fault = self.decide();
        let answer = faulty(fault, move || self.inner.get(key));
        async move { answer.await? }
    }

    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        let fault = self.decide();
        let answer = faulty(fault, move || self.inner.scan(range, limit));
        async move { answer.await? }
    }
}

/// A metadata store in memory whose transactions that write a workspace wait until two of
/// them are waiting: two creations started together both pass their checks before either
/// moves its head. Or those that put a key under another prefix.
#[derive(Clone)]
pub struct Gated {
    pub inner: MemMeta,
    barrier: Arc<Barrier>,
    prefix: &'static [u8],
}

impl Gated {
    pub fn new(inner: MemMeta) -> Self {
        Self::on(inner, b"ws/")
    }

    /// A store whose transactions that put a key under `prefix` wait for each other.
    pub fn on(inner: MemMeta, prefix: &'static [u8]) -> Self {
        Self {
            inner,
            barrier: Arc::new(Barrier::new(2)),
            prefix,
        }
    }
}

impl MetaBackend for Gated {
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        let moves = txn.writes.iter().any(|write| match write {
            Write::Put(key, _) => key.starts_with(self.prefix),
            _ => false,
        });
        let (inner, barrier) = (self.inner.clone(), self.barrier.clone());
        async move {
            if moves {
                barrier.wait().await;
            }
            inner.txn(txn).await
        }
    }

    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send {
        self.inner.get(key)
    }

    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        self.inner.scan(range, limit)
    }
}

/// What tells a test that a paused transaction is reached, and what lets it go.
type Gate = (oneshot::Sender<()>, oneshot::Receiver<()>);

/// A metadata store in memory whose first transaction that puts a key starting with a
/// prefix waits, once it is reached, until the test lets it go: what another caller does
/// meanwhile falls between the reads of the call and its write.
#[derive(Clone)]
pub struct Paused {
    pub inner: MemMeta,
    prefix: &'static [u8],
    /// Told when the transaction is reached, then waited on: taken by the first.
    gate: Arc<Mutex<Option<Gate>>>,
}

impl Paused {
    /// A store whose first transaction that puts a key under `prefix` waits; with the
    /// receiver told when it is reached and the sender that lets it go.
    pub fn on(
        inner: MemMeta,
        prefix: &'static [u8],
    ) -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, told) = oneshot::channel();
        let (go, gone) = oneshot::channel();
        let paused = Self {
            inner,
            prefix,
            gate: Arc::new(Mutex::new(Some((reached, gone)))),
        };
        (paused, told, go)
    }
}

impl MetaBackend for Paused {
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        let puts = txn.writes.iter().any(|write| match write {
            Write::Put(key, _) => key.starts_with(self.prefix),
            _ => false,
        });
        let gate = if puts {
            self.gate.lock().unwrap().take()
        } else {
            None
        };
        let inner = self.inner.clone();
        async move {
            if let Some((reached, go)) = gate {
                reached.send(()).unwrap();
                go.await.unwrap();
            }
            inner.txn(txn).await
        }
    }

    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send {
        self.inner.get(key)
    }

    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        self.inner.scan(range, limit)
    }
}

/// What a [`CountingMeta`] saw.
#[derive(Clone, Debug, Default)]
pub struct MetaLog {
    pub txns: usize,
    /// The keys read, one at a time or several together.
    pub gets: Vec<Vec<u8>>,
    /// The calls that read several keys together, and the keys they read.
    pub get_manys: usize,
    pub many_keys: usize,
    pub scans: usize,
    /// The keys the scans gave.
    pub scanned: usize,
}

/// A metadata store that counts the calls made to it.
#[derive(Clone)]
pub struct CountingMeta<M> {
    pub inner: M,
    log: Arc<Mutex<MetaLog>>,
}

impl<M> CountingMeta<M> {
    pub fn new(inner: M) -> Self {
        Self {
            inner,
            log: Arc::default(),
        }
    }

    pub fn take(&self) -> MetaLog {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

impl<M: MetaBackend> MetaBackend for CountingMeta<M> {
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        self.log.lock().unwrap().txns += 1;
        self.inner.txn(txn)
    }

    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send {
        self.log.lock().unwrap().gets.push(key.to_vec());
        self.inner.get(key)
    }

    fn get_many(
        &self,
        keys: Vec<Key>,
    ) -> impl Future<Output = Result<Read<Vec<Option<Entry>>>, MetaError>> + Send {
        let mut log = self.log.lock().unwrap();
        log.get_manys += 1;
        log.many_keys += keys.len();
        log.gets.extend(keys.iter().cloned());
        self.inner.get_many(keys)
    }

    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        self.log.lock().unwrap().scans += 1;
        let log = Arc::clone(&self.log);
        let scan = self.inner.scan(range, limit);
        async move {
            let read = scan.await?;
            log.lock().unwrap().scanned += read.value.len();
            Ok(read)
        }
    }
}

/// A metadata store whose reads of single keys wait once before they reach the store below,
/// and that counts those in flight at once: reads made at the same time all wait together.
#[derive(Clone)]
pub struct InFlightMeta<M> {
    pub inner: M,
    gets: Arc<Mutex<(usize, usize)>>,
}

impl<M> InFlightMeta<M> {
    pub fn new(inner: M) -> Self {
        Self {
            inner,
            gets: Arc::default(),
        }
    }

    /// The most reads in flight at once so far; and starts counting again.
    pub fn take_most(&self) -> usize {
        std::mem::take(&mut self.gets.lock().unwrap().1)
    }
}

impl<M: MetaBackend> MetaBackend for InFlightMeta<M> {
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        self.inner.txn(txn)
    }

    async fn get(&self, key: &[u8]) -> Result<Read<Option<Entry>>, MetaError> {
        in_flight(&self.gets, async { self.inner.get(key).await }).await
    }

    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        self.inner.scan(range, limit)
    }
}

/// A store that gives other bytes for one object: what a disk that went bad would give.
#[derive(Clone)]
pub struct Swapped<B> {
    pub inner: B,
    swap: Arc<Mutex<Option<(Hash, Stored)>>>,
}

impl<B> Swapped<B> {
    pub fn new(inner: B) -> Self {
        Self {
            inner,
            swap: Arc::default(),
        }
    }

    /// From now on, the object `id` is read as `stored`.
    pub fn swap(&self, id: Hash, stored: Stored) {
        *self.swap.lock().unwrap() = Some((id, stored));
    }
}

impl<B: ObjectBackend> ObjectBackend for Swapped<B> {
    fn put(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        self.inner.put(ty, id, bytes)
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        let swapped = self.swap.lock().unwrap().clone();
        match swapped {
            Some((swapped, stored)) if swapped == id => Ok(Some(stored)),
            _ => self.inner.get(id).await,
        }
    }

    fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.has(id)
    }

    fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<SetOnce, StoreError>> + Send {
        self.inner.set_record(key, value)
    }

    fn record(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        self.inner.record(key)
    }
}

/// What a [`Hiding`] store hides.
#[derive(Default)]
struct Hidden {
    records: BTreeSet<Vec<u8>>,
    objects: BTreeSet<Hash>,
}

/// A store that answers as if some records and objects of the store below were gone: what
/// a lost record or a lost node leaves.
#[derive(Clone)]
pub struct Hiding<B> {
    pub inner: B,
    hidden: Arc<Mutex<Hidden>>,
}

impl<B> Hiding<B> {
    pub fn new(inner: B) -> Self {
        Self {
            inner,
            hidden: Arc::default(),
        }
    }

    /// Answers from now on that there is no record `key`.
    pub fn hide_record(&self, key: Vec<u8>) {
        self.hidden.lock().unwrap().records.insert(key);
    }

    /// Answers from now on that there is no object `id`.
    pub fn hide_object(&self, id: Hash) {
        self.hidden.lock().unwrap().objects.insert(id);
    }
}

impl<B: ObjectBackend> ObjectBackend for Hiding<B> {
    fn put(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        self.inner.put(ty, id, bytes)
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        let hidden = self.hidden.lock().unwrap().objects.contains(&id);
        if hidden {
            Ok(None)
        } else {
            self.inner.get(id).await
        }
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        let hidden = self.hidden.lock().unwrap().objects.contains(&id);
        if hidden {
            Ok(false)
        } else {
            self.inner.has(id).await
        }
    }

    fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<SetOnce, StoreError>> + Send {
        self.inner.set_record(key, value)
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let hidden = self.hidden.lock().unwrap().records.contains(key);
        if hidden {
            Ok(None)
        } else {
            self.inner.record(key).await
        }
    }
}

/// A write that an [`Ordered`] store saw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Written {
    /// An object put, by its id.
    Object(Hash),
    /// A record written, by its key.
    Record(Vec<u8>),
}

/// A store that logs its writes, objects and records together, in the order they reach it.
#[derive(Clone)]
pub struct Ordered<B> {
    pub inner: B,
    log: Arc<Mutex<Vec<Written>>>,
}

impl<B> Ordered<B> {
    pub fn new(inner: B) -> Self {
        Self {
            inner,
            log: Arc::default(),
        }
    }

    /// The writes since the last call, in order.
    pub fn take(&self) -> Vec<Written> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

impl<B: ObjectBackend> ObjectBackend for Ordered<B> {
    fn put(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        self.log.lock().unwrap().push(Written::Object(id));
        self.inner.put(ty, id, bytes)
    }

    fn get(&self, id: Hash) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send {
        self.inner.get(id)
    }

    fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.has(id)
    }

    fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<SetOnce, StoreError>> + Send {
        self.log.lock().unwrap().push(Written::Record(key.clone()));
        self.inner.set_record(key, value)
    }

    fn record(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        self.inner.record(key)
    }
}
