//! The checkout of a working copy of a remote repository: the ref it follows on the server,
//! and the changeset its files are at. It is the file `.urd/wc/checkout`, text of one key
//! and its value a line:
//!
//! ```text
//! ref main
//! base 6f1c…
//! version 3
//! ```
//!
//! `base` is `-` before the first changeset. `version` counts the moves of the base, as the
//! version of a workspace does: a commit made against one version fails once another moved
//! it. A `target` line names the changeset a sync is moving the files to: a sync that
//! stopped on the way finishes there when run again.
//!
//! It is written whole, as a new file renamed over the old one, and the directory synced:
//! a crash leaves the one or the other.

use std::fmt::Write as _;
use std::path::PathBuf;

use urd_engine::RefName;
use urd_env::Env;
use urd_types::Hash;
use urd_types::id::ChangesetId;

use crate::config::{self, Read};
use crate::failure::{Details, Failure};
use crate::repo::wc_dir;
use crate::repository::Location;

/// The file of the checkout, in `.urd/wc`.
pub const CHECKOUT_FILE: &str = "checkout";

/// What a working copy of a remote repository is checked out at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkout {
    /// The ref it follows on the server.
    pub reference: RefName,
    /// The changeset its files are at: `None` before the first.
    pub base: Option<ChangesetId>,
    /// How many times the base moved.
    pub version: u64,
    /// The changeset a sync is moving the files to, until it is done.
    pub target: Option<ChangesetId>,
}

impl Checkout {
    /// A checkout that follows `reference`, before the first changeset.
    pub fn new(reference: RefName) -> Self {
        Self {
            reference,
            base: None,
            version: 0,
            target: None,
        }
    }

    /// Its text, as the file holds it.
    fn text(&self) -> String {
        let id = |id: Option<ChangesetId>| id.map_or_else(|| "-".to_owned(), |id| id.to_string());
        let mut text = format!(
            "ref {}\nbase {}\nversion {}\n",
            self.reference,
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
        let (mut reference, mut base, mut version, mut target) = (None, None, None, None);
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let (key, value) = line
                .split_once(' ')
                .ok_or_else(|| format!("a line without a value: {line:?}"))?;
            match key {
                "ref" => {
                    reference = Some(RefName::new(value).map_err(|error| format!("ref: {error}"))?);
                }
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
            reference: reference.ok_or("no ref")?,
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
