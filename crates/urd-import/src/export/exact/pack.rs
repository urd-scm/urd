//! The pack being written: its entries in a temporary file of the repository written to,
//! until the export knows how many there are; then given to git, header, entries and
//! trailer, and the file removed.
//!
//! The header of a pack says how many objects it holds, and comes first: the export learns
//! that number only once it has gone through the history. So the entries go to a file,
//! named as git names its own temporary packs (`objects/pack/tmp_pack_…`, which git's
//! cleaning removes if an export is cut short), and only once the pack is whole, and every
//! tree written was checked, does git see a byte of it.
//!
//! # Entries made several at a time
//!
//! Finding what a version shares with the one before, compressing, and hashing a content
//! again cost far more than finding the objects, and each entry is made on its own: so the
//! objects are gathered in jobs of about a megabyte, each job made on a blocking thread of
//! the environment, up to [`JOBS`] at the same time, while the export goes on through the
//! history. The jobs' entries go to the file in the order the objects were added, so the
//! pack is the same, byte for byte, as if they were made one after the other. A content
//! that does not hash to its git blob id fails its job, and the export with it, before git
//! has anything.
//!
//! An object given a base (see the private module `bases`) is written as a delta of it if
//! the delta is under half its size, else whole.

use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use urd_env::{Env, File as _, FileOf, Fs as _, OpenOptions};
use urd_git::delta::delta;
use urd_git::oid::{Kind, Oid, oid};
use urd_git::pack::{Deflater, Level};
use urd_types::id::{ChangesetId, ContentId};

use super::bases::Base;
use super::target::{Target, temporary_pack};
use crate::export::ExportError;

/// The bytes of entries held before they are written to the file.
const BUFFER: usize = 1 << 20;

/// The bytes of objects a job gathers before it is made: one object larger than that is a
/// job alone.
const JOB_BYTES: usize = 1 << 20;

/// The most objects of a job.
const JOB_OBJECTS: usize = 1024;

/// The most jobs made at the same time: past it, the export waits for the first.
pub(crate) const JOBS: usize = 16;

/// An object to write.
pub(crate) enum Object {
    /// An object the export made, of kind `kind`: a tree, a commit, a tag.
    Made {
        /// Its kind.
        kind: Kind,
        /// Its bytes.
        bytes: Arc<Vec<u8>>,
        /// The object of its kind it may be written as a delta of.
        base: Option<Base>,
    },
    /// A content as the repository gave it, checked against its git blob id as its entry is
    /// made.
    Blob {
        /// The content's bytes.
        bytes: Arc<Vec<u8>>,
        /// The blob it may be written as a delta of.
        base: Option<Base>,
        /// The git blob id its tree names.
        id: Oid,
        /// The content.
        content: ContentId,
        /// The changeset whose tree names it first.
        changeset: ChangesetId,
    },
}

impl Object {
    fn len(&self) -> usize {
        match self {
            Self::Made { bytes, .. } | Self::Blob { bytes, .. } => bytes.len(),
        }
    }
}

/// A job being made: its entries, one after the other.
type Making<'e> = Pin<Box<dyn Future<Output = Result<Vec<u8>, ExportError>> + Send + 'e>>;

/// A job of the queue: being made, or its entries.
enum Slot<'e> {
    Making(Making<'e>),
    Made(Result<Vec<u8>, ExportError>),
}

/// The deflaters of the jobs, each kept for the next job once one is done with it.
type Deflaters = Arc<Mutex<Vec<Deflater>>>;

/// A pack being written.
pub(crate) struct PackFile<'e, E: Env> {
    env: &'e E,
    path: PathBuf,
    file: Arc<FileOf<E>>,
    level: Level,
    /// The bytes of entries in the file.
    len: u64,
    /// The objects added.
    count: u32,
    /// Entries made, not in the file yet.
    buffer: Vec<u8>,
    /// The objects of the next job, and their bytes.
    gathered: Vec<Object>,
    gathered_bytes: usize,
    /// The jobs given, in the order of their objects.
    jobs: VecDeque<Slot<'e>>,
    deflaters: Deflaters,
}

impl<'e, E: Env> PackFile<'e, E> {
    /// A new pack in the repository `git_dir`, compressed at `level`.
    pub(crate) async fn create(
        env: &'e E,
        git_dir: &Path,
        level: Level,
    ) -> Result<Self, ExportError> {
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
            env,
            path,
            file: Arc::new(file),
            level,
            len: 0,
            count: 0,
            buffer: Vec::with_capacity(BUFFER),
            gathered: Vec::new(),
            gathered_bytes: 0,
            jobs: VecDeque::new(),
            deflaters: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// How many objects it holds.
    pub(crate) fn count(&self) -> u32 {
        self.count
    }

    /// Adds `object`, as the next entry: gathered in a job, which is made once it holds
    /// enough. Writes to the file the entries of the jobs done, in order.
    pub(crate) async fn add(&mut self, object: Object) -> Result<(), ExportError> {
        let Some(count) = self.count.checked_add(1) else {
            return Err(ExportError::File {
                path: self.path.clone(),
                error: std::io::Error::other("more objects than a pack holds"),
            });
        };
        self.count = count;
        self.gathered_bytes += object.len();
        self.gathered.push(object);
        if self.gathered_bytes >= JOB_BYTES || self.gathered.len() >= JOB_OBJECTS {
            self.start();
        }
        self.collect(false).await
    }

    /// Starts the job of the objects gathered, if any.
    fn start(&mut self) {
        if self.gathered.is_empty() {
            return;
        }
        let objects = std::mem::take(&mut self.gathered);
        self.gathered_bytes = 0;
        let (deflaters, level, path) = (Arc::clone(&self.deflaters), self.level, self.path.clone());
        let job = self
            .env
            .blocking(move || entries(objects, &deflaters, level, &path));
        self.jobs.push_back(Slot::Making(Box::pin(job)));
    }

    /// Writes the entries of the first jobs that are done, in order, to the file; then, if
    /// `all`, waits for every job, else only while more than [`JOBS`] are being made.
    async fn collect(&mut self, all: bool) -> Result<(), ExportError> {
        loop {
            let wait = if all {
                !self.jobs.is_empty()
            } else {
                self.jobs.len() > JOBS
            };
            let jobs = &mut self.jobs;
            let done = poll_fn(|cx| {
                for slot in jobs.iter_mut() {
                    if let Slot::Making(job) = slot
                        && let Poll::Ready(made) = job.as_mut().poll(cx)
                    {
                        *slot = Slot::Made(made);
                    }
                }
                let mut done = Vec::new();
                while matches!(jobs.front(), Some(Slot::Made(_))) {
                    if let Some(Slot::Made(made)) = jobs.pop_front() {
                        done.push(made);
                    }
                }
                if done.is_empty() && wait {
                    Poll::Pending
                } else {
                    Poll::Ready(done)
                }
            })
            .await;
            let progressed = !done.is_empty();
            for made in done {
                let entries = made?;
                if self.buffer.is_empty() && entries.len() >= BUFFER {
                    self.buffer = entries;
                } else {
                    self.buffer.extend_from_slice(&entries);
                }
                if self.buffer.len() >= BUFFER {
                    self.flush().await?;
                }
            }
            if !progressed || !wait {
                return Ok(());
            }
        }
    }

    /// Writes the entries held to the file.
    async fn flush(&mut self) -> Result<(), ExportError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let bytes = std::mem::replace(&mut self.buffer, Vec::with_capacity(BUFFER));
        let (file, at) = (Arc::clone(&self.file), self.len);
        let len = bytes.len() as u64;
        self.env
            .blocking(move || file.write_all_at(&bytes, at))
            .await
            .map_err(|error| ExportError::File {
                path: self.path.clone(),
                error,
            })?;
        self.len += len;
        Ok(())
    }

    /// The error of the first job that failed, once every job is done; `None` if none did.
    /// For an export that stops: an error found here came before the one it stops for.
    pub(crate) async fn failed(&mut self) -> Option<ExportError> {
        while let Some(slot) = self.jobs.pop_front() {
            let made = match slot {
                Slot::Making(job) => job.await,
                Slot::Made(made) => made,
            };
            if let Err(error) = made {
                return Some(error);
            }
        }
        None
    }

    /// Gives the pack to git in `target`, once every entry is made and in the file, then
    /// removes the file; gives the pack's size in bytes and its trailer.
    pub(crate) async fn give(mut self, target: &Target) -> Result<(u64, [u8; 20]), ExportError> {
        self.start();
        let written = match self.collect(true).await {
            Ok(()) => self.flush().await,
            Err(error) => Err(error),
        };
        if let Err(error) = written {
            self.remove().await;
            return Err(error);
        }
        let (file, len, count) = (Arc::clone(&self.file), self.len, self.count);
        let target = target.clone();
        let given = self
            .env
            .blocking(move || target.index_pack(&*file, len, count))
            .await;
        self.remove().await;
        let trailer = given?;
        Ok((len + 32, trailer))
    }

    /// Removes the file, whatever happens: a file left behind is removed by git. A job still
    /// being made is dropped.
    pub(crate) async fn remove(self) {
        let (fs, path, env) = (self.env.fs().clone(), self.path.clone(), self.env);
        drop(self.jobs);
        drop(self.file);
        let _ = env.blocking(move || fs.remove_file(&path)).await;
    }
}

/// The entries of `objects`, one after the other, compressed at `level` with a deflater of
/// `deflaters`; each content checked against its git blob id first. `path` is the pack's,
/// for an error of the compressor.
fn entries(
    objects: Vec<Object>,
    deflaters: &Mutex<Vec<Deflater>>,
    level: Level,
    path: &Path,
) -> Result<Vec<u8>, ExportError> {
    let size: usize = objects.iter().map(Object::len).sum();
    // Compressed, most objects take less than half their size; the buffer grows if not.
    let mut out = Vec::with_capacity(size / 2 + 16 * objects.len());
    let mut deflater = deflaters
        .lock()
        .ok()
        .and_then(|mut kept| kept.pop())
        .unwrap_or_else(|| Deflater::new(level));
    let made = (|| {
        for object in objects {
            let (kind, bytes, base) = match object {
                Object::Made { kind, bytes, base } => (kind, bytes, base),
                Object::Blob {
                    bytes,
                    base,
                    id,
                    content,
                    changeset,
                } => {
                    if oid(Kind::Blob, &bytes).ok() != Some(id) {
                        return Err(ExportError::Damaged {
                            changeset,
                            what: format!(
                                "the content {content} does not hash to its git blob id {id}"
                            ),
                        });
                    }
                    (Kind::Blob, bytes, base)
                }
            };
            let delta = base.and_then(|base| {
                delta(&base.bytes, &bytes, bytes.len() / 2).map(|delta| (base.id, delta))
            });
            match delta {
                Some((base, delta)) => deflater.ref_delta(base, &delta, &mut out),
                None => deflater.entry(kind, &bytes, &mut out),
            }
            .map_err(|error| ExportError::File {
                path: path.to_path_buf(),
                error,
            })?;
        }
        Ok(out)
    })();
    if let Ok(mut kept) = deflaters.lock() {
        kept.push(deflater);
    }
    made
}
