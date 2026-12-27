//! Git's objects, to the byte.
//!
//! A repository of git is a set of objects named by the SHA-1 of their bytes. To read a
//! history of git and to give one back, the objects must be known exactly: reading must lose
//! nothing an object says, and writing must give the same bytes, so the same ids. This
//! crate is that knowledge and nothing else. It reads no repository and no file and starts
//! no process: it takes the bytes of an object, as `git cat-file <kind>` prints them, and
//! gives them back; and it writes objects into a pack, the one place it compresses.
//!
//! - [`oid`]: the id of an object, the SHA-1 of its kind, its length and its bytes, with the
//!   detection of collision attacks that git uses.
//! - [`headed`]: the shape of commits and tags, lines of headers then a message.
//! - [`person`]: the line of an author, a committer or a tagger.
//! - [`commit`] and [`tag`]: commits and annotated tags.
//! - [`tree`]: trees, what their modes mean, git's order of their entries, what git refuses
//!   or warns of in them, and trees built as git builds them.
//! - [`stream`]: the stream that `git fast-export` writes and `git fast-import` reads, as
//!   commands, read and written in bounded memory.
//! - [`pack`]: objects written one after the other into a pack, each whole or as a delta
//!   of another, compressed with zlib, as `git index-pack` reads it.
//! - [`delta`]: an object as the instructions that make it of another, as packs hold it.
//!
//! # The law
//!
//! Every reader here keeps one law: for any input, it either refuses it, saying why and
//! where, or gives a value that is written back to the very same bytes. Nothing is repaired,
//! reordered or normalised on the way, so the id of what was read is the id of what is
//! written.
//!
//! The law holds by construction, not by care: a value read from bytes keeps the pieces of
//! the input it was read from (a name, the text of a value, the line of a person, the text of
//! a mode), and writing puts back only the bytes the format puts between them. What a value
//! means (an id, a time, the kind of an entry) is read from those pieces, never kept in their
//! place. A value made from its parts instead is checked, or encoded, so that it reads back
//! as the same parts.
//!
//! What git itself would not write is still read, and said: a commit or a tag is **regular**
//! when it is made again from what it says alone, a tree when it holds nothing git refuses or
//! warns of. Each module says what that is.

pub mod commit;
pub mod delta;
pub mod headed;
pub mod oid;
pub mod pack;
pub mod person;
pub mod stream;
pub mod tag;
pub mod tree;
