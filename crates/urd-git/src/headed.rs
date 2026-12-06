//! Objects with headers: the shape of commits and tags.
//!
//! A commit and a tag are lines of headers, an empty line, then a message:
//!
//! ```text
//! tree 9bdf...
//! parent 1f3a...
//! author A U Thor <a@x> 1700000000 +0100
//! committer C O Mitter <c@x> 1700000100 -0500
//! gpgsig -----BEGIN PGP SIGNATURE-----
//!  <a line that continues the header starts with one space>
//!  -----END PGP SIGNATURE-----
//!
//! <the message: bytes to the end of the object>
//! ```
//!
//! A header is a name, a space, and a value to the end of the line. A value of several lines
//! goes on in lines that start with a space: that space belongs to the format, not to the
//! value, and the value of a header is its lines joined by `\n`. A name is one or more bytes
//! with no space and no newline; names, values and the message are bytes, not text.
//!
//! An object may end right after its headers, with no empty line: git accepts that, and
//! such an object has no message at all ([`Headed::message`] is `None`), which is not the
//! empty message of an object that ends with the empty line.
//!
//! # The law
//!
//! For every input, [`Headed::parse`] either refuses it with a reason and the place, or
//! gives a value whose [`write`](Headed::write) is the same bytes. Nothing is repaired,
//! reordered or normalised.
//!
//! It holds by construction: the grammar has one reading of each input, and a value keeps
//! each piece of the input as it was, its name, the text of its value with the spaces that
//! continue its lines, and the message, while the bytes between pieces (a space, a newline,
//! the empty line) are those the grammar puts there. Writing puts them back. A [`Header`]
//! made from a name and a value instead, with [`Header::new`], is checked or encoded so that
//! it reads back the same.
//!
//! Reading copies nothing: the pieces of a value from [`Headed::parse`] borrow the input. A
//! value of several lines is joined only when asked for ([`Header::value`]).

use std::borrow::Cow;
use std::fmt;

use crate::oid::ParseOidError;
use crate::person::PersonError;

/// One header: a name and a value.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Header<'a> {
    name: Cow<'a, [u8]>,
    /// The value as written: its lines, each after the first preceded by `\n `.
    text: Cow<'a, [u8]>,
}

impl<'a> Header<'a> {
    /// The header named `name` whose value is `value`. Each newline in the value starts a
    /// line that continues it.
    ///
    /// # Errors
    ///
    /// [`HeaderNameError`] if `name` is empty, or holds a space or a newline.
    pub fn new(
        name: impl Into<Cow<'a, [u8]>>,
        value: &[u8],
    ) -> Result<Header<'a>, HeaderNameError> {
        let name = name.into();
        if name.is_empty() || name.iter().any(|&b| b == b' ' || b == b'\n') {
            return Err(HeaderNameError);
        }
        Ok(Header {
            name,
            text: Cow::Owned(encode(value)),
        })
    }

    /// The header of a name known to be one, whose value is `value`.
    pub(crate) fn known(name: &'static [u8], value: &[u8]) -> Header<'static> {
        Header {
            name: Cow::Borrowed(name),
            text: Cow::Owned(encode(value)),
        }
    }

    /// The name.
    pub fn name(&self) -> &[u8] {
        &self.name
    }

    /// The value: its lines joined by `\n`. Borrowed when it has one line.
    pub fn value(&self) -> Cow<'_, [u8]> {
        if self.text.contains(&b'\n') {
            Cow::Owned(self.lines().collect::<Vec<_>>().join(&b'\n'))
        } else {
            Cow::Borrowed(&self.text)
        }
    }

    /// The lines of the value, without the space that continues each line after the first.
    pub fn lines(&self) -> impl Iterator<Item = &[u8]> {
        let mut lines = self.text.split(|&b| b == b'\n');
        let first = lines.next();
        // Every newline of the text is followed by the space that continues the value.
        first
            .into_iter()
            .chain(lines.map(|line| line.get(1..).unwrap_or_default()))
    }

    /// The value as it is written, after the name and its space: each line after the first
    /// starts with the space that continues the value.
    pub fn text(&self) -> &[u8] {
        &self.text
    }

    /// The same header, holding its own bytes.
    pub fn into_owned(self) -> Header<'static> {
        Header {
            name: Cow::Owned(self.name.into_owned()),
            text: Cow::Owned(self.text.into_owned()),
        }
    }

    /// The number of bytes of the header as written, its newline included.
    fn written_len(&self) -> usize {
        self.name.len() + 1 + self.text.len() + 1
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.name);
        out.push(b' ');
        out.extend_from_slice(&self.text);
        out.push(b'\n');
    }
}

/// The text of a value: a space after each newline, which continues the value.
fn encode(value: &[u8]) -> Vec<u8> {
    let mut text = Vec::with_capacity(value.len());
    for &byte in value {
        text.push(byte);
        if byte == b'\n' {
            text.push(b' ');
        }
    }
    text
}

impl fmt::Debug for Header<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Header({} {})",
            self.name.escape_ascii(),
            self.text.escape_ascii()
        )
    }
}

/// Lines of headers, then the message if there is one. See the [module documentation](self).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Headed<'a> {
    headers: Vec<Header<'a>>,
    message: Option<Cow<'a, [u8]>>,
}

impl<'a> Headed<'a> {
    /// The object with these headers, in this order, then this message. With no message,
    /// the object ends after its headers, with no empty line.
    pub fn new(headers: Vec<Header<'a>>, message: Option<Cow<'a, [u8]>>) -> Self {
        Self { headers, message }
    }

    /// Reads the headers and the message of `bytes`, borrowing them.
    ///
    /// # Errors
    ///
    /// - [`ParseError::Continuation`] if the first line starts with a space;
    /// - [`ParseError::Unterminated`] if the bytes end inside a line of headers;
    /// - [`ParseError::NoSpace`] if a line of headers has no space.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, ParseError> {
        let mut headers = Vec::new();
        let mut at = 0;
        loop {
            match bytes.get(at) {
                None => {
                    return Ok(Self {
                        headers,
                        message: None,
                    });
                }
                Some(b'\n') => {
                    return Ok(Self {
                        headers,
                        message: Some(Cow::Borrowed(&bytes[at + 1..])),
                    });
                }
                // A continuation is taken with the header it continues, so this is a line
                // that continues no header: the first one.
                Some(b' ') => return Err(ParseError::Continuation { at }),
                Some(_) => {}
            }
            let start = at;
            let end = line_end(bytes, start).ok_or(ParseError::Unterminated { at: start })?;
            let space = bytes[start..end]
                .iter()
                .position(|&b| b == b' ')
                .ok_or(ParseError::NoSpace { at: start })?;
            // The lines that start with a space continue the value.
            let mut value_end = end;
            while bytes.get(value_end + 1) == Some(&b' ') {
                value_end = line_end(bytes, value_end + 1)
                    .ok_or(ParseError::Unterminated { at: value_end + 1 })?;
            }
            headers.push(Header {
                name: Cow::Borrowed(&bytes[start..start + space]),
                text: Cow::Borrowed(&bytes[start + space + 1..value_end]),
            });
            at = value_end + 1;
        }
    }

    /// The headers, in order.
    pub fn headers(&self) -> &[Header<'a>] {
        &self.headers
    }

    /// The message: the bytes after the empty line that ends the headers. `None` if the
    /// object ends with its headers, with no empty line.
    pub fn message(&self) -> Option<&[u8]> {
        self.message.as_deref()
    }

    /// Appends the bytes of the object to `out`.
    pub fn write(&self, out: &mut Vec<u8>) {
        for header in &self.headers {
            header.write(out);
        }
        if let Some(message) = &self.message {
            out.push(b'\n');
            out.extend_from_slice(message);
        }
    }

    /// The bytes of the object.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.written_len());
        self.write(&mut out);
        out
    }

    /// The same object, holding its own bytes.
    pub fn into_owned(self) -> Headed<'static> {
        Headed {
            headers: self.headers.into_iter().map(Header::into_owned).collect(),
            message: self.message.map(|m| Cow::Owned(m.into_owned())),
        }
    }

    fn written_len(&self) -> usize {
        let headers: usize = self.headers.iter().map(Header::written_len).sum();
        headers + self.message.as_ref().map_or(0, |m| 1 + m.len())
    }

    /// The offset, in the bytes of the object, of the value of the header at `index`.
    pub(crate) fn value_offset(&self, index: usize) -> usize {
        let before: usize = self.headers[..index].iter().map(Header::written_len).sum();
        before + self.headers[index].name.len() + 1
    }
}

/// The offset of the newline that ends the line starting at `start`, if there is one.
fn line_end(bytes: &[u8], start: usize) -> Option<usize> {
    bytes
        .get(start..)?
        .iter()
        .position(|&b| b == b'\n')
        .map(|i| start + i)
}

/// Why bytes are not an object with headers, or not a commit or a tag. Each says where: the
/// offset of a byte in the object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParseError {
    /// The line of headers that starts at `at` has no space between a name and a value.
    NoSpace {
        /// The offset of the line.
        at: usize,
    },
    /// The first line starts with a space, which continues a header, and there is none.
    Continuation {
        /// The offset of the line.
        at: usize,
    },
    /// The bytes end inside the line of headers that starts at `at`, before its newline.
    Unterminated {
        /// The offset of the line.
        at: usize,
    },
    /// Where an id is read (a commit's `tree` and `parent`s, a tag's `object`), the value
    /// that starts at `at` is not forty hexadecimal digits.
    Id {
        /// The offset of the value.
        at: usize,
        /// What is wrong with it, within the value.
        error: ParseOidError,
    },
    /// The `type` of a tag, whose value starts at `at`, is not the name of a kind.
    Kind {
        /// The offset of the value.
        at: usize,
    },
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSpace { at } => write!(f, "the line of headers at byte {at} has no space"),
            Self::Continuation { at } => write!(
                f,
                "the line at byte {at} continues a header, and none comes before it"
            ),
            Self::Unterminated { at } => {
                write!(f, "the object ends inside the line of headers at byte {at}")
            }
            Self::Id { at, error } => write!(f, "the id at byte {at}: {error}"),
            Self::Kind { at } => write!(f, "the type at byte {at} is not a kind of object"),
        }
    }
}

impl std::error::Error for ParseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Id { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// Something in a commit or a tag that git would not write, with the index of the header
/// where it is. See [`commit`](crate::commit) and [`tag`](crate::tag) for the headers each
/// expects first, its **block**.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Irregularity {
    /// The block ends at `index`, where the header `expected` is not: there is another
    /// header there, or none.
    Missing {
        /// The index of the header, or the number of headers if there is none.
        index: usize,
        /// The name of the header expected there.
        expected: &'static str,
    },
    /// The header at `index`, after the block, is named as a header of the block.
    Stray {
        /// The index of the header.
        index: usize,
    },
    /// The header at `index` is an `encoding` after the first.
    Repeated {
        /// The index of the header.
        index: usize,
    },
    /// The header at `index` names a person, and its value is not the line of a person.
    Person {
        /// The index of the header.
        index: usize,
        /// What is wrong with the line.
        error: PersonError,
    },
    /// The id held by the header at `index` has digits in upper case, which git reads but
    /// never writes.
    UpperCaseId {
        /// The index of the header.
        index: usize,
    },
}

impl Irregularity {
    /// The index of the header.
    pub fn index(&self) -> usize {
        match *self {
            Self::Missing { index, .. }
            | Self::Stray { index }
            | Self::Repeated { index }
            | Self::Person { index, .. }
            | Self::UpperCaseId { index } => index,
        }
    }
}

impl fmt::Display for Irregularity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { index, expected } => {
                write!(f, "the header at index {index} is not `{expected}`")
            }
            Self::Stray { index } => write!(
                f,
                "the header at index {index} is named as a header that comes first"
            ),
            Self::Repeated { index } => {
                write!(f, "the header at index {index} is a second `encoding`")
            }
            Self::Person { index, error } => {
                write!(f, "the header at index {index} is {error}")
            }
            Self::UpperCaseId { index } => {
                write!(f, "the id at index {index} has digits in upper case")
            }
        }
    }
}

/// A header name that is empty, or holds a space or a newline: it would not read back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeaderNameError;

impl fmt::Display for HeaderNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a header name is one or more bytes with no space and no newline")
    }
}

impl std::error::Error for HeaderNameError {}
