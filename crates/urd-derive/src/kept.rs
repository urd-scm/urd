//! What a changeset imported from git keeps outside Urd's tree: the entries of git's tree
//! that Urd's tree does not hold, and the modes git wrote otherwise than canonically. See
//! the [crate documentation](crate#what-is-kept-outside-urds-tree).

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::ops::Bound;

use urd_git::oid::Oid;
use urd_git::tree::{Entry as GitEntry, EntryKind};
use urd_types::cbor::{self, Value};
use urd_types::changeset::Changeset;
use urd_types::path::RepoPath;

/// The key of `extra` that holds the changes of the entries kept outside Urd's tree.
pub const OUTSIDE_KEY: &str = "import.git.outside";

/// The key of `extra` that holds the changes of the modes git wrote otherwise than
/// canonically.
pub const MODES_KEY: &str = "import.git.modes";

/// A path's bytes, ordered as Urd orders paths: component by component, which is the order
/// of the bytes with `/` read as 0.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct PathKey(pub(crate) Vec<u8>);

impl Ord for PathKey {
    fn cmp(&self, other: &Self) -> Ordering {
        order(&self.0, &other.0)
    }
}

impl PartialOrd for PathKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Debug for PathKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{}\"", self.0.escape_ascii())
    }
}

/// Urd's order of paths, on their bytes: `/` read as 0.
pub(crate) fn order(a: &[u8], b: &[u8]) -> Ordering {
    let key = |&b: &u8| if b == b'/' { 0 } else { b };
    a.iter().map(key).cmp(b.iter().map(key))
}

/// An entry kept outside Urd's tree: its mode as git wrote it, and its id.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Outside {
    pub(crate) mode: String,
    pub(crate) id: Oid,
}

/// What a changeset keeps outside Urd's tree, by path: the entries of git's tree that Urd's
/// tree does not hold, and the modes git wrote otherwise than canonically. See the [crate
/// documentation](crate#what-is-kept-outside-urds-tree).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Kept {
    /// The entries kept outside, by the bytes of their paths.
    pub(crate) outside: BTreeMap<PathKey, Outside>,
    /// The modes, by the bytes of their paths, which are Urd's paths.
    pub(crate) modes: BTreeMap<PathKey, String>,
}

impl Kept {
    /// Whether nothing is kept.
    pub fn is_empty(&self) -> bool {
        self.outside.is_empty() && self.modes.is_empty()
    }

    /// The entries kept outside Urd's tree, in Urd's order of their paths: the path's
    /// bytes, the mode as git wrote it, and the id.
    pub fn outside(&self) -> impl Iterator<Item = (&[u8], &str, Oid)> + '_ {
        self.outside
            .iter()
            .map(|(path, outside)| (path.0.as_slice(), outside.mode.as_str(), outside.id))
    }

    /// The modes git wrote otherwise than canonically, in Urd's order of their paths: the
    /// path, and the mode as git wrote it.
    pub fn modes(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        // Every path of the modes is text: it was read as text.
        self.modes.iter().filter_map(|(path, mode)| {
            std::str::from_utf8(&path.0)
                .ok()
                .map(|path| (path, mode.as_str()))
        })
    }

    /// What `changeset` keeps, this being what its first parent keeps (nothing for a
    /// changeset without parents): this with the changes of `changeset`'s keys applied in
    /// order. See the [crate documentation](crate#what-is-kept-outside-urds-tree).
    ///
    /// # Errors
    ///
    /// A [`KeptDamage`], the first in the order of the keys (the entries, then the modes)
    /// and of their items: a key whose value is not laid out as the rule says, or whose
    /// changes don't apply.
    pub fn after(&self, changeset: &Changeset) -> Result<Self, KeptDamage> {
        let outside = changeset.extra.get(OUTSIDE_KEY);
        let modes = changeset.extra.get(MODES_KEY);
        if outside.is_none() && modes.is_none() {
            return Ok(self.clone());
        }
        let mut next = self.clone();
        if let Some(bytes) = outside {
            let damage = |problem| KeptDamage {
                key: KeptKey::Outside,
                problem,
            };
            let changes = changes(bytes, outside_item).map_err(damage)?;
            next.apply_outside(changes).map_err(damage)?;
        }
        if let Some(bytes) = modes {
            let damage = |problem| KeptDamage {
                key: KeptKey::Modes,
                problem,
            };
            let changes = changes(bytes, mode_item).map_err(damage)?;
            next.apply_modes(changes).map_err(damage)?;
        }
        Ok(next)
    }

    /// Applies the changes of the entries kept outside, in order; then checks that no entry
    /// put is at or below another.
    fn apply_outside(
        &mut self,
        changes: Vec<(PathKey, Option<Outside>)>,
    ) -> Result<(), KeptProblem> {
        let mut puts = Vec::new();
        for (index, (path, change)) in changes.into_iter().enumerate() {
            match change {
                None => {
                    if self.outside.remove(&path).is_none() {
                        return Err(KeptProblem::NotKept(index_of(index)));
                    }
                }
                Some(outside) => {
                    self.outside.insert(path.clone(), outside);
                    puts.push((index, path));
                }
            }
        }
        // Each path comes once in the changes: an entry put is still there.
        for (index, path) in puts {
            if self.nested(&path.0) {
                return Err(KeptProblem::Nested(index_of(index)));
            }
        }
        Ok(())
    }

    /// Applies the changes of the modes, in order.
    fn apply_modes(&mut self, changes: Vec<(PathKey, Option<String>)>) -> Result<(), KeptProblem> {
        for (index, (path, change)) in changes.into_iter().enumerate() {
            match change {
                None => {
                    if self.modes.remove(&path).is_none() {
                        return Err(KeptProblem::NotKept(index_of(index)));
                    }
                }
                Some(mode) => {
                    self.modes.insert(path, mode);
                }
            }
        }
        Ok(())
    }

    /// Whether an entry kept outside is at a path above `path`, or below it.
    fn nested(&self, path: &[u8]) -> bool {
        let above = path
            .iter()
            .enumerate()
            .filter(|&(_, &b)| b == b'/')
            .any(|(at, _)| self.outside.contains_key(&PathKey(path[..at].to_vec())));
        // In Urd's order of paths, the paths below `path` come right after it.
        let after = (
            Bound::Excluded(PathKey(path.to_vec())),
            Bound::<PathKey>::Unbounded,
        );
        let below = self
            .outside
            .range(after)
            .next()
            .is_some_and(|(next, _)| is_below(&next.0, path));
        above || below
    }

    /// The bytes of what is kept: canonical CBOR, the map `{0: entries, 1: modes}`, each
    /// array left out when it is empty, each item as a change that puts it.
    pub fn to_bytes(&self) -> Vec<u8> {
        encode(&self.to_value())
    }

    /// What is kept, from the bytes [`to_bytes`](Self::to_bytes) writes; `None` for bytes it
    /// does not write.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::from_value(cbor::decode(bytes).ok()?)
    }

    /// The value [`to_bytes`](Self::to_bytes) encodes.
    pub(crate) fn to_value(&self) -> Value {
        let mut fields = Vec::new();
        if !self.outside.is_empty() {
            let items = self
                .outside
                .iter()
                .map(|(path, outside)| {
                    Value::Map(vec![
                        (0, Value::Bytes(path.0.clone())),
                        (1, Value::Text(outside.mode.clone())),
                        (2, Value::Bytes(outside.id.as_bytes().to_vec())),
                    ])
                })
                .collect();
            fields.push((0, Value::Array(items)));
        }
        if !self.modes.is_empty() {
            let items = self
                .modes
                .iter()
                .map(|(path, mode)| {
                    // Every path of the modes was read as text: nothing is replaced.
                    let path = String::from_utf8_lossy(&path.0).into_owned();
                    Value::Map(vec![(0, Value::Text(path)), (1, Value::Text(mode.clone()))])
                })
                .collect();
            fields.push((1, Value::Array(items)));
        }
        Value::Map(fields)
    }

    /// What is kept, from the value [`to_value`](Self::to_value) gives; `None` for a value it
    /// does not give.
    pub(crate) fn from_value(value: Value) -> Option<Self> {
        let Value::Map(fields) = value else {
            return None;
        };
        let mut kept = Self::default();
        for (key, value) in fields {
            let Value::Array(items) = value else {
                return None;
            };
            if items.is_empty() {
                return None;
            }
            match key {
                0 => {
                    for item in items {
                        let (path, Some(outside)) = outside_item(item)? else {
                            return None;
                        };
                        // In order, and the paths below an entry come right after it.
                        if kept
                            .outside
                            .last_key_value()
                            .is_some_and(|(last, _)| *last >= path || is_below(&path.0, &last.0))
                        {
                            return None;
                        }
                        kept.outside.insert(path, outside);
                    }
                }
                1 => {
                    for item in items {
                        let (path, Some(mode)) = mode_item(item)? else {
                            return None;
                        };
                        if kept
                            .modes
                            .last_key_value()
                            .is_some_and(|(last, _)| *last >= path)
                        {
                            return None;
                        }
                        kept.modes.insert(path, mode);
                    }
                }
                _ => return None,
            }
        }
        Some(kept)
    }
}

/// The changes of a key whose value is `bytes`, each item read by `item`, in order.
fn changes<T>(
    bytes: &[u8],
    item: impl Fn(Value) -> Option<(PathKey, Option<T>)>,
) -> Result<Vec<(PathKey, Option<T>)>, KeptProblem> {
    let items = match cbor::decode(bytes) {
        Ok(Value::Array(items)) if !items.is_empty() => items,
        _ => return Err(KeptProblem::Layout),
    };
    let mut changes: Vec<(PathKey, Option<T>)> = Vec::with_capacity(items.len());
    for (index, value) in items.into_iter().enumerate() {
        let Some((path, change)) = item(value) else {
            return Err(KeptProblem::Item(index_of(index)));
        };
        if changes.last().is_some_and(|(last, _)| *last >= path) {
            return Err(KeptProblem::Order(index_of(index)));
        }
        changes.push((path, change));
    }
    Ok(changes)
}

/// An item of the entries kept outside: its path and the entry it puts, or none for a
/// removal; `None` if it is not laid out as the rule says.
fn outside_item(item: Value) -> Option<(PathKey, Option<Outside>)> {
    let Value::Map(fields) = item else {
        return None;
    };
    let mut fields = fields.into_iter();
    let Some((0, Value::Bytes(path))) = fields.next() else {
        return None;
    };
    if !is_outside_path(&path) {
        return None;
    }
    let change = match (fields.next(), fields.next(), fields.next()) {
        (None, None, None) => None,
        (Some((1, Value::Text(mode))), Some((2, Value::Bytes(id))), None)
            if is_mode(mode.as_bytes()) =>
        {
            let id = <[u8; SHA1_LEN]>::try_from(id).ok()?;
            Some(Outside {
                mode,
                id: Oid::from_sha1(id),
            })
        }
        _ => return None,
    };
    Some((PathKey(path), change))
}

/// An item of the modes: its path and the mode it puts, or none for a removal; `None` if it
/// is not laid out as the rule says.
fn mode_item(item: Value) -> Option<(PathKey, Option<String>)> {
    let Value::Map(fields) = item else {
        return None;
    };
    let mut fields = fields.into_iter();
    let Some((0, Value::Text(path))) = fields.next() else {
        return None;
    };
    if RepoPath::new(path.as_str()).is_err() {
        return None;
    }
    let change = match (fields.next(), fields.next()) {
        (None, None) => None,
        (Some((1, Value::Text(mode))), None) if is_odd_mode(mode.as_bytes()) => Some(mode),
        _ => return None,
    };
    Some((PathKey(path.into_bytes()), change))
}

/// The length of a git id, in bytes.
const SHA1_LEN: usize = 20;

/// The place of an item, as a value says it.
fn index_of(index: usize) -> u64 {
    u64::try_from(index).unwrap_or(u64::MAX)
}

/// Whether `path` is below `above`.
pub(crate) fn is_below(path: &[u8], above: &[u8]) -> bool {
    path.len() > above.len() && path.starts_with(above) && path[above.len()] == b'/'
}

/// Whether `path` is the path of an entry of git's tree: names separated by `/`, none
/// empty, no byte 0.
pub(crate) fn is_outside_path(path: &[u8]) -> bool {
    !path.is_empty()
        && !path.contains(&0)
        && path.split(|&b| b == b'/').all(|name| !name.is_empty())
}

/// Whether `mode` is the text of a mode: one or more octal digits.
fn is_mode(mode: &[u8]) -> bool {
    !mode.is_empty() && mode.iter().all(|b| matches!(b, b'0'..=b'7'))
}

/// What the mode `mode` means, as git reads it; `None` if it is not the text of a mode, or
/// means nothing git knows.
pub(crate) fn mode_kind(mode: &[u8]) -> Option<EntryKind> {
    GitEntry::new(mode, b"", Oid::from_sha1([0; SHA1_LEN]))
        .ok()?
        .mode()
        .kind()
}

/// Whether `mode` is a mode of the modes kept: one git reads as a file, an executable
/// file, a link or a directory, and not the one git writes for it.
fn is_odd_mode(mode: &[u8]) -> bool {
    match mode_kind(mode) {
        None | Some(EntryKind::Gitlink) => false,
        Some(kind) => kind.mode() != mode,
    }
}

/// The canonical CBOR of `value`, whose maps have their keys in order and which nests three
/// deep at most, so that it always encodes.
pub(crate) fn encode(value: &Value) -> Vec<u8> {
    cbor::encode(value).unwrap_or_default()
}

/// Which key of `extra` is damaged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeptKey {
    /// [`OUTSIDE_KEY`]: the entries kept outside Urd's tree.
    Outside,
    /// [`MODES_KEY`]: the modes git wrote otherwise than canonically.
    Modes,
}

/// What is wrong with a key of `extra` that says what a changeset keeps outside Urd's tree.
/// An index is that of an item of the key's array, from 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeptProblem {
    /// The value is not canonical CBOR, or not an array, or an empty one.
    Layout,
    /// The item is not laid out as the rule says: its fields, their types, a path or a
    /// mode.
    Item(u64),
    /// The item's path does not come after the path of the item before it.
    Order(u64),
    /// The item removes a path that is not kept.
    NotKept(u64),
    /// The item puts an entry at a path below another entry kept outside, or above one.
    Nested(u64),
}

/// A key of `extra` that does not say what a changeset keeps outside Urd's tree: which key,
/// and what is wrong with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeptDamage {
    /// The key.
    pub key: KeptKey,
    /// What is wrong with it.
    pub problem: KeptProblem,
}

impl fmt::Display for KeptKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Outside => OUTSIDE_KEY,
            Self::Modes => MODES_KEY,
        })
    }
}

impl fmt::Display for KeptProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Layout => f.write_str("is not a canonical array of changes"),
            Self::Item(index) => write!(f, "has an item {index} not laid out as it must be"),
            Self::Order(index) => write!(f, "has an item {index} out of the order of paths"),
            Self::NotKept(index) => write!(f, "removes, at item {index}, a path that is not kept"),
            Self::Nested(index) => write!(
                f,
                "puts, at item {index}, an entry below another one, or above one"
            ),
        }
    }
}

impl fmt::Display for KeptDamage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` {}", self.key, self.problem)
    }
}

impl std::error::Error for KeptDamage {}
