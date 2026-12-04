//! Three-way merges of untrusted files.
//!
//! `merge` must never panic, and every merge it gives must obey its laws: the chunks cut
//! the three files in step, without gaps, between lines; none is empty in all three; each
//! kind's slices are equal as the kind says; two chunks in a row differ in kind; the merge
//! is clean exactly when no chunk is a conflict, and its content is then the slices the
//! kinds take. Swapping the sides swaps `Left` and `Right` and changes nothing else. An
//! error only ever says that a file is binary, and only when one is. Rendering never
//! panics, and renders a clean merge as its content.
//!
//! The input is the three files, base, left and right, split at the first two pairs of
//! NUL bytes. A file may still hold a single NUL, which makes it binary.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_text::{Chunk, Kind, Labels, Merge, TEXT_PROBE_LEN, TextError, merge};

fuzz_target!(|bytes: &[u8]| {
    let (base, rest) = split(bytes);
    let (left, right) = split(rest);
    let merged = merge(base, left, right);
    let mirror = merge(base, right, left);
    match (&merged, &mirror) {
        (Ok(merged), Ok(mirror)) => {
            check(base, left, right, merged);
            check(base, right, left, mirror);
            assert_eq!(mirror.chunks(), swapped(merged.chunks()), "not symmetric");
            assert_eq!(mirror.content(), merged.content());
            // Only the whole-file cases answer for binary files.
            if left != right && base != left && base != right {
                assert!(!binary(base) && !binary(left) && !binary(right));
            }
        }
        (Err(error), Err(mirror_error)) => {
            assert_eq!(error, mirror_error);
            assert_eq!(*error, TextError::NotText);
            assert!(binary(base) || binary(left) || binary(right));
        }
        _ => panic!("{merged:?} but swapped {mirror:?}"),
    }
});

/// Whether a file is binary: a NUL byte among its first bytes.
fn binary(file: &[u8]) -> bool {
    file.iter().take(TEXT_PROBE_LEN).any(|&b| b == 0)
}

/// The bytes before the first pair of NUL bytes, and those after it; all of them and none
/// if there is no such pair.
fn split(bytes: &[u8]) -> (&[u8], &[u8]) {
    match bytes.windows(2).position(|pair| pair == b"\0\0") {
        Some(at) => (&bytes[..at], &bytes[at + 2..]),
        None => (bytes, &[]),
    }
}

/// The laws of one merge, and of its rendering.
fn check(base: &[u8], left: &[u8], right: &[u8], merged: &Merge<'_>) {
    let starts_line = |file: &[u8], at: usize| at == 0 || at == file.len() || file[at - 1] == b'\n';
    let (mut b, mut l, mut r) = (0, 0, 0);
    let mut content = Vec::new();
    let mut conflicts = 0;
    let mut previous = None;
    for chunk in merged.chunks() {
        assert_eq!(
            (chunk.base.start, chunk.left.start, chunk.right.start),
            (b, l, r),
            "chunks out of step: {chunk:?}"
        );
        (b, l, r) = (chunk.base.end, chunk.left.end, chunk.right.end);
        assert!(
            b <= base.len() && l <= left.len() && r <= right.len(),
            "{chunk:?}"
        );
        assert!(
            !(chunk.base.is_empty() && chunk.left.is_empty() && chunk.right.is_empty()),
            "an empty chunk"
        );
        for (file, range) in [
            (base, &chunk.base),
            (left, &chunk.left),
            (right, &chunk.right),
        ] {
            assert!(
                starts_line(file, range.start) && starts_line(file, range.end),
                "{chunk:?}"
            );
        }
        assert_ne!(
            previous,
            Some(chunk.kind),
            "two {:?} chunks in a row",
            chunk.kind
        );
        previous = Some(chunk.kind);

        let (bs, ls, rs) = (
            &base[chunk.base.clone()],
            &left[chunk.left.clone()],
            &right[chunk.right.clone()],
        );
        match chunk.kind {
            Kind::Same => {
                assert!(bs == ls && bs == rs, "{chunk:?}");
                content.extend_from_slice(bs);
            }
            Kind::Left => {
                assert_eq!(bs, rs, "{chunk:?}");
                content.extend_from_slice(ls);
            }
            Kind::Right => {
                assert_eq!(bs, ls, "{chunk:?}");
                content.extend_from_slice(rs);
            }
            Kind::Both => {
                assert_eq!(ls, rs, "{chunk:?}");
                content.extend_from_slice(ls);
            }
            Kind::Conflict => {
                assert_ne!(ls, rs, "{chunk:?}");
                conflicts += 1;
            }
        }
    }
    assert_eq!(
        (b, l, r),
        (base.len(), left.len(), right.len()),
        "the chunks fall short"
    );
    assert_eq!(merged.conflicts(), conflicts);
    assert_eq!(merged.is_clean(), conflicts == 0);
    let content = (conflicts == 0).then_some(content);
    assert_eq!(merged.content(), content);

    let labels = Labels {
        left: "left",
        base: "base",
        right: "right",
    };
    let rendered = merged
        .render(&labels)
        .expect("the labels hold no line break");
    if let Some(content) = content {
        assert_eq!(rendered, content);
    }
}

/// The chunks of a merge, with the sides swapped.
fn swapped(chunks: &[Chunk]) -> Vec<Chunk> {
    chunks
        .iter()
        .map(|chunk| Chunk {
            kind: match chunk.kind {
                Kind::Left => Kind::Right,
                Kind::Right => Kind::Left,
                kind => kind,
            },
            base: chunk.base.clone(),
            left: chunk.right.clone(),
            right: chunk.left.clone(),
        })
        .collect()
}
