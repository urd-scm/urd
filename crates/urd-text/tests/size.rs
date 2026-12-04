//! Merges of large files: two versions of a file of 200,000 lines, each with a thousand
//! edits scattered over it, then a file built to make the diff recurse deeply. The tests
//! read no clock and assert no time: the test harness reports how long they take.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_text::merge;

const LINES: usize = 200_000;
const EDITS: usize = 1000;

/// splitmix64: a fixed stream of well-mixed numbers, so the test is the same every run.
struct Numbers(u64);

impl Numbers {
    fn next(&mut self, below: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let z = z ^ (z >> 31);
        usize::try_from(z % u64::try_from(below).unwrap()).unwrap()
    }
}

/// How a side changes one line of the base.
enum Edit {
    Replace,
    Delete,
    InsertBefore,
}

/// The base cut into blocks of 100 lines; the left side edits one line in each even block,
/// the right side one line in each odd block, never the first or last two lines of a
/// block. So the edits of the two sides never touch, and the merge holds them all.
#[test]
fn two_versions_of_a_file_of_200_000_lines() {
    let block = LINES / (2 * EDITS);
    let mut numbers = Numbers(0x7e57);
    // For each base line, the edit made to it and the line it gets, if any.
    let mut edits: Vec<Option<(bool, Edit, String)>> = (0..LINES).map(|_| None).collect();
    for b in 0..2 * EDITS {
        let at = b * block + 1 + numbers.next(block - 3);
        let left = b % 2 == 0;
        let edit = match numbers.next(3) {
            0 => Edit::Replace,
            1 => Edit::Delete,
            _ => Edit::InsertBefore,
        };
        let side = if left { "left" } else { "right" };
        edits[at] = Some((left, edit, format!("{side} {b}\n")));
    }

    let (mut base, mut left, mut right, mut expected) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (i, edit) in edits.iter().enumerate() {
        let line = format!("line {i}\n");
        let line = line.as_bytes();
        base.extend_from_slice(line);
        let Some((on_left, edit, new)) = edit else {
            for file in [&mut left, &mut right, &mut expected] {
                file.extend_from_slice(line);
            }
            continue;
        };
        let new = new.as_bytes();
        let (edited, other) = if *on_left {
            (&mut left, &mut right)
        } else {
            (&mut right, &mut left)
        };
        other.extend_from_slice(line);
        for file in [edited, &mut expected] {
            match edit {
                Edit::Replace => file.extend_from_slice(new),
                Edit::Delete => {}
                Edit::InsertBefore => {
                    file.extend_from_slice(new);
                    file.extend_from_slice(line);
                }
            }
        }
    }

    let merged = merge(&base, &left, &right).unwrap();
    assert!(merged.is_clean());
    // An unchanged stretch before and after each edit.
    assert_eq!(merged.chunks().len(), 2 * (2 * EDITS) + 1);
    assert_eq!(merged.content(), Some(expected));
}

/// A file built to make the histogram diff recurse as deep as it can.
///
/// The two versions share runs of lines found nowhere else, each run one line longer than
/// the run before it, with one line that differs after each run. The diff splits the files
/// at the longest shared run, which is always the last, and recurses into all that comes
/// before it: once per run. Ordinary files give a few levels; this one gives `RUNS`.
#[test]
fn a_file_built_to_make_the_diff_recurse_still_merges() {
    const RUNS: u32 = 300;

    let (mut base, mut left) = (Vec::new(), Vec::new());
    let mut line = 0_u32;
    for run in 1..=RUNS {
        for _ in 0..run {
            let shared = format!("{line:x}\n");
            base.extend_from_slice(shared.as_bytes());
            left.extend_from_slice(shared.as_bytes());
            line += 1;
        }
        base.extend_from_slice(format!("base {run:x}\n").as_bytes());
        left.extend_from_slice(format!("left {run:x}\n").as_bytes());
    }
    // The right side adds a first line, with an unchanged line between it and the first
    // change of the left.
    let right = [b"first\n", base.as_slice()].concat();
    let expected = [b"first\n", left.as_slice()].concat();

    let merged = merge(&base, &left, &right).unwrap();
    assert!(merged.is_clean());
    // The right's line, then an unchanged run and a changed line, `RUNS` times.
    assert_eq!(merged.chunks().len(), 1 + 2 * RUNS as usize);
    assert_eq!(merged.content(), Some(expected));
}
