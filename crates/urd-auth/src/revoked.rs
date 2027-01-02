//! The list of revoked tokens: the ids of their blocks, as a server keeps them in a file.
//!
//! The file is text: one id per line, in hexadecimal, as [`Token::ids`](crate::Token::ids)
//! gives them; empty lines and what follows a `#` are ignored, so that each id can say
//! whose token it was and why it was revoked.

use std::collections::BTreeSet;
use std::fmt;

use crate::key::digit;

/// The ids of revoked tokens' blocks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Revoked {
    ids: BTreeSet<Vec<u8>>,
}

impl Revoked {
    /// No token revoked.
    pub fn none() -> Self {
        Self::default()
    }

    /// The ids that `text` lists, as the file holds them.
    ///
    /// # Errors
    ///
    /// [`RevokedError`] for a line that is not an id, with its number.
    pub fn parse(text: &str) -> Result<Self, RevokedError> {
        let mut ids = BTreeSet::new();
        for (number, line) in text.lines().enumerate() {
            let id = line.split('#').next().unwrap_or_default().trim();
            if id.is_empty() {
                continue;
            }
            let bytes = bytes(id).map_err(|why| RevokedError {
                line: number + 1,
                why,
            })?;
            ids.insert(bytes);
        }
        Ok(Self { ids })
    }

    /// The list of the ids `ids`, as bytes.
    pub fn of(ids: impl IntoIterator<Item = Vec<u8>>) -> Self {
        Self {
            ids: ids.into_iter().collect(),
        }
    }

    /// The same list, with the id `id`, in hexadecimal.
    ///
    /// # Errors
    ///
    /// [`RevokedError`], at line 0, if `id` is not an id.
    pub fn with(mut self, id: &str) -> Result<Self, RevokedError> {
        let bytes = bytes(id.trim()).map_err(|why| RevokedError { line: 0, why })?;
        self.ids.insert(bytes);
        Ok(self)
    }

    /// How many ids it holds.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Whether it holds none.
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// The ids it holds, as bytes, in their order.
    pub fn ids(&self) -> impl Iterator<Item = &[u8]> {
        self.ids.iter().map(Vec::as_slice)
    }

    /// Whether it holds the id `id`.
    pub fn contains(&self, id: &[u8]) -> bool {
        self.ids.contains(id)
    }
}

/// The bytes that the id `hex` writes.
pub(crate) fn bytes(hex: &str) -> Result<Vec<u8>, String> {
    let digits = hex.as_bytes();
    if !digits.len().is_multiple_of(2) {
        return Err(format!("{hex:?} has an odd number of hexadecimal digits"));
    }
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[high, low]| {
            let high = digit(*high).map_err(|error| error.0)?;
            let low = digit(*low).map_err(|error| error.0)?;
            Ok(high << 4 | low)
        })
        .collect()
}

/// A line of a list of revoked tokens that is not an id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevokedError {
    /// Its number, from 1.
    pub line: usize,
    /// What is wrong with it.
    pub why: String,
}

impl fmt::Display for RevokedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.why)
    }
}

impl std::error::Error for RevokedError {}
