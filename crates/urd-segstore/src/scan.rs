//! The scan of a segment: which frames in some bytes verify, and which bytes are damaged.
//!
//! This is the heart of recovery, kept apart from the code that reads files so that it can
//! be tested on its own: bytes in, frames and damaged ranges out.
//!
//! A frame **verifies** when it decodes with a good checksum (see [`urd_types::frame`]), its
//! tag is a type this version knows, its payload is not compressed, and its payload hashes
//! to its id in the domain of its type. Such a frame *is* the object with that id, wherever
//! it is found: indexing it can never return wrong data. Position proves nothing.
//!
//! The scan reads frame after frame. Where a frame doesn't verify, it searches forward for
//! the frame magic, tries to decode there, and goes on from the first frame that verifies;
//! the bytes it skipped are a **damaged range**. So damage hides nothing that follows it.
//!
//! A frame whose checksum is good but that this version can't check (a type it doesn't
//! know, or a compressed payload) is **foreign**: the scan steps over it whole, as it would
//! over an object, but the store never serves it. It is not damage, so that recovery never
//! cuts away frames that a later version wrote.
//!
//! A frame hidden inside another frame's payload (an object whose bytes hold a segment, say)
//! is only part of that payload while the outer frame verifies. Once the outer frame is
//! damaged, the search finds the inner one, and it is then a correct object in its own
//! right.
//!
//! The search costs up to a checksum of a whole frame at each place the magic appears after
//! damage, so it can be slow when the bytes that follow hold many false starts. It only runs
//! after damage.

use std::ops::Range;

use urd_types::Hash;
use urd_types::frame::{self, Codec, MAGIC};
use urd_types::object::ObjectType;

/// A frame found by a [`scan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found {
    /// Where the frame starts, counted from the start of the bytes scanned.
    pub offset: u64,
    /// The length of the whole frame, from its magic to its checksum.
    pub len: u64,
    /// The id the frame names.
    pub id: Hash,
    /// The tag of the frame's type.
    pub tag: u8,
}

impl Found {
    /// Where the frame ends: the offset of the byte after it.
    pub const fn end(&self) -> u64 {
        self.offset + self.len
    }
}

/// What a [`scan`] found. The frames of both lists and the damaged ranges cover the bytes
/// scanned exactly, without overlapping, and no two damaged ranges touch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    /// The frames that verify, in order.
    pub objects: Vec<Found>,
    /// The frames this version can't read, in order (see the [module documentation](self)).
    pub foreign: Vec<Found>,
    /// The damaged ranges, in order.
    pub damaged: Vec<Range<u64>>,
}

impl Scan {
    /// Where the last frame found ends, object or foreign; `0` if there is none.
    pub fn end_of_frames(&self) -> u64 {
        let last = |frames: &[Found]| frames.last().map_or(0, Found::end);
        last(&self.objects).max(last(&self.foreign))
    }
}

/// What the bytes at some place hold.
pub(crate) enum Check {
    /// A frame that verifies.
    Object(Found),
    /// A frame whose checksum is good, that this version can't read.
    Foreign(Found),
    /// Not a frame.
    Invalid,
}

/// What the frame at the start of `bytes` is. The offsets it reports are `0`.
pub(crate) fn check(bytes: &[u8]) -> Check {
    let Ok((frame, len)) = frame::decode(bytes) else {
        return Check::Invalid;
    };
    let found = Found {
        offset: 0,
        len: len as u64,
        id: frame.id,
        tag: frame.tag,
    };
    match ObjectType::from_tag(frame.tag) {
        Some(ty) if frame.codec == Codec::None => {
            if ty.hash(frame.payload) == frame.id {
                Check::Object(found)
            } else {
                Check::Invalid
            }
        }
        _ => Check::Foreign(found),
    }
}

/// The first place at or after `from` where the frame magic starts, if any.
fn next_magic(bytes: &[u8], from: usize) -> Option<usize> {
    let rest = bytes.get(from..)?;
    rest.windows(MAGIC.len())
        .position(|window| window == MAGIC)
        .map(|at| from + at)
}

/// Scans `bytes`: see the [module documentation](self). Offsets count from the start of
/// `bytes`.
pub fn scan(bytes: &[u8]) -> Scan {
    let mut scan = Scan::default();
    let mut damage_from: Option<usize> = None;
    let mut at = 0;
    while at < bytes.len() {
        let (list, found) = match check(&bytes[at..]) {
            Check::Object(found) => (&mut scan.objects, found),
            Check::Foreign(found) => (&mut scan.foreign, found),
            Check::Invalid => {
                damage_from.get_or_insert(at);
                at = next_magic(bytes, at + 1).unwrap_or(bytes.len());
                continue;
            }
        };
        if let Some(start) = damage_from.take() {
            scan.damaged.push(start as u64..at as u64);
        }
        list.push(Found {
            offset: at as u64,
            ..found
        });
        // A frame is at least its header and checksum long, so this moves forward.
        at += usize::try_from(found.len).unwrap_or(usize::MAX);
    }
    if let Some(start) = damage_from {
        scan.damaged.push(start as u64..bytes.len() as u64);
    }
    scan
}
