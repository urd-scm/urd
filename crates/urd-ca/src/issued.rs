//! The records of the certificates the authority made: `authority/issued/<serial>.toml` in
//! the cluster's directory, one per certificate, written and synced before the
//! certificate is given.
//!
//! ```toml
//! node = "0123456789abcdef"
//! roles = "meta,store"
//! not_before = 1767225300
//! not_after = 1767830400
//! how = "join"
//! ```
//!
//! They tell which serials revoke a node ([`Files::issued`]), and whether a node's number
//! is held by a certificate that still holds, which a join for that number is refused for.

use std::path::Path;
use std::time::SystemTime;

use toml::de::{DeTable, DeValue};
use urd_env::{EntryKind, Env, Fs as _};

use crate::authority::{Issued, Validity};
use crate::node::{NodeId, Roles};
use crate::peer::Serial;
use crate::store::{
    Files, MAX_FILE, StoreError, invalid, io_at, make_private_dirs, quoted, read_file, seconds,
    time_of, write_whole,
};

/// The directory of the records, in the authority's.
const ISSUED_DIR: &str = "issued";

/// A certificate the authority made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssuedRecord {
    /// Its serial.
    pub serial: Serial,
    /// Its node.
    pub node: NodeId,
    /// Its roles.
    pub roles: Roles,
    /// When it holds.
    pub validity: Validity,
    /// How it came: `init`, `join` or `renewal`.
    pub how: String,
}

impl<E: Env> Files<E> {
    /// Records the certificate `issued`, of the node `node` and the roles `roles`, which
    /// came `how`: written and synced.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the disk fails.
    pub async fn record_issued(
        &self,
        issued: &Issued,
        node: NodeId,
        roles: Roles,
        how: &str,
    ) -> Result<(), StoreError> {
        let dir = self.authority_dir().join(ISSUED_DIR);
        let path = dir.join(format!("{}.toml", issued.serial));
        let text = format!(
            "# A certificate the cluster's authority made.\n\
             node = \"{node}\"\n\
             roles = \"{roles}\"\n\
             not_before = {not_before}\n\
             not_after = {not_after}\n\
             how = {how}\n",
            not_before = seconds(issued.validity.not_before),
            not_after = seconds(issued.validity.not_after),
            how = quoted(how),
        );
        let fs = self.env.fs().clone();
        self.env
            .blocking(move || {
                make_private_dirs(&fs, &dir)?;
                write_whole(&fs, &path, text.as_bytes(), false)
            })
            .await
    }

    /// Every certificate the authority made and kept a record of.
    ///
    /// # Errors
    ///
    /// [`StoreError`] if a record can't be read, or does not read.
    pub async fn issued(&self) -> Result<Vec<IssuedRecord>, StoreError> {
        let dir = self.authority_dir().join(ISSUED_DIR);
        let fs = self.env.fs().clone();
        self.env
            .blocking(move || {
                let entries = match fs.read_dir(&dir) {
                    Ok(entries) => entries,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                    Err(error) => return Err(io_at("list", &dir)(error)),
                };
                let mut records = Vec::new();
                for entry in entries
                    .into_iter()
                    .filter(|entry| entry.kind == EntryKind::File)
                {
                    let name = entry.name.to_string_lossy();
                    let Some(serial) = name.strip_suffix(".toml") else {
                        continue;
                    };
                    let path = dir.join(&entry.name);
                    let serial = serial
                        .parse()
                        .map_err(|_| invalid(&path, "its name is no serial"))?;
                    let Some(bytes) =
                        read_file(&fs, &path, MAX_FILE).map_err(io_at("read", &path))?
                    else {
                        continue;
                    };
                    records.push(parse_issued(&path, serial, &bytes)?);
                }
                Ok(records)
            })
            .await
    }

    /// Whether a certificate of the node `node` holds at `now` and is not revoked: a join
    /// that would take its number is refused.
    ///
    /// # Errors
    ///
    /// [`StoreError`] if the records or the list of revoked serials can't be read.
    pub async fn node_held(&self, node: NodeId, now: SystemTime) -> Result<bool, StoreError> {
        let revoked = self.revoked().await?;
        if revoked.contains_node(node) {
            return Ok(false);
        }
        Ok(self.issued().await?.iter().any(|record| {
            record.node == node
                && record.validity.not_after > now
                && !revoked.contains(&record.serial)
        }))
    }
}

/// The record of the certificate `serial`, the text `bytes` of the file `path`.
fn parse_issued(path: &Path, serial: Serial, bytes: &[u8]) -> Result<IssuedRecord, StoreError> {
    let text = std::str::from_utf8(bytes).map_err(|_| invalid(path, "not UTF-8 text"))?;
    let table = DeTable::parse(text)
        .map_err(|error| invalid(path, format!("not TOML: {}", error.message())))?;
    let (mut node, mut roles, mut not_before, mut not_after, mut how) =
        (None, None, None, None, None);
    for (name, value) in table.get_ref() {
        let name: &str = name.get_ref();
        let wrong = |why: String| invalid(path, why);
        match (name, value.get_ref()) {
            ("node", DeValue::String(text)) => {
                node = Some(
                    text.parse::<NodeId>()
                        .map_err(|error| wrong(format!("node: {error}")))?,
                );
            }
            ("roles", DeValue::String(text)) => {
                roles = Some(
                    text.parse::<Roles>()
                        .map_err(|error| wrong(format!("roles: {error}")))?,
                );
            }
            ("not_before", DeValue::Integer(n)) => {
                not_before = Some(time_of(name, n).map_err(wrong)?);
            }
            ("not_after", DeValue::Integer(n)) => {
                not_after = Some(time_of(name, n).map_err(wrong)?);
            }
            ("how", DeValue::String(text)) => how = Some(text.to_string()),
            _ => return Err(wrong(format!("{name}: unknown key, or not of its kind"))),
        }
    }
    let missing = |name: &str| invalid(path, format!("{name}: missing"));
    Ok(IssuedRecord {
        serial,
        node: node.ok_or_else(|| missing("node"))?,
        roles: roles.ok_or_else(|| missing("roles"))?,
        validity: Validity {
            not_before: not_before.ok_or_else(|| missing("not_before"))?,
            not_after: not_after.ok_or_else(|| missing("not_after"))?,
        },
        how: how.ok_or_else(|| missing("how"))?,
    })
}
