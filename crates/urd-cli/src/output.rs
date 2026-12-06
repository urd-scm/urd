//! The two ways to print an answer: text for a person, a JSON document for a program.
//!
//! An answer implements [`Answer`], which asks for both: the document comes from its
//! `Serialize`, the text from [`Answer::write_text`]. So no command can have one without
//! the other. Neither is written as the command goes: [`run`](crate::run) writes the answer
//! once the command is done, whole.

use std::io;

use serde::Serialize;

use crate::failure::{ErrorDocument, Failure};

/// The answer of a command, printable for a person and for a program.
///
/// Its JSON document is `{"schema":"<SCHEMA>", ...}`, followed by the fields of its
/// `Serialize`, in the order they are declared. A schema is a contract: a key may be added
/// under the same schema, but removing or renaming one, or changing what a value means,
/// needs the next version, as `urd.<name>.v2`.
pub trait Answer: Serialize {
    /// The schema of its document: `urd.<name>.v1`.
    const SCHEMA: &'static str;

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
