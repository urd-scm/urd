//! The calls in flight, wherever they run, and the date of every answer.
//!
//! A connection runs its calls as hyper does: those of HTTP/1.1 on the connection's task,
//! those of HTTP/2 each on a task of its own, which outlives its connection until it next
//! runs. So the connections don't tell the stop which calls still run: [`Tracked`] counts
//! each call in [`Calls`], from its start to the end of its answer's body, wherever it runs.
//! The stop waits for the count to reach zero; past its time limit it cuts every call left,
//! which ends at its next wait, its answer `unavailable` or its body broken, and waits for
//! the count again.
//!
//! Every answer also carries its `date`, read from the environment's clock: left out, hyper
//! would write the system's, which the simulation does not control, in bytes whose length
//! changes with the time.

use std::convert::Infallible;
use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::DATE;
use http::{HeaderValue, Request, Response, StatusCode};
use http_body::{Body, Frame, SizeHint};
use tokio::sync::{Notify, Semaphore};
use tower::ServiceExt as _;
use urd_env::Env;

use crate::log::LoggedBody;

/// The calls in flight of a server: see the [module documentation](self).
pub(crate) struct Calls {
    /// How many run.
    live: Mutex<usize>,
    /// Told each time the count reaches zero.
    ended: Notify,
    /// Closed at the cut, when every call ends: it never gives a permit.
    cut: Arc<Semaphore>,
}

impl Calls {
    /// No call yet.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            live: Mutex::new(0),
            ended: Notify::new(),
            cut: Arc::new(Semaphore::new(0)),
        })
    }

    fn live(&self) -> MutexGuard<'_, usize> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many calls run.
    pub(crate) fn len(&self) -> usize {
        *self.live()
    }

    /// A call that starts: counted until dropped.
    fn enter(self: &Arc<Self>) -> InCall {
        *self.live() += 1;
        InCall(Arc::clone(self))
    }

    /// Returns once no call runs.
    pub(crate) async fn ended(&self) {
        loop {
            let mut ended = pin!(self.ended.notified());
            // Registered before the look, so that no end after it is missed.
            ended.as_mut().enable();
            if *self.live() == 0 {
                return;
            }
            ended.await;
        }
    }

    /// Cuts every call that runs, and every one that starts after: each ends at its next
    /// wait.
    pub(crate) fn cut(&self) {
        self.cut.close();
    }

    /// Whether the calls are cut.
    fn is_cut(&self) -> bool {
        self.cut.is_closed()
    }

    /// Resolves once the calls are cut.
    async fn cut_now(&self) {
        // Never a permit: this returns once the semaphore is closed.
        drop(self.cut.acquire().await);
    }
}

/// A call in flight, counted until dropped.
struct InCall(Arc<Calls>);

impl Drop for InCall {
    fn drop(&mut self) {
        let mut live = self.0.live();
        *live -= 1;
        if *live == 0 {
            self.0.ended.notify_waiters();
        }
    }
}

/// The HTTP service `inner`, its every call counted in [`Calls`] and cut at their cut, its
/// every answer dated by the environment's clock.
#[derive(Clone)]
pub(crate) struct Tracked<E, S> {
    env: E,
    inner: S,
    calls: Arc<Calls>,
}

impl<E, S> Tracked<E, S> {
    pub(crate) fn new(env: E, inner: S, calls: Arc<Calls>) -> Self {
        Self { env, inner, calls }
    }
}

impl<E, S, B> tower::Service<Request<B>> for Tracked<E, S>
where
    E: Env,
    S: tower::Service<Request<B>, Response = Response<LoggedBody>, Error = Infallible>
        + Clone
        + Send
        + 'static,
    S::Future: Send,
    B: Send + 'static,
{
    type Response = Response<TrackedBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        let call = self.calls.enter();
        let (env, inner) = (self.env.clone(), self.inner.clone());
        Box::pin(async move {
            let answer = tokio::select! {
                biased;
                () = call.0.cut_now() => {
                    let mut answer = Response::new(None);
                    *answer.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                    answer
                }
                Ok(answer) = inner.oneshot(request) => answer.map(Some),
            };
            let (mut parts, inner) = answer.into_parts();
            if let Ok(date) = HeaderValue::from_str(&http_date(env.now())) {
                parts.headers.entry(DATE).or_insert(date);
            }
            Ok(Response::from_parts(parts, TrackedBody { inner, call }))
        })
    }
}

/// An answer's body, which counts its call until it ends, and breaks at the cut: at its next
/// poll, which the cut of its connection brings.
pub(crate) struct TrackedBody {
    /// `None` for the answer of a call cut, or once the body broke.
    inner: Option<LoggedBody>,
    call: InCall,
}

impl Body for TrackedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        if self.inner.is_some() && self.call.0.is_cut() {
            self.inner = None;
            return Poll::Ready(Some(Err(axum::Error::new("the server stopped"))));
        }
        match &mut self.inner {
            Some(inner) => Pin::new(inner).poll_frame(cx),
            None => Poll::Ready(None),
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.as_ref().is_none_or(Body::is_end_stream)
    }

    fn size_hint(&self) -> SizeHint {
        self.inner
            .as_ref()
            .map_or_else(|| SizeHint::with_exact(0), Body::size_hint)
    }
}

/// The names of the days of the week, from Thursday, the day of the Unix epoch.
const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];

/// The names of the months.
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

const DAY: u64 = 86_400;

/// `at`, to the second, as an HTTP date in the fixed format of RFC 9110:
/// `Sun, 06 Nov 1994 08:49:37 GMT`. A time before the Unix epoch is the epoch.
fn http_date(at: SystemTime) -> String {
    let seconds = at
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let (days, time) = (seconds / DAY, seconds % DAY);
    let (year, month, day) = civil(days);
    let weekday = WEEKDAYS[usize::try_from(days % 7).unwrap_or(0)];
    let month = MONTHS[usize::try_from(month - 1).unwrap_or(0)];
    format!(
        "{weekday}, {day:02} {month} {year:04} {:02}:{:02}:{:02} GMT",
        time / 3600,
        time / 60 % 60,
        time % 60
    )
}

/// The year, the month (1 to 12) and the day of the month of the day `days` days after
/// 1970-01-01, in the Gregorian calendar (the algorithm of Howard Hinnant's `civil_from_days`,
/// counting from the 1st of March of the year 0, so that the leap day ends each year).
fn civil(days: u64) -> (u64, u64, u64) {
    const ERA_DAYS: u64 = 146_097;
    let from_march_0 = days + 719_468;
    let era = from_march_0 / ERA_DAYS;
    let of_era = from_march_0 - era * ERA_DAYS;
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / (ERA_DAYS - 1)) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * of_year + 2) / 153;
    let day = of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    (era * 400 + year_of_era + u64::from(month <= 2), month, day)
}
