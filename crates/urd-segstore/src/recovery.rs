//! Opening a store: what its directory holds, and what can be trusted of it.
//!
//! See the crate documentation for the rules. In short: only frames that verify are
//! indexed; a torn tail of the last segment is cut; anything else that is damaged is left
//! as it is, and reported.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use urd_env::{EntryKind, Env, File, Fs, OpenOptions};

use crate::index::{Location, State};
use crate::scan::{Scan, scan};
use crate::segment::{self, HEADER_LEN};
use crate::writer::Active;
use crate::{Options, StoreError};

/// What [`SegStore::open`](crate::SegStore::open) found, and what it did about it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Recovery {
    /// The segments the store holds.
    pub segments: u64,
    /// The frames that verify, in all segments, later copies of an object included.
    pub frames: u64,
    /// The objects indexed.
    pub objects: u64,
    /// The frames this version can't read: compressed, or of a type it doesn't know.
    pub foreign: u64,
    /// The bytes cut from a torn tail of the last segment.
    pub torn: u64,
    /// The damaged ranges left in place, in order.
    pub damaged: Vec<Damage>,
    /// The last segment, removed because its creation didn't finish.
    pub removed: Option<u64>,
    /// The segment that takes the next appends; `None` if the next put starts a new one.
    pub active: Option<u64>,
    /// The entries of the directory that are not segments, left alone.
    pub other_entries: u64,
}

/// A damaged range of a segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Damage {
    /// The segment's number.
    pub segment: u64,
    /// Where the range starts.
    pub offset: u64,
    /// Its length.
    pub len: u64,
}

/// What recovery hands to the store.
pub(crate) struct Recovered<E: Env> {
    pub(crate) state: State<E>,
    pub(crate) active: Option<Active<E>>,
    pub(crate) next_number: Option<u64>,
    pub(crate) report: Recovery,
}

/// What reading a segment found.
struct Read<F> {
    file: F,
    len: u64,
    /// Whether its header is the one its name calls for.
    header_ok: bool,
    /// The scan of what follows the header, offsets counted from the segment's start.
    scan: Scan,
}

/// How a store is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// For writing: recovery repairs what it finds, and makes durable what it indexes.
    Writing,
    /// For reading only: recovery writes nothing and syncs nothing. A torn tail is left in
    /// place, as damage, and a last segment whose creation did not finish is left out: the
    /// next open for writing repairs both. What it indexes need not be durable, as a store
    /// open for reading answers no put that could rely on it.
    Reading,
}

/// Opens the store in `dir`: see the [module documentation](self).
pub(crate) async fn recover<E: Env>(
    env: &E,
    dir: &Path,
    options: &Options,
    mode: Mode,
) -> Result<Recovered<E>, StoreError> {
    let mut recovering = Recovering {
        env,
        dir: dir.to_path_buf(),
        options,
        mode,
        state: State::new(),
        report: Recovery::default(),
        active: None,
    };

    if mode == Mode::Writing {
        let fs = env.fs().clone();
        let at = recovering.dir.clone();
        env.blocking(move || make_dir(&fs, &at)).await?;
    }

    let mut numbers = recovering.list().await?;
    if let Some(&last) = numbers.last()
        && recovering.remove_if_unfinished(last).await?
    {
        let unfinished = numbers.pop();
        if mode == Mode::Writing {
            recovering.report.removed = unfinished;
        }
    }
    for (i, &number) in numbers.iter().enumerate() {
        recovering.segment(number, i + 1 == numbers.len()).await?;
    }

    // Makes durable the removal above, and the entries of segments that an earlier run
    // created but may have stopped before syncing.
    if mode == Mode::Writing {
        let fs = env.fs().clone();
        let at = recovering.dir.clone();
        env.blocking(move || fs.sync_dir(&at)).await?;
    }

    let Recovering {
        state,
        mut report,
        active,
        ..
    } = recovering;
    report.segments = state.segments.len() as u64;
    report.objects = state.objects.len() as u64;
    let next_number = match numbers.last() {
        Some(last) => last.checked_add(1),
        None => Some(1),
    };
    Ok(Recovered {
        state,
        active,
        next_number,
        report,
    })
}

/// Recovery under way.
struct Recovering<'a, E: Env> {
    env: &'a E,
    dir: PathBuf,
    options: &'a Options,
    mode: Mode,
    state: State<E>,
    report: Recovery,
    active: Option<Active<E>>,
}

impl<E: Env> Recovering<'_, E> {
    /// The numbers of the segments in the directory, in order. Counts the other entries.
    async fn list(&mut self) -> io::Result<Vec<u64>> {
        let fs = self.env.fs().clone();
        let dir = self.dir.clone();
        let entries = self.env.blocking(move || fs.read_dir(&dir)).await?;
        let mut numbers = Vec::new();
        for entry in entries {
            match segment::parse_file_name(&entry.name) {
                Some(number) if entry.kind == EntryKind::File => numbers.push(number),
                _ => self.report.other_entries += 1,
            }
        }
        // The names sort as the numbers already; this only states it.
        numbers.sort_unstable();
        Ok(numbers)
    }

    /// Removes the segment `number` if its creation didn't finish: it holds no frame. Open
    /// for reading, only says whether it did not.
    async fn remove_if_unfinished(&self, number: u64) -> io::Result<bool> {
        let fs = self.env.fs().clone();
        let path = self.dir.join(segment::file_name(number));
        let writing = self.mode == Mode::Writing;
        self.env
            .blocking(move || {
                let unfinished = unfinished(&fs.open(&path, &OpenOptions::read_only())?)?;
                if unfinished && writing {
                    fs.remove_file(&path)?;
                }
                Ok(unfinished)
            })
            .await
    }

    /// Recovers the segment `number`, the last one if `last`.
    async fn segment(&mut self, number: u64, last: bool) -> io::Result<()> {
        let fs = self.env.fs().clone();
        let path = self.dir.join(segment::file_name(number));
        let writing = self.mode == Mode::Writing;
        let Read {
            file,
            mut len,
            header_ok,
            scan,
        } = self
            .env
            .blocking(move || read_segment(&fs, &path, number, last && writing))
            .await?;
        let file = Arc::new(file);
        // Frames beyond this offset are cut away, not indexed.
        let mut keep = len;
        let mut damaged = scan.damaged.clone();
        if !header_ok {
            // The header itself is damaged: report it with any damage that follows it.
            let header_end = len.min(HEADER_LEN as u64);
            match damaged.first_mut() {
                Some(first) if first.start == header_end => first.start = 0,
                _ => damaged.insert(0, 0..header_end),
            }
        }

        if last && !writing {
            // Left as it is: the frames before a torn tail count, and the tail is damage.
            if let Tail::Cut(at) | Tail::CutAtFirstDamage(at) =
                Tail::of(header_ok, &scan, len, &damaged, self.options)
            {
                keep = at;
            }
        } else if last {
            let tail = Tail::of(header_ok, &scan, len, &damaged, self.options);
            if let Tail::Cut(at) | Tail::CutAtFirstDamage(at) = tail {
                let cutting = file.clone();
                self.env.blocking(move || cutting.set_len(at)).await?;
                self.report.torn += len - at;
                damaged.clear();
                keep = at;
                len = at;
            }
            // After a process restart, the segment may hold writes that were never synced:
            // make durable everything that will be indexed, before anyone relies on it.
            let syncing = file.clone();
            self.env.blocking(move || syncing.sync_data()).await?;
            if tail != Tail::Seal {
                self.report.active = Some(number);
                self.active = Some(Active {
                    number,
                    file: file.clone(),
                    len,
                });
            }
        }

        for found in scan.objects.iter().take_while(|found| found.end() <= keep) {
            self.report.frames += 1;
            let location = Location {
                segment: number,
                offset: found.offset,
                len: found.len,
            };
            self.state.index(found.id, location);
        }
        for found in scan.foreign.iter().take_while(|found| found.end() <= keep) {
            self.report.foreign += 1;
            self.state.foreign.insert(found.id);
        }
        self.report
            .damaged
            .extend(damaged.into_iter().map(|range| Damage {
                segment: number,
                offset: range.start,
                len: range.end - range.start,
            }));
        self.state.bytes += len;
        self.state.segments.insert(number, file);
        Ok(())
    }
}

/// What becomes of the last segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tail {
    /// It scanned clean to its end: it takes the next appends.
    Clean,
    /// It ends with damage that nothing verifies after: a torn tail, cut at this offset.
    Cut(u64),
    /// The broken variant that cuts at the first damage, whatever follows it.
    CutAtFirstDamage(u64),
    /// Its header is damaged, or frames that verify follow damage: it is sealed as it is,
    /// and the next put starts a new segment.
    Seal,
}

impl Tail {
    /// The fate of the last segment, from its scan, its length and its damaged ranges.
    fn of(
        header_ok: bool,
        scan: &Scan,
        len: u64,
        damaged: &[std::ops::Range<u64>],
        options: &Options,
    ) -> Self {
        let Some(first) = damaged.first() else {
            return Self::Clean;
        };
        if !header_ok {
            return Self::Seal;
        }
        if planted!(options, CutAtFirstDamage) {
            return Self::CutAtFirstDamage(first.start);
        }
        let frames_end = scan.end_of_frames().max(HEADER_LEN as u64);
        if damaged.len() == 1 && first.start >= frames_end && first.end == len {
            Self::Cut(frames_end)
        } else {
            Self::Seal
        }
    }
}

/// Whether a segment's creation didn't finish: it is shorter than its header, or its
/// header and everything after it are zeros. A file with any other byte is never taken
/// for one: it is kept, and its damage reported.
fn unfinished<F: File>(file: &F) -> io::Result<bool> {
    let len = file.len()?;
    if len < HEADER_LEN as u64 {
        return Ok(true);
    }
    let mut header = [0; HEADER_LEN];
    file.read_exact_at(&mut header, 0)?;
    if header != [0; HEADER_LEN] {
        return Ok(false);
    }
    Ok(read_all(file, len)?.iter().all(|&b| b == 0))
}

/// The first `len` bytes of `file`.
fn read_all<F: File>(file: &F, len: u64) -> io::Result<Vec<u8>> {
    let len = usize::try_from(len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            "a segment larger than this machine's address space",
        )
    })?;
    let mut bytes = vec![0; len];
    file.read_exact_at(&mut bytes, 0)?;
    Ok(bytes)
}

/// Opens the segment at `path`, for writing too if `appended` (the last segment of a store
/// opened for writing), reads it and scans it.
fn read_segment<F: Fs>(
    fs: &F,
    path: &Path,
    number: u64,
    appended: bool,
) -> io::Result<Read<F::File>> {
    let options = if appended {
        OpenOptions::read_write()
    } else {
        OpenOptions::read_only()
    };
    let file = fs.open(path, &options)?;
    let len = file.len()?;
    let bytes = read_all(&file, len)?;
    let header_ok = bytes.get(..HEADER_LEN) == Some(&segment::header(number)[..]);
    let body = HEADER_LEN.min(bytes.len());
    let mut scan = scan(&bytes[body..]);
    let shift = body as u64;
    for found in scan.objects.iter_mut().chain(&mut scan.foreign) {
        found.offset += shift;
    }
    for range in &mut scan.damaged {
        *range = range.start + shift..range.end + shift;
    }
    Ok(Read {
        file,
        len,
        header_ok,
        scan,
    })
}

/// Creates `dir` if it is missing, and makes its entry durable in its parent, along with
/// the entries of the parents it had to create.
///
/// A relative `dir` whose parent is the working directory can't have its own entry made
/// durable: give stores an absolute path.
fn make_dir<F: Fs>(fs: &F, dir: &Path) -> io::Result<()> {
    let missing = |path: &Path| matches!(fs.open(path, &OpenOptions::read_only()), Err(e) if e.kind() == io::ErrorKind::NotFound);
    let mut created: Vec<PathBuf> = Vec::new();
    for path in dir.ancestors() {
        if path.as_os_str().is_empty() || !missing(path) {
            break;
        }
        created.push(path.to_path_buf());
    }
    fs.create_dir_all(dir)?;
    // The store's own entry, whoever created it, and those of the directories made here.
    let mut entries = vec![dir.to_path_buf()];
    entries.extend(created.into_iter().filter(|path| path != dir));
    for path in entries {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs.sync_dir(parent)?;
        }
    }
    Ok(())
}
