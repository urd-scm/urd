//! Taking the lock of a repository, shared or alone, through its turnstile, waiting for it
//! if asked to.

use std::io;
use std::path::Path;
use std::time::Duration;

use tokio::time::Instant;
use urd_env::{Env, Fs, LockKind, LockOf};

use crate::layout::{INTENT_FILE, LOCK_FILE};

/// How often a lock held by another is tried again, in the environment's time.
pub const LOCK_RETRY: Duration = Duration::from_millis(50);

/// Why the lock was not taken.
pub(crate) enum Refused {
    /// Another held it, or its turnstile, for the whole wait.
    Busy,
    /// The disk failed, or the directory is missing.
    Failed(io::Error),
}

/// Takes the lock of the repository in `dir` as `kind`, through its turnstile (see the
/// [crate documentation](crate#the-lock)): a writer (`kind` alone) takes the turnstile
/// alone, then the lock, and frees the turnstile as soon as it holds the lock, or gave up;
/// a reader takes the turnstile shared, frees it at once, then takes the lock. When another
/// holds either in a way that excludes `kind`, tries it again every [`LOCK_RETRY`] until
/// `wait` has passed since the start, for both together, the last time when it has; with
/// no wait, tries each once.
pub(crate) async fn take<E: Env>(
    env: &E,
    dir: &Path,
    kind: LockKind,
    wait: Duration,
) -> Result<LockOf<E>, Refused> {
    let start = Instant::now();
    let turnstile = take_file(env, &dir.join(INTENT_FILE), kind, start, wait).await?;
    if kind == LockKind::Shared {
        // Past the turnstile: a writer waiting there now waits for this reader too, and the
        // readers after it wait for the writer.
        drop(turnstile);
        return take_file(env, &dir.join(LOCK_FILE), kind, start, wait).await;
    }
    let lock = take_file(env, &dir.join(LOCK_FILE), kind, start, wait).await;
    drop(turnstile);
    lock
}

/// Takes the lock of the file at `path` as `kind`, trying again at every [`LOCK_RETRY`]
/// since `start` until `wait` has passed since it.
async fn take_file<E: Env>(
    env: &E,
    path: &Path,
    kind: LockKind,
    start: Instant,
    wait: Duration,
) -> Result<LockOf<E>, Refused> {
    loop {
        let (fs, at) = (env.fs().clone(), path.to_path_buf());
        let taken = env
            .blocking(move || fs.try_lock(&at, kind))
            .await
            .map_err(Refused::Failed)?;
        if let Some(lock) = taken {
            return Ok(lock);
        }
        let elapsed = start.elapsed();
        if elapsed >= wait {
            return Err(Refused::Busy);
        }
        // The next multiple of the retry since the start, or the end of the wait.
        let retries = elapsed.as_nanos() / LOCK_RETRY.as_nanos();
        let steps = u32::try_from(retries).unwrap_or(u32::MAX).saturating_add(1);
        let next = LOCK_RETRY.saturating_mul(steps).min(wait);
        match start.checked_add(next) {
            Some(at) => tokio::time::sleep_until(at).await,
            // A wait past the end of time.
            None => tokio::time::sleep(LOCK_RETRY).await,
        }
    }
}
