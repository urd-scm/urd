//! Laws of `merge`, checked on generated files.
//!
//! The three files are a base and two edited copies of it, made of lines drawn from a tiny
//! alphabet, so that repeated lines and colliding edits are common. Some lines end with
//! `\r\n`, some look like conflict markers, and each file may lack its final newline. Short
//! runs of arbitrary bytes check that nothing panics and that binary files are refused.
//!
//! Besides the laws, line merges are compared with a naive model, written the other way
//! round: it finds the base lines that both sides left unchanged, and merges what lies
//! between two of them. Every merge is also rendered, and its rendering cut back at the
//! marker lines.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::ops::Range;

use proptest::collection::vec;
use proptest::prelude::*;
use urd_text::{Chunk, Kind, Labels, Lines, Merge, TextError, diff, is_text, merge};

/// What a line holds before its newline. `a\r` makes a line that ends with `\r\n`.
const BODIES: [&[u8]; 8] = [
    b"a",
    b"b",
    b"c",
    b"a\r",
    b"",
    b"<<<<<<<",
    b"=======",
    b"|||||||| x",
];

/// The file made of the lines `picks` (indexes into [`BODIES`]), with or without a
/// newline after the last one.
fn build(picks: &[usize], final_newline: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    for &pick in picks {
        bytes.extend_from_slice(BODIES[pick]);
        bytes.push(b'\n');
    }
    if !final_newline {
        bytes.pop();
    }
    bytes
}

/// An edit of a list of lines: at a position, delete some lines, insert others.
type Edit = (usize, usize, Vec<usize>);

fn edits() -> impl Strategy<Value = Vec<Edit>> {
    vec(
        (any::<usize>(), 0usize..3, vec(0..BODIES.len(), 0..3)),
        0..4,
    )
}

/// `picks` with the edits applied one after the other.
fn edited(picks: &[usize], edits: &[Edit]) -> Vec<usize> {
    let mut out = picks.to_vec();
    for (pos, delete, insert) in edits {
        let pos = pos % (out.len() + 1);
        let end = (pos + delete).min(out.len());
        out.splice(pos..end, insert.iter().copied());
    }
    out
}

/// A base, and two copies of it edited apart.
fn three_files() -> impl Strategy<Value = (Vec<u8>, Vec<u8>, Vec<u8>)> {
    (
        vec(0..BODIES.len(), 0..20),
        edits(),
        edits(),
        any::<[bool; 3]>(),
    )
        .prop_map(|(base, left, right, newlines)| {
            (
                build(&base, newlines[0]),
                build(&edited(&base, &left), newlines[1]),
                build(&edited(&base, &right), newlines[2]),
            )
        })
}

/// Three files of the tiny alphabet that need not be related.
fn unrelated_files() -> impl Strategy<Value = (Vec<u8>, Vec<u8>, Vec<u8>)> {
    let file = || (vec(0..BODIES.len(), 0..12), any::<bool>()).prop_map(|(p, nl)| build(&p, nl));
    (file(), file(), file())
}

/// Short runs of bytes in which newlines, carriage returns and NUL bytes are common.
fn soup() -> impl Strategy<Value = Vec<u8>> {
    vec(prop::sample::select(&b"ab\n\r\0<=\xff"[..]), 0..24)
}

fn bytes() -> impl Strategy<Value = Vec<u8>> {
    vec(any::<u8>(), 0..48)
}

/// Whether `at` is a place where a line starts: the start of the file, or just after a
/// newline. The end of the file counts too.
fn at_line_start(file: &[u8], at: usize) -> bool {
    at == 0 || at == file.len() || file[at - 1] == b'\n'
}

/// The laws every merge obeys.
fn check_laws(base: &[u8], left: &[u8], right: &[u8], merged: &Merge<'_>) {
    assert_eq!(merged.base(), base);
    assert_eq!(merged.left(), left);
    assert_eq!(merged.right(), right);

    let (mut b, mut l, mut r) = (0, 0, 0);
    let mut content = Vec::new();
    let mut conflicts = 0;
    let mut previous: Option<Kind> = None;
    for chunk in merged.chunks() {
        // In step, contiguous and in order.
        assert_eq!(
            (chunk.base.start, chunk.left.start, chunk.right.start),
            (b, l, r),
            "{chunk:?}"
        );
        assert!(chunk.base.start <= chunk.base.end, "{chunk:?}");
        assert!(chunk.left.start <= chunk.left.end, "{chunk:?}");
        assert!(chunk.right.start <= chunk.right.end, "{chunk:?}");
        assert!(
            !(chunk.base.is_empty() && chunk.left.is_empty() && chunk.right.is_empty()),
            "an empty chunk: {chunk:?}"
        );
        // Chunks cut files between lines, and two chunks that follow each other differ in
        // kind.
        for (file, at) in [
            (base, chunk.base.start),
            (base, chunk.base.end),
            (left, chunk.left.start),
            (left, chunk.left.end),
            (right, chunk.right.start),
            (right, chunk.right.end),
        ] {
            assert!(at_line_start(file, at), "{chunk:?} cuts a line");
        }
        assert_ne!(previous, Some(chunk.kind), "{:?}", merged.chunks());
        previous = Some(chunk.kind);

        let bs = &base[chunk.base.clone()];
        let ls = &left[chunk.left.clone()];
        let rs = &right[chunk.right.clone()];
        match chunk.kind {
            Kind::Same => {
                assert_eq!(bs, ls);
                assert_eq!(bs, rs);
                content.extend_from_slice(bs);
            }
            Kind::Left => {
                assert_eq!(bs, rs);
                content.extend_from_slice(ls);
            }
            Kind::Right => {
                assert_eq!(bs, ls);
                content.extend_from_slice(rs);
            }
            Kind::Both => {
                assert_eq!(ls, rs);
                content.extend_from_slice(ls);
            }
            Kind::Conflict => {
                assert_ne!(ls, rs);
                conflicts += 1;
            }
        }
        (b, l, r) = (chunk.base.end, chunk.left.end, chunk.right.end);
    }
    // The chunks cover the three files.
    assert_eq!((b, l, r), (base.len(), left.len(), right.len()));
    assert_eq!(merged.conflicts(), conflicts);
    assert_eq!(merged.is_clean(), conflicts == 0);
    assert_eq!(merged.content(), (conflicts == 0).then_some(content));
}

/// A chunk as its kind and its slices of the three files.
type Texts = (Kind, Vec<u8>, Vec<u8>, Vec<u8>);

/// For each line of `base`, the line of `side` it matches if the diff leaves it unchanged.
fn matches(base: &Lines<'_>, side: &Lines<'_>) -> Vec<Option<u32>> {
    let mut matched = vec![None; base.len() as usize];
    let (mut b, mut s) = (0, 0);
    for hunk in diff(base, side) {
        while b < hunk.before.start {
            matched[b as usize] = Some(s);
            (b, s) = (b + 1, s + 1);
        }
        (b, s) = (hunk.before.end, hunk.after.end);
    }
    while b < base.len() {
        matched[b as usize] = Some(s);
        (b, s) = (b + 1, s + 1);
    }
    matched
}

/// The lines `range` of a file.
fn lines_of<'a>(lines: &Lines<'a>, range: Range<u32>) -> Vec<&'a [u8]> {
    range.map(|i| lines.get(i).unwrap()).collect()
}

/// A list of chunks being built, a `Same` chunk joined to the `Same` chunk before it.
#[derive(Default)]
struct Built(Vec<Texts>);

impl Built {
    fn push(&mut self, kind: Kind, base: &[&[u8]], left: &[&[u8]], right: &[&[u8]]) {
        let (base, left, right) = (base.concat(), left.concat(), right.concat());
        if base.is_empty() && left.is_empty() && right.is_empty() {
            return;
        }
        match self.0.last_mut() {
            Some((Kind::Same, b, l, r)) if kind == Kind::Same => {
                b.extend_from_slice(&base);
                l.extend_from_slice(&left);
                r.extend_from_slice(&right);
            }
            _ => self.0.push((kind, base, left, right)),
        }
    }
}

/// The line merge of three text files, the naive way: the base lines that both sides left
/// unchanged hold the files in step, and what lies between two of them is merged by the
/// rules of the crate documentation.
fn model(base: &[u8], left: &[u8], right: &[u8]) -> Vec<Texts> {
    let b = Lines::new(base).unwrap();
    let l = Lines::new(left).unwrap();
    let r = Lines::new(right).unwrap();
    let (left_match, right_match) = (matches(&b, &l), matches(&b, &r));
    let mut out = Built::default();
    // The first lines after the last base line that both sides left unchanged.
    let (mut pb, mut pl, mut pr) = (0, 0, 0);
    for i in 0..=b.len() {
        // The end of the files holds them in step too.
        let held = if i == b.len() {
            Some((l.len(), r.len()))
        } else {
            left_match[i as usize].zip(right_match[i as usize])
        };
        let Some((li, ri)) = held else { continue };
        let bs = lines_of(&b, pb..i);
        let ls = lines_of(&l, pl..li);
        let rs = lines_of(&r, pr..ri);
        let untouched = |matched: &[Option<u32>], side: &[&[u8]]| {
            (pb..i).all(|k| matched[k as usize].is_some()) && side.len() == bs.len()
        };
        let changed = (!untouched(&left_match, &ls), !untouched(&right_match, &rs));
        let kind = match changed {
            (false, false) => Kind::Same,
            (true, false) => Kind::Left,
            (false, true) => Kind::Right,
            _ if ls == rs => Kind::Both,
            _ if ls == bs => Kind::Right,
            _ if rs == bs => Kind::Left,
            _ => Kind::Conflict,
        };
        if kind == Kind::Conflict {
            let start = ls.iter().zip(&rs).take_while(|(x, y)| x == y).count();
            let (lrest, rrest) = (&ls[start..], &rs[start..]);
            let end = lrest
                .iter()
                .rev()
                .zip(rrest.iter().rev())
                .take_while(|(x, y)| x == y)
                .count();
            let (lmid, rmid) = (lrest.len() - end, rrest.len() - end);
            out.push(Kind::Both, &[], &ls[..start], &rs[..start]);
            out.push(Kind::Conflict, &bs, &lrest[..lmid], &rrest[..rmid]);
            out.push(Kind::Both, &[], &lrest[lmid..], &rrest[rmid..]);
        } else {
            out.push(kind, &bs, &ls, &rs);
        }
        if i < b.len() {
            out.push(
                Kind::Same,
                &lines_of(&b, i..i + 1),
                &lines_of(&l, li..li + 1),
                &lines_of(&r, ri..ri + 1),
            );
        }
        (pb, pl, pr) = (i + 1, li + 1, ri + 1);
    }
    out.0
}

/// The slices of the chunks of a merge.
fn texts(merged: &Merge<'_>) -> Vec<Texts> {
    merged
        .chunks()
        .iter()
        .map(|chunk| {
            (
                chunk.kind,
                merged.base()[chunk.base.clone()].to_vec(),
                merged.left()[chunk.left.clone()].to_vec(),
                merged.right()[chunk.right.clone()].to_vec(),
            )
        })
        .collect()
}

const LABELS: Labels<'static> = Labels {
    left: "left",
    base: "base",
    right: "right",
};

/// The length of the markers: 7, or one more than the longest run of one of `<|=>` that
/// starts a line of one of the files, when that run is 7 or longer.
fn marker_len(files: [&[u8]; 3]) -> usize {
    let longest = files
        .iter()
        .flat_map(|file| file.split(|&b| b == b'\n'))
        .map(|line| match line.first() {
            Some(&c @ (b'<' | b'|' | b'=' | b'>')) => line.iter().take_while(|&&b| b == c).count(),
            _ => 0,
        })
        .max()
        .unwrap_or(0);
    if longest >= 7 { longest + 1 } else { 7 }
}

/// The line ending of the markers: that of the first terminated line of the left side,
/// else of the right side, else of the base, else `\n`.
fn line_ending(left: &[u8], right: &[u8], base: &[u8]) -> &'static [u8] {
    for file in [left, right, base] {
        if let Some(at) = file.iter().position(|&b| b == b'\n') {
            return if at > 0 && file[at - 1] == b'\r' {
                b"\r\n"
            } else {
                b"\n"
            };
        }
    }
    b"\n"
}

/// A piece of a rendered merge: text outside conflicts, or a conflict's three sides.
#[derive(Debug, PartialEq, Eq)]
enum Piece {
    Text(Vec<u8>),
    Conflict {
        left: Vec<u8>,
        base: Vec<u8>,
        right: Vec<u8>,
    },
}

/// What the rendering of a merge must hold, piece by piece: the clean chunks between two
/// conflicts as one text, and each conflict's sides with a line ending added to a side
/// whose last line has none.
fn expected_pieces(merged: &Merge<'_>, eol: &[u8]) -> Vec<Piece> {
    let ended = |side: &[u8]| {
        let mut side = side.to_vec();
        if !side.is_empty() && !side.ends_with(b"\n") {
            side.extend_from_slice(eol);
        }
        side
    };
    let mut pieces = Vec::new();
    let mut text = Vec::new();
    for (kind, b, l, r) in texts(merged) {
        match kind {
            Kind::Same => text.extend_from_slice(&b),
            Kind::Left | Kind::Both => text.extend_from_slice(&l),
            Kind::Right => text.extend_from_slice(&r),
            Kind::Conflict => {
                pieces.push(Piece::Text(std::mem::take(&mut text)));
                pieces.push(Piece::Conflict {
                    left: ended(&l),
                    base: ended(&b),
                    right: ended(&r),
                });
            }
        }
    }
    pieces.push(Piece::Text(text));
    pieces
}

/// The rendering cut at its marker lines.
fn cut(rendered: &[u8], markers: [&[u8]; 4]) -> Vec<Piece> {
    let [open, mid, sep, close] = markers;
    let mut pieces = Vec::new();
    let mut current = Vec::new();
    let mut sides: Vec<Vec<u8>> = Vec::new();
    for line in rendered.split_inclusive(|&b| b == b'\n') {
        let expected = [open, mid, sep, close][sides.len()];
        if line == expected {
            sides.push(std::mem::take(&mut current));
            if sides.len() == 4 {
                let [text, left, base, right] = <[Vec<u8>; 4]>::try_from(sides).unwrap();
                pieces.push(Piece::Text(text));
                pieces.push(Piece::Conflict { left, base, right });
                sides = Vec::new();
            }
        } else {
            current.extend_from_slice(line);
        }
    }
    assert!(sides.is_empty(), "a conflict left open: {sides:?}");
    pieces.push(Piece::Text(current));
    pieces
}

/// The laws of the rendering: a clean merge renders as its content; otherwise the lines
/// that start with the opening marker count the conflicts, and cutting the rendering at
/// its marker lines gives back the clean text and each conflict's three sides.
fn check_render(merged: &Merge<'_>) {
    let rendered = merged.render(&LABELS).unwrap();
    if let Some(content) = merged.content() {
        assert_eq!(rendered, content);
        return;
    }
    let (base, left, right) = (merged.base(), merged.left(), merged.right());
    let len = marker_len([base, left, right]);
    let eol = line_ending(left, right, base);
    let marker = |c: u8, label: &str| {
        let mut line = vec![c; len];
        if !label.is_empty() {
            line.push(b' ');
            line.extend_from_slice(label.as_bytes());
        }
        line.extend_from_slice(eol);
        line
    };
    let open = marker(b'<', LABELS.left);
    let opening = rendered
        .split_inclusive(|&b| b == b'\n')
        .filter(|line| line.starts_with(&open[..len]))
        .count();
    assert_eq!(opening, merged.conflicts());
    let markers = [
        &open[..],
        &marker(b'|', LABELS.base)[..],
        &marker(b'=', "")[..],
        &marker(b'>', LABELS.right)[..],
    ];
    assert_eq!(cut(&rendered, markers), expected_pieces(merged, eol));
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

/// Every law of a merge of these three files, and of the merges derived from them: the
/// sides swapped, the same merge again, and the merges where a side is the base or both
/// sides are the same.
fn check(base: &[u8], left: &[u8], right: &[u8]) {
    let merged = merge(base, left, right);
    let mirror = merge(base, right, left);
    match (&merged, &mirror) {
        (Ok(merged), Ok(mirror)) => {
            check_laws(base, left, right, merged);
            check_laws(base, right, left, mirror);
            check_render(merged);
            check_render(mirror);
            // A line merge, when no whole-file case applies: as the model has it.
            if left != right && base != left && base != right {
                assert!([base, left, right].iter().all(|file| is_text(file)));
                assert_eq!(texts(merged), model(base, left, right));
            }
            // Symmetry.
            assert_eq!(mirror.chunks(), swapped(merged.chunks()));
            assert_eq!(mirror.content(), merged.content());
            assert_eq!(mirror.conflicts(), merged.conflicts());
        }
        (Err(error), Err(mirror_error)) => {
            assert_eq!(error, mirror_error);
            assert_eq!(*error, TextError::NotText);
            assert!([base, left, right].iter().any(|file| file.contains(&0)));
        }
        (merged, mirror) => assert_eq!(
            merged.is_ok(),
            mirror.is_ok(),
            "{merged:?} but swapped {mirror:?}"
        ),
    }
    // Deterministic.
    assert_eq!(merge(base, left, right), merged);

    // A side that is the base, or two equal sides: whatever the files hold.
    for x in [base, left, right] {
        let same = merge(base, x, x).unwrap();
        check_laws(base, x, x, &same);
        assert_eq!(same.content().as_deref(), Some(x));
    }
    assert_eq!(
        merge(base, base, right).unwrap().content().as_deref(),
        Some(right)
    );
    assert_eq!(
        merge(base, left, base).unwrap().content().as_deref(),
        Some(left)
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn laws_on_edited_copies((base, left, right) in three_files()) {
        check(&base, &left, &right);
    }

    #[test]
    fn laws_on_unrelated_files((base, left, right) in unrelated_files()) {
        check(&base, &left, &right);
    }

    #[test]
    fn laws_on_soup(base in soup(), left in soup(), right in soup()) {
        check(&base, &left, &right);
    }

    #[test]
    fn laws_on_any_bytes(base in bytes(), left in bytes(), right in bytes()) {
        check(&base, &left, &right);
    }
}
