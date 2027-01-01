//! The watch channels of the consensus: [`FairWatch`], which wakes its waiters in the order
//! they came.
//!
//! openraft keeps its metrics, and some of its tasks' state, in watch channels. tokio's
//! wakes the receivers waiting on a change in an order drawn from a random number it seeds
//! for itself: in a simulation, two runs of one seed would then wake the tasks of a node in
//! different orders, send their messages in different orders, and differ. This one keeps
//! the value behind a lock and a count of changes, and wakes its waiters through a
//! [`Notify`], in the order they began to wait.

use std::ops::Deref;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};

use openraft::OptionalSend;
use openraft::OptionalSync;
use openraft::async_runtime::watch::{self, RecvError, SendError};
use tokio::sync::Notify;

/// Watch channels that wake their waiters in a fixed order: see the
/// [module documentation](self).
pub struct FairWatch;

struct Shared<T> {
    value: RwLock<T>,
    /// The changes sent so far.
    version: AtomicU64,
    senders: AtomicUsize,
    receivers: AtomicUsize,
    notify: Notify,
}

impl<T> Shared<T> {
    fn read(&self) -> RwLockReadGuard<'_, T> {
        self.value.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn changed(&self) {
        self.version.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

/// The sending half of a [`FairWatch`] channel.
pub struct Sender<T> {
    shared: Arc<Shared<T>>,
}

/// A receiving half of a [`FairWatch`] channel.
pub struct Receiver<T> {
    shared: Arc<Shared<T>>,
    /// The version this receiver saw last.
    seen: u64,
}

/// A value borrowed from a channel.
pub struct Borrowed<'a, T>(RwLockReadGuard<'a, T>);

impl<T> Deref for Borrowed<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.shared.senders.fetch_add(1, Ordering::SeqCst);
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        if self.shared.senders.fetch_sub(1, Ordering::SeqCst) == 1 {
            // The last sender: the waiters learn the channel closed.
            self.shared.notify.notify_waiters();
        }
    }
}

impl<T> Clone for Receiver<T> {
    fn clone(&self) -> Self {
        self.shared.receivers.fetch_add(1, Ordering::SeqCst);
        Self {
            shared: self.shared.clone(),
            seen: self.seen,
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.shared.receivers.fetch_sub(1, Ordering::SeqCst);
    }
}

impl watch::Watch for FairWatch {
    type Sender<T: OptionalSend + OptionalSync> = Sender<T>;
    type Receiver<T: OptionalSend + OptionalSync> = Receiver<T>;
    type Ref<'a, T: OptionalSend + 'a> = Borrowed<'a, T>;

    fn channel<T: OptionalSend + OptionalSync>(init: T) -> (Sender<T>, Receiver<T>) {
        let shared = Arc::new(Shared {
            value: RwLock::new(init),
            version: AtomicU64::new(0),
            senders: AtomicUsize::new(1),
            receivers: AtomicUsize::new(1),
            notify: Notify::new(),
        });
        let receiver = Receiver {
            shared: shared.clone(),
            seen: 0,
        };
        (Sender { shared }, receiver)
    }
}

impl<T: OptionalSend + OptionalSync> watch::WatchSender<FairWatch, T> for Sender<T> {
    /// Sets the value, if a receiver is left, and wakes the waiters.
    fn send(&self, value: T) -> Result<(), SendError<T>> {
        if self.shared.receivers.load(Ordering::SeqCst) == 0 {
            return Err(SendError(value));
        }
        *self
            .shared
            .value
            .write()
            .unwrap_or_else(PoisonError::into_inner) = value;
        self.shared.changed();
        Ok(())
    }

    fn send_if_modified<F>(&self, modify: F) -> bool
    where
        F: FnOnce(&mut T) -> bool,
    {
        let modified = {
            let mut value = self
                .shared
                .value
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            modify(&mut value)
        };
        if modified {
            self.shared.changed();
        }
        modified
    }

    fn borrow_watched(&self) -> Borrowed<'_, T> {
        Borrowed(self.shared.read())
    }

    fn subscribe(&self) -> Receiver<T> {
        self.shared.receivers.fetch_add(1, Ordering::SeqCst);
        Receiver {
            shared: self.shared.clone(),
            seen: self.shared.version.load(Ordering::SeqCst),
        }
    }
}

impl<T: OptionalSend + OptionalSync> watch::WatchReceiver<FairWatch, T> for Receiver<T> {
    /// Waits for a change this receiver has not seen; fails once every sender is gone.
    async fn changed(&mut self) -> Result<(), RecvError> {
        loop {
            let notified = self.shared.notify.notified();
            let mut notified = std::pin::pin!(notified);
            // Registered before the version is read: a change made between the read and the
            // wait still wakes it.
            notified.as_mut().enable();
            let version = self.shared.version.load(Ordering::SeqCst);
            if version != self.seen {
                self.seen = version;
                return Ok(());
            }
            if self.shared.senders.load(Ordering::SeqCst) == 0 {
                return Err(RecvError(()));
            }
            notified.await;
        }
    }

    fn borrow_watched(&self) -> Borrowed<'_, T> {
        Borrowed(self.shared.read())
    }

    fn borrow_and_update(&mut self) -> Borrowed<'_, T> {
        self.seen = self.shared.version.load(Ordering::SeqCst);
        Borrowed(self.shared.read())
    }
}
