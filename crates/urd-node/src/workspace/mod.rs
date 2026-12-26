//! The virtual working copies of the daemon, on Linux: each a workspace of `urd-vfs` mounted
//! at a folder of its user ([`crate::mount`]), its base read from the daemon's cache of its
//! repository, its changes kept in the daemon's folder.
//!
//! # Where they live
//!
//! | Name, in the daemon's folder | What it is |
//! |---|---|
//! | [`WORKSPACES_DIR`]`/<id>/`[`RECORD_FILE`] | what the working copy is: its folder, its repository, its changeset, the token it fetches with |
//! | [`WORKSPACES_DIR`]`/<id>/`[`OVERLAY_DIR`] | its changes: the files it changed, and the state of its inodes |
//! | [`FILES_DIR`]`/<key>/` | the contents read, shared by the working copies of one repository read with the same regions |
//!
//! The folder of a working copy is the user's; nothing of its state is in it. The daemon
//! mounts every working copy it keeps when it starts, after unmounting what a daemon that
//! died left there; makes their changes durable now and then ([`SYNC_EVERY`]), and tells
//! the kernel what changes it didn't make left stale; and unmounts them when it stops,
//! keeping them for its next start. An unmount ([`Control::unmount`](crate::Control::unmount))
//! forgets one, with its changes.

mod service;
mod source;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use connectrpc::ConnectError;
use serde::{Deserialize, Serialize};
use urd_auth::Token;
use urd_env::{EntryKind, Env, File as _, Fs, OpenOptions};
use urd_meta::LocalMeta;
use urd_proto::node::v1 as pn;
use urd_store::{Namespace, RegionId};
use urd_types::Hash;
use urd_types::id::TreeId;
use urd_types::path::RepoPath;
use urd_vfs::{FileCache, JournalToken, Options, Status, StoreOverlay, Vfs};

pub(crate) use service::WorkspaceService;
pub use source::SourceStats;

use crate::Shared;
use crate::gate::split_url;
use crate::mount::{ServeOptions, Served};
use source::CacheSource;

/// The folder of the working copies, in the daemon's folder.
pub const WORKSPACES_DIR: &str = "workspaces";

/// The file that says what a working copy is, in its folder.
pub const RECORD_FILE: &str = "record.json";

/// The folder of a working copy's changes, in its folder.
pub const OVERLAY_DIR: &str = "overlay";

/// The folder of the contents the working copies read, in the daemon's folder.
pub const FILES_DIR: &str = "files";

/// How often the daemon makes the changes of its working copies durable, at most.
pub const SYNC_EVERY: Duration = Duration::from_secs(5);

/// What the record of a working copy says: the schema of [`RECORD_FILE`].
const RECORD_SCHEMA: &str = "urd.workspace.v1";

/// What the file `.urd/mount` of a mount says: its schema.
pub const MOUNT_SCHEMA: &str = "urd.mount.v1";

/// What a working copy is, as its record keeps it.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Record {
    schema: String,
    id: String,
    top: PathBuf,
    url: String,
    token: Option<String>,
    changeset: String,
    root_tree: String,
    follows: String,
    hidden: Vec<String>,
    regions: Vec<String>,
}

type Overlay<E> = StoreOverlay<E, LocalMeta<E>>;
type WorkspaceVfs<E> = Vfs<E, CacheSource<E>, Overlay<E>>;

/// A working copy the daemon keeps: mounted, or why not.
struct Kept<E: Env> {
    record: Record,
    served: Option<Served<E, CacheSource<E>, Overlay<E>>>,
    error: Option<String>,
    stats: Option<Arc<SourceStats>>,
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
}

/// What a failure of the disk is, as a call's error.
fn unavailable(what: &str) -> impl FnOnce(io::Error) -> ConnectError + '_ {
    move |error| ConnectError::unavailable(format!("{what}: {error}"))
}

impl<E: Env> Workspaces<E> {
    pub(crate) fn new(shared: Arc<Shared<E>>, dir: &Path) -> Self {
        Self {
            shared,
            dir: dir.to_path_buf(),
            kept: tokio::sync::Mutex::new(BTreeMap::new()),
            started: AtomicBool::new(false),
            start: tokio::sync::Notify::new(),
        }
    }

    /// Waits until the working copies kept at the daemon's start were mounted, or failed
    /// to.
    pub(crate) async fn ready(&self) {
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

    /// Mounts every working copy kept: one that fails to mount is kept, with why. The
    /// calls wait until it ends.
    pub(crate) async fn start(&self) {
        self.mount_kept().await;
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
                        tracing::warn!(%id, %error, "a working copy did not mount");
                    }
                    self.kept.lock().await.insert(id, kept);
                }
                Err((id, error)) => {
                    tracing::warn!(%id, %error, "a working copy's record does not read");
                }
            }
        }
    }

    /// The working copy of `record`, mounted at its folder; or why not.
    async fn open(&self, record: Record) -> Kept<E> {
        match self.serve(&record).await {
            Ok((served, stats)) => Kept {
                record,
                served: Some(served),
                error: None,
                stats: Some(stats),
            },
            Err(error) => Kept {
                record,
                served: None,
                error: Some(error),
                stats: None,
            },
        }
    }

    async fn serve(
        &self,
        record: &Record,
    ) -> Result<(Served<E, CacheSource<E>, Overlay<E>>, Arc<SourceStats>), String> {
        let env = &self.shared.env;
        let (origin, repo) =
            split_url(&record.url).ok_or_else(|| format!("{} names no repository", record.url))?;
        let token = record
            .token
            .as_deref()
            .map(str::parse::<Token>)
            .transpose()
            .map_err(|_| "its token is malformed".to_owned())?;
        let root: Hash = record
            .root_tree
            .parse()
            .map_err(|_| "its root tree is no id".to_owned())?;
        let mut regions = Vec::new();
        for region in &record.regions {
            let id = RegionId::new(region).map_err(|why| format!("region {region}: {why}"))?;
            regions.push(Namespace::of(Some(id)));
        }
        let hidden = record
            .hidden
            .iter()
            .map(|path| RepoPath::new(path.as_str()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("a folder left out: {error}"))?;
        let opened = self.shared.origins.open(&origin).await?;
        let source = CacheSource::new(
            Arc::clone(&self.shared),
            opened,
            repo.clone(),
            token,
            regions,
        );
        let stats = source.stats();
        let overlay = Overlay::open_local(env.clone(), &self.folder(&record.id).join(OVERLAY_DIR))
            .await
            .map_err(|error| format!("its changes: {error}"))?;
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
            Options::default(),
        )
        .await
        .map_err(|error| format!("its workspace: {error}"))?;
        let urd = serde_json::json!({
            "schema": MOUNT_SCHEMA,
            "workspace": record.id,
            "url": record.url,
            "node": self.dir,
        });
        let options = ServeOptions {
            urd: Some(format!("{urd}\n").into_bytes()),
            hidden,
            fsname: "urd".to_owned(),
            threads: None,
        };
        let served = Served::new(env, Arc::new(vfs), &record.top, options)
            .await
            .map_err(|error| format!("mounting {}: {error}", record.top.display()))?;
        Ok((served, stats))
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
            token: (!request.token.is_empty()).then(|| request.token.clone()),
            changeset,
            root_tree,
            follows: request.follows.clone(),
            hidden: request.hidden.clone(),
            regions: request.regions.clone(),
        };
        let (fs, folder, written) = (env.fs().clone(), self.folder(&id), record.clone());
        env.blocking(move || write_record(&fs, &folder, &written))
            .await
            .map_err(unavailable("writing the working copy's record"))?;
        let opened = self.open(record).await;
        if let Some(error) = opened.error {
            let (fs, folder) = (env.fs().clone(), self.folder(&id));
            let _ = env.blocking(move || remove_all(&fs, &folder)).await;
            return Err(ConnectError::failed_precondition(error));
        }
        let message = workspace(&opened);
        tracing::info!(%id, top = %opened.record.top.display(), url = %opened.record.url, "a working copy is mounted");
        kept.insert(id, opened);
        Ok(message)
    }

    /// Unmounts the working copy `request` names, and forgets it: whether a program still
    /// used its folder.
    pub(crate) async fn unmount(&self, request: &pn::UnmountRequest) -> Result<bool, ConnectError> {
        let env = &self.shared.env;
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
        } else {
            clean(env, &gone.record.top).await;
        }
        let (fs, folder) = (env.fs().clone(), self.folder(&id));
        env.blocking(move || remove_all(&fs, &folder))
            .await
            .map_err(unavailable("removing the working copy's state"))?;
        tracing::info!(%id, top = %gone.record.top.display(), lazily, "a working copy is unmounted");
        Ok(lazily)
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

    /// The status of the working copy `request` names, its changes made durable first.
    pub(crate) async fn status(
        &self,
        request: &pn::StatusRequest,
    ) -> Result<pn::StatusResponse, ConnectError> {
        let (vfs, message) = {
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
            (Arc::clone(served.vfs()), workspace(kept))
        };
        let failed =
            |error: urd_vfs::VfsError| ConnectError::unavailable(format!("its status: {error}"));
        // What a status says changed outlives a crash of the daemon: made durable first.
        vfs.sync().await.map_err(failed)?;
        let (changes, token, complete) = if request.since.is_empty() {
            let status: Arc<Status> = vfs.status().await.map_err(failed)?;
            (status.changes.clone(), status.token, true)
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
        Ok(pn::StatusResponse {
            changes: changes.iter().map(service::change).collect(),
            token: token.to_string(),
            complete,
            workspace: buffa::MessageField::some(message),
            ..Default::default()
        })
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
        match env
            .blocking(move || urd_fuse::mount::unmount(&at, true))
            .await
        {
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
        ..Default::default()
    }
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

/// A new id of a working copy: 16 hexadecimal digits.
fn new_id<E: Env>(env: &E) -> io::Result<String> {
    let mut bytes = [0u8; 8];
    env.fill_random(&mut bytes)?;
    Ok(bytes.iter().fold(String::new(), |mut id, byte| {
        let _ = write!(id, "{byte:02x}");
        id
    }))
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

/// Mounts the working copies kept, then ticks them every [`SYNC_EVERY`], until `stopping`
/// is closed.
pub(crate) async fn ticker<E: Env>(
    workspaces: Arc<Workspaces<E>>,
    stopping: Arc<tokio::sync::Semaphore>,
) {
    tokio::select! {
        biased;
        _ = stopping.acquire() => {}
        () = workspaces.start() => {}
    }
    loop {
        tokio::select! {
            biased;
            _ = stopping.acquire() => return,
            () = tokio::time::sleep(SYNC_EVERY) => workspaces.tick().await,
        }
    }
}
