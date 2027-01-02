//! The writes of a repository share their syncs, and no answer shows what is not durable.
//!
//! A repository of the server is opened deferring durability (`urd-local`'s
//! `Options::with_defer`): its puts, records and transactions are answered once applied,
//! seen by every later call, and a barrier (`Local::barrier`) makes everything applied
//! before it durable, the objects first, then the metadata in one commit, with a few syncs
//! for all of it. Over that, the server keeps one rule: **no answer shows what is not
//! durable yet.** A write is answered once it is durable; a read, once everything it could
//! have seen is.
//!
//! # The coalescer
//!
//! Each repository has a [`Coalescer`], and every write to its stores goes through it: the
//! engine's stores are its [`Objects`] and its [`meta`](Coalescer::meta), which hand each
//! call to the repository's stores, and count each write in the *applied* generation before
//! it applies. So a call that sees a write reads an applied generation that counts it.
//!
//! One barrier runs at a time. It takes the count of the writes applied, with no write half
//! way (writes share a lock while each counts itself and applies, and the barrier takes it
//! alone for the instant it reads the count), runs `Local::barrier`, which makes durable
//! everything applied before it, then sets the *durable* generation to the count it took.
//! The writes that apply meanwhile wait for the next barrier: one barrier for all of them,
//! a group commit, as a log syncs a batch of appends at once.
//!
//! A barrier starts when an answer waits for one and none runs; and, so that writes made
//! outside any call (the copies of the history of regions, in the background) don't stay
//! held back, when writes are pending and no call is in flight. While a call is in flight,
//! its writes start no barrier: the call waits for one at its end, so that a call of many
//! writes pays one barrier, not one for its first write and another for the rest. A barrier
//! that ends with writes still pending runs again if an answer waits, or if no call is in
//! flight.
//!
//! # Where answers wait
//!
//! [`Settle`] is an interceptor of the service of the repositories, the innermost: every
//! call of every service passes through it, so no method can forget to wait. Once the
//! handler has answered, it reads the applied generation and waits until the durable one
//! reaches it, then hands the answer on, an error as much as a success: an error shows state
//! too (a workspace that moved, a ref that exists). Each part of a stream, as the watch of
//! refs, waits the same way before it goes. With nothing pending the applied and durable
//! generations are equal, and an answer pays one look at them.
//!
//! The reads of the service of objects by their ids ([`AT_ONCE`]) answer at once: a client
//! learns an id only from an answer that waited, or from bytes it holds, and an object can
//! only be named by metadata made durable after it.
//!
//! # A failed barrier
//!
//! After a failed sync, nobody knows what the disk holds, and the stores of `urd-local` stop
//! (fail-stop): only opening them again finds out. So a barrier that fails fails every answer
//! waiting for it, and every later one, as the repository's failure (`Error::Failed`); the
//! coalescer refuses every later write before it reaches the stores; the repository takes
//! nothing more until the server opens it again, at its next start. Its writes answered
//! before are durable; those not answered may be there or not, never half, as the metadata
//! moves in one step at a barrier.
//!
//! # The close
//!
//! At the stop, once the calls in flight are answered, [`Coalescer::close`] lets the
//! barrier under way end, then closes the repository, which is a last barrier.

use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use connectrpc::interceptor::{StreamRequest, StreamResponse, UnaryRequest, UnaryResponse};
use connectrpc::{ConnectError, Interceptor, Next, NextStream, PayloadStream, RequestContext};
use futures_util::StreamExt as _;
use tokio::sync::{Notify, RwLock};
use urd_engine::{Error, Failure};
use urd_env::Env;
use urd_local::Local;
use urd_meta::{Entry, Key, KeyRange, MetaBackend, MetaError, Outcome, Read, Txn};
use urd_store::{BubbleId, Namespace, ObjectBackend, Put, RegionId, SetOnce, StoreError, Stored};
use urd_types::Hash;
use urd_types::object::ObjectType;

/// The methods that answer at once, whatever is pending: the reads of the service of
/// objects by their ids, as `(service, method)`. Every other method of every service waits.
pub(crate) const AT_ONCE: &[(&str, &str)] = &[
    (urd_proto::OBJECTS_SERVICE, "Get"),
    (urd_proto::OBJECTS_SERVICE, "Expand"),
    (urd_proto::OBJECTS_SERVICE, "Has"),
];

/// What a repository's writes and barriers share: see the [module documentation](self).
pub(crate) struct Coalescer<E: Env> {
    /// The repository's name, for the log.
    name: Arc<str>,
    local: Local<E>,
    /// Shared by the writes while each counts itself and applies; taken alone by a barrier
    /// for the instant it reads the count, so that every write it counts has applied.
    writes: RwLock<()>,
    state: Mutex<State>,
    /// Told each time a barrier ends, fails, or the close ends.
    changed: Notify,
    /// The repository's objects on the store nodes of its cluster, if they are kept there.
    replicated: Option<Replicated<E>>,
}

/// The generations, and what a barrier needs to know to start.
#[derive(Debug, Default)]
struct State {
    /// The writes counted: each before it applies.
    applied: u64,
    /// The writes the last barrier made durable.
    durable: u64,
    /// Whether a barrier runs.
    running: bool,
    /// The answers waiting for a barrier.
    waiting: usize,
    /// The calls in flight that wait for a barrier at their end.
    calls: usize,
    /// Set by the close: no barrier starts after it.
    closing: bool,
    /// Why a barrier failed, once one did.
    failed: Option<Arc<str>>,
    /// The barriers made.
    barriers: u64,
}

/// What a coalescer did, for the log of the close.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    /// The writes counted.
    pub(crate) writes: u64,
    /// The barriers made.
    pub(crate) barriers: u64,
}

impl<E: Env> Coalescer<E> {
    /// The coalescer of the repository `name`, opened as `local`, deferring durability.
    #[cfg(test)]
    pub(crate) fn new(name: &str, local: Local<E>) -> Arc<Self> {
        Self::with_objects(name, local, None)
    }

    /// The coalescer of the repository `name`, opened as `local`, whose objects are on the
    /// store nodes as `replicated` if given.
    pub(crate) fn with_objects(
        name: &str,
        local: Local<E>,
        replicated: Option<Replicated<E>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            name: Arc::from(name),
            local,
            writes: RwLock::new(()),
            state: Mutex::default(),
            changed: Notify::new(),
            replicated,
        })
    }

    /// The store of objects of the repository, through the coalescer.
    pub(crate) fn objects(self: &Arc<Self>) -> Objects<E> {
        Objects {
            local: self.local.clone(),
            coalescer: Arc::clone(self),
            replicated: self.replicated.clone(),
        }
    }

    /// The metadata store of the repository, through the coalescer.
    pub(crate) fn meta(self: &Arc<Self>) -> impl MetaBackend + use<E> {
        Meta {
            meta: self.local.meta().clone(),
            coalescer: Arc::clone(self),
        }
    }

    /// What it did so far.
    pub(crate) fn counts(&self) -> Counts {
        let state = self.lock();
        Counts {
            writes: state.applied,
            barriers: state.barriers,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Every change under the lock is one step: a panic leaves the state whole.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs the write `op`, counted before it applies; refused with what `refused` makes of
    /// the failure once a barrier failed.
    async fn write<T, X>(
        self: &Arc<Self>,
        refused: impl FnOnce(Failed) -> X,
        op: impl Future<Output = Result<T, X>>,
    ) -> Result<T, X> {
        let done = {
            let _shared = self.writes.read().await;
            let failed = {
                let mut state = self.lock();
                if state.failed.is_none() {
                    state.applied += 1;
                }
                state.failed.clone()
            };
            if let Some(why) = failed {
                return Err(refused(Failed(why)));
            }
            op.await
        };
        self.nudge();
        done
    }

    /// A call in flight, which waits for a barrier at its end: until it is dropped, its
    /// writes start no barrier.
    pub(crate) fn call(self: &Arc<Self>) -> Call<E> {
        self.lock().calls += 1;
        Call(Arc::clone(self))
    }

    /// Waits until everything applied so far is durable: what an answer waits for. At once
    /// when nothing is pending.
    ///
    /// # Errors
    ///
    /// [`Failed`] once a barrier failed, whatever is pending.
    pub(crate) async fn settle(self: &Arc<Self>) -> Result<(), Failed> {
        let target = {
            let state = self.lock();
            if let Some(why) = &state.failed {
                return Err(Failed(Arc::clone(why)));
            }
            if state.durable >= state.applied {
                return Ok(());
            }
            state.applied
        };
        let _waiting = Waiting::new(self);
        loop {
            let mut changed = pin!(self.changed.notified());
            // Registered before the look, so that no change after it is missed.
            changed.as_mut().enable();
            {
                let mut state = self.lock();
                if let Some(why) = &state.failed {
                    return Err(Failed(Arc::clone(why)));
                }
                if state.durable >= target {
                    return Ok(());
                }
                if !state.running && !state.closing {
                    self.start(&mut state);
                }
            }
            changed.await;
        }
    }

    /// Waits until everything applied so far is durable, as [`settle`](Self::settle) does,
    /// but starts no barrier and is no answer waiting: for what follows the barriers that
    /// the answers wait for, as the moves told to the watches.
    ///
    /// # Errors
    ///
    /// [`Failed`] once a barrier failed.
    pub(crate) async fn durable(&self) -> Result<(), Failed> {
        let target = {
            let state = self.lock();
            if let Some(why) = &state.failed {
                return Err(Failed(Arc::clone(why)));
            }
            if state.durable >= state.applied {
                return Ok(());
            }
            state.applied
        };
        loop {
            let mut changed = pin!(self.changed.notified());
            // Registered before the look, so that no change after it is missed.
            changed.as_mut().enable();
            {
                let state = self.lock();
                if let Some(why) = &state.failed {
                    return Err(Failed(Arc::clone(why)));
                }
                if state.durable >= target {
                    return Ok(());
                }
            }
            changed.await;
        }
    }

    /// Starts a barrier if writes are pending, none runs, and no call is in flight: for the
    /// writes made outside calls, and those of calls cut before they waited.
    fn nudge(self: &Arc<Self>) {
        let mut state = self.lock();
        if state.applied > state.durable
            && state.calls == 0
            && !state.running
            && !state.closing
            && state.failed.is_none()
        {
            self.start(&mut state);
        }
    }

    /// Starts the task of the barriers, which runs until no barrier is wanted.
    fn start(self: &Arc<Self>, state: &mut State) {
        // A runtime shutting down, as a crash in the simulation, takes the writes with it.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            state.running = true;
            runtime.spawn(Arc::clone(self).barriers());
        }
    }

    /// Makes barriers, one after the other, while writes are pending and an answer waits,
    /// or no call is in flight.
    async fn barriers(self: Arc<Self>) {
        loop {
            let target = {
                let _alone = self.writes.write().await;
                self.lock().applied
            };
            let made = self.local.barrier().await;
            let again = {
                let mut state = self.lock();
                match &made {
                    Ok(()) => {
                        state.durable = state.durable.max(target);
                        state.barriers += 1;
                    }
                    Err(error) => {
                        state.failed = Some(Arc::from(format!(
                            "the repository could not make its writes durable, and takes \
                             nothing more until the server opens it again: {error}"
                        )));
                    }
                }
                let again = made.is_ok()
                    && state.applied > state.durable
                    && !state.closing
                    && (state.waiting > 0 || state.calls == 0);
                if !again {
                    state.running = false;
                }
                again
            };
            if let Err(error) = made {
                tracing::error!(
                    repo = &*self.name,
                    %error,
                    "a barrier failed: the repository fails every call until the server \
                     opens it again"
                );
            }
            self.changed.notify_waiters();
            if !again {
                return;
            }
        }
    }

    /// Lets the barrier under way end, then closes the repository, which is a last
    /// barrier: no barrier starts after it.
    ///
    /// # Errors
    ///
    /// The repository's, if it could not make what it held back durable.
    pub(crate) async fn close(self: &Arc<Self>) -> Result<(), StoreError> {
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            {
                let mut state = self.lock();
                state.closing = true;
                if !state.running {
                    break;
                }
            }
            changed.await;
        }
        let closed = self.local.close().await;
        {
            let mut state = self.lock();
            match &closed {
                Ok(()) => state.durable = state.applied,
                Err(error) => {
                    if state.failed.is_none() {
                        state.failed = Some(Arc::from(format!(
                            "the repository could not make its writes durable as it \
                             closed: {error}"
                        )));
                    }
                }
            }
        }
        self.changed.notify_waiters();
        closed
    }
}

/// A call in flight: see [`Coalescer::call`].
pub(crate) struct Call<E: Env>(Arc<Coalescer<E>>);

impl<E: Env> Drop for Call<E> {
    fn drop(&mut self) {
        self.0.lock().calls -= 1;
        self.0.nudge();
    }
}

/// An answer waiting for a barrier, counted until dropped.
struct Waiting<'a, E: Env>(&'a Coalescer<E>);

impl<'a, E: Env> Waiting<'a, E> {
    fn new(coalescer: &'a Coalescer<E>) -> Self {
        coalescer.lock().waiting += 1;
        Self(coalescer)
    }
}

impl<E: Env> Drop for Waiting<'_, E> {
    fn drop(&mut self) {
        self.0.lock().waiting -= 1;
    }
}

/// A barrier failed: see [the module documentation](self#a-failed-barrier).
#[derive(Clone, Debug)]
pub(crate) struct Failed(Arc<str>);

impl Failed {
    /// The answer of a call: the repository's failure.
    fn answer(&self) -> ConnectError {
        urd_rpc::connect_error(&Error::Failed(Failure::Objects(self.store_error())))
    }

    /// The failure, as a store's.
    fn store_error(&self) -> StoreError {
        StoreError::failed(self.0.to_string())
    }
}

/// The store of objects of a repository, through its coalescer: each write counted before
/// it applies, each read as the store reads. Every method of [`ObjectBackend`] is handed
/// to the store's own, so that none falls back to the trait's default over the others.
///
/// On a node of a cluster with `[objects] replicated = true`, the objects and records are
/// on the store nodes instead ([`crate::store`]): each write is durable on them when it is
/// answered, so none is counted, and the repository's folder holds its metadata alone.
pub(crate) struct Objects<E: Env> {
    local: Local<E>,
    coalescer: Arc<Coalescer<E>>,
    replicated: Option<Replicated<E>>,
}

use crate::store::Replicated;

impl<E: Env> Clone for Objects<E> {
    fn clone(&self) -> Self {
        Self {
            local: self.local.clone(),
            coalescer: Arc::clone(&self.coalescer),
            replicated: self.replicated.clone(),
        }
    }
}

impl<E: Env> Objects<E> {
    /// Runs the write `op` of the store, counted.
    async fn write<T>(
        &self,
        op: impl Future<Output = Result<T, StoreError>>,
    ) -> Result<T, StoreError> {
        self.coalescer
            .write(|failed| failed.store_error(), op)
            .await
    }
}

/// Hands a read to the store the objects are on.
macro_rules! read {
    ($self:ident, $method:ident ( $($arg:expr),* )) => {
        match &$self.replicated {
            Some(replicated) => replicated.$method($($arg),*).await,
            None => $self.local.$method($($arg),*).await,
        }
    };
}

/// Hands a write to the store the objects are on: counted, if it is the repository's own.
macro_rules! write {
    ($self:ident, $method:ident ( $($arg:expr),* )) => {
        match &$self.replicated {
            Some(replicated) => replicated.$method($($arg),*).await,
            None => $self.write($self.local.$method($($arg),*)).await,
        }
    };
}

impl<E: Env> ObjectBackend for Objects<E> {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        write!(self, put(ty, id, bytes))
    }

    async fn put_frame(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) -> Result<Put, StoreError> {
        write!(self, put_frame(ty, id, bytes, frame))
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        read!(self, get(id))
    }

    async fn frame(&self, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        read!(self, frame(id))
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        read!(self, has(id))
    }

    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        write!(self, set_record(key, value))
    }

    async fn set_records(
        &self,
        records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<SetOnce>, StoreError> {
        write!(self, set_records(records))
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        read!(self, record(key))
    }

    async fn records(&self, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        read!(self, records(keys))
    }

    async fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> Result<Put, StoreError> {
        write!(self, put_in(ns, ty, id, bytes))
    }

    async fn put_frame_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) -> Result<Put, StoreError> {
        write!(self, put_frame_in(ns, ty, id, bytes, frame))
    }

    async fn get_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Stored>, StoreError> {
        read!(self, get_in(ns, id))
    }

    async fn frame_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        read!(self, frame_in(ns, id))
    }

    async fn has_in(&self, ns: &Namespace, id: Hash) -> Result<bool, StoreError> {
        read!(self, has_in(ns, id))
    }

    async fn has_many_in(&self, ns: &Namespace, ids: &[Hash]) -> Result<Vec<bool>, StoreError> {
        read!(self, has_many_in(ns, ids))
    }

    async fn regions_held(&self) -> Result<Vec<RegionId>, StoreError> {
        read!(self, regions_held())
    }

    async fn drop_region(&self, region: &RegionId) -> Result<(), StoreError> {
        write!(self, drop_region(region))
    }

    async fn make_bubble(&self, bubble: &BubbleId) -> Result<(), StoreError> {
        write!(self, make_bubble(bubble))
    }

    /// A read: it writes nothing.
    async fn open_bubbles(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        read!(self, open_bubbles(bubbles))
    }

    async fn drop_bubbles(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        write!(self, drop_bubbles(bubbles))
    }

    async fn restore_bubble(&self, bubble: &BubbleId) -> Result<bool, StoreError> {
        write!(self, restore_bubble(bubble))
    }

    async fn remove_bubbles(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        write!(self, remove_bubbles(bubbles))
    }

    async fn bubbles_in_trash(&self) -> Result<Vec<BubbleId>, StoreError> {
        read!(self, bubbles_in_trash())
    }

    async fn bubble_bytes(&self, bubble: &BubbleId) -> Result<u64, StoreError> {
        read!(self, bubble_bytes(bubble))
    }
}

/// The metadata store of a repository, through its coalescer: each transaction that writes
/// counted before it applies, each read as the store reads.
struct Meta<E: Env, M> {
    meta: M,
    coalescer: Arc<Coalescer<E>>,
}

impl<E: Env, M: Clone> Clone for Meta<E, M> {
    fn clone(&self) -> Self {
        Self {
            meta: self.meta.clone(),
            coalescer: Arc::clone(&self.coalescer),
        }
    }
}

impl<E: Env, M: MetaBackend> MetaBackend for Meta<E, M> {
    async fn txn(&self, txn: Txn) -> Result<Outcome, MetaError> {
        // A transaction that writes nothing reads: it is not counted.
        if txn.writes.is_empty() {
            return self.meta.txn(txn).await;
        }
        self.coalescer
            .write(|_| MetaError::Poisoned, self.meta.txn(txn))
            .await
    }

    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send {
        self.meta.get(key)
    }

    fn get_many(
        &self,
        keys: Vec<Key>,
    ) -> impl Future<Output = Result<Read<Vec<Option<Entry>>>, MetaError>> + Send {
        self.meta.get_many(keys)
    }

    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        self.meta.scan(range, limit)
    }
}

/// What the interceptor that opens a repository leaves in the extensions of each call of
/// it: the coalescer its answers wait on.
pub(crate) struct Durability<E: Env>(pub(crate) Arc<Coalescer<E>>);

impl<E: Env> Clone for Durability<E> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

/// The interceptor where every answer of the service of the repositories waits until what
/// it could have shown is durable: see [the module documentation](self#where-answers-wait).
pub(crate) struct Settle<E>(std::marker::PhantomData<fn() -> E>);

impl<E> Settle<E> {
    pub(crate) fn new() -> Self {
        Self(std::marker::PhantomData)
    }
}

/// The coalescer the answer of the call of `ctx` waits on: none for a call of no
/// repository, and for a read of objects by their ids.
fn waits_on<E: Env>(ctx: &RequestContext) -> Option<Arc<Coalescer<E>>> {
    let durability = ctx.extensions().get::<Durability<E>>()?;
    let method = ctx
        .path()
        .and_then(|path| path.trim_start_matches('/').split_once('/'));
    if method.is_some_and(|method| AT_ONCE.contains(&method)) {
        return None;
    }
    Some(Arc::clone(&durability.0))
}

/// The parts of `stream`, each once what it could show is durable; after a failed barrier,
/// the failure, then nothing.
fn settled<E: Env>(coalescer: Arc<Coalescer<E>>, stream: PayloadStream) -> PayloadStream {
    Box::pin(futures_util::stream::unfold(
        Some((coalescer, stream)),
        |state| async move {
            let (coalescer, mut stream) = state?;
            let part = stream.next().await?;
            match coalescer.settle().await {
                Ok(()) => Some((part, Some((coalescer, stream)))),
                Err(failed) => Some((Err(failed.answer()), None)),
            }
        },
    ))
}

#[connectrpc::async_trait]
impl<E: Env> Interceptor for Settle<E> {
    async fn intercept_unary(
        &self,
        req: UnaryRequest,
        next: Next<'_>,
    ) -> Result<UnaryResponse, ConnectError> {
        let Some(coalescer) = waits_on::<E>(&req.ctx) else {
            return next.run(req).await;
        };
        let call = coalescer.call();
        let answer = next.run(req).await;
        drop(call);
        coalescer.settle().await.map_err(|failed| failed.answer())?;
        answer
    }

    async fn intercept_streaming(
        &self,
        req: StreamRequest,
        inbound: PayloadStream,
        next: NextStream<'_>,
    ) -> Result<StreamResponse, ConnectError> {
        let Some(coalescer) = waits_on::<E>(&req.ctx) else {
            return next.run(req, inbound).await;
        };
        match next.run(req, inbound).await {
            Ok(answer) => Ok(answer.map_body(|stream| settled(coalescer, stream))),
            Err(error) => {
                coalescer.settle().await.map_err(|failed| failed.answer())?;
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use urd_env::sim::{SimBuilder, SimEnv};
    use urd_local::Options;

    use super::*;

    /// Runs `test` in the simulation of seed 1, over a repository that defers.
    fn simulated<F: Future<Output = ()> + 'static>(
        test: impl FnOnce(Arc<Coalescer<SimEnv>>) -> F + 'static,
    ) {
        let mut sim = SimBuilder::new(1).build();
        sim.client("test", move |env: SimEnv| async move {
            let options = Options::default().with_defer(true);
            let local = Local::init(env.clone(), Path::new("/repo"), options)
                .await
                .unwrap();
            let coalescer = Coalescer::new("repo", local);
            test(Arc::clone(&coalescer)).await;
            coalescer.close().await.unwrap();
            Ok(())
        })
        .unwrap();
        sim.run().unwrap();
    }

    fn put(objects: &Objects<SimEnv>, n: u64) -> impl Future<Output = Put> + '_ {
        let bytes = format!("contents {n}\n").into_bytes();
        let id = ObjectType::Content.hash(&bytes);
        async move { objects.put(ObjectType::Content, id, bytes).await.unwrap() }
    }

    #[test]
    fn an_answer_with_nothing_pending_makes_no_barrier_and_one_after_a_write_makes_one() {
        simulated(|coalescer| async move {
            let objects = coalescer.objects();
            // Nothing written yet: nothing to wait for.
            coalescer.settle().await.unwrap();
            assert_eq!(coalescer.counts(), Counts::default());
            let call = coalescer.call();
            put(&objects, 1).await;
            drop(call);
            coalescer.settle().await.unwrap();
            assert_eq!(
                coalescer.counts(),
                Counts {
                    writes: 1,
                    barriers: 1
                }
            );
            // Read after read: no barrier more, and none asked of the store.
            let asked = coalescer.local.activity().barriers_asked;
            for _ in 0..10 {
                let call = coalescer.call();
                drop(call);
                coalescer.settle().await.unwrap();
            }
            assert_eq!(coalescer.counts().barriers, 1);
            assert_eq!(coalescer.local.activity().barriers_asked, asked);
        });
    }

    #[test]
    fn calls_at_once_share_their_barriers_one_at_a_time() {
        simulated(|coalescer| async move {
            let mut calls = tokio::task::JoinSet::new();
            for n in 0..50 {
                let coalescer = Arc::clone(&coalescer);
                calls.spawn_local(async move {
                    let objects = coalescer.objects();
                    let call = coalescer.call();
                    put(&objects, n).await;
                    put(&objects, n + 1000).await;
                    drop(call);
                    coalescer.settle().await.unwrap();
                    // Answered: durable, whatever the others do.
                    let state = coalescer.lock();
                    assert!(state.durable >= 2, "{state:?}");
                });
            }
            while let Some(done) = calls.join_next().await {
                done.unwrap();
            }
            let counts = coalescer.counts();
            assert_eq!(counts.writes, 100);
            // A call's two writes share a barrier, and calls at once share theirs.
            assert!(counts.barriers <= 5, "{counts:?}");
            let activity = coalescer.local.activity();
            assert_eq!(activity.barriers_asked, activity.barriers_answered);
            assert_eq!(activity.barriers_asked, counts.barriers);
        });
    }

    #[test]
    fn a_write_outside_any_call_is_made_durable_with_no_answer_waiting() {
        simulated(|coalescer| async move {
            let objects = coalescer.objects();
            put(&objects, 1).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            let state = coalescer.lock();
            assert_eq!((state.applied, state.durable, state.barriers), (1, 1, 1));
            assert!(!state.running);
        });
    }

    #[test]
    fn a_write_in_a_call_waits_for_its_end_to_start_a_barrier() {
        simulated(|coalescer| async move {
            let objects = coalescer.objects();
            let call = coalescer.call();
            put(&objects, 1).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(coalescer.counts().barriers, 0);
            drop(call);
            coalescer.settle().await.unwrap();
            assert_eq!(coalescer.counts().barriers, 1);
        });
    }

    #[test]
    fn a_read_of_metadata_is_not_counted_as_a_write() {
        simulated(|coalescer| async move {
            let meta = coalescer.meta();
            let read = Txn {
                conditions: Vec::new(),
                writes: Vec::new(),
            };
            meta.txn(read).await.unwrap();
            assert_eq!(coalescer.counts().writes, 0);
        });
    }
}
