//! Virtual working copies: folders the machine's daemon mounts (`urd node`, on Linux), whose
//! files it fetches from the server as they are read, and whose changes it keeps in its own
//! folder.
//!
//! The top of one holds `.urd` as a materialized working copy does, a folder the daemon
//! makes, read only, with one file, [`MOUNT_FILE`]: a document `urd.mount.v1` that names the
//! working copy, its repository and the daemon that serves it. A command finds a virtual
//! working copy as it finds a repository, from the working directory up
//! ([`repository::find`](crate::repository::find)), and tells it by that file. In one,
//! `urd status` asks the daemon, and `urd unmount` ends it; the other commands that need a
//! repository refuse with `virtual-working-copy`, as they don't run there yet.

use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use urd_env::{EntryKind, Env, File as _, Fs, OpenOptions};
use urd_node::Control;

use crate::failure::{Details, Failure};
use crate::repository::Location;

/// The file in `.urd` of a virtual working copy that names it.
pub const MOUNT_FILE: &str = "mount";

/// The schema of [`MOUNT_FILE`].
pub const MOUNT_SCHEMA: &str = "urd.mount.v1";

/// The most bytes [`MOUNT_FILE`] holds: more is no file of a daemon's.
const MOUNT_FILE_LIMIT: u64 = 64 << 10;

/// A virtual working copy, as its [`MOUNT_FILE`] names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mounted {
    /// Its top.
    pub top: PathBuf,
    /// Its id, at its daemon.
    pub workspace: String,
    /// Its repository's URL.
    pub url: String,
    /// The folder of the daemon that serves it.
    pub node: PathBuf,
}

/// What [`MOUNT_FILE`] says.
#[derive(Deserialize)]
struct MountFile {
    schema: String,
    workspace: String,
    url: String,
    node: PathBuf,
}

/// The virtual working copy whose repository was found at `location`, if it is one: its
/// `.urd` holds a file [`MOUNT_FILE`].
///
/// A mount whose daemon died answers nothing but `ENOTCONN`: then the machine's daemon, in
/// the folder `node` (see [`node::folder`](crate::node::folder)), mounts it again when it
/// starts. If one runs, its list of working copies is asked, which it gives once it mounted
/// them again, and the file read again.
///
/// # Errors
///
/// `no-daemon` for a mount whose daemon died, if none runs in `node`; `io` if the disk
/// fails, or the file is not one a daemon writes.
pub async fn of<E: Env>(
    env: &E,
    node: Option<&Path>,
    location: &Location,
) -> Result<Option<Mounted>, Failure> {
    let path = location.dir.join(MOUNT_FILE);
    let read = match read(env, &path).await {
        Err(error) if error.kind() == io::ErrorKind::NotConnected => {
            let dead = || {
                let mut failure = no_daemon(node, "a virtual working copy");
                failure.message =
                    format!("the daemon that mounted {} stopped", location.top.display());
                failure.hint = Some(
                    "start it again with `urd node`: it mounts the working copy again".to_owned(),
                );
                failure
            };
            let node = node.ok_or_else(dead)?;
            let Some(found) = urd_node::find(env, node)
                .await
                .map_err(|error| Failure::io("can't look for the daemon", Some(node), &error))?
            else {
                return Err(dead());
            };
            // Answered once the daemon mounted again what it keeps.
            let listed = match urd_node::control(env, &found) {
                Ok(control) => control.list().await.ok(),
                Err(_) => None,
            };
            if listed.is_none() {
                return Err(dead());
            }
            read(env, &path).await
        }
        // The folder changed between the search and now, as when a daemon that just started
        // unmounts the dead mount there before it mounts it again: once it has, the file is
        // read again.
        Ok(None)
            if cfg!(target_os = "linux")
                && gone(env, &location.dir).await
                && keeps(env, node, &location.top).await =>
        {
            read(env, &path).await
        }
        read => read,
    };
    let Some(bytes) = read.map_err(|error| Failure::io("can't read", Some(&path), &error))? else {
        return Ok(None);
    };
    let file: MountFile = serde_json::from_slice(&bytes).map_err(|error| {
        Failure::io(
            "can't read",
            Some(&path),
            &io::Error::new(io::ErrorKind::InvalidData, error.to_string()),
        )
    })?;
    if file.schema != MOUNT_SCHEMA {
        return Err(Failure::io(
            "can't read",
            Some(&path),
            &io::Error::new(
                io::ErrorKind::InvalidData,
                format!("a document {}, not {MOUNT_SCHEMA}", file.schema),
            ),
        ));
    }
    Ok(Some(Mounted {
        top: location.top.clone(),
        workspace: file.workspace,
        url: file.url,
        node: file.node,
    }))
}

/// Whether a working copy that the machine's daemon, in the folder `node`, keeps mounted
/// holds `dir`, once the daemon mounted again those it keeps: as a daemon that just started
/// does, while a command finds an empty folder there. Asked only where no repository was
/// found, only of an empty folder, so that a command outside any working copy doesn't call
/// the daemon, and only on Linux.
pub async fn remounted<E: Env>(env: &E, node: Option<&Path>, dir: &Path) -> bool {
    if !cfg!(target_os = "linux") || node.is_none() {
        return false;
    }
    let (fs, at) = (env.fs().clone(), dir.to_path_buf());
    let empty = env
        .blocking(move || fs.read_dir(&at).is_ok_and(|entries| entries.is_empty()))
        .await;
    empty && keeps(env, node, dir).await
}

/// Whether the directory `dir` is gone.
async fn gone<E: Env>(env: &E, dir: &Path) -> bool {
    let (fs, at) = (env.fs().clone(), dir.to_path_buf());
    env.blocking(move || {
        fs.metadata(&at)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    })
    .await
}

/// Whether a working copy that the machine's daemon, in the folder `node`, keeps mounted
/// holds `dir`, once the daemon mounted again those it keeps; only on Linux.
async fn keeps<E: Env>(env: &E, node: Option<&Path>, dir: &Path) -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let Some(node) = node else {
        return false;
    };
    let Ok(Some(found)) = urd_node::find(env, node).await else {
        return false;
    };
    let Ok(control) = urd_node::control(env, &found) else {
        return false;
    };
    // Answered once the daemon mounted again what it keeps.
    control.list().await.is_ok_and(|listed| {
        listed
            .iter()
            .any(|workspace| workspace.mounted && dir.starts_with(&workspace.top))
    })
}

/// The bytes of the file [`MOUNT_FILE`] at `path`; `None` if there is no such file, or it
/// is too large to be one a daemon writes.
async fn read<E: Env>(env: &E, path: &Path) -> io::Result<Option<Vec<u8>>> {
    let (fs, path) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || -> io::Result<Option<Vec<u8>>> {
        match fs.metadata(&path) {
            Ok(found) if found.kind == EntryKind::File && found.len <= MOUNT_FILE_LIMIT => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let file = fs.open(&path, &OpenOptions::read_only())?;
        // The daemon gives the file's length as its size: read up to the bound.
        let mut bytes = vec![0; usize::try_from(MOUNT_FILE_LIMIT).unwrap_or(usize::MAX)];
        let mut len = 0;
        loop {
            let read = file.read_at(&mut bytes[len..], len as u64)?;
            if read == 0 || len + read == bytes.len() {
                len += read;
                break;
            }
            len += read;
        }
        bytes.truncate(len);
        Ok(Some(bytes))
    })
    .await
}

/// The client of the service of the daemon whose folder is `node`.
///
/// # Errors
///
/// `no-daemon` if none runs there; `io` if its folder can't be read.
pub async fn control<E: Env>(env: &E, node: &Path) -> Result<Control, Failure> {
    let found = urd_node::find(env, node)
        .await
        .map_err(|error| Failure::io("can't look for the daemon", Some(node), &error))?
        .ok_or_else(|| no_daemon(Some(node), "a virtual working copy"))?;
    urd_node::control(env, &found).map_err(|error| {
        Failure::io(
            "can't reach the daemon",
            Some(node),
            &io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{}: {}", error.url, error.why),
            ),
        )
    })
}

/// The failure of a command that does not run yet in the virtual working copy `top`.
pub fn refused(top: &Path) -> Failure {
    Failure::new(
        format!(
            "{} is a virtual working copy, which this command does not work in yet",
            top.display()
        ),
        Some(
            "in a virtual working copy, `urd status` and `urd unmount` work; for the others, \
             clone with --materialized"
                .to_owned(),
        ),
        Details::VirtualWorkingCopy {
            top: top.to_path_buf(),
        },
    )
}

/// The failure of a command that needs the machine's daemon, with none running in `dir`;
/// `None` if the daemon is turned off.
pub fn no_daemon(dir: Option<&Path>, what: &str) -> Failure {
    let message = match dir {
        Some(dir) => format!(
            "{what} needs the daemon of the machine, and none runs in {}",
            dir.display()
        ),
        None => format!("{what} needs the daemon of the machine, and URD_NODE turns it off"),
    };
    Failure::new(
        message,
        Some("start it with `urd node`, or clone with --materialized".to_owned()),
        Details::NoDaemon {
            dir: dir.map(Path::to_path_buf),
        },
    )
}
