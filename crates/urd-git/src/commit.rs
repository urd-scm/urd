//! Commits: a tree, its parents, who made it, and a message.
//!
//! A [`Commit`] is an object with headers (see [`headed`](crate::headed)) read as git reads
//! a commit. It keeps every header as it was, so it is written back to the same bytes, and
//! gives on top of them:
//!
//! - the [`tree`](Commit::tree) and the [`parents`](Commit::parents), in order;
//! - the [`author`](Commit::author) and the [`committer`](Commit::committer), lines of a
//!   [`Person`];
//! - the [`encoding`](Commit::encoding) of the message, if there is one;
//! - the [`rest`](Commit::rest) of the headers, in order: `encoding`, `gpgsig`,
//!   `gpgsig-sha256`, `mergetag`, anything unknown;
//! - the [`message`](Commit::message).
//!
//! # Regular commits
//!
//! Git writes the headers of a commit in this order: one `tree`, any number of `parent`, one
//! `author`, one `committer`; then the rest, in which `encoding` comes at most once. Those
//! first headers are the **block**, and they are read where git reads them: the tree is the
//! first header, the parents follow it, and so on. A commit is **regular** when its block is
//! whole, no header named `tree`, `parent`, `author` or `committer` comes after it, its
//! author and committer are lines of a person, and its ids are in lower case. Such a commit
//! is written back from its typed parts alone ([`Commit::new`]) to the same bytes.
//!
//! A commit that is not regular is still read, with what is irregular about it
//! ([`Commit::irregularities`]): the caller decides what to do with it. Only what git could
//! not read at all is refused: bytes that are not headers, and where the block holds an id,
//! a value that is not one.

use std::borrow::Cow;

use crate::headed::{Headed, Header, Irregularity, ParseError};
use crate::oid::{self, CollisionAttack, Kind, Oid};
use crate::person::Person;

/// A commit. See the [module documentation](self).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit<'a> {
    headed: Headed<'a>,
    tree: Option<Oid>,
    parents: Vec<Oid>,
    /// The index of the author in the headers, if the block has one.
    author: Option<usize>,
    /// The index of the committer in the headers, if the block has one.
    committer: Option<usize>,
    /// The number of headers of the block.
    block: usize,
    /// The index of the first `encoding` after the block.
    encoding: Option<usize>,
    irregularities: Vec<Irregularity>,
}

/// The names of the headers of the block, which a regular commit has nowhere else.
const BLOCK_NAMES: [&[u8]; 4] = [b"tree", b"parent", b"author", b"committer"];

impl<'a> Commit<'a> {
    /// Reads a commit, borrowing its bytes.
    ///
    /// # Errors
    ///
    /// A [`ParseError`] if the bytes are not headers and a message (see
    /// [`Headed::parse`]), or if the value of the first header, when it is `tree`, or of a
    /// `parent` after it, is not an id ([`ParseError::Id`]).
    pub fn parse(bytes: &'a [u8]) -> Result<Self, ParseError> {
        Self::from_headed(Headed::parse(bytes)?)
    }

    /// Reads the headers and the message of a commit.
    ///
    /// # Errors
    ///
    /// [`ParseError::Id`] if the value of the first header, when it is `tree`, or of a
    /// `parent` after it, is not an id. Its offset is in the bytes of the object.
    pub fn from_headed(headed: Headed<'a>) -> Result<Self, ParseError> {
        let headers = headed.headers();
        let named = |at: usize, name: &[u8]| headers.get(at).is_some_and(|h| h.name() == name);
        let missing =
            |index: usize, expected: &'static str| Some(Irregularity::Missing { index, expected });
        if !named(0, b"tree") {
            return Ok(Self::with(headed, None, Vec::new(), missing(0, "tree")));
        }
        let tree = read_id(&headed, 0)?;
        let mut parents = Vec::new();
        while named(1 + parents.len(), b"parent") {
            parents.push(read_id(&headed, 1 + parents.len())?);
        }
        let author = 1 + parents.len();
        let missing = if !named(author, b"author") {
            missing(author, "author")
        } else if !named(author + 1, b"committer") {
            missing(author + 1, "committer")
        } else {
            None
        };
        Ok(Self::with(headed, Some(tree), parents, missing))
    }

    /// The regular commit of these parts. `rest` follows the committer, and may hold one
    /// `encoding`; a header in it named as one of the block makes the commit irregular.
    pub fn new(
        tree: Oid,
        parents: &[Oid],
        author: &Person<'_>,
        committer: &Person<'_>,
        rest: Vec<Header<'a>>,
        message: Option<Cow<'a, [u8]>>,
    ) -> Self {
        let mut headers = Vec::with_capacity(3 + parents.len() + rest.len());
        headers.push(Header::known(b"tree", tree.to_string().as_bytes()));
        headers.extend(
            parents
                .iter()
                .map(|p| Header::known(b"parent", p.to_string().as_bytes())),
        );
        headers.push(Header::known(b"author", author.as_bytes()));
        headers.push(Header::known(b"committer", committer.as_bytes()));
        headers.extend(rest);
        Self::with(
            Headed::new(headers, message),
            Some(tree),
            parents.to_vec(),
            None,
        )
    }

    /// The commit of these headers, whose block holds the tree if there is one, these
    /// parents, then an author and a committer, unless the block ends where something is
    /// `missing`. Notes what is irregular. Both reading and making a commit end here, so
    /// that the same bytes give the same commit.
    fn with(
        headed: Headed<'a>,
        tree: Option<Oid>,
        parents: Vec<Oid>,
        missing: Option<Irregularity>,
    ) -> Self {
        let headers = headed.headers();
        let start = usize::from(tree.is_some()) + parents.len();
        let block = missing.map_or(start + 2, |missing| missing.index());
        let author = Some(start).filter(|&i| i < block);
        let committer = Some(start + 1).filter(|&i| i < block);
        let mut irregularities: Vec<Irregularity> = missing.into_iter().collect();
        for index in [author, committer].into_iter().flatten() {
            if let Err(error) = Person::parse(headers[index].text()) {
                irregularities.push(Irregularity::Person { index, error });
            }
        }
        for (index, header) in headers.iter().enumerate().take(start) {
            if has_upper_case(header) {
                irregularities.push(Irregularity::UpperCaseId { index });
            }
        }
        stray(headers, block, &BLOCK_NAMES, &mut irregularities);
        let encoding = first_encoding(headers, block, &mut irregularities);
        irregularities.sort_by_key(Irregularity::index);
        Self {
            headed,
            tree,
            parents,
            author,
            committer,
            block,
            encoding,
            irregularities,
        }
    }

    /// The tree: the value of the first header, if it is `tree`.
    pub fn tree(&self) -> Option<Oid> {
        self.tree
    }

    /// The parents, in order: the `parent` headers right after the tree.
    pub fn parents(&self) -> &[Oid] {
        &self.parents
    }

    /// The author: the header after the parents, if it is `author` and the line of a
    /// person.
    pub fn author(&self) -> Option<Person<'_>> {
        self.person(self.author)
    }

    /// The committer: the header after the author, if it is `committer` and the line of a
    /// person.
    pub fn committer(&self) -> Option<Person<'_>> {
        self.person(self.committer)
    }

    /// The value of the first `encoding` after the block, if there is one: the name of the
    /// character set of the message, when it is not UTF-8.
    pub fn encoding(&self) -> Option<Cow<'_, [u8]>> {
        self.encoding.map(|i| self.headed.headers()[i].value())
    }

    /// The headers after the block, in order.
    pub fn rest(&self) -> &[Header<'a>] {
        &self.headed.headers()[self.block..]
    }

    /// All the headers, in order.
    pub fn headers(&self) -> &[Header<'a>] {
        self.headed.headers()
    }

    /// The message: `None` if the commit ends with its headers, with no empty line.
    pub fn message(&self) -> Option<&[u8]> {
        self.headed.message()
    }

    /// What is irregular about this commit, in the order of the headers. Empty when the
    /// commit is regular.
    pub fn irregularities(&self) -> &[Irregularity] {
        &self.irregularities
    }

    /// Whether the commit is regular. See the [module documentation](self).
    pub fn is_regular(&self) -> bool {
        self.irregularities.is_empty()
    }

    /// The headers and the message.
    pub fn headed(&self) -> &Headed<'a> {
        &self.headed
    }

    /// Appends the bytes of the commit to `out`.
    pub fn write(&self, out: &mut Vec<u8>) {
        self.headed.write(out);
    }

    /// The bytes of the commit.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.headed.to_bytes()
    }

    /// The id of the commit.
    ///
    /// # Errors
    ///
    /// [`CollisionAttack`] if its bytes are part of a known collision attack on SHA-1.
    pub fn oid(&self) -> Result<Oid, CollisionAttack> {
        oid::oid(Kind::Commit, &self.to_bytes())
    }

    /// The same commit, holding its own bytes.
    pub fn into_owned(self) -> Commit<'static> {
        Commit {
            headed: self.headed.into_owned(),
            tree: self.tree,
            parents: self.parents,
            author: self.author,
            committer: self.committer,
            block: self.block,
            encoding: self.encoding,
            irregularities: self.irregularities,
        }
    }

    fn person(&self, index: Option<usize>) -> Option<Person<'_>> {
        Person::parse(self.headed.headers()[index?].text()).ok()
    }
}

/// The id held by the header at `index`, or the error at its offset in the object.
pub(crate) fn read_id(headed: &Headed<'_>, index: usize) -> Result<Oid, ParseError> {
    Oid::from_hex(headed.headers()[index].text()).map_err(|error| ParseError::Id {
        at: headed.value_offset(index),
        error,
    })
}

/// Whether the id held by `header` has a digit in upper case. Git reads it, and writes it
/// in lower case.
pub(crate) fn has_upper_case(header: &Header<'_>) -> bool {
    header.text().iter().any(u8::is_ascii_uppercase)
}

/// Notes each header after a block of `block` headers that is named as one of `names`.
pub(crate) fn stray(
    headers: &[Header<'_>],
    block: usize,
    names: &[&[u8]],
    irregularities: &mut Vec<Irregularity>,
) {
    for (index, header) in headers.iter().enumerate().skip(block) {
        if names.contains(&header.name()) {
            irregularities.push(Irregularity::Stray { index });
        }
    }
}

/// The index of the first `encoding` after a block of `block` headers. Notes the others.
fn first_encoding(
    headers: &[Header<'_>],
    block: usize,
    irregularities: &mut Vec<Irregularity>,
) -> Option<usize> {
    let mut encodings = (block..headers.len()).filter(|&i| headers[i].name() == b"encoding");
    let first = encodings.next();
    irregularities.extend(encodings.map(|index| Irregularity::Repeated { index }));
    first
}
