//! Text files as lines: the line diff.
//!
//! This crate knows only bytes. It reads no file and knows nothing of changesets or trees:
//! bytes go in, a value comes out. The bytes may come from anyone, so every function here
//! accepts any input, never panics, and always ends.
//!
//! # Lines and text
//!
//! A **line** is a run of bytes that ends with `\n`, the `\n` included. The last line of a
//! file may lack it. An empty file has no lines, and no line is empty. `\r` is an ordinary
//! byte: `a\r\n` and `a\n` are different lines. Nothing is decoded, so a file need not be
//! valid UTF-8. [`Lines`] cuts a file into lines, numbered from 0 with `u32`; a file with
//! more than [`MAX_LINES`] lines is refused with an error, never truncated.
//!
//! A file is **text** if its first [`TEXT_PROBE_LEN`] (8,000) bytes hold no NUL byte, and
//! binary otherwise: see [`is_text`]. The line diff accepts any bytes.
//!
//! # The line diff
//!
//! [`diff`]`(before, after)` gives the list of [`Hunk`]s that turn `before` into `after`.
//! Each hunk replaces a range of lines of `before` by a range of lines of `after`. Either
//! range may be empty, for an insertion or a deletion, but not both.
//!
//! - **The law**: replacing every hunk's `before` lines by its `after` lines turns `before`
//!   into `after`, byte for byte.
//! - Hunks come in order and don't overlap. Two hunks never touch: between two hunks there
//!   is at least one unchanged line, and changes with no unchanged line between them are
//!   one hunk.
//! - The lines between two hunks are the same lines on both sides.
//!
//! The diff is the histogram diff of the `imara-diff` crate: it matches the least frequent
//! lines first, which tends to keep unique lines such as function headers in place. Where
//! a hunk could sit at several places with the same effect (inserting a line into a run of
//! equal lines, say), it is moved where an indentation heuristic puts it, as a reader would
//! expect. Lines are numbered in the order they first appear before they are compared, so
//! the hunks are a function of the two files alone: the hash table used to number them
//! affects only the speed.

mod diff;
mod error;
mod lines;

pub use diff::{Hunk, diff};
pub use error::TextError;
pub use lines::{Lines, MAX_LINES, TEXT_PROBE_LEN, is_text};
