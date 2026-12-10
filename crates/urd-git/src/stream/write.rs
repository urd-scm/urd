//! The writer of a stream.

use std::fmt;
use std::io::{self, Read, Write};

use super::{
    Change, Command, Commit, CommitIsh, Data, DataRef, DateFormat, Ident, MAX_HELD, MAX_LINE, Mark,
    PartError, Text,
};
use crate::tree::EntryKind;

/// Writes commands as a stream that `git fast-import` reads. See the
/// [module documentation](super).
///
/// Each command is written whole with one call to the output: give it a buffered output
/// ([`io::BufWriter`]) when the commands are many and small.
///
/// ```
/// # use urd_git::stream::{Blob, Command, Mark, Writer};
/// let mut writer = Writer::new(Vec::new());
/// writer.command(&Command::Blob(Blob { mark: Mark::new(1), original_oid: None }))?;
/// writer.data(6, &mut &b"hello\n"[..])?;
/// writer.line_feed()?;
/// writer.command(&Command::Done)?;
/// assert_eq!(writer.finish()?, b"blob\nmark :1\ndata 6\nhello\n\ndone\n");
/// # Ok::<(), urd_git::stream::WriteError>(())
/// ```
#[derive(Debug)]
pub struct Writer<W> {
    output: W,
    /// The bytes of the command being written.
    buffer: Vec<u8>,
    /// What a data's bytes are copied through, made at the first data.
    copy: Vec<u8>,
    state: State,
    date_format: DateFormat,
    /// Whether a command other than a `feature` or an `option` was written.
    started: bool,
    /// Whether the stream declared `feature done`.
    done_required: bool,
}

/// Where the writer is, between commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Where a command may come.
    Top,
    /// In a commit, where a file command may come.
    InCommit,
    /// Where the data of the last command is due; then in a commit or not.
    Due {
        /// Whether the command was a file command of a commit.
        in_commit: bool,
    },
    /// Right after a data, where its optional line feed may come.
    DataEnded {
        /// Whether the data was a file's of a commit.
        in_commit: bool,
    },
    /// After `done`.
    Ended,
}

impl State {
    /// Where the writer is after a data, and the line feed after it if there is one.
    fn after_data(in_commit: bool) -> Self {
        if in_commit { Self::InCommit } else { Self::Top }
    }
}

/// The size of the buffer a data is copied through.
const COPY: usize = 64 << 10;

impl<W: Write> Writer<W> {
    /// A writer of a stream to `output`.
    pub fn new(output: W) -> Self {
        Self {
            output,
            buffer: Vec::new(),
            copy: Vec::new(),
            state: State::Top,
            date_format: DateFormat::Raw,
            started: false,
            done_required: false,
        }
    }

    /// Writes a command. After a [`Command::Blob`], or a file or a note given inline, its
    /// data is written next, with [`data`](Self::data).
    ///
    /// # Errors
    ///
    /// A [`WriteError`] if the command can't come here (it is not written then), or the
    /// output fails.
    pub fn command(&mut self, command: &Command) -> Result<(), WriteError> {
        // A command refused leaves the writer as it was.
        let in_commit = match self.state {
            State::Due { .. } => return Err(WriteError::DataDue),
            State::Ended => return Err(WriteError::AfterDone),
            State::DataEnded { in_commit } => in_commit,
            State::Top => false,
            State::InCommit => true,
        };
        let preamble = matches!(command, Command::Feature(_) | Command::Option(_));
        if preamble && self.started {
            return Err(WriteError::LateFeature);
        }
        self.buffer.clear();
        let next = self.encode(command, in_commit)?;
        self.output.write_all(&self.buffer)?;
        self.started |= !preamble;
        self.state = next;
        if let Command::Feature(feature) = command {
            if let Some(format) = feature.date_format() {
                self.date_format = format;
            }
            if feature.name() == b"done" && feature.argument().is_none() {
                self.done_required = true;
            }
        }
        Ok(())
    }

    /// Writes the data of the last command: `count` bytes read from `data`. The optional line
    /// feed after it may follow, with [`line_feed`](Self::line_feed).
    ///
    /// # Errors
    ///
    /// [`WriteError::NoData`] if the last command has no data to come,
    /// [`WriteError::ShortData`] if `data` ends before `count` bytes, and the errors of the
    /// input and the output.
    pub fn data(&mut self, count: u64, data: &mut impl Read) -> Result<(), WriteError> {
        let State::Due { in_commit } = self.state else {
            return Err(WriteError::NoData);
        };
        self.buffer.clear();
        self.buffer.extend_from_slice(b"data ");
        number(&mut self.buffer, count);
        self.buffer.push(b'\n');
        self.output.write_all(&self.buffer)?;
        if self.copy.is_empty() {
            self.copy = vec![0; COPY];
        }
        let mut left = count;
        while left > 0 {
            let want = usize::try_from(left).map_or(COPY, |left| left.min(COPY));
            let n = match data.read(&mut self.copy[..want]) {
                Ok(0) => {
                    return Err(WriteError::ShortData {
                        said: count,
                        given: count - left,
                    });
                }
                Ok(n) => n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(WriteError::Io(error)),
            };
            self.output.write_all(&self.copy[..n])?;
            left -= n as u64;
        }
        self.state = State::DataEnded { in_commit };
        Ok(())
    }

    /// Writes the optional line feed after the data just written. It is not part of the
    /// data, and the reader tells whether it was there
    /// ([`DataReader::finish`](super::DataReader::finish)): what is read after the data, as
    /// a copy from a reader to this writer needs.
    ///
    /// # Errors
    ///
    /// [`WriteError::NoLineFeed`] if the last thing written is not a data, and the errors of
    /// the output.
    pub fn line_feed(&mut self) -> Result<(), WriteError> {
        let State::DataEnded { in_commit } = self.state else {
            return Err(WriteError::NoLineFeed);
        };
        self.output.write_all(b"\n")?;
        self.state = State::after_data(in_commit);
        Ok(())
    }

    /// The date format of the stream so far.
    pub fn date_format(&self) -> DateFormat {
        self.date_format
    }

    /// Ends the stream, flushes the output and gives it back.
    ///
    /// # Errors
    ///
    /// [`WriteError::DataDue`] if the data of the last command is not written,
    /// [`WriteError::NoDone`] if the stream declared `feature done` and `done` was not
    /// written, and the errors of the output.
    pub fn finish(mut self) -> Result<W, WriteError> {
        if matches!(self.state, State::Due { .. }) {
            return Err(WriteError::DataDue);
        }
        if self.done_required && self.state != State::Ended {
            return Err(WriteError::NoDone);
        }
        self.output.flush()?;
        Ok(self.output)
    }

    /// Puts the bytes of `command` in the buffer, and gives the state after it. The writer is
    /// in a commit or not.
    fn encode(&mut self, command: &Command, in_commit: bool) -> Result<State, WriteError> {
        let format = self.date_format;
        let out = &mut self.buffer;
        match command {
            Command::Blob(blob) => {
                line(out, &[b"blob"])?;
                optional_mark(out, blob.mark)?;
                optional_original_oid(out, blob.original_oid.as_ref())?;
                Ok(State::Due { in_commit: false })
            }
            Command::Commit(commit) => {
                commit_header(out, commit, format)?;
                Ok(State::InCommit)
            }
            Command::Change(change) => {
                if !in_commit {
                    return Err(WriteError::NoCommit);
                }
                Ok(if file_command(out, change)? {
                    State::Due { in_commit: true }
                } else {
                    State::InCommit
                })
            }
            Command::Tag(tag) => {
                line(out, &[b"tag ", tag.name.as_bytes()])?;
                optional_mark(out, tag.mark)?;
                commit_ish_line(out, b"from ", &tag.from)?;
                optional_original_oid(out, tag.original_oid.as_ref())?;
                if let Some(tagger) = &tag.tagger {
                    ident(out, b"tagger", tagger, format)?;
                }
                held(out, &tag.message)?;
                Ok(State::Top)
            }
            Command::Reset(reset) => {
                line(out, &[b"reset ", reset.branch.as_bytes()])?;
                if let Some(from) = &reset.from {
                    commit_ish_line(out, b"from ", from)?;
                }
                Ok(State::Top)
            }
            Command::Alias(alias) => {
                line(out, &[b"alias"])?;
                let start = out.len();
                out.extend_from_slice(b"mark ");
                mark(out, alias.mark);
                end_line(out, start)?;
                commit_ish_line(out, b"to ", &alias.to)?;
                // Git drops the line after `to`, whatever it is: it must be this empty one.
                out.push(b'\n');
                Ok(State::Top)
            }
            Command::Checkpoint => {
                line(out, &[b"checkpoint"])?;
                Ok(State::Top)
            }
            Command::Progress(text) => {
                line(out, &[b"progress ", text.as_bytes()])?;
                Ok(State::Top)
            }
            Command::Done => {
                line(out, &[b"done"])?;
                Ok(State::Ended)
            }
            Command::Feature(feature) => {
                let start = out.len();
                out.extend_from_slice(b"feature ");
                out.extend_from_slice(feature.name());
                if let Some(argument) = feature.argument() {
                    out.push(b'=');
                    out.extend_from_slice(argument);
                }
                end_line(out, start)?;
                Ok(State::Top)
            }
            Command::Option(option) => {
                line(out, &[b"option ", option.as_bytes()])?;
                Ok(State::Top)
            }
        }
    }
}

/// A commit, to its `merge` lines, its dates in the date format `format`.
fn commit_header(out: &mut Vec<u8>, commit: &Commit, format: DateFormat) -> Result<(), WriteError> {
    line(out, &[b"commit ", commit.branch.as_bytes()])?;
    optional_mark(out, commit.mark)?;
    optional_original_oid(out, commit.original_oid.as_ref())?;
    if let Some(author) = &commit.author {
        ident(out, b"author", author, format)?;
    }
    ident(out, b"committer", &commit.committer, format)?;
    for signature in &commit.signatures {
        let start = out.len();
        out.extend_from_slice(b"gpgsig ");
        out.extend_from_slice(signature.algorithm.name().as_bytes());
        if let Some(format) = signature.format {
            out.push(b' ');
            out.extend_from_slice(format.name().as_bytes());
        }
        end_line(out, start)?;
        held(out, &signature.data)?;
    }
    if let Some(encoding) = &commit.encoding {
        line(out, &[b"encoding ", encoding.as_bytes()])?;
    }
    held(out, &commit.message)?;
    if let Some(from) = &commit.from {
        commit_ish_line(out, b"from ", from)?;
    }
    for merge in &commit.merges {
        commit_ish_line(out, b"merge ", merge)?;
    }
    Ok(())
}

/// Ends the line that starts at `start` in `out` with its line feed, if the reader takes a
/// line that long.
fn end_line(out: &mut Vec<u8>, start: usize) -> Result<(), WriteError> {
    if out.len() - start > MAX_LINE {
        return Err(WriteError::LongLine);
    }
    out.push(b'\n');
    Ok(())
}

/// A line of these pieces.
fn line(out: &mut Vec<u8>, pieces: &[&[u8]]) -> Result<(), WriteError> {
    let start = out.len();
    for piece in pieces {
        out.extend_from_slice(piece);
    }
    end_line(out, start)
}

/// A number in decimal digits.
fn number(out: &mut Vec<u8>, mut value: u64) {
    let mut digits = [0; 20];
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + u8::try_from(value % 10).unwrap_or(0);
        value /= 10;
        if value == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[at..]);
}

/// A mark: `:` and its number.
fn mark(out: &mut Vec<u8>, mark: Mark) {
    out.push(b':');
    number(out, mark.get());
}

fn optional_mark(out: &mut Vec<u8>, value: Option<Mark>) -> Result<(), WriteError> {
    if let Some(value) = value {
        let start = out.len();
        out.extend_from_slice(b"mark ");
        mark(out, value);
        end_line(out, start)?;
    }
    Ok(())
}

fn optional_original_oid(out: &mut Vec<u8>, value: Option<&Text>) -> Result<(), WriteError> {
    if let Some(value) = value {
        line(out, &[b"original-oid ", value.as_bytes()])?;
    }
    Ok(())
}

/// A person's line: the command, a space and the name if there is one, then the email and
/// the date, which must be of the stream's date format.
fn ident(
    out: &mut Vec<u8>,
    command: &[u8],
    person: &Ident,
    format: DateFormat,
) -> Result<(), WriteError> {
    format.check(person.date()).map_err(WriteError::Date)?;
    let start = out.len();
    out.extend_from_slice(command);
    if let Some(name) = person.name() {
        out.push(b' ');
        out.extend_from_slice(name);
    }
    out.extend_from_slice(b" <");
    out.extend_from_slice(person.email());
    out.extend_from_slice(b"> ");
    out.extend_from_slice(person.date());
    end_line(out, start)
}

/// A data held whole: `data <count>`, its bytes, and the optional line feed.
fn held(out: &mut Vec<u8>, data: &Data) -> Result<(), WriteError> {
    if data.bytes.len() > MAX_HELD {
        return Err(WriteError::LongData);
    }
    out.extend_from_slice(b"data ");
    number(out, data.bytes.len() as u64);
    out.push(b'\n');
    out.extend_from_slice(&data.bytes);
    if data.line_feed {
        out.push(b'\n');
    }
    Ok(())
}

/// A line of `command` then a commit-ish.
fn commit_ish_line(out: &mut Vec<u8>, command: &[u8], value: &CommitIsh) -> Result<(), WriteError> {
    let start = out.len();
    out.extend_from_slice(command);
    commit_ish(out, value);
    end_line(out, start)
}

fn commit_ish(out: &mut Vec<u8>, value: &CommitIsh) {
    match value {
        CommitIsh::Mark(value) => mark(out, *value),
        CommitIsh::Id(id) => hex(out, id.as_bytes()),
        CommitIsh::Revision(revision) => out.extend_from_slice(revision.as_bytes()),
    }
}

/// Bytes as lower-case hexadecimal digits.
fn hex(out: &mut Vec<u8>, bytes: &[u8]) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    for &byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)]);
        out.push(DIGITS[usize::from(byte & 0xf)]);
    }
}

fn data_ref(out: &mut Vec<u8>, value: DataRef) {
    match value {
        DataRef::Mark(value) => mark(out, value),
        DataRef::Id(id) => hex(out, id.as_bytes()),
        DataRef::Inline => out.extend_from_slice(b"inline"),
    }
}

/// The mode git writes for a kind of entry, in six octal digits.
fn mode(kind: EntryKind) -> &'static [u8] {
    match kind {
        EntryKind::File => b"100644",
        EntryKind::Executable => b"100755",
        EntryKind::Symlink => b"120000",
        EntryKind::Gitlink => b"160000",
        EntryKind::Directory => b"040000",
    }
}

/// A file command; whether its data follows.
fn file_command(out: &mut Vec<u8>, change: &Change) -> Result<bool, WriteError> {
    let start = out.len();
    let inline = match change {
        Change::Modify(modify) => {
            out.extend_from_slice(b"M ");
            out.extend_from_slice(mode(modify.mode()));
            out.push(b' ');
            data_ref(out, modify.data());
            out.push(b' ');
            path(out, modify.path().as_bytes());
            modify.data() == DataRef::Inline
        }
        Change::Delete(target) => {
            out.extend_from_slice(b"D ");
            path(out, target.as_bytes());
            false
        }
        Change::Copy {
            source,
            destination,
        }
        | Change::Rename {
            source,
            destination,
        } => {
            out.extend_from_slice(if matches!(change, Change::Copy { .. }) {
                b"C "
            } else {
                b"R "
            });
            path(out, source.as_bytes());
            out.push(b' ');
            path(out, destination.as_bytes());
            false
        }
        Change::DeleteAll => {
            out.extend_from_slice(b"deleteall");
            false
        }
        Change::Note { data, commit } => {
            out.extend_from_slice(b"N ");
            data_ref(out, *data);
            out.push(b' ');
            commit_ish(out, commit);
            *data == DataRef::Inline
        }
    };
    end_line(out, start)?;
    Ok(inline)
}

/// Whether git quotes a path for this byte, and escapes it: control bytes, `"`, `\`, and
/// bytes from 127 on.
fn needs_escape(byte: u8) -> bool {
    byte < 0x20 || byte == b'"' || byte == b'\\' || byte >= 0x7f
}

/// A path as git writes it: in C-style quotes where a byte needs an escape (with git's
/// escapes, and three octal digits for the others), in plain quotes where it holds a
/// space, and as it is otherwise.
fn path(out: &mut Vec<u8>, path: &[u8]) {
    let escape = path.iter().any(|&b| needs_escape(b));
    if !escape && !path.contains(&b' ') {
        out.extend_from_slice(path);
        return;
    }
    out.push(b'"');
    for &byte in path {
        let letter = match byte {
            0x07 => b'a',
            0x08 => b'b',
            b'\t' => b't',
            b'\n' => b'n',
            0x0b => b'v',
            0x0c => b'f',
            b'\r' => b'r',
            b'"' | b'\\' => byte,
            _ if needs_escape(byte) => {
                out.extend_from_slice(&[
                    b'\\',
                    b'0' + (byte >> 6),
                    b'0' + (byte >> 3 & 7),
                    b'0' + (byte & 7),
                ]);
                continue;
            }
            _ => {
                out.push(byte);
                continue;
            }
        };
        out.extend_from_slice(&[b'\\', letter]);
    }
    out.push(b'"');
}

/// Why a command or a data can't be written.
#[derive(Debug)]
#[non_exhaustive]
pub enum WriteError {
    /// The output, or the input of a data, failed.
    Io(io::Error),
    /// A command, or the end, came where the data of the last command was due.
    DataDue,
    /// A data came where no command asked for one.
    NoData,
    /// A line feed came where no data ends.
    NoLineFeed,
    /// The input of a data ended before the bytes said.
    ShortData {
        /// The number of bytes said.
        said: u64,
        /// The number of bytes the input gave.
        given: u64,
    },
    /// A file command came outside a commit.
    NoCommit,
    /// A `feature` or an `option` came after another command, which git refuses.
    LateFeature,
    /// A command came after `done`.
    AfterDone,
    /// A date is not of the stream's date format.
    Date(PartError),
    /// A line would be longer than the reader takes ([`MAX_LINE`](super::MAX_LINE)).
    LongLine,
    /// A message or a signature is longer than the reader takes
    /// ([`MAX_HELD`](super::MAX_HELD)).
    LongData,
    /// The stream declared `feature done`, and ended without `done`.
    NoDone,
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::DataDue => f.write_str("the data of the last command is due"),
            Self::NoData => f.write_str("no command asks for a data"),
            Self::NoLineFeed => f.write_str("a line feed where no data ends"),
            Self::ShortData { said, given } => {
                write!(f, "a data of {said} bytes was said, {given} were given")
            }
            Self::NoCommit => f.write_str("a file command outside a commit"),
            Self::LateFeature => {
                f.write_str("`feature` and `option` must come before any other command")
            }
            Self::AfterDone => f.write_str("a command after `done`"),
            Self::Date(error) => write!(f, "not a date of the stream's format: {error}"),
            Self::LongLine => write!(f, "a line longer than {MAX_LINE} bytes"),
            Self::LongData => write!(f, "a message or a signature longer than {MAX_HELD} bytes"),
            Self::NoDone => f.write_str("the stream declared `feature done` and has no `done`"),
        }
    }
}

impl std::error::Error for WriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Date(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for WriteError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
