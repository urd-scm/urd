//! A small reader of unified diffs, written apart from the writer, and the laws that every
//! diff `unified` gives must obey, checked with it.
//!
//! The property tests of this crate and its fuzz target `text_unified` share this file, so
//! that both check the same laws with the same reader.

#![allow(
    clippy::panic,
    clippy::expect_used,
    reason = "a broken law stops the test, with its reason"
)]

use std::ops::Range;

use urd_text::{Hunk, Lines, diff, unified};

/// The line that follows a line without a newline.
const NO_NEWLINE: &[u8] = b"\\ No newline at end of file\n";

/// What a line of a hunk is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tag {
    /// An unchanged line, written with a space.
    Same,
    /// A line of the old file only, written with `-`.
    Removed,
    /// A line of the new file only, written with `+`.
    Added,
}

/// A hunk, as read.
#[derive(Debug)]
pub(crate) struct ReadHunk {
    /// The numbers of the header for the old file: `S`, then `L`.
    pub(crate) old: (u64, u64),
    /// The numbers of the header for the new file.
    pub(crate) new: (u64, u64),
    /// The lines, each with its tag. A line keeps its newline, unless the marker said the
    /// file has none.
    pub(crate) lines: Vec<(Tag, Vec<u8>)>,
}

/// Reads a diff made of hunks only. Strict: anything the format doesn't allow is an error.
pub(crate) fn read(diff: &[u8]) -> Result<Vec<ReadHunk>, String> {
    if !diff.is_empty() && !diff.ends_with(b"\n") {
        return Err("the diff doesn't end with a newline".into());
    }
    let mut lines = diff.split_inclusive(|&b| b == b'\n').peekable();
    let mut hunks = Vec::new();
    while let Some(header) = lines.next() {
        let (old, new) = header_numbers(header)?;
        // The header says how many lines of each file follow.
        let (mut old_left, mut new_left) = (old.1, new.1);
        let mut body = Vec::new();
        while old_left > 0 || new_left > 0 {
            let line = lines.next().ok_or("the diff ends inside a hunk")?;
            let (&first, rest) = line.split_first().ok_or("an empty line")?;
            let tag = match first {
                b' ' => Tag::Same,
                b'-' => Tag::Removed,
                b'+' => Tag::Added,
                _ => return Err(format!("a line of a hunk: {}", line.escape_ascii())),
            };
            let too_many = || {
                format!(
                    "more lines than the header says, at {}",
                    line.escape_ascii()
                )
            };
            if tag != Tag::Added {
                old_left = old_left.checked_sub(1).ok_or_else(too_many)?;
            }
            if tag != Tag::Removed {
                new_left = new_left.checked_sub(1).ok_or_else(too_many)?;
            }
            let mut content = rest.to_vec();
            if lines.peek() == Some(&NO_NEWLINE) {
                lines.next();
                // The newline written for a line that has none.
                content.pop();
            }
            body.push((tag, content));
        }
        hunks.push(ReadHunk {
            old,
            new,
            lines: body,
        });
    }
    Ok(hunks)
}

/// The numbers of a header, `@@ -S,L +S,L @@`, with `L` 1 when `,L` is left out.
#[allow(clippy::type_complexity, reason = "two pairs of numbers")]
fn header_numbers(line: &[u8]) -> Result<((u64, u64), (u64, u64)), String> {
    let not_a_header = || format!("not a header: {}", line.escape_ascii());
    let inner = line
        .strip_prefix(b"@@ -")
        .and_then(|rest| rest.strip_suffix(b" @@\n"))
        .ok_or_else(not_a_header)?;
    let at = inner
        .windows(2)
        .position(|pair| pair == b" +")
        .ok_or_else(not_a_header)?;
    Ok((side(&inner[..at])?, side(&inner[at + 2..])?))
}

/// `S,L` or `S`.
fn side(text: &[u8]) -> Result<(u64, u64), String> {
    match text.iter().position(|&b| b == b',') {
        Some(at) => {
            let len = number(&text[at + 1..])?;
            if len == 1 {
                return Err("`,1` is written".into());
            }
            Ok((number(&text[..at])?, len))
        }
        None => Ok((number(text)?, 1)),
    }
}

/// A number in decimal, without a sign or leading zeros.
fn number(text: &[u8]) -> Result<u64, String> {
    let bad = || format!("not a number: {}", text.escape_ascii());
    if text.is_empty() || !text.iter().all(u8::is_ascii_digit) || text.len() > 1 && text[0] == b'0'
    {
        return Err(bad());
    }
    std::str::from_utf8(text)
        .map_err(|_| bad())?
        .parse()
        .map_err(|_| bad())
}

/// Applies hunks to the old file `old`, and gives the new file. Every number of every
/// header is checked against where the hunk falls in both files.
pub(crate) fn apply(old: &[u8], hunks: &[ReadHunk]) -> Result<Vec<u8>, String> {
    let old_lines: Vec<&[u8]> = old.split_inclusive(|&b| b == b'\n').collect();
    let mut new = NewFile::default();
    // The first line of the old file not taken yet.
    let mut at = 0;
    for hunk in hunks {
        // Where the hunk starts in the old file, counting from 0: an empty side names the
        // line before it.
        let start = match hunk.old {
            (start, 0) => start,
            (start, _) => start.checked_sub(1).ok_or("a hunk starts at line 0")?,
        };
        let start = usize::try_from(start).map_err(|e| e.to_string())?;
        if start < at || start > old_lines.len() {
            return Err(format!("a hunk at line {start}, after line {at}"));
        }
        for line in &old_lines[at..start] {
            new.push(line)?;
        }
        at = start;
        // The new file has as many lines before the hunk as were written.
        let new_start = match hunk.new.1 {
            0 => new.lines,
            _ => new.lines + 1,
        };
        if hunk.new.0 != new_start {
            return Err(format!(
                "a hunk says it starts at line {} of the new file, not {new_start}",
                hunk.new.0
            ));
        }
        for (tag, line) in &hunk.lines {
            if *tag != Tag::Added {
                if old_lines.get(at) != Some(&line.as_slice()) {
                    return Err(format!(
                        "line {} of the old file is not {}",
                        at + 1,
                        line.escape_ascii()
                    ));
                }
                at += 1;
            }
            if *tag != Tag::Removed {
                new.push(line)?;
            }
        }
    }
    for line in &old_lines[at..] {
        new.push(line)?;
    }
    Ok(new.bytes)
}

/// The new file, as `apply` writes it.
#[derive(Default)]
struct NewFile {
    bytes: Vec<u8>,
    /// How many lines are written.
    lines: u64,
    /// Whether the last line written has no newline, so that no line may follow it.
    ended: bool,
}

impl NewFile {
    fn push(&mut self, line: &[u8]) -> Result<(), String> {
        if self.ended {
            return Err(format!(
                "a line after a line without a newline: {}",
                line.escape_ascii()
            ));
        }
        self.bytes.extend_from_slice(line);
        self.lines += 1;
        self.ended = !line.ends_with(b"\n");
        Ok(())
    }
}

/// The number of lines in a range.
fn len(lines: &Range<u32>) -> u64 {
    u64::from(lines.end - lines.start)
}

/// Checks the laws of `unified(before, after, context)`, with the reader. Panics with the
/// law that fails.
pub(crate) fn check(before: &[u8], after: &[u8], context: u32) {
    let old = Lines::new(before).expect("a file of few lines");
    let new = Lines::new(after).expect("a file of few lines");
    let unified = unified(&old, &new, context);
    let bytes = unified.to_bytes();
    let show = || {
        format!(
            "context {context}\nbefore {}\nafter  {}\ndiff   {}",
            before.escape_ascii(),
            after.escape_ascii(),
            bytes.escape_ascii()
        )
    };
    let mut written = Vec::new();
    unified
        .write_to(&mut written)
        .expect("a Vec takes every byte");
    assert_eq!(written, bytes, "write_to and to_bytes differ\n{}", show());
    // A function of the two files and the context.
    let again = self::unified(&Lines::new(before).expect("cut once"), &new, context);
    assert_eq!(again, unified, "not a function of the files\n{}", show());

    assert_eq!(before == after, bytes.is_empty(), "{}", show());
    assert_eq!(unified.is_empty(), bytes.is_empty(), "{}", show());

    // Applying the diff to the old file gives the new one.
    let hunks = read(&bytes).unwrap_or_else(|why| panic!("{why}\n{}", show()));
    let applied = apply(before, &hunks).unwrap_or_else(|why| panic!("{why}\n{}", show()));
    assert_eq!(applied, after, "the diff applies wrongly\n{}", show());

    assert_eq!(unified.hunks().len(), hunks.len(), "{}", show());
    let c = u64::from(context);
    let mut changes = Vec::new();
    // The end of the previous hunk, and of its last change, in the old file.
    let mut previous: Option<(u32, u32)> = None;
    for (read, hunk) in hunks.iter().zip(unified.hunks()) {
        // The hunk's ranges are what its header says.
        let start = |(s, l): (u64, u64)| if l == 0 { s } else { s - 1 };
        assert_eq!(
            (start(read.old), read.old.1, start(read.new), read.new.1),
            (
                u64::from(hunk.before.start),
                len(&hunk.before),
                u64::from(hunk.after.start),
                len(&hunk.after)
            ),
            "{hunk:?}\n{}",
            show()
        );
        let (own, runs) = changes_of(read, hunk.before.start, hunk.after.start)
            .unwrap_or_else(|why| panic!("{why}\n{}", show()));
        assert_eq!(own, hunk.changes, "{}", show());

        // At most `context` unchanged lines at each end, and exactly `context` unless a file
        // starts or ends there. Between two changes of a hunk, at most `2 × context`.
        let (lead, trail) = (runs[0], runs[runs.len() - 1]);
        assert!(lead <= c && trail <= c, "too much context\n{}", show());
        if lead < c {
            let starts = hunk.before.start == 0 && hunk.after.start == 0;
            assert!(starts, "too little context before\n{}", show());
        }
        if trail < c {
            let ends = hunk.before.end == old.len() && hunk.after.end == new.len();
            assert!(ends, "too little context after\n{}", show());
        }
        for &run in &runs[1..runs.len() - 1] {
            let fits = run >= 1 && run <= 2 * c;
            assert!(fits, "a run of {run} inside a hunk\n{}", show());
        }

        // Hunks are in order, apart, and their changes more than `2 × context` apart.
        let (first, last) = (&own[0], &own[own.len() - 1]);
        if let Some((end, change_end)) = previous {
            assert!(hunk.before.start > end, "hunks touch\n{}", show());
            let between = u64::from(first.before.start - change_end);
            assert!(between > 2 * c, "hunks {between} lines apart\n{}", show());
        }
        previous = Some((hunk.before.end, last.before.end));
        changes.extend(own);
    }
    let diff = diff(&old, &new);
    assert_eq!(changes, diff, "not the changes of diff\n{}", show());
    let added = changes.iter().map(|change| len(&change.after)).sum();
    let removed = changes.iter().map(|change| len(&change.before)).sum();
    assert_eq!(
        (unified.added(), unified.removed()),
        (added, removed),
        "{}",
        show()
    );
}

/// What the lines of a hunk that starts at lines `o` and `n` of the two files say: its
/// changes, which are the runs of lines that are not unchanged, and the runs of unchanged
/// lines before, between and after them. An error if a change adds a line before it
/// removes one, or if there is no change.
fn changes_of(read: &ReadHunk, mut o: u32, mut n: u32) -> Result<(Vec<Hunk>, Vec<u64>), String> {
    let mut changes: Vec<Hunk> = Vec::new();
    let mut runs = vec![0];
    let mut in_change = false;
    for (tag, _) in &read.lines {
        if *tag == Tag::Same {
            in_change = false;
            (o, n) = (o + 1, n + 1);
            *runs.last_mut().expect("never empty") += 1;
            continue;
        }
        if !in_change {
            changes.push(Hunk {
                before: o..o,
                after: n..n,
            });
            runs.push(0);
            in_change = true;
        }
        let change = changes.last_mut().expect("just pushed");
        if *tag == Tag::Removed {
            if !change.after.is_empty() {
                return Err("an added line before a removed one".into());
            }
            o += 1;
            change.before.end = o;
        } else {
            n += 1;
            change.after.end = n;
        }
    }
    if changes.is_empty() {
        return Err("a hunk without a change".into());
    }
    Ok((changes, runs))
}
