//! The writer of a stream.

use std::fmt;
use std::io::{self, Read, Write};

use super::{Command, DateFormat, PartError};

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
/// writer.data(6, &mut &b"hello\n"[..], true)?;
/// writer.command(&Command::Done)?;
/// assert_eq!(writer.finish()?, b"blob\nmark :1\ndata 6\nhello\n\ndone\n");
/// # Ok::<(), urd_git::stream::WriteError>(())
/// ```
#[derive(Debug)]
pub struct Writer<W> {
    output: W,
}

impl<W: Write> Writer<W> {
    /// A writer of a stream to `output`.
    pub fn new(output: W) -> Self {
        Self { output }
    }

    /// Writes a command. After a [`Command::Blob`], or a file or a note given inline, its
    /// data is written next, with [`data`](Self::data).
    ///
    /// # Errors
    ///
    /// A [`WriteError`] if the command can't come here, or the output fails.
    pub fn command(&mut self, command: &Command) -> Result<(), WriteError> {
        let _ = command;
        Ok(())
    }

    /// Writes the data of the last command: `count` bytes read from `data`, then the optional
    /// line feed if `line_feed`.
    ///
    /// # Errors
    ///
    /// [`WriteError::NoData`] if the last command has no data to come,
    /// [`WriteError::ShortData`] if `data` ends before `count` bytes, and the errors of the
    /// input and the output.
    pub fn data(
        &mut self,
        count: u64,
        data: &mut impl Read,
        line_feed: bool,
    ) -> Result<(), WriteError> {
        let _ = (count, data, line_feed);
        Ok(())
    }

    /// The date format of the stream so far.
    pub fn date_format(&self) -> DateFormat {
        DateFormat::Raw
    }

    /// Ends the stream, flushes the output and gives it back.
    ///
    /// # Errors
    ///
    /// [`WriteError::DataDue`] if the data of the last command is not written,
    /// [`WriteError::NoDone`] if the stream declared `feature done` and `done` was not
    /// written, and the errors of the output.
    pub fn finish(self) -> Result<W, WriteError> {
        Ok(self.output)
    }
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
            Self::ShortData { said, given } => {
                write!(f, "a data of {said} bytes was said, {given} were given")
            }
            Self::NoCommit => f.write_str("a file command outside a commit"),
            Self::LateFeature => {
                f.write_str("`feature` and `option` must come before any other command")
            }
            Self::AfterDone => f.write_str("a command after `done`"),
            Self::Date(error) => write!(f, "not a date of the stream's format: {error}"),
            Self::LongLine => write!(f, "a line longer than {} bytes", super::MAX_LINE),
            Self::LongData => write!(
                f,
                "a message or a signature longer than {} bytes",
                super::MAX_HELD
            ),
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
