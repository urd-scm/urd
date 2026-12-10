//! What an import is told to do with what can't be made exact.
//!
//! A history of git can hold what Urd can't hold as it is: a name that is not UTF-8, a tree
//! that git itself calls broken, a time too far from the epoch. By default the conversion
//! of such a commit fails, naming it; a [`Config`] may tell it to keep going instead (see
//! [`convert`](crate::convert) for what each case then becomes).
//!
//! # The hash
//!
//! The same commit, with the same parents and the same configuration, always becomes the
//! same changeset, so the same id: that is what makes an import resumable. Another
//! configuration may give other changesets for the same commits, so an import keeps the
//! [`hash`](Config::hash) of its configuration with its state, and a resumption with another
//! configuration is refused instead of forking the history.
//!
//! The hash is the BLAKE3 hash of the configuration's [encoding](Config::to_bytes), a map
//! of canonical CBOR:
//!
//! | Key | Value | When |
//! |----:|-------|------|
//! | 0 | `"git"`: what the configuration is for | always |
//! | 1 | `true`: keep going | only when it does |
//!
//! An option is written only when it is not its default, so that an option added later
//! leaves the hash of every configuration that does not use it as it was.

use urd_types::cbor::{self, Value};
use urd_types::{Domain, Hash};

/// What an import does with what can't be made exact. See the [module
/// documentation](self).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Config {
    /// Keep going where the conversion would fail: a name Urd can't hold is kept outside
    /// Urd's tree, a broken tree is converted as well as it can be and said, a time that
    /// does not fit takes the nearest value. Off by default.
    pub keep_going: bool,
}

/// The value of key 0: what the configuration is for.
const SOURCE: &str = "git";

impl Config {
    /// The configuration that keeps going.
    pub const fn keep_going() -> Self {
        Self { keep_going: true }
    }

    /// The canonical encoding. See the [module documentation](self).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut fields = vec![(0, Value::Text(SOURCE.to_owned()))];
        if self.keep_going {
            fields.push((1, Value::Bool(true)));
        }
        // A map of two keys in order, one level deep, always encodes.
        cbor::encode(&Value::Map(fields)).unwrap_or_default()
    }

    /// The hash of the configuration, to keep with an import's state. See the [module
    /// documentation](self).
    pub fn hash(&self) -> Hash {
        // The plain BLAKE3 hash, the one contents have.
        Hash::of(Domain::Content, &self.to_bytes())
    }
}
