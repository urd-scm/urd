//! Trees: the contents of a directory.
//!
//! Trees are derived from changesets, never part of them, but they are objects clients fetch,
//! so their format is fixed here. A tree is **history-independent**: the same directory
//! contents always give the same [`TreeId`], however they were reached.
//! That is what makes equal subtrees cheap to skip in diffs and status, and lets caches share
//! them.
//!
//! Entries carry what a virtual filesystem needs to answer `stat` and plan fetches without
//! loading anything else: a file's size, and a directory's [`Rollup`].
//!
//! # Encoding
//!
//! A map {0: list of entries, sorted by name}, the list omitted when empty. An entry is a list:
//!
//! | Entry               | Encoding                                       |
//! |---------------------|------------------------------------------------|
//! | regular file        | `[name, 0, content id, size]`                  |
//! | executable file     | `[name, 1, content id, size]`                  |
//! | symlink             | `[name, 2, content id, size]`                  |
//! | directory           | `[name, 3, tree id, files, dirs, bytes]`       |
//!
//! Very large directories will be split into shards; until then, a tree is one object.

use std::collections::BTreeMap;

use crate::cbor::Value;
use crate::changeset::FileKind;
use crate::id::{ContentId, TreeId, TreeKind};
use crate::object::{self, Object, ObjectError, ObjectType};
use crate::path::Name;
use crate::schema::{self, MapBuilder, MapReader};

/// The contents of a directory, by name. See the [module documentation](self).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tree {
    /// The entries, sorted by name (bytewise).
    pub entries: BTreeMap<Name, Entry>,
}

/// An entry of a tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Entry {
    /// A file.
    File {
        /// The file's contents.
        content: ContentId,
        /// The size of the contents in bytes.
        size: u64,
        /// What kind of file it is.
        kind: FileKind,
    },
    /// A subdirectory.
    Dir {
        /// Its tree.
        tree: TreeId,
        /// Totals over everything inside it.
        rollup: Rollup,
    },
}

/// Totals over everything inside a directory, at any depth.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rollup {
    /// The number of files.
    pub files: u64,
    /// The number of directories, not counting the directory itself.
    pub dirs: u64,
    /// The total size of the files, in bytes.
    pub bytes: u64,
}

impl Tree {
    /// The entry called `name`, if any.
    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.entries.get(name)
    }

    /// The totals over this tree, computed from its entries: what a directory entry
    /// pointing to it must carry.
    ///
    /// The sums saturate at `u64::MAX` rather than overflow, since entries come from
    /// untrusted objects.
    pub fn rollup(&self) -> Rollup {
        self.entries
            .values()
            .fold(Rollup::default(), |total, entry| match *entry {
                Entry::File { size, .. } => Rollup {
                    files: total.files.saturating_add(1),
                    dirs: total.dirs,
                    bytes: total.bytes.saturating_add(size),
                },
                Entry::Dir { rollup, .. } => Rollup {
                    files: total.files.saturating_add(rollup.files),
                    dirs: total.dirs.saturating_add(1).saturating_add(rollup.dirs),
                    bytes: total.bytes.saturating_add(rollup.bytes),
                },
            })
    }

    fn value(&self) -> Value {
        let entries = self
            .entries
            .iter()
            .map(|(name, entry)| entry_value(name, entry));
        MapBuilder::new().list(ENTRIES, entries.collect()).build()
    }

    fn from_value(value: Value) -> Result<Self, ObjectError> {
        let mut map = MapReader::new(value, "tree")?;
        // Unsorted or repeated names read fine here, and fail the re-encoding check.
        let entries = map.list(ENTRIES, "tree entries", entry_from_value)?;
        map.finish()?;
        Ok(Self {
            entries: entries.into_iter().collect(),
        })
    }
}

impl Object for Tree {
    const TYPE: ObjectType = ObjectType::Tree;
    type Kind = TreeKind;

    fn to_bytes(&self) -> Vec<u8> {
        object::encode(Self::TYPE, &self.value())
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, ObjectError> {
        object::decode(bytes, Self::from_value)
    }
}

const ENTRIES: u64 = 0;

/// The entry type of a directory; file kinds use their own codes, 0 to 2.
const DIR: u64 = 3;

fn entry_value(name: &Name, entry: &Entry) -> Value {
    let name = Value::Text(name.as_str().to_owned());
    match *entry {
        Entry::File {
            content,
            size,
            kind,
        } => Value::Array(vec![
            name,
            Value::Unsigned(kind.code()),
            schema::hash_value(content.hash()),
            Value::Unsigned(size),
        ]),
        Entry::Dir { tree, rollup } => Value::Array(vec![
            name,
            Value::Unsigned(DIR),
            schema::hash_value(tree.hash()),
            Value::Unsigned(rollup.files),
            Value::Unsigned(rollup.dirs),
            Value::Unsigned(rollup.bytes),
        ]),
    }
}

fn entry_from_value(value: Value) -> Result<(Name, Entry), ObjectError> {
    const WHAT: &str = "tree entry";
    let mut items = schema::array(value, WHAT)?.into_iter();
    let (Some(name), Some(code)) = (items.next(), items.next()) else {
        return Err(ObjectError::Malformed(WHAT));
    };
    let name = Name::new(schema::text(name, "tree entry name")?)?;
    let code = schema::unsigned(&code, "tree entry type")?;
    let rest: Vec<Value> = items.collect();

    let entry = if code == DIR {
        let [tree, files, dirs, bytes] =
            rest.try_into().map_err(|_| ObjectError::Malformed(WHAT))?;
        Entry::Dir {
            tree: TreeId::from_hash(schema::hash(tree, "tree entry id")?),
            rollup: Rollup {
                files: schema::unsigned(&files, "rollup")?,
                dirs: schema::unsigned(&dirs, "rollup")?,
                bytes: schema::unsigned(&bytes, "rollup")?,
            },
        }
    } else {
        let kind = FileKind::from_code(code).ok_or(ObjectError::Malformed("tree entry type"))?;
        let [content, size] = rest.try_into().map_err(|_| ObjectError::Malformed(WHAT))?;
        Entry::File {
            content: ContentId::from_hash(schema::hash(content, "tree entry id")?),
            size: schema::unsigned(&size, "file size")?,
            kind,
        }
    };
    Ok((name, entry))
}
