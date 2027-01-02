//! A token bucket of our own, for the background work of a node: the pulls of its rounds
//! and the reads of its scrubber, in bytes and in objects per second, so that they leave
//! the foreground's reads and writes their latency.
//!
//! Each of the two measures fills at its rate, up to a second's worth, and a task takes what
//! it spends: objects before the work, as they are known then, and bytes after it, once the
//! frames came, as their size is known only then. A take that finds too little waits until
//! enough has come in, on the runtime's clock, so that a simulation runs it in its own time.
//! Bytes taken after the work may leave the bucket in debt: the next take waits it out.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

/// A bucket of bytes and objects: see the [module documentation](self).
#[derive(Debug)]
pub(crate) struct Bucket {
    bytes_per_second: u64,
    objects_per_second: u64,
    state: Mutex<Level>,
}

/// What the bucket holds, as of `at`: may be below zero, a debt.
#[derive(Debug)]
struct Level {
    bytes: f64,
    objects: f64,
    at: Option<Instant>,
}

impl Bucket {
    /// A bucket that fills at `bytes_per_second` and `objects_per_second`, full at first.
    /// A rate of 0 does not limit.
    pub(crate) fn new(bytes_per_second: u64, objects_per_second: u64) -> Self {
        Self {
            bytes_per_second,
            objects_per_second,
            state: Mutex::new(Level {
                bytes: rate(bytes_per_second),
                objects: rate(objects_per_second),
                at: None,
            }),
        }
    }

    /// Takes `objects` objects and `bytes` bytes, once the bucket holds them: waits until
    /// then.
    pub(crate) async fn take(&self, objects: u64, bytes: u64) {
        loop {
            let wait = self.try_take(objects, bytes);
            if wait.is_zero() {
                return;
            }
            tokio::time::sleep(wait).await;
        }
    }

    /// Takes `bytes` bytes at once, into debt if need be: for bytes spent already.
    pub(crate) fn spend(&self, bytes: u64) {
        let mut level = self.level();
        level.bytes -= as_f64(bytes);
    }

    /// Takes `objects` and `bytes` if the bucket holds them, and says zero; else takes
    /// nothing, and says how long until it will.
    fn try_take(&self, objects: u64, bytes: u64) -> Duration {
        let mut level = self.level();
        let need = |have: f64, want: u64, rate_per_s: u64| -> f64 {
            if rate_per_s == 0 {
                return 0.0;
            }
            // A take larger than a second's worth waits for a full bucket, not forever.
            let want = as_f64(want).min(rate(rate_per_s));
            ((want - have) / rate(rate_per_s)).max(0.0)
        };
        let wait = need(level.bytes, bytes, self.bytes_per_second).max(need(
            level.objects,
            objects,
            self.objects_per_second,
        ));
        if wait > 0.0 {
            return Duration::from_secs_f64(wait).max(Duration::from_millis(1));
        }
        if self.bytes_per_second > 0 {
            level.bytes -= as_f64(bytes);
        }
        if self.objects_per_second > 0 {
            level.objects -= as_f64(objects);
        }
        Duration::ZERO
    }

    /// The level now, filled for the time passed since it was last read.
    fn level(&self) -> std::sync::MutexGuard<'_, Level> {
        let mut level = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if let Some(at) = level.at {
            let passed = now.saturating_duration_since(at).as_secs_f64();
            level.bytes = (level.bytes + passed * rate(self.bytes_per_second))
                .min(rate(self.bytes_per_second));
            level.objects = (level.objects + passed * rate(self.objects_per_second))
                .min(rate(self.objects_per_second));
        }
        level.at = Some(now);
        level
    }
}

/// A rate, as a number to compute with.
fn rate(per_second: u64) -> f64 {
    as_f64(per_second)
}

#[allow(clippy::cast_precision_loss, reason = "rates and sizes far below 2^52")]
fn as_f64(n: u64) -> f64 {
    n as f64
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn a_bucket_gives_its_rate_and_no_more() {
        let mut sim = urd_env::sim::SimBuilder::new(1)
            .duration(Duration::from_secs(600))
            .build();
        let took: Rc<RefCell<Vec<Duration>>> = Rc::default();
        let kept = took.clone();
        sim.client("bucket", move |_env| async move {
            let bucket = Bucket::new(1000, 10);
            let start = Instant::now();
            // A second's worth at once, then as fast as it fills: 30 objects take 2 s more.
            for _ in 0..30 {
                bucket.take(1, 10).await;
            }
            kept.borrow_mut().push(start.elapsed());
            // Bytes spent after the work leave a debt the next take waits out.
            bucket.spend(3000);
            let before = Instant::now();
            bucket.take(0, 1).await;
            kept.borrow_mut().push(before.elapsed());
            Ok(())
        })
        .unwrap();
        sim.run().unwrap();
        let took = took.borrow();
        assert!(took[0] >= Duration::from_millis(1990), "{took:?}");
        assert!(took[0] <= Duration::from_millis(2100), "{took:?}");
        assert!(took[1] >= Duration::from_secs(2), "{took:?}");
    }
}
