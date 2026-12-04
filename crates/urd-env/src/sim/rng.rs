//! Seeded random streams.

use std::time::Duration;

/// The key-derivation context of the streams. Changing it changes every simulation.
const CONTEXT: &str = "urd-env simulation random stream v1";

/// A deterministic random stream, derived from a simulation's seed and a label.
///
/// It is the output of BLAKE3 in key-derivation mode over the seed and the label, read as an
/// endless stream. So each label has its own stream, and drawing from one never shifts
/// another: adding a host to a simulation leaves the other hosts' streams as they were. The
/// output is the same on every system and with every version of `blake3`, unlike the
/// generators of `rand`.
pub struct SimRng {
    reader: blake3::OutputReader,
}

impl SimRng {
    /// The stream for `label` under `seed`.
    pub(crate) fn derive(seed: u64, label: &str) -> Self {
        let mut hasher = blake3::Hasher::new_derive_key(CONTEXT);
        hasher.update(&seed.to_le_bytes());
        hasher.update(label.as_bytes());
        Self {
            reader: hasher.finalize_xof(),
        }
    }

    /// Fills `buf` with the next bytes of the stream.
    pub fn fill(&mut self, buf: &mut [u8]) {
        self.reader.fill(buf);
    }

    /// The next 64 bits of the stream.
    pub fn next_u64(&mut self) -> u64 {
        let mut bytes = [0; 8];
        self.fill(&mut bytes);
        u64::from_le_bytes(bytes)
    }

    /// A number in `0..bound`, every one equally likely. `0` if `bound` is `0`.
    pub fn below(&mut self, bound: u64) -> u64 {
        if bound == 0 {
            return 0;
        }
        // Reject the top of the range that `bound` doesn't divide evenly, so there is no bias.
        let zone = u64::MAX - u64::MAX % bound;
        loop {
            let x = self.next_u64();
            if x < zone {
                return x % bound;
            }
        }
    }

    /// An index in `0..len`. `0` if `len` is `0`.
    pub fn index(&mut self, len: usize) -> usize {
        // A `usize` always fits in a `u64` on the systems Urd supports, and the result is
        // below `len`.
        usize::try_from(self.below(len as u64)).unwrap_or(0)
    }

    /// `true` with probability `p`: never at `0.0` or below, always at `1.0` or above.
    pub fn chance(&mut self, p: f64) -> bool {
        if p <= 0.0 {
            return false;
        }
        if p >= 1.0 {
            return true;
        }
        // 53 random bits, as a fraction in [0, 1).
        #[allow(clippy::cast_precision_loss, reason = "53 bits fit an f64 exactly")]
        let fraction = (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
        fraction < p
    }

    /// A duration between `low` and `high`, both included, to the nanosecond.
    pub fn duration(&mut self, low: Duration, high: Duration) -> Duration {
        if high <= low {
            return low;
        }
        let span = high.saturating_sub(low).as_nanos();
        let span = u64::try_from(span).unwrap_or(u64::MAX - 1);
        low + Duration::from_nanos(self.below(span + 1))
    }
}

impl std::fmt::Debug for SimRng {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimRng").finish_non_exhaustive()
    }
}
