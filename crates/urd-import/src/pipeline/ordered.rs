//! Futures run at the same time, in one task, whose outputs are taken in the order they were
//! given.

use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;

/// A future of the queue.
type Running<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// A place of the queue: a future still running, or its output.
enum Slot<T> {
    Running(Running<T>),
    Done(T),
}

/// Futures polled together each time the queue is, so that each starts when it is given
/// and goes on while the first is awaited; their outputs come in the order they were given.
pub(super) struct Ordered<T> {
    slots: VecDeque<Slot<T>>,
}

impl<T: Send + 'static> Ordered<T> {
    pub(super) fn new() -> Self {
        Self {
            slots: VecDeque::new(),
        }
    }

    /// Gives `future`, whose output comes after those given before.
    pub(super) fn push(&mut self, future: impl Future<Output = T> + Send + 'static) {
        self.slots.push_back(Slot::Running(Box::pin(future)));
    }

    /// Gives an output, which comes after those given before.
    pub(super) fn push_done(&mut self, value: T) {
        self.slots.push_back(Slot::Done(value));
    }

    /// How many outputs are still to take.
    pub(super) fn len(&self) -> usize {
        self.slots.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// The first output, once its future has ended; `None` if the queue is empty. Every
    /// future still running is polled meanwhile. Dropping this before it ends loses nothing.
    pub(super) async fn next(&mut self) -> Option<T> {
        poll_fn(|cx| {
            for slot in &mut self.slots {
                if let Slot::Running(future) = slot
                    && let Poll::Ready(value) = future.as_mut().poll(cx)
                {
                    *slot = Slot::Done(value);
                }
            }
            match self.slots.front() {
                None => Poll::Ready(None),
                Some(Slot::Running(_)) => Poll::Pending,
                Some(Slot::Done(_)) => match self.slots.pop_front() {
                    Some(Slot::Done(value)) => Poll::Ready(Some(value)),
                    _ => Poll::Ready(None),
                },
            }
        })
        .await
    }
}
