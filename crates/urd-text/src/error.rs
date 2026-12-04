//! Errors of the text functions.

use std::fmt;

use crate::{MAX_LINES, TEXT_PROBE_LEN};

/// Why files can't be cut into lines or merged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextError {
    /// A file holds more than [`MAX_LINES`] lines.
    TooManyLines,
    /// A merge needs to compare lines, and a file is binary: a NUL byte sits among its
    /// first [`TEXT_PROBE_LEN`] bytes.
    NotText,
}

impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyLines => write!(f, "a file holds more than {MAX_LINES} lines"),
            Self::NotText => write!(
                f,
                "a file is binary: a NUL byte among its first {TEXT_PROBE_LEN} bytes"
            ),
        }
    }
}

impl std::error::Error for TextError {}
