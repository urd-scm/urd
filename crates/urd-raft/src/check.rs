//! A checker of linearizability (feature `sim`): whether a history of calls on registers
//! could have happened one call at a time, each at an instant between its invocation and
//! its answer.
//!
//! # The model
//!
//! Each key of the store is a register with compare-and-set: a read sees its value, a write
//! sets it, a conditional write sets it if it holds what the condition names. The store's
//! conditions name a version, and the simulation writes a value of its own each time, so
//! that a condition on the version of a value read is a condition on that value.
//! Linearizability is local: a history is linearizable if the calls on each register are,
//! so each is checked alone.
//!
//! # The search
//!
//! The search of Wing and Gong, with Lowe's memo of the states already tried. The calls'
//! invocations and answers are put in one list in the order of their times, an invocation
//! before an answer at the same instant (calls that touch overlap). The search walks it:
//!
//! - at an invocation, it tries to place the call next: if the model allows it from the
//!   current state, the call and its answer leave the list, the previous state is pushed
//!   on a stack, and the walk starts again at the head;
//! - at an answer, some call that ended there was not placed, and every later order is
//!   wrong: the search takes back the last call placed, puts it back in the list, and
//!   tries the invocation after it.
//!
//! The history is linearizable once every answered call is placed, and not once nothing is
//! left to take back. The memo holds each set of calls placed with the state they left: a
//! placement that reaches a pair already tried is skipped, since it leads where that one
//! did.
//!
//! A call whose answer never came has no answer in the list: it may be placed at any point
//! after its invocation, or never (a conditional write that failed changes nothing, so one
//! whose answer was lost is placed only as a success). A read whose answer was lost is left
//! out.
//!
//! The search is exponential in the calls that overlap: it gives up after
//! [`MAX_STEPS`] steps on one register, and says so ([`Verdict::TooHard`]).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// The most steps the search takes on one register before it gives up.
pub const MAX_STEPS: u64 = 20_000_000;

/// A value of a register. Each write of a history writes a value of its own, so that a value
/// read names the write it came from.
pub type Value = u64;

/// What a call did to one register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// Read the register: it held `Some(value)`, or nothing.
    Read(Option<Value>),
    /// Wrote the value, whatever the register held.
    Write(Value),
    /// Wrote `new` if the register held `expected` (`None`: nothing); `done` says whether it
    /// did.
    Cas {
        /// What the register had to hold.
        expected: Option<Value>,
        /// What it then holds.
        new: Value,
        /// Whether the register held `expected`, and so now holds `new`.
        done: bool,
    },
}

/// A call of a history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Call {
    /// The register.
    pub key: u64,
    /// What the call did.
    pub op: Op,
    /// When it was invoked.
    pub invoked: Duration,
    /// When its answer came; `None` if none came: it may have taken effect at any instant
    /// after its invocation, or never. A write whose answer was lost is such a call; a
    /// read whose answer was lost tells nothing, and is left out.
    pub answered: Option<Duration>,
}

/// What the checker says of a history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The history is linearizable.
    Linearizable,
    /// It is not: no order of the calls on the register `key` explains what they saw.
    NotLinearizable {
        /// The register.
        key: u64,
        /// Its calls, in the order they were invoked.
        calls: Vec<Call>,
    },
    /// The search gave up: the calls on the register `key` overlap too much to be checked
    /// within the checker's bound.
    TooHard {
        /// The register.
        key: u64,
    },
}

/// Whether `calls` is linearizable, each register starting with nothing.
pub fn check(calls: &[Call]) -> Verdict {
    let mut registers: BTreeMap<u64, Vec<Call>> = BTreeMap::new();
    for call in calls {
        // A read whose answer was lost tells nothing.
        if call.answered.is_none() && matches!(call.op, Op::Read(_)) {
            continue;
        }
        registers.entry(call.key).or_default().push(*call);
    }
    for (key, mut calls) in registers {
        calls.sort_by_key(|call| (call.invoked, call.answered));
        match Search::new(&calls).run() {
            Some(true) => {}
            Some(false) => return Verdict::NotLinearizable { key, calls },
            None => return Verdict::TooHard { key },
        }
    }
    Verdict::Linearizable
}

/// The state a call leaves the register in, from `state`, if the model allows the call
/// there: `known` says whether its answer came.
#[expect(
    clippy::option_option,
    reason = "the register's state is an option (no value yet), and a call may be refused"
)]
fn step(op: Op, known: bool, state: Option<Value>) -> Option<Option<Value>> {
    match op {
        Op::Read(value) => (value == state).then_some(state),
        Op::Write(value) => Some(Some(value)),
        // Lost: placed only as a success, since a failure changes nothing.
        Op::Cas { expected, new, .. } if !known => (expected == state).then_some(Some(new)),
        Op::Cas {
            expected,
            new,
            done: true,
        } => (expected == state).then_some(Some(new)),
        Op::Cas {
            expected,
            done: false,
            ..
        } => (expected != state).then_some(state),
    }
}

/// An invocation or an answer in the search's list.
#[derive(Clone, Copy)]
enum Event {
    Invoke(usize),
    Answer(usize),
}

/// The list of events, doubly linked so that a call can leave it and come back where it
/// was: slot 0 is the head, the events are slots `1..`.
struct List {
    events: Vec<Event>,
    next: Vec<usize>,
    prev: Vec<usize>,
    /// The slots of each call's invocation and answer.
    slots: Vec<(usize, Option<usize>)>,
}

/// No slot: the end of the list.
const END: usize = usize::MAX;

impl List {
    fn new(calls: &[Call]) -> Self {
        // An invocation before an answer at the same instant: calls that touch overlap.
        let mut timed: Vec<(Duration, u8, Event)> = Vec::with_capacity(calls.len() * 2);
        for (i, call) in calls.iter().enumerate() {
            timed.push((call.invoked, 0, Event::Invoke(i)));
            if let Some(answered) = call.answered {
                timed.push((answered, 1, Event::Answer(i)));
            }
        }
        timed.sort_by_key(|&(time, order, event)| {
            let i = match event {
                Event::Invoke(i) | Event::Answer(i) => i,
            };
            (time, order, i)
        });
        let count = timed.len();
        let mut list = Self {
            events: Vec::with_capacity(count + 1),
            next: (1..=count + 1).collect(),
            prev: Vec::with_capacity(count + 1),
            slots: vec![(END, None); calls.len()],
        };
        list.next[count] = END;
        list.events.push(Event::Invoke(usize::MAX));
        list.prev.push(END);
        for (slot, (_, _, event)) in timed.into_iter().enumerate() {
            let slot = slot + 1;
            match event {
                Event::Invoke(i) => list.slots[i].0 = slot,
                Event::Answer(i) => list.slots[i].1 = Some(slot),
            }
            list.events.push(event);
            list.prev.push(slot - 1);
        }
        list
    }

    fn unlink(&mut self, slot: usize) {
        let (prev, next) = (self.prev[slot], self.next[slot]);
        self.next[prev] = next;
        if next != END {
            self.prev[next] = prev;
        }
    }

    /// Puts `slot` back where it was: the inverse of the last [`List::unlink`] of it, in
    /// the reverse order of the unlinks.
    fn relink(&mut self, slot: usize) {
        let (prev, next) = (self.prev[slot], self.next[slot]);
        self.next[prev] = slot;
        if next != END {
            self.prev[next] = slot;
        }
    }

    /// Takes call `i` out of the list: its answer, then its invocation.
    fn lift(&mut self, i: usize) {
        let (invoke, answer) = self.slots[i];
        if let Some(answer) = answer {
            self.unlink(answer);
        }
        self.unlink(invoke);
    }

    /// Puts call `i` back: its invocation, then its answer.
    fn unlift(&mut self, i: usize) {
        let (invoke, answer) = self.slots[i];
        self.relink(invoke);
        if let Some(answer) = answer {
            self.relink(answer);
        }
    }
}

/// The search over the calls of one register.
struct Search<'a> {
    calls: &'a [Call],
    list: List,
    /// The calls placed.
    placed: Vec<u64>,
    /// The sets of calls placed, with the state they left, already tried.
    tried: BTreeSet<(Vec<u64>, Option<Value>)>,
    /// The answered calls not placed yet.
    left: usize,
}

impl<'a> Search<'a> {
    fn new(calls: &'a [Call]) -> Self {
        Self {
            calls,
            list: List::new(calls),
            placed: vec![0; calls.len().div_ceil(64)],
            tried: BTreeSet::new(),
            left: calls.iter().filter(|call| call.answered.is_some()).count(),
        }
    }

    fn flip(&mut self, i: usize) {
        self.placed[i / 64] ^= 1 << (i % 64);
    }

    /// Whether the calls are linearizable: `None` if the search gave up.
    fn run(mut self) -> Option<bool> {
        let mut stack: Vec<(usize, Option<Value>)> = Vec::new();
        let mut state = None;
        let mut slot = self.list.next[0];
        let mut steps = 0u64;
        while self.left > 0 {
            steps += 1;
            if steps > MAX_STEPS {
                return None;
            }
            // Past the end with answered calls left: their answers come before, so this
            // only follows a backtrack past every invocation; take back one more.
            let event = (slot != END).then(|| self.list.events[slot]);
            if let Some(Event::Invoke(i)) = event {
                let call = &self.calls[i];
                if let Some(next) = step(call.op, call.answered.is_some(), state) {
                    self.flip(i);
                    if self.tried.insert((self.placed.clone(), next)) {
                        stack.push((i, state));
                        state = next;
                        self.list.lift(i);
                        self.left -= usize::from(call.answered.is_some());
                        slot = self.list.next[0];
                        continue;
                    }
                    self.flip(i);
                }
                slot = self.list.next[slot];
                continue;
            }
            // An answer of a call not placed, or the end: take back the last placement, if
            // any is left.
            let Some((i, before)) = stack.pop() else {
                return Some(false);
            };
            self.list.unlift(i);
            self.flip(i);
            self.left += usize::from(self.calls[i].answered.is_some());
            state = before;
            slot = self.list.next[self.list.slots[i].0];
        }
        Some(true)
    }
}
