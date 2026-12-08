//! The patch of one file, frozen: each case of its format, the binary ones among them,
//! whose bytes `git apply` never sees.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_cli::patch::{Side, mode, name, write_file};
use urd_types::changeset::FileKind;
use urd_types::path::RepoPath;

const REGULAR: FileKind = FileKind::Regular;
const EXECUTABLE: FileKind = FileKind::Executable;
const LINK: FileKind = FileKind::Symlink;

#[expect(
    clippy::unnecessary_wraps,
    reason = "a side of a patch is an option: the cases write it in place of one"
)]
fn side(kind: FileKind, bytes: &[u8]) -> Option<Side<'_>> {
    Some(Side { kind, bytes })
}

/// The patch of the file at `path` from `was` to `now`, with `context` lines.
fn patch(path: &str, was: Option<Side<'_>>, now: Option<Side<'_>>, context: u32) -> String {
    let mut out = Vec::new();
    write_file(&mut out, &RepoPath::new(path).unwrap(), was, now, context).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn a_file_modified() {
    assert_eq!(
        patch(
            "src/lib.rs",
            side(REGULAR, b"1\n2\n3\n4\n5\n6\n7\n8\n9\n"),
            side(REGULAR, b"1\n2\n3\n4\nfive\n6\n7\n8\n9\n"),
            3
        ),
        "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n\
         @@ -2,7 +2,7 @@\n 2\n 3\n 4\n-5\n+five\n 6\n 7\n 8\n"
    );
    // Another number of lines of context.
    assert_eq!(
        patch(
            "f",
            side(REGULAR, b"1\n2\n3\n4\n5\n6\n7\n8\n9\n"),
            side(REGULAR, b"1\n2\n3\n4\nfive\n6\n7\n8\n9\n"),
            1
        ),
        "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -4,3 +4,3 @@\n 4\n-5\n+five\n 6\n"
    );
    assert_eq!(
        patch("f", side(REGULAR, b"a\nb\n"), side(REGULAR, b"a\nc\n"), 0),
        "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -2 +2 @@\n-b\n+c\n"
    );
}

#[test]
fn a_file_added_and_removed() {
    assert_eq!(
        patch("new", None, side(REGULAR, b"one\ntwo"), 3),
        "diff --git a/new b/new\nnew file mode 100644\n--- /dev/null\n+++ b/new\n\
         @@ -0,0 +1,2 @@\n+one\n+two\n\\ No newline at end of file\n"
    );
    assert_eq!(
        patch("old", side(EXECUTABLE, b"#!/bin/sh\n"), None, 3),
        "diff --git a/old b/old\ndeleted file mode 100755\n--- a/old\n+++ /dev/null\n\
         @@ -1 +0,0 @@\n-#!/bin/sh\n"
    );
    // Nothing on either side: nothing.
    assert_eq!(patch("none", None, None, 3), "");
}

#[test]
fn an_empty_file_added_or_removed_has_its_mode_line_alone() {
    assert_eq!(
        patch("e", None, side(REGULAR, b""), 3),
        "diff --git a/e b/e\nnew file mode 100644\n"
    );
    assert_eq!(
        patch("e", side(EXECUTABLE, b""), None, 3),
        "diff --git a/e b/e\ndeleted file mode 100755\n"
    );
}

#[test]
fn a_kind_that_changed() {
    // The same bytes: the mode lines alone.
    assert_eq!(
        patch("run", side(REGULAR, b"x\n"), side(EXECUTABLE, b"x\n"), 3),
        "diff --git a/run b/run\nold mode 100644\nnew mode 100755\n"
    );
    // Other bytes too: the mode lines, then the hunks.
    assert_eq!(
        patch("run", side(EXECUTABLE, b"x\n"), side(REGULAR, b"y\n"), 3),
        "diff --git a/run b/run\nold mode 100755\nnew mode 100644\n--- a/run\n+++ b/run\n\
         @@ -1 +1 @@\n-x\n+y\n"
    );
}

#[test]
fn a_link_is_its_target() {
    assert_eq!(
        patch("l", side(LINK, b"one"), side(LINK, b"two"), 3),
        "diff --git a/l b/l\n--- a/l\n+++ b/l\n@@ -1 +1 @@\n-one\n\\ No newline at end of file\n\
         +two\n\\ No newline at end of file\n"
    );
}

#[test]
fn a_file_that_becomes_a_link_is_removed_then_added() {
    assert_eq!(
        patch("x", side(REGULAR, b"text\n"), side(LINK, b"target"), 3),
        "diff --git a/x b/x\ndeleted file mode 100644\n--- a/x\n+++ /dev/null\n\
         @@ -1 +0,0 @@\n-text\n\
         diff --git a/x b/x\nnew file mode 120000\n--- /dev/null\n+++ b/x\n\
         @@ -0,0 +1 @@\n+target\n\\ No newline at end of file\n"
    );
    assert_eq!(
        patch("x", side(LINK, b"target"), side(EXECUTABLE, b"target"), 3),
        "diff --git a/x b/x\ndeleted file mode 120000\n--- a/x\n+++ /dev/null\n\
         @@ -1 +0,0 @@\n-target\n\\ No newline at end of file\n\
         diff --git a/x b/x\nnew file mode 100755\n--- /dev/null\n+++ b/x\n\
         @@ -0,0 +1 @@\n+target\n\\ No newline at end of file\n"
    );
}

#[test]
fn a_binary_file_is_named_and_its_bytes_left_out() {
    let binary = b"a\0b\n";
    assert_eq!(
        patch("b", side(REGULAR, binary), side(REGULAR, b"a\0c\n"), 3),
        "diff --git a/b b/b\nBinary files a/b and b/b differ\n"
    );
    assert_eq!(
        patch("b", None, side(REGULAR, binary), 3),
        "diff --git a/b b/b\nnew file mode 100644\nBinary files /dev/null and b/b differ\n"
    );
    assert_eq!(
        patch("b", side(EXECUTABLE, binary), None, 3),
        "diff --git a/b b/b\ndeleted file mode 100755\nBinary files a/b and /dev/null differ\n"
    );
    // Binary on one side only.
    assert_eq!(
        patch("b", side(REGULAR, b"text\n"), side(REGULAR, binary), 3),
        "diff --git a/b b/b\nBinary files a/b and b/b differ\n"
    );
    assert_eq!(
        patch("b", side(REGULAR, binary), side(REGULAR, b"text\n"), 3),
        "diff --git a/b b/b\nBinary files a/b and b/b differ\n"
    );
    // With the kind changed too.
    assert_eq!(
        patch("b", side(REGULAR, binary), side(EXECUTABLE, b"\0"), 3),
        "diff --git a/b b/b\nold mode 100644\nnew mode 100755\nBinary files a/b and b/b differ\n"
    );
    // The kind alone: the bytes are the same, nothing to say of them.
    assert_eq!(
        patch("b", side(REGULAR, binary), side(EXECUTABLE, binary), 3),
        "diff --git a/b b/b\nold mode 100644\nnew mode 100755\n"
    );
    // A NUL past the first 8,000 bytes does not make a file binary.
    let mut late = vec![b'a'; 8000];
    late.extend_from_slice(b"\0\n");
    let text = patch("late", None, side(REGULAR, &late), 0);
    assert!(
        text.contains("+++ b/late\n@@ -0,0 +1 @@\n+aaaa"),
        "{text:.200}"
    );
}

#[test]
fn names_that_need_quoting_are_quoted_as_git_quotes_them() {
    assert_eq!(
        patch("say \"hi\"", None, side(REGULAR, b"x\n"), 3),
        "diff --git \"a/say \\\"hi\\\"\" \"b/say \\\"hi\\\"\"\nnew file mode 100644\n\
         --- /dev/null\n+++ \"b/say \\\"hi\\\"\"\t\n@@ -0,0 +1 @@\n+x\n"
    );
    assert_eq!(
        patch("café/b\\s", side(REGULAR, b"\0"), None, 3),
        "diff --git \"a/caf\\303\\251/b\\\\s\" \"b/caf\\303\\251/b\\\\s\"\n\
         deleted file mode 100644\nBinary files \"a/caf\\303\\251/b\\\\s\" and /dev/null differ\n"
    );
    // A space alone needs no quotes, but a tab after the names of `---` and `+++`.
    assert_eq!(
        patch("a b", side(REGULAR, b"x\n"), side(REGULAR, b"y\n"), 3),
        "diff --git a/a b b/a b\n--- a/a b\t\n+++ b/a b\t\n@@ -1 +1 @@\n-x\n+y\n"
    );
    let at = |text: &str| RepoPath::new(text).unwrap();
    assert_eq!(name("a/", &at("tab\there")), "\"a/tab\\there\"");
    assert_eq!(
        name("b/", &at("\u{7}\u{8}\n\u{b}\u{c}\r")),
        "\"b/\\a\\b\\n\\v\\f\\r\""
    );
    assert_eq!(
        name("a/", &at("\u{1}\u{1b}\u{7f}")),
        "\"a/\\001\\033\\177\""
    );
    assert_eq!(name("a/", &at("plain-name_1.rs")), "a/plain-name_1.rs");
}

#[test]
fn the_modes_are_gits() {
    assert_eq!(
        [REGULAR, EXECUTABLE, LINK].map(mode),
        ["100644", "100755", "120000"]
    );
}
