//! Tags: a name given to an object, with a message.
//!
//! A [`Tag`] is an object with headers (see [`headed`](crate::headed)) read as git reads an
//! annotated tag. It keeps every header as it was, so it is written back to the same bytes,
//! and gives on top of them the [`object`](Tag::object) it names, the [`kind`](Tag::kind) of
//! that object, the [`name`](Tag::name) of the tag, the [`tagger`](Tag::tagger) if there is
//! one, the [`rest`](Tag::rest) of the headers and the [`message`](Tag::message). An old
//! tag has no tagger; a signed one usually holds its signature at the end of its message.
//!
//! # Regular tags
//!
//! Git writes the headers of a tag in this order: `object`, `type`, `tag`, then `tagger`
//! unless it is an old tag; then the rest. Those first headers are the **block**, read where
//! git reads them. A tag is **regular** when its block is whole, no header named `object`,
//! `type`, `tag` or `tagger` comes after it, its tagger is the line of a person and its id
//! is in lower case. Such a tag is written back from its typed parts alone ([`Tag::new`]) to
//! the same bytes.
//!
//! A tag that is not regular is still read, with what is irregular about it
//! ([`Tag::irregularities`]). Only what git could not read at all is refused: bytes that are
//! not headers, an `object` in the block that is not an id, and a `type` in the block that
//! is not a kind of object.

use std::borrow::Cow;

use crate::commit::{has_upper_case, read_id, stray};
use crate::headed::{Headed, Header, Irregularity, ParseError};
use crate::oid::{self, CollisionAttack, Kind, Oid};
use crate::person::Person;

/// A tag. See the [module documentation](self).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag<'a> {
    headed: Headed<'a>,
    object: Option<Oid>,
    kind: Option<Kind>,
    /// The index of the `tag` header in the headers, if the block has one.
    name: Option<usize>,
    /// The index of the tagger in the headers, if the block has one.
    tagger: Option<usize>,
    /// The number of headers of the block.
    block: usize,
    irregularities: Vec<Irregularity>,
}

/// The names of the headers of the block, which a regular tag has nowhere else.
const BLOCK_NAMES: [&[u8]; 4] = [b"object", b"type", b"tag", b"tagger"];

impl<'a> Tag<'a> {
    /// Reads a tag, borrowing its bytes.
    ///
    /// # Errors
    ///
    /// A [`ParseError`] if the bytes are not headers and a message (see
    /// [`Headed::parse`]), if the value of the first header, when it is `object`, is not an
    /// id ([`ParseError::Id`]), or if the value of the second, when it is `type`, is not
    /// the name of a kind of object ([`ParseError::Kind`]).
    pub fn parse(bytes: &'a [u8]) -> Result<Self, ParseError> {
        Self::from_headed(Headed::parse(bytes)?)
    }

    /// Reads the headers and the message of a tag.
    ///
    /// # Errors
    ///
    /// As [`parse`](Self::parse), except the errors of the headers themselves.
    pub fn from_headed(headed: Headed<'a>) -> Result<Self, ParseError> {
        let headers = headed.headers();
        let named = |at: usize, name: &[u8]| headers.get(at).is_some_and(|h| h.name() == name);
        let missing =
            |index: usize, expected: &'static str| Some(Irregularity::Missing { index, expected });
        if !named(0, b"object") {
            return Ok(Self::with(headed, None, None, missing(0, "object")));
        }
        let object = read_id(&headed, 0)?;
        if !named(1, b"type") {
            return Ok(Self::with(headed, Some(object), None, missing(1, "type")));
        }
        let kind = Kind::from_name(headers[1].text()).ok_or(ParseError::Kind {
            at: headed.value_offset(1),
        })?;
        let missing = if named(2, b"tag") {
            None
        } else {
            missing(2, "tag")
        };
        Ok(Self::with(headed, Some(object), Some(kind), missing))
    }

    /// The regular tag of these parts: the tag named `name` of the object `object`, of
    /// kind `kind`. `rest` follows the tagger, or the name when there is no tagger. A header
    /// in it named as one of the block makes the tag irregular, but for a `tagger` first in
    /// `rest` when there is no tagger: that one is the tagger, as it is when the tag is read.
    pub fn new(
        object: Oid,
        kind: Kind,
        name: &[u8],
        tagger: Option<&Person<'_>>,
        rest: Vec<Header<'a>>,
        message: Option<Cow<'a, [u8]>>,
    ) -> Self {
        let mut headers = Vec::with_capacity(4 + rest.len());
        headers.push(Header::known(b"object", object.to_string().as_bytes()));
        headers.push(Header::known(b"type", kind.name().as_bytes()));
        headers.push(Header::known(b"tag", name));
        if let Some(tagger) = tagger {
            headers.push(Header::known(b"tagger", tagger.as_bytes()));
        }
        headers.extend(rest);
        Self::with(
            Headed::new(headers, message),
            Some(object),
            Some(kind),
            None,
        )
    }

    /// The tag of these headers, whose block holds the object and its kind as given, then
    /// the name, unless the block ends where something is `missing`. Takes the tagger after
    /// the name, and notes what is irregular. Both reading and making a tag end here, so
    /// that the same bytes give the same tag.
    fn with(
        headed: Headed<'a>,
        object: Option<Oid>,
        kind: Option<Kind>,
        missing: Option<Irregularity>,
    ) -> Self {
        let headers = headed.headers();
        let name = missing.is_none().then_some(2);
        // The tagger follows the name; an old tag has none.
        let tagger = name
            .map(|i| i + 1)
            .filter(|&i| headers.get(i).is_some_and(|h| h.name() == b"tagger"));
        let block = match (missing, tagger) {
            (Some(missing), _) => missing.index(),
            (None, Some(_)) => 4,
            (None, None) => 3,
        };
        let mut irregularities: Vec<Irregularity> = missing.into_iter().collect();
        if object.is_some() && has_upper_case(&headers[0]) {
            irregularities.push(Irregularity::UpperCaseId { index: 0 });
        }
        if let Some(index) = tagger
            && let Err(error) = Person::parse(headers[index].text())
        {
            irregularities.push(Irregularity::Person { index, error });
        }
        stray(headers, block, &BLOCK_NAMES, &mut irregularities);
        irregularities.sort_by_key(Irregularity::index);
        Self {
            headed,
            object,
            kind,
            name,
            tagger,
            block,
            irregularities,
        }
    }

    /// The object the tag names: the value of the first header, if it is `object`.
    pub fn object(&self) -> Option<Oid> {
        self.object
    }

    /// The kind of that object: the value of the second header, if it is `type`.
    pub fn kind(&self) -> Option<Kind> {
        self.kind
    }

    /// The name of the tag: the value of the third header, if it is `tag`.
    pub fn name(&self) -> Option<Cow<'_, [u8]>> {
        self.name.map(|i| self.headed.headers()[i].value())
    }

    /// The tagger: the header after the name, if it is `tagger` and the line of a person.
    pub fn tagger(&self) -> Option<Person<'_>> {
        Person::parse(self.headed.headers()[self.tagger?].text()).ok()
    }

    /// The headers after the block, in order.
    pub fn rest(&self) -> &[Header<'a>] {
        &self.headed.headers()[self.block..]
    }

    /// All the headers, in order.
    pub fn headers(&self) -> &[Header<'a>] {
        self.headed.headers()
    }

    /// The message: `None` if the tag ends with its headers, with no empty line.
    pub fn message(&self) -> Option<&[u8]> {
        self.headed.message()
    }

    /// What is irregular about this tag, in the order of the headers. Empty when the tag
    /// is regular.
    pub fn irregularities(&self) -> &[Irregularity] {
        &self.irregularities
    }

    /// Whether the tag is regular. See the [module documentation](self).
    pub fn is_regular(&self) -> bool {
        self.irregularities.is_empty()
    }

    /// The headers and the message.
    pub fn headed(&self) -> &Headed<'a> {
        &self.headed
    }

    /// Appends the bytes of the tag to `out`.
    pub fn write(&self, out: &mut Vec<u8>) {
        self.headed.write(out);
    }

    /// The bytes of the tag.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.headed.to_bytes()
    }

    /// The id of the tag.
    ///
    /// # Errors
    ///
    /// [`CollisionAttack`] if its bytes are part of a known collision attack on SHA-1.
    pub fn oid(&self) -> Result<Oid, CollisionAttack> {
        oid::oid(Kind::Tag, &self.to_bytes())
    }

    /// The same tag, holding its own bytes.
    pub fn into_owned(self) -> Tag<'static> {
        Tag {
            headed: self.headed.into_owned(),
            object: self.object,
            kind: self.kind,
            name: self.name,
            tagger: self.tagger,
            block: self.block,
            irregularities: self.irregularities,
        }
    }
}
