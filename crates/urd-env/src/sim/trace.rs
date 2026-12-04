//! The trace: every event that crossed the door, in order.

use std::fmt;
use std::time::Duration;

/// What an event is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventKind {
    /// A host's software started or stopped.
    Host,
    /// A read of the wall clock.
    Clock,
    /// A draw of random bytes.
    Random,
    /// A disk operation.
    Disk,
    /// A network operation: a connection, or bytes sent or received.
    Net,
    /// A fault: a crash, a network split, a disk fault set or injected.
    Fault,
}

impl EventKind {
    /// The word for the kind in a trace line.
    pub const fn word(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Clock => "clock",
            Self::Random => "random",
            Self::Disk => "disk",
            Self::Net => "net",
            Self::Fault => "fault",
        }
    }
}

/// One event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    /// When, in simulated time since the start.
    pub at: Duration,
    /// The host it happened on, or that it happened to.
    pub host: String,
    /// What it is about.
    pub kind: EventKind,
    /// What happened, in words.
    pub detail: String,
}

/// Formats the event as one line: the time in seconds to the nanosecond, the host, the kind
/// and the detail.
impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}.{:09} {} {} {}",
            self.at.as_secs(),
            self.at.subsec_nanos(),
            self.host,
            self.kind.word(),
            self.detail
        )
    }
}

/// Every event of a simulation, in the order it happened.
///
/// Two runs are the same when their traces are equal, byte for byte: see [`Trace::to_bytes`]
/// and [`Trace::digest`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trace {
    events: Vec<Event>,
}

impl Trace {
    pub(crate) fn push(&mut self, event: Event) {
        self.events.push(event);
    }

    /// The events.
    pub fn events(&self) -> &[Event] {
        &self.events
    }

    /// The number of events.
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Whether there are no events.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// The trace as text: each event's line, followed by a newline.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.to_string().into_bytes()
    }

    /// The BLAKE3 hash of [`Trace::to_bytes`], to compare runs cheaply, even across
    /// processes.
    pub fn digest(&self) -> [u8; 32] {
        *blake3::hash(&self.to_bytes()).as_bytes()
    }

    /// The index of the first event that differs from `other`'s, or where the shorter one
    /// ends; `None` if they are equal.
    pub fn first_difference(&self, other: &Self) -> Option<usize> {
        let common = self
            .events
            .iter()
            .zip(&other.events)
            .position(|(a, b)| a != b);
        match common {
            Some(i) => Some(i),
            None if self.len() == other.len() => None,
            None => Some(self.len().min(other.len())),
        }
    }
}

/// The trace as text, one event per line.
impl fmt::Display for Trace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for event in &self.events {
            writeln!(f, "{event}")?;
        }
        Ok(())
    }
}

/// Up to `limit` bytes as hexadecimal, then their count if there are more.
pub(crate) fn short_hex(bytes: &[u8], limit: usize) -> String {
    use fmt::Write as _;
    let mut out = String::with_capacity(2 * limit.min(bytes.len()) + 8);
    for byte in bytes.iter().take(limit) {
        let _ = write!(out, "{byte:02x}");
    }
    if bytes.len() > limit {
        let _ = write!(out, "..({})", bytes.len());
    }
    out
}

/// A short fingerprint of `bytes`: the first 8 bytes of their BLAKE3 hash, in hexadecimal.
pub(crate) fn fingerprint(bytes: &[u8]) -> String {
    short_hex(&blake3::hash(bytes).as_bytes()[..8], 8)
}
