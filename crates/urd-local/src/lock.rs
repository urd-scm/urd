//! Taking the lock of a repository, shared or alone, waiting for it if asked to.

use std::io;
use std::path::Path;
use std::time::Duration;

use tokio::time::Instant;
use urd_env::{Env, Fs, LockKind, LockOf};

use crate::layout::LOCK_FILE;

/// How often a lock held by another is tried again, in the environment's time.
pub const LOCK_RETRY: Duration = Duration::from_millis(50);

/// Why the lock was not taken.
pub(crate) enum Refused {
    /// Another held it for the whole wait.
    Busy,
    /// The disk failed, or the directory is missing.
    Failed(io::Error),
}

/// Takes the lock of the repository in `dir` as `kind`. When another holds it in a way that
/// excludes `kind`, tries again every [`LOCK_RETRY`] until `wait` has passed, the last time
/// when it has; with no wait, tries once.
pub(crate) async fn take<E: Env>(
    env: &E,
    dir: &Path,
    kind: LockKind,
    wait: Duration,
) -> Result<LockOf<E>, Refused> {
    let path = dir.join(LOCK_FILE);
    let start = Instant::now();
    let mut tries: u32 = 0;
    loop {
        let (fs, at) = (env.fs().clone(), path.clone());
        let taken = env
            .blocking(move || fs.try_lock(&at, kind))
            .await
            .map_err(Refused::Failed)?;
        if let Some(lock) = taken {
            return Ok(lock);
        }
        if start.elapsed() >= wait {
            return Err(Refused::Busy);
        }
        tries = tries.saturating_add(1);
        let next = LOCK_RETRY.saturating_mul(tries).min(wait);
        match start.checked_add(next) {
            Some(at) => tokio::time::sleep_until(at).await,
            // A wait past the end of time.
            None => tokio::time::sleep(LOCK_RETRY).await,
        }
    }
}
