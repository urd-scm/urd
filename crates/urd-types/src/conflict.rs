//! Conflicts: what the sides of a merge hold at a path where they disagree.
//!
//! When the work of a workspace is rebased onto a newer base and a file both sides changed
//! does not merge, the disagreement is kept as data rather than refusing the rebase: a
//! [`Conflict`] names the file at the base and the file on each side, and says how they
//! disagree ([`Kind`]). A changeset holds it at its path as a file change of its own kind
//! ([`FileChange::Conflict`](crate::changeset::FileChange::Conflict)), and its tree holds an
//! entry of its own kind ([`Entry::Conflict`](crate::tree::Entry::Conflict)), so that the
//! conflicted path stays in its tree, listed, until someone resolves it. Such a changeset
//! lives in a workspace alone: no ref ever takes one.
//!
//! A conflict names files, never their bytes: the contents of each side are stored as any
//! file's, in the namespace of the path. A reader reads a conflict with the rights it reads
//! the path's contents with.
//!
//! # Rules
//!
//! Checked by [`Conflict::validate`], and when decoding:
//!
//! - there are [`SIDES`] sides, ours (the work rebased) then theirs (what it is rebased
//!   onto);
//! - at least one side holds a file, the two sides differ, and neither holds what the base
//!   holds (else a side's change would settle it);
//! - the kind agrees with the sides: [`Kind::BothChanged`] has a base and two files,
//!   [`Kind::AddedTwice`] two files and no base, [`Kind::ChangedAndRemoved`] a base and one
//!   side that holds nothing; every other kind two files, with or without a base.
//!
//! # Encoding
//!
//! An object of tag `0x12`, hashed in its own domain ([`ConflictId`]), whose payload is a
//! map:
//!
//! | Key | Field   | Value                                                         |
//! |----:|---------|---------------------------------------------------------------|
//! | 0   | `base`  | a file; omitted when the base holds nothing at the path       |
//! | 1   | `sides` | list of [`SIDES`] entries, ours then theirs: a file, or `{}`  |
//! | 2   | `kind`  | the number of the kind (see [`Kind`])                         |
//!
//! A file is a map {0: content id, 1: size, 2: kind}, as a file change writes one, its kind
//! 0 regular, 1 executable, 2 symlink; a side that holds nothing is the empty map, as a
//! deletion is. The list of sides leaves room for merges of more sides, which this version
//! does not make or read.
//!
//! A conflict is at most [`MAX_LEN`] bytes: the decoder refuses longer bytes before it
//! reads them.
//!
//! [`ConflictId`]: crate::id::ConflictId

use std::fmt;

use crate::cbor::Value;
use crate::changeset::FileKind;
use crate::id::{ConflictKind, ContentId};
use crate::object::{self, Object, ObjectError, ObjectType};
use crate::schema::{self, MapBuilder, MapReader};
use crate::tree::File;

/// How many sides a conflict has: ours and theirs.
pub const SIDES: usize = 2;

/// The most bytes a conflict takes, its envelope included: a base and two sides, each of
/// the largest size, take 152.
pub const MAX_LEN: usize = 256;

/// What the sides of a merge hold at a path where they disagree. See the
/// [module documentation](self).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Conflict {
    /// The file at the base, if the base held one at the path.
    pub base: Option<File>,
    /// The file on each side, ours then theirs; `None` for a side that holds nothing at the
    /// path.
    pub sides: Vec<Option<File>>,
    /// How the sides disagree.
    pub kind: Kind,
}

/// How the sides of a conflict disagree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Both sides changed the file, and its lines do not merge.
    BothChanged,
    /// Both sides added a file where the base held none, and they do not merge.
    AddedTwice,
    /// One side changed the file, the other removed it.
    ChangedAndRemoved,
    /// Both sides changed the kind of the file (regular, executable, a link), differently;
    /// or both changed a link.
    KindChanged,
    /// Both sides changed a file that is not text, or that the rules merge whole.
    Binary,
    /// Both sides changed a file one version of which is larger than a merge takes.
    TooLarge,
    /// Both sides changed the file, and the time to merge ran out before it was merged.
    TimeLimit,
    /// Both sides changed a file that a command makes again, which runs only where
    /// commands may run.
    NeedsCommand,
}

impl Kind {
    /// The number this kind is encoded as.
    pub const fn code(self) -> u64 {
        match self {
            Self::BothChanged => 0,
            Self::AddedTwice => 1,
            Self::ChangedAndRemoved => 2,
            Self::KindChanged => 3,
            Self::Binary => 4,
            Self::TooLarge => 5,
            Self::TimeLimit => 6,
            Self::NeedsCommand => 7,
        }
    }

    /// The kind encoded as `code`, if this version of Urd knows it.
    pub const fn from_code(code: u64) -> Option<Self> {
        match code {
            0 => Some(Self::BothChanged),
            1 => Some(Self::AddedTwice),
            2 => Some(Self::ChangedAndRemoved),
            3 => Some(Self::KindChanged),
            4 => Some(Self::Binary),
            5 => Some(Self::TooLarge),
            6 => Some(Self::TimeLimit),
            7 => Some(Self::NeedsCommand),
            _ => None,
        }
    }

    /// The word for this kind, as a person reads it: `both-changed`, `added-twice`...
    pub const fn word(self) -> &'static str {
        match self {
            Self::BothChanged => "both-changed",
            Self::AddedTwice => "added-twice",
            Self::ChangedAndRemoved => "changed-and-removed",
            Self::KindChanged => "kind-changed",
            Self::Binary => "binary",
            Self::TooLarge => "too-large",
            Self::TimeLimit => "time-limit",
            Self::NeedsCommand => "needs-command",
        }
    }
}

impl Kind {
    /// Whether a working copy shows the sides of a conflict of this kind whole, each in a
    /// file beside the path ([`OURS_SUFFIX`], [`THEIRS_SUFFIX`]), rather than between
    /// markers in one file at the path: for files that are not text, too large to merge, of
    /// kinds that differ, or whose merge ran out of time.
    pub const fn shown_whole(self) -> bool {
        matches!(
            self,
            Self::KindChanged | Self::Binary | Self::TooLarge | Self::TimeLimit
        )
    }
}

/// What a working copy adds to the name of a conflicted file for the file of our side,
/// when it shows the sides whole.
pub const OURS_SUFFIX: &str = ".~ours";

/// What a working copy adds to the name of a conflicted file for the file of their side,
/// when it shows the sides whole.
pub const THEIRS_SUFFIX: &str = ".~theirs";

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.word())
    }
}

// The keys of a conflict's fields.
const BASE: u64 = 0;
const SIDES_KEY: u64 = 1;
const KIND: u64 = 2;

impl Conflict {
    /// The conflict of `kind` at a path that holds `base` at the base, `ours` on our side
    /// and `theirs` on theirs. It is not checked: see [`validate`](Self::validate).
    pub fn new(kind: Kind, base: Option<File>, ours: Option<File>, theirs: Option<File>) -> Self {
        Self {
            base,
            sides: vec![ours, theirs],
            kind,
        }
    }

    /// The file on our side, the work rebased, if it holds one.
    pub fn ours(&self) -> Option<File> {
        self.sides.first().copied().flatten()
    }

    /// The file on their side, what the work is rebased onto, if it holds one.
    pub fn theirs(&self) -> Option<File> {
        self.sides.get(1).copied().flatten()
    }

    /// Checks the rules of conflicts (see the [module documentation](self)).
    ///
    /// # Errors
    ///
    /// [`ObjectError::Malformed`], naming the rule broken.
    pub fn validate(&self) -> Result<(), ObjectError> {
        let [ours, theirs] = self.sides.as_slice() else {
            return Err(ObjectError::Malformed("conflict sides"));
        };
        if ours.is_none() && theirs.is_none() {
            return Err(ObjectError::Malformed("conflict without a side"));
        }
        if ours == theirs {
            return Err(ObjectError::Malformed("conflict of equal sides"));
        }
        if self.base.is_some() && (*ours == self.base || *theirs == self.base) {
            return Err(ObjectError::Malformed("conflict side that is its base"));
        }
        let both = ours.is_some() && theirs.is_some();
        let agrees = match self.kind {
            Kind::BothChanged => self.base.is_some() && both,
            Kind::AddedTwice => self.base.is_none() && both,
            Kind::ChangedAndRemoved => self.base.is_some() && !both,
            Kind::KindChanged
            | Kind::Binary
            | Kind::TooLarge
            | Kind::TimeLimit
            | Kind::NeedsCommand => both,
        };
        if !agrees {
            return Err(ObjectError::Malformed("conflict kind"));
        }
        Ok(())
    }

    fn value(&self) -> Value {
        MapBuilder::new()
            .optional(BASE, self.base.as_ref().map(file_value))
            .field(
                SIDES_KEY,
                Value::Array(
                    self.sides
                        .iter()
                        .map(|side| side_value(side.as_ref()))
                        .collect(),
                ),
            )
            .field(KIND, Value::Unsigned(self.kind.code()))
            .build()
    }

    fn from_value(value: Value) -> Result<Self, ObjectError> {
        let mut map = MapReader::new(value, "conflict")?;
        // A base written as the empty map reads as none, and is refused as not canonical:
        // none is written by omitting the field.
        let base = map
            .optional(BASE)?
            .map(|base| side_from_value(base, "conflict base"))
            .transpose()?
            .flatten();
        let sides = schema::array(map.required(SIDES_KEY)?, "conflict sides")?;
        // A list of more sides than any conflict has is refused before it is read.
        if sides.len() != SIDES {
            return Err(ObjectError::Malformed("conflict sides"));
        }
        let sides = sides
            .into_iter()
            .map(|side| side_from_value(side, "conflict side"))
            .collect::<Result<_, _>>()?;
        let kind = schema::unsigned(&map.required(KIND)?, "conflict kind")?;
        let kind = Kind::from_code(kind).ok_or(ObjectError::Malformed("conflict kind"))?;
        map.finish()?;
        Ok(Self { base, sides, kind })
    }
}

impl Object for Conflict {
    const TYPE: ObjectType = ObjectType::Conflict;
    type Kind = ConflictKind;

    fn to_bytes(&self) -> Vec<u8> {
        object::encode(Self::TYPE, &self.value())
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, ObjectError> {
        if bytes.len() > MAX_LEN {
            return Err(ObjectError::Malformed("conflict length"));
        }
        let conflict = object::decode(bytes, Self::from_value)?;
        conflict.validate()?;
        Ok(conflict)
    }
}

/// A file: {0: content id, 1: size, 2: kind}.
fn file_value(file: &File) -> Value {
    MapBuilder::new()
        .field(0, schema::hash_value(file.content.hash()))
        .field(1, Value::Unsigned(file.size))
        .field(2, Value::Unsigned(file.kind.code()))
        .build()
}

/// A side: a file, or the empty map for none.
fn side_value(side: Option<&File>) -> Value {
    side.map_or_else(|| Value::Map(Vec::new()), file_value)
}

/// A side, or the base: a file, or none for the empty map.
fn side_from_value(value: Value, what: &'static str) -> Result<Option<File>, ObjectError> {
    if value == Value::Map(Vec::new()) {
        return Ok(None);
    }
    read_file(value, what).map(Some)
}

fn read_file(value: Value, what: &'static str) -> Result<File, ObjectError> {
    let mut map = MapReader::new(value, what)?;
    let content = schema::hash(map.required(0)?, "conflict file content id")?;
    let size = schema::unsigned(&map.required(1)?, "conflict file size")?;
    let kind = schema::unsigned(&map.required(2)?, "conflict file kind")?;
    let kind = FileKind::from_code(kind).ok_or(ObjectError::Malformed("conflict file kind"))?;
    map.finish()?;
    Ok(File {
        content: ContentId::from_hash(content),
        size,
        kind,
    })
}
