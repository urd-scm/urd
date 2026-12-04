//! Transactions, their outcomes, and the checks a transaction must pass on its own.
//!
//! A transaction is plain data, so that it can be logged, sent to another machine and applied
//! there with the same result. [`Txn::validate`] looks at the transaction alone, never at the
//! state: whether a transaction is valid is the same everywhere and at any time.

use std::collections::BTreeMap;
use std::fmt;

/// A key: 1 to [`Limits::max_key_len`] bytes, compared bytewise.
pub type Key = Vec<u8>;

/// A value: at most [`Limits::max_value_len`] bytes, possibly none.
pub type Value = Vec<u8>;

/// The number of bytes an [`Write::Append`] adds after its prefix: the revision, big-endian.
pub const APPEND_SUFFIX_LEN: usize = 8;

/// The key that a [`Write::Append`] of `prefix` writes when it commits at `revision`: the
/// prefix followed by the revision as 8 big-endian bytes.
///
/// Keys compare bytewise, so the entries appended under one prefix sort in the order of their
/// revisions, which is the order of their commits.
///
/// ```
/// assert_eq!(urd_meta::append_key(b"log/", 258), b"log/\0\0\0\0\0\0\x01\x02");
/// ```
pub fn append_key(prefix: &[u8], revision: u64) -> Key {
    let mut key = Vec::with_capacity(prefix.len() + APPEND_SUFFIX_LEN);
    key.extend_from_slice(prefix);
    key.extend_from_slice(&revision.to_be_bytes());
    key
}

/// A conditional transaction: if every condition holds, apply every write, all or nothing.
///
/// See the crate documentation for the rules.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Txn {
    /// What must hold of the state before the transaction, for it to apply.
    pub conditions: Vec<Cond>,
    /// What the transaction changes if it applies. No key may be written twice.
    pub writes: Vec<Write>,
}

/// A condition on the state before a transaction.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Cond {
    /// The key has no value.
    Absent(Key),
    /// The key has a value, and its version is this one: no transaction wrote the key since
    /// the one that gave it this version.
    VersionEq(Key, u64),
}

impl Cond {
    /// The key the condition is about.
    pub fn key(&self) -> &[u8] {
        match self {
            Self::Absent(key) | Self::VersionEq(key, _) => key,
        }
    }
}

/// A change a transaction makes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Write {
    /// Sets the key's value; the key's version becomes the transaction's revision.
    Put(Key, Value),
    /// Removes the key, if it has a value.
    Delete(Key),
    /// Puts `value` at the key [`append_key`]`(prefix, revision)`, where `revision` is the
    /// transaction's own: the way to write logs.
    Append {
        /// What the key starts with.
        prefix: Key,
        /// The value to put.
        value: Value,
    },
}

/// What applying a valid transaction did.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Outcome {
    /// Every condition held, and the writes are applied.
    Committed {
        /// The revision of the store after the transaction: the transaction's own if it wrote
        /// anything, else the revision it found.
        revision: u64,
    },
    /// Some condition failed, and nothing changed.
    Conflict {
        /// The positions, in [`Txn::conditions`], of every condition that failed, in order.
        failed: Vec<usize>,
    },
}

/// The limits on a transaction. [`Limits::default`] gives the usual ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Limits {
    /// The longest key, in bytes. Keys are at least one byte long.
    pub max_key_len: usize,
    /// The longest value, in bytes.
    pub max_value_len: usize,
    /// The most conditions and writes a transaction may have, together.
    pub max_ops: usize,
    /// The most bytes a transaction may carry: the lengths of every key, prefix and value in
    /// it, added up.
    pub max_txn_bytes: usize,
}

impl Default for Limits {
    /// Keys of at most 1,024 bytes, values of at most 1 MiB, 1,024 conditions and writes,
    /// and 4 MiB in all.
    fn default() -> Self {
        Self {
            max_key_len: 1024,
            max_value_len: 1 << 20,
            max_ops: 1024,
            max_txn_bytes: 4 << 20,
        }
    }
}

/// Where in a transaction something is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Part {
    /// The condition at this position.
    Condition(usize),
    /// The write at this position.
    Write(usize),
}

impl fmt::Display for Part {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Condition(i) => write!(f, "condition {i}"),
            Self::Write(i) => write!(f, "write {i}"),
        }
    }
}

/// Why a transaction is invalid. An invalid transaction changes nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InvalidTxn {
    /// More conditions and writes than [`Limits::max_ops`].
    TooManyOps {
        /// How many the transaction has.
        count: usize,
        /// The limit.
        max: usize,
    },
    /// A key is empty, or longer than [`Limits::max_key_len`].
    KeyLength {
        /// Where the key is.
        at: Part,
        /// Its length.
        len: usize,
        /// The limit.
        max: usize,
    },
    /// A value is longer than [`Limits::max_value_len`].
    ValueTooLong {
        /// The write that holds it.
        at: usize,
        /// Its length.
        len: usize,
        /// The limit.
        max: usize,
    },
    /// An [`Write::Append`]'s prefix leaves no room for the revision in a key of at most
    /// [`Limits::max_key_len`] bytes.
    PrefixTooLong {
        /// The write.
        at: usize,
        /// The prefix's length.
        len: usize,
        /// The longest prefix allowed: [`Limits::max_key_len`] less [`APPEND_SUFFIX_LEN`].
        max: usize,
    },
    /// More bytes than [`Limits::max_txn_bytes`].
    TooLarge {
        /// How many the transaction carries.
        bytes: usize,
        /// The limit.
        max: usize,
    },
    /// Two writes write the same key: the same key, or two appends with the same prefix, or,
    /// found only when the transaction commits, an append whose key another write names.
    KeyWrittenTwice {
        /// The first of the two writes.
        first: usize,
        /// The second.
        second: usize,
    },
}

impl fmt::Display for InvalidTxn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::TooManyOps { count, max } => write!(
                f,
                "{count} conditions and writes, more than the {max} allowed"
            ),
            Self::KeyLength { at, len, max } => {
                write!(f, "{at}: a key of {len} bytes, not between 1 and {max}")
            }
            Self::ValueTooLong { at, len, max } => {
                write!(f, "write {at}: a value of {len} bytes, more than {max}")
            }
            Self::PrefixTooLong { at, len, max } => write!(
                f,
                "write {at}: an append prefix of {len} bytes, more than {max}"
            ),
            Self::TooLarge { bytes, max } => {
                write!(f, "a transaction of {bytes} bytes, more than {max}")
            }
            Self::KeyWrittenTwice { first, second } => {
                write!(f, "writes {first} and {second} write the same key")
            }
        }
    }
}

impl std::error::Error for InvalidTxn {}

impl Txn {
    /// A transaction with these conditions and writes.
    pub fn new(conditions: Vec<Cond>, writes: Vec<Write>) -> Self {
        Self { conditions, writes }
    }

    /// The bytes the transaction carries: the lengths of every key, prefix and value in it.
    pub fn size(&self) -> usize {
        let conditions = self.conditions.iter().map(|c| c.key().len());
        let writes = self.writes.iter().map(|w| match w {
            Write::Put(key, value) | Write::Append { prefix: key, value } => {
                key.len().saturating_add(value.len())
            }
            Write::Delete(key) => key.len(),
        });
        conditions
            .chain(writes)
            .fold(0, |total: usize, n| total.saturating_add(n))
    }

    /// Checks the transaction alone against `limits`: sizes, counts, and that no key is
    /// written twice. Returns the first problem found.
    ///
    /// One case can only be found when the transaction commits, and is not checked here: an
    /// append whose key, once the revision is known, is a key that another write of the
    /// transaction names.
    ///
    /// # Errors
    ///
    /// The [`InvalidTxn`] that says what is wrong.
    pub fn validate(&self, limits: &Limits) -> Result<(), InvalidTxn> {
        let count = self.conditions.len().saturating_add(self.writes.len());
        if count > limits.max_ops {
            return Err(InvalidTxn::TooManyOps {
                count,
                max: limits.max_ops,
            });
        }
        for (i, cond) in self.conditions.iter().enumerate() {
            check_key(cond.key(), Part::Condition(i), limits)?;
        }
        // The first write of each key, and of each append prefix.
        let mut keys: BTreeMap<&[u8], usize> = BTreeMap::new();
        let mut prefixes: BTreeMap<&[u8], usize> = BTreeMap::new();
        for (i, write) in self.writes.iter().enumerate() {
            let (seen, key) = match write {
                Write::Put(key, value) => {
                    check_key(key, Part::Write(i), limits)?;
                    check_value(value, i, limits)?;
                    (&mut keys, key)
                }
                Write::Delete(key) => {
                    check_key(key, Part::Write(i), limits)?;
                    (&mut keys, key)
                }
                Write::Append { prefix, value } => {
                    let max = limits.max_key_len.saturating_sub(APPEND_SUFFIX_LEN);
                    if prefix.len() > max || limits.max_key_len < APPEND_SUFFIX_LEN {
                        return Err(InvalidTxn::PrefixTooLong {
                            at: i,
                            len: prefix.len(),
                            max,
                        });
                    }
                    check_value(value, i, limits)?;
                    (&mut prefixes, prefix)
                }
            };
            if let Some(&first) = seen.get(key.as_slice()) {
                return Err(InvalidTxn::KeyWrittenTwice { first, second: i });
            }
            seen.insert(key, i);
        }
        let bytes = self.size();
        if bytes > limits.max_txn_bytes {
            return Err(InvalidTxn::TooLarge {
                bytes,
                max: limits.max_txn_bytes,
            });
        }
        Ok(())
    }
}

fn check_key(key: &[u8], at: Part, limits: &Limits) -> Result<(), InvalidTxn> {
    if key.is_empty() || key.len() > limits.max_key_len {
        return Err(InvalidTxn::KeyLength {
            at,
            len: key.len(),
            max: limits.max_key_len,
        });
    }
    Ok(())
}

fn check_value(value: &[u8], at: usize, limits: &Limits) -> Result<(), InvalidTxn> {
    if value.len() > limits.max_value_len {
        return Err(InvalidTxn::ValueTooLong {
            at,
            len: value.len(),
            max: limits.max_value_len,
        });
    }
    Ok(())
}
