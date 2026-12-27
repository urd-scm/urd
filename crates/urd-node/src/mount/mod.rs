//! Virtual working copies, on Linux: a workspace's core ([`urd_vfs::Vfs`]) mounted through
//! FUSE ([`urd_fuse`]), its calls answered by the [`Adapter`].
//!
//! [`Served::new`] mounts a workspace at a folder and starts the workers that read the
//! kernel's requests; [`Served::unmount`] unmounts it. The workspace's state stays where its
//! overlay keeps it, never in the mount.
//!
//! # Who mounts
//!
//! The privileged helper, if one answers ([`crate::helper`]): its mounts pass the opens to
//! read of large files through to the files that hold their content
//! ([`passthrough`](self#passthrough)), and take the binds of redirected folders. Else
//! `fusermount3`, without privileges, as before: a helper that refuses, can't, or ends in
//! the middle of the mount leaves it to `fusermount3`. A mount root may enter
//! ([`ServeOptions::allow_root`]) is the helper's only: without it, it fails.
//!
//! A mount the helper made is unmounted through it, lazily: it is in use if its workers,
//! which end with the connection once nothing holds it, don't end in a moment.
//!
//! # Passthrough
//!
//! See [`passthrough`](mod@passthrough): an open to read of a file at least
//! [`ServeOptions::passthrough_min`] long is answered with the file of its content, which
//! the kernel reads itself. Writes keep going through the daemon.

mod adapter;
pub mod passthrough;
mod redirect;

use std::io;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use urd_env::{Env, FileOf};
use urd_fuse::abi::init_flags;
use urd_fuse::init::Config;
use urd_fuse::{Connection, MountOptions, Mounted, Running, Session};
use urd_types::path::{Name, RepoPath};
use urd_vfs::{Invalidation, Overlay, ROOT, RequestFs, Source, Vfs};

use crate::helper::HelperLink;

pub use crate::room::Held;

pub use adapter::{
    Adapter, Hidden, Invalidator, LONG_TTL, SHORT_TTL, Stats, URD_DIR_INO, URD_DIR_NAME,
    URD_FILE_INO, URD_FILE_NAME, errno,
};
pub use passthrough::{IDLE, PASSTHROUGH_MIN, PassthroughStats, WAIT};
pub use redirect::{LOWEST_LINK_INO, Redirections};

/// Whether a mount is made through the privileged helper.
#[derive(Clone, Debug, Default)]
pub enum HelperUse {
    /// Through the helper if one answers, else `fusermount3`.
    #[default]
    Auto,
    /// Never: `fusermount3`.
    Off,
    /// Through this connection to it (shared by a daemon's mounts), else `fusermount3`.
    Link(Arc<HelperLink>),
}

/// Who made a mount.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountedBy {
    /// `fusermount3`, without privileges.
    Fusermount3,
    /// The privileged helper.
    Helper,
    /// The daemon itself, as root (NFS).
    Root,
    /// `sudo -n` (NFS).
    Sudo,
}

impl MountedBy {
    /// Its name, as the list of working copies says it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Fusermount3 => "fusermount3",
            Self::Helper => "helper",
            Self::Root => "root",
            Self::Sudo => "sudo",
        }
    }
}

/// What the mount of a workspace shows, past its core.
#[derive(Clone, Debug, Default)]
pub struct ServeOptions {
    /// The bytes of `.urd/mount`, at the top of the mount; `None` for a mount without
    /// `.urd`.
    pub urd: Option<Vec<u8>>,
    /// The folders of the base the mount leaves out: those of the regions the user doesn't
    /// read.
    pub hidden: Vec<RepoPath>,
    /// The source of the mount, as `mount(8)` shows it.
    pub fsname: String,
    /// The threads that read the kernel's requests: as many as the CPUs, at most 8, if
    /// `None`.
    pub threads: Option<NonZeroUsize>,
    /// Told of each file of the base opened, and closed, as its content's path in the
    /// workspace's cache: what the daemon's passes keep, and evict, by.
    pub held: Option<Arc<Held>>,
    /// The paths shown as links to folders on the local disk, which may change while the
    /// mount serves (see [`Served::forget_redirection`]): none if `None`. The kernel keeps no
    /// entry of their links: it asks for one at each walk through it, when a missing folder
    /// is made again.
    pub redirections: Option<Arc<Redirections>>,
    /// Whether it is mounted through the privileged helper.
    pub helper: HelperUse,
    /// The size from which the opens to read of a file are passed through, on a mount the
    /// helper made: [`PASSTHROUGH_MIN`] if `None`; `Some(u64::MAX)` passes none through.
    pub passthrough_min: Option<u64>,
    /// Whether root may enter the mount, as a rootful container runtime that bind-mounts it
    /// needs: only the helper makes such a mount, if its administrator allows it. Every
    /// other user but the daemon's is refused.
    pub allow_root: bool,
}

/// A workspace mounted at a folder, and served there until it is unmounted.
pub struct Served<E: Env, S: Source, O: Overlay<File = FileOf<E>>> {
    env: E,
    vfs: Arc<Vfs<E, S, O>>,
    top: PathBuf,
    mounted: Option<Mount>,
    invalidator: Arc<Invalidator>,
    stats: Arc<Stats>,
    redirections: Arc<Redirections>,
    passthrough: Option<Arc<Passthrough>>,
}

use passthrough::Passthrough;

/// A mount being served: made by `fusermount3`, or by the helper.
enum Mount {
    Fusermount3(Mounted),
    Helper(HelperMount),
}

impl Mount {
    fn unmount(self) -> io::Result<()> {
        match self {
            Self::Fusermount3(mounted) => mounted.unmount(),
            Self::Helper(mount) => mount.unmount(),
        }
    }
}

/// A mount the helper made, and the session that serves it; unmounted lazily through the
/// helper when dropped.
struct HelperMount {
    link: Arc<HelperLink>,
    running: Option<Running>,
    top: PathBuf,
    mounted: bool,
}

/// How long an unmount through the helper waits for the workers, which end once the last
/// program lets go of the detached mount, before it says the mount is in use.
const UNMOUNT_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

impl HelperMount {
    /// Unmounts it, lazily, through the helper (or `fusermount3`, as the mount is this
    /// user's, if the helper can't); waits for the workers unless a program still uses it.
    fn unmount(mut self) -> io::Result<()> {
        self.mounted = false;
        detach(&self.link, &self.top)?;
        let Some(running) = self.running.take() else {
            return Ok(());
        };
        // The workers end with the connection, once nothing holds the detached mount.
        let (done, ended) = std::sync::mpsc::channel();
        #[allow(
            clippy::disallowed_methods,
            reason = "a thread that waits for the session's workers, which are threads too"
        )]
        std::thread::Builder::new()
            .name("urd unmount".to_owned())
            .spawn(move || {
                let _ = done.send(running.join());
            })?;
        ended.recv_timeout(UNMOUNT_WAIT).unwrap_or_else(|_| {
            // Served until the last program lets go, by the workers, unwaited.
            Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                format!(
                    "{} is in use: it is unmounted once the last program lets go",
                    self.top.display()
                ),
            ))
        })
    }
}

impl Drop for HelperMount {
    fn drop(&mut self) {
        if self.mounted
            && let Err(error) = detach(&self.link, &self.top)
        {
            tracing::warn!(top = %self.top.display(), %error, "unmounting");
        }
    }
}

/// Detaches the helper's mount at `top`: through the helper, else `fusermount3`.
fn detach(link: &HelperLink, top: &Path) -> io::Result<()> {
    match link.unmount(top) {
        Ok(()) => Ok(()),
        Err(error) => urd_fuse::mount::unmount(top, true).map_err(|again| {
            io::Error::new(
                again.kind(),
                format!("the helper didn't unmount it ({error}), nor fusermount3 ({again})"),
            )
        }),
    }
}

/// The device of the FUSE mount at `top`, the last made there, as the kernel's table says.
fn fuse_device(top: &Path) -> Option<(u32, u32)> {
    use std::os::unix::ffi::OsStrExt;
    let table = read_proc(Path::new("/proc/self/mountinfo"))?;
    urd_privhelper::mountinfo::parse(&table)
        .ok()?
        .into_iter()
        .rev()
        .find(|m| m.mount_point == top.as_os_str().as_bytes() && m.fstype.starts_with("fuse"))
        .map(|m| m.dev)
}

/// The bytes of a file of `/proc`, whose length `stat` doesn't give.
fn read_proc(path: &Path) -> Option<Vec<u8>> {
    let file = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .ok()?;
    let mut bytes = Vec::new();
    let mut chunk = vec![0u8; 64 << 10];
    loop {
        match rustix::io::read(&file, &mut chunk) {
            Ok(0) => return Some(bytes),
            Ok(n) => bytes.extend_from_slice(chunk.get(..n)?),
            Err(rustix::io::Errno::INTR) => {}
            Err(_) => return None,
        }
    }
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Served<E, S, O> {
    /// Mounts `vfs` at the folder `top`, as `options` say (through the helper if one
    /// answers), and serves it: the calls that wait for a fetch run on the current runtime.
    ///
    /// # Errors
    ///
    /// Those of mounting (`fusermount3` missing, or refusing the folder; no `/dev/fuse`),
    /// of the kernel's first request, and of starting the workers; for a mount root may
    /// enter, no helper, or its refusal.
    pub async fn new(
        env: &E,
        vfs: Arc<Vfs<E, S, O>>,
        top: &Path,
        options: ServeOptions,
    ) -> io::Result<Self> {
        let hidden = hidden(&vfs, &options.hidden).await;
        let redirections = options
            .redirections
            .unwrap_or_else(|| Arc::new(Redirections::new(Path::new(""), env.now())));
        let adapter = Adapter::new(
            env,
            Arc::clone(&vfs),
            tokio::runtime::Handle::current(),
            options.urd,
            hidden,
        )
        .with_held(options.held)
        .with_redirections(Arc::clone(&redirections))
        .allowing_root(options.allow_root);
        let stats = adapter.stats();
        // The kernel keeps the targets of links: those of the redirected paths too, which
        // never change, but none of their entries (see the adapter's documentation).
        let config = Config {
            threads: options.threads,
            ..Config::default()
        }
        .with(init_flags::DO_READDIRPLUS)
        .with(init_flags::READDIRPLUS_AUTO)
        .with(init_flags::AUTO_INVAL_DATA);
        let mount_options = MountOptions::new()
            .fsname(if options.fsname.is_empty() {
                "urd"
            } else {
                &options.fsname
            })
            .subtype("urd")
            .default_permissions();
        let link = match &options.helper {
            HelperUse::Off => None,
            HelperUse::Auto => HelperLink::connect(),
            HelperUse::Link(link) => Some(Arc::clone(link)),
        };
        let at = top.to_path_buf();
        let (allow_root, min) = (
            options.allow_root,
            options.passthrough_min.unwrap_or(PASSTHROUGH_MIN),
        );
        let (fs, binds) = (env.fs().clone(), Arc::clone(&redirections));
        let (mounted, connection, passthrough, links) = env
            .blocking(move || {
                // Each mount binds what was asked again.
                for (path, _) in binds.binds() {
                    binds.rebind(&path);
                }
                let Some((link, made)) = helper_mount(link, &at, allow_root)? else {
                    // Without the helper, the binds are links.
                    let links = unbind_all(&binds, &at, "no privileged helper made the mount");
                    let mounted = urd_fuse::mount(&at, &mount_options, &config, adapter)?;
                    let connection = mounted.connection().clone();
                    return Ok((Mount::Fusermount3(mounted), connection, None, links));
                };
                let (mounted, connection, passthrough) =
                    serve_helper_mount(Arc::clone(&link), made, &at, &config, min, adapter)?;
                let links = bind_all(&fs, &link, &binds, &at);
                Ok::<_, io::Error>((mounted, connection, passthrough, links))
            })
            .await?;
        let invalidator = Arc::new(Invalidator::new(connection, Arc::clone(&stats)));
        let served = Self {
            env: env.clone(),
            vfs,
            top: top.to_path_buf(),
            mounted: Some(mounted),
            invalidator,
            stats,
            redirections,
            passthrough,
        };
        // A bind that failed after the mount is a link: what the kernel kept of it goes.
        for path in links {
            served.forget_redirection(&path).await?;
        }
        Ok(served)
    }

    /// Binds the folder of `path`, which [`Redirections::add_bound`] just added: see
    /// [`Notifier::bind_redirection`].
    ///
    /// # Errors
    ///
    /// The failure of the device.
    pub async fn bind_redirection(&self, path: &RepoPath) -> io::Result<bool> {
        self.notifier().bind_redirection(path).await
    }

    /// Who made the mount.
    pub fn mounted_by(&self) -> MountedBy {
        match self.mounted {
            Some(Mount::Helper(_)) => MountedBy::Helper,
            _ => MountedBy::Fusermount3,
        }
    }

    /// Whether opens to read are passed through: on a mount the helper made, with a kernel
    /// that agreed, while the helper can.
    pub fn passthrough(&self) -> bool {
        self.passthrough.as_ref().is_some_and(|p| p.is_on())
    }

    /// What passthrough counted, on a mount that passes opens through.
    pub fn passthrough_stats(&self) -> Option<&PassthroughStats> {
        self.passthrough.as_ref().map(|p| p.stats())
    }

    /// The connection to the helper that made the mount, if it did.
    pub fn helper(&self) -> Option<&Arc<HelperLink>> {
        match &self.mounted {
            Some(Mount::Helper(mount)) => Some(&mount.link),
            _ => None,
        }
    }

    /// The paths it shows as links to folders on the local disk.
    pub fn redirections(&self) -> &Arc<Redirections> {
        &self.redirections
    }

    /// Tells the kernel to drop what it holds of the entry at `path`, once `path` is
    /// redirected or no longer is: see [`Notifier::forget_redirection`].
    ///
    /// # Errors
    ///
    /// The failure of the device.
    pub async fn forget_redirection(&self, path: &RepoPath) -> io::Result<()> {
        self.notifier().forget_redirection(path).await
    }

    /// The workspace's core.
    pub fn vfs(&self) -> &Arc<Vfs<E, S, O>> {
        &self.vfs
    }

    /// The folder it is mounted at.
    pub fn top(&self) -> &Path {
        &self.top
    }

    /// What its adapter counted.
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// Tells the kernel what the changes it didn't make left stale, as the core names it:
    /// how many notifications were sent.
    ///
    /// # Errors
    ///
    /// The first failure of the device.
    pub async fn invalidate(&self) -> io::Result<usize> {
        self.notifier().tell(false).await
    }

    /// What tells the kernel what is stale, for a call that changes the workspace while
    /// it is served, as a move of its base.
    pub fn notifier(&self) -> Notifier<E, S, O> {
        Notifier {
            env: self.env.clone(),
            vfs: Arc::clone(&self.vfs),
            invalidator: Arc::clone(&self.invalidator),
            top: self.top.clone(),
            redirections: Arc::clone(&self.redirections),
            helper: self.helper().cloned(),
        }
    }

    /// Unmounts at once, after making the workspace's changes durable; the workers end
    /// with the connection.
    ///
    /// # Errors
    ///
    /// `ResourceBusy` if a process uses the mount (an open file, a working directory): it
    /// is then unmounted lazily, and served until the last one lets go. Or the failure of
    /// the sync, or of a worker.
    pub async fn unmount(mut self) -> io::Result<()> {
        let synced = self.vfs.sync().await;
        let Some(mounted) = self.mounted.take() else {
            return Ok(());
        };
        self.env.blocking(move || mounted.unmount()).await?;
        synced.map_err(|error| io::Error::other(error.to_string()))
    }
}

/// Tells the kernel of a mount what changes it didn't make left stale: a handle that a call
/// holds while the mount serves.
pub struct Notifier<E: Env, S: Source, O: Overlay<File = FileOf<E>>> {
    env: E,
    vfs: Arc<Vfs<E, S, O>>,
    invalidator: Arc<Invalidator>,
    top: PathBuf,
    redirections: Arc<Redirections>,
    /// The helper that made the mount, which binds into it.
    helper: Option<Arc<HelperLink>>,
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Clone for Notifier<E, S, O> {
    fn clone(&self) -> Self {
        Self {
            env: self.env.clone(),
            vfs: Arc::clone(&self.vfs),
            invalidator: Arc::clone(&self.invalidator),
            top: self.top.clone(),
            redirections: Arc::clone(&self.redirections),
            helper: self.helper.clone(),
        }
    }
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Notifier<E, S, O> {
    /// Binds the folder of `path`, which [`Redirections::add_bound`] just added, through the
    /// helper that made the mount: a link instead, as [`Redirections::unbind`] makes it,
    /// where it can't. Whether it is bound.
    ///
    /// # Errors
    ///
    /// The failure of the device.
    pub async fn bind_redirection(&self, path: &RepoPath) -> io::Result<bool> {
        // The kernel looks it up again, as the folder it now is.
        self.forget_redirection(path).await?;
        let Some(folder) = self.redirections.folder(path) else {
            return Ok(false);
        };
        let link = self.helper.clone();
        let (fs, target) = (self.env.fs().clone(), self.top.join(path.as_str()));
        let bound = self
            .env
            .blocking(move || match link {
                None => Err("no privileged helper made the mount".to_owned()),
                Some(link) => bind_one(&fs, &link, &folder, &target),
            })
            .await;
        match bound {
            Ok(()) => Ok(true),
            Err(why) => {
                tracing::warn!(%path, %why, "a redirection asked as a bind is a link");
                self.redirections.unbind(path);
                self.forget_redirection(path).await?;
                Ok(false)
            }
        }
    }

    /// Undoes the bind of `path`, before it is no longer redirected: lazily, through the
    /// helper. Nothing if it is not bound.
    ///
    /// # Errors
    ///
    /// The helper's failure: the bind stays.
    pub async fn unbind_redirection(&self, path: &RepoPath) -> io::Result<()> {
        if !self.redirections.is_bound(path) {
            return Ok(());
        }
        let Some(link) = self.helper.clone() else {
            return Ok(());
        };
        let target = self.top.join(path.as_str());
        self.env
            .blocking(move || link.unmount(&target).map_err(io::Error::other))
            .await
    }

    /// Sends a notification for each invalidation the core names; after a move of the base
    /// (`moved`), raises the kernel's epoch too, so that the names it found absent in the
    /// directories the move didn't go into are looked up again. A kernel too old to take
    /// that (before FUSE 7.44) is not told: those absences expire in [`SHORT_TTL`]. How many
    /// notifications were sent.
    ///
    /// # Errors
    ///
    /// The first failure of the device.
    pub async fn tell(&self, moved: bool) -> io::Result<usize> {
        let invalidations = self.vfs.take_invalidations();
        if invalidations.is_empty() && !moved {
            return Ok(0);
        }
        let count = invalidations.len();
        let invalidator = Arc::clone(&self.invalidator);
        // A notification blocks while the kernel takes it: off the runtime's threads.
        self.env
            .blocking(move || {
                invalidator.send(&invalidations)?;
                if moved {
                    invalidator.inc_epoch()?;
                }
                Ok::<_, io::Error>(())
            })
            .await?;
        Ok(count)
    }

    /// Tells the kernel to drop what it holds of the entry at `path`, once `path` is
    /// redirected or no longer is ([`Redirections::add`], [`Redirections::remove`]): it
    /// looks it up again. Nothing if the folder above is not one now.
    ///
    /// # Errors
    ///
    /// The failure of the device.
    pub async fn forget_redirection(&self, path: &RepoPath) -> io::Result<()> {
        let Some(parent) = redirect::folder_at(&self.vfs, path.parent().as_ref()).await else {
            return Ok(());
        };
        let name = Name::new(path.name()).map_err(|error| io::Error::other(error.to_string()))?;
        let invalidator = Arc::clone(&self.invalidator);
        // The entry, and the listing of its folder; what the kernel holds not is no failure.
        let sent = self
            .env
            .blocking(move || {
                invalidator.send(&[
                    Invalidation::Entry { parent, name },
                    Invalidation::Inode { ino: parent },
                ])
            })
            .await;
        match sent {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            sent => sent,
        }
    }
}

/// Binds each redirection asked as a bind into the mount at `top`, through `link`: the paths
/// whose binds failed, shown as links from now on.
fn bind_all<F: urd_env::Fs>(
    fs: &F,
    link: &HelperLink,
    redirections: &Redirections,
    top: &Path,
) -> Vec<RepoPath> {
    let mut links = Vec::new();
    for (path, folder) in redirections.binds() {
        if let Err(why) = bind_one(fs, link, &folder, &top.join(path.as_str())) {
            tracing::warn!(top = %top.display(), %path, %why, "a redirection asked as a bind is a link");
            redirections.unbind(&path);
            links.push(path);
        }
    }
    links
}

/// Shows every redirection asked as a bind as a link, for `why`: their paths.
fn unbind_all(redirections: &Redirections, top: &Path, why: &str) -> Vec<RepoPath> {
    let binds = redirections.binds();
    for (path, _) in &binds {
        redirections.unbind(path);
        tracing::warn!(top = %top.display(), %path, why, "a redirection asked as a bind is a link");
    }
    binds.into_iter().map(|(path, _)| path).collect()
}

/// Binds `folder`, made if it went, onto `target` through `link`.
fn bind_one<F: urd_env::Fs>(
    fs: &F,
    link: &HelperLink,
    folder: &Path,
    target: &Path,
) -> Result<(), String> {
    adapter::made(fs, folder).map_err(|error| format!("its folder: {error}"))?;
    link.bind(folder, target).map_err(|error| error.to_string())
}

/// Mounts FUSE at `top` through the helper of `link`, if there is one and it does: the link
/// and the mount; `None` to leave it to `fusermount3`.
///
/// # Errors
///
/// For a mount root may enter, which only the helper makes: no helper, or its refusal.
fn helper_mount(
    link: Option<Arc<HelperLink>>,
    top: &Path,
    allow_root: bool,
) -> io::Result<Option<(Arc<HelperLink>, urd_privhelper::client::FuseMount)>> {
    let Some(link) = link else {
        if allow_root {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "a mount root may enter is made by Urd's privileged helper, and none answers \
                 (see contrib/privhelper)",
            ));
        }
        return Ok(None);
    };
    match link.mount_fuse(top, allow_root) {
        Ok(made) => Ok(Some((link, made))),
        Err(error) if allow_root => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("the privileged helper didn't make a mount root may enter: {error}"),
        )),
        Err(error) => {
            tracing::info!(top = %top.display(), %error, "the privileged helper didn't mount: fusermount3 does");
            if matches!(error, urd_privhelper::client::Error::Io(_)) {
                // A helper that ended in the middle may have mounted: what it left goes.
                if fuse_device(top).is_some() {
                    let _ = urd_fuse::mount::unmount(top, true);
                }
            }
            Ok(None)
        }
    }
}

/// Serves the mount the helper made at `top`, asking the kernel for passthrough of the
/// files at least `min` long: the mount, and passthrough if the kernel agreed.
///
/// # Errors
///
/// Those of the kernel's first request and of starting the workers: the mount is undone.
fn serve_helper_mount<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    link: Arc<HelperLink>,
    made: urd_privhelper::client::FuseMount,
    top: &Path,
    config: &Config,
    min: u64,
    adapter: Adapter<E, S, O>,
) -> io::Result<(Mount, Connection, Option<Arc<Passthrough>>)> {
    let mut mount = HelperMount {
        link: Arc::clone(&link),
        running: None,
        top: top.to_path_buf(),
        mounted: true,
    };
    let config = (*config).with(init_flags::PASSTHROUGH);
    // Dropping the mount on an error unmounts it.
    let session = Session::new(made.device, &config)?;
    let passthrough = (session.negotiated().passthrough() && min != u64::MAX)
        .then(|| Arc::new(Passthrough::new(link, made.handle, min)));
    let running = session.spawn(adapter.with_passthrough(passthrough.clone()))?;
    let connection = running.connection().clone();
    mount.running = Some(running);
    Ok((Mount::Helper(mount), connection, passthrough))
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Drop for Served<E, S, O> {
    fn drop(&mut self) {
        // Dropping the mount unmounts it lazily.
        drop(self.mounted.take());
    }
}

/// The entries `paths` name in `vfs`'s base, by directory: those found. Each lookup made
/// on the way is given back.
async fn hidden<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    paths: &[RepoPath],
) -> Hidden {
    let mut hidden = Hidden::new();
    for path in paths {
        let names: Vec<&str> = path.components().collect();
        let Some((last, above)) = names.split_last() else {
            continue;
        };
        let mut dir = ROOT;
        let mut looked = Vec::new();
        let mut found = true;
        for name in above {
            let Ok(entry) = vfs.lookup(dir, name.as_bytes()).await else {
                found = false;
                break;
            };
            dir = entry.attr.ino;
            looked.push(dir);
        }
        if found {
            hidden
                .entry(dir)
                .or_default()
                .insert(last.as_bytes().to_vec());
        }
        for ino in looked {
            vfs.forget(ino, 1);
        }
    }
    hidden
}
