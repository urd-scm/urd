//! The files of the cluster, in a node's data folder, under `cluster/`.
//!
//! | Name | What it holds | On | Mode on Unix |
//! |---|---|---|---|
//! | `cluster/` | what follows | every node | 0700 |
//! | `authority.pem` | the authority's certificate, which every link is checked against | every node | |
//! | `node.toml` | the node's certificate and private key, when it holds, and where it renews | every node | 0600 |
//! | `revoked` | the serials of revoked certificates, and the nodes removed (see [`crate::revoked`]) | every node | |
//! | `authority/` | what follows | the authority's node | 0700 |
//! | `authority/key.pem` | the authority's private key | the authority's node | 0600 |
//! | `authority/tokens/` | a record per join token: `<id>.token` until it is used, then `<id>.used` (see [`TokenStore`]) | the authority's node | 0700, its files 0600 |
//! | `authority/issued/` | a record per certificate made, `<serial>.toml`: its node, roles and time | the authority's node | 0700 |
//!
//! A file is written whole or not at all: to a draft beside it, synced, renamed over it,
//! and its directory synced. A private file's draft is made new, readable and writable by
//! its owner alone, before a byte of it is written: on Unix its mode is 0600, in a
//! directory of mode 0700. Windows keeps no such modes: there a file takes the access
//! rules of its directory, which a data folder in its owner's profile closes to the other
//! users, as for every private file of the workspace (see [`urd_env::Fs::make_dir_private`]).
//!
//! **No key is logged or shown**: a file that does not read is refused with its path and
//! why, never with what it holds.

use std::fmt::{self, Write as _};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;
use toml::de::{DeTable, DeValue};
use urd_env::{Env, File as _, Fs, OpenOptions};
use zeroize::Zeroizing;

use crate::authority::{Authority, Validity};
use crate::key::SecretKey;
use crate::link::Identity;
use crate::node::NodeId;
use crate::peer::Serial;
use crate::pem;
use crate::revoked::{self, NODE_LINE, Revoked};

pub use crate::issued::IssuedRecord;
pub use crate::tokens::{Granted, TokenError, TokenStore};

/// The directory of the cluster, in a data folder.
pub const CLUSTER_DIR: &str = "cluster";

/// The authority's certificate, in the cluster's directory.
pub const AUTHORITY_CERT: &str = "authority.pem";

/// The node's certificate and key, in the cluster's directory.
pub const NODE_FILE: &str = "node.toml";

/// The revoked serials, in the cluster's directory.
pub const REVOKED_FILE: &str = "revoked";

/// The authority's own directory, in the cluster's.
pub const AUTHORITY_DIR: &str = "authority";

/// The authority's private key, in its directory.
pub const AUTHORITY_KEY: &str = "key.pem";

/// The most bytes read of a file of the cluster.
pub(crate) const MAX_FILE: u64 = 1 << 20;

/// Why a file of the cluster could not be read or written.
#[derive(Debug)]
#[non_exhaustive]
pub enum StoreError {
    /// The disk failed.
    Io {
        /// What was being done.
        doing: &'static str,
        /// The file or directory.
        path: PathBuf,
        /// How it failed.
        error: io::Error,
    },
    /// A file does not read.
    Invalid {
        /// The file.
        path: PathBuf,
        /// What is wrong, never what it holds.
        why: String,
    },
    /// The file to make is there already.
    Exists {
        /// The file.
        path: PathBuf,
    },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { doing, path, error } => {
                write!(f, "can't {doing} {}: {error}", path.display())
            }
            Self::Invalid { path, why } => write!(f, "{}: {why}", path.display()),
            Self::Exists { path } => write!(f, "{} is there already", path.display()),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// The error of `doing` to `path`.
pub(crate) fn io_at(doing: &'static str, path: &Path) -> impl FnOnce(io::Error) -> StoreError {
    let path = path.to_path_buf();
    move |error| StoreError::Io { doing, path, error }
}

/// The error of the file `path`, which does not read for `why`.
pub(crate) fn invalid(path: &Path, why: impl Into<String>) -> StoreError {
    StoreError::Invalid {
        path: path.to_path_buf(),
        why: why.into(),
    }
}

/// The node's certificate and key, as `node.toml` keeps them, and where it renews.
#[derive(Debug)]
pub struct NodeFile {
    /// The certificate and key.
    pub identity: Identity,
    /// The address of the authority's node, where the node renews its certificate, as
    /// `host:port`; empty on the authority's node, which renews its own.
    pub authority: String,
    /// The authority's node, which the link of a renewal must reach; none on that node.
    pub authority_node: Option<NodeId>,
}

/// The files of the cluster in one data folder, through one environment.
#[derive(Clone, Debug)]
pub struct Files<E: Env> {
    pub(crate) env: E,
    pub(crate) dir: PathBuf,
}

impl<E: Env> Files<E> {
    /// The files of the cluster of the data folder `data`.
    pub fn new(env: E, data: &Path) -> Self {
        Self {
            env,
            dir: data.join(CLUSTER_DIR),
        }
    }

    /// The cluster's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The directory of the authority's own files.
    pub(crate) fn authority_dir(&self) -> PathBuf {
        self.dir.join(AUTHORITY_DIR)
    }

    /// Makes the authority's files: its key, then its certificate, the directories private.
    ///
    /// # Errors
    ///
    /// [`StoreError::Exists`] if the folder has an authority already; [`StoreError::Io`]
    /// if the disk fails.
    pub async fn make_authority(&self, authority: &Authority) -> Result<(), StoreError> {
        let (fs, dir) = (self.env.fs().clone(), self.dir.clone());
        let (key, cert) = (authority.key_pem(), authority.cert_pem());
        self.env
            .blocking(move || {
                let key_file = dir.join(AUTHORITY_DIR).join(AUTHORITY_KEY);
                for path in [&key_file, &dir.join(AUTHORITY_CERT)] {
                    if read_file(&fs, path, MAX_FILE)
                        .map_err(io_at("look at", path))?
                        .is_some()
                    {
                        return Err(StoreError::Exists { path: path.clone() });
                    }
                }
                make_private_dirs(&fs, &dir.join(AUTHORITY_DIR))?;
                write_whole(&fs, &key_file, key.as_bytes(), true)?;
                write_whole(&fs, &dir.join(AUTHORITY_CERT), cert.as_bytes(), false)
            })
            .await
    }

    /// The authority, its key and its certificate; none if this node does not hold it.
    ///
    /// # Errors
    ///
    /// [`StoreError`] if a file can't be read or does not read, or the key is not the
    /// certificate's.
    pub async fn authority(&self) -> Result<Option<Authority>, StoreError> {
        let key_file = self.authority_dir().join(AUTHORITY_KEY);
        let Some(key) = self.read(&key_file).await? else {
            return Ok(None);
        };
        let cert_file = self.dir.join(AUTHORITY_CERT);
        let cert = self
            .read(&cert_file)
            .await?
            .ok_or_else(|| invalid(&cert_file, "missing, beside the authority's key"))?;
        Authority::from_pem(&cert, &key)
            .map(Some)
            .map_err(|error| invalid(&key_file, error.to_string()))
    }

    /// The authority's certificate, which every node keeps; none if the node is in no
    /// cluster.
    ///
    /// # Errors
    ///
    /// [`StoreError`] if it can't be read or holds no certificate.
    pub async fn authority_cert(&self) -> Result<Option<CertificateDer<'static>>, StoreError> {
        let file = self.dir.join(AUTHORITY_CERT);
        let Some(text) = self.read(&file).await? else {
            return Ok(None);
        };
        CertificateDer::from_pem_slice(&text)
            .map(Some)
            .map_err(|_| invalid(&file, "no certificate in PEM"))
    }

    /// Writes the authority's certificate `cert`, as a node that joined keeps it.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the disk fails.
    pub async fn write_authority_cert(&self, cert: &CertificateDer<'_>) -> Result<(), StoreError> {
        let (fs, dir) = (self.env.fs().clone(), self.dir.clone());
        let text = pem::encode(pem::CERTIFICATE, cert).to_string();
        self.env
            .blocking(move || {
                make_private_dirs(&fs, &dir)?;
                write_whole(&fs, &dir.join(AUTHORITY_CERT), text.as_bytes(), false)
            })
            .await
    }

    /// The node's certificate and key; none if it has none.
    ///
    /// # Errors
    ///
    /// [`StoreError`] if the file can't be read or does not read.
    pub async fn node(&self) -> Result<Option<NodeFile>, StoreError> {
        let file = self.dir.join(NODE_FILE);
        let Some(bytes) = self.read(&file).await? else {
            return Ok(None);
        };
        let text = std::str::from_utf8(&bytes).map_err(|_| invalid(&file, "not UTF-8 text"))?;
        parse_node(text)
            .map(Some)
            .map_err(|why| invalid(&file, why))
    }

    /// Writes the node's certificate and key, `node`, in its private file, whole.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the disk fails: then the file is as it was.
    pub async fn write_node(&self, node: &NodeFile) -> Result<(), StoreError> {
        let (fs, dir) = (self.env.fs().clone(), self.dir.clone());
        let text = node_text(node);
        self.env
            .blocking(move || {
                make_private_dirs(&fs, &dir)?;
                write_whole(&fs, &dir.join(NODE_FILE), text.as_bytes(), true)
            })
            .await
    }

    /// The revoked serials; none if the node has no list.
    ///
    /// # Errors
    ///
    /// [`StoreError`] if the list can't be read or a line holds no serial.
    pub async fn revoked(&self) -> Result<Revoked, StoreError> {
        let file = self.dir.join(REVOKED_FILE);
        let Some(bytes) = self.read(&file).await? else {
            return Ok(Revoked::none());
        };
        let text = std::str::from_utf8(&bytes).map_err(|_| invalid(&file, "not UTF-8 text"))?;
        Revoked::parse(text).map_err(|error| invalid(&file, error.to_string()))
    }

    /// Adds the serials `serials` to the list, each with its comment, written whole; gives
    /// how many were not there.
    ///
    /// # Errors
    ///
    /// [`StoreError`] if the list can't be read, or written: then it is as it was.
    pub async fn revoke(&self, serials: Vec<(Serial, String)>) -> Result<usize, StoreError> {
        self.change_list(serials, |_, _| {}).await
    }

    /// Removes the node `node` from the cluster: adds it to the list, with its serials
    /// `serials`, each with its comment, written whole; gives how many serials were not
    /// there. Every certificate of the node is refused from then on, whatever its serial.
    ///
    /// # Errors
    ///
    /// [`StoreError`] if the list can't be read, or written: then it is as it was.
    pub async fn remove_node(
        &self,
        node: NodeId,
        serials: Vec<(Serial, String)>,
    ) -> Result<usize, StoreError> {
        let at = crate::authority::utc(self.env.now());
        self.change_list(serials, |text, list| {
            if list.insert_node(node) {
                // Writing to a string never fails.
                let _ = writeln!(text, "{NODE_LINE}{node}  # removed {at}");
            }
        })
        .await
    }

    /// Takes the node `node` out of the list, for a new join of it, and adds its serials
    /// `serials`, each with its comment, so that no certificate made for it before opens
    /// anything again; written whole. Gives whether the node was removed.
    ///
    /// # Errors
    ///
    /// [`StoreError`] if the list can't be read, or written: then it is as it was.
    pub async fn readmit_node(
        &self,
        node: NodeId,
        serials: Vec<(Serial, String)>,
    ) -> Result<bool, StoreError> {
        let mut was = false;
        let gone = format!("{NODE_LINE}{node}");
        self.change_list(serials, |text, list| {
            was = list.contains_node(node);
            if was {
                let kept: String = text
                    .split_inclusive('\n')
                    .filter(|line| {
                        line.split_once('#')
                            .map_or(*line, |(before, _)| before)
                            .trim()
                            != gone
                    })
                    .collect();
                *text = kept;
            }
        })
        .await?;
        Ok(was)
    }

    /// Adds the serials `serials` to the list, each with its comment, after `change` saw
    /// the text and the list, written whole; gives how many serials were not there.
    async fn change_list(
        &self,
        serials: Vec<(Serial, String)>,
        change: impl FnOnce(&mut String, &mut Revoked),
    ) -> Result<usize, StoreError> {
        let mut seen = self.revoked().await?;
        let file = self.dir.join(REVOKED_FILE);
        let mut text = match self.read(&file).await? {
            Some(bytes) => {
                String::from_utf8(bytes.to_vec()).map_err(|_| invalid(&file, "not UTF-8 text"))?
            }
            None => revoked::HEADER.to_owned(),
        };
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        change(&mut text, &mut seen);
        let mut added = 0;
        for (serial, comment) in serials {
            let line = format!("{serial}  # {comment}\n");
            if seen.insert(serial) {
                text.push_str(&line);
                added += 1;
            }
        }
        let (fs, dir) = (self.env.fs().clone(), self.dir.clone());
        self.env
            .blocking(move || {
                make_private_dirs(&fs, &dir)?;
                write_whole(&fs, &dir.join(REVOKED_FILE), text.as_bytes(), false)
            })
            .await?;
        Ok(added)
    }

    /// The bytes of the file `path`, of at most [`MAX_FILE`] bytes, wiped from memory once
    /// dropped; none if it is missing.
    pub(crate) async fn read(&self, path: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, StoreError> {
        let (fs, at) = (self.env.fs().clone(), path.to_path_buf());
        self.env
            .blocking(move || read_file(&fs, &at, MAX_FILE))
            .await
            .map_err(io_at("read", path))
    }
}

/// The text of `node.toml` for `node`: what the certificate names, in comments, for the
/// eyes of whoever reads it; then the times, the address, the certificate and the key.
fn node_text(node: &NodeFile) -> Zeroizing<String> {
    let identity = &node.identity;
    let validity = identity.validity();
    let cert = pem::encode(pem::CERTIFICATE, identity.cert());
    let key = identity.key().to_pem();
    let mut text = Zeroizing::new(String::with_capacity(cert.len() + key.len() + 1024));
    // Writing to a string never fails.
    let _ = write!(
        *text,
        "# The certificate of this node in its cluster, and its private key: for this node's \
         eyes only.\n\
         # node {node}, roles {roles}, serial {serial}\n\
         not_before = {not_before}\n\
         not_after = {not_after}\n\
         authority = {authority}\n\
         {authority_node}\
         cert = \"\"\"\n",
        node = identity.peer().node,
        roles = identity.peer().roles,
        serial = identity.peer().serial,
        not_before = seconds(validity.not_before),
        not_after = seconds(validity.not_after),
        authority = quoted(&node.authority),
        authority_node = node
            .authority_node
            .map_or_else(String::new, |id| format!("authority_node = \"{id}\"\n")),
    );
    text.push_str(&cert);
    text.push_str("\"\"\"\nkey = \"\"\"\n");
    text.push_str(&key);
    text.push_str("\"\"\"\n");
    text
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

/// The node's certificate and key that the text `text` of `node.toml` gives.
fn parse_node(text: &str) -> Result<NodeFile, String> {
    let table = DeTable::parse(text).map_err(|error| format!("not TOML: {}", error.message()))?;
    let (mut not_before, mut not_after, mut authority) = (None, None, None);
    let mut authority_node = None;
    let (mut cert, mut key) = (None, None);
    for (name, value) in table.get_ref() {
        let name: &str = name.get_ref();
        match (name, value.get_ref()) {
            ("not_before", DeValue::Integer(n)) => not_before = Some(time_of(name, n)?),
            ("not_after", DeValue::Integer(n)) => not_after = Some(time_of(name, n)?),
            ("authority", DeValue::String(text)) => authority = Some(text.to_string()),
            ("authority_node", DeValue::String(text)) => {
                authority_node = Some(
                    text.parse::<NodeId>()
                        .map_err(|error| format!("authority_node: {error}"))?,
                );
            }
            ("cert", DeValue::String(text)) => {
                cert = Some(
                    CertificateDer::from_pem_slice(text.as_bytes())
                        .map_err(|_| "cert: no certificate in PEM".to_owned())?,
                );
            }
            ("key", DeValue::String(text)) => {
                key = Some(
                    SecretKey::from_pem(text.as_bytes())
                        .map_err(|error| format!("key: {error}"))?,
                );
            }
            ("not_before" | "not_after" | "authority" | "authority_node" | "cert" | "key", _) => {
                return Err(format!("{name}: not of its kind"));
            }
            _ => return Err(format!("{name}: unknown key")),
        }
    }
    let validity = Validity {
        not_before: not_before.ok_or("not_before: missing")?,
        not_after: not_after.ok_or("not_after: missing")?,
    };
    let identity = Identity::new(
        cert.ok_or("cert: missing")?,
        key.ok_or("key: missing")?,
        validity,
    )
    .map_err(|error| error.to_string())?;
    Ok(NodeFile {
        identity,
        authority: authority.ok_or("authority: missing")?,
        authority_node,
    })
}

/// The time the integer `n` of the key `name` gives, in seconds since 1970.
pub(crate) fn time_of(name: &str, n: &toml::de::DeInteger<'_>) -> Result<SystemTime, String> {
    u64::from_str_radix(n.as_str(), n.radix())
        .map(|seconds| UNIX_EPOCH + Duration::from_secs(seconds))
        .map_err(|_| format!("{name}: not a number of seconds since 1970"))
}

/// `at` in seconds since 1970.
pub(crate) fn seconds(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Makes `dir` and the parents it lacks, private, each made durable in its parent.
pub(crate) fn make_private_dirs<F: Fs>(fs: &F, dir: &Path) -> Result<(), StoreError> {
    let mut made = Vec::new();
    let mut here = Some(dir);
    while let Some(at) = here {
        match fs.metadata(at) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                made.push(at.to_path_buf());
                here = at.parent();
            }
            Err(error) => return Err(io_at("look at", at)(error)),
        }
    }
    fs.create_dir_all(dir).map_err(io_at("make", dir))?;
    fs.make_dir_private(dir)
        .map_err(io_at("make private", dir))?;
    for at in made.iter().rev() {
        let parent = at.parent().unwrap_or(Path::new(""));
        if !parent.as_os_str().is_empty() {
            fs.sync_dir(parent).map_err(io_at("sync", parent))?;
        }
    }
    Ok(())
}

/// Writes `bytes` as the file `path`, whole or not at all: to a draft beside it, synced,
/// renamed over it, and the directory synced. If `private`, the draft is made new,
/// readable by its owner alone, before a byte is written in it, a draft left by a write cut
/// short removed first.
pub(crate) fn write_whole<F: Fs>(
    fs: &F,
    path: &Path,
    bytes: &[u8],
    private: bool,
) -> Result<(), StoreError> {
    let mut draft = path.as_os_str().to_owned();
    draft.push(".new");
    let draft = PathBuf::from(draft);
    match fs.remove_file(&draft) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_at("remove", &draft)(error)),
    }
    let options = OpenOptions {
        private,
        ..OpenOptions::create_new()
    };
    let file = fs.open(&draft, &options).map_err(io_at("write", &draft))?;
    file.write_all_at(bytes, 0)
        .and_then(|()| file.sync_data())
        .map_err(io_at("write", &draft))?;
    drop(file);
    fs.rename(&draft, path).map_err(io_at("write", path))?;
    let parent = path.parent().unwrap_or(Path::new(""));
    if !parent.as_os_str().is_empty() {
        fs.sync_dir(parent).map_err(io_at("sync", parent))?;
    }
    Ok(())
}

/// The bytes of the file `path`, of at most `max` bytes, wiped from memory once dropped;
/// none if it is missing.
pub(crate) fn read_file<F: Fs>(
    fs: &F,
    path: &Path,
    max: u64,
) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
    let file = match fs.open(path, &OpenOptions::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let len = file.len()?;
    if len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{len} bytes, more than the {max} read"),
        ));
    }
    let mut bytes = Zeroizing::new(vec![0; usize::try_from(len).unwrap_or(usize::MAX)]);
    file.read_exact_at(&mut bytes, 0)?;
    Ok(Some(bytes))
}
