//! Virtual working copies, on Linux: a workspace's core ([`urd_vfs::Vfs`]) mounted through
//! FUSE ([`urd_fuse`]), its calls answered by the [`Adapter`].
//!
//! [`Served::new`] mounts a workspace at a folder, without privileges (`fusermount3`), and
//! starts the workers that read the kernel's requests; [`Served::unmount`] unmounts it. The
//! workspace's state stays where its overlay keeps it, never in the mount.

mod adapter;
mod redirect;

use std::io;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use urd_env::{Env, FileOf};
use urd_fuse::abi::init_flags;
use urd_fuse::init::Config;
use urd_fuse::{MountOptions, Mounted};
use urd_types::path::{Name, RepoPath};
use urd_vfs::{Invalidation, Overlay, ROOT, RequestFs, Source, Vfs};

pub use crate::room::Held;

pub use adapter::{
    Adapter, Hidden, Invalidator, LONG_TTL, SHORT_TTL, Stats, URD_DIR_INO, URD_DIR_NAME,
    URD_FILE_INO, URD_FILE_NAME, errno,
};
pub use redirect::{LOWEST_LINK_INO, Redirections};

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
    /// mount serves (see [`Served::forget_redirection`]): none if `None`. Given, the kernel
    /// keeps no target of a link: it asks for it at each follow, when a missing folder is
    /// made again.
    pub redirections: Option<Arc<Redirections>>,
}

/// A workspace mounted at a folder, and served there until it is unmounted.
pub struct Served<E: Env, S: Source, O: Overlay<File = FileOf<E>>> {
    env: E,
    vfs: Arc<Vfs<E, S, O>>,
    top: PathBuf,
    mounted: Option<Mounted>,
    invalidator: Arc<Invalidator>,
    stats: Arc<Stats>,
    redirections: Arc<Redirections>,
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Served<E, S, O> {
    /// Mounts `vfs` at the folder `top`, as `options` say, and serves it: the calls that
    /// wait for a fetch run on the current runtime.
    ///
    /// # Errors
    ///
    /// Those of mounting (`fusermount3` missing, or refusing the folder; no `/dev/fuse`),
    /// of the kernel's first request, and of starting the workers.
    pub async fn new(
        env: &E,
        vfs: Arc<Vfs<E, S, O>>,
        top: &Path,
        options: ServeOptions,
    ) -> io::Result<Self> {
        let hidden = hidden(&vfs, &options.hidden).await;
        let redirecting = options.redirections.is_some();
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
        .with_redirections(Arc::clone(&redirections));
        let stats = adapter.stats();
        let mut config = Config {
            threads: options.threads,
            ..Config::default()
        }
        .with(init_flags::DO_READDIRPLUS)
        .with(init_flags::READDIRPLUS_AUTO)
        .with(init_flags::AUTO_INVAL_DATA);
        if redirecting {
            // The kernel reads a link each time it follows it, so that the folder of a
            // redirected path removed through its link, as `rm -rf target/` removes it, is
            // made again at the next follow.
            config = config.without(init_flags::CACHE_SYMLINKS);
        }
        let mount_options = MountOptions::new()
            .fsname(if options.fsname.is_empty() {
                "urd"
            } else {
                &options.fsname
            })
            .subtype("urd")
            .default_permissions();
        let at = top.to_path_buf();
        let mounted = env
            .blocking(move || urd_fuse::mount(&at, &mount_options, &config, adapter))
            .await?;
        let invalidator = Arc::new(Invalidator::new(
            mounted.connection().clone(),
            Arc::clone(&stats),
        ));
        Ok(Self {
            env: env.clone(),
            vfs,
            top: top.to_path_buf(),
            mounted: Some(mounted),
            invalidator,
            stats,
            redirections,
        })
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
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Clone for Notifier<E, S, O> {
    fn clone(&self) -> Self {
        Self {
            env: self.env.clone(),
            vfs: Arc::clone(&self.vfs),
            invalidator: Arc::clone(&self.invalidator),
        }
    }
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Notifier<E, S, O> {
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
