//! The workspace both layers serve: the core over a base held in memory, its overlay and its
//! content cache in a folder of the disk, as the daemon keeps them.

use std::io;
use std::path::Path;

use urd_env::{Env, RealEnv};
use urd_meta::LocalMeta;
use urd_types::id::TreeId;
use urd_vfs::{FileCache, MemSource, Options, StoreOverlay, Vfs};

/// The workspace: the real disk, a base in memory, the overlay's state in a local store.
pub type SpikeVfs = Vfs<RealEnv, MemSource, StoreOverlay<RealEnv, LocalMeta<RealEnv>>>;

/// Opens the workspace kept in `state` (new the first time) over `base`.
pub async fn open(
    env: &RealEnv,
    state: &Path,
    source: MemSource,
    base: TreeId,
) -> io::Result<SpikeVfs> {
    std::fs::create_dir_all(state)?;
    let overlay = StoreOverlay::open_local(env.clone(), &state.join("ws"))
        .await
        .map_err(|error| io::Error::other(error.to_string()))?;
    let cache = FileCache::open(env.clone(), &state.join("cache")).await?;
    Vfs::open(
        env.clone(),
        source,
        overlay,
        cache,
        base,
        Options::default(),
    )
    .await
    .map_err(|error| io::Error::other(error.to_string()))
}

/// The salt of the workspace's file handles: made once, kept in `state`, so that a handle
/// stays valid across restarts and a handle of another workspace is refused.
pub fn salt(env: &RealEnv, state: &Path) -> io::Result<u64> {
    let at = state.join("nfs-salt");
    match std::fs::read_to_string(&at) {
        Ok(text) => text.trim().parse().map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let salt = env.random_u64()? | 1;
            std::fs::write(&at, salt.to_string())?;
            Ok(salt)
        }
        Err(error) => Err(error),
    }
}
