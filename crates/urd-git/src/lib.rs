//! Git's objects, to the byte.
//!
//! A repository of git is a set of objects named by the SHA-1 of their bytes. To read a
//! history of git and to give one back, the objects must be known exactly: reading must lose
//! nothing an object says, and writing must give the same bytes, so the same ids. This
//! crate is that knowledge and nothing else. It reads no repository and no file, starts no
//! process and compresses nothing: it takes the bytes of an object, as `git cat-file
//! <kind>` prints them, and gives them back.
//!
//! - [`oid`]: the id of an object, the SHA-1 of its kind, its length and its bytes, with the
//!   detection of collision attacks that git uses.
//! - [`headed`]: the shape of commits and tags, lines of headers then a message.
//! - [`person`]: the line of an author, a committer or a tagger.
//! - [`commit`] and [`tag`]: commits and annotated tags.

pub mod commit;
pub mod headed;
pub mod oid;
pub mod person;
pub mod tag;
