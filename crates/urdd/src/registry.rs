//! The repositories of a data folder by their permanent ids: the record of each, and the
//! table of their names that a server holds in memory.
//!
//! A repository lives in `repos/<id>/`, its id 128 random bits written as 32 lowercase
//! hexadecimal digits ([`RepoId`]), drawn when it is made and never changed. Its record,
//! `repos/<id>/repo.toml`, holds its id again, its name, whether it is public, who made
//! it, and when:
//!
//! ```toml
//! id = "5f0c6e1d2a3b4c5d6e7f8091a2b3c4d5"
//! name = "ada/web"
//! public = false
//! made_by = "forge"
//! made = 1798650000
//! ```
//!
//! | Key | What |
//! |---|---|
//! | `id` | its id: the name of its directory |
//! | `name` | the name its calls give ([`RepoName`]) |
//! | `public` | whether a call with no token reads it |
//! | `made_by` | the user of the token that made it; empty for one made by a command of the program, or before repositories had records |
//! | `made` | when, in seconds since 1970; 0 if unknown |
//!
//! **The records are the folder's table of names.** A server reads them all at its start
//! ([`Registry::load`]), and refuses to start on two records of one name; it keeps the
//! table in memory, changed in the same step as each record it writes. A name is taken
//! once: a server makes one repository at a time, and a command that makes one holds the
//! folder's lock, each checking the table first. A record is written whole, as every file
//! of the folder: to a draft, synced, renamed over it.
//!
//! **A repository being made** holds the empty file `pending` beside its record, from before
//! it enters `repos/` until its first grants are written. No call reaches it meanwhile, and
//! a start that finds one removes it with its grants ([`crate::folder::prepare`]).

use std::collections::BTreeMap;
use std::fmt;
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

/// The largest record read.
const MAX_RECORD_LEN: u64 = 4 << 10;

/// The longest name of who made a repository.
const MAX_MADE_BY: usize = 256;

/// The permanent id of a repository: 128 random bits.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoId([u8; 16]);

impl RepoId {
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
}

impl Record {
    /// The record of a repository made now, by the time of `env`.
    pub fn new<E: Env>(env: &E, id: RepoId, name: RepoName, public: bool, by: &str) -> Self {
        Self {
            id,
            name,
            public,
            made_by: by.to_owned(),
            made: seconds(env),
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
        for (key, value) in table.get_ref() {
            let key: &str = key.get_ref();
            match (key, value.get_ref()) {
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
                ("id" | "name" | "public" | "made_by" | "made", _) => {
                    return Err(format!("{key}: not of its kind"));
                }
                _ => return Err(format!("{key}: unknown key")),
            }
        }
        Ok(Self {
            id: id.ok_or("id: missing")?,
            name: name.ok_or("name: missing")?,
            public,
            made_by,
            made,
        })
    }

    /// Its file, as TOML.
    pub fn to_toml(&self) -> String {
        format!(
            "# A repository of this server. Its id, the name of its directory, never \
             changes.\nid = \"{}\"\nname = {}\npublic = {}\nmade_by = {}\nmade = {}\n",
            self.id,
            quoted(self.name.as_str()),
            self.public,
            quoted(&self.made_by),
            self.made,
        )
    }
}

/// A repository of the table: its record, and whether it is being made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Its record.
    pub record: Record,
    /// Whether it is being made: no call reaches it.
    pub pending: bool,
}

/// The table of the names of a data folder's repositories: see the [module
/// documentation](self).
#[derive(Debug, Default)]
pub struct Registry {
    table: RwLock<Table>,
    /// Moved on after each change of the table.
    version: AtomicU64,
}

/// The repositories by name, and their names by id.
#[derive(Debug, Default)]
struct Table {
    by_name: BTreeMap<String, Arc<Entry>>,
    by_id: BTreeMap<RepoId, String>,
}

impl Registry {
    /// The table of the repositories of the data folder `dir` that are made, from their
    /// records.
    ///
    /// # Errors
    ///
    /// [`FolderError::Io`] if the disk fails; [`FolderError::Invalid`] for a record that
    /// does not read, or two of one name.
    pub async fn load<E: Env>(env: &E, dir: &Path) -> Result<Self, FolderError> {
        let (fs, dir) = (env.fs().clone(), dir.to_path_buf());
        env.blocking(move || Self::load_now(&fs, &dir).map(|(registry, _)| registry))
            .await
    }

    /// As [`Registry::load`], on this thread; with the ids of the repositories being made.
    pub(crate) fn load_now<F: Fs>(fs: &F, dir: &Path) -> Result<(Self, Vec<RepoId>), FolderError> {
        let (registry, mut pending) = (Self::default(), Vec::new());
        for (id, being_made) in ids(fs, dir)? {
            if being_made {
                pending.push(id);
                continue;
            }
            let file = dir.join(REPOS_DIR).join(id.to_string()).join(RECORD_FILE);
            let record = read_record_at(fs, &file)?;
            if record.id != id {
                return Err(FolderError::Invalid {
                    file,
                    why: format!("its id is {}, not the name of its directory", record.id),
                });
            }
            if registry.get(record.name.as_str()).is_some() {
                return Err(FolderError::Invalid {
                    file,
                    why: format!(
                        "another repository is named {:?} already: rename one by hand",
                        record.name.as_str()
                    ),
                });
            }
            registry.insert(Entry {
                record,
                pending: false,
            });
        }
        Ok((registry, pending))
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

    /// The repository `name`, made or being made.
    pub fn get(&self, name: &str) -> Option<Arc<Entry>> {
        self.read().by_name.get(name).cloned()
    }

    /// The repository `name`, if it is made: what calls reach.
    pub fn found(&self, name: &str) -> Option<Arc<Entry>> {
        self.get(name).filter(|entry| !entry.pending)
    }

    /// Whether the repository `name` is made and public.
    pub fn is_public(&self, name: &str) -> bool {
        self.found(name).is_some_and(|entry| entry.record.public)
    }

    /// Whether `user` made the repository `name`, which is made.
    pub fn made(&self, user: &str, name: &str) -> bool {
        !user.is_empty()
            && self
                .found(name)
                .is_some_and(|entry| entry.record.made_by == user)
    }

    /// The names of the repositories `user` made, in their order.
    pub fn made_by(&self, user: &str) -> Vec<String> {
        if user.is_empty() {
            return Vec::new();
        }
        self.read()
            .by_name
            .values()
            .filter(|entry| !entry.pending && entry.record.made_by == user)
            .map(|entry| entry.record.name.as_str().to_owned())
            .collect()
    }

    /// The repositories made, in the order of their names, after `after`, that `keep`
    /// keeps: at most `limit`, and whether there are more. `keep` is called with the table
    /// free, so that it may read it, or check a token that does.
    pub fn list(
        &self,
        after: Option<&str>,
        limit: usize,
        keep: impl Fn(&Entry) -> bool,
    ) -> (Vec<Arc<Entry>>, bool) {
        let start = after.map_or(Bound::Unbounded, |after| Bound::Excluded(after.to_owned()));
        let candidates: Vec<Arc<Entry>> = self
            .read()
            .by_name
            .range::<String, _>((start, Bound::Unbounded))
            .map(|(_, entry)| Arc::clone(entry))
            .filter(|entry| !entry.pending)
            .collect();
        let mut kept = candidates.into_iter().filter(|entry| keep(entry));
        let page: Vec<Arc<Entry>> = kept.by_ref().take(limit).collect();
        let more = kept.next().is_some();
        (page, more)
    }

    /// The id of the repository `name`, made or being made.
    pub fn id_of(&self, name: &str) -> Option<RepoId> {
        self.get(name).map(|entry| entry.record.id)
    }

    /// The name of the repository `id`, made or being made.
    pub fn name_of(&self, id: RepoId) -> Option<String> {
        self.read().by_id.get(&id).cloned()
    }

    /// Puts `entry` in the table, over the repository of its id if there is one, and moves
    /// the version on.
    pub(crate) fn insert(&self, entry: Entry) {
        let mut table = self.table.write().unwrap_or_else(PoisonError::into_inner);
        let (id, name) = (entry.record.id, entry.record.name.as_str().to_owned());
        if let Some(old) = table.by_id.insert(id, name.clone()) {
            table.by_name.remove(&old);
        }
        table.by_name.insert(name, Arc::new(entry));
        drop(table);
        self.version.fetch_add(1, Ordering::Release);
    }

    /// Takes the repository `id` out of the table, and moves the version on.
    pub(crate) fn remove(&self, id: RepoId) {
        let mut table = self.table.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(name) = table.by_id.remove(&id) {
            table.by_name.remove(&name);
        }
        drop(table);
        self.version.fetch_add(1, Ordering::Release);
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Table> {
        self.table.read().unwrap_or_else(PoisonError::into_inner)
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
        let record = Record {
            id: "00ff10a0b1c2d3e4f5a6b7c8d9e0f1a2".parse().unwrap(),
            name: RepoName::new("ada/web").unwrap(),
            public: true,
            made_by: "for\"ge".to_owned(),
            made: 1_798_650_000,
        };
        assert_eq!(Record::parse(&record.to_toml()), Ok(record.clone()));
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
        ] {
            let error = Record::parse(&text).unwrap_err();
            assert!(error.starts_with(why), "{text}: {error}");
        }
    }
}
