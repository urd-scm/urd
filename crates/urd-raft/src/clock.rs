//! The clock of the consensus, and the runtime that carries it: [`Runtime`].
//!
//! The consensus measures time for its election timeouts, its heartbeats and its leader's
//! lease, always as durations on one node: never an instant of one node against another's.
//! The runtime is tokio's, with its randomness drawn from a seed (see [`crate::RaftMeta`]),
//! and its clock tokio's monotonic clock, which the simulation drives.
//!
//! # A clock that runs fast or slow
//!
//! A real node's clock drifts: it may count a second in 0.9 seconds of another's. The
//! simulation has one clock for every host, so this module lets a node's consensus count
//! time at a rate of its own ([`Skew`]), for the tasks of one host: [`Skew::scope`] runs a
//! future, and every task the consensus spawns from it, on a clock that runs that much fast
//! or slow from the moment the scope starts. An instant, a sleep and a timeout are all
//! counted on that clock. Outside any scope, as in production, the clock is tokio's,
//! unchanged, and the runtime is tokio's with seeded randomness.
//!
//! Instants of the consensus are only ever compared within one node, whose tasks all run in
//! its scope; the tasks this crate spawns itself carry the scope too ([`spawn`]).
//!
//! A timer set for an instant of a skewed clock wakes at the real instant the clock reads as
//! that instant or later, never a nanosecond before: the conversions round towards it. The
//! consensus waits for a deadline in a loop that waits again while the clock reads the
//! deadline as not yet reached; a timer that woke early would spin that loop, and in the
//! simulation, whose time moves only once every task waits, time would never move again.
//!
//! A drift bounds what a leader's lease may assume: see [`crate::LEASE_MARGIN`].

use std::fmt;
use std::future::Future;
use std::ops::{Add, AddAssign, Sub, SubAssign};
use std::time::Duration;

use openraft::AsyncRuntime;
use openraft::rt::deterministic_rng::DeterministicRng;

/// Tokio's runtime as openraft wraps it, named through the re-export of `openraft` itself,
/// so that the runtime comes with the one dependency.
#[allow(
    deprecated,
    reason = "the re-export saves a second dependency on the same crate"
)]
type Tokio = openraft::impls::TokioRuntime;

/// Tokio's runtime with seeded randomness: what [`Runtime`] delegates to.
type Seeded = DeterministicRng<Tokio>;

/// One million: rates are in parts per million.
const MILLION: i128 = 1_000_000;

tokio::task_local! {
    /// The clock of the tasks of one host, in the simulation.
    static CLOCK: Rate;
}

/// How much faster than real time a node's clock runs, in parts per million: negative for
/// slower. `Skew::ppm(100_000)` counts 1.1 seconds in each second.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Skew(i32);

impl Skew {
    /// A clock `ppm` parts per million fast (slow if negative), within ±50%.
    pub fn ppm(ppm: i32) -> Self {
        Self(ppm.clamp(-500_000, 500_000))
    }

    /// The parts per million.
    pub fn get(self) -> i32 {
        self.0
    }

    /// Runs `future`, and every task the consensus or this crate spawns from it, on a clock
    /// that runs this fast from now on.
    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        let rate = Rate {
            origin: tokio::time::Instant::now(),
            per_million: MILLION + i128::from(self.0),
        };
        CLOCK.scope(rate, future)
    }
}

/// A clock: from `origin`, `per_million` parts per million of real time.
///
/// A real instant turns into the clock's rounded down, and the clock's instant or duration
/// into real time rounded up: so a timer set for a deadline of the clock wakes at a real
/// instant that the clock reads as the deadline or later. Rounded down both ways, it could
/// wake a nanosecond before the deadline as the clock reads it, find the deadline not
/// reached, wait for it again, and wake again at once: forever, in the simulation, whose
/// time moves only once every task waits.
#[derive(Clone, Copy, Debug)]
struct Rate {
    origin: tokio::time::Instant,
    per_million: i128,
}

impl Rate {
    /// The clock's instant at the real instant `real`, rounded down.
    fn to_clock(self, real: tokio::time::Instant) -> tokio::time::Instant {
        match real.checked_duration_since(self.origin) {
            Some(elapsed) => {
                self.origin + Self::scale(elapsed, self.per_million, MILLION, Round::Down)
            }
            None => real,
        }
    }

    /// The real instant at the clock's instant `clock`, rounded up.
    fn to_real(self, clock: tokio::time::Instant) -> tokio::time::Instant {
        match clock.checked_duration_since(self.origin) {
            Some(elapsed) => {
                self.origin + Self::scale(elapsed, MILLION, self.per_million, Round::Up)
            }
            None => clock,
        }
    }

    /// The real time in which the clock counts `duration`, rounded up.
    fn real(self, duration: Duration) -> Duration {
        Self::scale(duration, MILLION, self.per_million, Round::Up)
    }

    /// `duration × times / over`, to the nanosecond, rounded as `round` says.
    fn scale(duration: Duration, times: i128, over: i128, round: Round) -> Duration {
        let nanos = i128::try_from(duration.as_nanos())
            .unwrap_or(i128::MAX)
            .saturating_mul(times);
        let scaled = match round {
            Round::Down => nanos / over,
            Round::Up => nanos.saturating_add(over - 1) / over,
        };
        Duration::from_nanos(u64::try_from(scaled.max(0)).unwrap_or(u64::MAX))
    }
}

/// Which way [`Rate::scale`] rounds.
#[derive(Clone, Copy, Debug)]
enum Round {
    Down,
    Up,
}

/// The clock of the current task, if it runs in a [`Skew::scope`].
fn rate() -> Option<Rate> {
    CLOCK.try_with(|rate| *rate).ok()
}

/// Spawns `future` as a task of tokio, in the clock's scope of the caller, if any.
pub(crate) fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match rate() {
        Some(rate) => tokio::spawn(CLOCK.scope(rate, future)),
        None => tokio::spawn(future),
    }
}

/// An instant of the consensus's clock: tokio's, or a skewed one in a [`Skew::scope`].
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Instant(tokio::time::Instant);

impl fmt::Debug for Instant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Add<Duration> for Instant {
    type Output = Self;

    fn add(self, duration: Duration) -> Self {
        Self(self.0 + duration)
    }
}

impl AddAssign<Duration> for Instant {
    fn add_assign(&mut self, duration: Duration) {
        self.0 += duration;
    }
}

impl Sub<Duration> for Instant {
    type Output = Self;

    fn sub(self, duration: Duration) -> Self {
        Self(self.0 - duration)
    }
}

impl Sub<Self> for Instant {
    type Output = Duration;

    fn sub(self, earlier: Self) -> Duration {
        self.0.saturating_duration_since(earlier.0)
    }
}

impl SubAssign<Duration> for Instant {
    fn sub_assign(&mut self, duration: Duration) {
        self.0 -= duration;
    }
}

impl openraft::Instant for Instant {
    fn now() -> Self {
        let real = tokio::time::Instant::now();
        Self(rate().map_or(real, |rate| rate.to_clock(real)))
    }

    fn checked_add(&self, duration: Duration) -> Option<Self> {
        self.0.checked_add(duration).map(Self)
    }

    fn checked_sub(&self, duration: Duration) -> Option<Self> {
        self.0.checked_sub(duration).map(Self)
    }
}

/// The real instant of the clock's instant `deadline`.
fn real_instant(deadline: Instant) -> tokio::time::Instant {
    rate().map_or(deadline.0, |rate| rate.to_real(deadline.0))
}

/// The real time in which the clock counts `duration`.
fn real_duration(duration: Duration) -> Duration {
    rate().map_or(duration, |rate| rate.real(duration))
}

/// The runtime of a group: tokio's tasks, timers and channels, with the randomness of the
/// consensus (its election timeouts) drawn from a seed, and its clock skewed in a
/// [`Skew::scope`]. See the [crate documentation](crate#the-runtime).
#[derive(Debug)]
pub struct Runtime(Seeded);

impl Runtime {
    /// Runs `future` with `seed` as the seed of the consensus's randomness: the tasks it
    /// spawns draw from it.
    pub fn scope<F: Future>(seed: u64, future: F) -> impl Future<Output = F::Output> {
        Seeded::scope(seed, future)
    }
}

impl AsyncRuntime for Runtime {
    type JoinError = <Seeded as AsyncRuntime>::JoinError;
    type JoinHandle<T: openraft::OptionalSend + 'static> = <Seeded as AsyncRuntime>::JoinHandle<T>;
    type Sleep = tokio::time::Sleep;
    type Instant = Instant;
    type TimeoutError = tokio::time::error::Elapsed;
    type Timeout<R, T: Future<Output = R> + openraft::OptionalSend> = tokio::time::Timeout<T>;
    type ThreadLocalRng = <Seeded as AsyncRuntime>::ThreadLocalRng;

    fn spawn<T>(future: T) -> Self::JoinHandle<T::Output>
    where
        T: Future + openraft::OptionalSend + 'static,
        T::Output: openraft::OptionalSend + 'static,
    {
        match rate() {
            Some(rate) => Seeded::spawn(CLOCK.scope(rate, future)),
            None => Seeded::spawn(future),
        }
    }

    fn sleep(duration: Duration) -> Self::Sleep {
        tokio::time::sleep(real_duration(duration))
    }

    fn sleep_until(deadline: Self::Instant) -> Self::Sleep {
        tokio::time::sleep_until(real_instant(deadline))
    }

    fn timeout<R, F: Future<Output = R> + openraft::OptionalSend>(
        duration: Duration,
        future: F,
    ) -> Self::Timeout<R, F> {
        tokio::time::timeout(real_duration(duration), future)
    }

    fn timeout_at<R, F: Future<Output = R> + openraft::OptionalSend>(
        deadline: Self::Instant,
        future: F,
    ) -> Self::Timeout<R, F> {
        tokio::time::timeout_at(real_instant(deadline), future)
    }

    fn is_panic(join_error: &Self::JoinError) -> bool {
        Seeded::is_panic(join_error)
    }

    fn thread_rng() -> Self::ThreadLocalRng {
        Seeded::thread_rng()
    }

    type Mpsc = <Seeded as AsyncRuntime>::Mpsc;
    type Watch = crate::watch::FairWatch;
    type Oneshot = <Seeded as AsyncRuntime>::Oneshot;
    type Mutex<T: openraft::OptionalSend + 'static> = <Seeded as AsyncRuntime>::Mutex<T>;

    fn new(threads: usize) -> Self {
        Self(Seeded::new(threads))
    }

    fn block_on<F, T>(&mut self, future: F) -> T
    where
        F: Future<Output = T>,
    {
        self.0.block_on(future)
    }
}
