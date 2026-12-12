//! The reading of the stream: its commands in order, read on the blocking threads in chunks,
//! with the contents they carry read whole; the features and options checked here, before
//! anything after them is read.

use std::io::{self, BufRead, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::mpsc::Sender;
use tokio::time::Instant;
use urd_env::Env;
use urd_git::stream::{
    Alias, Change, Command, Commit, DateFormat, Feature, Mark, ReadError, Reader, Reset, Tag, Text,
};
use urd_types::id::ContentId;

use super::shared::{Gauge, Shared};
use super::{Problem, Refusal, Stop};

/// The most bytes of contents a chunk of the stream holds, but for a content larger alone.
const CHUNK_BYTES: u64 = 16 << 20;

/// The most commands a chunk holds.
const CHUNK_COMMANDS: usize = 4096;

/// The contents of a file or a blob: its bytes as read, then the content they were stored
/// as.
#[derive(Debug)]
pub(super) enum Contents {
    Bytes(Vec<u8>),
    Stored { id: ContentId, size: u64 },
}

/// A command read, with the line it starts at.
#[derive(Debug)]
pub(super) enum Parsed {
    /// A `blob`.
    Blob {
        line: u64,
        mark: Option<Mark>,
        contents: Contents,
    },
    /// The header of a `commit`: its file commands follow, then [`Parsed::CommitEnd`].
    Commit { line: u64, commit: Box<Commit> },
    /// A file command of the commit before it: `M` (with its contents, if inline), `D`,
    /// `C`, `R`, `deleteall`, `N`.
    Change {
        line: u64,
        change: Change,
        contents: Option<Contents>,
    },
    /// The end of a commit's file commands.
    CommitEnd,
    /// A `tag`.
    Tag { line: u64, tag: Box<Tag> },
    /// A `reset`.
    Reset { line: u64, reset: Reset },
    /// An `alias`.
    Alias { line: u64, alias: Alias },
    /// The end of the stream: `done`, or its end where `done` is not asked for.
    End,
}

impl Parsed {
    /// The contents it carries, if it carries any.
    pub(super) fn contents(&mut self) -> Option<&mut Contents> {
        match self {
            Self::Blob { contents, .. }
            | Self::Change {
                contents: Some(contents),
                ..
            } => Some(contents),
            _ => None,
        }
    }
}

/// What the caller honours of what a stream may ask for: the files of marks it reads and
/// writes, whose own the stream's `feature import-marks` and `export-marks` stand for.
#[derive(Clone, Copy, Debug)]
pub(super) struct Honoured {
    pub(super) import_marks: bool,
    pub(super) export_marks: bool,
}

/// An input whose bytes taken are counted, in a count the parser holds too: the reader
/// gives its input back only whole.
#[derive(Debug)]
pub(super) struct Counted<R> {
    inner: R,
    taken: Arc<AtomicU64>,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.taken.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

impl<R: BufRead> BufRead for Counted<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.inner.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        self.taken.fetch_add(amount as u64, Ordering::Relaxed);
        self.inner.consume(amount);
    }
}

/// The reader of a stream, between two chunks.
#[derive(Debug)]
pub(super) struct Parser<R> {
    reader: Reader<Counted<R>>,
    honoured: Honoured,
    /// Whether the commands read last are a commit's.
    in_commit: bool,
    /// Whether an option asks for `done`, as `feature done` does.
    done_asked: bool,
    /// Whether the end was given.
    ended: bool,
    /// The bytes of the stream taken.
    taken: Arc<AtomicU64>,
    /// The bytes of the stream taken, when last counted.
    counted: u64,
}

/// A chunk of commands read, and what reading it took.
pub(super) struct Chunk {
    pub(super) items: Vec<Parsed>,
    commands: u64,
    bytes: u64,
    contents: u64,
}

impl<R: BufRead> Parser<R> {
    pub(super) fn new(input: R, honoured: Honoured) -> Self {
        let taken = Arc::new(AtomicU64::new(0));
        Self {
            reader: Reader::new(Counted {
                inner: input,
                taken: Arc::clone(&taken),
            }),
            honoured,
            in_commit: false,
            done_asked: false,
            ended: false,
            taken,
            counted: 0,
        }
    }

    /// The line the last command started at.
    fn line(&self) -> u64 {
        self.reader.command_line().unwrap_or(1)
    }

    /// A refusal of the command `command` read last.
    fn refused(&self, command: &'static str, problem: Problem) -> Refusal {
        Refusal {
            line: self.line(),
            command: Some(command),
            problem,
        }
    }

    /// Reads the next chunk of commands: up to [`CHUNK_COMMANDS`], or [`CHUNK_BYTES`] of
    /// contents, or the end.
    ///
    /// # Errors
    ///
    /// A [`Refusal`] of what can't be read, or of a feature or an option not honoured.
    pub(super) fn chunk(&mut self) -> Result<Chunk, Refusal> {
        let mut items = Vec::new();
        let mut bytes = 0;
        let mut commands = 0;
        while !self.ended && items.len() < CHUNK_COMMANDS && bytes < CHUNK_BYTES {
            let command = self.reader.next_command().map_err(read_error)?;
            commands += 1;
            let Some(command) = command else {
                if self.done_asked {
                    return Err(Refusal {
                        line: self.reader.line(),
                        command: None,
                        problem: Problem::CutShort,
                    });
                }
                self.end_commit(&mut items);
                items.push(Parsed::End);
                self.ended = true;
                break;
            };
            if !matches!(command, Command::Change(_)) {
                self.end_commit(&mut items);
            }
            let line = self.line();
            match command {
                Command::Blob(blob) => {
                    let contents = self.contents("blob")?;
                    bytes += contents.len() as u64;
                    items.push(Parsed::Blob {
                        line,
                        mark: blob.mark,
                        contents: Contents::Bytes(contents),
                    });
                }
                Command::Commit(commit) => {
                    self.in_commit = true;
                    items.push(Parsed::Commit { line, commit });
                }
                Command::Change(change) => {
                    let (name, inline) = match &change {
                        Change::Modify(modify) => {
                            ("M", modify.data() == urd_git::stream::DataRef::Inline)
                        }
                        Change::Delete(_) => ("D", false),
                        Change::Copy { .. } => ("C", false),
                        Change::Rename { .. } => ("R", false),
                        Change::DeleteAll => ("deleteall", false),
                        Change::Note { .. } => return Err(self.refused("N", Problem::Notes)),
                    };
                    let contents = if inline {
                        let contents = self.contents(name)?;
                        bytes += contents.len() as u64;
                        Some(Contents::Bytes(contents))
                    } else {
                        None
                    };
                    items.push(Parsed::Change {
                        line,
                        change,
                        contents,
                    });
                }
                Command::Tag(tag) => items.push(Parsed::Tag { line, tag }),
                Command::Reset(reset) => items.push(Parsed::Reset { line, reset }),
                Command::Alias(alias) => items.push(Parsed::Alias { line, alias }),
                Command::Done => {
                    items.push(Parsed::End);
                    self.ended = true;
                }
                Command::Feature(feature) => self.feature(&feature)?,
                Command::Option(option) => self.option(&option)?,
                // What git does with these changes nothing in a repository of Urd.
                Command::Checkpoint | Command::Progress(_) => {}
            }
        }
        let taken = self.taken.load(Ordering::Relaxed);
        let read = taken - self.counted;
        self.counted = taken;
        let contents = items
            .iter()
            .filter(|item| {
                matches!(
                    item,
                    Parsed::Blob { .. }
                        | Parsed::Change {
                            contents: Some(_),
                            ..
                        }
                )
            })
            .count() as u64;
        Ok(Chunk {
            items,
            commands,
            bytes: read,
            contents,
        })
    }

    /// Ends the commit whose file commands were read last, if one was.
    fn end_commit(&mut self, items: &mut Vec<Parsed>) {
        if self.in_commit {
            items.push(Parsed::CommitEnd);
            self.in_commit = false;
        }
    }

    /// The contents of the data the command `command` read last left, read whole.
    fn contents(&mut self, command: &'static str) -> Result<Vec<u8>, Refusal> {
        let limit = urd_engine::MAX_CALL_BYTES;
        let line = self.line();
        let Some(mut data) = self.reader.data() else {
            return Ok(Vec::new());
        };
        if let Some(count) = data.count()
            && count > limit
        {
            return Err(Refusal {
                line,
                command: Some(command),
                problem: Problem::TooLarge { size: count },
            });
        }
        let mut bytes = Vec::with_capacity(
            data.count()
                .and_then(|count| usize::try_from(count).ok())
                .unwrap_or(0),
        );
        (&mut data)
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| io_refusal(error, line))?;
        if bytes.len() as u64 > limit {
            return Err(Refusal {
                line,
                command: Some(command),
                problem: Problem::TooLarge {
                    size: bytes.len() as u64,
                },
            });
        }
        data.finish().map_err(read_error)?;
        Ok(bytes)
    }

    /// Takes the feature `feature`, or refuses it.
    fn feature(&mut self, feature: &Feature) -> Result<(), Refusal> {
        let honoured = match (feature.name(), feature.argument()) {
            (b"done" | b"alias", None) => true,
            (b"date-format", Some(_)) => matches!(
                feature.date_format(),
                Some(DateFormat::Raw | DateFormat::RawPermissive)
            ),
            (b"import-marks" | b"import-marks-if-exists", Some(_)) => self.honoured.import_marks,
            (b"export-marks", Some(_)) => self.honoured.export_marks,
            _ => false,
        };
        if honoured {
            return Ok(());
        }
        let mut text = feature.name().to_vec();
        if let Some(argument) = feature.argument() {
            text.push(b'=');
            text.extend_from_slice(argument);
        }
        Err(self.refused("feature", Problem::Feature(text)))
    }

    /// Takes the option `option`, or refuses it: an option of git that changes only git's
    /// output or how it packs is taken and changes nothing; `done` asks for `done`, as the
    /// feature does; an option for another system is skipped, as git skips it.
    fn option(&mut self, option: &Text) -> Result<(), Refusal> {
        let text = option.as_bytes();
        let Some(git) = text.strip_prefix(b"git ") else {
            return Ok(());
        };
        let name = git.split(|&b| b == b'=').next().unwrap_or_default();
        match (name, git.contains(&b'=')) {
            (b"quiet" | b"stats", false) => Ok(()),
            (b"done", false) => {
                self.done_asked = true;
                Ok(())
            }
            (b"max-pack-size" | b"big-file-threshold" | b"depth" | b"active-branches", true) => {
                Ok(())
            }
            _ => Err(self.refused("option", Problem::Option(text.to_vec()))),
        }
    }
}

/// The refusal of what can't be read.
fn read_error(error: ReadError) -> Refusal {
    Refusal {
        line: error.line(),
        command: None,
        problem: Problem::Read(error),
    }
}

/// The refusal of a data that failed as it was read, at `line`: the reader gives its
/// errors, those of the input included, inside an `io::Error`.
fn io_refusal(error: io::Error, line: u64) -> Refusal {
    type Inner = dyn std::error::Error + Send + Sync;
    let problem = if error.get_ref().is_some_and(Inner::is::<ReadError>) {
        match error.into_inner().map(Inner::downcast::<ReadError>) {
            Some(Ok(error)) => return read_error(*error),
            _ => Problem::Input(io::Error::other("the stream failed")),
        }
    } else {
        Problem::Input(error)
    };
    Refusal {
        line,
        command: None,
        problem,
    }
}

/// Reads the stream in chunks on `env`'s blocking threads, and gives each on to `out`.
pub(super) async fn parsing<E: Env, R: BufRead + Send + 'static>(
    env: E,
    parser: Parser<R>,
    out: Sender<Vec<Parsed>>,
    shared: Arc<Shared>,
) -> Result<(), Stop> {
    let mut parser = Some(parser);
    loop {
        let Some(mut taken) = parser.take() else {
            return Ok(());
        };
        let start = Instant::now();
        let (back, chunk) = env
            .blocking(move || {
                let chunk = taken.chunk();
                (taken, chunk)
            })
            .await;
        let chunk = chunk?;
        let held: u64 = chunk
            .items
            .iter()
            .map(|item| match item {
                Parsed::Blob {
                    contents: Contents::Bytes(bytes),
                    ..
                }
                | Parsed::Change {
                    contents: Some(Contents::Bytes(bytes)),
                    ..
                } => bytes.len() as u64,
                _ => 0,
            })
            .sum();
        shared.read(chunk.bytes);
        shared.hold(Gauge::ContentBytes, held);
        let (commands, bytes) = (chunk.commands, chunk.bytes);
        shared.stages(|stages| stages.read.add(start.elapsed(), commands, bytes));
        shared.report_with(|report| report.contents += chunk.contents);
        let ended = back.ended;
        out.send(chunk.items).await.map_err(|_| Stop::Aborted)?;
        if ended {
            return Ok(());
        }
        parser = Some(back);
    }
}
