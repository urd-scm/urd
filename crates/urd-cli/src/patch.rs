//! The patch that `urd diff` and `urd show` print for a person: the unified format with the
//! extended headers that `git apply` reads.
//!
//! The patch is a contract, as a document is, although it is text: **applied by `git apply`
//! to a plain directory that holds the files of the old side, it gives the files of the new
//! side, kinds included**, whenever no file that changed is binary. Tests check this law
//! against `git` itself.
//!
//! For each file that differs, in the order of paths:
//!
//! ```text
//! diff --git a/src/lib.rs b/src/lib.rs
//! --- a/src/lib.rs
//! +++ b/src/lib.rs
//! @@ -3,7 +3,8 @@
//!  ...
//! ```
//!
//! - Between the first line and `---`: `new file mode <mode>` for a file added,
//!   `deleted file mode <mode>` for a file removed, `old mode <mode>` then
//!   `new mode <mode>` for a file whose kind changed. The modes are `100644` for a regular
//!   file, `100755` for an executable one and `120000` for a symbolic link. A file that
//!   becomes a link, or a link that becomes a file, is a removal followed by an addition, as
//!   `git` writes it.
//! - `--- /dev/null` for a file added, `+++ /dev/null` for a file removed.
//! - The hunks are those of [`urd_view::diff::text`], shared with the server's diff: the
//!   line diff of [`urd_text::unified`], with three unchanged lines around each change unless
//!   the command is told otherwise. A link's content is its target, as stored.
//! - **Not text**: a side that [`urd_text::is_text`] refuses, or that has more lines than
//!   [`urd_text::Lines`] takes, gives no `---`, no `+++` and no hunk, but the line
//!   `Binary files a/<path> and b/<path> differ`, with `/dev/null` for a side that is
//!   absent. The bytes are not in the patch.
//! - **Restricted**: a file in a region the reader doesn't read gives, after its mode lines,
//!   no `---`, no `+++` and no hunk, but the line `Restricted files a/<path> (<size> bytes,
//!   <id>) and b/<path> (<size> bytes, <id>) differ`, with `/dev/null` for a side that is
//!   absent ([`write_restricted`]). As for a binary file, the bytes are not in the patch.
//! - **No hunk, no `---` and `+++`**: a kind that changed with the same bytes gives the
//!   mode lines alone, and an empty file added or removed its mode line alone, as `git`
//!   writes them.
//! - **Paths** are the repository's, from the top. A path that holds a quote, a backslash,
//!   a control byte or a byte above 127 is quoted as `git` quotes it by default: between
//!   double quotes, `a/` or `b/` inside them, with `\"`, `\\`, `\a`, `\b`, `\t`, `\n`,
//!   `\v`, `\f`, `\r`, and three octal digits for any other such byte. A `---` or `+++`
//!   line whose name holds a space ends with a tab, as `git` writes it, so that `patch`
//!   finds the end of the name.
//!
//! Nothing here reads a file or a store: the command gives the two contents of one file,
//! and that is all that is in memory at a time.

use std::fmt::Write as _;
use std::io;

use urd_types::changeset::FileKind;
use urd_types::id::ContentId;
use urd_types::path::RepoPath;
pub use urd_view::diff::Side;
use urd_view::diff::{Text, text};

use crate::commands::diff::LeafEntry;

/// The mode `git` gives a file of `kind`.
pub const fn mode(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Regular => "100644",
        FileKind::Executable => "100755",
        FileKind::Symlink => "120000",
    }
}

/// Writes the patch of the file at `path`, which held `was` (`None` if it was added) and
/// holds `now` (`None` if it was removed), with `context` unchanged lines around each
/// change. Nothing if both are absent.
///
/// # Errors
///
/// If writing to `out` fails.
pub fn write_file(
    out: &mut dyn io::Write,
    path: &RepoPath,
    was: Option<Side<'_>>,
    now: Option<Side<'_>>,
    context: u32,
) -> io::Result<()> {
    let link = |side: Option<Side<'_>>| side.map(|side| side.kind == FileKind::Symlink);
    match (link(was), link(now)) {
        // A link that becomes a file, or the reverse: a removal, then an addition.
        (Some(before), Some(after)) if before != after => {
            write_one(out, path, was, None, context)?;
            write_one(out, path, None, now, context)
        }
        _ => write_one(out, path, was, now, context),
    }
}

/// Writes the patch of one file, whose two sides are of the same family: both links, or
/// both not.
fn write_one(
    out: &mut dyn io::Write,
    path: &RepoPath,
    was: Option<Side<'_>>,
    now: Option<Side<'_>>,
    context: u32,
) -> io::Result<()> {
    if was.is_none() && now.is_none() {
        return Ok(());
    }
    let old_name = was.map_or_else(|| "/dev/null".to_owned(), |_| name("a/", path));
    let new_name = now.map_or_else(|| "/dev/null".to_owned(), |_| name("b/", path));
    let mut head = format!("diff --git {} {}\n", name("a/", path), name("b/", path));
    match (was, now) {
        (None, Some(now)) => {
            let _ = writeln!(head, "new file mode {}", mode(now.kind));
        }
        (Some(was), None) => {
            let _ = writeln!(head, "deleted file mode {}", mode(was.kind));
        }
        (Some(was), Some(now)) if was.kind != now.kind => {
            let _ = writeln!(
                head,
                "old mode {}\nnew mode {}",
                mode(was.kind),
                mode(now.kind)
            );
        }
        _ => {}
    }
    match text(was, now, context) {
        // Only the kind changed, or an empty file came or went: no hunk.
        Text::Same => out.write_all(head.as_bytes()),
        Text::Binary => {
            let _ = writeln!(head, "Binary files {old_name} and {new_name} differ");
            out.write_all(head.as_bytes())
        }
        Text::Hunks(hunks) => {
            let _ = writeln!(head, "--- {old_name}{}", tab(&old_name));
            let _ = writeln!(head, "+++ {new_name}{}", tab(&new_name));
            out.write_all(head.as_bytes())?;
            hunks.write_to(out)
        }
    }
}

/// A side of a file whose bytes the reader doesn't read: what a tree says of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sealed {
    /// Its kind.
    pub kind: FileKind,
    /// The size of its contents, in bytes.
    pub size: u64,
    /// The id of its contents.
    pub content: ContentId,
}

/// Writes the patch of the file at `path`, in a region the reader doesn't read, whose sides
/// are `was` and `now` (`None` where the file is absent): its header and its mode lines, as
/// [`write_file`] writes them, then the line that says it is restricted, with the size and
/// the id of each side's contents.
///
/// # Errors
///
/// Those of `out`.
pub fn write_restricted(
    out: &mut dyn io::Write,
    path: &RepoPath,
    was: Option<Sealed>,
    now: Option<Sealed>,
) -> io::Result<()> {
    if was.is_none() && now.is_none() {
        return Ok(());
    }
    let mut head = format!("diff --git {} {}\n", name("a/", path), name("b/", path));
    match (was, now) {
        (None, Some(now)) => {
            let _ = writeln!(head, "new file mode {}", mode(now.kind));
        }
        (Some(was), None) => {
            let _ = writeln!(head, "deleted file mode {}", mode(was.kind));
        }
        (Some(was), Some(now)) if was.kind != now.kind => {
            let _ = writeln!(
                head,
                "old mode {}\nnew mode {}",
                mode(was.kind),
                mode(now.kind)
            );
        }
        _ => {}
    }
    let side = |prefix: &str, sealed: Option<Sealed>| match sealed {
        None => "/dev/null".to_owned(),
        Some(sealed) => format!(
            "{} ({} bytes, {})",
            name(prefix, path),
            sealed.size,
            sealed.content
        ),
    };
    let _ = writeln!(
        head,
        "Restricted files {} and {} differ",
        side("a/", was),
        side("b/", now)
    );
    out.write_all(head.as_bytes())
}

/// Writes the lines of a path where a side of a comparison of trees holds a conflict,
/// `was` the old side and `now` the new: the header, and what each side holds, as no patch
/// can apply a conflict.
///
/// # Errors
///
/// If writing to `out` fails.
pub fn write_conflicted(
    out: &mut dyn io::Write,
    path: &RepoPath,
    was: Option<LeafEntry>,
    now: Option<LeafEntry>,
) -> io::Result<()> {
    let side = |prefix: &str, leaf: Option<LeafEntry>| match leaf {
        None => "/dev/null".to_owned(),
        Some(LeafEntry::Conflict { conflict }) => {
            format!("{} (conflict {conflict})", name(prefix, path))
        }
        Some(LeafEntry::File { content, size, .. }) => {
            format!("{} ({size} bytes, {content})", name(prefix, path))
        }
    };
    let head = format!(
        "diff --git {} {}\nConflicted path {} and {}\n",
        name("a/", path),
        name("b/", path),
        side("a/", was),
        side("b/", now)
    );
    out.write_all(head.as_bytes())
}

/// A tab after a name that holds a space, so that `patch` finds where it ends.
fn tab(name: &str) -> &'static str {
    if name.contains(' ') { "\t" } else { "" }
}

/// Whether `git` quotes a name that holds `byte`.
const fn must_quote(byte: u8) -> bool {
    byte < 0x20 || byte == b'"' || byte == b'\\' || byte >= 0x7f
}

/// `prefix` then `path`, quoted as `git` quotes a name: see the [module
/// documentation](self).
pub fn name(prefix: &str, path: &RepoPath) -> String {
    let whole = format!("{prefix}{path}");
    if !whole.bytes().any(must_quote) {
        return whole;
    }
    let mut quoted = String::with_capacity(whole.len() + 2);
    quoted.push('"');
    for byte in whole.bytes() {
        let escape = match byte {
            0x07 => "\\a",
            0x08 => "\\b",
            b'\t' => "\\t",
            b'\n' => "\\n",
            0x0b => "\\v",
            0x0c => "\\f",
            b'\r' => "\\r",
            b'"' => "\\\"",
            b'\\' => "\\\\",
            byte if must_quote(byte) => {
                let _ = write!(quoted, "\\{byte:03o}");
                continue;
            }
            byte => {
                quoted.push(char::from(byte));
                continue;
            }
        };
        quoted.push_str(escape);
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(text: &str) -> RepoPath {
        RepoPath::new(text).unwrap()
    }

    #[test]
    fn a_restricted_file_says_how_its_mode_changed_and_what_each_side_holds() {
        let sealed = |kind, byte: u8| Sealed {
            kind,
            size: 3,
            content: ContentId::of(&[byte; 3]),
        };
        let text = |was, now| {
            let mut out = Vec::new();
            write_restricted(&mut out, &path("s"), was, now).unwrap();
            String::from_utf8(out).unwrap()
        };
        let (a, b) = (ContentId::of(&[1; 3]), ContentId::of(&[2; 3]));
        let regular = |byte| Some(sealed(FileKind::Regular, byte));
        let executable = |byte| Some(sealed(FileKind::Executable, byte));
        assert_eq!(text(None, None), "");
        assert_eq!(
            text(None, regular(2)),
            format!(
                "diff --git a/s b/s\nnew file mode 100644\nRestricted files /dev/null and b/s (3 \
                 bytes, {b}) differ\n"
            )
        );
        assert_eq!(
            text(executable(1), None),
            format!(
                "diff --git a/s b/s\ndeleted file mode 100755\nRestricted files a/s (3 bytes, \
                 {a}) and /dev/null differ\n"
            )
        );
        assert_eq!(
            text(regular(1), executable(2)),
            format!(
                "diff --git a/s b/s\nold mode 100644\nnew mode 100755\nRestricted files a/s (3 \
                 bytes, {a}) and b/s (3 bytes, {b}) differ\n"
            )
        );
        assert_eq!(
            text(regular(1), regular(2)),
            format!(
                "diff --git a/s b/s\nRestricted files a/s (3 bytes, {a}) and b/s (3 bytes, {b}) \
                 differ\n"
            )
        );
    }

    #[test]
    fn plain_names_are_as_they_are() {
        assert_eq!(name("a/", &path("src/lib.rs")), "a/src/lib.rs");
        assert_eq!(name("b/", &path("with space")), "b/with space");
        assert_eq!(
            name("a/", &path("~!$%&'()*+,-.:;<=>?@[]^_`{|}")),
            "a/~!$%&'()*+,-.:;<=>?@[]^_`{|}"
        );
    }

    #[test]
    fn names_are_quoted_as_git_quotes_them() {
        assert_eq!(name("a/", &path("say \"hi\"")), r#""a/say \"hi\"""#);
        assert_eq!(name("a/", &path("back\\slash")), r#""a/back\\slash""#);
        assert_eq!(name("b/", &path("café")), r#""b/caf\303\251""#);
        assert_eq!(
            name("a/", &path("\u{7}\u{8}\t\n\u{b}\u{c}\r")),
            r#""a/\a\b\t\n\v\f\r""#
        );
        assert_eq!(
            name("a/", &path("\u{1}\u{1f}\u{7f}")),
            r#""a/\001\037\177""#
        );
    }
}
