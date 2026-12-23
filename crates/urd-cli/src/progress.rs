//! A line of progress on standard error, for a person at a terminal: written again in place
//! every second while a long step runs, and nothing at all when standard error is not a
//! terminal.

use std::fmt::Write as _;
use std::future::Future;
use std::io;
use std::time::Duration;

/// The least time between two lines of progress.
pub const EVERY: Duration = Duration::from_secs(1);

/// A line of progress on standard error.
pub struct Line<'a> {
    err: &'a mut dyn io::Write,
    terminal: bool,
    /// The length of the line last written.
    width: usize,
    /// Whether a line was written.
    written: bool,
}

impl<'a> Line<'a> {
    /// A line on `err`, shown only if it is a terminal.
    pub fn new(err: &'a mut dyn io::Write, terminal: bool) -> Self {
        Self {
            err,
            terminal,
            width: 0,
            written: false,
        }
    }

    /// Writes `text` in place of the line.
    pub fn show(&mut self, text: &str) {
        if !self.terminal {
            return;
        }
        let pad = self.width.saturating_sub(text.len());
        self.width = text.len();
        // There is nowhere to tell that standard error failed.
        let _ = write!(self.err, "\r{text}{:pad$}", "");
        let _ = self.err.flush();
        self.written = true;
    }

    /// Ends the line, if one was written.
    pub fn end(&mut self) {
        if self.written {
            let _ = writeln!(self.err);
            let _ = self.err.flush();
            self.written = false;
            self.width = 0;
        }
    }

    /// Runs `work`, showing what `describe` says every [`EVERY`] while it runs.
    pub async fn during<T>(
        &mut self,
        work: impl Future<Output = T>,
        describe: impl Fn() -> String,
    ) -> T {
        tokio::pin!(work);
        if !self.terminal {
            return work.await;
        }
        let mut tick = tokio::time::interval(EVERY);
        // The first tick one period from now, not at once.
        tick.reset();
        loop {
            tokio::select! {
                biased;
                done = &mut work => return done,
                _ = tick.tick() => self.show(&describe()),
            }
        }
    }
}

/// `bytes` for a person: in bytes, KiB, MiB or GiB, one decimal past bytes.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["bytes", "KiB", "MiB", "GiB"];
    let mut unit = 0;
    let mut scaled = bytes;
    while scaled >= 1024 * 1024 && unit + 2 < UNITS.len() {
        scaled /= 1024;
        unit += 1;
    }
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut text = String::new();
    #[allow(clippy::cast_precision_loss, reason = "a size shown to a person")]
    let value = scaled as f64 / 1024.0;
    let _ = write!(text, "{value:.1} {}", UNITS[unit + 1]);
    text
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::sync::Notify;

    use super::*;

    #[test]
    fn a_size_is_shown_in_the_largest_unit_it_fills() {
        const KIB: u64 = 1024;
        const MIB: u64 = 1024 * KIB;
        const GIB: u64 = 1024 * MIB;
        for (bytes, shown) in [
            (0, "0 bytes"),
            (1023, "1023 bytes"),
            (KIB, "1.0 KiB"),
            (KIB + KIB / 2, "1.5 KiB"),
            (MIB - 1, "1024.0 KiB"),
            (MIB, "1.0 MiB"),
            (GIB + GIB / 2, "1.5 GiB"),
            (5 * 1024 * GIB, "5120.0 GiB"),
        ] {
            assert_eq!(size(bytes), shown, "{bytes}");
        }
    }

    #[test]
    fn a_line_is_written_in_place_and_ended_on_a_terminal_alone() {
        let mut err = Vec::new();
        let mut line = Line::new(&mut err, true);
        line.end();
        line.show("three");
        line.show("a");
        line.end();
        line.end();
        line.show("b");
        line.end();
        assert_eq!(err, b"\rthree\ra    \n\rb\n");

        let mut err = Vec::new();
        let mut line = Line::new(&mut err, false);
        line.show("three");
        line.end();
        assert_eq!(err, b"");
    }

    #[tokio::test]
    async fn a_line_tells_what_a_long_step_does_while_it_runs() {
        // The step ends once it was told once.
        let told = Notify::new();
        let calls = AtomicUsize::new(0);
        let mut err = Vec::new();
        let mut line = Line::new(&mut err, true);
        let step = told.notified();
        let describe = || {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            told.notify_one();
            format!("step {n}")
        };
        let done = tokio::time::timeout(Duration::from_secs(600), line.during(step, describe))
            .await
            .is_ok();
        assert!(done, "never told");
        line.end();
        let text = String::from_utf8(err).unwrap();
        assert!(text.starts_with("\rstep 1"), "{text:?}");
        assert!(text.ends_with('\n'), "{text:?}");

        let mut err = Vec::new();
        let mut line = Line::new(&mut err, false);
        assert_eq!(line.during(async { 7 }, || "never".to_owned()).await, 7);
        line.end();
        assert_eq!(err, b"");
    }
}
