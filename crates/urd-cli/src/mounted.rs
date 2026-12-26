//! Virtual working copies: folders the machine's daemon mounts (`urd node`, on Linux), whose
//! files it fetches from the server as they are read, and whose changes it keeps in its own
//! folder.
//!
//! The top of one holds `.urd` as a materialized working copy does, a folder the daemon
//! makes, read only, with one file, [`MOUNT_FILE`]: a document `urd.mount.v1` that names the
//! working copy, its repository and the daemon that serves it. A command finds a virtual
//! working copy as it finds a repository, from the working directory up
//! ([`repository::find`](crate::repository::find)), and tells it by that file. In one,
//! `urd status` asks the daemon, and `urd unmount` ends it. `urd commit` has the daemon
//! record its changes, as a materialized working copy records them, and move it onto the
//! changeset; `urd sync` and `urd switch` read on the server where it goes, and have the
//! daemon move it there, merging its changes ([`move_to`]); `urd diff` reads its status
//! from the daemon and its files through the mount. The other commands that need a
//! repository refuse with `virtual-working-copy`, as they don't run there yet.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use urd_env::{EntryKind, Env, File as _, Fs, OpenOptions};
use urd_node::Control;
use urd_proto::node::v1 as pn;
use urd_types::Hash;
use urd_types::id::{ChangesetId, TreeId};

use crate::checkout::Follows;
use crate::commands::status::{StateEntry, bad_answer, id_of, mounted_state};
use crate::failure::{Details, Failure};
use crate::repo::engine_failure;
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

/// What the daemon keeps of a virtual working copy, for a command that moves it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    /// What it follows.
    pub follows: Follows,
    /// The changeset it is on.
    pub changeset: ChangesetId,
    /// The version of what it follows there, as the server gave it: for a ref, how many
    /// times the working copy moved.
    pub version: u64,
}

/// What the daemon `control` keeps of the virtual working copy `mounted`.
///
/// # Errors
///
/// The daemon's failures; `io` if it keeps no such working copy, or gives one that does not
/// read.
pub async fn held(control: &Control, mounted: &Mounted) -> Result<Held, Failure> {
    let location = Location::of_top(mounted.top.clone());
    let listed = control
        .list()
        .await
        .map_err(|error| engine_failure(&error, &location))?;
    let found = listed
        .iter()
        .find(|workspace| workspace.id == mounted.workspace)
        .ok_or_else(|| {
            bad_answer(
                &location,
                &format!("the daemon keeps no working copy {}", mounted.workspace),
            )
        })?;
    held_of(found, &location)
}

/// What the daemon's message `workspace` says of the working copy at `location`.
///
/// # Errors
///
/// `io` if it does not read.
pub fn held_of(workspace: &pn::Workspace, location: &Location) -> Result<Held, Failure> {
    let follows = Follows::parse(&workspace.follows).ok_or_else(|| {
        bad_answer(
            location,
            &format!("it follows {:?}, which names nothing", workspace.follows),
        )
    })?;
    let changeset = id_of(&workspace.changeset)
        .map(ChangesetId::from_hash)
        .map_err(|error| bad_answer(location, &error))?;
    Ok(Held {
        follows,
        changeset,
        version: workspace.version,
    })
}

/// A conflict of a move of a virtual working copy, as a document writes it: the file, how
/// the two sides clash, and what it was at the base, in the working copy and in the
/// changeset moved to (`null` where it was not there).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ConflictEntry {
    /// The file, as a repository path.
    pub path: String,
    /// How the sides clash, as a word: `markers` (the file holds both, between conflict
    /// markers), `binary`, `too-large`, `kind`, `link`, `removed-locally`,
    /// `removed-in-other`, `local-file-other-dir` or `local-dir-other-file`.
    pub kind: &'static str,
    /// The file at the base.
    pub base: Option<StateEntry>,
    /// The file in the working copy.
    pub local: Option<StateEntry>,
    /// The file in the changeset moved to.
    pub other: Option<StateEntry>,
}

impl ConflictEntry {
    /// What a person is told of it: what the working copy holds now, and what to do.
    pub fn text(&self) -> String {
        let what = match self.kind {
            "markers" => "both sides changed it: it holds both, between conflict markers",
            "binary" => "both sides changed it, and it is binary: it holds the working copy's",
            "too-large" => "both sides changed it, too large to merge: it holds the working copy's",
            "kind" => "both sides changed its kind: it holds the working copy's",
            "link" => "both sides changed the link: it holds the working copy's",
            "removed-locally" => "removed here, changed there: it stays removed",
            "removed-in-other" => "changed here, removed there: it holds the working copy's",
            "local-file-other-dir" => "a file here, a folder there: it holds the working copy's",
            "local-dir-other-file" => "a folder here, a file there: it holds the working copy's",
            _ => "the sides clash",
        };
        format!("C  {}: {what}", self.path)
    }
}

/// The word of the kind of conflict `kind`.
fn conflict_word(kind: buffa::EnumValue<pn::ConflictKind>) -> Option<&'static str> {
    use pn::ConflictKind as K;
    let buffa::EnumValue::Known(kind) = kind else {
        return None;
    };
    Some(match kind {
        K::CONFLICT_KIND_MARKERS => "markers",
        K::CONFLICT_KIND_BINARY => "binary",
        K::CONFLICT_KIND_TOO_LARGE => "too-large",
        K::CONFLICT_KIND_KIND => "kind",
        K::CONFLICT_KIND_LINK => "link",
        K::CONFLICT_KIND_REMOVED_LOCALLY => "removed-locally",
        K::CONFLICT_KIND_REMOVED_IN_OTHER => "removed-in-other",
        K::CONFLICT_KIND_LOCAL_FILE_OTHER_DIR => "local-file-other-dir",
        K::CONFLICT_KIND_LOCAL_DIR_OTHER_FILE => "local-dir-other-file",
        K::CONFLICT_KIND_UNSPECIFIED => return None,
    })
}

/// What a move of a virtual working copy did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MovedTo {
    /// The files whose changes in the working copy were merged with those of the changeset
    /// moved to, as repository paths.
    pub merged: Vec<String>,
    /// The conflicts.
    pub conflicts: Vec<ConflictEntry>,
}

/// Has the daemon `control` move the virtual working copy `mounted`, on `from`, to `to`,
/// whose root tree is `tree`, at the version `version` of what it follows, merging its
/// changes; following `follows` from there if given.
///
/// # Errors
///
/// `changed-during-call` if the working copy is no longer on `from`, as when another
/// command moved it meanwhile; the daemon's failures; `io` for an answer that does not
/// read.
pub async fn move_to(
    control: &Control,
    mounted: &Mounted,
    from: ChangesetId,
    (to, tree, version): (ChangesetId, TreeId, u64),
    follows: Option<&Follows>,
) -> Result<MovedTo, Failure> {
    let location = Location::of_top(mounted.top.clone());
    let bytes = |hash: Hash| hash.as_bytes().to_vec();
    let request = pn::MoveRequest {
        workspace: mounted.workspace.clone(),
        from: bytes(from.hash()),
        changeset: bytes(to.hash()),
        root_tree: bytes(tree.hash()),
        version,
        follows: follows.map_or_else(String::new, ToString::to_string),
        ..Default::default()
    };
    let answer = control
        .move_to(request)
        .await
        .map_err(|error| engine_failure(&error, &location))?;
    if let Some(refused) = answer.refused.as_option() {
        return Err(Failure::new(
            format!("{}: {}", mounted.top.display(), refused.message),
            Some("run the command again".to_owned()),
            Details::ChangedDuringCall {},
        ));
    }
    let mut conflicts = Vec::with_capacity(answer.conflicts.len());
    for conflict in &answer.conflicts {
        let state = |state: Option<&pn::FileState>| {
            state
                .map(mounted_state)
                .transpose()
                .map_err(|error| bad_answer(&location, &error))
        };
        let kind = conflict_word(conflict.kind)
            .ok_or_else(|| bad_answer(&location, &"a conflict of no kind it knows"))?;
        let base = state(conflict.base.as_option())?;
        let local = state(conflict.local.as_option())?;
        let other = state(conflict.other.as_option())?;
        conflicts.push(ConflictEntry {
            path: conflict.path.clone(),
            kind,
            base,
            local,
            other,
        });
    }
    Ok(MovedTo {
        merged: answer.merged,
        conflicts,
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
            "in a virtual working copy, `urd status`, `urd diff`, `urd commit`, `urd sync`, \
             `urd switch` and `urd unmount` work; for the others, clone with --materialized"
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
