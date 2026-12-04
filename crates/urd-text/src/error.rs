//! Errors of the text functions.

use std::fmt;

use crate::MAX_LINES;

/// Why a file can't be cut into lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextError {
    /// A file holds more than [`MAX_LINES`] lines.
    TooManyLines,
}

impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyLines => write!(f, "a file holds more than {MAX_LINES} lines"),
        }
    }
}

impl std::error::Error for TextError {}
