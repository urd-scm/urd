//! The users of a server: who signs in with an SSH key, and what each may do.
//!
//! Each user is an entry of the registry, in the cluster's directory ([`crate::copies`]):
//! every node serving calls holds them all in memory ([`crate::roster`]), and every change
//! of one, by the service of users or by `urdd user`, is one transaction of the directory,
//! conditional on the user as it read it. A folder of an older version held each user as a
//! file of `users/`, `users/<name>.toml`, imported into the directory at the first start of
//! this version, then read no more. An entry is written as such a file was, without the
//! comments. It names repositories by their permanent ids ([`crate::registry`]), so that a
//! grant stays with its repository whatever it is called:
//!
//! ```toml
//! format = 2
//!
//! # The repositories whose users ada manages: makes users, adds and removes their keys,
//! # and grants them read or write on these repositories.
//! users = [
//!     "5f0c6e1d2a3b4c5d6e7f8091a2b3c4d5", # team/web
//! ]
//!
//! # The most ada may do on each repository, `*` for every one.
//! [grants]
//! "*" = "read"
//! "0a1b2c3d4e5f60718293a4b5c6d7e8f9" = "write" # mono
//!
//! # The keys, as lines of `authorized_keys`, each with the repositories a sign-in with it
//! # reaches (`*` for every one, the default), the most such a sign-in does there if
//! # anything caps it, who added it, and when, in seconds since 1970.
//! [[keys]]
//! key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI... ada@laptop"
//! scope = ["*"]
//! added_by = "urdd"
//! added = 1798650000
//!
//! [[keys]]
//! key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI... ada@ci"
//! scope = [
//!     "5f0c6e1d2a3b4c5d6e7f8091a2b3c4d5", # team/web
//! ]
//! max_op = "write"
//! added_by = "lead"
//! added = 1798650100
//! ```
//!
//! | Key | What |
//! |---|---|
//! | `format` | `2`: repositories by id. A file without it names repositories by name, as before ids: it is read so, and written by id at the server's next start or the next change |
//! | `users` | the repositories of the users right, `*` for every one |
//! | `grants.<repo>` | `read`, `write` or `admin`: the most the user may do on `<repo>`, or on every repository for `*`; of two that reach a repository, the larger holds |
//! | `keys[].key` | an Ed25519 or ECDSA P-256 key, a hardware key's included (see [`urd_auth::ssh`]) |
//! | `keys[].scope` | the repositories a sign-in with the key reaches; `["*"]` if absent; `+created:<user>` for those the user `<user>` made, whenever made ([`CREATED_SCOPE`]); `[]` for none |
//! | `keys[].max_op` | `read`, `write` or `admin`: the most a sign-in with the key does; no cap if absent |
//! | `keys[].added_by` | who added it: a user, or `urdd` for the commands of the program |
//! | `keys[].added` | when, in seconds since 1970 |
//!
//! **A grant names a repository that is there.** A repository the registry does not hold,
//! of an id or a name, is left out of the user when its entry is read, and logged; a grant
//! or a scope of such a repository is refused, so that no grant waits for a repository
//! someone else may make under that name.
//!
//! **A key's cap** keeps what it signs in to from growing with its user. A sign-in with a
//! capped key gets none of the user's grants above the cap, and no users right unless the
//! cap is `admin`, since that right is an admin's to give ([`User::rights_with`]). The service of
//! users caps at `write` the keys a holder of the users right adds, so that such a key
//! never signs in as an admin, even once its user is made one; a key added with the proof
//! of another takes that key's scope and cap.
//!
//! A user's name is 1 to 64 bytes of `a-z`, `0-9`, `.`, `_` and `-`, starting with a letter
//! or a digit, and safe as the name of a file on every system ([`UserName`]). A key this
//! version does not know is an error, as in the configuration.
//!
//! A change that takes rights away — a grant lowered or removed, a users right or a key
//! removed, a key's scope narrowed or its cap lowered — is answered once every node serving
//! calls holds it (see [`crate::copies`]).
//!
//! The users sign in only at the addresses the server knows as its own:
//! `[login] addresses` in `urdd.toml`, or else the DNS names of its certificate of TLS. A
//! server that knows none takes no sign-in (see [`crate::login`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::UNIX_EPOCH;

use toml::de::{DeTable, DeValue};
use urd_auth::ssh::{Key, KeyLine};
use urd_auth::{Op, Repos};
use urd_env::{EntryKind, Env, Fs};

use crate::FolderError;
use crate::folder::{io_at, read_file};
use crate::names::RepoName;
use crate::registry::{Registry, RepoId};

/// The directory of the users, in a data folder.
pub const USERS_DIR: &str = "users";

/// The extension of a user's file.
const EXTENSION: &str = ".toml";

/// The largest file of a user read: 256 KiB, far past [`MAX_KEYS`] keys and
/// [`MAX_GRANTS`] grants.
const MAX_FILE_LEN: u64 = 256 << 10;

/// The most keys a user holds.
pub const MAX_KEYS: usize = 64;

/// The most repositories a user's grants and users right name, each.
pub const MAX_GRANTS: usize = 1024;

/// The most repositories a key's scope names.
pub const MAX_SCOPE: usize = 256;

/// The longest name of who added a key.
const MAX_ADDED_BY: usize = 256;

/// The longest name of a user.
const MAX_NAME: usize = 64;

/// The value of a repository's name that stands for every repository.
const ALL: &str = "*";

/// Who the commands of the program are, as the users' keys record who added them.
pub const PROGRAM: &str = "urdd";

/// What starts a key's scope of the repositories a user made: `+created:<user>`.
pub const CREATED_SCOPE: &str = "+created:";

/// The format of the users' files this version writes: repositories by id.
const FORMAT: &str = "2";

/// The name of a user: see the [module documentation](self).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UserName(String);

impl UserName {
    /// Checks `name` against the rule.
    ///
    /// # Errors
    ///
    /// [`UsersError::Invalid`], which says what breaks the rule.
    pub fn new(name: &str) -> Result<Self, UsersError> {
        let invalid =
            |why: &str| UsersError::Invalid(format!("{name:?} is not a user's name: {why}"));
        if name.is_empty() || name.len() > MAX_NAME {
            return Err(invalid("it has 1 to 64 bytes"));
        }
        let first = name.as_bytes()[0];
        if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
            return Err(invalid("it starts with a letter of `a-z` or a digit"));
        }
        if !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        {
            return Err(invalid("it holds only `a-z`, `0-9`, `.`, `_` and `-`"));
        }
        // The rules of a repository's name of one component: no dot at the end, no name
        // of a device of Windows, so that the file of every user is a file on any system.
        if RepoName::new(name).is_err() {
            return Err(invalid("it is no name of a file on every system"));
        }
        Ok(Self(name.to_owned()))
    }

    /// The name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for UserName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A key of a user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserKey {
    /// The key, and its comment.
    pub line: KeyLine,
    /// The repositories a sign-in with it reaches: names of repositories, or `*` for every
    /// one; never empty.
    pub scope: BTreeSet<String>,
    /// The most a sign-in with it does, if anything caps it: see the
    /// [module documentation](self).
    pub max_op: Option<Op>,
    /// Who added it: a user, or [`PROGRAM`].
    pub added_by: String,
    /// When, in seconds since 1970.
    pub added: u64,
}

impl UserKey {
    /// The most a sign-in with it does: its cap, or `admin` if it has none.
    pub fn cap(&self) -> Op {
        self.max_op.unwrap_or(Op::Admin)
    }

    /// Whether a sign-in with it reaches at least as far as one with `other`: every
    /// repository of the other's scope, and no lower a cap.
    pub fn reaches_as_far_as(&self, other: &Self) -> bool {
        let scope = self.scope.contains(ALL)
            || (!other.scope.contains(ALL) && other.scope.is_subset(&self.scope));
        scope && self.cap().allows(other.cap())
    }
}

/// A user: see the [module documentation](self).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    /// Its name.
    pub name: UserName,
    /// The most it may do on each repository, `*` for every one.
    pub grants: BTreeMap<String, Op>,
    /// The repositories whose users it manages, `*` for every one.
    pub users: BTreeSet<String>,
    /// Its keys, in the order they were added.
    pub keys: Vec<UserKey>,
}

/// What a grant gives a user on a repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// An operation, which replaces the one the user had there.
    Op(Op),
    /// The users right of the repository, beside the operation.
    Users,
    /// Nothing: the operation and the users right are taken away.
    None,
}

impl fmt::Display for Access {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Op(op) => op.as_str(),
            Self::Users => "users",
            Self::None => "none",
        })
    }
}

impl FromStr for Access {
    type Err = UsersError;

    /// `read`, `write`, `admin`, `users` or `none`.
    fn from_str(text: &str) -> Result<Self, UsersError> {
        match text {
            "users" => Ok(Self::Users),
            "none" => Ok(Self::None),
            op => op.parse().map(Self::Op).map_err(|_| {
                UsersError::Invalid(format!(
                    "{text:?} is no grant: read, write, admin, users or none"
                ))
            }),
        }
    }
}

/// Why an operation on the users failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum UsersError {
    /// The disk failed, a file of a user does not read, or the lock of the users was not
    /// taken in time.
    Folder(FolderError),
    /// No user of that name.
    NoUser(String),
    /// The user holds no key of that fingerprint.
    NoKey(String),
    /// The user, or the key, is there already.
    Exists(String),
    /// A name, a key, a scope or a grant is not valid, or a user would hold too many.
    Invalid(String),
    /// The caller may not do it.
    Denied(String),
    /// The directory, or the server that holds the folder, failed: the change is not
    /// made, or it is and was not answered.
    Failed(String),
}

impl fmt::Display for UsersError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Folder(error) => error.fmt(f),
            Self::NoUser(name) => write!(f, "there is no user {name:?}"),
            Self::NoKey(fingerprint) => write!(f, "the user holds no key {fingerprint}"),
            Self::Exists(why) | Self::Invalid(why) | Self::Denied(why) | Self::Failed(why) => {
                f.write_str(why)
            }
        }
    }
}

impl std::error::Error for UsersError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Folder(error) => Some(error),
            _ => None,
        }
    }
}

impl From<FolderError> for UsersError {
    fn from(error: FolderError) -> Self {
        Self::Folder(error)
    }
}

/// Checks that `repo` names a repository, or every one.
fn check_repo(repo: &str) -> Result<(), UsersError> {
    if repo == ALL || RepoName::new(repo).is_ok() {
        return Ok(());
    }
    Err(UsersError::Invalid(format!(
        "{repo:?} is not the name of a repository, nor `*`"
    )))
}

/// Checks a scope of a key: 1 to [`MAX_SCOPE`] repositories, `*`, or the repositories a
/// user made (`+created:<user>`, [`CREATED_SCOPE`]).
///
/// # Errors
///
/// [`UsersError::Invalid`], which says what is wrong.
pub fn check_scope(scope: &BTreeSet<String>) -> Result<(), UsersError> {
    if scope.is_empty() {
        return Err(too_wide());
    }
    check_entries(scope)
}

/// Checks the entries of a scope of a key, at most [`MAX_SCOPE`] of them: a scope whose
/// repositories are all gone is empty, and reaches none.
fn check_entries(scope: &BTreeSet<String>) -> Result<(), UsersError> {
    if scope.len() > MAX_SCOPE {
        return Err(too_wide());
    }
    scope
        .iter()
        .try_for_each(|repo| match repo.strip_prefix(CREATED_SCOPE) {
            Some(user) => UserName::new(user).map(drop),
            None => check_repo(repo),
        })
}

/// The refusal of a scope of no repository or too many.
fn too_wide() -> UsersError {
    UsersError::Invalid(format!(
        "a key's scope names 1 to {MAX_SCOPE} repositories, or `*`"
    ))
}

/// The larger of two operations.
fn larger(a: Op, b: Op) -> Op {
    if a.allows(b) { a } else { b }
}

/// `name` as [`Repos`].
fn repos(name: &str) -> Repos {
    if name == ALL {
        Repos::All
    } else {
        Repos::One(name.to_owned())
    }
}

impl User {
    /// A user with no key and no grant.
    pub fn new(name: UserName) -> Self {
        Self {
            name,
            grants: BTreeMap::new(),
            users: BTreeSet::new(),
            keys: Vec::new(),
        }
    }

    /// The key `key` of the user, if it holds it.
    pub fn key(&self, key: &Key) -> Option<&UserKey> {
        self.keys.iter().find(|held| held.line.key == *key)
    }

    /// Adds `key`, last.
    ///
    /// # Errors
    ///
    /// [`UsersError::Exists`] if the user holds the key; [`UsersError::Invalid`] if its
    /// scope is not valid, or the user holds [`MAX_KEYS`] keys.
    pub fn add_key(&mut self, key: UserKey) -> Result<(), UsersError> {
        check_entries(&key.scope)?;
        if key.added_by.len() > MAX_ADDED_BY || key.added_by.chars().any(char::is_control) {
            return Err(UsersError::Invalid(
                "who added a key is a name of at most 256 bytes".to_owned(),
            ));
        }
        if self.key(&key.line.key).is_some() {
            return Err(UsersError::Exists(format!(
                "the user {} holds the key {} already",
                self.name,
                key.line.key.fingerprint()
            )));
        }
        if self.keys.len() >= MAX_KEYS {
            return Err(UsersError::Invalid(format!(
                "the user {} holds {MAX_KEYS} keys, the most a user holds",
                self.name
            )));
        }
        self.keys.push(key);
        Ok(())
    }

    /// Removes the key of the fingerprint `fingerprint`, as `ssh-keygen -l` prints it.
    ///
    /// # Errors
    ///
    /// [`UsersError::NoKey`] if the user holds none.
    pub fn remove_key(&mut self, fingerprint: &str) -> Result<UserKey, UsersError> {
        let at = self
            .keys
            .iter()
            .position(|key| key.line.key.fingerprint() == fingerprint)
            .ok_or_else(|| UsersError::NoKey(fingerprint.to_owned()))?;
        Ok(self.keys.remove(at))
    }

    /// Gives the user `access` on `repo`, a repository's name or `*`.
    ///
    /// # Errors
    ///
    /// [`UsersError::Invalid`] if `repo` names no repository, or the user would have more
    /// than [`MAX_GRANTS`] of either.
    pub fn set(&mut self, repo: &str, access: Access) -> Result<(), UsersError> {
        check_repo(repo)?;
        let too_many = || {
            UsersError::Invalid(format!(
                "a user's grants and users right name at most {MAX_GRANTS} repositories each"
            ))
        };
        match access {
            Access::Op(op) => {
                if self.grants.len() >= MAX_GRANTS && !self.grants.contains_key(repo) {
                    return Err(too_many());
                }
                self.grants.insert(repo.to_owned(), op);
            }
            Access::Users => {
                if self.users.len() >= MAX_GRANTS && !self.users.contains(repo) {
                    return Err(too_many());
                }
                self.users.insert(repo.to_owned());
            }
            Access::None => {
                self.grants.remove(repo);
                self.users.remove(repo);
            }
        }
        Ok(())
    }

    /// What a sign-in with `key` gives: the user's rights within its scope, under its cap
    /// ([`User::rights_capped`]).
    pub fn rights_with(&self, key: &UserKey) -> (Vec<(Repos, Op)>, Vec<Repos>) {
        self.rights_capped(&key.scope, key.cap())
    }

    /// What a token of the scope `scope` and the cap `cap` gives: the user's rights within
    /// the scope ([`User::rights`]), each grant lowered to the cap; and the users right only
    /// for a cap of `admin`, since that right is an admin's to give and more than writing.
    /// What a sign-in gives, and what a token minted for the user does
    /// ([`crate::minting`]).
    pub fn rights_capped(
        &self,
        scope: &BTreeSet<String>,
        cap: Op,
    ) -> (Vec<(Repos, Op)>, Vec<Repos>) {
        let (grants, users) = self.rights(scope);
        if cap == Op::Admin {
            return (grants, users);
        }
        let grants = grants
            .into_iter()
            .map(|(repo, op)| (repo, if cap.allows(op) { op } else { cap }))
            .collect();
        (grants, Vec::new())
    }

    /// What a sign-in with a key of the scope `scope` and no cap gives: the user's grants
    /// and users right within it, each repository once, in the order of the names, `*`
    /// first.
    ///
    /// For a scope of every repository, they are the user's own. Otherwise each repository
    /// of the scope gets the larger of the grant of its name and that of `*`, and the users
    /// right if the user has it there or on `*`: a scope never gives more than the user has,
    /// nor anything outside it.
    pub fn rights(&self, scope: &BTreeSet<String>) -> (Vec<(Repos, Op)>, Vec<Repos>) {
        if scope.contains(ALL) {
            let grants = self.grants.iter().map(|(repo, op)| (repos(repo), *op));
            let users = self.users.iter().map(|repo| repos(repo));
            return (grants.collect(), users.collect());
        }
        let every = self.grants.get(ALL).copied();
        let mut grants = Vec::new();
        for repo in scope {
            let op = match (self.grants.get(repo).copied(), every) {
                (Some(own), Some(every)) => Some(larger(own, every)),
                (own, every) => own.or(every),
            };
            if let Some(op) = op {
                grants.push((repos(repo), op));
            }
        }
        let all_users = self.users.contains(ALL);
        let users = scope
            .iter()
            .filter(|repo| all_users || self.users.contains(*repo))
            .map(|repo| repos(repo))
            .collect();
        (grants, users)
    }

    /// The user the TOML `text` of its file gives, its repositories named as `names`
    /// names them. A repository `names` does not hold is left out, and logged.
    ///
    /// # Errors
    ///
    /// What is wrong with it, naming the key: see the [module documentation](self).
    pub fn parse(name: &UserName, text: &str, names: &Registry) -> Result<Self, String> {
        let (user, left_out) = Self::parse_all(name, text, names)?;
        for repo in left_out {
            tracing::warn!(
                target: "urdd::users",
                user = %name,
                repo,
                "the user's file names a repository the server does not hold: left out"
            );
        }
        Ok(user)
    }

    /// As [`User::parse`], with the repositories left out, as the file names them.
    pub(crate) fn parse_all(
        name: &UserName,
        text: &str,
        names: &Registry,
    ) -> Result<(Self, Vec<String>), String> {
        let table =
            DeTable::parse(text).map_err(|error| format!("not TOML: {}", error.message()))?;
        let mut reader = Reader::new(table.get_ref(), names)?;
        let mut user = Self::new(name.clone());
        for (key, value) in table.get_ref() {
            let key: &str = key.get_ref();
            match key {
                "format" => {}
                "users" => {
                    for repo in strings(key, value.get_ref())? {
                        if let Some(repo) = reader.repo(key, repo, false)? {
                            user.set(&repo, Access::Users)
                                .map_err(|error| format!("users: {error}"))?;
                        }
                    }
                }
                "grants" => {
                    let DeValue::Table(grants) = value.get_ref() else {
                        return Err("grants: must be a table".to_owned());
                    };
                    for (repo, op) in grants {
                        let repo: &str = repo.get_ref();
                        let at = format!("grants.{repo:?}");
                        let op = string(&at, op.get_ref())?;
                        let op: Op = op.parse().map_err(|_| {
                            format!("{at}: {op:?} is no operation: read, write or admin")
                        })?;
                        if let Some(repo) = reader.repo(&at, repo, false)? {
                            user.set(&repo, Access::Op(op))
                                .map_err(|e| format!("{at}: {e}"))?;
                        }
                    }
                }
                "keys" => {
                    let DeValue::Array(keys) = value.get_ref() else {
                        return Err("keys: must be an array of tables".to_owned());
                    };
                    for (n, entry) in keys.iter().enumerate() {
                        let at = format!("keys[{n}]");
                        let key = user_key(&at, entry.get_ref(), &mut reader)?;
                        user.add_key(key).map_err(|error| match error {
                            UsersError::Exists(_) => format!("{at}: the key is there twice"),
                            error => format!("{at}: {error}"),
                        })?;
                    }
                }
                _ => return Err(format!("{key}: unknown key")),
            }
        }
        Ok((user, reader.left_out))
    }

    /// Its entry in the directory: as its file, with no comment.
    ///
    /// # Errors
    ///
    /// [`UsersError::Invalid`] for a repository `names` does not hold.
    pub(crate) fn to_stored(&self, names: &dyn Ids) -> Result<String, UsersError> {
        self.written(names, false)
    }

    /// Its file, as TOML, with a comment for each part: its repositories by the ids that
    /// `names` gives them, each followed by its name.
    ///
    /// # Errors
    ///
    /// [`UsersError::Invalid`] for a repository `names` does not hold.
    pub fn to_toml(&self, names: &Registry) -> Result<String, UsersError> {
        self.written(names, true)
    }

    /// Its file, as TOML, its repositories by the ids that `names` gives them; with a
    /// comment for each part, and each repository's name beside its id, if `comments`.
    fn written(&self, names: &dyn Ids, comments: bool) -> Result<String, UsersError> {
        let comment = |text: &str| {
            if comments {
                text.to_owned()
            } else {
                String::new()
            }
        };
        let mut out = format!(
            "{}format = {FORMAT}\n",
            comment(&format!(
                "# The user {} of this server: what it may do, and the SSH keys that sign in \
                 as it.\n# Its repositories are named by their ids, each followed by its name.\n",
                self.name
            )),
        );
        // Writing to a string never fails.
        let _ = writeln!(
            out,
            "{}users = {}",
            comment("\n# The repositories whose users it manages.\n"),
            repo_array(self.users.iter(), names, comments)?
        );
        let _ = writeln!(
            out,
            "{}[grants]",
            comment("\n# The most it may do on each repository, `*` for every one.\n")
        );
        for (repo, op) in &self.grants {
            let (written, shown) = by_id(repo, names)?;
            let _ = writeln!(
                out,
                "{} = {}{}",
                quoted(&written),
                quoted(op.as_str()),
                shown
                    .filter(|_| comments)
                    .map_or_else(String::new, |name| format!(" # {name}"))
            );
        }
        for key in &self.keys {
            let _ = write!(
                out,
                "\n[[keys]]\nkey = {}\nscope = {}\n",
                quoted(&key.line.to_string()),
                repo_array(key.scope.iter(), names, comments)?,
            );
            if let Some(cap) = key.max_op {
                let _ = writeln!(out, "max_op = {}", quoted(cap.as_str()));
            }
            let _ = write!(
                out,
                "added_by = {}\nadded = {}\n",
                quoted(&key.added_by),
                key.added
            );
        }
        Ok(out)
    }
}

/// What gives the id of a repository by its name, as a user's file names it.
pub(crate) trait Ids {
    /// The id of the repository `name`, by its name.
    fn id_of(&self, name: &str) -> Option<RepoId>;
}

impl Ids for Registry {
    fn id_of(&self, name: &str) -> Option<RepoId> {
        Registry::id_of(self, name)
    }
}

/// The ids of a table of repositories, and of one repository not in it yet: the one
/// being made.
pub(crate) struct With<'a> {
    /// The table.
    pub(crate) names: &'a Registry,
    /// The name of the repository being made.
    pub(crate) name: &'a str,
    /// Its id.
    pub(crate) id: RepoId,
}

impl Ids for With<'_> {
    fn id_of(&self, name: &str) -> Option<RepoId> {
        if name == self.name {
            return Some(self.id);
        }
        self.names.id_of(name)
    }
}

/// `repo`, a repository's name, `*` or a scope of what a user made, as a user's file names
/// it: by id for a repository, with its name to show beside it.
fn by_id(repo: &str, names: &dyn Ids) -> Result<(String, Option<String>), UsersError> {
    if repo == ALL || repo.starts_with(CREATED_SCOPE) {
        return Ok((repo.to_owned(), None));
    }
    let id = names
        .id_of(repo)
        .ok_or_else(|| UsersError::Invalid(format!("there is no repository named {repo:?}")))?;
    Ok((id.to_string(), Some(repo.to_owned())))
}

/// `repos` as an array of a user's file, by id, one per line with its name beside it if
/// `comments`.
fn repo_array<'a>(
    repos: impl Iterator<Item = &'a String>,
    names: &dyn Ids,
    comments: bool,
) -> Result<String, UsersError> {
    let mut out = String::from("[");
    for repo in repos {
        let (written, shown) = by_id(repo, names)?;
        let _ = write!(out, "\n    {},", quoted(&written));
        if let Some(name) = shown.filter(|_| comments) {
            let _ = write!(out, " # {name}");
        }
    }
    if out.len() > 1 {
        out.push('\n');
    }
    out.push(']');
    Ok(out)
}

/// What reads the repositories of a user's file: by id, or by name for a file of before
/// ids; each as the name the server holds it by.
struct Reader<'a> {
    /// Whether the file names repositories by id.
    by_id: bool,
    names: &'a Registry,
    /// The repositories left out, as the file names them.
    left_out: Vec<String>,
}

impl<'a> Reader<'a> {
    /// The reader of the file whose table is `table`, as its `format` says.
    fn new(table: &DeTable<'_>, names: &'a Registry) -> Result<Self, String> {
        let format = table
            .iter()
            .find(|(key, _)| *key.get_ref() == "format")
            .map(|(_, value)| value.get_ref());
        let by_id = match format {
            None => false,
            Some(DeValue::Integer(format)) if format.as_str() == FORMAT => true,
            Some(_) => {
                return Err(format!(
                    "format: this version reads {FORMAT}, or a file without it, which names \
                     repositories by name"
                ));
            }
        };
        Ok(Self {
            by_id,
            names,
            left_out: Vec::new(),
        })
    }

    /// The name of the repository that `repo`, at `at`, names; `*`; or, in a key's scope,
    /// the scope of what a user made. `None` for a repository the server does not hold,
    /// left out.
    fn repo(&mut self, at: &str, repo: &str, scope: bool) -> Result<Option<String>, String> {
        if repo == ALL || (scope && repo.starts_with(CREATED_SCOPE)) {
            return Ok(Some(repo.to_owned()));
        }
        let name = if self.by_id {
            let id: RepoId = repo
                .parse()
                .map_err(|_| format!("{at}: {repo:?} is not the id of a repository, nor `*`"))?;
            self.names.name_of(id)
        } else {
            RepoName::new(repo)
                .map_err(|_| format!("{at}: {repo:?} is not the name of a repository, nor `*`"))?;
            self.names.id_of(repo).map(|_| repo.to_owned())
        };
        if name.is_none() {
            self.left_out.push(repo.to_owned());
        }
        Ok(name)
    }
}

/// The key of a user that the table `value` at `at` holds, its scope read by `reader`.
fn user_key(at: &str, value: &DeValue<'_>, reader: &mut Reader<'_>) -> Result<UserKey, String> {
    let DeValue::Table(table) = value else {
        return Err(format!("{at}: must be a table"));
    };
    let (mut line, mut scope, mut max_op, mut added_by, mut added) =
        (None, None, None, String::new(), 0);
    for (key, value) in table {
        let key: &str = key.get_ref();
        let full = format!("{at}.{key}");
        match key {
            "key" => {
                let text = string(&full, value.get_ref())?;
                line = Some(
                    text.parse::<KeyLine>()
                        .map_err(|error| format!("{full}: {}: {error}", error.code()))?,
                );
            }
            "scope" => {
                let mut repos = BTreeSet::new();
                for repo in strings(&full, value.get_ref())? {
                    repos.extend(reader.repo(&full, repo, true)?);
                }
                check_entries(&repos).map_err(|error| format!("{full}: {error}"))?;
                scope = Some(repos);
            }
            "max_op" => {
                let text = string(&full, value.get_ref())?;
                max_op = Some(text.parse::<Op>().map_err(|_| {
                    format!("{full}: {text:?} is not an operation: read, write or admin")
                })?);
            }
            "added_by" => string(&full, value.get_ref())?.clone_into(&mut added_by),
            "added" => {
                let DeValue::Integer(integer) = value.get_ref() else {
                    return Err(format!("{full}: must be an integer"));
                };
                added = u64::from_str_radix(integer.as_str(), integer.radix())
                    .map_err(|_| format!("{full}: must be a number of seconds since 1970"))?;
            }
            _ => return Err(format!("{full}: unknown key")),
        }
    }
    Ok(UserKey {
        line: line.ok_or_else(|| format!("{at}.key: missing"))?,
        scope: scope.unwrap_or_else(|| BTreeSet::from([ALL.to_owned()])),
        max_op,
        added_by,
        added,
    })
}

/// The string `value` of `key`.
fn string<'a>(key: &str, value: &'a DeValue<'_>) -> Result<&'a str, String> {
    match value {
        DeValue::String(string) => Ok(string.as_ref()),
        _ => Err(format!("{key}: must be a string")),
    }
}

/// The strings of the array `value` of `key`.
fn strings<'a>(key: &str, value: &'a DeValue<'_>) -> Result<Vec<&'a str>, String> {
    let DeValue::Array(items) = value else {
        return Err(format!("{key}: must be an array of strings"));
    };
    items
        .iter()
        .map(|item| string(key, item.get_ref()))
        .collect()
}

/// `text` as a TOML basic string.
pub(crate) fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            // Writing to a string never fails.
            c if c.is_control() => drop(write!(out, "\\u{:04X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The directory of the users of the data folder `dir`.
pub fn users_dir(dir: &Path) -> PathBuf {
    dir.join(USERS_DIR)
}

/// The file of the user `name`, in the data folder `dir`.
fn file_of(dir: &Path, name: &UserName) -> PathBuf {
    users_dir(dir).join(format!("{name}{EXTENSION}"))
}

/// The bytes of a user's file, and the user they give, or what is wrong with them.
pub(crate) type FileRead = (Vec<u8>, Result<User, String>);

/// The bytes of the file `file` of the user `name`, and the user they give, its
/// repositories named as `names` names them, or what is wrong with them; `None` if there
/// is no file.
fn read_file_of<F: Fs>(
    fs: &F,
    file: &Path,
    name: &UserName,
    names: &Registry,
) -> Result<Option<FileRead>, UsersError> {
    let Some(bytes) = read_file(fs, file, MAX_FILE_LEN).map_err(io_at("read", file))? else {
        return Ok(None);
    };
    let parsed = std::str::from_utf8(&bytes)
        .map_err(|_| "it is not UTF-8 text".to_owned())
        .and_then(|text| User::parse(name, text, names));
    Ok(Some((bytes, parsed)))
}

/// The bytes of the file of the user `name` in the data folder `dir`, and the user they
/// give, its repositories named as `names` names them, or what is wrong with them; `None`
/// if there is no file.
///
/// # Errors
///
/// [`UsersError::Folder`] if the file can't be read.
pub(crate) fn read_bytes<F: Fs>(
    fs: &F,
    dir: &Path,
    name: &UserName,
    names: &Registry,
) -> Result<Option<FileRead>, UsersError> {
    read_file_of(fs, &file_of(dir, name), name, names)
}

/// The error of the file of the user `name` in the data folder `dir`, which does not read
/// for the reason `why`.
pub(crate) fn unread(dir: &Path, name: &UserName, why: String) -> UsersError {
    UsersError::Folder(FolderError::Invalid {
        file: file_of(dir, name),
        why,
    })
}

/// The names of the users of the data folder `dir`, in increasing order.
///
/// # Errors
///
/// [`UsersError::Folder`] if `users/` can't be listed.
pub(crate) fn names_in<F: Fs>(fs: &F, dir: &Path) -> Result<Vec<UserName>, UsersError> {
    Ok(names(fs, &users_dir(dir))?
        .into_iter()
        .map(UserName)
        .collect())
}

/// The names of the users whose files are in `users`.
fn names<F: Fs>(fs: &F, users: &Path) -> Result<Vec<String>, UsersError> {
    let entries = match fs.read_dir(users) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_at("list", users)(error).into()),
    };
    let mut names: Vec<String> = entries
        .into_iter()
        .filter(|entry| entry.kind == EntryKind::File)
        .filter_map(|entry| {
            let name = entry.name.to_str()?.strip_suffix(EXTENSION)?;
            UserName::new(name).ok().map(|name| name.0)
        })
        .collect();
    names.sort_unstable();
    Ok(names)
}

/// The time `env` says, in seconds since 1970.
pub fn seconds<E: Env>(env: &E) -> u64 {
    env.now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

mod changes;

pub use changes::{add, add_key, grant, list, read, remove_key, stored};
pub(crate) use changes::{add_in, add_key_in, change_in, grant_in, key_of, remove_key_in};

/// The largest file of a public key read.
const MAX_KEY_FILE: u64 = 16 << 10;

/// The line of the file of a public key `file`, as `ssh-keygen` writes it, without its end.
///
/// # Errors
///
/// [`UsersError::Folder`] if it can't be read; [`UsersError::Invalid`] if it is missing,
/// not UTF-8, or holds more than one line.
pub async fn read_public_key<E: Env>(env: &E, file: &Path) -> Result<String, UsersError> {
    let (fs, at) = (env.fs().clone(), file.to_path_buf());
    let bytes = env
        .blocking(move || read_file(&fs, &at, MAX_KEY_FILE))
        .await
        .map_err(io_at("read", file))?
        .ok_or_else(|| UsersError::Invalid(format!("there is no file {}", file.display())))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| UsersError::Invalid(format!("{} is not UTF-8 text", file.display())))?;
    let line = text.trim_end_matches(['\n', '\r']);
    if line.contains('\n') {
        return Err(UsersError::Invalid(format!(
            "{} holds more than one line: give the file of one public key",
            file.display()
        )));
    }
    Ok(line.to_owned())
}

/// The user, as the command `urdd user show` prints it: a line per grant, per repository
/// of its users right, and per key.
pub fn shown(user: &User) -> String {
    let mut out = format!("user {}\n", user.name);
    for (repo, op) in &user.grants {
        let _ = writeln!(out, "grant {repo} {op}");
    }
    for repo in &user.users {
        let _ = writeln!(out, "users {repo}");
    }
    for key in &user.keys {
        let scope: Vec<&str> = key.scope.iter().map(String::as_str).collect();
        let cap = key
            .max_op
            .map_or_else(String::new, |cap| format!(", at most {cap}"));
        let _ = writeln!(
            out,
            "key {} {} {:?} (scope {}{cap}, added by {} at {})",
            key.line.key.fingerprint(),
            key.line.key.key_type(),
            key.line.comment,
            scope.join(" "),
            key.added_by,
            key.added
        );
    }
    out
}
