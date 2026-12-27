//! What the merges of a move may use beyond the line merge: the ladder of `urd-text`, with
//! the repository's attributes, the client's commands, a syntax-tree merge, and the
//! resolutions kept from conflicts settled before.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use urd_env::{Env, File as _, Fs as _, OpenOptions};
use urd_text::{
    Attributes, Command, Commands, Known, Labels, Ladder, Learned, Resolution, Settled, Sides,
    SyntaxMerge, TextError,
};
use urd_types::path::RepoPath;

use crate::conflict::MoveLabels;

/// Resolutions kept from conflicts settled before, which a move asks (step 5 of the
/// ladder) and teaches: when a file a move left with conflicts comes back committed, what
/// took each conflict's place is kept.
pub trait Resolutions: Known {
    /// Keeps `learned`, read back from the file at `path` once committed.
    fn keep(&self, path: &str, learned: &[Learned]);
}

/// What the merges of a move may use beyond the line merge and the steps that need nothing
/// (re-align, and the rules of the repository's attributes file, read from the tree moved
/// to): each is the caller's, and absent by default.
#[derive(Clone, Default)]
pub struct Merging {
    /// The commands the client may run: formatters, and the commands of `regenerate`. A
    /// move runs a formatter itself, outside its lock; a command of `regenerate` it only
    /// names, for the caller to run once the move is done.
    pub commands: Option<Arc<dyn Commands>>,
    /// The syntax-tree merge.
    pub syntax: Option<Arc<dyn SyntaxMerge>>,
    /// The known resolutions.
    pub resolutions: Option<Arc<dyn Resolutions>>,
}

impl std::fmt::Debug for Merging {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Merging")
            .field("commands", &self.commands.is_some())
            .field("syntax", &self.syntax.is_some())
            .field("resolutions", &self.resolutions.is_some())
            .finish()
    }
}

/// The largest attributes file a move reads: a larger one is taken for none.
pub(crate) const MAX_ATTRIBUTES_BYTES: u64 = 1 << 20;

/// The most files whose conflicts a workspace keeps, to learn from once committed: past
/// it, the oldest go.
pub const MAX_RECORDS: usize = 256;

/// The conflicts the moves of a workspace left in files, by path: when a file comes back
/// committed, what took each conflict's place is learned.
#[derive(Default)]
pub(crate) struct Records {
    by_path: BTreeMap<RepoPath, Arc<Resolution>>,
    order: VecDeque<RepoPath>,
}

impl Records {
    /// The paths of the files it keeps the conflicts of.
    pub(crate) fn paths(&self) -> BTreeSet<RepoPath> {
        self.by_path.keys().cloned().collect()
    }

    /// Keeps `record` for `path`, or forgets the file's if `None`.
    pub(crate) fn set(&mut self, path: RepoPath, record: Option<Arc<Resolution>>) {
        if self.by_path.remove(&path).is_some() {
            self.order.retain(|kept| *kept != path);
        }
        let Some(record) = record else {
            return;
        };
        self.by_path.insert(path.clone(), record);
        self.order.push_back(path);
        while self.order.len() > MAX_RECORDS {
            if let Some(oldest) = self.order.pop_front() {
                self.by_path.remove(&oldest);
            }
        }
    }

    /// Takes the conflicts kept for `path`.
    pub(crate) fn take(&mut self, path: &RepoPath) -> Option<Arc<Resolution>> {
        let record = self.by_path.remove(path)?;
        self.order.retain(|kept| kept != path);
        Some(record)
    }
}

/// What a merge of a move gave.
pub(crate) enum Merged {
    /// The file's bytes.
    Bytes {
        /// The merge; with conflict markers if not clean; the other side's file if a
        /// command makes it again.
        bytes: Vec<u8>,
        clean: bool,
        settled: Vec<Settled>,
        /// The command that makes the file again.
        regenerate: Option<Command>,
        /// The commands the ladder did not run, as the caller's commands do not allow them.
        refused: Vec<Command>,
        /// The conflicts left, to learn from once committed, if resolutions are kept.
        record: Option<Arc<Resolution>>,
    },
    /// A side is not text; with the command of the rule `regenerate` that would have
    /// settled it, had the caller's commands allowed it.
    Binary { refused: Option<Command> },
    /// A side has too many lines.
    TooLarge,
}

/// Everything the merges of one move use, cheap to clone, to be sent where they run.
#[derive(Clone)]
pub(crate) struct Resolver {
    attributes: Option<Arc<Attributes>>,
    merging: Merging,
    labels: MoveLabels,
}

impl Resolver {
    pub(crate) fn new(
        attributes: Option<Arc<Attributes>>,
        merging: &Merging,
        labels: &MoveLabels,
    ) -> Self {
        Self {
            attributes,
            merging: merging.clone(),
            labels: labels.clone(),
        }
    }

    /// Whether a merge may take long: it may run a command, or a syntax-tree merge.
    pub(crate) fn slow(&self) -> bool {
        self.merging.commands.is_some() || self.merging.syntax.is_some()
    }

    /// The merge of the file at `path`, by the ladder.
    pub(crate) fn merge(
        &self,
        path: &str,
        base: &[u8],
        local: &[u8],
        other: &[u8],
    ) -> Result<Merged, TextError> {
        let ladder = Ladder {
            attributes: self.attributes.as_deref(),
            commands: self.merging.commands.as_deref(),
            syntax: self.merging.syntax.as_deref(),
            known: self
                .merging
                .resolutions
                .as_deref()
                .map(|resolutions| resolutions as &dyn Known),
        };
        let resolution = match ladder.resolve(path, base, local, other) {
            Ok(resolution) => resolution,
            Err(TextError::NotText) => {
                let refused = ladder.refused_regenerate(path).cloned();
                return Ok(Merged::Binary { refused });
            }
            Err(_) => return Ok(Merged::TooLarge),
        };
        let settled = resolution.settled().to_vec();
        let refused = resolution.refused().to_vec();
        if let Some(command) = resolution.regenerate() {
            return Ok(Merged::Bytes {
                bytes: other.to_vec(),
                clean: false,
                settled,
                regenerate: Some(command.clone()),
                refused,
                record: None,
            });
        }
        if let Some(bytes) = resolution.content() {
            return Ok(Merged::Bytes {
                bytes,
                clean: true,
                settled,
                regenerate: None,
                refused,
                record: None,
            });
        }
        let bytes = resolution.render(&Labels {
            left: &self.labels.local,
            base: &self.labels.base,
            right: &self.labels.other,
        })?;
        let record = self
            .merging
            .resolutions
            .is_some()
            .then(|| Arc::new(resolution));
        Ok(Merged::Bytes {
            bytes,
            clean: false,
            settled,
            regenerate: None,
            refused,
            record,
        })
    }
}

/// The name of the file of a [`ResolutionStore`], in its folder.
pub const RESOLUTIONS_FILE: &str = "resolutions";

/// The most resolutions a [`ResolutionStore`] keeps by default: past it, the oldest go.
pub const MAX_RESOLUTIONS: usize = 4096;

/// The largest resolution a [`ResolutionStore`] keeps: the lines that took a conflict's
/// place, at most 64 KiB, and each side of the conflict too.
pub const MAX_RESOLUTION_BYTES: usize = 64 << 10;

/// The most bytes the resolutions of a [`ResolutionStore`] take in all: past it, the
/// oldest go.
pub const MAX_STORE_BYTES: usize = 8 << 20;

/// The first bytes of the file of a [`ResolutionStore`], which name its format: a file of
/// another format, as the first one keyed resolutions by their conflict's sides alone, is
/// taken for none.
const MAGIC: &[u8] = b"urd.resolutions.v2\n";

/// Known resolutions in a file of their own: one folder per repository, and per set of
/// regions read, so that a resolution is read only by who could read its lines.
///
/// A resolution is kept by the hash of the path of its file and of its conflict's three
/// sides, and asked for the sides as they come, then swapped, in the same file: the same
/// sides in another file are another conflict, which a person may settle otherwise there
/// (a file of translations, or a copy of the code that took another way). The file holds
/// them all, oldest first, written again whole, to a new file renamed over the old, each
/// time resolutions are kept: it is small, as they are few and bounded
/// ([`MAX_RESOLUTIONS`], [`MAX_STORE_BYTES`]). Keeping is done as well as it can be: a disk
/// that fails loses resolutions, never a merge.
pub struct ResolutionStore<E: Env> {
    env: E,
    dir: PathBuf,
    limit: usize,
    kept: Mutex<Kept>,
}

/// The resolutions in memory, and the order they were kept in.
#[derive(Default)]
struct Kept {
    by_key: BTreeMap<[u8; 32], Vec<u8>>,
    order: VecDeque<[u8; 32]>,
    bytes: usize,
}

impl Kept {
    /// Keeps `resolution` under `key`, the newest; drops the oldest past the bounds.
    fn insert(&mut self, key: [u8; 32], resolution: Vec<u8>, limit: usize) {
        self.bytes += resolution.len();
        if let Some(old) = self.by_key.insert(key, resolution) {
            self.bytes -= old.len();
            self.order.retain(|kept| *kept != key);
        }
        self.order.push_back(key);
        while self.order.len() > limit || self.bytes > MAX_STORE_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.by_key.remove(&oldest) {
                self.bytes -= old.len();
            }
        }
    }

    /// The file that holds them.
    fn encode(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        for key in &self.order {
            if let Some(resolution) = self.by_key.get(key) {
                out.extend_from_slice(key);
                out.extend_from_slice(&u32::try_from(resolution.len()).unwrap_or(0).to_le_bytes());
                out.extend_from_slice(resolution);
            }
        }
        out
    }

    /// What the file `bytes` holds; `None` if it does not read.
    fn decode(bytes: &[u8], limit: usize) -> Option<Self> {
        let mut rest = bytes.strip_prefix(MAGIC)?;
        let mut kept = Self::default();
        while !rest.is_empty() {
            let key: [u8; 32] = rest.get(..32)?.try_into().ok()?;
            let len: [u8; 4] = rest.get(32..36)?.try_into().ok()?;
            let len = usize::try_from(u32::from_le_bytes(len)).ok()?;
            if len > MAX_RESOLUTION_BYTES {
                return None;
            }
            let resolution = rest.get(36..36 + len)?;
            kept.insert(key, resolution.to_vec(), limit);
            rest = rest.get(36 + len..)?;
        }
        Some(kept)
    }
}

/// The key of the conflict `sides` of the file at `path`: the hash of the path and of the
/// three sides, each after its length.
fn key(path: &str, sides: Sides<'_>) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    for side in [path.as_bytes(), sides.base, sides.ours, sides.theirs] {
        hasher.update(&(side.len() as u64).to_le_bytes());
        hasher.update(side);
    }
    *hasher.finalize().as_bytes()
}

impl<E: Env> ResolutionStore<E> {
    /// Opens the store in the folder `dir`, made if missing, with the bound
    /// [`MAX_RESOLUTIONS`]. A file that does not read is taken for none: the store starts
    /// empty, and the next resolution kept writes it again.
    ///
    /// # Errors
    ///
    /// If the folder can't be made or the file can't be read.
    pub fn open(env: E, dir: &Path) -> io::Result<Self> {
        Self::with_limit(env, dir, MAX_RESOLUTIONS)
    }

    /// [`ResolutionStore::open`] with another bound.
    ///
    /// # Errors
    ///
    /// If the folder can't be made or the file can't be read.
    pub fn with_limit(env: E, dir: &Path, limit: usize) -> io::Result<Self> {
        env.fs().create_dir_all(dir)?;
        let kept = match env
            .fs()
            .open(&dir.join(RESOLUTIONS_FILE), &OpenOptions::read_only())
        {
            Ok(file) => {
                let len = file.len()?;
                // More than the bound allows is no file of a store's.
                let most = MAX_STORE_BYTES + MAX_RESOLUTIONS * 64 + MAGIC.len();
                match usize::try_from(len) {
                    Ok(len) if len <= most => {
                        let mut bytes = vec![0; len];
                        file.read_exact_at(&mut bytes, 0)?;
                        Kept::decode(&bytes, limit).unwrap_or_default()
                    }
                    _ => Kept::default(),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Kept::default(),
            Err(error) => return Err(error),
        };
        Ok(Self {
            env,
            dir: dir.to_path_buf(),
            limit,
            kept: Mutex::new(kept),
        })
    }

    /// How many resolutions it keeps.
    pub fn len(&self) -> usize {
        self.kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .by_key
            .len()
    }

    /// Whether it keeps none.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Writes `bytes` as the file, through a new file renamed over it.
    fn write(&self, bytes: &[u8]) -> io::Result<()> {
        let path = self.dir.join(RESOLUTIONS_FILE);
        let new = self.dir.join(format!("{RESOLUTIONS_FILE}.new"));
        let file = self.env.fs().open(
            &new,
            &OpenOptions {
                write: true,
                create: true,
                truncate: true,
                private: true,
                ..OpenOptions::read_only()
            },
        )?;
        file.write_all_at(bytes, 0)?;
        drop(file);
        self.env.fs().rename(&new, &path)
    }
}

impl<E: Env> Known for ResolutionStore<E> {
    fn get(&self, path: &str, sides: Sides<'_>) -> Option<Vec<u8>> {
        let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.by_key
            .get(&key(path, sides))
            .or_else(|| kept.by_key.get(&key(path, sides.swapped())))
            .cloned()
    }
}

impl<E: Env> Resolutions for ResolutionStore<E> {
    fn keep(&self, path: &str, learned: &[Learned]) {
        let bytes = {
            let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
            let mut changed = false;
            for one in learned {
                let sides = Sides {
                    base: &one.base,
                    ours: &one.ours,
                    theirs: &one.theirs,
                };
                let large = [sides.base, sides.ours, sides.theirs, &one.resolution]
                    .iter()
                    .any(|part| part.len() > MAX_RESOLUTION_BYTES);
                if large {
                    continue;
                }
                kept.insert(key(path, sides), one.resolution.clone(), self.limit);
                changed = true;
            }
            if !changed {
                return;
            }
            kept.encode()
        };
        // Kept as well as it can be: a disk that fails loses resolutions, not a merge.
        let _ = self.write(&bytes);
    }
}
