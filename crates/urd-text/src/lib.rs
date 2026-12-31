//! Text files as lines: the line diff, unified diffs, the three-way merge, and conflict
//! markers.
//!
//! A file changed on both sides of a merge needs a three-way merge: given the common
//! ancestor (the *base*) and two new versions (*left* and *right*), make the version that
//! holds both sets of edits, or say exactly where they collide. This crate does that, line
//! by line. It also shows what changed between two versions of a file, as a unified diff.
//!
//! It knows only bytes. It reads no file and knows nothing of changesets or trees:
//! bytes go in, a value comes out. The bytes may come from anyone, so every function here
//! accepts any input, never panics, and always ends.
//!
//! # Lines and text
//!
//! A **line** is a run of bytes that ends with `\n`, the `\n` included. The last line of a
//! file may lack it. An empty file has no lines, and no line is empty. `\r` is an ordinary
//! byte: `a\r\n` and `a\n` are different lines. Nothing is decoded, so a file need not be
//! valid UTF-8. [`Lines`] cuts a file into lines, numbered from 0 with `u32`; a file with
//! more than [`MAX_LINES`] lines is refused with an error, never truncated.
//!
//! A file is **text** if its first [`TEXT_PROBE_LEN`] (8,000) bytes hold no NUL byte, and
//! binary otherwise: see [`is_text`]. The line diff accepts any bytes.
//!
//! # The line diff
//!
//! [`diff`]`(before, after)` gives the list of [`Hunk`]s that turn `before` into `after`.
//! Each hunk replaces a range of lines of `before` by a range of lines of `after`. Either
//! range may be empty, for an insertion or a deletion, but not both.
//!
//! - **The law**: replacing every hunk's `before` lines by its `after` lines turns `before`
//!   into `after`, byte for byte.
//! - Hunks come in order and don't overlap. Two hunks never touch: between two hunks there
//!   is at least one unchanged line, and changes with no unchanged line between them are
//!   one hunk.
//! - The lines between two hunks are the same lines on both sides.
//!
//! The diff is the histogram diff of the `imara-diff` crate: it matches the least frequent
//! lines first, which tends to keep unique lines such as function headers in place. Where
//! a hunk could sit at several places with the same effect (inserting a line into a run of
//! equal lines, say), it is moved where an indentation heuristic puts it, as a reader would
//! expect. Lines are numbered in the order they first appear before they are compared, so
//! the hunks are a function of the two files alone: the hash table used to number them
//! affects only the speed.
//!
//! # The merge
//!
//! [`merge`]`(base, left, right)` merges the two sides into a [`Merge`].
//!
//! ## Whole-file cases first
//!
//! These come before the text test, so they answer for binary files too:
//!
//! | If | The result is |
//! |---|---|
//! | `left == right` | that content: both sides made the same change, or none |
//! | `base == left` | `right` |
//! | `base == right` | `left` |
//!
//! Otherwise, if one of the three files is not text, the merge fails with
//! [`TextError::NotText`], which the caller usually turns into a conflict.
//!
//! ## The line merge
//!
//! 1. Diff the base against each side: `diff(base, left)` and `diff(base, right)`.
//! 2. Walk both lists of hunks in the order of the base, and group them into **changed
//!    regions**: two hunks are in the same region when their base ranges overlap *or
//!    touch*. So a region ends only where at least one line of the base is unchanged on
//!    both sides. This holds for empty ranges too: an insertion before base line `p`
//!    touches a hunk that ends or starts at `p`, and another insertion at `p`.
//! 3. For each region, let `B`, `L` and `R` be its lines in the base, the left and the
//!    right. A side's lines that no hunk of that side changed are the base's lines.
//!
//!    | The region has hunks from | Kind | The merge takes |
//!    |---|---|---|
//!    | the left only | [`Left`](Kind::Left) | `L` |
//!    | the right only | [`Right`](Kind::Right) | `R` |
//!    | both, and `L == R` | [`Both`](Kind::Both) | `L` |
//!    | both, and `L == B` | [`Right`](Kind::Right) | `R` |
//!    | both, and `R == B` | [`Left`](Kind::Left) | `L` |
//!    | both, otherwise | [`Conflict`](Kind::Conflict) | nothing: the sides collide |
//!
//! 4. The lines between regions are unchanged on both sides: [`Same`](Kind::Same).
//! 5. **Each conflict is narrowed.** The longest run of lines that `L` and `R` share at
//!    their start, then the longest they share at the end of what remains, are agreed by
//!    both sides: they leave the conflict and become `Both` chunks before and after it,
//!    with no base lines. `B` stays whole inside the conflict. Narrowing only trims: a
//!    conflict stays a conflict, even when a trimmed side is now empty or equal to `B`.
//!
//! Changes that touch are a conflict even when they don't overlap. That is deliberate: two
//! edits with no unchanged line between them are too close to combine blindly.
//!
//! ## The result
//!
//! A [`Merge`] is a list of [`Chunk`]s that cut the three files in step, each a [`Kind`]
//! and a range of bytes in each file. For every input the merge accepts:
//!
//! - The chunks' base ranges follow each other without gaps, in order, and cover the base
//!   exactly. The same holds for the left and right ranges. No chunk is empty in all three
//!   files, chunks cut files only between lines, and two chunks that follow each other
//!   differ in kind.
//! - `Same`: the three slices are equal. `Left`: the base slice equals the right slice.
//!   `Right`: the base slice equals the left slice. `Both`: the left slice equals the right
//!   slice. `Conflict`: the left slice differs from the right slice.
//! - The merge is **clean** when no chunk is a conflict. Its content is then the slices the
//!   chunks' kinds take, concatenated: see [`Merge::content`].
//! - A whole-file case gives a single chunk over the whole files, or none for three empty
//!   files.
//!
//! And for all files:
//!
//! - `merge(b, x, x)` is clean and gives `x`; `merge(b, b, y)` gives `y`; `merge(b, x, b)`
//!   gives `x`.
//! - **Symmetry**: `merge(b, r, l)` is `merge(b, l, r)` with the sides swapped: the same
//!   chunks with `Left` and `Right` exchanged, and the same content.
//! - **Determinism**: the result is a function of the three files. No hash map order, no
//!   randomness and no clock reach it.
//! - **Totality**: any three byte strings give a merge or an error. Nothing panics. Code
//!   in this crate doesn't recurse; the histogram diff does, on ever smaller parts of the
//!   files (see [Cost](#cost)). Index arithmetic is checked: if a diff ever contradicted itself, which a
//!   correct diff never does, the merge would make the whole files one conflict rather
//!   than drop an edit.
//!
//! # Cost
//!
//! On files that people write, the diff and the merge take time and memory in proportion
//! to the size of the files: a fraction of a second for hundreds of thousands of lines.
//!
//! The worst case is worse, as it is for every diff of this family. On two files of `n`
//! lines built for it, the histogram diff takes about `n × √n` steps and recurses about
//! `√n` deep: seconds for a million lines, minutes for a few million, and a level of
//! recursion costs some hundreds of bytes of stack. Nothing here bounds that. A caller
//! that merges files from people it doesn't trust must bound their size itself, and treat
//! a larger file as it treats a binary one.
//!
//! # Rendering conflicts
//!
//! [`Merge::render`] writes a merge as one file, with the usual conflict markers. A clean
//! merge renders as its content. Otherwise the chunks that aren't conflicts are written as
//! the merge takes them, and each conflict as:
//!
//! ```text
//! <<<<<<< {left label}
//! {left lines}
//! ||||||| {base label}
//! {base lines}
//! =======
//! {right lines}
//! >>>>>>> {right label}
//! ```
//!
//! - **Labels** are given by the caller, as [`Labels`]. A label that holds `\n` or `\r` is
//!   refused with [`TextError::LineBreakInLabel`]. An empty label writes the marker alone,
//!   with no space after it.
//! - **The length of the markers** is 7, or more when a line of the files could be taken
//!   for a marker: one more than the longest run of one of `<`, `|`, `=` and `>` that
//!   starts a line of any of the three files, when that run is 7 or longer. The length is
//!   the same for the whole rendering, so no line of the files starts with a marker.
//! - **The line ending of the markers** is `\r\n` if the first terminated line of the left
//!   side ends with `\r\n`, and `\n` otherwise. If the left side has no terminated line,
//!   the right side decides, then the base.
//! - A side of a conflict whose last line has no newline gets the markers' line ending
//!   added, so that the next marker starts its own line. This is the only place where
//!   rendering changes what the files hold, and only inside a conflict.
//!
//! Rendering goes one way: nothing here reads markers back.
//!
//! # The resolver
//!
//! Most conflicts are mechanical. [`Ladder::resolve`]`(path, base, ours, theirs)` makes the
//! merge, then settles what conflicts it can without a person, step by step: each step
//! works on what the steps before left, and a conflict settled by one is not seen by the
//! next. The result is a [`Resolution`]: the merged file, or the conflicts left with the
//! lines settled around them, rendered with markers as a merge is; and, for each step,
//! how many conflicts it settled ([`Resolution::settled`]), so that a person can always
//! see what was decided for them.
//!
//! A clean merge is the merge: no step runs, nothing is said to be settled. The whole-file
//! cases come first, as for [`merge`].
//!
//! 1. **Re-align** ([`Step::Realign`]). Each conflict's own lines (the base's whole, and
//!    each side's once the lines both sides share at its edges left it) are merged again,
//!    on their own: the diffs then see only them, so a line both sides added no longer
//!    hides that one side left the base's lines as they were. A conflict that merge makes
//!    clean is settled; one it cuts into smaller conflicts is cut, and each part merged
//!    again, at most sixteen times.
//! 2. **Formatting** ([`Step::Format`]). If the attributes name a formatter for the path
//!    and the client's [`Commands`] allow it, the three versions are formatted and merged
//!    again (with step 1); if that merge is clean, it is the file, in the formatter's
//!    layout. This settles a side that only reformatted. A server has no commands, and
//!    skips the step. A formatter the commands do not allow is noted
//!    ([`Resolution::refused`]), for the user to allow it.
//! 3. **File rules**, from the repository's attributes file ([`Attributes`], at
//!    [`ATTRIBUTES_FILE`]): `union` settles each conflict with both sides' lines
//!    ([`MergeRule::Union`]); `ours` and `theirs` take that side's whole file; `regenerate`
//!    leaves the conflicts to a command the caller runs after the merge
//!    ([`Resolution::regenerate`]), and the steps after it are skipped, if the client's
//!    [`Commands`] allow the command (if not, the file merges as if it had no rule, and
//!    the command is noted as refused); `binary` never merges the path by lines.
//! 4. **Syntax-tree merge** ([`Step::Syntax`]): a [`SyntaxMerge`], if the caller gives one,
//!    gets the whole files, and its answer is taken if it settles every conflict.
//! 5. **Known resolutions** ([`Step::Known`]): each conflict left is looked up, by the
//!    path of its file and its three sides, in the resolutions the caller keeps
//!    ([`Known`]); one found settles it. The caller learns them from the files people
//!    commit after a merge with conflicts: [`Resolution::learn`] reads back what took each
//!    conflict's place, where that place is certain. A conflict may be met from the other
//!    side ([`Sides::swapped`]).
//!
//! A binary file, or a path the rule `binary` names, both sides having changed it, is
//! refused with [`TextError::NotText`] unless `ours` or `theirs` settles it or
//! `regenerate` takes it.
//!
//! For all files:
//!
//! - **Nothing is invented.** Every line of a resolution is a line of the base, ours or
//!   theirs, but for what a declared formatter or command wrote, a syntax-tree merge gave
//!   or a known resolution holds.
//! - **Steps 1 to 3 are symmetric**: swapping the sides swaps what is settled from each.
//! - **What step 1 settles keeps both sides**: where lines can be aligned one way only,
//!   the file it gives, merged again with either side, is itself.
//! - **Determinism**: the result is a function of the three files and of what the caller
//!   gives (attributes, commands, syntax-tree merge, known resolutions).
//!
//! The ladder runs no command and reads no file: [`Commands`], [`SyntaxMerge`] and
//! [`Known`] are the caller's, and a caller that runs commands does so only on the
//! client, never through a shell, within a time limit, and only for programs the user
//! allows.
//!
//! # Unified diffs
//!
//! [`unified`]`(before, after, context)` shows the changes of [`diff`] with the unchanged
//! lines around them, grouped into [`UnifiedHunk`]s. [`Unified::write_to`] writes them in
//! the format of `diff -u`, the one that `patch`, `git apply` and review tools read. The
//! output is a function of the two files and `context` alone.
//!
//! The output is the hunks and nothing else. The two lines that name the files (`--- a/x`
//! and `+++ b/x`), and anything about renames, modes or binary files, are for the caller to
//! write before it: only the caller knows paths. Two equal files give no hunk, and the
//! empty output.
//!
//! ```text
//! @@ -3,7 +3,8 @@
//!  unchanged
//! -removed
//! +added
//! +added
//!  unchanged
//! ```
//!
//! - **Hunks.** Each change is shown with up to `context` unchanged lines before it and up
//!   to `context` after it: [`CONTEXT`] (3) by default, and any `u32`, 0 included. Two
//!   changes with at most `2 × context` unchanged lines between them are in the same hunk;
//!   with more, they are in two. So a hunk starts with exactly `context` unchanged lines,
//!   or fewer at the start of the files, and ends with exactly `context`, or fewer at their
//!   end; and at least one line that no hunk shows lies between two hunks. Hunks are
//!   written in the order of the files. To apply a diff with no context, `git apply` must be
//!   given `--unidiff-zero`: without it, it takes a hunk with no unchanged line after it to
//!   end the file, and refuses or misplaces one that doesn't.
//! - **The header** of a hunk is `@@ -S,L +S,L @@` followed by `\n`. The first pair is for
//!   the old file, the second for the new one. `L` is how many lines of that file the hunk
//!   holds: its unchanged and removed lines for the old file, its unchanged and added lines
//!   for the new one. `S` is the number of the hunk's first line in that file, counting
//!   from 1. Numbers are in decimal, without a sign or leading zeros.
//!   - When `L` is 1, `,L` is left out: `@@ -3 +3,2 @@`.
//!   - When `L` is 0, `S` is the number of the line *before* the hunk, 0 at the start of
//!     the file: `@@ -0,0 +1,3 @@` makes a file of three lines from an empty one, and
//!     `@@ -5,0 +6 @@` adds a line after line 5.
//! - **The lines** of the hunk follow its header: each is one byte, then the line's bytes
//!   as they are, its newline included. The byte is a space for an unchanged line, `-` for
//!   a removed line and `+` for an added one. For each change in turn come the unchanged
//!   lines before it, then its removed lines, then its added lines; after the last change
//!   come the unchanged lines after it. So the lines of each file appear in their order, and
//!   where lines are replaced the removed ones come first. A hunk ends when the lines of
//!   both files are all there: the unchanged lines count for both files, the removed lines
//!   for the old one and the added lines for the new one.
//! - **A last line without a newline** is written with a `\n` added, then the line
//!   `\ No newline at end of file` and its `\n`, which counts for neither file. Only the
//!   last line of a file can lack a newline, so the marker can follow a removed line, an
//!   added line, both, or an unchanged line when both files end with the same line and
//!   neither ends with a newline. It is always in English.
//! - **Bytes pass as they are.** Nothing is decoded and nothing is escaped: `\r`, NUL and
//!   bytes that are not UTF-8 are written unchanged. A line of a file that starts with `-`,
//!   `+`, `@` or `\` can't be taken for anything else, since the byte that says what it is
//!   comes before it. Whether a file is text is the caller's question ([`is_text`]):
//!   `unified` accepts any bytes.
//!
//! The [`UnifiedHunk`]s give the same ranges as the headers, as line numbers counted from
//! 0 like those of [`Lines`]: an empty range starts where its lines would go.
//! [`Unified::write_to`] writes hunk by hunk, a line at a time, so a diff larger than
//! memory can go to a pipe.

mod attributes;
mod diff;
mod error;
mod lines;
mod merge;
mod render;
mod resolve;
mod unified;

pub use attributes::{ATTRIBUTES_FILE, AttributeError, Attributes, Command, MergeRule, PathRules};
pub use diff::{Hunk, diff};
pub use error::TextError;
pub use lines::{Lines, MAX_LINES, TEXT_PROBE_LEN, is_text};
pub use merge::{Chunk, Kind, Merge, merge};
pub use render::{HELD_LABELS, Labels, has_markers, held_markers};
pub use resolve::{
    Commands, Known, Ladder, Learned, Resolution, Settled, Sides, Step, SyntaxMerge,
};
pub use unified::{CONTEXT, Unified, UnifiedHunk, unified};
