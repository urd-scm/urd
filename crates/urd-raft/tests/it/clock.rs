//! The consensus's clock, skewed: its timers wake at or after their deadlines, as the clock
//! reads them. One that woke a nanosecond early would find its deadline not reached, wait
//! for it again, and wake again at once: in the simulation, whose time moves only once
//! every task waits, it would never let time move on.

use std::time::Duration;

use openraft::{AsyncRuntime as _, Instant as _};
use urd_env::sim::SimBuilder;
use urd_raft::{Instant, Runtime, Skew};

/// Skews, fast and slow, some of them at the bounds the simulation draws from.
const SKEWS: [i32; 10] = [
    -100_000, -99_999, -33_333, -12_345, -7, 7, 12_345, 33_333, 99_999, 100_000,
];

#[test]
fn a_skewed_clock_wakes_its_timers_at_or_after_their_deadlines() {
    let mut sim = SimBuilder::new(0)
        .duration(Duration::from_secs(3600))
        .build();
    sim.client("clock", |_env| async move {
        let mut early = Vec::new();
        for ppm in SKEWS {
            let found = Skew::ppm(ppm).scope(early_wakes()).await;
            early.extend(found.into_iter().map(|(what, offset)| (ppm, what, offset)));
        }
        assert!(
            early.is_empty(),
            "timers that woke before their deadline (skew in ppm, timer, offset in ns): \
             {early:?}"
        );
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

/// The timers, with their deadline's offset from now, that woke before it: a deadline
/// whole milliseconds from now, and a few nanoseconds around it.
async fn early_wakes() -> Vec<(&'static str, u128)> {
    let mut early = Vec::new();
    for millis in 1..=40_u64 {
        // Two nanoseconds before the whole milliseconds, to two after.
        let first = Duration::from_nanos(millis * 1_000_000 - 2);
        for after in (0..5).map(|nanos| first + Duration::from_nanos(nanos)) {
            let offset = after.as_nanos();
            let deadline = Instant::now() + after;
            let _ = Runtime::timeout_at(deadline, std::future::pending::<()>()).await;
            if Instant::now() < deadline {
                early.push(("timeout_at", offset));
            }
            let deadline = Instant::now() + after;
            Runtime::sleep_until(deadline).await;
            if Instant::now() < deadline {
                early.push(("sleep_until", offset));
            }
            let start = Instant::now();
            Runtime::sleep(after).await;
            if Instant::now() < start + after {
                early.push(("sleep", offset));
            }
        }
    }
    early
}
