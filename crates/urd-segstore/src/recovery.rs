//! Opening a store: what its directory holds, and what can be trusted of it.
//!
//! See the crate documentation for the rules. In short: the index is trusted up to its mark
//! if the segments agree with it, and what follows the mark is scanned; only frames that
//! verify are indexed; a torn tail of the last segment is cut; anything else that is
//! damaged is left as it is, and reported. After a store that defers its syncs, a range
//! that does not verify followed by frames that do may be a write that was never synced:
//! the same rules keep it safe, and it is no failure.

use std::collections::BTreeMap;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use urd_env::{EntryKind, Env, File, FileOf, Fs, OpenOptions};
use urd_types::frame::{self as frames, MAGIC};

use crate::index::{Disagreement, Known, Last, Rebuild, State as IndexState};
use crate::indexer;
use crate::scan::{Scan, scan};
use crate::segment::{self, HEADER_LEN};
use crate::state::{Item, Location, Mark, Prior, State, Taken};
use crate::writer::{self, Active};
use crate::{Options, StoreError};

/// What [`SegStore::open`](crate::SegStore::open) found, and what it did about it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Recovery {
    /// The segments the store holds.
    pub segments: u64,
    /// The frames that verify in what the opening scanned, later copies of an object
    /// included.
    pub frames: u64,
    /// The objects indexed: those the index held before its mark, and those the scan
    /// found.
    pub objects: u64,
    /// The frames this version can't read, in what the opening scanned: compressed, or of a
    /// type it doesn't know.
    pub foreign: u64,
    /// The bytes cut from a torn tail of the last segment.
    pub torn: u64,
    /// The damaged ranges left in place, in order, in what the opening scanned.
    pub damaged: Vec<Damage>,
    /// The last segment, removed because its creation didn't finish.
    pub removed: Option<u64>,
    /// The segment that takes the next appends; `None` if the next put starts a new one.
    pub active: Option<u64>,
    /// The entries of the directory that are not segments, left alone.
    pub other_entries: u64,
    /// The bytes of segments the opening read and scanned, headers left out.
    pub scanned: u64,
    /// What the opening made of the index.
    pub index: IndexOpen,
}

/// What an opening made of the index (see [`Options::with_index`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum IndexOpen {
    /// The store has no index: every segment was scanned, as at every opening.
    #[default]
    Unindexed,
    /// The index was trusted up to its mark, and the segments scanned from there.
    FromMark {
        /// The mark's segment: `0` if the index held nothing.
        segment: u64,
        /// The mark's offset in it.
        offset: u64,
    },
    /// The index could not be trusted, for this reason: every segment was scanned. A store
    /// open for writing writes the index again, a store open for reading leaves it.
    Rebuild(Rebuild),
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
    pub(crate) writer: writer::Start<E>,
    /// Where the indexer starts, if the store writes an index.
    pub(crate) indexer: Option<indexer::Start>,
    pub(crate) report: Recovery,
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

/// A segment, open.
struct Opened<F> {
    number: u64,
    file: Arc<F>,
    len: u64,
}

/// What reading the part of a segment after `from` found.
struct Read {
    /// Whether its header is the one its name calls for.
    header_ok: bool,
    /// Where the scan began.
    from: u64,
    /// The scan of what follows `from`, offsets counted from the segment's start.
    scan: Scan,
}

/// Opens the store in `dir`: see the [module documentation](self).
pub(crate) async fn recover<E: Env>(
    env: &E,
    dir: &Path,
    options: &Options,
    mode: Mode,
) -> Result<Recovered<E>, StoreError> {
    let writing = mode == Mode::Writing;
    let known = match &options.index {
        None => None,
        Some(index) => Some(index.read().await),
    };
    if writing {
        // A store whose index has a state was opened before, and its directory's entry made
        // durable then.
        let opened_before = matches!(known, Some(Ok(_)));
        let fs = env.fs().clone();
        let at = dir.to_path_buf();
        env.blocking(move || make_dir_unless_made(&fs, &at, opened_before))
            .await?;
    }

    let mut recovering = Recovering {
        env,
        dir: dir.to_path_buf(),
        options,
        mode,
        state: State::new(),
        report: Recovery::default(),
    };
    let mut numbers = recovering.list().await?;
    if let Some(&last) = numbers.last()
        && recovering.remove_if_unfinished(last).await?
    {
        let unfinished = numbers.pop();
        if writing {
            recovering.report.removed = unfinished;
        }
    }

    // Opens every segment, and checks that they agree with the index.
    let fs = env.fs().clone();
    let at = dir.to_path_buf();
    let listed = numbers.clone();
    let checked = known.clone().and_then(Result::ok);
    let lengths = !planted!(options, TrustShorterSegment);
    let (opened, agreement) = env
        .blocking(move || {
            let opened = open_segments(&fs, &at, &listed, writing)?;
            let agreement = match &checked {
                Some(known) => agree(known, &opened, lengths)?,
                None => Ok(()),
            };
            Ok::<_, io::Error>((opened, agreement))
        })
        .await?;
    let trust = match known {
        None => Trust::unindexed(),
        Some(Err(why)) => Trust::rebuild(why),
        Some(Ok(known)) => match agreement {
            Ok(()) => Trust::from_mark(known.state),
            Err(why) => Trust::rebuild(Rebuild::Disagrees(why)),
        },
    };
    let pending = writing && options.index.is_some();
    let tail = recovering.segments(opened, &trust, pending).await?;
    fail_on_damage(options, tail.as_ref(), &recovering.report)?;

    // Makes durable the removal above, and the entries of segments that an earlier run
    // created but may have stopped before syncing. A store whose segments are all indexed
    // already, or started durably before the index held a frame, has nothing of the kind;
    // nor does one that holds no segment.
    let mark = trust.trusted;
    let durable = mark.segment.max(trust.written.segment);
    let past_the_mark = numbers.last().is_some_and(|&last| last > durable);
    let untrusted = !trust.trusting && !numbers.is_empty();
    let need_dir_sync = untrusted || recovering.report.removed.is_some() || past_the_mark;
    if writing && need_dir_sync {
        let fs = env.fs().clone();
        let at = recovering.dir.clone();
        env.blocking(move || fs.sync_dir(&at)).await?;
    }

    let Recovering {
        state, mut report, ..
    } = recovering;
    report.segments = state.segments.len() as u64;
    report.objects = state.object_count();
    let next_number = match numbers.last() {
        Some(last) => last.checked_add(1),
        None => Some(1),
    };
    let (active, sealed) = match tail {
        Some((number, Fate::Active(active))) => {
            report.active = Some(number);
            (Some(active), None)
        }
        Some((number, Fate::Sealed { len })) => (None, Some((number, len))),
        _ => (None, None),
    };
    let indexer = pending.then(|| indexer::Start {
        written: trust.written,
        rebuild: !trust.trusting,
        sealed: sealed.map(|(number, _)| number),
    });
    Ok(Recovered {
        state,
        writer: writer::Start {
            active,
            next_number,
            sealed,
        },
        indexer,
        report,
    })
}

/// The deliberate bug that fails an opening whose last segment was sealed for a damaged
/// range, which may be a write that was never synced: always `Ok` without it.
fn fail_on_damage<E: Env>(
    options: &Options,
    tail: Option<&(u64, Fate<E>)>,
    report: &Recovery,
) -> Result<(), StoreError> {
    if planted!(options, FailOnDamage)
        && matches!(tail, Some((_, Fate::Sealed { .. })))
        && let Some(damage) = report.damaged.first()
    {
        return Err(StoreError::Corrupt {
            id: urd_types::Hash::from_bytes([0; 32]),
            segment: damage.segment,
            offset: damage.offset,
            why: crate::Corruption::OtherFrame,
        });
    }
    Ok(())
}

/// What an opening does with the index.
struct Trust {
    /// Whether the index is trusted up to its mark.
    trusting: bool,
    /// Its mark if it is trusted: the scan starts there.
    trusted: Mark,
    /// The state the indexer starts from.
    written: IndexState,
    /// Whether the mark's segment was sealed by damage.
    sealed: bool,
    report: IndexOpen,
}

impl Trust {
    fn unindexed() -> Self {
        Self {
            trusting: false,
            trusted: Mark::NONE,
            written: IndexState::EMPTY,
            sealed: false,
            report: IndexOpen::Unindexed,
        }
    }

    fn rebuild(why: Rebuild) -> Self {
        Self {
            report: IndexOpen::Rebuild(why),
            ..Self::unindexed()
        }
    }

    fn from_mark(state: IndexState) -> Self {
        let mark = state.mark();
        Self {
            trusting: true,
            trusted: mark,
            written: state,
            sealed: state.sealed,
            report: IndexOpen::FromMark {
                segment: mark.segment,
                offset: mark.offset,
            },
        }
    }
}

/// What became of a segment.
enum Fate<E: Env> {
    /// Before the mark: not scanned.
    Before,
    /// Scanned, and not the last.
    Scanned,
    /// The last segment, which takes the next appends.
    Active(Active<E>),
    /// The last segment, sealed by damage, or its header, open for writing.
    Sealed { len: u64 },
}

/// Recovery under way.
struct Recovering<'a, E: Env> {
    env: &'a E,
    dir: PathBuf,
    options: &'a Options,
    mode: Mode,
    state: State<E>,
    report: Recovery,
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

    /// Recovers the segments `opened`, as `trust` says: those the mark has passed are only
    /// kept open, the others scanned from the mark, or whole. Their frames wait for the
    /// index if `pending`. Gives the last segment's fate.
    async fn segments(
        &mut self,
        opened: Vec<Opened<FileOf<E>>>,
        trust: &Trust,
        pending: bool,
    ) -> io::Result<Option<(u64, Fate<E>)>> {
        self.state.trusted = trust.trusted;
        self.state.indexed = trust.written.objects;
        self.state.saved = trust.written.saved;
        self.report.index = trust.report.clone();
        let mark = trust.trusted;
        let mut tail = None;
        let count = opened.len();
        for (i, segment) in opened.into_iter().enumerate() {
            let last = i + 1 == count;
            self.state.bytes += segment.len;
            let from = match segment.number.cmp(&mark.segment) {
                std::cmp::Ordering::Less => None,
                std::cmp::Ordering::Equal => Some(mark.offset),
                std::cmp::Ordering::Greater => Some(HEADER_LEN as u64),
            };
            let fate = match from {
                Some(from) => self.segment(&segment, from, last, trust, pending).await?,
                None => Fate::Before,
            };
            if last {
                tail = Some((segment.number, fate));
            }
            self.state.segments.insert(segment.number, segment.file);
        }
        Ok(tail)
    }

    /// Recovers the segment `opened` from the offset `from`, the last one if `last`; its
    /// frames wait for the index if `pending`.
    async fn segment(
        &mut self,
        opened: &Opened<FileOf<E>>,
        from: u64,
        last: bool,
        trust: &Trust,
        pending: bool,
    ) -> io::Result<Fate<E>> {
        let writing = self.mode == Mode::Writing;
        let number = opened.number;
        let reading = opened.file.clone();
        let mut len = opened.len;
        let Read {
            header_ok,
            from,
            scan,
        } = self
            .env
            .blocking(move || read_segment(&*reading, number, len, from, last))
            .await?;
        self.report.scanned += len.saturating_sub(from);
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
        // The mark's segment, last and sealed by damage before the mark, stays sealed.
        let sealed_before = trust.sealed && number == trust.trusted.segment;
        let tail = Tail::of(
            header_ok,
            &scan,
            len,
            &damaged,
            from,
            sealed_before,
            self.options,
        );

        let mut fate = Fate::Scanned;
        if last && !writing {
            // Left as it is: the frames before a torn tail count, and the tail is damage.
            if let Tail::Cut(at) | Tail::CutAtFirstDamage(at) = tail {
                keep = at;
            }
        } else if last {
            let file = opened.file.clone();
            let mut cut = false;
            if let Tail::Cut(at) | Tail::CutAtFirstDamage(at) = tail {
                let cutting = file.clone();
                self.env.blocking(move || cutting.set_len(at)).await?;
                self.report.torn += len - at;
                damaged.clear();
                keep = at;
                self.state.bytes -= len - at;
                len = at;
                cut = true;
            }
            // After a process restart, the segment may hold writes that were never synced:
            // make durable everything that will be indexed, before anyone relies on it. What
            // the index holds before its mark was durable when it was indexed, and so was
            // the header of a segment it says was started.
            let marked = number == trust.trusted.segment.max(trust.written.segment);
            let all_indexed = trust.trusting && marked && len == from;
            if cut || !all_indexed {
                let syncing = file.clone();
                self.env.blocking(move || syncing.sync_data()).await?;
            }
            fate = if tail == Tail::Seal {
                Fate::Sealed { len }
            } else {
                self.report.active = Some(number);
                Fate::Active(Active { number, file, len })
            };
        }

        let prior = if !trust.trusting || trust.trusted == Mark::NONE {
            Prior::Absent(Mark::NONE)
        } else {
            Prior::Unknown
        };
        self.take_in(number, &scan, keep, pending, prior);
        if pending && !last {
            self.state.pending.push_back(Item::End {
                segment: number,
                len,
            });
        }
        self.report
            .damaged
            .extend(damaged.into_iter().map(|range| Damage {
                segment: number,
                offset: range.start,
                len: range.end - range.start,
            }));
        Ok(fate)
    }

    /// Takes in the frames of `scan`, of the segment `number`, that end by `keep`, in the
    /// order of their offsets, objects and foreign ones together; they wait for the index
    /// if `pending`, as `prior` says of the index.
    fn take_in(&mut self, number: u64, scan: &Scan, keep: u64, pending: bool, prior: Prior) {
        let kept = |frames: &[crate::scan::Found], foreign: bool| {
            frames
                .iter()
                .take_while(|found| found.end() <= keep)
                .map(|found| (found.offset, foreign, *found))
                .collect::<Vec<_>>()
        };
        let mut found = kept(&scan.objects, false);
        found.extend(kept(&scan.foreign, true));
        found.sort_unstable_by_key(|&(offset, _, _)| offset);
        for (offset, foreign, frame) in found {
            if foreign {
                self.report.foreign += 1;
            } else {
                self.report.frames += 1;
            }
            let taken = Taken {
                id: frame.id,
                at: Location {
                    segment: number,
                    offset,
                    len: frame.len,
                },
                foreign,
                saved: if foreign { 0 } else { frame.saved() },
            };
            self.state.found(taken, pending, prior);
        }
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
    /// The fate of the last segment, from its scan from `from`, its length and its damaged
    /// ranges; sealed in any case if `sealed`, as damage before `from` sealed it.
    fn of(
        header_ok: bool,
        scan: &Scan,
        len: u64,
        damaged: &[Range<u64>],
        from: u64,
        sealed: bool,
        options: &Options,
    ) -> Self {
        if sealed {
            return Self::Seal;
        }
        let Some(first) = damaged.first() else {
            return Self::Clean;
        };
        if !header_ok {
            return Self::Seal;
        }
        if planted!(options, CutAtFirstDamage) {
            return Self::CutAtFirstDamage(first.start);
        }
        let frames_end = scan.end_of_frames().max(from).max(HEADER_LEN as u64);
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
    Ok(read_range(file, 0, len)?.iter().all(|&b| b == 0))
}

/// The bytes `from..to` of `file`.
fn read_range<F: File + ?Sized>(file: &F, from: u64, to: u64) -> io::Result<Vec<u8>> {
    let len = usize::try_from(to.saturating_sub(from)).map_err(|_| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            "a segment larger than this machine's address space",
        )
    })?;
    let mut bytes = vec![0; len];
    file.read_exact_at(&mut bytes, from)?;
    Ok(bytes)
}

/// Opens the segments `numbers` of `dir`, the last one for writing too if `writing`, and
/// gives each with its length.
fn open_segments<F: Fs>(
    fs: &F,
    dir: &Path,
    numbers: &[u64],
    writing: bool,
) -> io::Result<Vec<Opened<F::File>>> {
    let mut opened = Vec::with_capacity(numbers.len());
    for (i, &number) in numbers.iter().enumerate() {
        let options = if writing && i + 1 == numbers.len() {
            OpenOptions::read_write()
        } else {
            OpenOptions::read_only()
        };
        let file = fs.open(&dir.join(segment::file_name(number)), &options)?;
        let len = file.len()?;
        opened.push(Opened {
            number,
            file: Arc::new(file),
            len,
        });
    }
    Ok(opened)
}

/// Whether the segments `opened` agree with the index `known`: every segment the mark has
/// passed is there, as long as it was, with its last frame where the index says; the mark's
/// segment is there, at least as long as the mark, with the frame just before the mark.
/// Reads one frame header per segment, and fails only if the disk does. Without `lengths`,
/// the deliberate bug that trusts a segment cut shorter.
fn agree<F: File>(
    known: &Known,
    opened: &[Opened<F>],
    lengths: bool,
) -> io::Result<Result<(), Disagreement>> {
    let mark = known.state.mark();
    let by_number: BTreeMap<u64, &Opened<F>> = opened.iter().map(|o| (o.number, o)).collect();
    for segment in opened.iter().take_while(|o| o.number < mark.segment) {
        if !known.records.contains_key(&segment.number) {
            return Ok(Err(Disagreement::Unknown {
                segment: segment.number,
            }));
        }
    }
    for (&number, record) in known.records.range(..=mark.segment) {
        let Some(segment) = by_number.get(&number) else {
            return Ok(Err(Disagreement::Missing { segment: number }));
        };
        if !lengths {
            continue;
        }
        if segment.len != record.len {
            return Ok(Err(Disagreement::Length {
                segment: number,
                len: segment.len,
                indexed: record.len,
            }));
        }
        if let Some(last) = record.last
            && !holds_frame(&*segment.file, last)?
        {
            return Ok(Err(Disagreement::Frame {
                segment: number,
                offset: last.offset,
            }));
        }
    }
    if let Some(last) = known.state.last.filter(|_| mark != Mark::NONE) {
        let Some(segment) = by_number.get(&mark.segment) else {
            return Ok(Err(Disagreement::Missing {
                segment: mark.segment,
            }));
        };
        if !lengths {
            return Ok(Ok(()));
        }
        if segment.len < mark.offset {
            return Ok(Err(Disagreement::Length {
                segment: mark.segment,
                len: segment.len,
                indexed: mark.offset,
            }));
        }
        if !holds_frame(&*segment.file, last)? {
            return Ok(Err(Disagreement::Frame {
                segment: mark.segment,
                offset: last.offset,
            }));
        }
    }
    Ok(Ok(()))
}

/// Whether `file` holds, at the place of `last`, the header of a frame of `last`'s id and
/// length. Reads the header only: a frame may be 64 MiB, and damage inside it is found by
/// the get that reads it.
fn holds_frame<F: File + ?Sized>(file: &F, last: Last) -> io::Result<bool> {
    let mut header = [0; frames::HEADER_LEN];
    match file.read_exact_at(&mut header, last.offset) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
        Err(error) => return Err(error),
    }
    let mut stored = [0; 4];
    stored.copy_from_slice(&header[44..48]);
    let len =
        (frames::HEADER_LEN + frames::TRAILER_LEN) as u64 + u64::from(u32::from_le_bytes(stored));
    Ok(header[..4] == MAGIC && &header[4..36] == last.id.as_bytes() && len == last.len)
}

/// Reads the segment `number`, of `len` bytes, from `from`, and scans it; reads its header
/// too if it starts later and the segment is the `last`.
fn read_segment<F: File + ?Sized>(
    file: &F,
    number: u64,
    len: u64,
    from: u64,
    last: bool,
) -> io::Result<Read> {
    let expected = segment::header(number);
    let header_len = HEADER_LEN as u64;
    if from <= header_len {
        let bytes = read_range(file, 0, len)?;
        let header_ok = bytes.get(..HEADER_LEN) == Some(&expected[..]);
        let body = HEADER_LEN.min(bytes.len());
        let mut scan = scan(&bytes[body..]);
        shift(&mut scan, body as u64);
        return Ok(Read {
            header_ok,
            from: header_len.min(len),
            scan,
        });
    }
    let header_ok = if last {
        read_range(file, 0, header_len.min(len))? == expected
    } else {
        true
    };
    let from = from.min(len);
    let bytes = read_range(file, from, len)?;
    let mut scan = scan(&bytes);
    shift(&mut scan, from);
    Ok(Read {
        header_ok,
        from,
        scan,
    })
}

/// Moves the offsets of `scan` by `by`.
fn shift(scan: &mut Scan, by: u64) {
    for found in scan.objects.iter_mut().chain(&mut scan.foreign) {
        found.offset += by;
    }
    for range in &mut scan.damaged {
        *range = range.start + by..range.end + by;
    }
}

/// [`make_dir`], unless `made_before` says that an earlier opening made `dir` and its entry
/// durable, and `dir` is there.
fn make_dir_unless_made<F: Fs>(fs: &F, dir: &Path, made_before: bool) -> io::Result<()> {
    let there = fs
        .metadata(dir)
        .is_ok_and(|found| found.kind == EntryKind::Dir);
    if made_before && there {
        Ok(())
    } else {
        make_dir(fs, dir)
    }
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
