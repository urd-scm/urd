//! The repositories of a server by their permanent ids: the record of each, and the table
//! of their names that a server holds in memory.
//!
//! A repository's data lives in `repos/<id>/` of the server that holds it, its id 128
//! random bits written as 32 lowercase hexadecimal digits ([`RepoId`]), drawn when it is
//! made and never changed. Its record, in the cluster's directory (see [`crate::copies`];
//! `repos/<id>/repo.toml` in a folder of an older version, imported once), holds its id
//! again, its name, whether it is public, who made it, and when; once it was renamed or
//! deleted, its old names and when it was deleted; and the node that holds its data:
//!
//! ```toml
//! id = "5f0c6e1d2a3b4c5d6e7f8091a2b3c4d5"
//! name = "ada/web"
//! public = false
//! made_by = "forge"
//! made = 1798650000
//! old_names = ["ada/site", "web"]
//! deleted = 1798900000
//! ```
//!
//! | Key | What |
//! |---|---|
//! | `id` | its id: the name of its directory |
//! | `name` | the name its calls give ([`RepoName`]) |
//! | `public` | whether a call with no token reads it |
//! | `made_by` | the user of the token that made it; empty for one made by a command of the program, or before repositories had records |
//! | `made` | when, in seconds since 1970; 0 if unknown |
//! | `old_names` | the names it had, the newest first, at most [`MAX_OLD_NAMES`]: a call that gives one reaches it, until another repository takes that name; absent if none |
//! | `deleted` | when it was deleted, in seconds since 1970: it is in the trash, and no call reaches it but its restoring and its purge; absent if it is not |
//! | `purging` | `true` once its purge began: the start that finds it finishes the purge; absent if not |
//! | `holder` | the node of the server whose folder holds its data, in hexadecimal: in the copy the cluster's directory holds, never in a folder's file |
//!
//! **The records are the registry's table of names.** Every node serving calls holds the
//! table in memory, built from the directory and kept by its watch ([`crate::copies`]).
//! A name is taken once: each name is a key of the directory, and each making, renaming,
//! deleting, restoring and purge is one transaction conditional on the keys it read, so
//! that of two changes of one name at once, through one node or two, one fails and is
//! made again from the table read again. A folder of an older version whose records hold
//! a name twice is refused at its import.
//!
//! **Each repository of the table is in one state**, which its record and its marker say:
//!
//! | State | What says it | Calls that reach it |
//! |---|---|---|
//! | being made | the empty file `pending` in its directory, and no record | none: a start that finds it removes it ([`crate::holding`]) |
//! | live | neither `deleted` nor `purging` | every call, by its name or an old name ([`Registry::resolve`]) |
//! | in the trash | `deleted` | its restoring and its purge alone, by its name ([`Registry::trashed`]); to every other call it is not there |
//! | being purged | `purging` | none: the server that holds it finishes its purge, at a start if it was cut short ([`crate::lifecycle`]) |
//!
//! A repository in any state holds its name and its old names: no other repository takes
//! them until it is purged, but an old name a making or a renaming takes, which its record
//! drops first ([`crate::lifecycle`]).

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::io;
use std::ops::Bound;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use toml::de::{DeTable, DeValue};
use urd_env::{EntryKind, Env, Fs};

use crate::FolderError;
use crate::folder::{REPOS_DIR, io_at, read_file};
use crate::names::RepoName;
use crate::users::{quoted, seconds};

/// The record of a repository, in its directory.
pub const RECORD_FILE: &str = "repo.toml";

/// The marker of a repository being made, in its directory.
pub const PENDING_FILE: &str = "pending";

/// The largest record read: its old names, at most [`MAX_OLD_NAMES`] of at most 255 bytes,
/// take at most 2.6 KiB of it.
const MAX_RECORD_LEN: u64 = 4 << 10;

/// The most old names a record keeps: a renaming past them drops the oldest, whose calls no
/// longer reach the repository.
pub const MAX_OLD_NAMES: usize = 10;

/// The longest name of who made a repository.
const MAX_MADE_BY: usize = 256;

/// The permanent id of a repository: 128 random bits.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoId([u8; 16]);

impl RepoId {
    /// The id of these bytes.
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Its bytes.
    pub fn bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// A new id, drawn from the randomness of `env`.
    ///
    /// # Errors
    ///
    /// If `env` has no randomness to give.
    pub fn draw<E: Env>(env: &E) -> io::Result<Self> {
        let mut bytes = [0; 16];
        env.fill_random(&mut bytes)?;
        Ok(Self(bytes))
    }
}

impl fmt::Display for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RepoId({self})")
    }
}

/// Why a text is not a [`RepoId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidRepoId;

impl fmt::Display for InvalidRepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a repository's id is 32 lowercase hexadecimal digits")
    }
}

impl std::error::Error for InvalidRepoId {}

impl FromStr for RepoId {
    type Err = InvalidRepoId;

    fn from_str(text: &str) -> Result<Self, InvalidRepoId> {
        let digits = text.as_bytes();
        if digits.len() != 32 {
            return Err(InvalidRepoId);
        }
        let digit = |c: u8| match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            _ => Err(InvalidRepoId),
        };
        let mut bytes = [0; 16];
        let (pairs, _) = digits.as_chunks::<2>();
        for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
            *byte = (digit(*high)? << 4) | digit(*low)?;
        }
        Ok(Self(bytes))
    }
}

/// What the record of a repository says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// The repository's id: the name of its directory.
    pub id: RepoId,
    /// Its name.
    pub name: RepoName,
    /// Whether a call with no token reads it.
    pub public: bool,
    /// The user of the token that made it; empty if none did.
    pub made_by: String,
    /// When, in seconds since 1970.
    pub made: u64,
    /// The names it had, the newest first, at most [`MAX_OLD_NAMES`].
    pub old_names: Vec<RepoName>,
    /// When it was deleted, in seconds since 1970, if it is in the trash.
    pub deleted: Option<u64>,
    /// Whether its purge began.
    pub purging: bool,
    /// The node of the server that holds its data, in its folder; 0 in a folder's file.
    pub holder: u64,
}

impl Record {
    /// The record of a repository made now, by the time of `env`.
    pub fn new<E: Env>(env: &E, id: RepoId, name: RepoName, public: bool, by: &str) -> Self {
        Self::first(id, name, public, by, seconds(env))
    }

    /// The record of a repository that was never renamed nor deleted.
    pub fn first(id: RepoId, name: RepoName, public: bool, by: &str, made: u64) -> Self {
        Self {
            id,
            name,
            public,
            made_by: by.to_owned(),
            made,
            old_names: Vec::new(),
            deleted: None,
            purging: false,
            holder: 0,
        }
    }

    /// The record that the TOML `text` gives.
    ///
    /// # Errors
    ///
    /// What is wrong with it, naming the key.
    pub fn parse(text: &str) -> Result<Self, String> {
        let table =
            DeTable::parse(text).map_err(|error| format!("not TOML: {}", error.message()))?;
        let (mut id, mut name, mut public, mut made_by, mut made) =
            (None, None, false, String::new(), 0);
        let (mut old_names, mut deleted, mut purging, mut holder) = (Vec::new(), None, false, 0);
        for (key, value) in table.get_ref() {
            let key: &str = key.get_ref();
            match (key, value.get_ref()) {
                ("old_names", DeValue::Array(names)) => old_names = read_old_names(names)?,
                ("deleted", DeValue::Integer(integer)) => {
                    deleted = Some(
                        u64::from_str_radix(integer.as_str(), integer.radix()).map_err(|_| {
                            "deleted: must be a number of seconds since 1970".to_owned()
                        })?,
                    );
                }
                ("purging", DeValue::Boolean(on)) => purging = *on,
                ("holder", DeValue::String(text)) => {
                    holder = u64::from_str_radix(text, 16)
                        .ok()
                        .filter(|node| *node != 0)
                        .ok_or_else(|| "holder: must be a node, in hexadecimal".to_owned())?;
                }
                ("id", DeValue::String(text)) => {
                    id = Some(text.parse().map_err(|why| format!("id: {why}"))?);
                }
                ("name", DeValue::String(text)) => {
                    name =
                        Some(RepoName::new(text.as_ref()).map_err(|why| format!("name: {why}"))?);
                }
                ("public", DeValue::Boolean(on)) => public = *on,
                ("made_by", DeValue::String(by)) if by.len() <= MAX_MADE_BY => {
                    made_by = by.to_string();
                }
                ("made", DeValue::Integer(integer)) => {
                    made = u64::from_str_radix(integer.as_str(), integer.radix())
                        .map_err(|_| "made: must be a number of seconds since 1970".to_owned())?;
                }
                (
                    "id" | "name" | "public" | "made_by" | "made" | "old_names" | "deleted"
                    | "purging" | "holder",
                    _,
                ) => {
                    return Err(format!("{key}: not of its kind"));
                }
                _ => return Err(format!("{key}: unknown key")),
            }
        }
        let name: RepoName = name.ok_or("name: missing")?;
        if old_names.contains(&name) {
            return Err("old_names: holds its own name".to_owned());
        }
        Ok(Self {
            id: id.ok_or("id: missing")?,
            name,
            public,
            made_by,
            made,
            old_names,
            deleted,
            purging,
            holder,
        })
    }

    /// Its file, as TOML: the keys of a repository never renamed nor deleted alone, as
    /// before repositories were.
    pub fn to_toml(&self) -> String {
        let mut text = format!(
            "# A repository of this server. Its id, the name of its directory, never \
             changes.\nid = \"{}\"\nname = {}\npublic = {}\nmade_by = {}\nmade = {}\n",
            self.id,
            quoted(self.name.as_str()),
            self.public,
            quoted(&self.made_by),
            self.made,
        );
        if !self.old_names.is_empty() {
            let names: Vec<String> = self
                .old_names
                .iter()
                .map(|name| quoted(name.as_str()))
                .collect();
            let _ = writeln!(text, "old_names = [{}]", names.join(", "));
        }
        if let Some(deleted) = self.deleted {
            let _ = writeln!(text, "deleted = {deleted}");
        }
        if self.purging {
            text.push_str("purging = true\n");
        }
        if self.holder != 0 {
            let _ = writeln!(text, "holder = \"{:x}\"", self.holder);
        }
        text
    }

    /// Whether `name` is its name or one of its old names.
    pub fn holds(&self, name: &str) -> bool {
        self.name.as_str() == name || self.old_names.iter().any(|old| old.as_str() == name)
    }
}

/// The old names of a record, from the array `names`: each a repository's name, once, at
/// most [`MAX_OLD_NAMES`].
fn read_old_names(names: &toml::de::DeArray<'_>) -> Result<Vec<RepoName>, String> {
    if names.len() > MAX_OLD_NAMES {
        return Err(format!("old_names: at most {MAX_OLD_NAMES}"));
    }
    let mut read: Vec<RepoName> = Vec::new();
    for name in names {
        let DeValue::String(text) = name.get_ref() else {
            return Err("old_names: must be names of repositories".to_owned());
        };
        let name = RepoName::new(text.as_ref()).map_err(|why| format!("old_names: {why}"))?;
        if read.contains(&name) {
            return Err(format!("old_names: {:?} twice", name.as_str()));
        }
        read.push(name);
    }
    Ok(read)
}

/// A repository of the table: its record, and whether it is being made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Its record.
    pub record: Record,
    /// Whether it is being made: no call reaches it.
    pub pending: bool,
}

impl Entry {
    /// Whether every call reaches it: it is made, and neither in the trash nor being purged.
    pub fn is_live(&self) -> bool {
        !self.pending && self.record.deleted.is_none() && !self.record.purging
    }

    /// Whether it is in the trash, and its purge did not begin.
    pub fn is_trashed(&self) -> bool {
        !self.pending && self.record.deleted.is_some() && !self.record.purging
    }

    /// Whether a user's file may name it: it is not being purged.
    fn is_named(&self) -> bool {
        !self.record.purging
    }
}

/// What holds a name in the table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Holder {
    /// The repository of that name, in whatever state.
    Name(Arc<Entry>),
    /// The repository that had that name, of this id.
    Old(RepoId),
}

/// The table of the names of a data folder's repositories: see the [module
/// documentation](self).
#[derive(Debug, Default)]
pub struct Registry {
    table: RwLock<Table>,
    /// Moved on after each change of the table.
    version: AtomicU64,
}

/// The repositories by name, their names by id, and the repository of each old name.
#[derive(Debug, Default)]
struct Table {
    by_name: BTreeMap<String, Arc<Entry>>,
    by_id: BTreeMap<RepoId, String>,
    old: BTreeMap<String, RepoId>,
}

impl Table {
    /// The repository `id`.
    fn entry(&self, id: RepoId) -> Option<&Arc<Entry>> {
        self.by_name.get(self.by_id.get(&id)?)
    }

    /// What holds `name`: a repository's name, or an old name.
    fn holder(&self, name: &str) -> Option<Holder> {
        if let Some(entry) = self.by_name.get(name) {
            return Some(Holder::Name(Arc::clone(entry)));
        }
        self.old.get(name).map(|id| Holder::Old(*id))
    }
}

/// What a start finds in the records of a data folder: the table, and the repositories it
/// leaves out, which the start removes.
#[derive(Debug)]
pub(crate) struct Loaded {
    /// The table.
    pub(crate) registry: Registry,
    /// The repositories being made.
    pub(crate) pending: Vec<RepoId>,
    /// The repositories whose purge began.
    pub(crate) purging: Vec<RepoId>,
}

impl Registry {
    /// The table of the repositories of the data folder `dir`, as its registry holds them:
    /// from the server that holds the folder, or from the folder's directory if none does
    /// (see [`crate::admin`]). Those being purged are left out.
    ///
    /// # Errors
    ///
    /// [`FolderError`] if the folder can't be read, or the server or the directory
    /// fails.
    pub async fn load<E: Env>(env: &E, dir: &Path) -> Result<Self, FolderError> {
        crate::admin::registry(env, dir)
            .await
            .map_err(|error| match error {
                crate::CommandError::Folder(error) => error,
                error => FolderError::Invalid {
                    file: dir.to_path_buf(),
                    why: error.to_string(),
                },
            })
    }

    /// Every record of the table, in the order of the ids.
    pub fn records(&self) -> Vec<Record> {
        let table = self.read();
        table
            .by_id
            .keys()
            .filter_map(|id| table.entry(*id))
            .map(|entry| entry.record.clone())
            .collect()
    }

    /// The table of the repositories of the data folder `dir` that are made, from their
    /// records, as a folder of an older version holds them: those being purged left out,
    /// with the repositories it leaves out. What the import reads.
    pub(crate) fn load_now<F: Fs>(fs: &F, dir: &Path) -> Result<Loaded, FolderError> {
        let mut loaded = Loaded {
            registry: Self::default(),
            pending: Vec::new(),
            purging: Vec::new(),
        };
        for (id, being_made) in ids(fs, dir)? {
            if being_made {
                loaded.pending.push(id);
                continue;
            }
            let file = dir.join(REPOS_DIR).join(id.to_string()).join(RECORD_FILE);
            let record = read_record_at(fs, &file)?;
            let invalid = |why: String| FolderError::Invalid {
                file: file.clone(),
                why,
            };
            if record.id != id {
                return Err(invalid(format!(
                    "its id is {}, not the name of its directory",
                    record.id
                )));
            }
            if record.purging {
                loaded.purging.push(id);
                continue;
            }
            let table = loaded.registry.read();
            let held = std::iter::once(&record.name)
                .chain(&record.old_names)
                .find(|name| table.holder(name.as_str()).is_some());
            if let Some(name) = held {
                return Err(invalid(format!(
                    "another repository is named {:?}, or had that name, already: rename one \
                     by hand",
                    name.as_str()
                )));
            }
            drop(table);
            loaded.registry.insert(Entry {
                record,
                pending: false,
            });
        }
        Ok(loaded)
    }

    /// The table of the repositories of `records`, all made: for the tests, and the tools
    /// that read users' files away from a folder. Of two records of one name, the last
    /// holds.
    pub fn of(records: impl IntoIterator<Item = Record>) -> Self {
        let registry = Self::default();
        for record in records {
            registry.insert(Entry {
                record,
                pending: false,
            });
        }
        registry
    }

    /// The version of the table: moved on after each change.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// The repository `name`, by its name, in whatever state.
    pub fn get(&self, name: &str) -> Option<Arc<Entry>> {
        self.read().by_name.get(name).cloned()
    }

    /// The repository `name`, by its name, if it is live.
    pub fn found(&self, name: &str) -> Option<Arc<Entry>> {
        self.get(name).filter(|entry| entry.is_live())
    }

    /// The repository a call that gives the name `name` reaches: the live one of that name,
    /// or of that old name. Its record says which: the name it gives is its name now.
    pub fn resolve(&self, name: &str) -> Option<Arc<Entry>> {
        let table = self.read();
        let entry = match table.holder(name)? {
            Holder::Name(entry) => entry,
            Holder::Old(id) => Arc::clone(table.entry(id)?),
        };
        entry.is_live().then_some(entry)
    }

    /// The repository `name`, by its name, if it is in the trash: what a restoring and a
    /// purge reach.
    pub fn trashed(&self, name: &str) -> Option<Arc<Entry>> {
        self.get(name).filter(|entry| entry.is_trashed())
    }

    /// What holds the name `name`: a repository of that name, in whatever state, or one
    /// that had it.
    pub fn holder(&self, name: &str) -> Option<Holder> {
        self.read().holder(name)
    }

    /// The repository `id`, in whatever state.
    pub fn by_id(&self, id: RepoId) -> Option<Arc<Entry>> {
        self.read().entry(id).cloned()
    }

    /// The repositories in the trash, in the order of their ids.
    pub fn in_trash(&self) -> Vec<Arc<Entry>> {
        let table = self.read();
        table
            .by_id
            .keys()
            .filter_map(|id| table.entry(*id))
            .filter(|entry| entry.is_trashed())
            .cloned()
            .collect()
    }

    /// Whether the repository `name` is live and public: `name` is its name, one of its old
    /// names, or `id:` and its id.
    pub fn is_public(&self, name: &str) -> bool {
        let entry = match name.strip_prefix(urd_auth::ID_PREFIX) {
            Some(id) => id.parse().ok().and_then(|id| self.by_id(id)),
            None => self.resolve(name),
        };
        entry.is_some_and(|entry| entry.is_live() && entry.record.public)
    }

    /// Whether `user` made the repository `repo`: by `id:` and its id, a repository live or
    /// in the trash, so that its maker restores and purges it; by its name, a live one.
    pub fn made(&self, user: &str, repo: &str) -> bool {
        let entry = match repo.strip_prefix(urd_auth::ID_PREFIX) {
            Some(id) => id
                .parse()
                .ok()
                .and_then(|id| self.by_id(id))
                .filter(|entry| entry.is_live() || entry.is_trashed()),
            None => self.found(repo),
        };
        !user.is_empty() && entry.is_some_and(|entry| entry.record.made_by == user)
    }

    /// The ids of the repositories `user` made, live or in the trash, in their order.
    pub fn made_by(&self, user: &str) -> Vec<RepoId> {
        if user.is_empty() {
            return Vec::new();
        }
        let table = self.read();
        table
            .by_id
            .keys()
            .filter_map(|id| table.entry(*id))
            .filter(|entry| entry.is_live() || entry.is_trashed())
            .filter(|entry| entry.record.made_by == user)
            .map(|entry| entry.record.id)
            .collect()
    }

    /// The repositories live, or in the trash if `trashed`, in the order of their names,
    /// after `after`, that `keep` keeps: at most `limit`, and whether there are more. `keep`
    /// is called with the table free, so that it may read it, or check a token that does.
    pub fn list(
        &self,
        (after, limit): (Option<&str>, usize),
        trashed: bool,
        keep: impl Fn(&Entry) -> bool,
    ) -> (Vec<Arc<Entry>>, bool) {
        let start = after.map_or(Bound::Unbounded, |after| Bound::Excluded(after.to_owned()));
        let candidates: Vec<Arc<Entry>> = self
            .read()
            .by_name
            .range::<String, _>((start, Bound::Unbounded))
            .map(|(_, entry)| Arc::clone(entry))
            .filter(|entry| {
                if trashed {
                    entry.is_trashed()
                } else {
                    entry.is_live()
                }
            })
            .collect();
        let mut kept = candidates.into_iter().filter(|entry| keep(entry));
        let page: Vec<Arc<Entry>> = kept.by_ref().take(limit).collect();
        let more = kept.next().is_some();
        (page, more)
    }

    /// The id of the repository `name`, by its name, as a user's file may name it: in any
    /// state but being purged.
    pub fn id_of(&self, name: &str) -> Option<RepoId> {
        self.get(name)
            .filter(|entry| entry.is_named())
            .map(|entry| entry.record.id)
    }

    /// The name of the repository `id`, as a user's file may name it: in any state but
    /// being purged. A file that names one being purged reads without it, which is how its
    /// purge takes its grants away ([`crate::lifecycle`]).
    pub fn name_of(&self, id: RepoId) -> Option<String> {
        let table = self.read();
        table
            .entry(id)
            .filter(|entry| entry.is_named())
            .map(|entry| entry.record.name.as_str().to_owned())
    }

    /// The id and the name of every repository made, live or in the trash, whose purge did
    /// not begin, whose data the node `node` holds.
    pub fn held(&self, node: u64) -> Vec<(RepoId, String)> {
        let table = self.read();
        table
            .by_name
            .values()
            .filter(|entry| !entry.pending && !entry.record.purging)
            .filter(|entry| entry.record.holder == node)
            .map(|entry| (entry.record.id, entry.record.name.as_str().to_owned()))
            .collect()
    }

    /// Puts `entry` in the table, over the repository of its id if there is one, its name
    /// and its old names with it, and moves the version on. An old name of another
    /// repository that `entry` holds is that repository's no longer: the caller drops it
    /// from its record first.
    pub(crate) fn insert(&self, entry: Entry) {
        let mut table = self.table.write().unwrap_or_else(PoisonError::into_inner);
        let (id, name) = (entry.record.id, entry.record.name.as_str().to_owned());
        forget(&mut table, id);
        for old in &entry.record.old_names {
            table.old.insert(old.as_str().to_owned(), id);
        }
        table.old.remove(&name);
        table.by_id.insert(id, name.clone());
        table.by_name.insert(name, Arc::new(entry));
        drop(table);
        self.version.fetch_add(1, Ordering::Release);
    }

    /// Puts each record of `put` in the table, over the repository of its id if there is
    /// one, and takes each repository of `gone` out, in one step: a reader sees the table
    /// before or after, and the version moves on once.
    pub(crate) fn update(&self, put: Vec<Record>, gone: Vec<RepoId>) {
        if put.is_empty() && gone.is_empty() {
            return;
        }
        let mut table = self.table.write().unwrap_or_else(PoisonError::into_inner);
        for id in gone {
            forget(&mut table, id);
        }
        // Each forgotten first, so that an old name one drops and another takes in the
        // same step goes to the one that takes it.
        for record in &put {
            forget(&mut table, record.id);
        }
        for record in put {
            let (id, name) = (record.id, record.name.as_str().to_owned());
            for old in &record.old_names {
                table.old.entry(old.as_str().to_owned()).or_insert(id);
            }
            table.old.remove(&name);
            table.by_id.insert(id, name.clone());
            table.by_name.insert(
                name,
                Arc::new(Entry {
                    record,
                    pending: false,
                }),
            );
        }
        drop(table);
        self.version.fetch_add(1, Ordering::Release);
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Table> {
        self.table.read().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Takes the repository `id` out of `table`: its name, and those of its old names that are
/// still its own.
fn forget(table: &mut Table, id: RepoId) {
    let Some(name) = table.by_id.remove(&id) else {
        return;
    };
    if let Some(entry) = table.by_name.remove(&name) {
        for old in &entry.record.old_names {
            if table.old.get(old.as_str()) == Some(&id) {
                table.old.remove(old.as_str());
            }
        }
    }
}

/// The ids of the directories of `repos/` in the data folder `dir` that hold a record, and
/// whether each is being made; in the order of the ids.
pub(crate) fn ids<F: Fs>(fs: &F, dir: &Path) -> Result<Vec<(RepoId, bool)>, FolderError> {
    let repos = dir.join(REPOS_DIR);
    let entries = match fs.read_dir(&repos) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_at("list", &repos)(error)),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let Some(id) = entry
            .name
            .to_str()
            .and_then(|name| name.parse::<RepoId>().ok())
        else {
            continue;
        };
        if entry.kind != EntryKind::Dir {
            continue;
        }
        let at = repos.join(id.to_string());
        if !exists(fs, &at.join(RECORD_FILE))? {
            continue;
        }
        ids.push((id, exists(fs, &at.join(PENDING_FILE))?));
    }
    ids.sort_unstable();
    Ok(ids)
}

/// Whether the file `path` is there.
pub(crate) fn exists<F: Fs>(fs: &F, path: &Path) -> Result<bool, FolderError> {
    match fs.metadata(path) {
        Ok(_) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(io_at("look at", path)(error)),
    }
}

/// The record of a repository, from the file `file`.
pub(crate) fn read_record_at<F: Fs>(fs: &F, file: &Path) -> Result<Record, FolderError> {
    let bytes = read_file(fs, file, MAX_RECORD_LEN)
        .map_err(io_at("read", file))?
        .ok_or_else(|| io_at("read", file)(io::ErrorKind::NotFound.into()))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| FolderError::Invalid {
        file: file.to_path_buf(),
        why: "it is not UTF-8 text".to_owned(),
    })?;
    Record::parse(text).map_err(|why| FolderError::Invalid {
        file: file.to_path_buf(),
        why,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, name: &str, old: &[&str]) -> Record {
        let mut record = Record::first(
            id.parse().unwrap(),
            RepoName::new(name).unwrap(),
            false,
            "",
            0,
        );
        record.old_names = old
            .iter()
            .map(|name| RepoName::new(*name).unwrap())
            .collect();
        record
    }

    #[test]
    fn an_old_name_reaches_its_repository_until_another_takes_it() {
        let (a, b) = (
            "000000000000000000000000000000aa",
            "000000000000000000000000000000bb",
        );
        let registry = Registry::of([record(a, "web", &["site", "old"]), record(b, "docs", &[])]);
        for name in ["web", "site", "old"] {
            let found = registry.resolve(name).unwrap();
            assert_eq!(found.record.name.as_str(), "web", "{name}");
        }
        assert_eq!(
            registry.holder("site"),
            Some(Holder::Old(a.parse().unwrap()))
        );
        // Taken: its record drops it, then the other takes it.
        registry.insert(Entry {
            record: record(a, "web", &["old"]),
            pending: false,
        });
        registry.insert(Entry {
            record: record(b, "site", &["docs"]),
            pending: false,
        });
        assert_eq!(
            registry.resolve("site").unwrap().record.name.as_str(),
            "site"
        );
        assert_eq!(
            registry.resolve("docs").unwrap().record.name.as_str(),
            "site"
        );
        assert_eq!(registry.resolve("old").unwrap().record.name.as_str(), "web");
        // In the trash, it holds its names, and no call reaches it by them.
        let mut trashed = record(a, "web", &["old"]);
        trashed.deleted = Some(1);
        registry.insert(Entry {
            record: trashed,
            pending: false,
        });
        assert!(registry.resolve("web").is_none() && registry.resolve("old").is_none());
        assert!(registry.trashed("web").is_some());
        assert!(registry.holder("old").is_some() && registry.holder("web").is_some());
        assert_eq!(
            registry.made("", "web"),
            registry.made("", &format!("id:{a}"))
        );
        // Purged, its names are free.
        registry.update(Vec::new(), vec![a.parse().unwrap()]);
        assert!(registry.holder("old").is_none() && registry.holder("web").is_none());
        assert_eq!(registry.holder("docs").map(|_| ()), Some(()));
    }

    #[test]
    fn an_id_reads_as_it_is_written_and_nothing_else_reads() {
        let id: RepoId = "00ff10a0b1c2d3e4f5a6b7c8d9e0f1a2".parse().unwrap();
        assert_eq!(id.to_string(), "00ff10a0b1c2d3e4f5a6b7c8d9e0f1a2");
        for text in [
            "",
            "00ff10a0b1c2d3e4f5a6b7c8d9e0f1a",
            "00ff10a0b1c2d3e4f5a6b7c8d9e0f1a2a",
            "00FF10a0b1c2d3e4f5a6b7c8d9e0f1a2",
            "00ff10a0b1c2d3e4f5a6b7c8d9e0f1ag",
            "mono",
        ] {
            assert_eq!(text.parse::<RepoId>(), Err(InvalidRepoId), "{text}");
        }
    }

    #[test]
    fn a_record_reads_as_it_is_written() {
        let mut record = Record::first(
            "00ff10a0b1c2d3e4f5a6b7c8d9e0f1a2".parse().unwrap(),
            RepoName::new("ada/web").unwrap(),
            true,
            "for\"ge",
            1_798_650_000,
        );
        assert_eq!(Record::parse(&record.to_toml()), Ok(record.clone()));
        // A record of before renamings and the trash reads so, and is written so.
        assert!(!record.to_toml().contains("old_names"));
        assert!(!record.to_toml().contains("deleted"));
        record.old_names = vec![
            RepoName::new("ada/site").unwrap(),
            RepoName::new("web").unwrap(),
        ];
        record.deleted = Some(1_798_900_000);
        assert_eq!(Record::parse(&record.to_toml()), Ok(record.clone()));
        record.purging = true;
        assert_eq!(Record::parse(&record.to_toml()), Ok(record.clone()));
        // The longest names: 255 bytes, in components of 63.
        let longest = |first: &str| {
            let rest = "a".repeat(63);
            let first = format!("{first}{}", "a".repeat(63 - first.len()));
            RepoName::new(format!("{first}/{rest}/{rest}/{rest}")).unwrap()
        };
        record.name = longest("x");
        record.old_names = (0..MAX_OLD_NAMES)
            .map(|n| longest(&n.to_string()))
            .collect();
        let longest = record.to_toml();
        assert!(longest.len() as u64 <= MAX_RECORD_LEN, "{}", longest.len());
        assert_eq!(Record::parse(&longest), Ok(record));
        let id = "id = \"00ff10a0b1c2d3e4f5a6b7c8d9e0f1a2\"\n";
        for (text, why) in [
            (format!("{id}public = true\n"), "name: missing"),
            ("name = \"ada\"\n".to_owned(), "id: missing"),
            ("id = \"mono\"\n".to_owned(), "id: "),
            (format!("{id}name = \"Ada\"\n"), "name: "),
            (
                format!("{id}name = \"ada\"\npublic = 1\n"),
                "public: not of its kind",
            ),
            (
                format!("{id}name = \"ada\"\nowner = \"ada\"\n"),
                "owner: unknown key",
            ),
            (
                format!("{id}name = \"ada\"\nold_names = [\"ada\"]\n"),
                "old_names: holds its own name",
            ),
            (
                format!("{id}name = \"ada\"\nold_names = [\"b\", \"b\"]\n"),
                "old_names: \"b\" twice",
            ),
            (
                format!("{id}name = \"ada\"\nold_names = [\"B\"]\n"),
                "old_names: ",
            ),
            (
                format!("{id}name = \"ada\"\ndeleted = true\n"),
                "deleted: not of its kind",
            ),
        ] {
            let error = Record::parse(&text).unwrap_err();
            assert!(error.starts_with(why), "{text}: {error}");
        }
    }
}
