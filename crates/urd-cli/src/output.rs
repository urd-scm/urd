//! The two ways to print an answer: text for a person, a JSON document for a program; and
//! an answer for a person written in parts, as a command reads what it shows.
//!
//! A command's document implements [`Document`]: its schema and its `Serialize`. An answer
//! built whole implements [`Answer`], which asks for the document and the text both, so no
//! such command can have one without the other; [`run`](crate::run) writes it once the
//! command is done. A command whose answer may be long writes it for a person in [`Parts`]
//! instead, as it reads it, and ends with a [`Stop`] when it can't go on: see the crate
//! documentation, section "A command".

use std::fmt;
use std::io;

use serde::Serialize;

use crate::failure::{ErrorDocument, Failure};

/// The document of a command for a program: `{"schema":"<SCHEMA>", ...}`, followed by the
/// fields of its `Serialize`, in the order they are declared.
///
/// A schema is a contract: a key may be added under the same schema, but removing or
/// renaming one, or changing what a value means, needs the next version, as
/// `urd.<name>.v2`.
pub trait Document: Serialize {
    /// The schema of the document: `urd.<name>.v1`.
    const SCHEMA: &'static str;
}

/// The answer of a command built whole, printable for a person and for a program: its
/// document, and its text.
pub trait Answer: Document {
    /// Writes the answer for a person: text, free to change from one version to the next.
    ///
    /// # Errors
    ///
    /// If writing to `out` fails.
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()>;
}

/// An answer of any command, ready to be printed either way.
pub(crate) trait Reply {
    fn text(&self, out: &mut dyn io::Write) -> io::Result<()>;
    fn json(&self, out: &mut dyn io::Write) -> io::Result<()>;
}

impl<A: Answer> Reply for A {
    fn text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        self.write_text(out)
    }

    fn json(&self, out: &mut dyn io::Write) -> io::Result<()> {
        write_document(A::SCHEMA, self, out)
    }
}

/// A document, ready to be printed for a program.
pub(crate) trait Json {
    fn json(&self, out: &mut dyn io::Write) -> io::Result<()>;
}

impl<D: Document> Json for D {
    fn json(&self, out: &mut dyn io::Write) -> io::Result<()> {
        write_document(D::SCHEMA, self, out)
    }
}

/// Why a command stopped before its end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    /// It failed. What it wrote before stays written; the failure follows on standard
    /// error, and gives the exit code.
    Failed(Failure),
    /// The reader of its answer went away (`urd log | head`): the command ends quietly,
    /// with exit code 0.
    Gone,
}

impl Stop {
    /// What an error of the output is: the reader went away, or the output failed.
    pub fn of_output(error: &io::Error) -> Self {
        if error.kind() == io::ErrorKind::BrokenPipe {
            Self::Gone
        } else {
            Self::Failed(Failure::io("can't write the answer", None, error))
        }
    }
}

impl From<Failure> for Stop {
    fn from(failure: Failure) -> Self {
        Self::Failed(failure)
    }
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(failure) => failure.fmt(f),
            Self::Gone => f.write_str("the reader of the answer went away"),
        }
    }
}

/// An answer for a person, written in parts as a command reads what it shows: a history of
/// any length, a patch of any size, with one page of it in memory at a time.
///
/// Each part reaches the reader as soon as it is written. A reader that goes away ends the
/// command quietly, wherever in the answer that happens: the part that met it gives
/// [`Stop::Gone`], which the command returns as it is.
pub struct Parts<'a> {
    out: &'a mut dyn io::Write,
}

impl fmt::Debug for Parts<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Parts").finish_non_exhaustive()
    }
}

impl<'a> Parts<'a> {
    /// The parts of an answer written to `out`.
    pub fn new(out: &'a mut dyn io::Write) -> Self {
        Self { out }
    }

    /// Writes one part with `write`, and hands it to the reader.
    ///
    /// # Errors
    ///
    /// [`Stop::Gone`] if the reader went away; [`Stop::Failed`], an `io` failure, if the
    /// output failed otherwise.
    pub fn write(
        &mut self,
        write: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
    ) -> Result<(), Stop> {
        write(self.out)
            .and_then(|()| self.out.flush())
            .map_err(|error| Stop::of_output(&error))
    }
}

/// Writes `body` as a document of `schema`: one line, ended by a newline, written at once.
///
/// # Errors
///
/// If writing to `out` fails.
pub(crate) fn write_document<T: Serialize + ?Sized>(
    schema: &str,
    body: &T,
    out: &mut dyn io::Write,
) -> io::Result<()> {
    #[derive(Serialize)]
    struct Document<'a, T: ?Sized> {
        schema: &'a str,
        #[serde(flatten)]
        body: &'a T,
    }
    let mut line = serde_json::to_vec(&Document { schema, body }).map_err(io::Error::from)?;
    line.push(b'\n');
    out.write_all(&line)
}

/// Writes `failure` for a person on `err`: `urd: <message>`, then each line of the hint
/// after `hint: `. Errors writing to `err` are ignored: there is nowhere left to tell.
pub(crate) fn write_failure_text(failure: &Failure, err: &mut dyn io::Write) {
    let _ = writeln!(err, "urd: {}", failure.message);
    if let Some(hint) = &failure.hint {
        for line in hint.lines() {
            let _ = writeln!(err, "hint: {line}");
        }
    }
}

/// Writes the document `urd.error.v1` of `failure` on `out`.
pub(crate) fn write_failure_json(failure: &Failure, out: &mut dyn io::Write) -> io::Result<()> {
    write_document(ErrorDocument::SCHEMA, &ErrorDocument::of(failure), out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::failure::Code;

    /// A writer that takes `room` bytes, then fails with `kind`.
    struct Full {
        room: usize,
        kind: io::ErrorKind,
        taken: Vec<u8>,
    }

    impl io::Write for Full {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let left = self.room - self.taken.len();
            if left == 0 {
                return Err(io::Error::new(self.kind, "full"));
            }
            let n = left.min(buf.len());
            self.taken.extend_from_slice(&buf[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn parts_into(room: usize, kind: io::ErrorKind) -> (Result<(), Stop>, Vec<u8>) {
        let mut out = Full {
            room,
            kind,
            taken: Vec::new(),
        };
        let mut parts = Parts::new(&mut out);
        let written = parts
            .write(|out| out.write_all(b"first "))
            .and_then(|()| parts.write(|out| out.write_all(b"second")));
        (written, out.taken)
    }

    #[test]
    fn parts_reach_the_reader_in_order() {
        assert_eq!(
            parts_into(100, io::ErrorKind::BrokenPipe),
            (Ok(()), b"first second".to_vec())
        );
    }

    #[test]
    fn a_reader_that_goes_away_stops_the_parts_quietly() {
        for room in 0..12 {
            let (written, taken) = parts_into(room, io::ErrorKind::BrokenPipe);
            assert_eq!(written, Err(Stop::Gone), "after {room} bytes");
            assert_eq!(taken, &b"first second"[..room]);
        }
    }

    #[test]
    fn another_error_of_the_output_is_an_io_failure() {
        let (written, _) = parts_into(3, io::ErrorKind::StorageFull);
        let Err(Stop::Failed(failure)) = written else {
            panic!("{written:?}");
        };
        assert_eq!(failure.code, Code::Io);
        assert!(failure.message.starts_with("can't write the answer: "));
    }
}
