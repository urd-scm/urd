//! The virtual working copies of the daemon, on Linux: each a workspace of `urd-vfs` mounted
//! at a folder of its user ([`crate::mount`]), its base read from the daemon's cache of its
//! repository, its changes kept in the daemon's folder.
//!
//! # Where they live
//!
//! | Name, in the daemon's folder | What it is |
//! |---|---|
//! | [`WORKSPACES_DIR`]`/<id>/`[`RECORD_FILE`] | what the working copy is: its folder, its repository, its changeset |
//! | [`WORKSPACES_DIR`]`/<id>/`[`OVERLAY_DIR`] | its changes: the files it changed, and the state of its inodes |
//! | [`FILES_DIR`]`/<key>/` | the contents read, shared by the working copies of one repository read with the same regions: they count toward the bound of the caches, past which those not open are evicted, the one used least lately first (see [`crate::NodeOptions::with_cache_limit`]) |
//! | [`REDIRECTIONS_DIR`]`/<id>/<path>` | the folder of each path the working copy redirects: never evicted, removed with the working copy |
//! | [`RESOLUTIONS_DIR`]`/<key>/` | the resolutions of conflicts learned from the commits of the working copies of one repository read with the same regions, as for [`FILES_DIR`]: bounded (see [`urd_vfs::ResolutionStore`]) |
//!
//! The folder of a working copy is the user's; nothing of its state is in it, but a marker
//! under the mount: `.urd/`[`UNMOUNTED_FILE`], a document [`UNMOUNTED_SCHEMA`] that names
//! the working copy and the daemon's folder, which the mount hides. While the working copy
//! is not mounted, a command run in the folder finds it, and refuses, rather than look for
//! a working copy in the folders above. The daemon writes it before each mount, and so marks
//! at its next start a working copy mounted before markers were.
//!
//! The daemon mounts every working copy it keeps when it starts, after unmounting what a
//! daemon that died left there; makes their changes durable now and then ([`SYNC_EVERY`]),
//! and tells the kernel what changes it didn't make left stale; and unmounts them when it
//! stops, keeping them for its next start, their markers with them. An unmount
//! ([`Control::unmount`](crate::Control::unmount)) forgets one, with its changes and its
//! marker: its folder is left empty.
//!
//! One it can't mount at its start (its folder is not there yet, the kernel refuses the
//! mount, the disk fails) it keeps, with why, and tries again while it runs:
//! [`RETRY_FIRST`] later, then twice as long after each try that fails, up to
//! [`RETRY_MOST`]. The list of working copies says why each is not mounted, and when the
//! next try comes. One whose record names no repository, no tree, or a folder that is none,
//! or whose changes don't read, is never tried again, as no try would mount it: an unmount
//! that discards its changes ends it. A record that does not read at all is not kept.
//!
//! # Redirections
//!
//! A path of a working copy may be redirected ([`Control::redirect`](crate::Control::redirect)):
//! its mount shows a symbolic link there, to a folder of the daemon's on the local disk, so
//! that what a program writes under it, as the output of a build, never goes through the
//! mount (see [`crate::mount::Redirections`]). Nothing of it is in the working copy, nor in
//! its status. Its record keeps the paths, and the daemon makes their folders when it mounts
//! it. A path where the working copy holds anything, tracked or not, is refused, as are
//! `.urd`, and a path inside or above another. Their folders go with the working copy when
//! it is unmounted, and those of a working copy the daemon no longer keeps at its start.
//!
//! One the daemon keeps and could not mount is redirected in its record alone: its link
//! shows, and its folder is made, when it mounts. What it holds can't be looked at
//! meanwhile, so a path is refused only as `.urd`, or inside or above another: the link
//! shows whatever it holds there, as after a move of its base.
//!
//! # The token it fetches with
//!
//! A working copy fetches, commits and moves with its user's own token for its server: the
//! one the daemon was started with, else the one the user's file of tokens keeps now
//! ([`TOKENS_READ_EVERY`]), so that `urd login` and `urd logout` hold for the daemon as
//! they do for the commands. The daemon keeps none of its own; a token a daemon of an older
//! version kept in a record serves only while the user gives none for its server, and the
//! record, written again, keeps it no more.
//!
//! # Commits and moves
//!
//! A commit ([`Control::commit`](crate::Control::commit)) takes the changes from the core's
//! status, sends their contents to the server, each in the namespace of its path, and
//! builds the changeset as a materialized working copy builds it ([`urd_wc::commit`]), from
//! the message, author, time and change id the command gives: the same edits make the same
//! changeset. Once the server took it, the working copy's base moves to its tree
//! ([`Vfs::move_base`]), where the changes it recorded are changes no more. A move
//! ([`Control::move_to`](crate::Control::move_to)), of a sync or a switch, moves the base to
//! a changeset the command read on the server, merging the changes into it: its merges
//! settle what conflicts they can by the ladder of `urd-text`, with the formatters the
//! command allows, the merge by syntax trees of `urd-syntax` in every language it builds
//! (in sandboxed workers, where they can run), and the resolutions learned from the
//! commits of the repository's working copies. One commit or move of a working copy at a
//! time; after each, the kernel is told what it made stale, and its epoch raised.
//!
//! Each names where it goes in the record first, durably: a daemon that
//! stops before the end finishes it when it starts again, before it mounts the working
//! copy, or before the next commit or move. A commit whose answer was lost goes on once the
//! server's head says it took the changeset, and is forgotten if it did not: the working
//! copy is where the server's head says.
//!
//! # Conflicts
//!
//! A head that holds conflicts shows them as a materialized working copy writes them, and
//! the record of the working copy keeps them: each conflicted path, its conflict, the
//! files shown, and why the other side changed it, as the sync that held it said. A move
//! request names the conflicts of where it goes, as the server says; the move keeps them in
//! the record before it starts, so that one finished at the daemon's start keeps them too,
//! and the record names them with the new head in one write. A working copy mounted asks
//! the server; a commit's move keeps those of its parent. The daemon reads them once, at
//! the mount or at its start, and again each time it writes them, once written: a status
//! says how each stands from memory, without the record. A commit of a change at one is
//! refused before the server is asked, and a resolution
//! ([`Control::resolve`](crate::Control::resolve)) amends the changesets that hold them, as
//! a materialized working copy's `urd resolve` does, then moves the working copy onto the
//! new head.
//!
//! # Over NFS
//!
//! A working copy mounted with the backend `nfs` is served over NFS version 3 on the
//! loopback rather than FUSE ([`crate::nfs`]): its record keeps the port and the salt of its
//! file handles. The daemon leaves its mount alone at its start, as the kernel waits for the
//! server, and takes it again on the same port; after a move, it opens each path the move
//! changed through the mount. Its paths are not redirected.

mod commit;
mod conflicts;
mod service;
mod source;
mod syntax;
mod tokens;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, SystemTime};

use buffa::Message as _;
use connectrpc::{ConnectError, PreEncoded};
use serde::{Deserialize, Serialize};
use urd_engine::{Error, RepoApi as _};
use urd_env::{EntryKind, Env, File as _, Fs, OpenOptions};
use urd_meta::LocalMeta;
use urd_proto::node::v1 as pn;
use urd_rpc::RemoteClient;
use urd_store::{Namespace, RegionId};
use urd_types::Hash;
use urd_types::id::{ChangesetId, TreeId};
use urd_types::path::RepoPath;
use urd_vfs::{
    FileCache, JournalToken, Lookups, Merging, MoveLabels, MoveReport, Options, Overlay as _, ROOT,
    RequestFs as _, ResolutionStore, Status, StoreOverlay, Vfs, VfsError,
};

pub(crate) use service::WorkspaceService;
pub use source::SourceStats;
pub use tokens::TOKENS_READ_EVERY;
pub(crate) use tokens::UserTokens;

pub use crate::place::{FILES_DIR, REDIRECTIONS_DIR};

use crate::Shared;
use crate::backend::{Notifier, Served};
use crate::commands::Allowed;
use crate::gate::split_url;
use crate::helper::HelperLink;
use crate::mount::{HelperUse, Redirections, ServeOptions, URD_DIR_NAME};
use crate::nfs::NfsRecord;
use crate::place::{REDIRECTIONS_TRASH, remove_tree};
use commit::{Followed, Prepared};
use source::{CacheSource, Following};
use tokens::Legacy;

/// The folder of the working copies, in the daemon's folder.
pub const WORKSPACES_DIR: &str = "workspaces";
/// The folder of the resolutions of conflicts learned, in the daemon's folder: one per
/// repository read with the same regions, as [`FILES_DIR`].
pub const RESOLUTIONS_DIR: &str = "resolutions";

/// The file that says what a working copy is, in its folder.
pub const RECORD_FILE: &str = "record.json";

/// The folder of a working copy's changes, in its folder.
pub const OVERLAY_DIR: &str = "overlay";

/// How often the daemon makes the changes of its working copies durable, at most.
pub const SYNC_EVERY: Duration = Duration::from_secs(5);

/// How long after a working copy failed to mount at the daemon's start the daemon tries
/// again: each try that fails doubles the wait, up to [`RETRY_MOST`].
pub const RETRY_FIRST: Duration = Duration::from_secs(1);

/// The longest wait between two tries to mount a working copy.
pub const RETRY_MOST: Duration = Duration::from_mins(5);

/// What the record of a working copy says: the schema of [`RECORD_FILE`].
const RECORD_SCHEMA: &str = "urd.workspace.v1";

/// What the file `.urd/mount` of a mount says: its schema.
pub const MOUNT_SCHEMA: &str = "urd.mount.v1";

/// The marker in `.urd` of a working copy's folder, under its mount.
pub const UNMOUNTED_FILE: &str = "unmounted";

/// What the marker says: its schema.
pub const UNMOUNTED_SCHEMA: &str = "urd.unmounted.v1";

/// The most bytes a marker of the daemon's holds.
const MARKER_LIMIT: u64 = 64 << 10;

/// What a working copy is, as its record keeps it.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Record {
    schema: String,
    id: String,
    top: PathBuf,
    url: String,
    /// The token it fetched with, as a daemon of an older version kept it: read, never
    /// written (see [`Legacy`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    changeset: String,
    root_tree: String,
    follows: String,
    hidden: Vec<String>,
    regions: Vec<String>,
    /// The version of what it follows at its changeset, as the server gave it: for a ref,
    /// how many times its changeset moved.
    #[serde(default)]
    version: u64,
    /// Where it is going, written before it goes: see [`Pending`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<Pending>,
    /// The paths its mount shows as links to folders of the daemon's, in the order of the
    /// paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    redirections: Vec<String>,
    /// The paths of `redirections` asked as binds, which the privileged helper binds into
    /// its mount (links where it can't), in the order of the paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    binds: Vec<String>,
    /// How it is served over NFS, if it is: else by FUSE.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nfs: Option<NfsRecord>,
    /// Whether root may enter its mount, as a rootful container runtime needs (through the
    /// privileged helper only).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    allow_root: bool,
    /// The conflicts its head holds, as its mount shows them, in the order of the paths
    /// (see [`conflicts`]): written with the changeset, in the same record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    conflicts: Vec<conflicts::ConflictLine>,
}

/// Where a working copy is going, written in its record before it goes, durably: a commit
/// sent to the server, whose answer may be lost to a crash, or a move to a changeset. A
/// working copy that finds it in its record, at the daemon's start or before its next
/// commit or move, finishes the move: for a commit, once the server's head says it took
/// the changeset; else it forgets it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    /// The changeset.
    changeset: String,
    /// Its root tree, once known: a commit's is known once the server took it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root_tree: Option<String>,
    /// The version of what it follows there, once known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<u64>,
    /// What it follows there, if not what it follows now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    follows: Option<String>,
    /// The conflicts the changeset holds, as the server said, with why the other side
    /// changed each path, once known: `None` for those of the changeset it leaves, as a
    /// commit, which may touch none, holds them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conflicts: Option<Vec<conflicts::HeldLine>>,
}

type Overlay<E> = StoreOverlay<E, LocalMeta<E>>;
type WorkspaceVfs<E> = Vfs<E, CacheSource<E>, Overlay<E>>;

/// A working copy the daemon keeps: mounted, or why not.
struct Kept<E: Env> {
    /// Its record, as last written: replaced through [`Kept::keep`] alone, which keeps
    /// `known` with it.
    record: Record,
    /// The conflicts its record keeps, read once: what a status answers.
    known: Arc<conflicts::Known>,
    served: Option<Served<E, CacheSource<E>, Overlay<E>>>,
    error: Option<String>,
    /// When the daemon tries again to mount it, if it is not mounted and a try may.
    retry: Option<Retry>,
    stats: Option<Arc<SourceStats>>,
    /// Held by a commit, a move or an unmount of the working copy: one at a time.
    busy: Arc<tokio::sync::Mutex<()>>,
    /// The token its record kept, if an older daemon wrote it.
    legacy: Arc<Legacy>,
    /// The paths of its record its mount shows as links, with their folders.
    redirections: Arc<Redirections>,
}

impl<E: Env> Kept<E> {
    /// Keeps `record`, just written, in place of the one it held, and its conflicts, read
    /// again if they changed.
    fn keep(&mut self, record: Record) {
        if record.conflicts != self.record.conflicts {
            self.known = Arc::new(conflicts::Known::of(&record.conflicts));
        }
        self.record = record;
    }
}

/// Why a working copy did not mount.
struct Failed {
    error: String,
    /// Whether no try would mount it, as its record is wrong.
    lasting: bool,
}

impl From<String> for Failed {
    /// A failure that a later try may not meet.
    fn from(error: String) -> Self {
        Self {
            error,
            lasting: false,
        }
    }
}

/// When the daemon tries again to mount a working copy.
#[derive(Clone, Copy, Debug)]
struct Retry {
    /// The wait before this try: the next waits twice as long.
    wait: Duration,
    /// When it comes.
    at: SystemTime,
}

impl Retry {
    /// The first try after a failure at `now`.
    fn first(now: SystemTime) -> Self {
        Self::after(RETRY_FIRST, now)
    }

    /// The try after this one, which failed at `now`.
    fn next(self, now: SystemTime) -> Self {
        Self::after(self.wait.saturating_mul(2).min(RETRY_MOST), now)
    }

    fn after(wait: Duration, now: SystemTime) -> Self {
        Self {
            wait,
            at: now.checked_add(wait).unwrap_or(now),
        }
    }
}

/// What a commit or a move of a mounted working copy holds of it, out of the lock of the
/// working copies.
struct Held<E: Env> {
    id: String,
    vfs: Arc<WorkspaceVfs<E>>,
    notifier: Notifier<E, CacheSource<E>, Overlay<E>>,
    busy: Arc<tokio::sync::Mutex<()>>,
    legacy: Arc<Legacy>,
    redirections: Arc<Redirections>,
}

/// What a redirection of a working copy holds of it, under its lock: the working copy, if
/// it is mounted; else its id and the paths its record redirects.
enum Holding<E: Env> {
    Mounted(Held<E>),
    Unmounted {
        id: String,
        redirections: Arc<Redirections>,
    },
}

impl<E: Env> Holding<E> {
    fn id(&self) -> &str {
        match self {
            Self::Mounted(held) => &held.id,
            Self::Unmounted { id, .. } => id,
        }
    }

    fn redirections(&self) -> &Redirections {
        match self {
            Self::Mounted(held) => &held.redirections,
            Self::Unmounted { redirections, .. } => redirections,
        }
    }
}

/// Where a move takes a working copy.
struct Target {
    changeset: Hash,
    tree: Hash,
    version: u64,
    /// What it follows there, if not what it follows now.
    follows: Option<String>,
}

/// The working copies of a daemon.
pub(crate) struct Workspaces<E: Env> {
    shared: Arc<Shared<E>>,
    /// The daemon's folder.
    dir: PathBuf,
    kept: tokio::sync::Mutex<BTreeMap<String, Kept<E>>>,
    /// Whether those kept at the daemon's start were mounted: the calls wait for it.
    started: AtomicBool,
    /// Wakes the calls that wait for it.
    start: tokio::sync::Notify,
    /// Whether those kept are mounted at the daemon's start only once a call waits for them:
    /// for a check.
    after_a_call: bool,
    /// Told by each call that waits for them.
    waited: tokio::sync::Notify,
    /// The tokens of the daemon's user, which the working copies fetch with.
    tokens: Arc<UserTokens<E>>,
    /// The resolutions learned, by the key of their folder, opened once.
    resolutions: std::sync::Mutex<BTreeMap<String, Arc<ResolutionStore<E>>>>,
    /// How the working copies are mounted.
    settings: MountSettings,
    /// The connection to the privileged helper the mounts share, once one was made: made
    /// again for the next mount once it ended.
    helper: std::sync::Mutex<Option<Arc<HelperLink>>>,
    /// The workers of the merge by syntax trees of the moves, or why there can be none.
    syntax: Result<urd_syntax::sandbox::Pool, String>,
    /// The workspace each working copy mounted follows, by its id, which its source fetches
    /// in: set before a move to another reads the base it moves to.
    following: std::sync::Mutex<BTreeMap<String, Following>>,
}

/// How a daemon mounts its working copies.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MountSettings {
    /// Whether through the privileged helper, when one answers.
    pub(crate) helper: bool,
    /// The size from which opens to read are passed through: the default if `None`.
    pub(crate) passthrough_min: Option<u64>,
}

impl Default for MountSettings {
    fn default() -> Self {
        Self {
            helper: true,
            passthrough_min: None,
        }
    }
}

/// What a failure of the disk is, as a call's error.
fn unavailable(what: &str) -> impl FnOnce(io::Error) -> ConnectError + '_ {
    move |error| ConnectError::unavailable(format!("{what}: {error}"))
}

impl<E: Env> Workspaces<E> {
    pub(crate) fn new(shared: Arc<Shared<E>>, dir: &Path, tokens: UserTokens<E>) -> Self {
        Self {
            shared,
            dir: dir.to_path_buf(),
            kept: tokio::sync::Mutex::new(BTreeMap::new()),
            started: AtomicBool::new(false),
            start: tokio::sync::Notify::new(),
            after_a_call: false,
            waited: tokio::sync::Notify::new(),
            tokens: Arc::new(tokens),
            resolutions: std::sync::Mutex::new(BTreeMap::new()),
            following: std::sync::Mutex::new(BTreeMap::new()),
            settings: MountSettings::default(),
            helper: std::sync::Mutex::new(None),
            syntax: Err("the daemon was made without the merge by syntax trees".to_owned()),
        }
    }

    /// The same, merging by syntax trees in workers that run `program` (the running
    /// program if `None`), if any can run.
    pub(crate) fn merging_by_syntax(mut self, program: Option<PathBuf>) -> Self {
        self.syntax = syntax::workers(program);
        self
    }

    /// Why the merges of the moves go without their syntax step, if they do: a worker is
    /// started to know, if none was ready yet and none failed for good.
    pub(crate) async fn syntax_off(&self) -> Option<String> {
        let workers = self.syntax.clone();
        self.shared
            .env
            .blocking(move || syntax::off(&workers))
            .await
    }

    /// The same, mounting as `settings` say.
    pub(crate) fn mounting_with(mut self, settings: MountSettings) -> Self {
        self.settings = settings;
        self
    }

    /// The connection to the helper for a new mount: the one the mounts share while it is
    /// open, else a new one, if the helper answers (and the daemon uses it).
    fn helper_link(&self) -> Option<Arc<HelperLink>> {
        if !self.settings.helper {
            return None;
        }
        let mut held = self.helper.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(link) = held.as_ref().filter(|link| link.is_open()) {
            return Some(Arc::clone(link));
        }
        *held = HelperLink::connect();
        held.clone()
    }

    /// The same, mounting those kept at the daemon's start only once a call waits for them
    /// if `after` (see [`crate::NodeOptions::with_mounts_after_a_call`]).
    pub(crate) fn mounting_after_a_call(mut self, after: bool) -> Self {
        self.after_a_call = after;
        self
    }

    /// Waits until the working copies kept at the daemon's start were mounted, or failed
    /// to.
    pub(crate) async fn ready(&self) {
        if self.after_a_call {
            self.waited.notify_one();
        }
        loop {
            let woken = self.start.notified();
            if self.started.load(Ordering::Acquire) {
                return;
            }
            woken.await;
        }
    }

    fn folder(&self, id: &str) -> PathBuf {
        self.dir.join(WORKSPACES_DIR).join(id)
    }

    /// Mounts every working copy kept: one that fails to mount is kept, with why, and when
    /// it is tried again. The calls wait until it ends.
    pub(crate) async fn start(&self) {
        // Whether the workers of the merge by syntax trees can run is known now, in the log
        // and for `urd node status`, rather than at the first move or status.
        let (workers, env) = (self.syntax.clone(), self.shared.env.clone());
        drop(tokio::spawn(async move {
            env.blocking(move || syntax::off(&workers)).await
        }));
        if self.after_a_call {
            self.waited.notified().await;
        }
        self.mount_kept().await;
        self.clean_redirections().await;
        self.started.store(true, Ordering::Release);
        self.start.notify_waiters();
    }

    async fn mount_kept(&self) {
        let env = &self.shared.env;
        let (fs, root) = (env.fs().clone(), self.dir.join(WORKSPACES_DIR));
        let records = env
            .blocking(
                move || -> io::Result<Vec<Result<Record, (String, String)>>> {
                    let entries = match fs.read_dir(&root) {
                        Ok(entries) => entries,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            return Ok(Vec::new());
                        }
                        Err(error) => return Err(error),
                    };
                    let mut records = Vec::new();
                    for entry in entries {
                        if entry.kind != EntryKind::Dir {
                            continue;
                        }
                        let name = entry.name.to_string_lossy().into_owned();
                        records.push(
                            read_record(&fs, &root.join(&entry.name).join(RECORD_FILE))
                                .map_err(|error| (name, error.to_string())),
                        );
                    }
                    Ok(records)
                },
            )
            .await;
        let records = match records {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(%error, "the working copies could not be listed");
                return;
            }
        };
        for record in records {
            match record {
                Ok(record) => {
                    clean(env, &record.top).await;
                    let id = record.id.clone();
                    let kept = self.open(record).await;
                    if let Some(error) = &kept.error {
                        let again = kept.retry.map(|retry| retry.wait);
                        tracing::warn!(%id, %error, ?again, "a working copy did not mount");
                    }
                    self.kept.lock().await.insert(id, kept);
                }
                Err((id, error)) => {
                    tracing::warn!(%id, %error, "a working copy's record does not read");
                }
            }
        }
    }

    /// The working copy of `record`, mounted at its folder; or why not. A move its record
    /// names as under way is finished first, as [`Pending`] says.
    async fn open(&self, mut record: Record) -> Kept<E> {
        let busy = Arc::default();
        let legacy = Arc::new(Legacy::new(record.token.as_deref()));
        let redirections = self.redirections_of(&record);
        let served = self.serve(&mut record, &legacy, &redirections).await;
        // Read once, as the record is now: at the mount, or at the daemon's start.
        let known = Arc::new(conflicts::Known::of(&record.conflicts));
        match served {
            Ok((served, stats)) => Kept {
                record,
                known,
                served: Some(served),
                error: None,
                retry: None,
                stats: Some(stats),
                busy,
                legacy,
                redirections,
            },
            Err(failed) => Kept {
                record,
                known,
                served: None,
                error: Some(failed.error),
                retry: (!failed.lasting).then(|| Retry::first(self.shared.env.now())),
                stats: None,
                busy,
                legacy,
                redirections,
            },
        }
    }

    /// The folder of the redirected paths of the working copy `id`.
    fn redirected_folder(&self, id: &str) -> PathBuf {
        self.dir.join(REDIRECTIONS_DIR).join(id)
    }

    /// Where the folders of redirected paths go before they are removed.
    fn redirections_trash(&self) -> PathBuf {
        self.dir.join(REDIRECTIONS_DIR).join(REDIRECTIONS_TRASH)
    }

    /// Makes the folders of `redirections`, of the working copy `id`: one not made is made
    /// when its link is read. A failure is logged.
    async fn make_folders(&self, id: &str, redirections: &Redirections) {
        let env = &self.shared.env;
        let fs = env.fs().clone();
        let folders: Vec<PathBuf> = redirections
            .list()
            .into_iter()
            .map(|(_, folder)| folder)
            .collect();
        if let Err(error) = env
            .blocking(move || {
                folders
                    .iter()
                    .try_for_each(|folder| fs.create_dir_all(folder))
            })
            .await
        {
            tracing::warn!(%id, %error, "the folders of redirected paths were not made");
        }
    }

    /// The redirections of `record`, as its mount shows them: a path that is none is left
    /// out.
    fn redirections_of(&self, record: &Record) -> Arc<Redirections> {
        let redirections = Redirections::new(&self.redirections_trash(), self.shared.env.now());
        let folder = self.redirected_folder(&record.id);
        for path in &record.redirections {
            match RepoPath::new(path.as_str()) {
                Ok(path) => {
                    let at = folder.join(path.as_str());
                    if record.binds.contains(&path.as_str().to_owned()) {
                        redirections.add_bound(path, at);
                    } else {
                        redirections.add(path, at);
                    }
                }
                Err(error) => {
                    tracing::warn!(id = %record.id, %path, %error, "a redirected path is none");
                }
            }
        }
        Arc::new(redirections)
    }

    /// The client of the repository of `record` on its server, with its user's token (or
    /// `legacy`'s), and what it follows there: its calls made in the workspace it follows,
    /// if it follows one, whose bubble keeps what it commits.
    async fn upstream(
        &self,
        record: &Record,
        legacy: &Legacy,
    ) -> Result<(RemoteClient, Followed), String> {
        let (origin, repo) =
            split_url(&record.url).ok_or_else(|| format!("{} names no repository", record.url))?;
        let token = self.tokens.token(&origin, legacy).await?;
        let followed = Followed::parse(&record.follows)
            .ok_or_else(|| format!("it follows {:?}, which names nothing", record.follows))?;
        let opened = self.shared.origins.open(&origin).await?;
        let client = opened
            .client(&repo, token.as_ref())
            .map_err(|error| error.to_string())?;
        let client = match &followed {
            Followed::Workspace(name) => client.in_workspace(name),
            Followed::Ref(_) => client,
        };
        Ok((client, followed))
    }

    /// The working copy of `record`, mounted at its folder, and what its source counts; or
    /// why not, and whether a later try may mount it.
    async fn serve(
        &self,
        record: &mut Record,
        legacy: &Arc<Legacy>,
        redirections: &Arc<Redirections>,
    ) -> Result<(Served<E, CacheSource<E>, Overlay<E>>, Arc<SourceStats>), Failed> {
        let env = &self.shared.env;
        // What the record says wrong, no try mends.
        let lasting = |error: String| Failed {
            error,
            lasting: true,
        };
        let (origin, repo) = split_url(&record.url)
            .ok_or_else(|| lasting(format!("{} names no repository", record.url)))?;
        let mut root: Hash = record
            .root_tree
            .parse()
            .map_err(|_| lasting("its root tree is no id".to_owned()))?;
        let mut regions = Vec::new();
        for region in &record.regions {
            let id =
                RegionId::new(region).map_err(|why| lasting(format!("region {region}: {why}")))?;
            regions.push(Namespace::of(Some(id)));
        }
        let hidden = record
            .hidden
            .iter()
            .map(|path| RepoPath::new(path.as_str()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| lasting(format!("a folder left out: {error}")))?;
        let opened = self.shared.origins.open(&origin).await?;
        let workspace: Following = Arc::new(std::sync::RwLock::new(workspace_of(&record.follows)));
        lock(&self.following).insert(record.id.clone(), Arc::clone(&workspace));
        let source = CacheSource::new(
            Arc::clone(&self.shared),
            opened,
            repo.clone(),
            (Arc::clone(&self.tokens), Arc::clone(legacy)),
            (regions, workspace),
        );
        let stats = source.stats();
        let mut overlay =
            Overlay::open_local(env.clone(), &self.folder(&record.id).join(OVERLAY_DIR))
                .await
                .map_err(|error| format!("its changes: {error}"))?;
        if record.nfs.is_some() {
            // The kernel outlives the daemon: each change is logged before its call answers.
            overlay = overlay
                .logged()
                .await
                .map_err(|error| format!("its changes: {error}"))?;
        }
        if record.pending.is_some() {
            // A move under way when the daemon stopped may have moved the changes already:
            // they are opened on the base they hold.
            let held = overlay
                .load()
                .await
                .map_err(|error| format!("its changes: {error}"))?;
            if let Some(workspace) = held.workspace {
                root = workspace.base.hash();
            }
        }
        let files = self
            .dir
            .join(FILES_DIR)
            .join(files_key(&origin, &repo, &record.regions));
        let cache = FileCache::open(env.clone(), &files)
            .await
            .map_err(|error| format!("the contents read: {error}"))?;
        let vfs: WorkspaceVfs<E> = Vfs::open(
            env.clone(),
            source,
            overlay,
            cache,
            TreeId::from_hash(root),
            Options {
                // An NFS client never says it forgot a lookup.
                lookups: if record.nfs.is_some() {
                    Lookups::Uncounted
                } else {
                    Lookups::Counted
                },
                ..Options::default()
            },
        )
        .await
        .map_err(|error| {
            // Changes that don't read, or on another base, no try mends.
            let lasting = matches!(error, VfsError::Corrupt(_) | VfsError::OtherBase);
            Failed {
                error: format!("its workspace: {error}"),
                lasting,
            }
        })?;
        if record.pending.is_some() {
            if let Err(error) = self.finish(record, &vfs, legacy).await {
                tracing::warn!(id = %record.id, %error, "a move under way when the daemon stopped is not finished yet");
            }
            // Nothing of the working copy is in the kernel yet.
            drop(vfs.take_invalidations());
        }
        let options = self.serve_options(record, hidden, redirections);
        self.make_folders(&record.id, redirections).await;
        let served = self.mount_at_top(record, vfs, options).await?;
        Ok((served, stats))
    }

    /// Mounts `vfs` at the folder of `record`, with `options`, by the backend its record
    /// names: an NFS mount a daemon before left is taken as it is.
    async fn mount_at_top(
        &self,
        record: &mut Record,
        vfs: WorkspaceVfs<E>,
        options: ServeOptions,
    ) -> Result<Served<E, CacheSource<E>, Overlay<E>>, Failed> {
        let env = &self.shared.env;
        // An NFS mount a daemon before left is taken as it is: its marker is under it.
        let adopt = match record.nfs {
            Some(nfs) => crate::nfs::prepare(env, &record.top, nfs.port).await,
            None => false,
        };
        if !adopt {
            let (fs, top, marker) = (
                env.fs().clone(),
                record.top.clone(),
                marker(&record.id, &self.dir),
            );
            env.blocking(move || mark(&fs, &top, &marker))
                .await
                .map_err(|error| format!("marking {}: {error}", record.top.display()))?;
        }
        let mounting = |error: io::Error| format!("mounting {}: {error}", record.top.display());
        let served = match record.nfs {
            None => {
                let vfs = Arc::new(vfs);
                // A redirection hides what the working copy holds at its path, which a move
                // of the base may have brought there: said, not hidden silently.
                if let Some(redirections) = &options.redirections {
                    for (path, _) in redirections.list() {
                        let shadows = matches!(occupied(&vfs, &path).await, Ok(Some(_)));
                        if shadows {
                            tracing::warn!(id = %record.id, %path, "the working copy holds files under a redirected path: hidden while it is redirected, reachable again once it is not");
                        }
                        redirections.set_shadows(&path, shadows);
                    }
                }
                Served::Fuse(
                    crate::mount::Served::new(env, vfs, &record.top, options)
                        .await
                        .map_err(mounting)?,
                )
            }
            Some(nfs) => {
                let started = crate::nfs::Served::start(env, Arc::new(vfs), nfs, adopt, options)
                    .await
                    .map_err(mounting)?;
                if started.port() != nfs.port {
                    // Durable before the kernel knows the port, for the daemon's next start.
                    let mut written = record.clone();
                    written.token = None;
                    written.nfs = Some(NfsRecord {
                        port: started.port(),
                        ..nfs
                    });
                    let (fs, folder, saved) =
                        (env.fs().clone(), self.folder(&record.id), written.clone());
                    env.blocking(move || write_record(&fs, &folder, &saved))
                        .await
                        .map_err(|error| format!("writing the working copy's record: {error}"))?;
                    record.nfs = written.nfs;
                }
                Served::Nfs(started.mount(&record.top, adopt).await.map_err(mounting)?)
            }
        };
        Ok(served)
    }

    /// How the working copy of `record` is mounted: it leaves out the folders `hidden`, and
    /// shows the links of `redirections`.
    fn serve_options(
        &self,
        record: &Record,
        hidden: Vec<RepoPath>,
        redirections: &Arc<Redirections>,
    ) -> ServeOptions {
        let urd = serde_json::json!({
            "schema": MOUNT_SCHEMA,
            "workspace": record.id,
            "url": record.url,
            "node": self.dir,
        });
        ServeOptions {
            urd: Some(format!("{urd}\n").into_bytes()),
            hidden,
            fsname: "urd".to_owned(),
            threads: None,
            held: Some(Arc::clone(&self.shared.origins.room.held)),
            redirections: Some(Arc::clone(redirections)),
            helper: match self.helper_link() {
                Some(link) => HelperUse::Link(link),
                None => HelperUse::Off,
            },
            passthrough_min: self.settings.passthrough_min,
            allow_root: record.allow_root,
        }
    }

    /// Mounts a new working copy as `request` says.
    pub(crate) async fn mount(
        &self,
        request: pn::MountRequest,
    ) -> Result<pn::Workspace, ConnectError> {
        let env = &self.shared.env;
        let top = PathBuf::from(&request.top);
        if !top.is_absolute() {
            return Err(ConnectError::invalid_argument(format!(
                "{}: the folder of a working copy is given whole, from the root",
                top.display()
            )));
        }
        if split_url(&request.url).is_none() {
            return Err(ConnectError::invalid_argument(format!(
                "{} names no repository of a server",
                request.url
            )));
        }
        let changeset = id_text(&request.changeset, "changeset")?;
        let root_tree = id_text(&request.root_tree, "root_tree")?;
        let nfs = match request.backend.as_str() {
            "" | "fuse" => None,
            "nfs" => Some(NfsRecord::new(env).map_err(unavailable("making a salt"))?),
            other => {
                return Err(ConnectError::invalid_argument(format!(
                    "{other} is no backend: fuse or nfs"
                )));
            }
        };
        if request.allow_root && nfs.is_some() {
            return Err(ConnectError::invalid_argument(
                "root may enter FUSE mounts only (made by the privileged helper)",
            ));
        }
        let mut kept = self.kept.lock().await;
        if kept.values().any(|kept| kept.record.top == top) {
            return Err(ConnectError::already_exists(format!(
                "a working copy is already mounted at {}",
                top.display()
            )));
        }
        let (fs, at) = (env.fs().clone(), top.clone());
        env.blocking(move || empty_folder(&fs, &at))
            .await
            .map_err(|error| ConnectError::failed_precondition(error.to_string()))?;
        let id = new_id(env).map_err(unavailable("making an id"))?;
        let record = Record {
            schema: RECORD_SCHEMA.to_owned(),
            id: id.clone(),
            top,
            url: request.url.clone(),
            // The daemon keeps no token: the working copy fetches with its user's.
            token: None,
            changeset,
            root_tree,
            follows: request.follows.clone(),
            hidden: request.hidden.clone(),
            regions: request.regions.clone(),
            version: request.version,
            pending: None,
            redirections: Vec::new(),
            binds: Vec::new(),
            nfs,
            allow_root: request.allow_root,
            conflicts: Vec::new(),
        };
        let (fs, folder, written) = (env.fs().clone(), self.folder(&id), record.clone());
        env.blocking(move || write_record(&fs, &folder, &written))
            .await
            .map_err(unavailable("writing the working copy's record"))?;
        let mut opened = self.open(record).await;
        // A new one that does not mount is not kept, nor tried again.
        if let Some(error) = opened.error {
            let (fs, folder, top) = (env.fs().clone(), self.folder(&id), opened.record.top);
            let _ = env
                .blocking(move || {
                    unmark(&fs, &top)?;
                    remove_all(&fs, &folder)
                })
                .await;
            return Err(ConnectError::failed_precondition(error));
        }
        self.held_at_mount(&mut opened).await;
        let message = workspace(&opened);
        tracing::info!(%id, top = %opened.record.top.display(), url = %opened.record.url, "a working copy is mounted");
        kept.insert(id, opened);
        Ok(message)
    }

    /// Keeps in the record of the working copy `kept`, just mounted, the conflicts its head
    /// holds, as the server says, each as its mount shows it: none, said in the log, if the
    /// server can't say.
    async fn held_at_mount(&self, kept: &mut Kept<E>) {
        let Some(served) = &kept.served else {
            return;
        };
        let vfs = Arc::clone(served.vfs());
        let shown = async {
            let (client, _) = self.upstream(&kept.record, &kept.legacy).await?;
            let at = changeset_of(&kept.record).map_err(|error| error.to_string())?;
            let held = conflicts::held_at(&client, at)
                .await
                .map_err(|error| error.to_string())?;
            Ok::<_, String>(conflicts::moved(&vfs, &[], &held).await)
        }
        .await;
        let lines = match shown {
            Ok(lines) if lines.is_empty() => return,
            Ok(lines) => lines,
            Err(error) => {
                tracing::warn!(id = %kept.record.id, %error, "the conflicts of a working copy mounted are not known");
                return;
            }
        };
        let mut record = kept.record.clone();
        record.conflicts = lines;
        let env = &self.shared.env;
        let (fs, folder, written) = (env.fs().clone(), self.folder(&record.id), record.clone());
        if let Err(error) = env
            .blocking(move || write_record(&fs, &folder, &written))
            .await
        {
            tracing::warn!(id = %record.id, %error, "the conflicts of a working copy mounted are not kept");
        }
        // Shown all the same, as the mount shows them.
        kept.keep(record);
    }

    /// Unmounts the working copy `request` names, and forgets it: whether a program still
    /// used its folder.
    pub(crate) async fn unmount(&self, request: &pn::UnmountRequest) -> Result<bool, ConnectError> {
        let env = &self.shared.env;
        // A commit or a move of it under way ends first.
        let busy = {
            let kept = self.kept.lock().await;
            let id = Self::named(&kept, &request.workspace, &request.top)?;
            Arc::clone(&kept[&id].busy)
        };
        let _busy = busy.lock().await;
        let mut kept = self.kept.lock().await;
        let id = Self::named(&kept, &request.workspace, &request.top)?;
        if !request.discard
            && let Some(served) = kept.get(&id).and_then(|kept| kept.served.as_ref())
        {
            let status = served
                .vfs()
                .status()
                .await
                .map_err(|error| ConnectError::unavailable(format!("its status: {error}")))?;
            if !status.changes.is_empty() {
                return Err(ConnectError::failed_precondition(format!(
                    "the working copy at {} has {} changed file(s): they would be lost \
                     (discard them to unmount it)",
                    kept[&id].record.top.display(),
                    status.changes.len()
                )));
            }
        }
        let Some(gone) = kept.remove(&id) else {
            return Err(ConnectError::not_found("no such working copy"));
        };
        let mut lazily = false;
        if let Some(served) = gone.served {
            let vfs = Arc::clone(served.vfs());
            match served.unmount().await {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::ResourceBusy => lazily = true,
                Err(error) => {
                    tracing::warn!(%id, %error, "a working copy did not unmount whole");
                }
            }
            if let Err(error) = vfs.overlay().close().await {
                tracing::warn!(%id, %error, "a working copy's changes did not close");
            }
        } else if gone.record.nfs.is_some() {
            crate::nfs::release(env, &gone.record.top).await;
        } else {
            clean(env, &gone.record.top).await;
        }
        // The marker first: a crash before the state goes leaves a working copy that the
        // next start mounts and marks again, never a marker of none.
        let (fs, top) = (env.fs().clone(), gone.record.top.clone());
        if let Err(error) = env.blocking(move || unmark(&fs, &top)).await {
            tracing::warn!(%id, %error, "the marker under a working copy's mount was not removed");
        }
        let (fs, folder) = (env.fs().clone(), self.folder(&id));
        env.blocking(move || remove_all(&fs, &folder))
            .await
            .map_err(unavailable("removing the working copy's state"))?;
        // The folders of its redirected paths go with it: their links went with the mount.
        self.throw_away(self.redirected_folder(&id)).await;
        tracing::info!(%id, top = %gone.record.top.display(), lazily, "a working copy is unmounted");
        Ok(lazily)
    }

    /// Redirects the path `request` names in its working copy: its mount shows a link there
    /// to a folder of the daemon's, made now. Refused if the working copy holds anything
    /// there, tracked or not, for `.urd` and what is in it, and for a path inside or above
    /// another redirection; a path redirected already is kept as it is.
    ///
    /// The mount shows the link before the working copy is looked at, so that nothing is
    /// made there meanwhile; a refusal takes it away. A working copy that is not mounted is
    /// redirected in its record alone, unlooked at: the link shows, and its folder is made,
    /// when it mounts.
    pub(crate) async fn redirect(
        &self,
        request: &pn::RedirectRequest,
    ) -> Result<pn::RedirectResponse, ConnectError> {
        let (id, busy) = self.lock_of(&request.workspace).await?;
        let _busy = busy.lock().await;
        if self.record(&id).await?.nfs.is_some() {
            return Err(ConnectError::failed_precondition(
                "a working copy served over NFS shows no redirected paths yet",
            ));
        }
        let holding = self.holding(&id).await?;
        let path = repo_path(&request.path)?;
        let refused = |refused: pn::Refused| pn::RedirectResponse {
            refused: buffa::MessageField::some(refused),
            ..Default::default()
        };
        if path.components().next() == Some(URD_DIR_NAME) {
            return Ok(refused(refusal(
                pn::Refusal::REFUSAL_RESERVED,
                format!("{path} is the mount's own: it may not be redirected"),
                &path,
            )));
        }
        let bind = match request.kind.as_str() {
            "" | "link" => false,
            "bind" => true,
            other => {
                return Err(ConnectError::invalid_argument(format!(
                    "{other} is no kind of redirection: link or bind"
                )));
            }
        };
        let redirections = holding.redirections();
        if let Some(folder) = redirections.folder(&path) {
            return Ok(pn::RedirectResponse {
                redirection: buffa::MessageField::some(redirection(redirections, &path, &folder)),
                kept: true,
                workspace: buffa::MessageField::some(self.message(&id).await?),
                ..Default::default()
            });
        }
        if let Some(other) = redirections.overlapping(&path) {
            return Ok(refused(refusal(
                pn::Refusal::REFUSAL_OVERLAPS,
                format!("{path} is inside or above {other}, which is redirected"),
                &other,
            )));
        }
        let folder = self.redirected_folder(&id).join(path.as_str());
        if bind {
            redirections.add_bound(path.clone(), folder.clone());
        } else {
            redirections.add(path.clone(), folder.clone());
        }
        let Holding::Mounted(held) = &holding else {
            if let Err(error) = self.keep_redirections(&id, redirections).await {
                redirections.remove(&path);
                return Err(error);
            }
            tracing::info!(%id, %path, bind, "a path of a working copy that is not mounted is redirected");
            return Ok(pn::RedirectResponse {
                redirection: buffa::MessageField::some(redirection(redirections, &path, &folder)),
                workspace: buffa::MessageField::some(self.message(&id).await?),
                ..Default::default()
            });
        };
        let taken = match occupied(&held.vfs, &path).await {
            Ok(None) => self
                .keep_redirections(&id, &held.redirections)
                .await
                .map_err(Err),
            Ok(Some(why)) => Err(Ok(why)),
            Err(error) => Err(Err(error)),
        };
        if let Err(why) = taken {
            held.redirections.remove(&path);
            forget(held, &path).await;
            return match why {
                Ok(refusal) => Ok(refused(refusal)),
                Err(error) => Err(error),
            };
        }
        let (fs, made) = (self.shared.env.fs().clone(), folder.clone());
        if let Err(error) = self
            .shared
            .env
            .blocking(move || fs.create_dir_all(&made))
            .await
        {
            // Made when the link is read.
            tracing::warn!(id = %held.id, folder = %folder.display(), %error, "the folder of a redirected path was not made");
        }
        let warning = shown(held, &path, bind).await;
        tracing::info!(id = %held.id, %path, bind, "a path is redirected");
        Ok(pn::RedirectResponse {
            redirection: buffa::MessageField::some(redirection(&held.redirections, &path, &folder)),
            workspace: buffa::MessageField::some(self.message(&held.id).await?),
            warning,
            ..Default::default()
        })
    }

    /// Stops redirecting the path `request` names in its working copy: the mount shows what
    /// the working copy holds there again, or will once it mounts. Its folder is removed if
    /// asked, else kept, and serves the path again if it is redirected again.
    pub(crate) async fn unredirect(
        &self,
        request: &pn::UnredirectRequest,
    ) -> Result<pn::UnredirectResponse, ConnectError> {
        let (id, busy) = self.lock_of(&request.workspace).await?;
        let _busy = busy.lock().await;
        let holding = self.holding(&id).await?;
        let path = repo_path(&request.path)?;
        let redirections = holding.redirections();
        // A bind goes first, as the folder under it is about to show the working copy again.
        if let Holding::Mounted(held) = &holding
            && redirections.folder(&path).is_some()
        {
            held.notifier
                .unbind_redirection(&path)
                .await
                .map_err(|error| ConnectError::unavailable(format!("undoing its bind: {error}")))?;
        }
        let bound = redirections.asked_bound(&path);
        let Some(folder) = redirections.remove(&path) else {
            return Ok(pn::UnredirectResponse {
                refused: buffa::MessageField::some(refusal(
                    pn::Refusal::REFUSAL_NOT_REDIRECTED,
                    format!("{path} is not redirected"),
                    &path,
                )),
                ..Default::default()
            });
        };
        if let Err(error) = self.keep_redirections(&id, redirections).await {
            if bound {
                redirections.add_bound(path, folder);
            } else {
                redirections.add(path, folder);
            }
            return Err(error);
        }
        if let Holding::Mounted(held) = &holding {
            forget(held, &path).await;
        }
        if request.discard {
            self.throw_away(folder.clone()).await;
        }
        tracing::info!(id = %holding.id(), %path, discarded = request.discard, "a path is no longer redirected");
        let gone = pn::Redirection {
            path: path.as_str().to_owned(),
            folder: folder.to_string_lossy().into_owned(),
            kind: if bound { "bind" } else { "link" }.to_owned(),
            ..Default::default()
        };
        Ok(pn::UnredirectResponse {
            redirection: buffa::MessageField::some(gone),
            discarded: request.discard,
            workspace: buffa::MessageField::some(self.message(&id).await?),
            ..Default::default()
        })
    }

    /// Writes in the record of the working copy `id` the paths it redirects now,
    /// `redirections`.
    async fn keep_redirections(
        &self,
        id: &str,
        redirections: &Redirections,
    ) -> Result<(), ConnectError> {
        let mut record = self.record(id).await?;
        record.redirections = redirections
            .list()
            .into_iter()
            .map(|(path, _)| path.as_str().to_owned())
            .collect();
        record.binds = redirections
            .binds()
            .into_iter()
            .map(|(path, _)| path.as_str().to_owned())
            .collect();
        self.save(&record).await.map_err(ConnectError::unavailable)
    }

    /// Removes `folder`, a folder of a redirected path, with what it holds: moved into the
    /// trash, from where a task removes it, so that the call need not wait. A failure is
    /// logged.
    async fn throw_away(&self, folder: PathBuf) {
        let env = &self.shared.env;
        let name = match env.random_u64() {
            Ok(random) => format!("{random:016x}"),
            Err(error) => {
                tracing::warn!(folder = %folder.display(), %error, "no name in the trash for a folder of redirected paths");
                return;
            }
        };
        let (fs, trash, at) = (env.fs().clone(), self.redirections_trash(), folder.clone());
        let thrown = env
            .blocking(move || -> io::Result<Option<PathBuf>> {
                match fs.metadata(&at) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error),
                    Ok(_) => {}
                }
                fs.create_dir_all(&trash)?;
                let to = trash.join(name);
                if fs.rename(&at, &to).is_ok() {
                    return Ok(Some(to));
                }
                remove_tree(&fs, &at)?;
                Ok(None)
            })
            .await;
        match thrown {
            Ok(Some(thrown)) => self.remove_later(vec![thrown]),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(folder = %folder.display(), %error, "a folder of redirected paths was not removed");
            }
        }
    }

    /// Removes `folders`, with what they hold, in a task of their own. A failure is logged.
    fn remove_later(&self, folders: Vec<PathBuf>) {
        if folders.is_empty() {
            return;
        }
        let env = self.shared.env.clone();
        tokio::spawn(async move {
            let fs = env.fs().clone();
            env.blocking(move || {
                for folder in &folders {
                    if let Err(error) = remove_tree(&fs, folder) {
                        tracing::warn!(folder = %folder.display(), %error, "a folder of redirected paths was not removed");
                    }
                }
            })
            .await;
        });
    }

    /// Removes, at the daemon's start, the folders of redirected paths of the working copies
    /// it no longer keeps, as an unmount it did not finish left them, and the trash.
    async fn clean_redirections(&self) {
        let ids: Vec<String> = self.kept.lock().await.keys().cloned().collect();
        let env = &self.shared.env;
        let (fs, root) = (env.fs().clone(), self.dir.join(REDIRECTIONS_DIR));
        let left = env
            .blocking(move || -> io::Result<Vec<PathBuf>> {
                let entries = match fs.read_dir(&root) {
                    Ok(entries) => entries,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Ok(Vec::new());
                    }
                    Err(error) => return Err(error),
                };
                Ok(entries
                    .into_iter()
                    .filter(|entry| {
                        let name = entry.name.to_string_lossy();
                        name == REDIRECTIONS_TRASH || !ids.iter().any(|id| *id == name)
                    })
                    .map(|entry| root.join(&entry.name))
                    .collect())
            })
            .await;
        match left {
            Ok(left) => self.remove_later(left),
            Err(error) => {
                tracing::warn!(%error, "the folders of redirected paths could not be listed");
            }
        }
    }

    /// The id of the working copy named by `id`, or else by its folder `top`.
    fn named(
        kept: &BTreeMap<String, Kept<E>>,
        id: &str,
        top: &str,
    ) -> Result<String, ConnectError> {
        if !id.is_empty() {
            return if kept.contains_key(id) {
                Ok(id.to_owned())
            } else {
                Err(ConnectError::not_found(format!("no working copy {id}")))
            };
        }
        let top = Path::new(top);
        kept.iter()
            .find(|(_, kept)| kept.record.top == top)
            .map(|(id, _)| id.clone())
            .ok_or_else(|| {
                ConnectError::not_found(format!("no working copy is mounted at {}", top.display()))
            })
    }

    /// The status of the working copy `request` names, its changes made durable first; and
    /// how each conflict its head holds stands, as a materialized working copy's status
    /// says it, from the conflicts the daemon holds in memory, each encoded once.
    pub(crate) async fn status(
        &self,
        request: &pn::StatusRequest,
    ) -> Result<PreEncoded<pn::StatusResponse>, ConnectError> {
        let (vfs, message, known) = {
            let kept = self.kept.lock().await;
            let id = Self::named(&kept, &request.workspace, "")?;
            let kept = &kept[&id];
            let Some(served) = &kept.served else {
                return Err(ConnectError::unavailable(format!(
                    "the working copy at {} is not mounted: {}",
                    kept.record.top.display(),
                    kept.error.as_deref().unwrap_or("unknown")
                )));
            };
            (
                Arc::clone(served.vfs()),
                workspace(kept),
                Arc::clone(&kept.known),
            )
        };
        let failed = |error: VfsError| ConnectError::unavailable(format!("its status: {error}"));
        // What a status says changed outlives a crash of the daemon: made durable first.
        vfs.sync().await.map_err(failed)?;
        let mut full: Option<Arc<Status>> = None;
        let (changes, token, complete) = if request.since.is_empty() {
            let status: Arc<Status> = vfs.status().await.map_err(failed)?;
            let answer = (status.changes.clone(), status.token, true);
            full = Some(status);
            answer
        } else {
            let since: JournalToken = request.since.parse().map_err(|_| {
                ConnectError::invalid_argument(format!(
                    "{}: not a token of a status",
                    request.since
                ))
            })?;
            let status = vfs.status_since(since).await.map_err(failed)?;
            (status.changes, status.token, status.complete)
        };
        let mut answer = pn::StatusResponse {
            changes: changes.iter().map(service::change).collect(),
            token: token.to_string(),
            complete,
            workspace: buffa::MessageField::some(message),
            ..Default::default()
        }
        .encode_to_vec();
        // A conflict stands by the whole status, whatever changed since a token.
        match full {
            _ if known.is_empty() => Ok(()),
            Some(status) => known.said(&vfs, &status.changes, &mut answer).await,
            None => {
                let status = vfs.status().await.map_err(failed)?;
                known.said(&vfs, &status.changes, &mut answer).await
            }
        }
        .map_err(ConnectError::unavailable)?;
        Ok(PreEncoded::from_bytes_unchecked(answer))
    }

    /// Records the changes of the working copy `request` names, or those of its paths, as
    /// a changeset on the server, built as a materialized working copy builds it; then
    /// moves the working copy onto it.
    ///
    /// The changeset is named in the working copy's record before the server is asked
    /// ([`Pending`]): if the daemon stops before the move, its next start asks the server
    /// whether it took it, and finishes the move if it did. A refusal of the server leaves
    /// the working copy as it was.
    pub(crate) async fn commit(
        &self,
        request: pn::CommitRequest,
    ) -> Result<pn::CommitResponse, ConnectError> {
        let held = self.hold(&request.workspace).await?;
        let _busy = held.busy.lock().await;
        let mut record = self.settle(&held).await?;
        let (client, followed) = self
            .upstream(&record, &held.legacy)
            .await
            .map_err(ConnectError::unavailable)?;
        let parent = changeset_of(&record)?;
        let shown = conflicts::record_of(&record.conflicts);
        let made = match commit::prepare(&held.vfs, &client, (parent, &shown), &request).await? {
            Prepared::Refused(refused) => {
                return Ok(pn::CommitResponse {
                    refused: buffa::MessageField::some(refused),
                    workspace: buffa::MessageField::some(self.message(&held.id).await?),
                    ..Default::default()
                });
            }
            Prepared::Made(made) => made,
        };
        record.pending = Some(Pending {
            changeset: made.id.hash().to_string(),
            ..Pending::default()
        });
        self.save(&record)
            .await
            .map_err(ConnectError::unavailable)?;
        let sent = match &followed {
            Followed::Workspace(name) => client
                .create_changesets(name, vec![made.bytes.clone()], record.version)
                .await
                .map(|created| created.version),
            Followed::Ref(_) => client
                .put_changesets(vec![made.bytes.clone()])
                .await
                .map(|_| record.version + 1),
        };
        let version = match sent {
            Ok(version) => version,
            Err(error) => {
                let refused = matches!(error, Error::Moved { .. } | Error::Refused(_));
                // An answer lost on the way: the server's head says whether it took it.
                let taken = if refused {
                    Ok(None)
                } else {
                    commit::taken(&client, &followed, made.id, record.version).await
                };
                match taken {
                    Ok(Some(version)) => version,
                    Ok(None) => {
                        record.pending = None;
                        self.save(&record)
                            .await
                            .map_err(ConnectError::unavailable)?;
                        return Err(commit::upstream(&error));
                    }
                    // Not known: the working copy asks again before its next commit or move.
                    Err(_) => return Err(commit::upstream(&error)),
                }
            }
        };
        let warnings = match &followed {
            Followed::Ref(name) => commit::follow_ref(&client, name, parent, made.id).await,
            Followed::Workspace(_) => Vec::new(),
        };
        let tree = client
            .root_tree(made.id)
            .await
            .map_err(|error| commit::upstream(&error))?;
        let target = Target {
            changeset: made.id.hash(),
            tree: tree.hash(),
            version,
            follows: None,
        };
        // Taken: a daemon that stops from here on finishes the move without the server.
        record.pending = Some(Pending {
            changeset: made.id.hash().to_string(),
            root_tree: Some(tree.hash().to_string()),
            version: Some(version),
            follows: None,
            conflicts: None,
        });
        self.save(&record)
            .await
            .map_err(ConnectError::unavailable)?;
        let report = self.go(&mut record, &held.vfs, &target, None).await;
        tell(&held, &report.map_err(ConnectError::unavailable)?).await;
        Ok(pn::CommitResponse {
            changeset: made.id.hash().as_bytes().to_vec(),
            parents: made
                .parents
                .iter()
                .map(|parent| parent.hash().as_bytes().to_vec())
                .collect(),
            added: made.added,
            modified: made.modified,
            removed: made.removed,
            warnings,
            workspace: buffa::MessageField::some(self.message(&held.id).await?),
            ..Default::default()
        })
    }

    /// Folds the changes of the working copy `request` names into a changeset of the stack
    /// of the workspace it follows, as the server amends it (`RepoApi::amend`), then moves the
    /// working copy onto the new head, as a commit does: the changes folded in are no longer
    /// changes, the others stay. Refused, before the server is asked, if the working copy
    /// follows a ref, or for a change at a path that a changeset above the one amended
    /// changes. The server makes the new head, so the move is named in the working copy's
    /// record only once the server answered: a daemon that stops before leaves the working
    /// copy behind the workspace, as another's move would, until a sync.
    pub(crate) async fn amend(
        &self,
        request: pn::CommitRequest,
    ) -> Result<pn::CommitResponse, ConnectError> {
        let held = self.hold(&request.workspace).await?;
        let _busy = held.busy.lock().await;
        let mut record = self.settle(&held).await?;
        let (client, followed) = self
            .upstream(&record, &held.legacy)
            .await
            .map_err(ConnectError::unavailable)?;
        let Followed::Workspace(name) = &followed else {
            let refusal = commit::refused(
                pn::Refusal::REFUSAL_NO_STACK,
                "the working copy follows a ref, not a workspace: there is no stack to amend"
                    .to_owned(),
            );
            return self.refused_commit(&held.id, refusal).await;
        };
        let on = changeset_of(&record)?;
        let target = if request.into.is_empty() {
            on
        } else {
            let hash = <[u8; 32]>::try_from(request.into.as_slice())
                .map_err(|_| ConnectError::invalid_argument("into: an id of 32 bytes"))?;
            ChangesetId::from_hash(Hash::from_bytes(hash))
        };
        let onto = request
            .onto
            .as_deref()
            .map(urd_engine::RefName::new)
            .transpose()
            .map_err(|error| ConnectError::invalid_argument(format!("onto: {error}")))?;
        let shown = conflicts::record_of(&record.conflicts);
        let prepared =
            commit::prepare_amend(&held.vfs, &client, (on, target, &shown), &request).await?;
        let commit::Edits {
            files: edits,
            added,
            modified,
            removed,
        } = match prepared {
            commit::PreparedAmend::Refused(refusal) => {
                return self.refused_commit(&held.id, refusal).await;
            }
            commit::PreparedAmend::Made(edits) => edits,
        };
        let call = urd_engine::Amend {
            workspace: name.clone(),
            expected: record.version,
            onto,
            target,
            edits,
            message: (!request.message.is_empty()).then(|| request.message.clone()),
            committer: Some(urd_types::changeset::Person {
                name: request.author_name.clone(),
                email: request.author_email.clone(),
            }),
            agent: commit::agent(&request)?.map(Box::new),
        };
        let amended = client
            .amend(call)
            .await
            .map_err(|error| commit::upstream(&error))?;
        if amended.changed() {
            let new_head = amended.workspace.head.unwrap_or(on);
            let to = (new_head, amended.workspace.version);
            self.follow_amend(&held, &mut record, &client, to, Vec::new())
                .await?;
        }
        let new = client
            .changesets(&[amended.new])
            .await
            .map_err(|error| commit::upstream(&error))?;
        let parents = new
            .into_iter()
            .flatten()
            .flat_map(|changeset| changeset.parents)
            .map(|parent| parent.hash().as_bytes().to_vec())
            .collect();
        Ok(pn::CommitResponse {
            parents,
            workspace: buffa::MessageField::some(self.message(&held.id).await?),
            ..amended_response(&amended, [added, modified, removed])
        })
    }

    /// Moves the working copy `held`, whose record is `record`, onto `to`, the new head an
    /// amend on the server made at version `version` of its workspace, as a commit moves it.
    /// Its conflicts are those the server says `to` holds, if it held any: an amend touches
    /// none. What the kernel is told of the move is told with the paths `changed` too.
    async fn follow_amend(
        &self,
        held: &Held<E>,
        record: &mut Record,
        client: &RemoteClient,
        (to, version): (ChangesetId, u64),
        changed: Vec<RepoPath>,
    ) -> Result<(), ConnectError> {
        let tree = client
            .root_tree(to)
            .await
            .map_err(|error| commit::upstream(&error))?;
        let held_there = if record.conflicts.is_empty() {
            None
        } else {
            let there = conflicts::held_at(client, to).await;
            Some(there.map_err(|error| commit::upstream(&error))?)
        };
        let target = Target {
            changeset: to.hash(),
            tree: tree.hash(),
            version,
            follows: None,
        };
        // Taken: a daemon that stops from here on finishes the move without the server.
        record.pending = Some(Pending {
            changeset: to.hash().to_string(),
            root_tree: Some(tree.hash().to_string()),
            version: Some(version),
            follows: None,
            conflicts: held_there,
        });
        self.save(record).await.map_err(ConnectError::unavailable)?;
        let mut report = self
            .go(record, &held.vfs, &target, None)
            .await
            .map_err(ConnectError::unavailable)?;
        report.changed.extend(changed);
        tell(held, &report).await;
        Ok(())
    }

    /// The answer of a commit or an amend of the working copy `id` that the daemon refused as
    /// `refused`, before the server was asked.
    async fn refused_commit(
        &self,
        id: &str,
        refused: pn::Refused,
    ) -> Result<pn::CommitResponse, ConnectError> {
        Ok(pn::CommitResponse {
            refused: buffa::MessageField::some(refused),
            workspace: buffa::MessageField::some(self.message(id).await?),
            ..Default::default()
        })
    }

    /// Moves the working copy `request` names to the changeset it names, merging its
    /// changes into it: refused if the working copy is no longer on the changeset the
    /// request expects. The move is named in the working copy's record before it starts,
    /// so that the daemon's next start finishes one it cut.
    pub(crate) async fn move_to(
        &self,
        request: pn::MoveRequest,
    ) -> Result<pn::MoveResponse, ConnectError> {
        let held = self.hold(&request.workspace).await?;
        let _busy = held.busy.lock().await;
        let mut record = self.settle(&held).await?;
        let from = id_text(&request.from, "from")?;
        let changeset = id_text(&request.changeset, "changeset")?;
        let tree = id_text(&request.root_tree, "root_tree")?;
        let follows = (!request.follows.is_empty()).then(|| request.follows.clone());
        if let Some(follows) = &follows
            && Followed::parse(follows).is_none()
        {
            return Err(ConnectError::invalid_argument(format!(
                "follows: {follows:?} names neither a workspace nor a ref"
            )));
        }
        if from != record.changeset {
            return Ok(pn::MoveResponse {
                refused: buffa::MessageField::some(commit::refused(
                    pn::Refusal::REFUSAL_MOVED,
                    format!(
                        "the working copy moved to {} meanwhile, from {from}",
                        record.changeset
                    ),
                )),
                workspace: buffa::MessageField::some(self.message(&held.id).await?),
                ..Default::default()
            });
        }
        let target = Target {
            changeset: parse_hash(&changeset)?,
            tree: parse_hash(&tree)?,
            version: request.version,
            follows: follows.clone(),
        };
        // The conflicts it goes to, with why: named before it goes.
        let held_there =
            conflicts::held_of(&request.held).map_err(ConnectError::invalid_argument)?;
        record.pending = Some(Pending {
            changeset,
            root_tree: Some(tree),
            version: Some(request.version),
            follows,
            conflicts: Some(held_there),
        });
        self.save(&record)
            .await
            .map_err(ConnectError::unavailable)?;
        let allowed = Allowed::new(request.commands.iter().map(|command| {
            let line = urd_text::Command {
                program: command.program.clone(),
                args: command.args.clone(),
            };
            (line, PathBuf::from(&command.path))
        }));
        let report = self
            .go(&mut record, &held.vfs, &target, Some(allowed))
            .await
            .map_err(ConnectError::unavailable)?;
        tell(&held, &report).await;
        Ok(pn::MoveResponse {
            workspace: buffa::MessageField::some(self.message(&held.id).await?),
            merged: report
                .merged
                .iter()
                .map(|path| path.as_str().to_owned())
                .collect(),
            conflicts: report.conflicts.iter().map(service::conflict).collect(),
            resolved: report.resolved.iter().map(service::resolved).collect(),
            regenerate: report.regenerate.iter().map(service::regenerate).collect(),
            refused_commands: report.refused.iter().map(service::refused).collect(),
            ..Default::default()
        })
    }

    /// Settles the conflicts of the working copy `request` names, as a materialized working
    /// copy's `urd resolve` does: the paths named (each a conflicted path or a side file
    /// shown for one), or all; what each takes, its file in the working copy or a side; the
    /// changesets of the workspace that hold them, each amended on the server, the newest
    /// first, the changesets above rebased; then the files of the sides taken written, the
    /// side files removed, and the working copy moved onto the new head, as an amend moves
    /// it, its record of conflicts with it. Refused, before the server is asked, for a path
    /// that holds no conflict, or a working copy that follows a ref.
    pub(crate) async fn resolve(
        &self,
        request: pn::ResolveRequest,
    ) -> Result<pn::ResolveResponse, ConnectError> {
        let held = self.hold(&request.workspace).await?;
        let _busy = held.busy.lock().await;
        let mut record = self.settle(&held).await?;
        let side = match request.take.as_str() {
            "" => None,
            side @ ("ours" | "theirs" | "base") => Some(side),
            other => {
                return Err(ConnectError::invalid_argument(format!(
                    "take: {other:?} is no side: ours, theirs or base"
                )));
            }
        };
        let paths = request
            .paths
            .iter()
            .map(|path| repo_path(path))
            .collect::<Result<Vec<_>, _>>()?;
        let refuse = |refused: pn::Refused| async {
            Ok(pn::ResolveResponse {
                refused: buffa::MessageField::some(refused),
                workspace: buffa::MessageField::some(self.message(&held.id).await?),
                ..Default::default()
            })
        };
        let (client, followed) = self
            .upstream(&record, &held.legacy)
            .await
            .map_err(ConnectError::unavailable)?;
        let Followed::Workspace(name) = followed else {
            let refused = commit::refused(
                pn::Refusal::REFUSAL_NO_STACK,
                "the working copy follows a ref, not a workspace: there is no stack to amend"
                    .to_owned(),
            );
            return refuse(refused).await;
        };
        let shown = conflicts::record_of(&record.conflicts);
        let wanted = match conflicts::wanted(&shown, &paths) {
            Ok(wanted) => wanted,
            Err(path) => {
                let refused = pn::Refused {
                    refusal: pn::Refusal::REFUSAL_NOT_CONFLICTED.into(),
                    message: format!("{path} holds no conflict in {}", record.changeset),
                    path: path.as_str().to_owned(),
                    ..Default::default()
                };
                return refuse(refused).await;
            }
        };
        let status = held.vfs.status().await.map_err(|error| {
            ConnectError::unavailable(format!("the working copy's status: {error}"))
        })?;
        let standing = conflicts::states(&held.vfs, &shown, &status.changes)
            .await
            .map_err(ConnectError::unavailable)?;
        let mut taken = Vec::new();
        let mut left = Vec::new();
        for entry in &standing {
            let chosen = if wanted.contains(&entry.path) {
                conflicts::take(&held.vfs, entry, side, request.force)
                    .await
                    .map_err(ConnectError::unavailable)?
            } else {
                None
            };
            match chosen {
                Some(chosen) => taken.push(chosen),
                None => left.push(entry.path.as_str().to_owned()),
            }
        }
        let call = (name, &request, client);
        let (resolved, amended) = match self.amend_holders(&held, &mut record, call, taken).await? {
            Ok(done) => done,
            Err(refused) => return refuse(refused).await,
        };
        Ok(pn::ResolveResponse {
            workspace: buffa::MessageField::some(self.message(&held.id).await?),
            resolved,
            amended,
            left,
            ..Default::default()
        })
    }

    /// Amends the changesets that hold the conflicts of `taken`, of the workspace `name` of
    /// the working copy `held` on the server of `client`, the newest first, as `request`
    /// says who settles them; then writes the sides taken and moves the working copy onto
    /// the new head. Each path resolved, and each changeset amended; or why the daemon
    /// refused, before an amend.
    async fn amend_holders(
        &self,
        held: &Held<E>,
        record: &mut Record,
        (name, request, client): (urd_engine::WorkspaceName, &pn::ResolveRequest, RemoteClient),
        taken: Vec<conflicts::Taken>,
    ) -> Result<Result<Resolution, pn::Refused>, ConnectError> {
        let upstream = |error: Error| commit::upstream(&error);
        let on = changeset_of(record)?;
        if taken.is_empty() {
            return Ok(Ok((Vec::new(), Vec::new())));
        }
        let open = taken.iter().map(|t| (t.path.clone(), t.conflict)).collect();
        let holders = crate::conflicts::holders(&client, on, open)
            .await
            .map_err(upstream)?;
        let send: Vec<urd_wc::Change> = taken.iter().filter_map(|t| t.send.clone()).collect();
        if !send.is_empty() {
            let access = client.region_access().await.map_err(upstream)?;
            if let Some(refused) = commit::put_contents(&held.vfs, &client, &send, &access).await? {
                return Ok(Err(refused));
            }
        }
        let onto = request
            .onto
            .as_deref()
            .map(urd_engine::RefName::new)
            .transpose()
            .map_err(|error| ConnectError::invalid_argument(format!("onto: {error}")))?;
        let mut groups: BTreeMap<(usize, ChangesetId), BTreeMap<RepoPath, urd_engine::Edit>> =
            BTreeMap::new();
        let mut resolved = Vec::new();
        for chosen in &taken {
            if let Some(&(depth, holder)) = holders.get(&chosen.path) {
                let edits = groups.entry((depth, holder)).or_default();
                edits.insert(chosen.path.clone(), chosen.edit.clone());
                resolved.push(pn::ResolvedConflict {
                    path: chosen.path.as_str().to_owned(),
                    changeset: holder.hash().as_bytes().to_vec(),
                    taken: chosen.what.to_owned(),
                    ..Default::default()
                });
            }
        }
        let mut version = record.version;
        let mut new_head = None;
        let mut amended = Vec::new();
        for ((_, holder), edits) in groups {
            let call = urd_engine::Amend {
                workspace: name.clone(),
                expected: version,
                onto: onto.clone(),
                target: holder,
                edits,
                message: None,
                committer: Some(urd_types::changeset::Person {
                    name: request.committer_name.clone(),
                    email: request.committer_email.clone(),
                }),
                agent: None,
            };
            let done = client.amend(call).await.map_err(upstream)?;
            version = done.workspace.version;
            new_head = done.workspace.head;
            amended.push(amended_holder(&done));
        }
        if let Some(to) = new_head {
            let changed = conflicts::write_taken(&held.vfs, &taken)
                .await
                .map_err(ConnectError::unavailable)?;
            self.follow_amend(held, record, &client, (to, version), changed)
                .await?;
        }
        Ok(Ok((resolved, amended)))
    }

    /// What the merges of a move of the working copy of `record` use: the commands
    /// `allowed`, run in its folder, the merge by syntax trees, and the resolutions of its
    /// repository, if they open. Without commands, as for a move no command line asked
    /// for, none runs, and none is said to be refused; with commands, even none, a command
    /// not allowed is reported.
    async fn merging(&self, record: &Record, allowed: Option<Allowed>) -> Merging {
        let commands = allowed
            .map(|allowed| Arc::new(allowed.in_dir(&record.top)) as Arc<dyn urd_text::Commands>);
        Merging {
            commands,
            syntax: self
                .syntax
                .clone()
                .ok()
                .map(|pool| Arc::new(pool) as Arc<dyn urd_text::SyntaxMerge>),
            resolutions: self
                .resolutions_of(record)
                .await
                .map(|store| store as Arc<dyn urd_vfs::Resolutions>),
        }
    }

    /// The resolutions learned in the working copies of the repository of `record`, read
    /// with its regions; `None`, said in the log, if they can't be opened.
    async fn resolutions_of(&self, record: &Record) -> Option<Arc<ResolutionStore<E>>> {
        let (origin, repo) = split_url(&record.url)?;
        let key = files_key(&origin, &repo, &record.regions);
        if let Some(store) = self
            .resolutions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return Some(Arc::clone(store));
        }
        let (env, dir) = (
            self.shared.env.clone(),
            self.dir.join(RESOLUTIONS_DIR).join(&key),
        );
        let opened = self
            .shared
            .env
            .blocking(move || ResolutionStore::open(env, &dir))
            .await;
        match opened {
            Ok(store) => {
                let mut stores = self
                    .resolutions
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                Some(Arc::clone(stores.entry(key).or_insert(Arc::new(store))))
            }
            Err(error) => {
                tracing::warn!(id = %record.id, %error, "the resolutions learned don't open");
                None
            }
        }
    }

    /// What a commit or a move of the working copy `id`, mounted, holds of it.
    async fn hold(&self, id: &str) -> Result<Held<E>, ConnectError> {
        let kept = self.kept.lock().await;
        let id = Self::named(&kept, id, "")?;
        let kept = &kept[&id];
        let Some(served) = &kept.served else {
            return Err(ConnectError::unavailable(format!(
                "the working copy at {} is not mounted: {}",
                kept.record.top.display(),
                kept.error.as_deref().unwrap_or("unknown")
            )));
        };
        Ok(Held {
            id,
            vfs: Arc::clone(served.vfs()),
            notifier: served.notifier(),
            busy: Arc::clone(&kept.busy),
            legacy: Arc::clone(&kept.legacy),
            redirections: Arc::clone(&kept.redirections),
        })
    }

    /// The id of the working copy named by `id`, and the lock its commits, moves,
    /// redirections, unmount and tries to mount hold: one at a time.
    async fn lock_of(
        &self,
        id: &str,
    ) -> Result<(String, Arc<tokio::sync::Mutex<()>>), ConnectError> {
        let kept = self.kept.lock().await;
        let id = Self::named(&kept, id, "")?;
        let busy = Arc::clone(&kept[&id].busy);
        Ok((id, busy))
    }

    /// What a redirection of the working copy `id` holds of it, under its lock: as it is
    /// now, mounted or not.
    async fn holding(&self, id: &str) -> Result<Holding<E>, ConnectError> {
        let kept = self.kept.lock().await;
        let kept = kept
            .get(id)
            .ok_or_else(|| ConnectError::not_found(format!("no working copy {id}")))?;
        Ok(match &kept.served {
            Some(served) => Holding::Mounted(Held {
                id: id.to_owned(),
                vfs: Arc::clone(served.vfs()),
                notifier: served.notifier(),
                busy: Arc::clone(&kept.busy),
                legacy: Arc::clone(&kept.legacy),
                redirections: Arc::clone(&kept.redirections),
            }),
            None => Holding::Unmounted {
                id: id.to_owned(),
                redirections: Arc::clone(&kept.redirections),
            },
        })
    }

    /// The record of the working copy `id`, as kept now.
    async fn record(&self, id: &str) -> Result<Record, ConnectError> {
        self.kept
            .lock()
            .await
            .get(id)
            .map(|kept| kept.record.clone())
            .ok_or_else(|| ConnectError::not_found(format!("no working copy {id}")))
    }

    /// The message of the working copy `id`, as kept now.
    async fn message(&self, id: &str) -> Result<pn::Workspace, ConnectError> {
        self.kept
            .lock()
            .await
            .get(id)
            .map(workspace)
            .ok_or_else(|| ConnectError::not_found(format!("no working copy {id}")))
    }

    /// Writes `record` in the folder of its working copy, durably, and keeps it: without
    /// the token an older daemon kept in it.
    async fn save(&self, record: &Record) -> Result<(), String> {
        let env = &self.shared.env;
        let mut written = record.clone();
        written.token = None;
        let (fs, folder, saved) = (env.fs().clone(), self.folder(&record.id), written.clone());
        env.blocking(move || write_record(&fs, &folder, &saved))
            .await
            .map_err(|error| format!("writing the working copy's record: {error}"))?;
        if let Some(kept) = self.kept.lock().await.get_mut(&record.id) {
            kept.keep(written);
        }
        Ok(())
    }

    /// The record of the working copy `held`, once the move its record names as under way
    /// is finished, if one is; the kernel told what it made stale.
    ///
    /// # Errors
    ///
    /// `unavailable` if it can't be finished yet, as the server can't say whether it took
    /// a commit: nothing else may move the working copy until it is.
    async fn settle(&self, held: &Held<E>) -> Result<Record, ConnectError> {
        let mut record = self.record(&held.id).await?;
        if record.pending.is_some() {
            let finished = self.finish(&mut record, &held.vfs, &held.legacy).await;
            match finished {
                Ok(Some(report)) => tell(held, &report).await,
                Ok(None) => {}
                Err(error) => {
                    return Err(ConnectError::unavailable(format!(
                        "a commit or a move of the working copy under way is not finished:                          {error}"
                    )));
                }
            }
        }
        Ok(record)
    }

    /// Finishes on `vfs` the move that `record` names as under way: a commit whose root
    /// tree is not known yet goes on only once the server's head says it took the
    /// changeset, and is forgotten if it did not. The record is written again once done;
    /// the report of the move, if one was made.
    async fn finish(
        &self,
        record: &mut Record,
        vfs: &WorkspaceVfs<E>,
        legacy: &Legacy,
    ) -> Result<Option<MoveReport>, String> {
        let Some(pending) = record.pending.clone() else {
            return Ok(None);
        };
        let changeset: Hash = pending
            .changeset
            .parse()
            .map_err(|_| "the changeset under way is no id".to_owned())?;
        let target = if let (Some(tree), Some(version)) = (&pending.root_tree, pending.version) {
            Target {
                changeset,
                tree: tree
                    .parse()
                    .map_err(|_| "the tree under way is no id".to_owned())?,
                version,
                follows: pending.follows.clone(),
            }
        } else {
            let (client, followed) = self.upstream(record, legacy).await?;
            let id = ChangesetId::from_hash(changeset);
            let taken = commit::taken(&client, &followed, id, record.version)
                .await
                .map_err(|error| format!("whether the server took {id}: {error}"))?;
            let Some(version) = taken else {
                tracing::info!(id = %record.id, changeset = %id, "a commit the server did not take is forgotten");
                record.pending = None;
                self.save(record).await?;
                return Ok(None);
            };
            if let Followed::Ref(name) = &followed
                && let Ok(parent) = record.changeset.parse::<Hash>()
            {
                let from = ChangesetId::from_hash(parent);
                for warning in commit::follow_ref(&client, name, from, id).await {
                    tracing::warn!(id = %record.id, %warning, "a ref was not moved to a commit");
                }
            }
            let tree = client
                .root_tree(id)
                .await
                .map_err(|error| format!("the tree of {id}: {error}"))?;
            Target {
                changeset,
                tree: tree.hash(),
                version,
                follows: pending.follows.clone(),
            }
        };
        tracing::info!(id = %record.id, changeset = %target.changeset, "a move under way is finished");
        self.go(record, vfs, &target, None).await.map(Some)
    }

    /// Moves `vfs` to `target`, then its record, durably, with the conflicts the move under
    /// way names, as `vfs` shows them now (those it had, if it names none). Its merges run
    /// the commands `allowed`, if given, merge by syntax trees, and take and learn the
    /// resolutions of its repository.
    async fn go(
        &self,
        record: &mut Record,
        vfs: &WorkspaceVfs<E>,
        target: &Target,
        allowed: Option<Allowed>,
    ) -> Result<MoveReport, String> {
        let merging = self.merging(record, allowed).await;
        // To another workspace: its source fetches there from now on, as what the move
        // reads of the base it moves to may be unlanded work of that workspace. A move that
        // fails leaves it as it was.
        let following = lock(&self.following).get(&record.id).cloned();
        let before = match (&following, &target.follows) {
            (Some(following), Some(follows)) => Some(std::mem::replace(
                &mut *write(following),
                workspace_of(follows),
            )),
            _ => None,
        };
        let moved = vfs
            .move_base_with(
                TreeId::from_hash(target.tree),
                &MoveLabels::default(),
                &merging,
            )
            .await
            .map_err(|error| format!("moving its base: {error}"));
        let report = match (moved, following, before) {
            (Ok(report), ..) => report,
            (Err(error), Some(following), Some(before)) => {
                *write(&following) = before;
                return Err(error);
            }
            (Err(error), ..) => return Err(error),
        };
        let held = record
            .pending
            .as_mut()
            .and_then(|pending| pending.conflicts.take());
        if let Some(held) = held {
            record.conflicts = conflicts::moved(vfs, &record.conflicts, &held).await;
        }
        record.changeset = target.changeset.to_string();
        record.root_tree = target.tree.to_string();
        record.version = target.version;
        if let Some(follows) = &target.follows {
            record.follows.clone_from(follows);
        }
        record.pending = None;
        self.save(record).await?;
        Ok(report)
    }

    /// How long until the next try to mount a working copy that is not mounted, if one is
    /// to come.
    async fn next_try(&self) -> Option<Duration> {
        let now = self.shared.env.now();
        self.kept
            .lock()
            .await
            .values()
            .filter(|kept| kept.served.is_none())
            .filter_map(|kept| kept.retry)
            .map(|retry| retry.at.duration_since(now).unwrap_or_default())
            .min()
    }

    /// Tries to mount again each working copy whose try is due, one after the other, until
    /// the daemon stops.
    async fn retry_due(&self, stopping: &tokio::sync::Semaphore) {
        let now = self.shared.env.now();
        let due: Vec<String> = self
            .kept
            .lock()
            .await
            .iter()
            .filter(|(_, kept)| {
                kept.served.is_none() && kept.retry.is_some_and(|retry| retry.at <= now)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            if stopping.is_closed() {
                return;
            }
            self.retry(&id).await;
        }
    }

    /// Tries to mount again the working copy `id`, if it is kept and not mounted: it is
    /// mounted, its error gone; or it waits for the next try, its error the new one.
    async fn retry(&self, id: &str) {
        let env = &self.shared.env;
        let (busy, legacy, redirections) = {
            let kept = self.kept.lock().await;
            let Some(kept) = kept.get(id) else {
                return;
            };
            (
                Arc::clone(&kept.busy),
                Arc::clone(&kept.legacy),
                Arc::clone(&kept.redirections),
            )
        };
        // An unmount of it ends first, or waits for the try.
        let _busy = busy.lock().await;
        let record = {
            let kept = self.kept.lock().await;
            match kept.get(id) {
                Some(kept) if kept.served.is_none() && kept.retry.is_some() => kept.record.clone(),
                _ => return,
            }
        };
        let mut record = record;
        clean(env, &record.top).await;
        let served = self.serve(&mut record, &legacy, &redirections).await;
        let mut kept = self.kept.lock().await;
        let Some(kept) = kept.get_mut(id) else {
            return;
        };
        kept.keep(record);
        match served {
            Ok((served, stats)) => {
                tracing::info!(%id, top = %kept.record.top.display(), "a working copy is mounted at last");
                kept.served = Some(served);
                kept.stats = Some(stats);
                kept.error = None;
                kept.retry = None;
            }
            Err(failed) => {
                kept.retry = kept
                    .retry
                    .filter(|_| !failed.lasting)
                    .map(|retry| retry.next(env.now()));
                let again = kept.retry.map(|retry| retry.wait);
                tracing::warn!(%id, error = %failed.error, ?again, "a working copy did not mount again");
                kept.error = Some(failed.error);
            }
        }
    }

    /// Every working copy kept.
    pub(crate) async fn list(&self) -> Vec<pn::Workspace> {
        self.kept.lock().await.values().map(workspace).collect()
    }

    /// What the source of the working copy `id` counted, if it is mounted.
    pub(crate) async fn stats(&self, id: &str) -> Option<Arc<SourceStats>> {
        self.kept.lock().await.get(id)?.stats.clone()
    }

    /// Makes the changes of each mounted working copy durable, and tells the kernel what
    /// changes it didn't make left stale. A failure is logged.
    pub(crate) async fn tick(&self) {
        let kept = self.kept.lock().await;
        for (id, kept) in kept.iter() {
            let Some(served) = &kept.served else {
                continue;
            };
            if let Err(error) = served.vfs().sync().await {
                tracing::warn!(%id, %error, "a working copy's changes were not made durable");
            }
            if let Err(error) = served.invalidate().await {
                tracing::warn!(%id, %error, "the kernel was not told what is stale");
            }
        }
    }

    /// Unmounts every working copy, at the daemon's stop, after making its changes
    /// durable: they are kept for the next start.
    pub(crate) async fn stop(&self) {
        let mut kept = self.kept.lock().await;
        for (id, kept) in kept.iter_mut() {
            let Some(served) = kept.served.take() else {
                continue;
            };
            let vfs = Arc::clone(served.vfs());
            match served.unmount().await {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::ResourceBusy => {
                    tracing::info!(%id, "a working copy in use is unmounted lazily");
                }
                Err(error) => tracing::warn!(%id, %error, "a working copy did not unmount whole"),
            }
            if let Err(error) = vfs.overlay().close().await {
                tracing::warn!(%id, %error, "a working copy's changes did not close");
            }
        }
    }
}

/// Unmounts what a daemon that died left at `top`: a folder that answers `ENOTCONN`.
///
/// The kernel still answers for what it kept of the dead mount, as the attributes of its
/// top, until they expire: a name it never looked up is asked instead, which only the
/// daemon could answer.
async fn clean<E: Env>(env: &E, top: &Path) {
    // An NFS mount is never looked into: its server may be gone, and the client waits for
    // it. Its working copy takes it again, or lets it go.
    if crate::nfs::is_mounted(env, top).await {
        return;
    }
    let probe = match env.random_u64() {
        Ok(random) => top.join(format!(".urd-probe-{random:016x}")),
        Err(error) => {
            tracing::warn!(top = %top.display(), %error, "no name to look for what a daemon that died left");
            return;
        }
    };
    let fs = env.fs().clone();
    let left = env
        .blocking(move || {
            fs.metadata(&probe).err().is_some_and(|error| {
                error.raw_os_error() == Some(rustix::io::Errno::NOTCONN.raw_os_error())
            })
        })
        .await;
    if left {
        let at = top.to_path_buf();
        // Through the helper, if it made it; else as this user's.
        let unmounted = move || match HelperLink::connect().map(|link| link.unmount(&at)) {
            Some(Ok(())) => Ok(()),
            _ => urd_fuse::mount::unmount(&at, true),
        };
        match env.blocking(unmounted).await {
            Ok(()) => {
                tracing::info!(top = %top.display(), "what a daemon that died left mounted is unmounted");
            }
            Err(error) => {
                tracing::warn!(top = %top.display(), %error, "what a daemon that died left mounted was not unmounted");
            }
        }
    }
}

/// The message of the working copy `kept`.
fn workspace<E: Env>(kept: &Kept<E>) -> pn::Workspace {
    let record = &kept.record;
    pn::Workspace {
        id: record.id.clone(),
        top: record.top.to_string_lossy().into_owned(),
        url: record.url.clone(),
        changeset: hex_bytes(&record.changeset),
        root_tree: hex_bytes(&record.root_tree),
        follows: record.follows.clone(),
        mounted: kept.served.is_some(),
        error: kept.error.clone().unwrap_or_default(),
        hidden: record.hidden.clone(),
        version: record.version,
        next_try: kept
            .retry
            .filter(|_| kept.served.is_none())
            .map_or(0, |retry| crate::room::millis(retry.at)),
        redirections: kept
            .redirections
            .list()
            .iter()
            .map(|(path, folder)| redirection(&kept.redirections, path, folder))
            .collect(),
        backend: if record.nfs.is_some() { "nfs" } else { "fuse" }.to_owned(),
        mounted_by: kept
            .served
            .as_ref()
            .and_then(Served::mounted_by)
            .map_or_else(String::new, |by| by.name().to_owned()),
        passthrough: kept.served.as_ref().is_some_and(Served::passthrough),
        allow_root: record.allow_root,
        ..Default::default()
    }
}

/// The message of the redirection of `path` to `folder`, of `redirections`.
fn redirection(redirections: &Redirections, path: &RepoPath, folder: &Path) -> pn::Redirection {
    pn::Redirection {
        path: path.as_str().to_owned(),
        folder: folder.to_string_lossy().into_owned(),
        kind: if redirections.is_bound(path) {
            "bind"
        } else {
            "link"
        }
        .to_owned(),
        shadows: redirections.shadows(path),
        ..Default::default()
    }
}

/// The path of a working copy written `text`.
fn repo_path(text: &str) -> Result<RepoPath, ConnectError> {
    RepoPath::new(text).map_err(|error| {
        ConnectError::invalid_argument(format!("{text:?}: no path of a working copy: {error}"))
    })
}

/// A refusal `refusal` of a redirection of `path`, said `message`.
fn refusal(refusal: pn::Refusal, message: String, path: &RepoPath) -> pn::Refused {
    pn::Refused {
        refusal: refusal.into(),
        message,
        path: path.as_str().to_owned(),
        ..Default::default()
    }
}

/// Shows the new redirection `path` in the mount of `held`: binds it if `bind`, else has
/// the kernel look it up again. What to tell the user if a bind made a link.
async fn shown<E: Env>(held: &Held<E>, path: &RepoPath, bind: bool) -> String {
    if !bind {
        forget(held, path).await;
        return String::new();
    }
    match held.notifier.bind_redirection(path).await {
        Ok(true) => String::new(),
        Ok(false) => format!(
            "{path} is a link: binds are made by Urd's privileged helper, which didn't make \
             this mount or refused (it is tried again at each mount)"
        ),
        Err(error) => {
            tracing::warn!(id = %held.id, %path, %error, "the kernel was not told of a redirection");
            String::new()
        }
    }
}

/// Tells the kernel of the working copy `held` to look up `path` again, as it is
/// redirected now, or no longer is. A failure is logged.
async fn forget<E: Env>(held: &Held<E>, path: &RepoPath) {
    if let Err(error) = held.notifier.forget_redirection(path).await {
        tracing::warn!(id = %held.id, %path, %error, "the kernel was not told of a redirection");
    }
}

/// Why `path` may not be redirected in `vfs`, if it may not: the working copy holds what
/// its base does at it or under it, or what it made there; or a file of its base above it.
async fn occupied<E: Env>(
    vfs: &WorkspaceVfs<E>,
    path: &RepoPath,
) -> Result<Option<pn::Refused>, ConnectError> {
    let mut dir = ROOT;
    let mut looked = Vec::new();
    let mut at = String::new();
    // The entry found at `path`, or the file found above it, and its path.
    let mut found = None;
    let mut failed = None;
    let names: Vec<&str> = path.components().collect();
    for (index, name) in names.iter().enumerate() {
        if !at.is_empty() {
            at.push('/');
        }
        at.push_str(name);
        match vfs.lookup(dir, name.as_bytes()).await {
            Ok(entry) => {
                looked.push(entry.attr.ino);
                if index + 1 == names.len() || entry.attr.kind != urd_vfs::Kind::Dir {
                    found = Some(vfs.is_changed(entry.attr.ino));
                    break;
                }
                dir = entry.attr.ino;
            }
            Err(urd_vfs::Errno::NoEnt) => break,
            Err(error) => {
                failed = Some(error);
                break;
            }
        }
    }
    for ino in looked {
        vfs.forget(ino, 1);
    }
    if let Some(error) = failed {
        return Err(ConnectError::unavailable(format!(
            "looking up {at}: {}",
            error.name()
        )));
    }
    let tracked = || {
        refusal(
            pn::Refusal::REFUSAL_TRACKED,
            format!("{path} is tracked: what the working copy holds there would be out of reach"),
            path,
        )
    };
    if found == Some(false) {
        return Ok(Some(tracked()));
    }
    // What the base holds at or under where the walk stopped, changed or removed since, is
    // in the status, as what the working copy made there.
    let status = vfs
        .status()
        .await
        .map_err(|error| ConnectError::unavailable(format!("its status: {error}")))?;
    let stop =
        RepoPath::new(at.as_str()).map_err(|error| ConnectError::internal(error.to_string()))?;
    let within =
        |change: &&urd_vfs::Change| change.path == stop || stop.is_ancestor_of(&change.path);
    if status
        .changes
        .iter()
        .filter(within)
        .any(|change| change.before.is_some())
    {
        return Ok(Some(tracked()));
    }
    if found.is_some() {
        return Ok(Some(refusal(
            pn::Refusal::REFUSAL_UNTRACKED,
            format!("{path} holds what the working copy made: remove it first"),
            path,
        )));
    }
    Ok(None)
}

/// The bytes of the id written `text`, empty if it is none.
fn hex_bytes(text: &str) -> Vec<u8> {
    text.parse::<Hash>()
        .map_or_else(|_| Vec::new(), |hash| hash.as_bytes().to_vec())
}

/// The id of 32 `bytes`, written, as the field `field`.
fn id_text(bytes: &[u8], field: &str) -> Result<String, ConnectError> {
    <[u8; Hash::LEN]>::try_from(bytes)
        .map(|bytes| Hash::from_bytes(bytes).to_string())
        .map_err(|_| {
            ConnectError::invalid_argument(format!(
                "{field}: an id of {} bytes, not {}",
                bytes.len(),
                Hash::LEN
            ))
        })
}

/// The changeset the working copy of `record` is on.
fn changeset_of(record: &Record) -> Result<ChangesetId, ConnectError> {
    parse_hash(&record.changeset).map(ChangesetId::from_hash)
}

/// The id written `text`.
fn parse_hash(text: &str) -> Result<Hash, ConnectError> {
    text.parse()
        .map_err(|_| ConnectError::internal(format!("{text}: no id")))
}

/// The answer of the amend `amended`, of files added, modified and removed as `counts`
/// says: the new version, the one it replaced, those rebased above it and the files merged.
fn amended_response(amended: &urd_engine::Amended, counts: [u64; 3]) -> pn::CommitResponse {
    let [added, modified, removed] = counts;
    pn::CommitResponse {
        changeset: amended.new.hash().as_bytes().to_vec(),
        added,
        modified,
        removed,
        amended: amended.old.hash().as_bytes().to_vec(),
        rebased: amended
            .rebased
            .iter()
            .map(|&(original, rebased)| pn::Rebased {
                original: original.hash().as_bytes().to_vec(),
                rebased: rebased.hash().as_bytes().to_vec(),
                ..Default::default()
            })
            .collect(),
        merged: amended
            .merged
            .iter()
            .map(|file| pn::AmendMerged {
                changeset: file.changeset.hash().as_bytes().to_vec(),
                path: file.path.as_str().to_owned(),
                step: file.step.map_or("", urd_engine::Step::word).to_owned(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

/// What a resolution did: each path resolved, and each changeset amended.
type Resolution = (Vec<pn::ResolvedConflict>, Vec<pn::AmendedHolder>);

/// The message of a changeset a resolution amended.
fn amended_holder(amended: &urd_engine::Amended) -> pn::AmendedHolder {
    pn::AmendedHolder {
        original: amended.old.hash().as_bytes().to_vec(),
        amended: amended.new.hash().as_bytes().to_vec(),
        rebased: amended
            .rebased
            .iter()
            .map(|(old, new)| pn::Rebased {
                original: old.hash().as_bytes().to_vec(),
                rebased: new.hash().as_bytes().to_vec(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

/// Tells the kernel of the mount of `held` what the move of its base `report` tells of made
/// stale. A failure is logged.
async fn tell<E: Env>(held: &Held<E>, report: &MoveReport) {
    if let Err(error) = held.notifier.moved(&report.changed).await {
        tracing::warn!(id = %held.id, %error, "the kernel was not told what a move made stale");
    }
}

/// A new id of a working copy: 16 hexadecimal digits.
fn new_id<E: Env>(env: &E) -> io::Result<String> {
    let mut bytes = [0u8; 8];
    env.fill_random(&mut bytes)?;
    Ok(bytes.iter().fold(String::new(), |mut id, byte| {
        let _ = write!(id, "{byte:02x}");
        id
    }))
}

/// The workspace a record's `follows` names, if it names one.
fn workspace_of(follows: &str) -> Option<urd_engine::WorkspaceName> {
    match Followed::parse(follows) {
        Some(Followed::Workspace(name)) => Some(name),
        _ => None,
    }
}

/// `mutex` locked: what a holder that panicked left is taken as it is.
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `following` held to be written: what a holder that panicked left is taken as it is.
fn write(
    following: &Following,
) -> std::sync::RwLockWriteGuard<'_, Option<urd_engine::WorkspaceName>> {
    following.write().unwrap_or_else(PoisonError::into_inner)
}

/// The name of the folder of the contents read from the repository `repo` of `origin`
/// with the regions `regions`: what one reads, the others with the same may.
fn files_key(origin: &str, repo: &str, regions: &[String]) -> String {
    let mut regions = regions.to_vec();
    regions.sort();
    regions.dedup();
    let mut hasher = blake3::Hasher::new();
    hasher.update(origin.as_bytes());
    hasher.update(&[0]);
    hasher.update(repo.as_bytes());
    for region in regions {
        hasher.update(&[0]);
        hasher.update(region.as_bytes());
    }
    hasher.finalize().to_hex()[..16].to_owned()
}

/// Checks that `top` is an empty folder, or makes it if missing.
fn empty_folder<F: Fs>(fs: &F, top: &Path) -> io::Result<()> {
    match fs.read_dir(top) {
        Ok(entries) if entries.is_empty() => Ok(()),
        Ok(_) => Err(io::Error::other(format!(
            "{} is not empty: a working copy is mounted at an empty folder, or one to make",
            top.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs.create_dir_all(top),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("{}: {error}", top.display()),
        )),
    }
}

/// The bytes of the marker of the working copy `id` of the daemon whose folder is `node`.
fn marker(id: &str, node: &Path) -> Vec<u8> {
    let marker = serde_json::json!({
        "schema": UNMOUNTED_SCHEMA,
        "workspace": id,
        "node": node,
    });
    format!("{marker}\n").into_bytes()
}

/// Writes `marker` in the folder `top`, under where its working copy is mounted, as
/// `.urd/`[`UNMOUNTED_FILE`], durably; nothing if it holds it already.
///
/// # Errors
///
/// `NotFound` if `top` is missing: it is not made again. Or the system's.
fn mark<F: Fs>(fs: &F, top: &Path, marker: &[u8]) -> io::Result<()> {
    let dir = top.join(URD_DIR_NAME);
    let path = dir.join(UNMOUNTED_FILE);
    match fs.metadata(&path) {
        Ok(found) if found.kind == EntryKind::File && found.len <= MARKER_LIMIT => {
            let file = fs.open(&path, &OpenOptions::read_only())?;
            let mut bytes = vec![0; usize::try_from(found.len).map_err(io::Error::other)?];
            file.read_exact_at(&mut bytes, 0)?;
            if bytes == marker {
                return Ok(());
            }
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs.metadata(top)?;
    fs.create_dir_all(&dir)?;
    let draft = dir.join(format!("{UNMOUNTED_FILE}.draft"));
    // A draft a crash left goes first.
    match fs.remove_file(&draft) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let file = fs.open(&draft, &OpenOptions::create_new())?;
    file.write_all_at(marker, 0)?;
    file.sync_data()?;
    drop(file);
    fs.rename(&draft, &path)?;
    fs.sync_dir(&dir)?;
    fs.sync_dir(top)
}

/// Removes the marker from the folder `top`, and `.urd` if nothing else is left in it;
/// nothing if it is missing.
fn unmark<F: Fs>(fs: &F, top: &Path) -> io::Result<()> {
    let dir = top.join(URD_DIR_NAME);
    for name in [UNMOUNTED_FILE.to_owned(), format!("{UNMOUNTED_FILE}.draft")] {
        match fs.remove_file(&dir.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    match fs.remove_dir(&dir) {
        Ok(()) => fs.sync_dir(top),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Reads the record at `path`.
fn read_record<F: Fs>(fs: &F, path: &Path) -> io::Result<Record> {
    let file = fs.open(path, &OpenOptions::read_only())?;
    let len = usize::try_from(file.len()?).map_err(io::Error::other)?;
    let mut bytes = vec![0; len];
    file.read_exact_at(&mut bytes, 0)?;
    let record: Record = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if record.schema != RECORD_SCHEMA {
        return Err(io::Error::other(format!(
            "a record of the schema {}, not {RECORD_SCHEMA}",
            record.schema
        )));
    }
    Ok(record)
}

/// Writes `record` in the folder `folder`, made if missing, durably.
fn write_record<F: Fs>(fs: &F, folder: &Path, record: &Record) -> io::Result<()> {
    fs.create_dir_all(folder)?;
    fs.make_dir_private(folder)?;
    let bytes = serde_json::to_vec_pretty(record).map_err(io::Error::other)?;
    let draft = folder.join(format!("{RECORD_FILE}.draft"));
    // A draft a crash left goes first.
    match fs.remove_file(&draft) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let file = fs.open(
        &draft,
        &OpenOptions {
            private: true,
            ..OpenOptions::create_new()
        },
    )?;
    file.write_all_at(&bytes, 0)?;
    file.sync_data()?;
    drop(file);
    fs.rename(&draft, &folder.join(RECORD_FILE))?;
    fs.sync_dir(folder)?;
    if let Some(parent) = folder.parent() {
        fs.sync_dir(parent)?;
    }
    Ok(())
}

/// Removes the folder `path` and everything in it; nothing if it is missing.
fn remove_all<F: Fs>(fs: &F, path: &Path) -> io::Result<()> {
    let entries = match fs.read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let at = path.join(&entry.name);
        if entry.kind == EntryKind::Dir {
            remove_all(fs, &at)?;
        } else {
            fs.remove_file(&at)?;
        }
    }
    fs.remove_dir(path)
}

/// Mounts the working copies kept, then ticks them every [`SYNC_EVERY`], and tries again to
/// mount those that did not mount when each try is due, until `stopping` is closed. A try
/// under way ends before it returns.
pub(crate) async fn ticker<E: Env>(
    workspaces: Arc<Workspaces<E>>,
    stopping: Arc<tokio::sync::Semaphore>,
) {
    tokio::select! {
        biased;
        _ = stopping.acquire() => return,
        () = workspaces.start() => {}
    }
    let ticks = async {
        loop {
            tokio::select! {
                biased;
                _ = stopping.acquire() => return,
                () = tokio::time::sleep(SYNC_EVERY) => workspaces.tick().await,
            }
        }
    };
    let tries = async {
        // A try is made only after the one before failed: none comes from elsewhere.
        while let Some(wait) = workspaces.next_try().await {
            tokio::select! {
                biased;
                _ = stopping.acquire() => return,
                () = tokio::time::sleep(wait) => workspaces.retry_due(&stopping).await,
            }
        }
    };
    tokio::join!(ticks, tries);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_of_before_commits_reads_with_no_version_and_nothing_under_way() {
        let text = r#"{"schema":"urd.workspace.v1","id":"0123456789abcdef","top":"/w",
            "url":"http://127.0.0.1:1/mono","token":null,"changeset":"aa","root_tree":"bb",
            "follows":"ref main","hidden":[],"regions":[]}"#;
        let record: Record = serde_json::from_str(text).unwrap();
        assert_eq!(record.version, 0);
        assert_eq!(record.pending, None);
        // Written again, nothing under way is left out.
        let written = serde_json::to_value(&record).unwrap();
        assert!(written.get("pending").is_none(), "{written}");
    }

    #[test]
    fn a_try_to_mount_again_waits_twice_as_long_as_the_one_before_up_to_the_most() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let mut retry = Retry::first(now);
        assert_eq!((retry.wait, retry.at), (RETRY_FIRST, now + RETRY_FIRST));
        let mut waits = vec![retry.wait];
        for _ in 0..12 {
            retry = retry.next(now);
            waits.push(retry.wait);
        }
        let secs: Vec<u64> = waits.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300, 300, 300]);
        assert_eq!(retry.at, now + RETRY_MOST);
    }

    #[test]
    fn a_record_an_older_daemon_wrote_with_a_token_reads_and_is_written_without_it() {
        let text = r#"{"schema":"urd.workspace.v1","id":"0123456789abcdef","top":"/w",
            "url":"http://127.0.0.1:1/mono","token":"abc","changeset":"aa","root_tree":"bb",
            "follows":"ref main","hidden":[],"regions":[]}"#;
        let mut record: Record = serde_json::from_str(text).unwrap();
        assert_eq!(record.token.as_deref(), Some("abc"));
        record.token = None;
        let written = serde_json::to_value(&record).unwrap();
        assert!(written.get("token").is_none(), "{written}");
        // And one written since reads with none.
        let again: Record = serde_json::from_value(written).unwrap();
        assert_eq!(again.token, None);
    }

    #[test]
    fn a_move_under_way_is_written_in_the_record_and_read_back() {
        let text = r#"{"schema":"urd.workspace.v1","id":"0123456789abcdef","top":"/w",
            "url":"http://127.0.0.1:1/mono","token":null,"changeset":"aa","root_tree":"bb",
            "follows":"ref main","hidden":[],"regions":[],"version":3,
            "pending":{"changeset":"cc"}}"#;
        let mut record: Record = serde_json::from_str(text).unwrap();
        assert_eq!(
            record.pending,
            Some(Pending {
                changeset: "cc".to_owned(),
                ..Pending::default()
            })
        );
        record.pending = Some(Pending {
            changeset: "cc".to_owned(),
            root_tree: Some("dd".to_owned()),
            version: Some(4),
            follows: Some("workspace ada".to_owned()),
            conflicts: None,
        });
        let again: Record = serde_json::from_value(serde_json::to_value(&record).unwrap()).unwrap();
        assert_eq!(again.pending, record.pending);
        assert_eq!(again.version, 3);
    }

    #[test]
    fn a_record_served_over_nfs_keeps_its_port_and_salt_and_one_of_fuse_names_none() {
        let text = r#"{"schema":"urd.workspace.v1","id":"0123456789abcdef","top":"/w",
            "url":"http://127.0.0.1:1/mono","changeset":"aa","root_tree":"bb",
            "follows":"ref main","hidden":[],"regions":[]}"#;
        let mut record: Record = serde_json::from_str(text).unwrap();
        assert_eq!(record.nfs, None, "a record of before is served by FUSE");
        let written = serde_json::to_value(&record).unwrap();
        assert!(written.get("nfs").is_none(), "{written}");
        record.nfs = Some(NfsRecord {
            port: 20_490,
            salt: u64::MAX - 7,
        });
        let written = serde_json::to_value(&record).unwrap();
        assert_eq!(written["nfs"]["port"], 20_490);
        let again: Record = serde_json::from_value(written).unwrap();
        assert_eq!(again.nfs, record.nfs, "the salt whole, past 2^53");
    }

    /// A new, empty folder in the system's temporary folder, named after `what`.
    fn scratch(env: &urd_env::RealEnv, what: &str) -> PathBuf {
        let name = format!("urd-workspace-{what}-{:016x}", env.random_u64().unwrap());
        let dir = std::env::temp_dir().join(name);
        env.fs().create_dir_all(&dir).unwrap();
        dir
    }

    /// Gives `path` the permission bits `mode`.
    fn chmod(path: &Path, mode: u32) {
        rustix::fs::chmod(path, rustix::fs::Mode::from_raw_mode(mode)).unwrap();
    }

    /// The permission bits of `path`.
    fn mode_of(path: &Path) -> u32 {
        rustix::fs::stat(path).unwrap().st_mode & 0o777
    }

    #[test]
    fn an_id_is_given_as_its_bytes_and_text_that_is_none_as_none() {
        let hash = Hash::from_bytes([7; Hash::LEN]);
        assert_eq!(hex_bytes(&hash.to_string()), [7; Hash::LEN]);
        assert_eq!(hex_bytes("not an id"), Vec::<u8>::new());
        assert_eq!(hex_bytes(""), Vec::<u8>::new());
    }

    #[test]
    fn the_contents_read_are_shared_by_the_working_copies_of_a_repository_with_its_regions() {
        let regions =
            |names: &[&str]| -> Vec<String> { names.iter().map(|&name| name.to_owned()).collect() };
        let key = files_key("https://a.example", "mono", &regions(&["hr", "ops"]));
        assert_eq!(key.len(), 16);
        assert!(key.bytes().all(|byte| byte.is_ascii_hexdigit()), "{key}");
        assert_eq!(
            files_key("https://a.example", "mono", &regions(&["ops", "hr", "ops"])),
            key
        );
        for other in [
            files_key("https://b.example", "mono", &regions(&["hr", "ops"])),
            files_key("https://a.example", "other", &regions(&["hr", "ops"])),
            files_key("https://a.example", "mono", &regions(&["hr"])),
            files_key("https://a.example", "mono", &[]),
        ] {
            assert_ne!(other, key);
        }
    }

    #[test]
    fn a_working_copy_is_mounted_at_an_empty_folder_made_if_it_is_missing() {
        let env = urd_env::RealEnv::new();
        let fs = env.fs();
        let dir = scratch(&env, "empty");
        let top = dir.join("a").join("top");
        empty_folder(fs, &top).unwrap();
        assert_eq!(fs.read_dir(&top).unwrap().len(), 0);
        empty_folder(fs, &top).unwrap();
        fs.create_dir_all(&top.join("x")).unwrap();
        let full = empty_folder(fs, &top).unwrap_err();
        assert!(full.to_string().contains("is not empty"), "{full}");
        // A file is no folder: said, with where.
        let file = dir.join("file");
        drop(fs.open(&file, &OpenOptions::create_new()).unwrap());
        let refused = empty_folder(fs, &file).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::NotADirectory, "{refused}");
        assert!(
            refused.to_string().starts_with(&file.display().to_string()),
            "{refused}"
        );
        remove_tree(fs, &dir).unwrap();
    }

    #[test]
    fn a_marker_is_written_once_and_again_only_when_it_differs() {
        let env = urd_env::RealEnv::new();
        let fs = env.fs();
        let dir = scratch(&env, "mark");
        let top = dir.join("top");
        let urd = top.join(URD_DIR_NAME);
        let at = urd.join(UNMOUNTED_FILE);
        // No folder: not made again.
        let missing = mark(fs, &top, b"one\n").unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        fs.create_dir_all(&top).unwrap();
        mark(fs, &top, b"one\n").unwrap();
        assert_eq!(read(fs, &at), b"one\n");
        // The same again is not written: in a folder it can't write in, it is there.
        chmod(&urd, 0o555);
        let same = mark(fs, &top, b"one\n");
        chmod(&urd, 0o755);
        same.unwrap();
        // Another is written in its place.
        mark(fs, &top, b"another\n").unwrap();
        assert_eq!(read(fs, &at), b"another\n");
        // A draft a crash left goes first; one that is a folder is said.
        let draft = urd.join(format!("{UNMOUNTED_FILE}.draft"));
        drop(fs.open(&draft, &OpenOptions::create_new()).unwrap());
        mark(fs, &top, b"one\n").unwrap();
        assert_eq!(read(fs, &at), b"one\n");
        assert!(fs.metadata(&draft).is_err());
        fs.create_dir_all(&draft).unwrap();
        let folder = mark(fs, &top, b"two\n").unwrap_err();
        assert_eq!(folder.kind(), io::ErrorKind::IsADirectory, "{folder}");
        fs.remove_dir(&draft).unwrap();
        // Where `.urd` is a file, the failure is the system's.
        let other = dir.join("other");
        fs.create_dir_all(&other).unwrap();
        drop(
            fs.open(&other.join(URD_DIR_NAME), &OpenOptions::create_new())
                .unwrap(),
        );
        let file = mark(fs, &other, b"one\n").unwrap_err();
        assert_eq!(file.kind(), io::ErrorKind::NotADirectory, "{file}");
        remove_tree(fs, &dir).unwrap();
    }

    #[test]
    fn a_marker_removed_takes_urd_with_it_if_nothing_else_is_left_there() {
        let env = urd_env::RealEnv::new();
        let fs = env.fs();
        let dir = scratch(&env, "unmark");
        let top = dir.join("top");
        let urd = top.join(URD_DIR_NAME);
        fs.create_dir_all(&top).unwrap();
        // None: nothing to do.
        unmark(fs, &top).unwrap();
        mark(fs, &top, b"one\n").unwrap();
        unmark(fs, &top).unwrap();
        assert_eq!(fs.read_dir(&top).unwrap().len(), 0);
        // Something else in `.urd` stays, and `.urd` with it.
        mark(fs, &top, b"one\n").unwrap();
        drop(
            fs.open(&urd.join("mine"), &OpenOptions::create_new())
                .unwrap(),
        );
        unmark(fs, &top).unwrap();
        assert_eq!(fs.read_dir(&urd).unwrap().len(), 1);
        fs.remove_file(&urd.join("mine")).unwrap();
        // What can't be removed is said: a marker that is a folder, `.urd` in a folder
        // that can't be written.
        fs.create_dir_all(&urd.join(UNMOUNTED_FILE).join("x"))
            .unwrap();
        assert!(unmark(fs, &top).is_err());
        remove_tree(fs, &urd).unwrap();
        mark(fs, &top, b"one\n").unwrap();
        chmod(&top, 0o555);
        let locked = unmark(fs, &top);
        chmod(&top, 0o755);
        assert_eq!(locked.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        remove_tree(fs, &dir).unwrap();
    }

    #[test]
    fn a_record_is_its_owner_s_alone_and_a_draft_left_is_replaced() {
        let env = urd_env::RealEnv::new();
        let fs = env.fs();
        let dir = scratch(&env, "record");
        let folder = dir.join("workspaces").join("0123456789abcdef");
        let text = r#"{"schema":"urd.workspace.v1","id":"0123456789abcdef","top":"/w",
            "url":"http://127.0.0.1:1/mono","changeset":"aa","root_tree":"bb",
            "follows":"ref main","hidden":[],"regions":[]}"#;
        let record: Record = serde_json::from_str(text).unwrap();
        write_record(fs, &folder, &record).unwrap();
        let path = folder.join(RECORD_FILE);
        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(read_record(fs, &path).unwrap().id, record.id);
        // A draft a crash left goes first; one that is a folder is said.
        let draft = folder.join(format!("{RECORD_FILE}.draft"));
        drop(fs.open(&draft, &OpenOptions::create_new()).unwrap());
        write_record(fs, &folder, &record).unwrap();
        fs.create_dir_all(&draft).unwrap();
        let refused = write_record(fs, &folder, &record).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::IsADirectory, "{refused}");
        remove_tree(fs, &dir).unwrap();
    }

    #[test]
    fn a_folder_is_removed_whole_and_one_missing_is_nothing_to_remove() {
        let env = urd_env::RealEnv::new();
        let fs = env.fs();
        let dir = scratch(&env, "remove");
        let gone = dir.join("gone");
        fs.create_dir_all(&gone.join("a").join("b")).unwrap();
        drop(
            fs.open(&gone.join("a").join("f"), &OpenOptions::create_new())
                .unwrap(),
        );
        remove_all(fs, &gone).unwrap();
        assert_eq!(fs.read_dir(&dir).unwrap().len(), 0);
        remove_all(fs, &gone).unwrap();
        // A file is no folder: said.
        let file = dir.join("file");
        drop(fs.open(&file, &OpenOptions::create_new()).unwrap());
        assert_eq!(
            remove_all(fs, &file).unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );
        remove_tree(fs, &dir).unwrap();
    }

    /// The bytes of the file `path`.
    fn read<F: Fs>(fs: &F, path: &Path) -> Vec<u8> {
        let file = fs.open(path, &OpenOptions::read_only()).unwrap();
        let mut bytes = vec![0; usize::try_from(file.len().unwrap()).unwrap()];
        file.read_exact_at(&mut bytes, 0).unwrap();
        bytes
    }
}
