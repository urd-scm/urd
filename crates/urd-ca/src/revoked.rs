//! Revoked certificates: their serials, which every handshake is checked against.
//!
//! The list is a file of the node's folder for now, a serial per line in hexadecimal, as
//! [`Serial`]'s `Display` writes it; `#` starts a comment, to the end of its line. A node
//! reads it at its start and again now and then, urdd every few seconds; the handshakes in
//! between read the list in memory ([`Revocations`]).

use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use crate::peer::Serial;

/// What a new list says, before any serial.
pub const HEADER: &str = "# Revoked certificates of the cluster: the serial of a certificate per line, in \
                          hexadecimal.\n\
                          # `urdd cluster remove-node` writes the serials of a node here. A server \
                          reads this file again within seconds.\n";

/// The serials of revoked certificates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Revoked(BTreeSet<Serial>);

/// A line of a list that holds no serial.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidList {
    /// The line, from 1.
    pub line: usize,
}

impl fmt::Display for InvalidList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: not the serial of a certificate", self.line)
    }
}

impl std::error::Error for InvalidList {}

impl Revoked {
    /// No serial.
    pub fn none() -> Self {
        Self::default()
    }

    /// The list of the text `text`.
    ///
    /// # Errors
    ///
    /// [`InvalidList`] at the first line that holds something other than a serial and a
    /// comment.
    pub fn parse(text: &str) -> Result<Self, InvalidList> {
        let mut serials = BTreeSet::new();
        for (i, line) in text.lines().enumerate() {
            let line = line
                .split_once('#')
                .map_or(line, |(before, _)| before)
                .trim();
            if line.is_empty() {
                continue;
            }
            let serial = line.parse().map_err(|_| InvalidList { line: i + 1 })?;
            serials.insert(serial);
        }
        Ok(Self(serials))
    }

    /// Whether `serial` is revoked.
    pub fn contains(&self, serial: &Serial) -> bool {
        self.0.contains(serial)
    }

    /// How many serials it holds.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether it holds none.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The list with `serial` too.
    pub fn insert(&mut self, serial: Serial) -> bool {
        self.0.insert(serial)
    }

    /// The serials, in order.
    pub fn iter(&self) -> impl Iterator<Item = &Serial> {
        self.0.iter()
    }
}

/// The list a node's handshakes read, shared: replaced whole when the file is read again,
/// so that the next handshake reads the new one.
#[derive(Clone, Debug, Default)]
pub struct Revocations(Arc<RwLock<Revoked>>);

impl Revocations {
    /// The handshakes' list, `revoked` to start with.
    pub fn new(revoked: Revoked) -> Self {
        Self(Arc::new(RwLock::new(revoked)))
    }

    /// Replaces the list with `revoked`.
    pub fn replace(&self, revoked: Revoked) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = revoked;
    }

    /// Whether `serial` is revoked now.
    pub fn contains(&self, serial: &Serial) -> bool {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(serial)
    }

    /// How many serials the list holds now.
    pub fn len(&self) -> usize {
        self.0.read().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Whether the list holds none now.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
