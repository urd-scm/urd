//! The pack being written: its entries in a temporary file of the repository written to,
//! until the export knows how many there are; then given to git, header, entries and
//! trailer, and the file removed.
//!
//! The header of a pack says how many objects it holds, and comes first: the export learns
//! that number only once it has gone through the history. So the entries go to a file,
//! named as git names its own temporary packs (`objects/pack/tmp_pack_…`, which git's
//! cleaning removes if an export is cut short), and only once the pack is whole, and every
//! tree written was checked, does git see a byte of it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use urd_env::{Env, File as _, FileOf, Fs as _, OpenOptions};
use urd_git::oid::Kind;
use urd_git::pack::{Deflater, Level};

use super::target::{Target, temporary_pack};
use crate::export::ExportError;

/// The bytes of entries held before they are written to the file.
const BUFFER: usize = 1 << 20;

/// A pack being written.
pub(crate) struct PackFile<E: Env> {
    path: PathBuf,
    file: Arc<FileOf<E>>,
    /// The bytes of entries in the file.
    len: u64,
    /// The entries written.
    count: u32,
    /// Entries not in the file yet.
    buffer: Vec<u8>,
    deflater: Deflater,
}

impl<E: Env> PackFile<E> {
    /// A new pack in the repository `git_dir`, compressed at `level`.
    pub(crate) async fn create(env: &E, git_dir: &Path, level: Level) -> Result<Self, ExportError> {
        let mut random = [0; 8];
        let suffix = match env.fill_random(&mut random) {
            Ok(()) => u64::from_le_bytes(random),
            Err(error) => {
                return Err(ExportError::File {
                    path: temporary_pack(git_dir, "…"),
                    error,
                });
            }
        };
        let path = temporary_pack(git_dir, &format!("{suffix:016x}"));
        let (fs, at) = (env.fs().clone(), path.clone());
        let file = env
            .blocking(move || {
                fs.open(
                    &at,
                    &OpenOptions {
                        create_new: true,
                        ..OpenOptions::create()
                    },
                )
            })
            .await
            .map_err(|error| ExportError::File {
                path: path.clone(),
                error,
            })?;
        Ok(Self {
            path,
            file: Arc::new(file),
            len: 0,
            count: 0,
            buffer: Vec::with_capacity(BUFFER),
            deflater: Deflater::new(level),
        })
    }

    /// How many entries it holds.
    pub(crate) fn count(&self) -> u32 {
        self.count
    }

    /// Adds the object of kind `kind` whose bytes are `bytes`: compressed, then written to
    /// the file once a megabyte of entries is held.
    pub(crate) async fn add(
        &mut self,
        env: &E,
        kind: Kind,
        bytes: &[u8],
    ) -> Result<(), ExportError> {
        let Some(count) = self.count.checked_add(1) else {
            return Err(ExportError::File {
                path: self.path.clone(),
                error: std::io::Error::other("more objects than a pack holds"),
            });
        };
        self.deflater
            .entry(kind, bytes, &mut self.buffer)
            .map_err(|error| ExportError::File {
                path: self.path.clone(),
                error,
            })?;
        self.count = count;
        if self.buffer.len() >= BUFFER {
            self.flush(env).await?;
        }
        Ok(())
    }

    /// Writes the entries held to the file.
    async fn flush(&mut self, env: &E) -> Result<(), ExportError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let bytes = std::mem::replace(&mut self.buffer, Vec::with_capacity(BUFFER));
        let (file, at) = (Arc::clone(&self.file), self.len);
        let len = bytes.len() as u64;
        env.blocking(move || file.write_all_at(&bytes, at))
            .await
            .map_err(|error| ExportError::File {
                path: self.path.clone(),
                error,
            })?;
        self.len += len;
        Ok(())
    }

    /// Gives the pack to git in `target`, then removes the file; gives the pack's size in
    /// bytes and its trailer.
    pub(crate) async fn give(
        mut self,
        env: &E,
        target: &Target,
    ) -> Result<(u64, [u8; 20]), ExportError> {
        self.flush(env).await?;
        let (file, len, count) = (Arc::clone(&self.file), self.len, self.count);
        let target = target.clone();
        let given = env
            .blocking(move || target.index_pack(&*file, len, count))
            .await;
        self.remove(env).await;
        let trailer = given?;
        Ok((len + 32, trailer))
    }

    /// Removes the file, whatever happens: a file left behind is removed by git.
    pub(crate) async fn remove(self, env: &E) {
        let (fs, path) = (env.fs().clone(), self.path.clone());
        drop(self.file);
        let _ = env.blocking(move || fs.remove_file(&path)).await;
    }
}
