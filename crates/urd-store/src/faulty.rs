//! A store that fails on purpose, so that tests can check that the code above a store is
//! right when the store fails half way.

use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use urd_types::Hash;
use urd_types::object::ObjectType;

use crate::{BubbleId, Namespace, ObjectBackend, Put, RegionId, SetOnce, StoreError, Stored};

/// A store that fails on purpose: it wraps the store `B`, and fails the calls a test
/// chooses.
///
/// A test tells it which calls to come fail, and how: by their number, counted from when
/// the fault is chosen ([`fail_nth`](Self::fail_nth)), or by a predicate on the call
/// ([`fail_when`](Self::fail_when)). There is no randomness inside: the test decides.
/// Calls that are not chosen go through untouched. When several faults to come apply to
/// one call, the first chosen wins: it fails the call, and the others wait for the next
/// calls they apply to. A fault is forgotten once it has failed as many calls as it was
/// told.
///
/// A fault is [`Fault::Before`], when the call fails and nothing happened, or
/// [`Fault::After`], when the call happened in the store below and the caller gets an error
/// anyway. Both are what promise 8 of [`ObjectBackend`] allows after a failure: the caller
/// can't tell which happened, and doing the call again must be safe. The error is a
/// [`StoreError::Failed`] whose cause is an [`InjectedFault`].
///
/// Clones share the store below and the faults to come.
///
/// A read of many records ([`records`](ObjectBackend::records)) is the trait's default: a
/// [`record`](ObjectBackend::record) per key, one after the other, each a call of its own
/// that a fault may choose. A fault on any of them fails the whole read.
///
/// ```
/// use urd_store::{Fault, Faulty, MemObjects, ObjectBackend, Put};
/// use urd_types::object::ObjectType;
///
/// # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
/// let store = Faulty::new(MemObjects::new());
/// let id = ObjectType::Content.hash(b"hello");
///
/// // The next call happens, and fails anyway.
/// store.fail_nth(0, Fault::After);
/// assert!(store.put(ObjectType::Content, id, b"hello".to_vec()).await.is_err());
/// assert!(store.inner().has(id).await?);
///
/// // Doing it again is safe.
/// let again = store.put(ObjectType::Content, id, b"hello".to_vec()).await?;
/// assert_eq!(again, Put::AlreadyThere);
/// # Ok::<(), urd_store::StoreError>(())
/// # }).unwrap();
/// ```
pub struct Faulty<B> {
    inner: B,
    faults: Arc<Mutex<Faults>>,
}

/// How a chosen call fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Fault {
    /// The call fails before it reaches the store below: nothing happened.
    Before,
    /// The call reaches the store below, which does it; then the caller gets an error.
    After,
}

/// A call to a store, as a predicate given to [`Faulty::fail_when`] sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call<'a> {
    /// [`put`](ObjectBackend::put).
    Put {
        /// The type given.
        ty: ObjectType,
        /// The id given.
        id: Hash,
        /// The bytes given.
        bytes: &'a [u8],
    },
    /// [`get`](ObjectBackend::get).
    Get {
        /// The id given.
        id: Hash,
    },
    /// [`has`](ObjectBackend::has).
    Has {
        /// The id given.
        id: Hash,
    },
    /// [`set_record`](ObjectBackend::set_record).
    SetRecord {
        /// The key given.
        key: &'a [u8],
        /// The value given.
        value: &'a [u8],
    },
    /// [`record`](ObjectBackend::record).
    Record {
        /// The key given.
        key: &'a [u8],
    },
}

/// The cause of the [`StoreError::Failed`] that a [`Faulty`] returns for a call it fails.
/// Tests find it with `downcast_ref` on the cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InjectedFault {
    /// The number of the call, counted from 0 since the `Faulty` was made.
    pub call: u64,
    /// How it failed.
    pub fault: Fault,
}

impl fmt::Display for InjectedFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let when = match self.fault {
            Fault::Before => "before",
            Fault::After => "after",
        };
        write!(
            f,
            "call {} failed on purpose, {when} it reached the store",
            self.call
        )
    }
}

impl Error for InjectedFault {}

/// The calls seen, and the faults to come.
#[derive(Default)]
struct Faults {
    /// The number of calls seen.
    calls: u64,
    /// The number of calls failed.
    injected: u64,
    /// The faults to come, in the order they were chosen: the first that applies wins.
    rules: Vec<Rule>,
}

struct Rule {
    choose: Choose,
    fault: Fault,
    /// How many more calls this rule fails.
    times: u64,
}

enum Choose {
    /// The call with this number.
    Number(u64),
    /// Every call on which the predicate holds.
    When(Box<dyn Fn(&Call<'_>) -> bool + Send + Sync>),
}

impl<B> Faulty<B> {
    /// Wraps `inner`, with no fault to come.
    pub fn new(inner: B) -> Self {
        Self {
            inner,
            faults: Arc::default(),
        }
    }

    /// The store below, to look at what it holds without going through the faults.
    pub const fn inner(&self) -> &B {
        &self.inner
    }

    /// Fails the `n`-th call from now, in the way `fault` says: `0` is the next call.
    pub fn fail_nth(&self, n: u64, fault: Fault) {
        let mut faults = self.lock();
        let number = faults.calls.saturating_add(n);
        faults.rules.push(Rule {
            choose: Choose::Number(number),
            fault,
            times: 1,
        });
    }

    /// Fails, in the way `fault` says, the next `times` calls on which `predicate` holds
    /// (`u64::MAX`: all of them, until [`heal`](Self::heal)).
    ///
    /// The predicate runs while the `Faulty` is locked: it must not call it.
    pub fn fail_when(
        &self,
        fault: Fault,
        times: u64,
        predicate: impl Fn(&Call<'_>) -> bool + Send + Sync + 'static,
    ) {
        self.lock().rules.push(Rule {
            choose: Choose::When(Box::new(predicate)),
            fault,
            times,
        });
    }

    /// Forgets every fault to come.
    pub fn heal(&self) {
        self.lock().rules.clear();
    }

    /// The number of calls seen so far, failed or not.
    pub fn calls(&self) -> u64 {
        self.lock().calls
    }

    /// The number of calls failed so far.
    pub fn faults(&self) -> u64 {
        self.lock().injected
    }

    fn lock(&self) -> MutexGuard<'_, Faults> {
        // Every change to the faults is whole before the lock is let go.
        self.faults.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Numbers `call`, and decides whether it fails.
    fn decide(&self, call: &Call<'_>) -> Option<InjectedFault> {
        let mut faults = self.lock();
        let number = faults.calls;
        faults.calls = faults.calls.saturating_add(1);
        let rule = faults.rules.iter_mut().find(|rule| {
            rule.times > 0
                && match &rule.choose {
                    Choose::Number(n) => *n == number,
                    Choose::When(predicate) => predicate(call),
                }
        })?;
        rule.times -= 1;
        let fault = rule.fault;
        faults.rules.retain(|rule| rule.times > 0);
        faults.injected = faults.injected.saturating_add(1);
        Some(InjectedFault {
            call: number,
            fault,
        })
    }
}

impl<B: Clone> Clone for Faulty<B> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            faults: Arc::clone(&self.faults),
        }
    }
}

impl<B: fmt::Debug> fmt::Debug for Faulty<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let faults = self.lock();
        f.debug_struct("Faulty")
            .field("inner", &self.inner)
            .field("calls", &faults.calls)
            .field("faults", &faults.injected)
            .field("to_come", &faults.rules.len())
            .finish()
    }
}

/// Makes the call on the store below with `call`, unless `fault` says it fails before;
/// fails it after if `fault` says so.
///
/// `call` makes the call only when it runs: a store may do its work as soon as one of its
/// methods is called, before the future is polled (as [`MemObjects`](crate::MemObjects)
/// does), so a call that fails before must not even be made.
async fn apply<T, F>(
    fault: Option<InjectedFault>,
    call: impl FnOnce() -> F,
) -> Result<T, StoreError>
where
    F: Future<Output = Result<T, StoreError>>,
{
    match fault {
        None => call().await,
        Some(
            fault @ InjectedFault {
                fault: Fault::Before,
                ..
            },
        ) => Err(StoreError::failed(fault)),
        Some(
            fault @ InjectedFault {
                fault: Fault::After,
                ..
            },
        ) => {
            // What the store below answered is lost, as it would be if the answer never
            // reached the caller.
            let _ = call().await;
            Err(StoreError::failed(fault))
        }
    }
}

impl<B: ObjectBackend> ObjectBackend for Faulty<B> {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        let fault = self.decide(&Call::Put {
            ty,
            id,
            bytes: &bytes,
        });
        apply(fault, || self.inner.put(ty, id, bytes)).await
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        let fault = self.decide(&Call::Get { id });
        apply(fault, || self.inner.get(id)).await
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        let fault = self.decide(&Call::Has { id });
        apply(fault, || self.inner.has(id)).await
    }

    /// A put in any namespace is a [`Call::Put`], as a public one.
    async fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> Result<Put, StoreError> {
        let fault = self.decide(&Call::Put {
            ty,
            id,
            bytes: &bytes,
        });
        apply(fault, || self.inner.put_in(ns, ty, id, bytes)).await
    }

    /// A read in any namespace is a [`Call::Get`], as a public one.
    async fn get_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Stored>, StoreError> {
        let fault = self.decide(&Call::Get { id });
        apply(fault, || self.inner.get_in(ns, id)).await
    }

    /// A look in any namespace is a [`Call::Has`], as a public one.
    async fn has_in(&self, ns: &Namespace, id: Hash) -> Result<bool, StoreError> {
        let fault = self.decide(&Call::Has { id });
        apply(fault, || self.inner.has_in(ns, id)).await
    }

    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        let fault = self.decide(&Call::SetRecord {
            key: &key,
            value: &value,
        });
        apply(fault, || self.inner.set_record(key, value)).await
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let fault = self.decide(&Call::Record { key });
        apply(fault, || self.inner.record(key)).await
    }

    /// Never faulted: what the store holds is the inner store's.
    async fn regions_held(&self) -> Result<Vec<RegionId>, StoreError> {
        self.inner.regions_held().await
    }

    /// Never faulted: what the store holds is the inner store's.
    async fn drop_region(&self, region: &RegionId) -> Result<(), StoreError> {
        self.inner.drop_region(region).await
    }

    /// Never faulted: what the store holds is the inner store's.
    async fn make_bubble(&self, bubble: &BubbleId) -> Result<(), StoreError> {
        self.inner.make_bubble(bubble).await
    }

    /// Never faulted: it changes nothing a call sees.
    async fn open_bubbles(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        self.inner.open_bubbles(bubbles).await
    }

    /// Never faulted: what the store holds is the inner store's.
    async fn drop_bubbles(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        self.inner.drop_bubbles(bubbles).await
    }

    /// Never faulted: what the store holds is the inner store's.
    async fn restore_bubble(&self, bubble: &BubbleId) -> Result<bool, StoreError> {
        self.inner.restore_bubble(bubble).await
    }

    /// Never faulted: what the store holds is the inner store's.
    async fn remove_bubbles(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        self.inner.remove_bubbles(bubbles).await
    }

    /// Never faulted: what the store holds is the inner store's.
    async fn bubbles_in_trash(&self) -> Result<Vec<BubbleId>, StoreError> {
        self.inner.bubbles_in_trash().await
    }

    /// Never faulted: what the store holds is the inner store's.
    async fn bubble_bytes(&self, bubble: &BubbleId) -> Result<u64, StoreError> {
        self.inner.bubble_bytes(bubble).await
    }
}
