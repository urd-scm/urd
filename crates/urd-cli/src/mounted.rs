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
//! daemon move it there, merging its changes ([`move_to`]), with the commands the user
//! allows, each whole ([`allowed`]); `urd diff` reads its status from the daemon and its files through
//! the mount, and the trees it compares with on the server. The conflicts the head holds
//! show as a materialized working copy writes them, the daemon keeping their record:
//! `urd status` lists them apart, `urd commit` refuses a change at them, and `urd resolve`
//! has the daemon settle them. The other commands that need a repository refuse with
//! `virtual-working-copy`, as they don't run there yet.
//!
//! # Not mounted
//!
//! Under the mount, in the folder itself, the daemon keeps `.urd` too, with one file,
//! [`UNMOUNTED_FILE`]: a document `urd.unmounted.v1` that names the working copy and the
//! daemon ([`Marker`]). The mount hides it. While the working copy is not mounted, as
//! before its daemon starts, or after it stopped, the search for a repository stops at the
//! folder, as at any `.urd`, rather than going on to a working copy above it; and a command
//! that needs the working copy refuses with `not-mounted`, which says why, as its daemon
//! does if it runs ([`of`]). `urd unmount` still works there, as does `urd node`. The walk
//! up costs nothing more, as it stops at the first `.urd` already; the marker is looked for
//! once, in the `.urd` found, where it holds no [`MOUNT_FILE`].

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use urd_engine::RepoApi as _;
use urd_env::{EntryKind, Env, File as _, Fs, OpenOptions};
use urd_node::Control;
use urd_node::commands::{Allowed, REGENERATE_LIMIT};
use urd_proto::node::v1 as pn;
use urd_rpc::RemoteClient;
use urd_types::Hash;
use urd_types::agent::Agent;
use urd_types::id::{ChangesetId, TreeId};

use crate::checkout::Follows;
use crate::commands::status::{StateEntry, bad_answer, id_of, mounted_state};
use crate::conflicts::{HeldEntry, WhyEntry};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::repo::engine_failure;
use crate::repository::{DIR_NAME, Location};

/// The file in `.urd` of a virtual working copy that names it.
pub const MOUNT_FILE: &str = "mount";

/// The schema of [`MOUNT_FILE`].
pub const MOUNT_SCHEMA: &str = "urd.mount.v1";

/// The file in `.urd` of a virtual working copy's folder, under its mount, that names it
/// while it is not mounted: the mount hides it while it is.
pub const UNMOUNTED_FILE: &str = "unmounted";

/// The schema of [`UNMOUNTED_FILE`].
pub const UNMOUNTED_SCHEMA: &str = "urd.unmounted.v1";

/// The most bytes [`MOUNT_FILE`] or [`UNMOUNTED_FILE`] holds: more is no file of a
/// daemon's.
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

/// What [`MOUNT_FILE`] says, past its schema.
#[derive(Deserialize)]
struct MountFile {
    workspace: String,
    url: String,
    node: PathBuf,
}

/// A virtual working copy that is not mounted, as the file [`UNMOUNTED_FILE`] under its
/// mount names it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Marker {
    /// Its id, at its daemon.
    pub workspace: String,
    /// The folder of the daemon that keeps it, which mounts it again when it starts.
    pub node: PathBuf,
}

/// Why a virtual working copy is not mounted, as its daemon says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Why {
    /// Its daemon does not run.
    Stopped,
    /// Its daemon keeps it, and could not mount it: why, in its words.
    Failed(String),
    /// Its daemon keeps no working copy there: as when its folder was emptied.
    Forgotten,
    /// Its daemon says it is mounted, where the command does not see it: in another
    /// namespace of mounts.
    Unseen,
}

/// The virtual working copy whose repository was found at `location`, if it is one: its
/// `.urd` holds a file [`MOUNT_FILE`].
///
/// A mount whose daemon died answers nothing but `ENOTCONN`: then the machine's daemon, in
/// the folder `node` (see [`node::folder`](crate::node::folder)), mounts it again when it
/// starts. If one runs, its list of working copies is asked, which it gives once it mounted
/// them again, and the file read again.
///
/// One that is not mounted holds [`UNMOUNTED_FILE`] instead. Then its daemon, the one the
/// marker names, is asked in the same way, and the file read again if it mounted it.
///
/// # Errors
///
/// `no-daemon` for a mount whose daemon died, if none runs in `node`; `not-mounted` for a
/// working copy that is not mounted; `io` if the disk fails, or a file is not one a daemon
/// writes.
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
        // No mount: a marker under one says that there should be.
        return match marker(env, location).await? {
            Some(marker) => mounted_again(env, location, &marker).await.map(Some),
            None => Ok(None),
        };
    };
    mounted_of(location, &path, &bytes).map(Some)
}

/// The virtual working copy at `location` whose [`MOUNT_FILE`], at `path`, holds `bytes`.
///
/// # Errors
///
/// `io` if they are not a document a daemon writes.
fn mounted_of(location: &Location, path: &Path, bytes: &[u8]) -> Result<Mounted, Failure> {
    let file: MountFile = document(path, bytes, MOUNT_SCHEMA)?;
    Ok(Mounted {
        top: location.top.clone(),
        workspace: file.workspace,
        url: file.url,
        node: file.node,
    })
}

/// The document of the schema `schema` that the file at `path` holds, as `bytes`.
///
/// # Errors
///
/// `io` if they are not one.
fn document<T: DeserializeOwned>(path: &Path, bytes: &[u8], schema: &str) -> Result<T, Failure> {
    #[derive(Deserialize)]
    struct Schema {
        schema: String,
    }
    let bad = |why: String| {
        Failure::io(
            "can't read",
            Some(path),
            &io::Error::new(io::ErrorKind::InvalidData, why),
        )
    };
    let found: Schema = serde_json::from_slice(bytes).map_err(|error| bad(error.to_string()))?;
    if found.schema != schema {
        return Err(bad(format!("a document {}, not {schema}", found.schema)));
    }
    serde_json::from_slice(bytes).map_err(|error| bad(error.to_string()))
}

/// The marker under the mount of the virtual working copy whose repository was found at
/// `location`, if it is one: its `.urd` holds a file [`UNMOUNTED_FILE`]. Read whether it is
/// mounted or not: a mount shows none.
///
/// # Errors
///
/// `io` if the disk fails, or the file is not one a daemon writes.
pub async fn marker<E: Env>(env: &E, location: &Location) -> Result<Option<Marker>, Failure> {
    let path = location.dir.join(UNMOUNTED_FILE);
    let read = read(env, &path).await;
    match read.map_err(|error| Failure::io("can't read", Some(&path), &error))? {
        Some(bytes) => document(&path, &bytes, UNMOUNTED_SCHEMA).map(Some),
        None => Ok(None),
    }
}

/// The virtual working copy that `marker` names at `location`, which is not mounted, once
/// its daemon, if one runs, mounted again those it keeps: if it mounted it, as the file
/// [`MOUNT_FILE`] read again says.
///
/// # Errors
///
/// `not-mounted` if it is not mounted then; `io` as [`of`].
async fn mounted_again<E: Env>(
    env: &E,
    location: &Location,
    marker: &Marker,
) -> Result<Mounted, Failure> {
    let why = match kept(env, &marker.node, &location.top).await {
        None => Why::Stopped,
        Some(None) => Why::Forgotten,
        Some(Some(workspace)) if workspace.mounted => {
            let path = location.dir.join(MOUNT_FILE);
            let read = read(env, &path).await;
            if let Some(bytes) =
                read.map_err(|error| Failure::io("can't read", Some(&path), &error))?
            {
                return mounted_of(location, &path, &bytes);
            }
            Why::Unseen
        }
        Some(Some(workspace)) => Why::Failed(workspace.error),
    };
    Err(not_mounted(&location.top, &marker.node, why))
}

/// The virtual working copy whose repository was found at `location`, not mounted, that
/// its daemon keeps and could not mount, as the marker under its mount names it and its
/// daemon says: for a call that its daemon answers from its record alone, as a redirection.
/// `None` if it is none such.
///
/// # Errors
///
/// `io` if the disk fails, or the marker is not one a daemon writes.
pub async fn kept_unmounted<E: Env>(
    env: &E,
    location: &Location,
) -> Result<Option<Mounted>, Failure> {
    let Some(marker) = marker(env, location).await? else {
        return Ok(None);
    };
    Ok(match kept(env, &marker.node, &location.top).await {
        Some(Some(workspace)) if !workspace.mounted && workspace.id == marker.workspace => {
            Some(Mounted {
                top: location.top.clone(),
                workspace: workspace.id,
                url: workspace.url,
                node: marker.node,
            })
        }
        _ => None,
    })
}

/// What the daemon whose folder is `node` says of the working copy it keeps at `top`, once
/// it mounted again those it keeps: `None` if no daemon answers there, `Some(None)` if it
/// keeps none there.
async fn kept<E: Env>(env: &E, node: &Path, top: &Path) -> Option<Option<pn::Workspace>> {
    let found = urd_node::find(env, node).await.ok()??;
    let control = urd_node::control(env, &found).ok()?;
    // Answered once the daemon mounted again what it keeps.
    let listed = control.list().await.ok()?;
    Some(
        listed
            .into_iter()
            .find(|workspace| Path::new(&workspace.top) == top),
    )
}

/// Removes the marker [`UNMOUNTED_FILE`] from the folder `top`, and `.urd` if nothing else
/// is left in it: of a working copy its daemon keeps no more.
///
/// # Errors
///
/// `io` if the disk fails.
pub async fn unmark<E: Env>(env: &E, top: &Path) -> Result<(), Failure> {
    let (fs, dir) = (env.fs().clone(), top.join(DIR_NAME));
    env.blocking(move || -> Result<(), Failure> {
        let path = dir.join(UNMOUNTED_FILE);
        match fs.remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(Failure::io("can't remove", Some(&path), &error)),
        }
        match fs.remove_dir(&dir) {
            Ok(()) => Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(Failure::io("can't remove", Some(&dir), &error)),
        }
    })
    .await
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

/// The bytes of the file [`MOUNT_FILE`] or [`UNMOUNTED_FILE`] at `path`; `None` if there is
/// no such file, or it is too large to be one a daemon writes.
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

/// The client of the repository of the virtual working copy `mounted`, its calls made in
/// the workspace it `follows`, if it follows one: so that the server reads the workspace's
/// unlanded work for it, as for a materialized working copy
/// ([`in_followed`](crate::repo::in_followed)).
///
/// # Errors
///
/// `invalid-url` if its URL does not read; the errors of reading the token.
pub async fn client<E: Env>(
    context: &Context<E>,
    mounted: &Mounted,
    follows: &Follows,
) -> Result<RemoteClient, Failure> {
    let url = crate::url::RepoUrl::parse(&mounted.url)?;
    let client = crate::repo::client(context, &url).await?;
    Ok(match follows {
        Follows::Workspace(name) => client.in_workspace(name),
        Follows::Ref(_) => client,
    })
}

/// As [`client`], in the workspace the daemon says `mounted` follows.
///
/// # Errors
///
/// As [`client`] and [`held`]; `no-daemon` if the daemon does not run.
pub async fn client_asked<E: Env>(
    context: &Context<E>,
    mounted: &Mounted,
) -> Result<RemoteClient, Failure> {
    let control = control(context.env(), &mounted.node).await?;
    let held = held(&control, mounted).await?;
    client(context, mounted, &held.follows).await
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

/// The field of the agent of a request to the daemon: absent for none.
pub fn agent_field(
    agent: Option<&Agent>,
) -> buffa::MessageField<pn::Agent, buffa::Inline<pn::Agent>> {
    agent.map_or_else(buffa::MessageField::none, |agent| {
        buffa::MessageField::some(pn::Agent {
            model: agent.model.as_str().to_owned(),
            id: agent.id.as_ref().map(|id| id.as_str().to_owned()),
            program: agent
                .program
                .as_ref()
                .map(|program| program.as_str().to_owned()),
            ..Default::default()
        })
    })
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
    /// `removed-in-other`, `local-file-other-dir`, `local-dir-other-file` or `regenerate`
    /// (a command makes the file again, and failed: it holds the changeset's).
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
            "regenerate" => {
                "both sides changed it, and its command failed: it holds the changeset's"
            }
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
        K::CONFLICT_KIND_REGENERATE => "regenerate",
        K::CONFLICT_KIND_UNSPECIFIED => return None,
    })
}

/// How many conflicts of a file a step of the merge settled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ResolvedEntry {
    /// The file, as a repository path.
    pub path: String,
    /// The step, as a word: `re-align`, `format`, `union`, `ours`, `theirs`, `syntax` or
    /// `known`.
    pub step: String,
    /// How many conflicts it settled.
    pub hunks: u64,
}

impl ResolvedEntry {
    /// What a person is told of it.
    pub fn text(&self) -> String {
        let conflicts = if self.hunks == 1 {
            "conflict"
        } else {
            "conflicts"
        };
        format!(
            "{}: {} {conflicts} settled ({})",
            self.path, self.hunks, self.step
        )
    }
}

/// A file a command made again after the move, as the repository's attributes file says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RegeneratedEntry {
    /// The file, as a repository path.
    pub path: String,
    /// The command: its program, then its arguments.
    pub command: Vec<String>,
    /// Whether it ran, in time, and ended with success.
    pub ok: bool,
    /// Why it failed, if it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl RegeneratedEntry {
    /// What a person is told of it.
    pub fn text(&self) -> String {
        let command = self.command.join(" ");
        match &self.error {
            None => format!("{}: made again by `{command}`", self.path),
            Some(error) => format!("{}: `{command}` failed: {error}", self.path),
        }
    }
}

/// A command the repository's attributes file declares for a file whose conflicts reached
/// its step, which the user's file does not allow (`merge.commands`): the step was skipped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RefusedEntry {
    /// The file, as a repository path.
    pub path: String,
    /// The command: its program, then its arguments.
    pub command: Vec<String>,
}

impl RefusedEntry {
    /// What a person is told of it.
    pub fn text(&self) -> String {
        format!(
            "{}: `{}` not run, as `merge.commands` does not allow it",
            self.path,
            self.command.join(" ")
        )
    }
}

/// What a move of a virtual working copy did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MovedTo {
    /// The files whose changes in the working copy were merged with those of the changeset
    /// moved to, as repository paths.
    pub merged: Vec<String>,
    /// The conflicts.
    pub conflicts: Vec<ConflictEntry>,
    /// What each step of the merge settled, file by file.
    pub resolved: Vec<ResolvedEntry>,
    /// The files made again by a command.
    pub regenerated: Vec<RegeneratedEntry>,
    /// The commands the merges did not run, as the user's file does not allow them.
    pub refused: Vec<RefusedEntry>,
}

/// The commands the user's file allows the merges of a sync or a switch to run, each
/// program found on the path of the call: see [`allowed`].
///
/// # Errors
///
/// The failures of reading the configuration.
pub async fn allowed_by<E: Env>(context: &mut Context<E>) -> Result<Allowed, Failure> {
    let lines = context
        .config()
        .await?
        .merge_commands
        .as_ref()
        .map_or_else(Vec::new, |setting| setting.value.clone());
    if lines.is_empty() {
        return Ok(Allowed::default());
    }
    Ok(allowed(context.env(), &lines, context.vars().get("PATH")))
}

/// The commands `lines`, which the user's file allows the merges to run
/// (`merge.commands`), each read as the attributes file reads one, its words between
/// spaces or tabs ([`urd_text::Command::parse`]), and its program found in the folders of
/// `search`, the variable `PATH`: the first file of its name, for a name that holds no
/// separator of paths. A command whose program is found nowhere is left out. Only a
/// command equal to one of them, its program and every argument, runs.
pub fn allowed<E: Env>(env: &E, lines: &[String], search: Option<&OsStr>) -> Allowed {
    let Some(search) = search else {
        return Allowed::default();
    };
    // The folders of the path, split as the system splits them; a folder whose name is
    // not Unicode is never found.
    let separator = if cfg!(windows) { ';' } else { ':' };
    let dirs: Vec<PathBuf> = search
        .to_string_lossy()
        .split(separator)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .collect();
    let mut found = Vec::new();
    for line in lines {
        let Some(command) = urd_text::Command::parse(line) else {
            continue;
        };
        if !urd_node::commands::is_name(&command.program) {
            continue;
        }
        let file = if cfg!(windows) {
            format!("{}.exe", command.program)
        } else {
            command.program.clone()
        };
        for dir in &dirs {
            let path = dir.join(&file);
            // Opened, a link is followed, and a folder refused.
            if env.fs().open(&path, &OpenOptions::read_only()).is_ok() {
                found.push((command, path));
                break;
            }
        }
    }
    Allowed::new(found)
}

/// Has the daemon `control` move the virtual working copy `mounted`, on `from`, to `to`,
/// whose root tree is `tree`, at the version `version` of what it follows, merging its
/// changes; following `follows` from there if given. The merges may run the formatters
/// `allowed` allows; then the command of each file the repository's attributes file says
/// is made again, if `allowed` allows it, runs in the working copy, on `env`, without a
/// shell, within [`REGENERATE_LIMIT`]: a file it made is a conflict no more. A command
/// `allowed` does not allow is not run, and named in the answer. The daemon keeps the
/// conflicts `held` that `to` holds ([`held_at`]), each with why the other side changed its
/// path.
///
/// # Errors
///
/// `changed-during-call` if the working copy is no longer on `from`, as when another
/// command moved it meanwhile; the daemon's failures; `io` for an answer that does not
/// read.
pub async fn move_to<E: Env>(
    env: &E,
    control: &Control,
    mounted: &Mounted,
    from: ChangesetId,
    (to, tree, version): (ChangesetId, TreeId, u64),
    (follows, allowed, held): (Option<&Follows>, &Allowed, Vec<pn::HeldWhy>),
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
        commands: allowed
            .commands()
            .map(|(command, path)| pn::AllowedCommand {
                program: command.program.clone(),
                path: path.to_string_lossy().into_owned(),
                args: command.args.clone(),
                ..Default::default()
            })
            .collect(),
        held,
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
    let resolved = answer
        .resolved
        .iter()
        .flat_map(|file| {
            file.settled.iter().map(|settled| ResolvedEntry {
                path: file.path.clone(),
                step: settled.step.clone(),
                hunks: settled.hunks,
            })
        })
        .collect();
    let regenerated = regenerate(env, mounted, allowed, &answer.regenerate).await;
    // A file its command made again is a conflict no more.
    conflicts.retain(|conflict| {
        conflict.kind != "regenerate"
            || !regenerated
                .iter()
                .any(|made: &RegeneratedEntry| made.ok && made.path == conflict.path)
    });
    let refused = answer
        .refused_commands
        .iter()
        .map(|refused| RefusedEntry {
            path: refused.path.clone(),
            command: std::iter::once(refused.program.clone())
                .chain(refused.args.iter().cloned())
                .collect(),
        })
        .collect();
    Ok(MovedTo {
        merged: answer.merged,
        conflicts,
        resolved,
        regenerated,
        refused,
    })
}

/// Runs the command of each file of `files` in the folder of `mounted`, if `allowed`
/// allows it, each command once, in the order of the files: what each did.
async fn regenerate<E: Env>(
    env: &E,
    mounted: &Mounted,
    allowed: &Allowed,
    files: &[pn::Regenerate],
) -> Vec<RegeneratedEntry> {
    let mut ran: Vec<(urd_text::Command, Result<(), String>)> = Vec::new();
    let mut made = Vec::with_capacity(files.len());
    for file in files {
        let command = urd_text::Command {
            program: file.program.clone(),
            args: file.args.clone(),
        };
        let result = if let Some((_, result)) = ran.iter().find(|(done, _)| *done == command) {
            result.clone()
        } else {
            let (runner, line) = (allowed.clone().in_dir(&mounted.top), command.clone());
            let result = match env
                .blocking(move || runner.run(&line, REGENERATE_LIMIT))
                .await
            {
                Ok(done) if done.ok => Ok(()),
                Ok(done) => Err(done.why()),
                Err(error) => Err(error.to_string()),
            };
            ran.push((command.clone(), result.clone()));
            result
        };
        let mut line = vec![command.program];
        line.extend(command.args);
        made.push(RegeneratedEntry {
            path: file.path.clone(),
            command: line,
            ok: result.is_ok(),
            error: result.err(),
        });
    }
    made
}

/// The failure of a command that does not run yet in the virtual working copy `top`.
pub fn refused(top: &Path) -> Failure {
    Failure::new(
        format!(
            "{} is a virtual working copy, which this command does not work in yet",
            top.display()
        ),
        Some(
            "in a virtual working copy, `urd status`, `urd diff`, `urd commit`, `urd resolve`, \
             `urd sync`, `urd switch`, `urd land` and `urd unmount` work; for the others, clone \
             with --materialized"
                .to_owned(),
        ),
        Details::VirtualWorkingCopy {
            top: top.to_path_buf(),
        },
    )
}

/// The failure of a command in the virtual working copy `top`, which is not mounted, as
/// `why` says; its daemon's folder is `node`.
pub fn not_mounted(top: &Path, node: &Path, why: Why) -> Failure {
    let (top_text, node_text) = (top.display(), node.display());
    let (message, hint, error) = match why {
        Why::Stopped => (
            format!(
                "{top_text} is a virtual working copy that is not mounted: its daemon, in \
                 {node_text}, does not run"
            ),
            "start it with `urd node`: it mounts the working copy again".to_owned(),
            None,
        ),
        Why::Failed(error) => {
            let error = if error.is_empty() {
                "it did not say why".to_owned()
            } else {
                error
            };
            (
                format!(
                    "{top_text} is a virtual working copy that is not mounted: its daemon \
                     could not mount it: {error}"
                ),
                "its daemon tries again to mount it, as `urd node status` says; `urd \
                 unmount --discard` ends it, losing its changes"
                    .to_owned(),
                Some(error),
            )
        }
        Why::Forgotten => (
            format!(
                "{top_text} is a virtual working copy that is not mounted, and its daemon, in \
                 {node_text}, keeps it no more"
            ),
            "`urd unmount` clears the folder".to_owned(),
            Some("the daemon keeps no working copy there".to_owned()),
        ),
        Why::Unseen => (
            format!(
                "{top_text} is a virtual working copy that its daemon says is mounted, where \
                 this command does not see it"
            ),
            "run the command where the daemon's mounts are seen".to_owned(),
            Some("mounted where the command does not see it".to_owned()),
        ),
    };
    Failure::new(
        message,
        Some(hint),
        Details::NotMounted {
            top: top.to_path_buf(),
            dir: node.to_path_buf(),
            error,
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

/// The message of `why`, for the daemon.
pub(crate) fn why_message(why: &WhyEntry) -> pn::Why {
    pn::Why {
        changeset: why.changeset.clone(),
        change: why.change.clone(),
        message: why.message.clone(),
        author: why.author.clone(),
        plans: why.plans.clone(),
        ..Default::default()
    }
}

/// The entry of the daemon's `why`.
pub(crate) fn why_entry(why: &pn::Why) -> WhyEntry {
    WhyEntry {
        changeset: why.changeset.clone(),
        change: why.change.clone(),
        message: why.message.clone(),
        author: why.author.clone(),
        plans: why.plans.clone(),
    }
}

/// The conflicts the changeset `at` holds, as the server of `client` says, each with why
/// the other side changed its path: as the entry of `held`, which a sync on the server
/// held, says, where one names the same conflict there, or as the server keeps it. What a
/// move of a virtual working copy to `at` tells its daemon.
///
/// # Errors
///
/// The failures of the server.
pub async fn held_at(
    client: &RemoteClient,
    at: ChangesetId,
    held: &[HeldEntry],
) -> Result<Vec<pn::HeldWhy>, urd_engine::Error> {
    let there = client.conflicts(at).await?;
    Ok(there
        .into_iter()
        .map(|kept| {
            let id = kept.conflict.to_string();
            let synced = held
                .iter()
                .find(|entry| entry.path == kept.path.as_str() && entry.conflict == id)
                .filter(|entry| !entry.why.is_empty());
            let why = match synced {
                Some(entry) => entry.why.iter().map(why_message).collect(),
                None => kept
                    .why
                    .iter()
                    .map(|why| why_message(&WhyEntry::of(why)))
                    .collect(),
            };
            pn::HeldWhy {
                path: kept.path.as_str().to_owned(),
                conflict: kept.conflict.hash().as_bytes().to_vec(),
                why,
                ..Default::default()
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_of_conflict_says_what_the_file_holds() {
        let text = |kind| {
            ConflictEntry {
                path: "a/b".to_owned(),
                kind,
                base: None,
                local: None,
                other: None,
            }
            .text()
        };
        let said = [
            (
                "markers",
                "both sides changed it: it holds both, between conflict markers",
            ),
            (
                "binary",
                "both sides changed it, and it is binary: it holds the working copy's",
            ),
            (
                "too-large",
                "both sides changed it, too large to merge: it holds the working copy's",
            ),
            (
                "kind",
                "both sides changed its kind: it holds the working copy's",
            ),
            (
                "link",
                "both sides changed the link: it holds the working copy's",
            ),
            (
                "removed-locally",
                "removed here, changed there: it stays removed",
            ),
            (
                "removed-in-other",
                "changed here, removed there: it holds the working copy's",
            ),
            (
                "local-file-other-dir",
                "a file here, a folder there: it holds the working copy's",
            ),
            (
                "local-dir-other-file",
                "a folder here, a file there: it holds the working copy's",
            ),
            (
                "regenerate",
                "both sides changed it, and its command failed: it holds the changeset's",
            ),
            ("later", "the sides clash"),
        ];
        for (kind, what) in said {
            assert_eq!(text(kind), format!("C  a/b: {what}"), "{kind}");
        }
    }
}
