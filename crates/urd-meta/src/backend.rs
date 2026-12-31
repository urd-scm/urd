//! The storage of the database: its one file, reached through the environment.

use std::fmt;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use redb::{BackendError, StorageBackend};
use urd_env::File;

/// The storage `redb` reads and writes: a file of the environment, behind a gate.
///
/// `redb` calls it only inside blocking work: [`Env::blocking`](urd_env::Env::blocking). Once the gate is shut every call fails, without
/// touching the file: dropping the database then does nothing to the disk.
///
/// A sync with nothing written since the last one that returned is skipped: it would make
/// nothing more durable. `redb` asks one at its clean close, which flushes its file before
/// it writes the header that marks it clean, right after the commit that synced it.
pub struct FileStorage<F> {
    file: F,
    gate: Gate,
    /// Whether the file may hold a change not synced: a write or a change of length since
    /// the last sync that returned. True at first, as the process before may have left
    /// writes not synced.
    changed: AtomicBool,
}

impl<F: File> FileStorage<F> {
    /// The storage of `file`, behind `gate`.
    pub fn new(file: F, gate: Gate) -> Self {
        Self {
            file,
            gate,
            changed: AtomicBool::new(true),
        }
    }

    fn check(&self) -> Result<(), BackendError> {
        if self.gate.is_shut() {
            return Err(BackendError::Io(io::Error::other(
                "the store was dropped: its file is no longer touched",
            )));
        }
        Ok(())
    }
}

impl<F> fmt::Debug for FileStorage<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileStorage")
            .field("gate", &self.gate)
            .finish_non_exhaustive()
    }
}

/// The file locking methods keep their default, unsupported: the store is the only user of
/// its file, and `redb`'s exclusive writer mode opens without them.
impl<F: File> StorageBackend for FileStorage<F> {
    fn len(&self) -> Result<u64, BackendError> {
        self.check()?;
        self.file.len().map_err(BackendError::Io)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.check()?;
        // Fails with `UnexpectedEof` past the end, as `redb` requires.
        self.file
            .read_exact_at(out, offset)
            .map_err(BackendError::Io)
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.check()?;
        self.changed.store(true, Ordering::SeqCst);
        self.file.set_len(len).map_err(BackendError::Io)
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        self.check()?;
        // Cleared before the sync: a change made while it runs is synced by the next one.
        if !self.changed.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        self.file.sync_data().map_err(|error| {
            self.changed.store(true, Ordering::SeqCst);
            BackendError::Io(error)
        })
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.check()?;
        self.changed.store(true, Ordering::SeqCst);
        self.file
            .write_all_at(data, offset)
            .map_err(BackendError::Io)
    }
}

/// The gate of a [`FileStorage`], shared with what shuts it: open at first.
#[derive(Clone, Debug, Default)]
pub struct Gate(Arc<AtomicBool>);

impl Gate {
    /// Shuts the gate, for good: every later call of the storage fails, touching nothing.
    pub fn shut(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether the gate is shut.
    pub fn is_shut(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}
