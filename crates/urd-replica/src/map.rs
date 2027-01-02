//! The map of the cluster: its nodes, what each may do, how much each holds, and where each
//! stands, as placement reads them.

use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU64;
use std::str::FromStr;
use std::sync::Arc;

use toml::de::{DeTable, DeValue};

/// The number of a node of the cluster: not 0, shown as 16 hexadecimal digits in lower case,
/// as the node's certificate names it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(NonZeroU64);

impl NodeId {
    /// The node numbered `number`, or `None` for 0, which numbers no node.
    pub const fn new(number: u64) -> Option<Self> {
        match NonZeroU64::new(number) {
            Some(number) => Some(Self(number)),
            None => None,
        }
    }

    /// Its number.
    pub const fn get(self) -> u64 {
        self.0.get()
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

impl FromStr for NodeId {
    type Err = MapError;

    /// Reads 16 hexadecimal digits in lower case, not all zeros.
    fn from_str(text: &str) -> Result<Self, MapError> {
        let invalid = || MapError::InvalidNode(text.to_owned());
        let lower = text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if text.len() != 16 || !lower {
            return Err(invalid());
        }
        let number = u64::from_str_radix(text, 16).map_err(|_| invalid())?;
        Self::new(number).ok_or_else(invalid)
    }
}

/// What a node may do in the cluster, as its certificate says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    /// It serves repositories to clients.
    Api,
    /// It keeps objects and records: placement puts them on it.
    Store,
    /// It keeps the metadata of repositories.
    Meta,
    /// It keeps copies of objects near their readers.
    Cache,
    /// It derives data from changesets.
    Derive,
}

impl Role {
    /// Its name, as a map file and a certificate write it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Store => "store",
            Self::Meta => "meta",
            Self::Cache => "cache",
            Self::Derive => "derive",
        }
    }
}

impl FromStr for Role {
    type Err = MapError;

    fn from_str(text: &str) -> Result<Self, MapError> {
        [
            Self::Api,
            Self::Store,
            Self::Meta,
            Self::Cache,
            Self::Derive,
        ]
        .into_iter()
        .find(|role| role.name() == text)
        .ok_or_else(|| MapError::UnknownRole(text.to_owned()))
    }
}

/// A node of the cluster, as the map gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    /// Its number.
    pub node: NodeId,
    /// What it may do. Only a node with [`Role::Store`] holds objects.
    pub roles: BTreeSet<Role>,
    /// How much it holds, in any unit, the same for every node: placement gives each store
    /// node a share of the keys in proportion. A node of capacity 0 holds nothing.
    pub capacity: u64,
    /// Where it stands: its rack, its room or its zone, whatever a failure takes down at
    /// once. Placement puts the copies of a key in distinct failure domains while there are
    /// enough.
    pub domain: String,
}

impl Member {
    /// A node that holds objects, of capacity `capacity`, in the failure domain `domain`.
    pub fn store(node: NodeId, capacity: u64, domain: impl Into<String>) -> Self {
        Self {
            node,
            roles: BTreeSet::from([Role::Store]),
            capacity,
            domain: domain.into(),
        }
    }

    /// Whether placement puts keys on it: it has the role `store`, and some capacity.
    pub fn holds(&self) -> bool {
        self.roles.contains(&Role::Store) && self.capacity > 0
    }
}

/// The map at one moment: its epoch and its members, and the maps before it whose keys
/// are still moving to their new owners.
///
/// The epoch grows with each change of the members, so that two readers can tell which of
/// their maps is newer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Map {
    /// The number of this version of the map.
    pub epoch: u64,
    /// Its nodes, each once.
    pub members: Vec<Member>,
    /// The maps before it, oldest first, whose keys may still be on their owners alone:
    /// readers ask those owners too, until every store node moved what it holds to the
    /// owners of this map. Their own `before` is empty.
    pub before: Vec<Self>,
}

impl Map {
    /// The map of `members` at `epoch`.
    ///
    /// # Errors
    ///
    /// [`MapError::TwiceNamed`] if a node is there twice.
    pub fn new(epoch: u64, members: Vec<Member>) -> Result<Self, MapError> {
        let mut seen = BTreeSet::new();
        if let Some(twice) = members.iter().find(|member| !seen.insert(member.node)) {
            return Err(MapError::TwiceNamed(twice.node));
        }
        Ok(Self {
            epoch,
            members,
            before: Vec::new(),
        })
    }

    /// The same map, with the maps `before` it whose keys are still moving, oldest first.
    #[must_use]
    pub fn with_before(self, before: Vec<Self>) -> Self {
        let before = before
            .into_iter()
            .map(|map| Self {
                before: Vec::new(),
                ..map
            })
            .collect();
        Self { before, ..self }
    }

    /// The epochs of the map and of those before it, which tell two versions apart.
    pub fn epochs(&self) -> Vec<u64> {
        let mut epochs: Vec<u64> = self.before.iter().map(|map| map.epoch).collect();
        epochs.push(self.epoch);
        epochs
    }

    /// The map a file holds, in TOML:
    ///
    /// ```toml
    /// epoch = 1
    ///
    /// [[node]]
    /// id = "0000000000000001"
    /// roles = ["store"]
    /// capacity = 100
    /// domain = "rack-a"
    /// ```
    ///
    /// A node has the role `store` unless it says otherwise, a capacity of 1, and a failure
    /// domain of its own (its number) unless it names one.
    ///
    /// # Errors
    ///
    /// [`MapError::Toml`] if the text is not such a file, and the errors of the fields.
    pub fn from_toml(text: &str) -> Result<Self, MapError> {
        let toml = |why: String| MapError::Toml(why);
        let table = DeTable::parse(text).map_err(|e| toml(e.message().to_owned()))?;
        let (mut epoch, mut members) = (None, Vec::new());
        for (name, value) in table.get_ref() {
            match (name.get_ref().as_ref(), value.get_ref()) {
                ("epoch", DeValue::Integer(n)) => {
                    let n = u64::from_str_radix(n.as_str(), n.radix());
                    epoch = Some(n.map_err(|_| toml("epoch: not a number".to_owned()))?);
                }
                ("node", DeValue::Array(nodes)) => {
                    for node in nodes {
                        let DeValue::Table(node) = node.get_ref() else {
                            return Err(toml("node: not a table".to_owned()));
                        };
                        members.push(member_of(node)?);
                    }
                }
                (name, _) => return Err(toml(format!("{name}: unknown, or not of its kind"))),
            }
        }
        Self::new(
            epoch.ok_or_else(|| toml("epoch: missing".to_owned()))?,
            members,
        )
    }

    /// The members that hold objects ([`Member::holds`]).
    pub fn stores(&self) -> impl Iterator<Item = &Member> {
        self.members.iter().filter(|member| member.holds())
    }
}

/// The source of the map: a file and a fixed map for now; the directory group later.
///
/// Placement reads [`current`](Self::current) once for each call, so that a call places all
/// its keys on one version of the map.
pub trait ClusterMap: Clone + Send + Sync + 'static {
    /// The map now.
    fn current(&self) -> Arc<Map>;
}

/// A map that never changes: read from a file, or made by a test.
#[derive(Clone, Debug)]
pub struct FixedMap(Arc<Map>);

impl FixedMap {
    /// The map `map`, for good.
    pub fn new(map: Map) -> Self {
        Self(Arc::new(map))
    }
}

impl ClusterMap for FixedMap {
    fn current(&self) -> Arc<Map> {
        self.0.clone()
    }
}

/// Why a map is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MapError {
    /// The text is not a map file.
    Toml(String),
    /// A node's number is not 16 hexadecimal digits in lower case, or is 0.
    InvalidNode(String),
    /// A role no node may have.
    UnknownRole(String),
    /// A node is in the map twice.
    TwiceNamed(NodeId),
}

impl fmt::Display for MapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Toml(why) => write!(f, "the map is not a map file: {why}"),
            Self::InvalidNode(text) => write!(
                f,
                "\"{}\" numbers no node: 16 hexadecimal digits in lower case, not all 0",
                text.escape_default()
            ),
            Self::UnknownRole(text) => write!(f, "\"{}\" is no role", text.escape_default()),
            Self::TwiceNamed(node) => write!(f, "node {node} is in the map twice"),
        }
    }
}

impl std::error::Error for MapError {}

/// The node of a map file that `table` holds.
fn member_of(table: &DeTable<'_>) -> Result<Member, MapError> {
    let toml = |why: String| MapError::Toml(why);
    let (mut node, mut roles, mut capacity, mut domain) = (None, None, 1, None);
    for (name, value) in table {
        match (name.get_ref().as_ref(), value.get_ref()) {
            ("id", DeValue::String(id)) => node = Some(id.parse::<NodeId>()?),
            ("roles", DeValue::Array(names)) => {
                let mut set = BTreeSet::new();
                for role in names {
                    let DeValue::String(role) = role.get_ref() else {
                        return Err(toml("roles: not a list of names".to_owned()));
                    };
                    set.insert(role.parse()?);
                }
                roles = Some(set);
            }
            ("capacity", DeValue::Integer(n)) => {
                let n = u64::from_str_radix(n.as_str(), n.radix());
                capacity = n.map_err(|_| toml("capacity: not a number".to_owned()))?;
            }
            ("domain", DeValue::String(name)) => domain = Some(name.to_string()),
            (name, _) => return Err(toml(format!("node.{name}: unknown, or not of its kind"))),
        }
    }
    let node = node.ok_or_else(|| toml("node.id: missing".to_owned()))?;
    Ok(Member {
        node,
        roles: roles.unwrap_or_else(|| BTreeSet::from([Role::Store])),
        capacity,
        domain: domain.unwrap_or_else(|| node.to_string()),
    })
}
