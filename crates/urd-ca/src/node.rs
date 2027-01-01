//! Who a certificate names: a node, by its number, and the roles it may take.

use std::fmt;
use std::num::NonZeroU64;
use std::str::FromStr;

/// A node of a cluster: the number its data folder's file `node` holds, drawn at random
/// at its first start, never zero, never changed.
///
/// It reads and shows as hexadecimal; a certificate writes it with its 16 digits, in
/// lower case (see the [crate's documentation](crate)).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(NonZeroU64);

impl NodeId {
    /// The node numbered `n`; none for zero, which numbers no node.
    pub const fn new(n: u64) -> Option<Self> {
        match NonZeroU64::new(n) {
            Some(n) => Some(Self(n)),
            None => None,
        }
    }

    /// Its number.
    pub const fn get(self) -> u64 {
        self.0.get()
    }

    /// The node `text` names in a certificate: exactly 16 hexadecimal digits in lower case,
    /// not all zero.
    pub(crate) fn from_canonical(text: &str) -> Option<Self> {
        let canonical = text.len() == 16
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !canonical {
            return None;
        }
        u64::from_str_radix(text, 16).ok().and_then(Self::new)
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

impl fmt::Debug for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NodeId({self})")
    }
}

/// A text that names no node, no role or no set of roles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidName {
    /// What was read, cut to 64 bytes.
    pub text: String,
    /// What it should have been.
    pub why: &'static str,
}

impl InvalidName {
    fn new(text: &str, why: &'static str) -> Self {
        let mut end = text.len().min(64);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Self {
            text: text[..end].to_owned(),
            why,
        }
    }
}

impl fmt::Display for InvalidName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} is not {}", self.text, self.why)
    }
}

impl std::error::Error for InvalidName {}

impl FromStr for NodeId {
    type Err = InvalidName;

    /// 1 to 16 hexadecimal digits, not all zero, as the file `node` and the commands write
    /// a node.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let wrong = || InvalidName::new(text, "a node: 1 to 16 hexadecimal digits, not zero");
        if text.is_empty() || text.len() > 16 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(wrong());
        }
        u64::from_str_radix(text, 16)
            .ok()
            .and_then(Self::new)
            .ok_or_else(wrong)
    }
}

/// A role a node takes in a cluster: what its certificate allows it to serve.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    /// The interface of the repositories, to clients.
    Api,
    /// The objects.
    Store,
    /// The metadata, in its groups.
    Meta,
    /// A cache of objects.
    Cache,
    /// The work derived from the history: indexes, seeds.
    Derive,
}

impl Role {
    /// Every role, in the order a certificate and a list write them.
    pub const ALL: [Self; 5] = [
        Self::Api,
        Self::Store,
        Self::Meta,
        Self::Cache,
        Self::Derive,
    ];

    /// Its name, as a certificate and the commands write it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Store => "store",
            Self::Meta => "meta",
            Self::Cache => "cache",
            Self::Derive => "derive",
        }
    }

    const fn bit(self) -> u8 {
        match self {
            Self::Api => 1,
            Self::Store => 2,
            Self::Meta => 4,
            Self::Cache => 8,
            Self::Derive => 16,
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Role {
    type Err = InvalidName;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|role| role.name() == text)
            .ok_or_else(|| InvalidName::new(text, "a role: api, store, meta, cache or derive"))
    }
}

/// A set of roles.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Roles(u8);

impl Roles {
    /// No role.
    pub const NONE: Self = Self(0);

    /// Every role.
    pub const fn all() -> Self {
        let mut bits = 0;
        let mut i = 0;
        while i < Role::ALL.len() {
            bits |= Role::ALL[i].bit();
            i += 1;
        }
        Self(bits)
    }

    /// These roles and `role`.
    #[must_use]
    pub const fn with(self, role: Role) -> Self {
        Self(self.0 | role.bit())
    }

    /// Whether `role` is one of these.
    pub const fn contains(self, role: Role) -> bool {
        self.0 & role.bit() != 0
    }

    /// Whether there is none.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Whether every role of `other` is one of these.
    pub const fn covers(self, other: Self) -> bool {
        other.0 & !self.0 == 0
    }

    /// The roles, in the order of [`Role::ALL`].
    pub fn iter(self) -> impl Iterator<Item = Role> {
        Role::ALL
            .into_iter()
            .filter(move |role| self.contains(*role))
    }
}

impl FromIterator<Role> for Roles {
    fn from_iter<I: IntoIterator<Item = Role>>(roles: I) -> Self {
        roles.into_iter().fold(Self::NONE, Self::with)
    }
}

impl fmt::Display for Roles {
    /// The names, separated by commas, in the order of [`Role::ALL`]; `none` for none.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("none");
        }
        for (i, role) in self.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            f.write_str(role.name())?;
        }
        Ok(())
    }
}

impl fmt::Debug for Roles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Roles({self})")
    }
}

impl FromStr for Roles {
    type Err = InvalidName;

    /// One role or more, separated by commas, each once, such as `meta,store`.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut roles = Self::NONE;
        for name in text.split(',') {
            let role: Role = name.parse()?;
            if roles.contains(role) {
                return Err(InvalidName::new(text, "a list of roles, each named once"));
            }
            roles = roles.with(role);
        }
        Ok(roles)
    }
}
