//! Errors of the text functions.

use std::fmt;

use crate::{MAX_LINES, TEXT_PROBE_LEN};

/// Why files can't be cut into lines or merged, or a merge can't be rendered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextError {
    /// A file holds more than [`MAX_LINES`] lines.
    TooManyLines,
    /// A merge needs to compare lines, and a file is binary: a NUL byte sits among its
    /// first [`TEXT_PROBE_LEN`] bytes.
    NotText,
    /// A label for the conflict markers holds `\n` or `\r`, which would end the marker
    /// line early.
    LineBreakInLabel,
}

impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyLines => write!(f, "a file holds more than {MAX_LINES} lines"),
            Self::NotText => write!(
                f,
                "a file is binary: a NUL byte among its first {TEXT_PROBE_LEN} bytes"
            ),
            Self::LineBreakInLabel => {
                f.write_str("a label for conflict markers holds a line break")
            }
        }
    }
}

impl std::error::Error for TextError {}
