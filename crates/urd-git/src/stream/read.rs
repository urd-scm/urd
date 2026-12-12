//! The reader of a stream.

use std::fmt;
use std::io::{self, BufRead, Read};

use super::parts::{check_text, digits, is_full_id};
use super::{
    Alias, Blob, Change, Command, Commit, CommitIsh, Data, DataRef, DateFormat, Feature,
    HashAlgorithm, Ident, MAX_HELD, MAX_LINE, Mark, Modify, PartError, Path, RefName, Reset,
    Revision, Signature, SignatureFormat, Tag, Text,
};
use crate::oid::Oid;
use crate::tree::EntryKind;

/// Reads the commands of a stream, one at a time. See the [module documentation](super).
///
/// ```
/// # use urd_git::stream::{Command, Reader};
/// # use std::io::Read as _;
/// let stream = b"blob\nmark :1\ndata 6\nhello\n\ndone\n";
/// let mut reader = Reader::new(&stream[..]);
/// let mut found = Vec::new();
/// while let Some(command) = reader.next_command()? {
///     if let Some(mut data) = reader.data() {
///         let mut bytes = Vec::new();
///         data.read_to_end(&mut bytes)?;
///         found.push(bytes);
///     }
///     if command == Command::Done {
///         found.push(b"done".to_vec());
///     }
/// }
/// assert_eq!(found, [&b"hello\n"[..], b"done"]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug)]
pub struct Reader<R> {
    input: R,
    /// The line being read, without its line feed; inside a delimited data, the start of a
    /// line of the data, held to see whether it is the delimiter.
    line: Vec<u8>,
    /// The number of the line in `line`, from 1.
    number: u64,
    /// The number of line feeds read so far.
    feeds: u64,
    /// Whether `line` was read ahead, and is the next line to take.
    ahead: bool,
    state: State,
    /// The data the last command left to read.
    data: Pending,
    /// The count it said, if it said one.
    count: Option<u64>,
    /// The delimiter of a delimited data.
    delimiter: Vec<u8>,
    date_format: DateFormat,
    /// Whether a line other than a `feature` or an `option` was read: they may no longer
    /// come.
    started: bool,
    /// Whether the stream declared `feature done`.
    done_required: bool,
    /// The line the last command given starts at.
    start: Option<u64>,
}

/// Where the reader is, between commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Where a command may come.
    Top,
    /// After a commit's header or one of its file commands, where another may come.
    InCommit,
    /// After `done`, or at the end of the stream.
    Ended,
}

/// The data the last command left to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    /// None.
    None,
    /// `data <count>`, with so many bytes left.
    Count {
        /// The bytes not read yet.
        left: u64,
    },
    /// `data <<<delimiter>`, at this step.
    Delimited(Step),
    /// Its bytes are read; the optional line feed after them is not looked at yet.
    Read,
}

/// Where a delimited data is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// At the start of a line.
    LineStart,
    /// The start of a line of the data is held in `line`, given from `at` on.
    Held {
        /// The first byte not given yet.
        at: usize,
    },
    /// Inside a line of the data, which goes on in the input to its line feed.
    Rest,
}

/// What a line is expected to be, in errors.
const A_MARK: &str = "a mark: `:` then a number from 1";
const A_DATA: &str = "`data`";
const A_COMMITTER: &str = "`committer`";
const A_FROM: &str = "`from`";
const A_QUOTED_PATH: &str = "a path quoted as git quotes it";
const A_SOURCE: &str = "a source path, then a space";

impl<R: BufRead> Reader<R> {
    /// A reader of the stream `input`.
    pub fn new(input: R) -> Self {
        Self {
            input,
            line: Vec::new(),
            number: 1,
            feeds: 0,
            ahead: false,
            state: State::Top,
            data: Pending::None,
            count: None,
            delimiter: Vec::new(),
            date_format: DateFormat::Raw,
            started: false,
            done_required: false,
            start: None,
        }
    }

    /// The next command, or `None` at the end of the stream or after `done`.
    ///
    /// A data that the last command left unread is skipped first.
    ///
    /// # Errors
    ///
    /// A [`ReadError`], with its line. After an error, what the reader gives is not
    /// specified.
    pub fn next_command(&mut self) -> Result<Option<Command>, ReadError> {
        if self.data != Pending::None {
            self.finish_data()?;
        }
        loop {
            if self.state == State::Ended {
                return Ok(None);
            }
            if !self.next_line()? {
                self.state = State::Ended;
                if self.done_required {
                    return Err(self.at_end(ReadErrorKind::NoDone));
                }
                return Ok(None);
            }
            if self.state == State::InCommit {
                if self.line.is_empty() {
                    // The line feed that may end a commit.
                    self.state = State::Top;
                    continue;
                }
                self.start = Some(self.number);
                if let Some(change) = self.change()? {
                    return Ok(Some(Command::Change(change)));
                }
                self.state = State::Top;
            }
            self.start = Some(self.number);
            return self.command().map(Some);
        }
    }

    /// The data of the last command, if it has one that is not finished: a blob's, or a
    /// file's or a note's given inline. Reading it to its end, or calling
    /// [`DataReader::finish`], tells whether the optional line feed followed it.
    pub fn data(&mut self) -> Option<DataReader<'_, R>> {
        (self.data != Pending::None).then_some(DataReader { reader: self })
    }

    /// The date format of the stream so far: `raw` unless a `feature date-format` said
    /// otherwise.
    pub fn date_format(&self) -> DateFormat {
        self.date_format
    }

    /// The number of the line the reader is at, from 1, counting the lines of data.
    pub fn line(&self) -> u64 {
        self.feeds + 1
    }

    /// The number of the line the last command given starts at, from 1, counting the lines
    /// of data; `None` before the first. A caller that refuses a command for what it means
    /// names this line: the reader has read past it, to the end of a commit's header or of
    /// a data.
    pub fn command_line(&self) -> Option<u64> {
        self.start
    }

    /// The number of bytes the reader holds in buffers of its own: at most a line, whatever
    /// the stream (the input's buffer is the caller's, and a message is given away).
    pub fn held(&self) -> usize {
        self.line.capacity() + self.delimiter.capacity()
    }

    /// The input.
    pub fn into_inner(self) -> R {
        self.input
    }

    // Errors.

    /// The error `kind` at the line being read.
    fn at_line(&self, kind: ReadErrorKind) -> ReadError {
        ReadError {
            line: self.number,
            kind,
        }
    }

    /// The error `kind` where the reader is: at the end of the stream, or inside a data.
    fn at_end(&self, kind: ReadErrorKind) -> ReadError {
        ReadError {
            line: self.feeds + 1,
            kind,
        }
    }

    /// The result of reading a part of the line being read, its error at that line.
    fn here<T>(&self, result: Result<T, ReadErrorKind>) -> Result<T, ReadError> {
        result.map_err(|kind| self.at_line(kind))
    }

    // Lines.

    /// Reads the next line into `line`; `false` at the end of the input, before any byte.
    fn read_line(&mut self) -> Result<bool, ReadError> {
        self.line.clear();
        self.number = self.feeds + 1;
        let read = (&mut self.input)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut self.line);
        let read = read.map_err(|error| self.at_line(ReadErrorKind::Io(error)))?;
        if read == 0 {
            return Ok(false);
        }
        if self.line.last() == Some(&b'\n') {
            self.line.pop();
            self.feeds += 1;
            return Ok(true);
        }
        Err(self.at_line(if self.line.len() > MAX_LINE {
            ReadErrorKind::LongLine
        } else {
            ReadErrorKind::End {
                expected: "the line feed that ends the line",
            }
        }))
    }

    /// The next line that is not a comment, read ahead or from the input; `false` at the
    /// end of the input.
    fn next_line(&mut self) -> Result<bool, ReadError> {
        if self.ahead {
            self.ahead = false;
            return Ok(true);
        }
        loop {
            if !self.read_line()? {
                return Ok(false);
            }
            // Git takes any line but these for the start of the commands, comments too.
            if !self.line.starts_with(b"feature ") && !self.line.starts_with(b"option ") {
                self.started = true;
            }
            if self.line.first() != Some(&b'#') {
                return Ok(true);
            }
        }
    }

    /// The next line that is not a comment, where `expected` comes: the stream may not end
    /// there.
    fn expect_line(&mut self, expected: &'static str) -> Result<(), ReadError> {
        if self.next_line()? {
            Ok(())
        } else {
            Err(self.at_end(ReadErrorKind::End { expected }))
        }
    }

    /// Fills the input's buffer, and gives its first byte, if there is one.
    fn peek(&mut self) -> Result<Option<u8>, ReadError> {
        loop {
            match self.input.fill_buf() {
                Ok(buffer) => return Ok(buffer.first().copied()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(self.at_end(ReadErrorKind::Io(error))),
            }
        }
    }

    /// Takes a line feed if it is the next byte: the optional one after a data or a
    /// command.
    fn optional_line_feed(&mut self) -> Result<bool, ReadError> {
        if self.peek()? == Some(b'\n') {
            self.input.consume(1);
            self.feeds += 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    // Commands.

    /// Reads the command whose first line is `line`.
    fn command(&mut self) -> Result<Command, ReadError> {
        let line = self.line.as_slice();
        if line == b"blob" {
            return self.blob();
        }
        if line == b"checkpoint" {
            self.optional_line_feed()?;
            return Ok(Command::Checkpoint);
        }
        if line == b"done" {
            self.state = State::Ended;
            return Ok(Command::Done);
        }
        if line == b"alias" {
            return self.alias();
        }
        if let Some(rest) = line.strip_prefix(b"commit ") {
            let branch = self.here(ref_name(rest))?;
            return self.commit(branch);
        }
        if let Some(rest) = line.strip_prefix(b"tag ") {
            let name = self.here(ref_name(rest))?;
            return self.tag(name);
        }
        if let Some(rest) = line.strip_prefix(b"reset ") {
            let branch = self.here(ref_name(rest))?;
            return self.reset(branch);
        }
        if let Some(rest) = line.strip_prefix(b"progress ") {
            let text = self.here(text(rest))?;
            self.optional_line_feed()?;
            return Ok(Command::Progress(text));
        }
        if let Some(rest) = line.strip_prefix(b"feature ") {
            if self.started {
                return Err(self.at_line(ReadErrorKind::LateFeature));
            }
            let feature = self.here(feature(rest))?;
            if let Some(format) = feature.date_format() {
                self.date_format = format;
            }
            if feature.name() == b"done" && feature.argument().is_none() {
                self.done_required = true;
            }
            return Ok(Command::Feature(feature));
        }
        if let Some(rest) = line.strip_prefix(b"option ") {
            if self.started {
                return Err(self.at_line(ReadErrorKind::LateFeature));
            }
            return Ok(Command::Option(self.here(text(rest))?));
        }
        if let Some(command) = question(line, &["get-mark", "cat-blob", "ls"]) {
            return Err(self.at_line(ReadErrorKind::Question { command }));
        }
        Err(self.at_line(ReadErrorKind::Expected {
            expected: "a command",
        }))
    }

    /// A `blob`, whose data is left for the caller.
    fn blob(&mut self) -> Result<Command, ReadError> {
        self.expect_line(A_DATA)?;
        let mark = self.optional_mark(A_DATA)?;
        let original_oid = self.optional_original_oid(A_DATA)?;
        self.start_data()?;
        Ok(Command::Blob(Blob { mark, original_oid }))
    }

    /// A `commit` on `branch`, to the end of its `merge` lines.
    fn commit(&mut self, branch: RefName) -> Result<Command, ReadError> {
        self.expect_line(A_COMMITTER)?;
        let mark = self.optional_mark(A_COMMITTER)?;
        let original_oid = self.optional_original_oid(A_COMMITTER)?;
        let author = match self.line.strip_prefix(b"author ") {
            Some(rest) => {
                let author = self.here(ident(rest, self.date_format))?;
                self.expect_line(A_COMMITTER)?;
                Some(author)
            }
            None => None,
        };
        let Some(rest) = self.line.strip_prefix(b"committer ") else {
            return Err(self.at_line(ReadErrorKind::Expected {
                expected: A_COMMITTER,
            }));
        };
        let committer = self.here(ident(rest, self.date_format))?;
        self.expect_line(A_DATA)?;
        let mut signatures = Vec::new();
        while let Some(rest) = self.line.strip_prefix(b"gpgsig ") {
            let (algorithm, format) = self.here(signature(rest))?;
            self.expect_line(A_DATA)?;
            let data = self.held_data()?;
            signatures.push(Signature {
                algorithm,
                format,
                data,
            });
            self.expect_line(A_DATA)?;
        }
        let encoding = match self.line.strip_prefix(b"encoding ") {
            Some(rest) => {
                let encoding = self.here(text(rest))?;
                self.expect_line(A_DATA)?;
                Some(encoding)
            }
            None => None,
        };
        let message = self.held_data()?;
        // The parents, then the file commands, which come as commands of their own. A
        // commit may end the stream.
        let mut from = None;
        let mut merges = Vec::new();
        let mut more = self.next_line()?;
        if more && let Some(rest) = self.line.strip_prefix(b"from ") {
            from = Some(self.here(commit_ish(rest))?);
            more = self.next_line()?;
        }
        while more && let Some(rest) = self.line.strip_prefix(b"merge ") {
            merges.push(self.here(commit_ish(rest))?);
            more = self.next_line()?;
        }
        self.ahead = more;
        self.state = State::InCommit;
        Ok(Command::Commit(Box::new(Commit {
            branch,
            mark,
            original_oid,
            author,
            committer,
            signatures,
            encoding,
            message,
            from,
            merges,
        })))
    }

    /// A file command of a commit, or `None` if `line` is not one. A file or a note given
    /// inline leaves its data for the caller.
    fn change(&mut self) -> Result<Option<Change>, ReadError> {
        let line = self.line.as_slice();
        let (change, inline) = if let Some(rest) = line.strip_prefix(b"M ") {
            let modify = self.here(modify(rest))?;
            let inline = modify.data() == DataRef::Inline;
            (Change::Modify(modify), inline)
        } else if let Some(rest) = line.strip_prefix(b"D ") {
            (Change::Delete(self.here(path_to_end(rest))?), false)
        } else if let Some(rest) = line.strip_prefix(b"C ") {
            let (source, destination) = self.here(two_paths(rest))?;
            (
                Change::Copy {
                    source,
                    destination,
                },
                false,
            )
        } else if let Some(rest) = line.strip_prefix(b"R ") {
            let (source, destination) = self.here(two_paths(rest))?;
            (
                Change::Rename {
                    source,
                    destination,
                },
                false,
            )
        } else if let Some(rest) = line.strip_prefix(b"N ") {
            let (data, commit) = self.here(note(rest))?;
            (Change::Note { data, commit }, data == DataRef::Inline)
        } else if line == b"deleteall" {
            (Change::DeleteAll, false)
        } else if let Some(command) = question(line, &["ls", "cat-blob"]) {
            return Err(self.at_line(ReadErrorKind::Question { command }));
        } else {
            return Ok(None);
        };
        if inline {
            self.expect_line(A_DATA)?;
            self.start_data()?;
        }
        Ok(Some(change))
    }

    /// A `tag` named `name`.
    fn tag(&mut self, name: RefName) -> Result<Command, ReadError> {
        self.expect_line(A_FROM)?;
        let mark = self.optional_mark(A_FROM)?;
        let Some(rest) = self.line.strip_prefix(b"from ") else {
            return Err(self.at_line(ReadErrorKind::Expected { expected: A_FROM }));
        };
        let from = self.here(commit_ish(rest))?;
        self.expect_line(A_DATA)?;
        let original_oid = self.optional_original_oid(A_DATA)?;
        let tagger = match self.line.strip_prefix(b"tagger ") {
            Some(rest) => {
                let tagger = self.here(ident(rest, self.date_format))?;
                self.expect_line(A_DATA)?;
                Some(tagger)
            }
            None => None,
        };
        let message = self.held_data()?;
        Ok(Command::Tag(Box::new(Tag {
            name,
            mark,
            from,
            original_oid,
            tagger,
            message,
        })))
    }

    /// A `reset` of `branch`, its `from` if it has one, and the optional empty line after.
    fn reset(&mut self, branch: RefName) -> Result<Command, ReadError> {
        let mut from = None;
        let mut more = self.next_line()?;
        if more && let Some(rest) = self.line.strip_prefix(b"from ") {
            from = Some(self.here(commit_ish(rest))?);
            more = self.next_line()?;
        }
        // An empty line ends the command; another is the next command.
        self.ahead = more && !self.line.is_empty();
        Ok(Command::Reset(Reset { branch, from }))
    }

    /// An `alias`: a mark, then what it names.
    fn alias(&mut self) -> Result<Command, ReadError> {
        // Git takes a line feed right after `alias`.
        self.optional_line_feed()?;
        self.expect_line("`mark`")?;
        let Some(rest) = self.line.strip_prefix(b"mark :") else {
            return Err(self.at_line(ReadErrorKind::Expected { expected: "`mark`" }));
        };
        let mark = self.here(mark_number(rest))?;
        self.expect_line("`to`")?;
        let Some(rest) = self.line.strip_prefix(b"to ") else {
            return Err(self.at_line(ReadErrorKind::Expected { expected: "`to`" }));
        };
        let to = self.here(commit_ish(rest))?;
        self.optional_line_feed()?;
        Ok(Command::Alias(Alias { mark, to }))
    }

    /// If `line` is a `mark`, reads it, then the next line, where `next` comes.
    fn optional_mark(&mut self, next: &'static str) -> Result<Option<Mark>, ReadError> {
        let Some(rest) = self.line.strip_prefix(b"mark :") else {
            return Ok(None);
        };
        let mark = self.here(mark_number(rest))?;
        self.expect_line(next)?;
        Ok(Some(mark))
    }

    /// If `line` is an `original-oid`, reads it, then the next line, where `next` comes.
    fn optional_original_oid(&mut self, next: &'static str) -> Result<Option<Text>, ReadError> {
        let Some(rest) = self.line.strip_prefix(b"original-oid ") else {
            return Ok(None);
        };
        let original_oid = self.here(text(rest))?;
        self.expect_line(next)?;
        Ok(Some(original_oid))
    }

    // Data.

    /// Reads the header of a data, the line being read, and leaves its bytes to read.
    fn start_data(&mut self) -> Result<(), ReadError> {
        if let Some(command) = question(&self.line, &["cat-blob"]) {
            return Err(self.at_line(ReadErrorKind::Question { command }));
        }
        let Some(rest) = self.line.strip_prefix(b"data ") else {
            return Err(self.at_line(ReadErrorKind::Expected { expected: A_DATA }));
        };
        if let Some(delimiter) = rest.strip_prefix(b"<<") {
            if check_text(delimiter).is_err() {
                return Err(self.at_line(ReadErrorKind::Expected {
                    expected: "a delimiter with no NUL",
                }));
            }
            self.delimiter.clear();
            self.delimiter.extend_from_slice(delimiter);
            self.count = None;
            self.data = Pending::Delimited(Step::LineStart);
            return Ok(());
        }
        let count = match digits(rest, 0) {
            Some((count, end)) if end > 0 && end == rest.len() => count,
            _ => {
                return Err(self.at_line(ReadErrorKind::Expected {
                    expected: "a count of bytes, in decimal digits",
                }));
            }
        };
        self.count = Some(count);
        self.data = Pending::Count { left: count };
        Ok(())
    }

    /// Reads a data whole, its header the line being read, and the optional line feed
    /// after it.
    fn held_data(&mut self) -> Result<Data, ReadError> {
        self.start_data()?;
        if self.count.is_some_and(|count| count > MAX_HELD as u64) {
            return Err(self.at_line(ReadErrorKind::LongData));
        }
        let mut bytes = Vec::new();
        loop {
            let chunk = self.data_fill()?;
            let n = chunk.len();
            if n == 0 {
                break;
            }
            let fits = bytes.len() + n <= MAX_HELD;
            if fits {
                bytes.extend_from_slice(chunk);
            }
            self.data_consume(n);
            if !fits {
                return Err(self.at_end(ReadErrorKind::LongData));
            }
        }
        let line_feed = self.finish_data()?;
        Ok(Data { bytes, line_feed })
    }

    /// Skips what is left of the data, then takes the optional line feed after it.
    fn finish_data(&mut self) -> Result<bool, ReadError> {
        loop {
            let n = self.data_fill()?.len();
            if n == 0 {
                break;
            }
            self.data_consume(n);
        }
        let line_feed = self.data == Pending::Read && self.optional_line_feed()?;
        self.data = Pending::None;
        Ok(line_feed)
    }

    /// Fills the input's buffer if it is empty, without keeping a borrow of it.
    fn fill(&mut self) -> Result<(), ReadError> {
        self.peek().map(|_| ())
    }

    /// The next bytes of the data, as many as are at hand; empty at its end.
    fn data_fill(&mut self) -> Result<&[u8], ReadError> {
        match self.data {
            Pending::None | Pending::Read => Ok(&[]),
            Pending::Count { left: 0 } => {
                self.data = Pending::Read;
                Ok(&[])
            }
            Pending::Count { left } => {
                let buffer = self.buffered("the rest of a data")?;
                let n = usize::try_from(left).map_or(buffer.len(), |left| left.min(buffer.len()));
                Ok(&buffer[..n])
            }
            Pending::Delimited(Step::LineStart) => self.data_line_start(),
            Pending::Delimited(Step::Held { at }) => Ok(&self.line[at..]),
            Pending::Delimited(Step::Rest) => {
                let buffer = self.buffered("the delimiter that ends a data")?;
                let n = buffer
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(buffer.len(), |at| at + 1);
                Ok(&buffer[..n])
            }
        }
    }

    /// The bytes in the input's buffer, filled if it was empty; the stream may not end
    /// there, where `expected` comes.
    fn buffered(&mut self, expected: &'static str) -> Result<&[u8], ReadError> {
        self.fill()?;
        // The errors are made before the buffer is borrowed: it is given back.
        let line = self.feeds + 1;
        let buffer = self.input.fill_buf().map_err(|error| ReadError {
            line,
            kind: ReadErrorKind::Io(error),
        })?;
        if buffer.is_empty() {
            return Err(ReadError {
                line,
                kind: ReadErrorKind::End { expected },
            });
        }
        Ok(buffer)
    }

    /// At the start of a line of a delimited data: reads as much of it as tells whether it
    /// is the delimiter. If it is, the data ends; else what was read is data, held.
    fn data_line_start(&mut self) -> Result<&[u8], ReadError> {
        self.line.clear();
        let limit = self.delimiter.len() as u64 + 1;
        let read = (&mut self.input)
            .take(limit)
            .read_until(b'\n', &mut self.line);
        read.map_err(|error| self.at_end(ReadErrorKind::Io(error)))?;
        let ends_line = self.line.last() == Some(&b'\n');
        if ends_line && self.line[..self.line.len() - 1] == self.delimiter[..] {
            self.feeds += 1;
            self.data = Pending::Read;
            return Ok(&[]);
        }
        if !ends_line && self.line.len() < self.delimiter.len() + 1 {
            // The stream ends inside the line.
            return Err(self.at_end(ReadErrorKind::End {
                expected: "the delimiter that ends a data",
            }));
        }
        self.data = Pending::Delimited(Step::Held { at: 0 });
        Ok(&self.line)
    }

    /// Takes `amount` bytes of the data, as given by [`data_fill`](Self::data_fill),
    /// counting the line feeds among them.
    fn data_consume(&mut self, amount: usize) {
        if amount == 0 {
            return;
        }
        match self.data {
            Pending::Count { left } => {
                // The bytes given are still in the input's buffer. A caller that takes more
                // than it was given takes no more than is left of the data.
                let Ok(buffer) = self.input.fill_buf() else {
                    return;
                };
                let amount = usize::try_from(left).map_or(amount, |left| left.min(amount));
                let amount = amount.min(buffer.len());
                self.feeds += count_feeds(&buffer[..amount]);
                self.input.consume(amount);
                let left = left - amount as u64;
                self.data = if left == 0 {
                    Pending::Read
                } else {
                    Pending::Count { left }
                };
            }
            Pending::Delimited(Step::Held { at }) => {
                let end = (at + amount).min(self.line.len());
                self.feeds += count_feeds(&self.line[at..end]);
                let at = end;
                self.data = Pending::Delimited(if at < self.line.len() {
                    Step::Held { at }
                } else if self.line.last() == Some(&b'\n') {
                    Step::LineStart
                } else {
                    Step::Rest
                });
            }
            Pending::Delimited(Step::Rest) => {
                let Ok(buffer) = self.input.fill_buf() else {
                    return;
                };
                // No more than the rest of the line, which was given.
                let line = buffer
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(buffer.len(), |at| at + 1);
                let amount = amount.min(line);
                let ends_line = buffer.get(amount.wrapping_sub(1)) == Some(&b'\n');
                self.input.consume(amount);
                if ends_line {
                    self.feeds += 1;
                    self.data = Pending::Delimited(Step::LineStart);
                }
            }
            Pending::None | Pending::Read | Pending::Delimited(Step::LineStart) => {}
        }
    }
}

/// The number of line feeds in `bytes`.
///
/// Every byte of a data passes here, so it looks at eight at a time: in a word, the bytes
/// that are a line feed become zeros, and a zero byte is the one whose low seven bits plus
/// `0x7f` do not carry into its high bit, and whose high bit is clear (no carry crosses
/// bytes). Their high bits, gathered, are summed by a multiplication.
fn count_feeds(bytes: &[u8]) -> u64 {
    const LOW: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    const FEEDS: u64 = 0x0a0a_0a0a_0a0a_0a0a;
    const ONES: u64 = 0x0101_0101_0101_0101;
    let (words, rest) = bytes.as_chunks::<8>();
    let mut count = 0;
    for &word in words {
        let word = u64::from_ne_bytes(word) ^ FEEDS;
        let zeros = !(((word & LOW) + LOW) | word) & !LOW;
        // One bit per zero byte, at the bottom of each byte; their sum in the top byte.
        count += ((zeros >> 7).wrapping_mul(ONES)) >> 56;
    }
    count + rest.iter().map(|&b| u64::from(b == b'\n')).sum::<u64>()
}

/// The bytes of a data, read from the stream as the caller reads them. See [`Reader::data`].
///
/// An error of the stream comes as an [`io::Error`] that holds the [`ReadError`]
/// ([`io::Error::get_ref`]).
#[derive(Debug)]
pub struct DataReader<'a, R> {
    reader: &'a mut Reader<R>,
}

impl<R: BufRead> DataReader<'_, R> {
    /// The number of bytes the data said it has, or `None` for a delimited data, whose
    /// length is known only at its end.
    pub fn count(&self) -> Option<u64> {
        self.reader.count
    }

    /// Skips what is not read of the data, then tells whether the optional line feed
    /// followed it.
    ///
    /// # Errors
    ///
    /// A [`ReadError`] if the stream ends inside the data, or the input fails.
    pub fn finish(self) -> Result<bool, ReadError> {
        self.reader.finish_data()
    }
}

impl<R: BufRead> Read for DataReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let chunk = self.reader.data_fill()?;
        let n = chunk.len().min(buf.len());
        buf[..n].copy_from_slice(&chunk[..n]);
        self.reader.data_consume(n);
        Ok(n)
    }
}

impl<R: BufRead> BufRead for DataReader<'_, R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        Ok(self.reader.data_fill()?)
    }

    fn consume(&mut self, amount: usize) {
        self.reader.data_consume(amount);
    }
}

// The parts of lines.

/// Whether `line` is one of the commands that ask git a question: their name and a space.
fn question(line: &[u8], commands: &[&'static str]) -> Option<&'static str> {
    commands.iter().copied().find(|command| {
        line.strip_prefix(command.as_bytes())
            .is_some_and(|rest| rest.first() == Some(&b' '))
    })
}

fn text(bytes: &[u8]) -> Result<Text, ReadErrorKind> {
    Text::new(bytes).map_err(ReadErrorKind::Part)
}

fn ref_name(bytes: &[u8]) -> Result<RefName, ReadErrorKind> {
    RefName::new(bytes).map_err(ReadErrorKind::Part)
}

fn feature(bytes: &[u8]) -> Result<Feature, ReadErrorKind> {
    let (name, argument) = match bytes.iter().position(|&b| b == b'=') {
        Some(at) => (&bytes[..at], Some(&bytes[at + 1..])),
        None => (bytes, None),
    };
    Feature::new(name, argument).map_err(ReadErrorKind::Part)
}

/// A mark's number, after its `:`: decimal digits to the end, from 1.
fn mark_number(bytes: &[u8]) -> Result<Mark, ReadErrorKind> {
    match digits(bytes, 0) {
        Some((number, end)) if end > 0 && end == bytes.len() => Mark::new(number),
        _ => None,
    }
    .ok_or(ReadErrorKind::Expected { expected: A_MARK })
}

/// A mark, a full id, or any other name of a commit, to the end of the line.
fn commit_ish(bytes: &[u8]) -> Result<CommitIsh, ReadErrorKind> {
    if let Some(number) = bytes.strip_prefix(b":") {
        return mark_number(number).map(CommitIsh::Mark);
    }
    if is_full_id(bytes) {
        return Oid::from_hex(bytes)
            .map(CommitIsh::Id)
            .map_err(|_| ReadErrorKind::Expected { expected: "an id" });
    }
    Revision::new(bytes)
        .map(CommitIsh::Revision)
        .map_err(ReadErrorKind::Part)
}

/// The algorithm and the format of a `gpgsig`, after its name.
fn signature(bytes: &[u8]) -> Result<(HashAlgorithm, Option<SignatureFormat>), ReadErrorKind> {
    let (algorithm, format) = match bytes.iter().position(|&b| b == b' ') {
        Some(at) => (&bytes[..at], Some(&bytes[at + 1..])),
        None => (bytes, None),
    };
    let algorithm = match algorithm {
        b"sha1" => HashAlgorithm::Sha1,
        b"sha256" => HashAlgorithm::Sha256,
        _ => {
            return Err(ReadErrorKind::Expected {
                expected: "a hash algorithm, `sha1` or `sha256`",
            });
        }
    };
    let format = match format {
        None => None,
        Some(b"openpgp") => Some(SignatureFormat::OpenPgp),
        Some(b"x509") => Some(SignatureFormat::X509),
        Some(b"ssh") => Some(SignatureFormat::Ssh),
        Some(b"unknown") => Some(SignatureFormat::Unknown),
        Some(_) => {
            return Err(ReadErrorKind::Expected {
                expected: "a format of signature: `openpgp`, `x509`, `ssh` or `unknown`",
            });
        }
    };
    Ok((algorithm, format))
}

/// A person, as git reads one: a name and a space, or none if the line starts with `<`;
/// then `<`, an email, `>`, a space, and the date to the end of the line.
fn ident(bytes: &[u8], format: DateFormat) -> Result<Ident, ReadErrorKind> {
    let part = ReadErrorKind::Part;
    let (name, rest) = if bytes.first() == Some(&b'<') {
        (None, bytes)
    } else {
        match bytes.iter().position(|&b| b == b'<' || b == b'>') {
            Some(lt) if bytes[lt] == b'<' && bytes[lt - 1] == b' ' => {
                (Some(&bytes[..lt - 1]), &bytes[lt..])
            }
            Some(at) => return Err(part(PartError::Name { at })),
            None => return Err(part(PartError::Email { at: bytes.len() })),
        }
    };
    // `rest` starts with `<`.
    let email = &rest[1..];
    let gt = match email.iter().position(|&b| b == b'<' || b == b'>') {
        Some(gt) if email[gt] == b'>' => gt,
        Some(at) => return Err(part(PartError::Email { at })),
        None => return Err(part(PartError::Email { at: email.len() })),
    };
    let Some(date) = email[gt + 1..].strip_prefix(b" ") else {
        return Err(part(PartError::Email { at: gt }));
    };
    Ident::new(name, &email[..gt], date, format).map_err(part)
}

/// An `M`'s mode, contents and path.
fn modify(bytes: &[u8]) -> Result<Modify, ReadErrorKind> {
    let (mode, rest) = mode(bytes).ok_or(ReadErrorKind::Expected {
        expected: "a mode git takes: 644, 755, 100644, 100755, 120000, 160000 or 040000",
    })?;
    let (data, rest) = data_ref(rest)?;
    let path = path_to_end(rest)?;
    Modify::new(mode, data, path).map_err(ReadErrorKind::Part)
}

/// An `N`'s contents and commit.
fn note(bytes: &[u8]) -> Result<(DataRef, CommitIsh), ReadErrorKind> {
    let (data, rest) = data_ref(bytes)?;
    Ok((data, commit_ish(rest)?))
}

/// A mode, as octal digits whose number git takes, and what follows its space.
fn mode(bytes: &[u8]) -> Option<(EntryKind, &[u8])> {
    let space = bytes.iter().position(|&b| b == b' ')?;
    let octal = &bytes[..space];
    if octal.is_empty() {
        return None;
    }
    let value = octal.iter().try_fold(0u32, |value, &digit| {
        if !(b'0'..=b'7').contains(&digit) {
            return None;
        }
        value.checked_mul(8)?.checked_add(u32::from(digit - b'0'))
    })?;
    let kind = match value {
        0o644 | 0o100_644 => EntryKind::File,
        0o755 | 0o100_755 => EntryKind::Executable,
        0o120_000 => EntryKind::Symlink,
        0o160_000 => EntryKind::Gitlink,
        0o040_000 => EntryKind::Directory,
        _ => return None,
    };
    Some((kind, &bytes[space + 1..]))
}

/// A mark, a full id or `inline`, and what follows its space.
fn data_ref(bytes: &[u8]) -> Result<(DataRef, &[u8]), ReadErrorKind> {
    let expected = ReadErrorKind::Expected {
        expected: "a mark, a full id or `inline`, then a space",
    };
    let Some(space) = bytes.iter().position(|&b| b == b' ') else {
        return Err(expected);
    };
    let (word, rest) = (&bytes[..space], &bytes[space + 1..]);
    if word == b"inline" {
        return Ok((DataRef::Inline, rest));
    }
    if let Some(number) = word.strip_prefix(b":") {
        return Ok((DataRef::Mark(mark_number(number)?), rest));
    }
    if is_full_id(word) {
        return Oid::from_hex(word)
            .map(|id| (DataRef::Id(id), rest))
            .map_err(|_| expected);
    }
    Err(expected)
}

/// A path to the end of the line: quoted, or its bytes as they are.
fn path_to_end(bytes: &[u8]) -> Result<Path, ReadErrorKind> {
    if bytes.first() != Some(&b'"') {
        return Path::new(bytes).map_err(ReadErrorKind::Part);
    }
    let (path, end) = unquote(bytes)?;
    if end != bytes.len() {
        return Err(ReadErrorKind::Expected {
            expected: "the end of the line after a quoted path",
        });
    }
    Path::new(path).map_err(ReadErrorKind::Part)
}

/// The source and the destination of a `C` or an `R`: the source quoted, or its bytes to a
/// space, then a space, then the destination to the end of the line.
fn two_paths(bytes: &[u8]) -> Result<(Path, Path), ReadErrorKind> {
    let expected = || ReadErrorKind::Expected { expected: A_SOURCE };
    let (source, end) = if bytes.first() == Some(&b'"') {
        unquote(bytes)?
    } else {
        let end = bytes.iter().position(|&b| b == b' ').ok_or_else(expected)?;
        (bytes[..end].to_vec(), end)
    };
    if bytes.get(end) != Some(&b' ') {
        return Err(expected());
    }
    let source = Path::new(source).map_err(ReadErrorKind::Part)?;
    Ok((source, path_to_end(&bytes[end + 1..])?))
}

/// The bytes of the path quoted in C style that `bytes` starts with, as git unquotes them,
/// and the offset after its closing quote.
fn unquote(bytes: &[u8]) -> Result<(Vec<u8>, usize), ReadErrorKind> {
    let wrong = || ReadErrorKind::Expected {
        expected: A_QUOTED_PATH,
    };
    let mut path = Vec::with_capacity(bytes.len());
    let mut at = 1;
    loop {
        let byte = *bytes.get(at).ok_or_else(wrong)?;
        at += 1;
        match byte {
            b'"' => return Ok((path, at)),
            0 => return Err(wrong()),
            b'\\' => {
                let escape = *bytes.get(at).ok_or_else(wrong)?;
                at += 1;
                path.push(match escape {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 0x0b,
                    b'f' => 0x0c,
                    b'r' => b'\r',
                    b'"' | b'\\' => escape,
                    // Three octal digits, the first at most 3.
                    b'0'..=b'3' => {
                        let octal = |at: usize| {
                            bytes
                                .get(at)
                                .filter(|digit| (b'0'..=b'7').contains(digit))
                                .map(|digit| digit - b'0')
                        };
                        let (Some(second), Some(third)) = (octal(at), octal(at + 1)) else {
                            return Err(wrong());
                        };
                        at += 2;
                        (escape - b'0') << 6 | second << 3 | third
                    }
                    _ => return Err(wrong()),
                });
            }
            _ => path.push(byte),
        }
    }
}

/// Why a stream can't be read: what is wrong, at a line.
#[derive(Debug)]
pub struct ReadError {
    line: u64,
    kind: ReadErrorKind,
}

impl ReadError {
    /// The number of the line, from 1: the line where the command goes wrong, or where the
    /// stream ends.
    pub fn line(&self) -> u64 {
        self.line
    }

    /// What is wrong.
    pub fn kind(&self) -> &ReadErrorKind {
        &self.kind
    }
}

/// What is wrong in a stream.
#[derive(Debug)]
#[non_exhaustive]
pub enum ReadErrorKind {
    /// The input failed.
    Io(io::Error),
    /// The stream ends inside a command, a line or a data, where `expected` should come.
    End {
        /// What should come.
        expected: &'static str,
    },
    /// The line is not what was expected there.
    Expected {
        /// What was expected.
        expected: &'static str,
    },
    /// A part of the line is wrong.
    Part(PartError),
    /// The command asks git a question (`get-mark`, `cat-blob`, `ls`), and a stream read from
    /// a file has no one to answer.
    Question {
        /// The command.
        command: &'static str,
    },
    /// A line longer than [`MAX_LINE`](super::MAX_LINE).
    LongLine,
    /// A message or a signature longer than [`MAX_HELD`](super::MAX_HELD).
    LongData,
    /// A `feature` or an `option` after another command (a comment counts), which git
    /// refuses.
    LateFeature,
    /// The stream declares `feature done`, and ends without `done`.
    NoDone,
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: ", self.line)?;
        match &self.kind {
            ReadErrorKind::Io(error) => write!(f, "{error}"),
            ReadErrorKind::End { expected } => {
                write!(f, "the stream ends where {expected} should come")
            }
            ReadErrorKind::Expected { expected } => write!(f, "expected {expected}"),
            ReadErrorKind::Part(error) => write!(f, "{error}"),
            ReadErrorKind::Question { command } => write!(
                f,
                "`{command}` asks git a question, and a stream read from a file has no one to \
                 answer"
            ),
            ReadErrorKind::LongLine => write!(f, "a line longer than {MAX_LINE} bytes"),
            ReadErrorKind::LongData => {
                write!(f, "a message or a signature longer than {MAX_HELD} bytes")
            }
            ReadErrorKind::LateFeature => {
                f.write_str("`feature` and `option` must come before any other command")
            }
            ReadErrorKind::NoDone => {
                f.write_str("the stream declares `feature done` and ends without `done`")
            }
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            ReadErrorKind::Io(error) => Some(error),
            ReadErrorKind::Part(error) => Some(error),
            _ => None,
        }
    }
}

/// An error of the stream met while reading a data through [`io::Read`]: an [`io::Error`]
/// that holds the [`ReadError`], of the kind of the input's error, or
/// [`UnexpectedEof`](io::ErrorKind::UnexpectedEof) where the stream ends, or
/// [`InvalidData`](io::ErrorKind::InvalidData).
impl From<ReadError> for io::Error {
    fn from(error: ReadError) -> Self {
        let kind = match &error.kind {
            ReadErrorKind::Io(error) => error.kind(),
            ReadErrorKind::End { .. } => io::ErrorKind::UnexpectedEof,
            _ => io::ErrorKind::InvalidData,
        };
        io::Error::new(kind, error)
    }
}

#[cfg(test)]
mod tests {
    use proptest::collection::vec;
    use proptest::prelude::*;

    use super::count_feeds;

    proptest! {
        /// The count eight bytes at a time is the count byte by byte, among bytes that are
        /// near a line feed in their bits, from any start in a word.
        #[test]
        fn line_feeds_are_counted_as_one_byte_at_a_time_would(
            bytes in vec(
                prop_oneof![
                    3 => prop::sample::select(vec![0x0a, 0x8a, 0x0b, 0x09, 0x00, 0xff, 0x7f, 0x80]),
                    1 => any::<u8>(),
                ],
                0..100,
            ),
            start in 0usize..8,
        ) {
            let bytes = &bytes[start.min(bytes.len())..];
            let expected: u64 = bytes.iter().map(|&b| u64::from(b == b'\n')).sum();
            prop_assert_eq!(count_feeds(bytes), expected);
        }
    }
}
