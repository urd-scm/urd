//! Specification of the scan of a segment, a pure function from bytes to the frames that
//! verify and the ranges that are damaged.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::ops::Range;

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::Index;
use urd_segstore::scan::{Found, Scan, scan};
use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame};
use urd_types::object::ObjectType;

/// The types objects are generated with.
const TYPES: [ObjectType; 4] = [
    ObjectType::Content,
    ObjectType::Chunk,
    ObjectType::Changeset,
    ObjectType::Tree,
];

/// The frame of the object of type `ty` whose bytes are `bytes`.
fn object(ty: ObjectType, bytes: &[u8]) -> Vec<u8> {
    let frame = Frame {
        id: ty.hash(bytes),
        tag: ty.tag(),
        codec: Codec::None,
        raw_len: u32::try_from(bytes.len()).unwrap(),
        payload: bytes,
    };
    let mut out = Vec::new();
    frame::encode(&frame, &mut out).unwrap();
    out
}

/// A frame whose checksum is good, with any fields.
fn raw_frame(id: Hash, tag: u8, codec: Codec, raw_len: u32, payload: &[u8]) -> Vec<u8> {
    let frame = Frame {
        id,
        tag,
        codec,
        raw_len,
        payload,
    };
    let mut out = Vec::new();
    frame::encode(&frame, &mut out).unwrap();
    out
}

/// A tag that no type of this version has.
fn unknown_tag() -> u8 {
    (0..=u8::MAX)
        .find(|&tag| ObjectType::from_tag(tag).is_none())
        .unwrap()
}

/// A list of one damaged range.
fn only(range: Range<u64>) -> Vec<Range<u64>> {
    std::iter::once(range).collect()
}

/// A frame laid out in a segment: where it is, and what it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Placed {
    offset: u64,
    len: u64,
    id: Hash,
    tag: u8,
}

impl Placed {
    fn end(&self) -> u64 {
        self.offset + self.len
    }

    /// As the scan finds it: a frame whole, its raw length that of its payload.
    fn found(&self) -> Found {
        let overhead = (frame::HEADER_LEN + frame::TRAILER_LEN) as u64;
        Found {
            offset: self.offset,
            len: self.len,
            id: self.id,
            tag: self.tag,
            raw_len: u32::try_from(self.len - overhead).unwrap(),
        }
    }
}

/// Frames one after another, and where each is.
fn lay_out(objects: &[(ObjectType, Vec<u8>)]) -> (Vec<u8>, Vec<Placed>) {
    let mut bytes = Vec::new();
    let mut placed = Vec::new();
    for (ty, payload) in objects {
        let frame = object(*ty, payload);
        placed.push(Placed {
            offset: bytes.len() as u64,
            len: frame.len() as u64,
            id: ty.hash(payload),
            tag: ty.tag(),
        });
        bytes.extend_from_slice(&frame);
    }
    (bytes, placed)
}

fn objects() -> impl Strategy<Value = Vec<(ObjectType, Vec<u8>)>> {
    vec(
        (
            prop::sample::select(TYPES.to_vec()),
            vec(any::<u8>(), 0..300),
        ),
        0..12,
    )
}

/// Checks what holds of every scan: every frame reported is in the bytes where it says and
/// verifies, and the frames and the damaged ranges cover the bytes exactly, each damaged
/// range as long as it can be.
fn check_scan(bytes: &[u8], scan: &Scan) -> Result<(), TestCaseError> {
    for found in &scan.objects {
        let at = usize::try_from(found.offset).unwrap();
        let (frame, len) = frame::decode(&bytes[at..]).unwrap();
        prop_assert_eq!(len as u64, found.len);
        prop_assert_eq!(frame.id, found.id);
        prop_assert_eq!(frame.tag, found.tag);
        prop_assert_eq!(frame.codec, Codec::None);
        let ty = ObjectType::from_tag(frame.tag).unwrap();
        prop_assert_eq!(ty.hash(frame.payload), frame.id);
    }
    for found in &scan.foreign {
        let at = usize::try_from(found.offset).unwrap();
        let (frame, len) = frame::decode(&bytes[at..]).unwrap();
        prop_assert_eq!(len as u64, found.len);
        prop_assert!(ObjectType::from_tag(frame.tag).is_none() || frame.codec != Codec::None);
    }
    let mut pieces: Vec<(Range<u64>, bool)> = scan
        .objects
        .iter()
        .chain(&scan.foreign)
        .map(|f| (f.offset..f.end(), false))
        .chain(scan.damaged.iter().map(|r| (r.clone(), true)))
        .collect();
    pieces.sort_by_key(|(range, _)| range.start);
    let mut at = 0;
    let mut last_damaged = false;
    for (range, damaged) in pieces {
        prop_assert_eq!(range.start, at, "a gap or an overlap at {}", at);
        prop_assert!(range.start < range.end, "an empty piece at {}", at);
        prop_assert!(
            !(damaged && last_damaged),
            "two damaged ranges side by side at {}",
            at
        );
        at = range.end;
        last_damaged = damaged;
    }
    prop_assert_eq!(at, bytes.len() as u64);
    Ok(())
}

/// One kind of damage.
#[derive(Clone, Debug)]
enum Damage {
    Flip { at: Index, mask: u8 },
    Zero { at: Index, len: usize },
    Remove { at: Index, len: usize },
    Cut { at: Index },
    AppendZeros { len: usize },
}

fn damage() -> impl Strategy<Value = Damage> {
    prop_oneof![
        (any::<Index>(), 1..=u8::MAX).prop_map(|(at, mask)| Damage::Flip { at, mask }),
        (any::<Index>(), 1..200_usize).prop_map(|(at, len)| Damage::Zero { at, len }),
        (any::<Index>(), 1..200_usize).prop_map(|(at, len)| Damage::Remove { at, len }),
        any::<Index>().prop_map(|at| Damage::Cut { at }),
        (1..600_usize).prop_map(|len| Damage::AppendZeros { len }),
    ]
}

/// Applies `damage` to `bytes`, and keeps track of the frames it leaves untouched: `None`
/// for a frame it touched, else where the frame is now.
fn apply(damage: &Damage, bytes: &mut Vec<u8>, frames: &mut [Option<Placed>]) {
    let touch = |frames: &mut [Option<Placed>], range: Range<u64>| {
        for slot in frames.iter_mut() {
            if slot.is_some_and(|f| f.offset < range.end && range.start < f.end()) {
                *slot = None;
            }
        }
    };
    if bytes.is_empty() {
        if let Damage::AppendZeros { len } = damage {
            bytes.resize(*len, 0);
        }
        return;
    }
    match damage {
        Damage::Flip { at, mask } => {
            let i = at.index(bytes.len());
            bytes[i] ^= mask;
            touch(frames, i as u64..i as u64 + 1);
        }
        Damage::Zero { at, len } => {
            let start = at.index(bytes.len());
            let end = (start + len).min(bytes.len());
            bytes[start..end].fill(0);
            touch(frames, start as u64..end as u64);
        }
        Damage::Remove { at, len } => {
            let start = at.index(bytes.len());
            let end = (start + len).min(bytes.len());
            bytes.drain(start..end);
            touch(frames, start as u64..end as u64);
            let removed = (end - start) as u64;
            for frame in frames.iter_mut().flatten() {
                if frame.offset >= end as u64 {
                    frame.offset -= removed;
                }
            }
        }
        Damage::Cut { at } => {
            let cut = at.index(bytes.len());
            bytes.truncate(cut);
            touch(frames, cut as u64..u64::MAX);
        }
        Damage::AppendZeros { len } => bytes.resize(bytes.len() + len, 0),
    }
}

#[test]
fn nothing_is_found_in_nothing() {
    assert_eq!(scan(&[]), Scan::default());
}

#[test]
fn a_frame_cut_short_at_the_end_is_damage_to_the_end() {
    let (mut bytes, placed) = lay_out(&[
        (ObjectType::Content, b"one".to_vec()),
        (ObjectType::Chunk, vec![7; 100]),
    ]);
    bytes.truncate(bytes.len() - 10);
    let found = scan(&bytes);
    assert_eq!(found.objects, [placed[0].found()]);
    assert_eq!(found.damaged, only(placed[1].offset..bytes.len() as u64));
}

#[test]
fn zeros_after_the_frames_are_damage() {
    let (mut bytes, placed) = lay_out(&[(ObjectType::Content, b"one".to_vec())]);
    bytes.resize(bytes.len() + 700, 0);
    let found = scan(&bytes);
    assert_eq!(found.objects, [placed[0].found()]);
    assert_eq!(found.damaged, only(placed[0].end()..bytes.len() as u64));
}

#[test]
fn a_frame_whose_bytes_do_not_hash_to_its_id_is_damage() {
    let good = object(ObjectType::Content, b"good");
    // The checksum is right, but the id is another object's.
    let lie = raw_frame(
        ObjectType::Content.hash(b"other"),
        ObjectType::Content.tag(),
        Codec::None,
        4,
        b"good",
    );
    // The id is the bytes' hash, but in the domain of another type.
    let wrong_type = raw_frame(
        ObjectType::Content.hash(b"good"),
        ObjectType::Chunk.tag(),
        Codec::None,
        4,
        b"good",
    );
    let bytes = [good.clone(), lie.clone(), wrong_type, good.clone()].concat();
    let found = scan(&bytes);
    assert_eq!(found.objects.len(), 2);
    assert_eq!(found.objects[1].offset, (bytes.len() - good.len()) as u64);
    let damaged_end = (bytes.len() - good.len()) as u64;
    assert_eq!(found.damaged, only(good.len() as u64..damaged_end));
    assert_eq!(found.foreign, []);
}

#[test]
fn frames_this_version_cannot_read_are_stepped_over_not_damaged() {
    let first = object(ObjectType::Content, b"first");
    // Compressed with a dictionary: this version can't check its bytes against its id.
    let compressed = raw_frame(
        Hash::from_bytes([1; 32]),
        ObjectType::Content.tag(),
        Codec::ZstdDict,
        1000,
        b"no dictionary here",
    );
    // A type this version doesn't know.
    let unknown = raw_frame(
        Hash::from_bytes([2; 32]),
        unknown_tag(),
        Codec::None,
        3,
        b"new",
    );
    let last = object(ObjectType::Tree, b"last");
    let bytes = [first.clone(), compressed.clone(), unknown.clone(), last].concat();
    let found = scan(&bytes);
    check_scan(&bytes, &found).unwrap();
    assert_eq!(found.objects.len(), 2);
    assert_eq!(found.damaged, []);
    let foreign: Vec<(u64, Hash)> = found.foreign.iter().map(|f| (f.offset, f.id)).collect();
    assert_eq!(
        foreign,
        [
            (first.len() as u64, Hash::from_bytes([1; 32])),
            (
                (first.len() + compressed.len()) as u64,
                Hash::from_bytes([2; 32])
            )
        ]
    );
}

proptest! {
    #[test]
    fn frames_one_after_another_are_all_found(objects in objects()) {
        let (bytes, placed) = lay_out(&objects);
        let found = scan(&bytes);
        let expected: Vec<Found> = placed.iter().map(Placed::found).collect();
        prop_assert_eq!(&found.objects, &expected);
        prop_assert!(found.damaged.is_empty());
        prop_assert!(found.foreign.is_empty());
        check_scan(&bytes, &found)?;
    }

    #[test]
    fn damage_never_hides_the_frames_it_does_not_touch(
        objects in objects(),
        damages in vec(damage(), 1..4),
    ) {
        let (mut bytes, placed) = lay_out(&objects);
        let mut frames: Vec<Option<Placed>> = placed.into_iter().map(Some).collect();
        for damage in &damages {
            apply(damage, &mut bytes, &mut frames);
        }
        let found = scan(&bytes);
        check_scan(&bytes, &found)?;
        for frame in frames.iter().flatten() {
            prop_assert!(
                found.objects.contains(&frame.found()),
                "the untouched frame at {} is not found", frame.offset
            );
        }
    }

    #[test]
    fn arbitrary_bytes_never_panic(bytes in vec(any::<u8>(), 0..2048)) {
        let found = scan(&bytes);
        check_scan(&bytes, &found)?;
    }

    #[test]
    fn arbitrary_bytes_around_the_magic_never_panic(
        parts in vec((vec(any::<u8>(), 0..64), any::<bool>()), 0..16),
    ) {
        // Random bytes rarely hold the magic: here they often do, so that the scan tries
        // to decode at many places.
        let mut bytes = Vec::new();
        for (part, magic) in parts {
            bytes.extend_from_slice(&part);
            if magic {
                bytes.extend_from_slice(&frame::MAGIC);
            }
        }
        let found = scan(&bytes);
        check_scan(&bytes, &found)?;
    }

    #[test]
    fn a_frame_hidden_in_a_payload_is_found_only_once_its_outer_frame_is_damaged(
        before in objects(),
        after in objects(),
        inner_type in prop::sample::select(TYPES.to_vec()),
        inner_bytes in vec(any::<u8>(), 0..200),
        outer_type in prop::sample::select(TYPES.to_vec()),
        prefix in vec(any::<u8>(), 0..50),
        suffix in vec(any::<u8>(), 0..50),
        at in any::<Index>(),
        mask in 1..=u8::MAX,
    ) {
        let inner = object(inner_type, &inner_bytes);
        let outer_bytes = [prefix.clone(), inner.clone(), suffix].concat();
        let (head, head_frames) = lay_out(&before);
        let outer = object(outer_type, &outer_bytes);
        let (tail, tail_frames) = lay_out(&after);
        let mut bytes = [head.clone(), outer.clone(), tail].concat();
        let outer_start = head.len();
        let inner_start = outer_start + frame::HEADER_LEN + prefix.len();
        let inner_range = inner_start..inner_start + inner.len();

        // Intact, the outer frame is the object, and what it holds is only its bytes.
        let found = scan(&bytes);
        check_scan(&bytes, &found)?;
        prop_assert_eq!(found.objects.len(), before.len() + 1 + after.len());
        prop_assert!(found.objects.iter().all(|f| f.offset != inner_start as u64));

        // Damage the outer frame anywhere but in the inner one.
        let outside: Vec<usize> = (outer_start..outer_start + outer.len())
            .filter(|i| !inner_range.contains(i))
            .collect();
        bytes[outside[at.index(outside.len())]] ^= mask;
        let found = scan(&bytes);
        check_scan(&bytes, &found)?;
        let inner_found = Found {
            offset: inner_start as u64,
            len: inner.len() as u64,
            id: inner_type.hash(&inner_bytes),
            tag: inner_type.tag(),
            raw_len: u32::try_from(inner_bytes.len()).unwrap(),
        };
        prop_assert!(found.objects.contains(&inner_found));
        prop_assert!(found.objects.iter().all(|f| f.id != outer_type.hash(&outer_bytes)));
        let shift = (head.len() + outer.len()) as u64;
        for frame in head_frames.iter().chain(&tail_frames.iter().map(|f| Placed {
            offset: f.offset + shift,
            ..*f
        }).collect::<Vec<_>>()) {
            prop_assert!(found.objects.contains(&frame.found()));
        }
    }
}
