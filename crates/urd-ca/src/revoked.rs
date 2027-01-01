//! Revoked certificates: their serials, and the nodes removed from the cluster, which every
//! handshake and every call on a link is checked against.
//!
//! The list is a file of the node's folder for now, a line for each:
//!
//! - the serial of a revoked certificate, in hexadecimal, as [`Serial`]'s `Display` writes
//!   it;
//! - `node <16 hexadecimal digits in lower case>`, a node removed from the cluster, as a
//!   certificate names it: every certificate
//!   that names it is refused, whatever its serial, so that one made for it as it was
//!   removed, or any it shows, opens nothing. A new join of the node, with a new token,
//!   takes its line away, and revokes every certificate made for it before.
//!
//! `#` starts a comment, to the end of its line. A node reads the list at its start and
//! again now and then, urdd every few seconds; the handshakes in between read the list in
//! memory ([`Revocations`]), which says when it changes, so that the links of a certificate
//! revoked since are closed.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use tokio::sync::Notify;
use tokio::sync::futures::Notified;

use crate::node::NodeId;
use crate::peer::{Peer, Serial};

/// What a new list says, before any serial.
pub const HEADER: &str = "# Revoked certificates of the cluster: the serial of a certificate per line, in \
                          hexadecimal,\n\
                          # or `node` and the number of a node removed from the cluster, whose \
                          every certificate is refused.\n\
                          # `urdd cluster remove-node` writes a node and its serials here. A \
                          server reads this file again within seconds.\n";

/// What starts the line of a node removed.
pub const NODE_LINE: &str = "node ";

/// The serials of revoked certificates, and the nodes removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Revoked {
    serials: BTreeSet<Serial>,
    nodes: BTreeSet<NodeId>,
}

/// A line of a list that holds no serial.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidList {
    /// The line, from 1.
    pub line: usize,
}

impl fmt::Display for InvalidList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "line {}: neither the serial of a certificate nor `node` and a node",
            self.line
        )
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
    /// [`InvalidList`] at the first line that holds something other than a serial, or a
    /// node, and a comment.
    pub fn parse(text: &str) -> Result<Self, InvalidList> {
        let mut list = Self::none();
        for (i, line) in text.lines().enumerate() {
            let line = line
                .split_once('#')
                .map_or(line, |(before, _)| before)
                .trim();
            if line.is_empty() {
                continue;
            }
            let invalid = || InvalidList { line: i + 1 };
            if let Some(node) = line.strip_prefix(NODE_LINE) {
                list.nodes
                    .insert(NodeId::from_canonical(node).ok_or_else(invalid)?);
            } else {
                list.serials.insert(line.parse().map_err(|_| invalid())?);
            }
        }
        Ok(list)
    }

    /// Whether `serial` is revoked.
    pub fn contains(&self, serial: &Serial) -> bool {
        self.serials.contains(serial)
    }

    /// Whether the node `node` is removed.
    pub fn contains_node(&self, node: NodeId) -> bool {
        self.nodes.contains(&node)
    }

    /// Whether the certificate `peer` read from is refused: revoked, or of a node removed.
    pub fn refuses(&self, peer: &Peer) -> bool {
        self.contains(&peer.serial) || self.contains_node(peer.node)
    }

    /// How many serials it holds.
    pub fn len(&self) -> usize {
        self.serials.len()
    }

    /// Whether it holds no serial and no node.
    pub fn is_empty(&self) -> bool {
        self.serials.is_empty() && self.nodes.is_empty()
    }

    /// The list with `serial` too; whether it was not there.
    pub fn insert(&mut self, serial: Serial) -> bool {
        self.serials.insert(serial)
    }

    /// The list with the node `node` removed too; whether it was not there.
    pub fn insert_node(&mut self, node: NodeId) -> bool {
        self.nodes.insert(node)
    }

    /// The serials, in order.
    pub fn iter(&self) -> impl Iterator<Item = &Serial> {
        self.serials.iter()
    }

    /// The nodes removed, in order.
    pub fn nodes(&self) -> impl Iterator<Item = &NodeId> {
        self.nodes.iter()
    }
}

/// The list a node's handshakes and calls read, shared: replaced whole when the file is
/// read again, so that the next handshake reads the new one, and those who wait on its
/// changes ([`Revocations::changed`]) are told.
#[derive(Clone, Debug)]
pub struct Revocations(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    list: RwLock<Revoked>,
    /// Told each time the list is replaced.
    changed: Notify,
}

impl Default for Revocations {
    fn default() -> Self {
        Self::new(Revoked::none())
    }
}

impl Revocations {
    /// The handshakes' list, `revoked` to start with.
    pub fn new(revoked: Revoked) -> Self {
        Self(Arc::new(Shared {
            list: RwLock::new(revoked),
            changed: Notify::new(),
        }))
    }

    /// Replaces the list with `revoked`, and tells those who wait on its changes.
    pub fn replace(&self, revoked: Revoked) {
        *self.0.list.write().unwrap_or_else(PoisonError::into_inner) = revoked;
        self.0.changed.notify_waiters();
    }

    /// Done at the next replacement of the list: a link looks then whether its certificate
    /// is refused now. It waits from when it is enabled ([`Notified::enable`]) or first
    /// polled, so a waiter enables it, then looks at the list, then waits, and misses no
    /// change between.
    pub fn changed(&self) -> Notified<'_> {
        self.0.changed.notified()
    }

    /// Whether `serial` is revoked now.
    pub fn contains(&self, serial: &Serial) -> bool {
        self.read().contains(serial)
    }

    /// Whether the certificate `peer` read from is refused now: revoked, or of a node
    /// removed.
    pub fn refuses(&self, peer: &Peer) -> bool {
        self.read().refuses(peer)
    }

    /// The list now.
    pub fn get(&self) -> Revoked {
        self.read().clone()
    }

    /// How many serials the list holds now.
    pub fn len(&self) -> usize {
        self.read().len()
    }

    /// Whether the list holds no serial and no node now.
    pub fn is_empty(&self) -> bool {
        self.read().is_empty()
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Revoked> {
        self.0.list.read().unwrap_or_else(PoisonError::into_inner)
    }
}
