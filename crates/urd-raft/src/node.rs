//! What a group's membership says of each of its nodes: [`NodeInfo`], its cluster address
//! and its [`Roles`].
//!
//! The membership of a group maps each node's id to its `NodeInfo`; the links between
//! nodes dial the address it gives. A group made before nodes had addresses names its one
//! voter with the empty `NodeInfo` (see [`NodeInfo::is_unknown`]): its first opening by a
//! server that knows its own address writes it in, as an entry of the group's log (see
//! [`RaftMeta::open`](crate::RaftMeta::open)).

use std::fmt;

/// The roles of a node in a cluster, a set.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Roles(u8);

impl Roles {
    /// No role.
    pub const NONE: Self = Self(0);
    /// Holds a replica of the metadata's groups, and may vote in them.
    pub const META: Self = Self(1);
    /// Holds objects.
    pub const STORE: Self = Self(1 << 1);
    /// Serves the repositories' calls.
    pub const API: Self = Self(1 << 2);
    /// Derives data.
    pub const DERIVE: Self = Self(1 << 3);
    /// Caches objects.
    pub const CACHE: Self = Self(1 << 4);
    /// Every role: a server alone.
    pub const ALL: Self = Self(0b1_1111);

    /// The roles whose bits are `bits`; unknown bits are kept, so that a newer version's
    /// roles pass through this one unchanged.
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// The bits of the roles.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Whether every role of `other` is one of these.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// These roles and those of `other`.
    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl fmt::Debug for Roles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = [
            (Self::META, "meta"),
            (Self::STORE, "store"),
            (Self::API, "api"),
            (Self::DERIVE, "derive"),
            (Self::CACHE, "cache"),
        ];
        let mut set = f.debug_set();
        for (role, name) in names {
            if self.contains(role) {
                set.entry(&format_args!("{name}"));
            }
        }
        set.finish()
    }
}

/// A node of a group, as its membership names it: where the other nodes reach it, and what
/// it does. Its id is the key of the membership's map.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct NodeInfo {
    /// The address the other nodes dial, `host:port`: empty for a node that no other node
    /// reaches, as a server alone.
    pub addr: String,
    /// Its roles.
    pub roles: Roles,
}

impl NodeInfo {
    /// The node at `addr`, with `roles`.
    pub fn new(addr: impl Into<String>, roles: Roles) -> Self {
        Self {
            addr: addr.into(),
            roles,
        }
    }

    /// Whether the membership knows nothing of the node: no address and no role, as the
    /// membership of a group made before nodes had addresses names its voter.
    pub fn is_unknown(&self) -> bool {
        self.addr.is_empty() && self.roles == Roles::NONE
    }
}

impl fmt::Debug for NodeInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} {:?}", self.addr, self.roles)
    }
}

impl fmt::Display for NodeInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}
