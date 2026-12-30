//! The lands on their way, each by its caller and its request.
//!
//! A caller that got no answer sends its land again, as one does after a timeout or a cut
//! connection; one may also send it twice at once. A copy sent while the first is still
//! on its way, in its round or merging, waits for the first's answer and answers it, rather
//! than landing alone: the copies of one land get one answer. A copy sent once the first is
//! answered lands as any land does; one whose first landed finds its workspace moved by
//! that land, and answers what it answered, from the logs (see [`super`]).
//!
//! A copy whose first went away unanswered, its caller gone, lands itself: the land of the
//! first may still be in a round, and the copy's then answers it, from the logs, as a copy
//! sent later would. A copy for another caller never waits: its engine checks its own
//! caller's rights.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use super::{LandRequest, Landed};
use crate::{Error, RefName, WorkspaceName};

/// The answer to a land.
type Answer = Result<Landed, Error>;

/// The lands on their way of an engine and its clones.
#[derive(Clone, Default)]
pub(crate) struct Flights(Arc<Mutex<BTreeMap<Key, Arc<Flight>>>>);

/// Who sent a land, and what: each copy of it has the same.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    actor: Option<String>,
    workspace: WorkspaceName,
    expected: u64,
    onto: RefName,
    squash: bool,
    message: Option<String>,
}

/// A land on its way, which copies wait for.
struct Flight(Mutex<State>);

/// Where a land on its way is.
enum State {
    /// On its way: the copies that wait for it, to wake.
    Flying(Vec<Waker>),
    /// Answered.
    Answered(Box<Answer>),
    /// Gone unanswered, its caller with it.
    Gone,
}

/// What a land joining the flights is: the first, which lands, or a copy of one on its way.
pub(crate) enum Joined {
    First(Ticket),
    Copy(Wait),
}

impl Flights {
    /// Joins the flights with a land of `request` for `actor`: the first of its copies if
    /// none is on its way, else a copy of the one that is.
    pub(crate) fn join(&self, actor: Option<&str>, request: &LandRequest) -> Joined {
        let key = Key {
            actor: actor.map(str::to_owned),
            workspace: request.workspace.clone(),
            expected: request.expected,
            onto: request.onto.clone(),
            squash: request.squash,
            message: request.message.clone(),
        };
        let mut flights = self.lock();
        if let Some(first) = flights.get(&key) {
            return Joined::Copy(Wait(Arc::clone(first)));
        }
        let flight = Arc::new(Flight(Mutex::new(State::Flying(Vec::new()))));
        flights.insert(key.clone(), Arc::clone(&flight));
        drop(flights);
        Joined::First(Ticket {
            flights: self.clone(),
            key,
            flight,
        })
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<Key, Arc<Flight>>> {
        // Each change under the lock is one step: a panic leaves it whole.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Flight {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Each change under the lock is one step: a panic leaves it whole.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What the first copy of a land holds while it is on its way: answered, or dropped
/// unanswered, it ends the flight and wakes the copies that wait.
pub(crate) struct Ticket {
    flights: Flights,
    key: Key,
    flight: Arc<Flight>,
}

impl Ticket {
    /// Ends the flight with `answer`, which each copy waiting answers.
    pub(crate) fn answer(self, answer: &Answer) {
        self.end(State::Answered(Box::new(answer.clone())));
    }

    /// Ends the flight in `to`, if it is on its way, and wakes the copies that wait.
    fn end(&self, to: State) {
        let mut flights = self.flights.lock();
        if flights
            .get(&self.key)
            .is_some_and(|flight| Arc::ptr_eq(flight, &self.flight))
        {
            flights.remove(&self.key);
        }
        drop(flights);
        let mut state = self.flight.lock();
        if let State::Flying(waiting) = &mut *state {
            let waiting = std::mem::take(waiting);
            *state = to;
            drop(state);
            for copy in waiting {
                copy.wake();
            }
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.end(State::Gone);
    }
}

/// What a copy of a land on its way waits on: the first's answer, or `None` if the first
/// went away unanswered.
pub(crate) struct Wait(Arc<Flight>);

impl Future for Wait {
    type Output = Option<Answer>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.0.lock();
        match &mut *state {
            State::Flying(waiting) => {
                if !waiting.iter().any(|known| known.will_wake(cx.waker())) {
                    waiting.push(cx.waker().clone());
                }
                Poll::Pending
            }
            State::Answered(answer) => Poll::Ready(Some((**answer).clone())),
            State::Gone => Poll::Ready(None),
        }
    }
}
