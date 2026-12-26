//! The checkout of a working copy of a remote repository: what it follows on the server, a
//! workspace or a ref, and the changeset its files are at. It is the file
//! `.urd/wc/checkout`, text of one key and its value a line:
//!
//! ```text
//! workspace ada-mono
//! base 6f1c…
//! version 3
//! ```
//!
//! The first line is `workspace <name>` for a working copy that follows a workspace, or
//! `ref <name>` for one that follows a ref. `base` is `-` before the first changeset.
//! `version` is the version of the workspace the files are at, as the server gave it; for a
//! ref, it counts the moves of the base. Either way a commit made against one version fails
//! once another moved it. A `target` line names the changeset a sync is moving the files
//! to: a sync that stopped on the way finishes there when run again.
//!
//! A working copy of a local repository follows a workspace of the repository, `default`
//! unless the file says another: then it holds the line `workspace <name>` alone, as the
//! repository itself holds the head and the version ([`followed`], [`write_followed`]).
//!
//! It is written whole, as a new file renamed over the old one, and the directory synced:
//! a crash leaves the one or the other.

use std::fmt::Write as _;
use std::path::PathBuf;

use urd_engine::{RefName, WorkspaceName};
use urd_env::Env;
use urd_types::Hash;
use urd_types::id::ChangesetId;

use crate::config::{self, Read};
use crate::failure::{Details, Failure};
use crate::repo::wc_dir;
use crate::repository::Location;

/// The file of the checkout, in `.urd/wc`.
pub const CHECKOUT_FILE: &str = "checkout";

/// What a working copy follows on the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Follows {
    /// A workspace: its commits move it, and only it.
    Workspace(WorkspaceName),
    /// A ref: its commits are made on the server, and move the ref forward.
    Ref(RefName),
}

impl Follows {
    /// What `text` names, as [`Display`](std::fmt::Display) writes it: `workspace NAME` or
    /// `ref NAME`; `None` if it names neither.
    pub fn parse(text: &str) -> Option<Self> {
        match text.split_once(' ')? {
            ("workspace", name) => WorkspaceName::new(name).ok().map(Self::Workspace),
            ("ref", name) => RefName::new(name).ok().map(Self::Ref),
            _ => None,
        }
    }

    /// The ref it is, if it is one.
    pub fn reference(&self) -> Option<&RefName> {
        match self {
            Self::Ref(name) => Some(name),
            Self::Workspace(_) => None,
        }
    }

    /// The workspace it is, if it is one.
    pub fn workspace(&self) -> Option<&WorkspaceName> {
        match self {
            Self::Workspace(name) => Some(name),
            Self::Ref(_) => None,
        }
    }
}

impl std::fmt::Display for Follows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Workspace(name) => write!(f, "workspace {name}"),
            Self::Ref(name) => write!(f, "ref {name}"),
        }
    }
}

/// What a working copy of a remote repository is checked out at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkout {
    /// What it follows on the server.
    pub follows: Follows,
    /// The changeset its files are at: `None` before the first.
    pub base: Option<ChangesetId>,
    /// The version of the workspace it follows at the base, as the server gave it; for a
    /// ref, how many times the base moved.
    pub version: u64,
    /// The changeset a sync is moving the files to, until it is done.
    pub target: Option<ChangesetId>,
}

impl Checkout {
    /// A checkout that follows `follows`, before the first changeset.
    pub fn new(follows: Follows) -> Self {
        Self {
            follows,
            base: None,
            version: 0,
            target: None,
        }
    }

    /// Its text, as the file holds it.
    fn text(&self) -> String {
        let id = |id: Option<ChangesetId>| id.map_or_else(|| "-".to_owned(), |id| id.to_string());
        let mut text = format!(
            "{}\nbase {}\nversion {}\n",
            self.follows,
            id(self.base),
            self.version
        );
        if let Some(target) = self.target {
            let _ = writeln!(text, "target {target}");
        }
        text
    }

    /// The checkout that `text` writes; or what is wrong with it.
    fn parse(text: &str) -> Result<Self, String> {
        let (mut follows, mut base, mut version, mut target) = (None, None, None, None);
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let (key, value) = line
                .split_once(' ')
                .ok_or_else(|| format!("a line without a value: {line:?}"))?;
            let followed = match key {
                "ref" => Some(Follows::Ref(
                    RefName::new(value).map_err(|error| format!("ref: {error}"))?,
                )),
                "workspace" => Some(Follows::Workspace(
                    WorkspaceName::new(value).map_err(|error| format!("workspace: {error}"))?,
                )),
                _ => None,
            };
            if let Some(followed) = followed {
                if follows.is_some() {
                    return Err("both a ref and a workspace, or one twice".to_owned());
                }
                follows = Some(followed);
                continue;
            }
            match key {
                "base" => base = Some(changeset(value)?),
                "version" => {
                    version = Some(
                        value
                            .parse::<u64>()
                            .map_err(|_| format!("version: not a number: {value:?}"))?,
                    );
                }
                "target" => target = changeset(value)?,
                // A key of a later version.
                _ => {}
            }
        }
        Ok(Self {
            follows: follows.ok_or("neither a ref nor a workspace")?,
            base: base.ok_or("no base")?,
            version: version.ok_or("no version")?,
            target,
        })
    }
}

/// The changeset `value` names, `None` for `-`.
fn changeset(value: &str) -> Result<Option<ChangesetId>, String> {
    if value == "-" {
        return Ok(None);
    }
    value
        .parse::<Hash>()
        .map(|hash| Some(ChangesetId::from_hash(hash)))
        .map_err(|_| format!("not a changeset's id: {value:?}"))
}

/// The file of the checkout of the working copy at `location`.
pub fn file(location: &Location) -> PathBuf {
    wc_dir(location).join(CHECKOUT_FILE)
}

/// The checkout of the working copy at `location`, or `None` if it has none.
///
/// # Errors
///
/// `damaged-repository` if the file does not read as a checkout; `io` if it can't be read.
pub async fn read<E: Env>(env: &E, location: &Location) -> Result<Option<Checkout>, Failure> {
    let path = file(location);
    let at = path.clone();
    let fs = env.fs().clone();
    let read = env
        .blocking(move || config::read_capped(&fs, &at))
        .await
        .map_err(|error| Failure::io("can't read", Some(&path), &error))?;
    let bytes = match read {
        Read::Missing => return Ok(None),
        Read::Bytes(bytes) => bytes,
        Read::TooLarge => return Err(damaged(&path, "it is too large")),
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| damaged(&path, "it is not UTF-8"))?;
    Checkout::parse(text)
        .map(Some)
        .map_err(|why| damaged(&path, &why))
}

/// Writes `checkout` as the checkout of the working copy at `location`, durably.
///
/// # Errors
///
/// `io` if the disk fails: then the file is as it was.
pub async fn write<E: Env>(
    env: &E,
    location: &Location,
    checkout: &Checkout,
) -> Result<(), Failure> {
    let (fs, dir, path) = (env.fs().clone(), wc_dir(location), file(location));
    let text = checkout.text();
    env.blocking(move || config::write_durably(&fs, &dir, &path, text.as_bytes()))
        .await
}

/// The workspace the working copy of the local repository at `location` follows, as its
/// checkout says: `default` if it has none.
///
/// # Errors
///
/// `damaged-repository` if the file does not read as a checkout; `io` if it can't be read.
pub async fn followed<E: Env>(env: &E, location: &Location) -> Result<WorkspaceName, Failure> {
    let path = file(location);
    let at = path.clone();
    let fs = env.fs().clone();
    let read = env
        .blocking(move || config::read_capped(&fs, &at))
        .await
        .map_err(|error| Failure::io("can't read", Some(&path), &error))?;
    let bytes = match read {
        Read::Missing => return Ok(WorkspaceName::default_workspace()),
        Read::Bytes(bytes) => bytes,
        Read::TooLarge => return Err(damaged(&path, "it is too large")),
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| damaged(&path, "it is not UTF-8"))?;
    let name = text
        .lines()
        .find_map(|line| line.strip_prefix("workspace "))
        .ok_or_else(|| damaged(&path, "it names no workspace"))?;
    WorkspaceName::new(name).map_err(|error| damaged(&path, &format!("workspace: {error}")))
}

/// Writes that the working copy of the local repository at `location` follows the
/// workspace `name`, durably.
///
/// # Errors
///
/// `io` if the disk fails: then the file is as it was.
pub async fn write_followed<E: Env>(
    env: &E,
    location: &Location,
    name: &WorkspaceName,
) -> Result<(), Failure> {
    let (fs, dir, path) = (env.fs().clone(), wc_dir(location), file(location));
    let text = format!("workspace {name}\n");
    env.blocking(move || config::write_durably(&fs, &dir, &path, text.as_bytes()))
        .await
}

/// The failure of a checkout file at `path` that does not read, as `why` says.
fn damaged(path: &std::path::Path, why: &str) -> Failure {
    Failure::new(
        format!(
            "the checkout of the working copy, {}, does not read: {why}",
            path.display()
        ),
        None,
        Details::DamagedRepository {
            path: path.to_path_buf(),
        },
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::*;

    #[test]
    fn a_checkout_reads_back_as_it_was_written() {
        let id = |byte| ChangesetId::from_hash(Hash::from_bytes([byte; Hash::LEN]));
        let checkouts = [
            Checkout::new(Follows::Workspace(WorkspaceName::new("ada-mono").unwrap())),
            Checkout {
                follows: Follows::Ref(RefName::new("main").unwrap()),
                base: Some(id(1)),
                version: 3,
                target: Some(id(2)),
            },
        ];
        for checkout in checkouts {
            let text = checkout.text();
            assert_eq!(Checkout::parse(&text), Ok(checkout), "{text}");
        }
        let text = format!("ref main\nbase -\nversion 0\ntarget {}\n", id(2));
        assert_eq!(Checkout::parse(&text).unwrap().target, Some(id(2)));
    }
}
