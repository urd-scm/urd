//! The reader of a stream.

use std::fmt;
use std::io::{self, BufRead, Read};

use super::{Command, DateFormat, PartError};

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
}

impl<R: BufRead> Reader<R> {
    /// A reader of the stream `input`.
    pub fn new(input: R) -> Self {
        Self { input }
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
        let _ = &mut self.input;
        Ok(None)
    }

    /// The data of the last command, if it has one that is not read to its end: a blob's,
    /// or a file's or a note's given inline. Reading it to its end, or calling
    /// [`DataReader::finish`], tells whether the optional line feed followed it.
    pub fn data(&mut self) -> Option<DataReader<'_, R>> {
        None
    }

    /// The date format of the stream so far: `raw` unless a `feature date-format` said
    /// otherwise.
    pub fn date_format(&self) -> DateFormat {
        DateFormat::Raw
    }

    /// The number of the line the reader is at, from 1.
    pub fn line(&self) -> u64 {
        1
    }

    /// The number of bytes the reader holds in buffers of its own: at most a line, whatever
    /// the stream (the input's buffer is the caller's).
    pub fn held(&self) -> usize {
        0
    }

    /// The input.
    pub fn into_inner(self) -> R {
        self.input
    }
}

/// The bytes of a data, read from the stream as the caller reads them. See [`Reader::data`].
#[derive(Debug)]
pub struct DataReader<'a, R> {
    reader: &'a mut Reader<R>,
}

impl<R: BufRead> DataReader<'_, R> {
    /// The number of bytes the data said it has, or `None` for a delimited data, whose
    /// length is known only at its end.
    pub fn count(&self) -> Option<u64> {
        None
    }

    /// Skips what is not read of the data, then tells whether the optional line feed
    /// followed it.
    ///
    /// # Errors
    ///
    /// A [`ReadError`] if the stream ends inside the data, or the input fails.
    pub fn finish(self) -> Result<bool, ReadError> {
        let _ = &self.reader;
        Ok(false)
    }
}

impl<R: BufRead> Read for DataReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let _ = buf;
        Ok(0)
    }
}

impl<R: BufRead> BufRead for DataReader<'_, R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        Ok(&[])
    }

    fn consume(&mut self, amount: usize) {
        let _ = amount;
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
            ReadErrorKind::LongLine => write!(f, "a line longer than {} bytes", super::MAX_LINE),
            ReadErrorKind::LongData => write!(
                f,
                "a message or a signature longer than {} bytes",
                super::MAX_HELD
            ),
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
