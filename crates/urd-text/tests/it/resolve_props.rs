//! Laws of the resolver, checked on generated files.
//!
//! The files are made as those of the laws of `merge`: a base and two edited copies of it,
//! of lines drawn from a tiny alphabet, so that repeated lines and colliding edits are
//! common.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::BTreeSet;

use proptest::collection::vec;
use proptest::prelude::*;
use std::fmt::Write as _;

use urd_text::{Labels, Ladder, Resolution, merge};

/// What a line holds before its newline.
const BODIES: [&[u8]; 7] = [b"a", b"b", b"c", b"d", b"", b"x\r", b"======="];

const LABELS: Labels<'static> = Labels {
    left: "ours",
    base: "base",
    right: "theirs",
};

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

type Edit = (usize, usize, Vec<usize>);

fn edits() -> impl Strategy<Value = Vec<Edit>> {
    vec(
        (any::<usize>(), 0usize..3, vec(0..BODIES.len(), 0..4)),
        0..5,
    )
}

fn edited(picks: &[usize], edits: &[Edit]) -> Vec<usize> {
    let mut out = picks.to_vec();
    for (pos, delete, insert) in edits {
        let pos = pos % (out.len() + 1);
        let end = (pos + delete).min(out.len());
        out.splice(pos..end, insert.iter().copied());
    }
    out
}

/// A base, and two copies of it edited apart; some edits are made on both sides alike.
fn three_files() -> impl Strategy<Value = (Vec<u8>, Vec<u8>, Vec<u8>)> {
    (
        vec(0..BODIES.len(), 0..24),
        edits(),
        edits(),
        edits(),
        any::<[bool; 3]>(),
    )
        .prop_map(|(base, both, left, right, newlines)| {
            let shared = edited(&base, &both);
            (
                build(&base, newlines[0]),
                build(&edited(&shared, &left), newlines[1]),
                build(&edited(&shared, &right), newlines[2]),
            )
        })
}

/// `picks` with the edits applied one after the other, each line inserted a new one
/// numbered from `fresh` on.
fn edited_fresh(picks: &[usize], edits: &[Edit], fresh: &mut usize) -> Vec<usize> {
    let mut out = picks.to_vec();
    for (pos, delete, insert) in edits {
        let pos = pos % (out.len() + 1);
        let end = (pos + delete).min(out.len());
        let new: Vec<usize> = insert
            .iter()
            .map(|_| {
                *fresh += 1;
                *fresh
            })
            .collect();
        out.splice(pos..end, new);
    }
    out
}

/// A base of lines that differ from each other, and two copies of it edited apart, each
/// line they insert new; some edits are made on both sides alike. No file repeats a line,
/// so there is one way only to align two of them.
fn distinct_files() -> impl Strategy<Value = (Vec<u8>, Vec<u8>, Vec<u8>)> {
    (0usize..24, edits(), edits(), edits()).prop_map(|(len, both, left, right)| {
        let base: Vec<usize> = (0..len).collect();
        let mut fresh = 1000;
        let shared = edited_fresh(&base, &both, &mut fresh);
        let ours = edited_fresh(&shared, &left, &mut fresh);
        let theirs = edited_fresh(&shared, &right, &mut fresh);
        let text = |picks: &[usize]| {
            let mut text = String::new();
            for n in picks {
                let _ = writeln!(text, "line {n}");
            }
            text.into_bytes()
        };
        (text(&base), text(&ours), text(&theirs))
    })
}

/// The lines of `file`.
fn lines(file: &[u8]) -> impl Iterator<Item = &[u8]> {
    file.split_inclusive(|&b| b == b'\n')
}

/// Whether every line of `out` is a line of one of `files`, or a marker line of `LABELS`.
fn invents_nothing(out: &[u8], files: [&[u8]; 3]) -> bool {
    let known: BTreeSet<&[u8]> = files.iter().flat_map(|file| lines(file)).collect();
    lines(out).all(|line| {
        known.contains(line)
            || b"<|=>".iter().any(|&c| {
                line.len() >= 7 && line.iter().take(7).all(|&b| b == c)
            })
            // A side's last line without its newline gets the markers' line ending inside
            // a conflict.
            || [&b"\r\n"[..], b"\n"]
                .iter()
                .any(|eol| line.strip_suffix(*eol).is_some_and(|bare| known.contains(bare)))
    })
}

fn resolve(base: &[u8], ours: &[u8], theirs: &[u8]) -> Resolution {
    Ladder::default().resolve("f", base, ours, theirs).unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// Step 1 invents no line: what it writes, settled or not, is made of the lines of the
    /// three files and markers.
    #[test]
    fn realign_invents_nothing((base, ours, theirs) in three_files()) {
        let resolution = resolve(&base, &ours, &theirs);
        let out = resolution.render(&LABELS).unwrap();
        prop_assert!(invents_nothing(&out, [&base, &ours, &theirs]));
    }

    /// A clean line merge is the resolution, and nothing is said to be settled.
    #[test]
    fn a_clean_merge_is_left_alone((base, ours, theirs) in three_files()) {
        let plain = merge(&base, &ours, &theirs).unwrap();
        let resolution = resolve(&base, &ours, &theirs);
        if plain.is_clean() {
            prop_assert_eq!(resolution.content(), plain.content());
            prop_assert!(resolution.settled().is_empty());
        }
    }

    /// The sides may be swapped: the same conflicts are settled, into the same lines.
    #[test]
    fn realign_is_symmetric((base, ours, theirs) in three_files()) {
        let one = resolve(&base, &ours, &theirs);
        let other = resolve(&base, &theirs, &ours);
        prop_assert_eq!(one.content(), other.content());
        prop_assert_eq!(one.conflicts(), other.conflicts());
        prop_assert_eq!(one.settled(), other.settled());
        for (a, b) in one.hunks().zip(other.hunks()) {
            prop_assert_eq!(a.base, b.base);
            prop_assert_eq!(a.ours, b.theirs);
            prop_assert_eq!(a.theirs, b.ours);
        }
    }

    /// What step 1 settles holds both sides' changes: merged again with either side, by
    /// the line merge and step 1, the result is clean and is itself. That holds of files
    /// that can be aligned one way only: where lines repeat, the line merge itself may
    /// align a side with its own merge otherwise than with the base.
    #[test]
    fn realign_keeps_both_sides((base, ours, theirs) in distinct_files()) {
        let resolution = resolve(&base, &ours, &theirs);
        if let Some(content) = resolution.content() {
            for side in [&ours, &theirs] {
                let again = resolve(&base, side, &content);
                prop_assert_eq!(again.content(), Some(content.clone()));
            }
        }
    }

    /// Step 1 never makes more conflicting lines than the line merge left: each conflict
    /// it leaves is a part of one the line merge made.
    #[test]
    fn realign_only_narrows((base, ours, theirs) in three_files()) {
        let plain = merge(&base, &ours, &theirs).unwrap();
        let resolution = resolve(&base, &ours, &theirs);
        let size = |b: &[u8], o: &[u8], t: &[u8]| b.len() + o.len() + t.len();
        let before: usize = plain
            .chunks()
            .iter()
            .filter(|c| c.kind == urd_text::Kind::Conflict)
            .map(|c| c.base.len() + c.left.len() + c.right.len())
            .sum();
        let after: usize = resolution.hunks().map(|h| size(h.base, h.ours, h.theirs)).sum();
        prop_assert!(after <= before);
        prop_assert_eq!(resolution.is_clean(), resolution.conflicts() == 0);
    }
}

/// The file a person commits after `resolution`: each conflict left replaced by the lines
/// `choice` picks for it (our side, their side, both, or none), the settled lines as they
/// are; and what took each conflict's place.
fn committed(resolution: &Resolution, choices: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
    let labels = Labels {
        left: "",
        base: "",
        right: "",
    };
    // The rendering, cut at its markers, gives the settled lines between the conflicts.
    let rendered = resolution.render(&labels).unwrap();
    let mut out = Vec::new();
    let mut picked = Vec::new();
    let mut hunks = resolution.hunks();
    let mut state = 0; // 0: settled lines, 1: ours, 2: base, 3: theirs
    for line in lines(&rendered) {
        let marker = |c: u8| line.len() >= 7 && line.iter().take(7).all(|&b| b == c);
        match state {
            0 if marker(b'<') => {
                let hunk = hunks.next().unwrap();
                let choice = choices.get(picked.len()).copied().unwrap_or(0) % 4;
                let lines = match choice {
                    0 => hunk.ours.to_vec(),
                    1 => hunk.theirs.to_vec(),
                    2 => [hunk.ours, hunk.theirs].concat(),
                    _ => Vec::new(),
                };
                out.extend_from_slice(&lines);
                picked.push(lines);
                state = 1;
            }
            1 if marker(b'|') => state = 2,
            2 if marker(b'=') => state = 3,
            3 if marker(b'>') => state = 0,
            0 => out.extend_from_slice(line),
            _ => {}
        }
    }
    (out, picked)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// What is learned from a committed file is what took each conflict's place, never
    /// lines read at another place; where no line repeats, every conflict is learned.
    #[test]
    fn learning_reads_what_took_each_place(
        (base, ours, theirs) in distinct_files(),
        choices in vec(any::<u8>(), 0..8),
    ) {
        let plain = Resolution::of_merge(&merge(&base, &ours, &theirs).unwrap());
        let (file, picked) = committed(&plain, &choices);
        let learned = plain.learn(&file);
        prop_assert_eq!(learned.len(), plain.conflicts());
        for (learned, (hunk, picked)) in learned.iter().zip(plain.hunks().zip(&picked)) {
            prop_assert_eq!(&learned.base[..], hunk.base);
            prop_assert_eq!(&learned.ours[..], hunk.ours);
            prop_assert_eq!(&learned.theirs[..], hunk.theirs);
            prop_assert_eq!(&learned.resolution, picked);
        }
    }

    /// Wherever lines repeat, a learned resolution is still lines of the committed file,
    /// and is learned only for a conflict of the resolution.
    #[test]
    fn learning_reads_lines_of_the_committed_file(
        (base, ours, theirs) in three_files(),
        choices in vec(any::<u8>(), 0..8),
    ) {
        let plain = Resolution::of_merge(&merge(&base, &ours, &theirs).unwrap());
        let (file, _) = committed(&plain, &choices);
        let learned = plain.learn(&file);
        prop_assert!(learned.len() <= plain.conflicts());
        for learned in &learned {
            prop_assert!(file.windows(learned.resolution.len().max(1)).any(|w| w == &learned.resolution[..]) || learned.resolution.is_empty());
            prop_assert!(plain.hunks().any(|h| h.base == &learned.base[..] && h.ours == &learned.ours[..] && h.theirs == &learned.theirs[..]));
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// The rule `union` invents no line either: what it settles is lines of the sides.
    #[test]
    fn union_invents_nothing((base, ours, theirs) in three_files()) {
        let (attributes, errors) = urd_text::Attributes::parse(b"* union\n");
        prop_assert!(errors.is_empty());
        let ladder = Ladder { attributes: Some(&attributes), ..Ladder::default() };
        let resolution = ladder.resolve("f", &base, &ours, &theirs).unwrap();
        let out = resolution.render(&LABELS).unwrap();
        prop_assert!(invents_nothing(&out, [&base, &ours, &theirs]));
    }
}
