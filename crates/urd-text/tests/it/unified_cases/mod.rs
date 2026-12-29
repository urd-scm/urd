//! Unified diffs written by hand: two files, a context, and the exact bytes of their diff.
//!
//! The table states the format one sentence at a time (see the crate documentation). The
//! exact-bytes test checks `unified` against it, and the test against `git apply` feeds the
//! cases that have a change to a real tool.

#![allow(
    dead_code,
    reason = "each test binary uses the parts of the table it needs"
)]

/// Two files, a context, and their diff.
pub(crate) struct Case {
    /// What the case shows, to name it when it fails.
    pub(crate) what: &'static str,
    pub(crate) before: &'static [u8],
    pub(crate) after: &'static [u8],
    pub(crate) context: u32,
    /// The bytes `unified(before, after, context)` writes.
    pub(crate) diff: &'static [u8],
}

/// Lines 1 to 9.
const NINE: &[u8] = b"1\n2\n3\n4\n5\n6\n7\n8\n9\n";
/// Lines 1 to 9, with line 5 replaced.
const NINE_X: &[u8] = b"1\n2\n3\n4\nX\n6\n7\n8\n9\n";

pub(crate) const CASES: &[Case] = &[
    // The header, the context, and its default.
    Case {
        what: "a replaced line, with three lines of context",
        before: NINE,
        after: NINE_X,
        context: 3,
        diff: b"@@ -2,7 +2,7 @@\n 2\n 3\n 4\n-5\n+X\n 6\n 7\n 8\n",
    },
    Case {
        what: "a replaced line, with no context",
        before: NINE,
        after: NINE_X,
        context: 0,
        diff: b"@@ -5 +5 @@\n-5\n+X\n",
    },
    Case {
        what: "a replaced line, with one line of context",
        before: NINE,
        after: NINE_X,
        context: 1,
        diff: b"@@ -4,3 +4,3 @@\n 4\n-5\n+X\n 6\n",
    },
    Case {
        what: "a replaced line, with the largest context",
        before: NINE,
        after: NINE_X,
        context: u32::MAX,
        diff: b"@@ -1,9 +1,9 @@\n 1\n 2\n 3\n 4\n-5\n+X\n 6\n 7\n 8\n 9\n",
    },
    // Changes at the start and the end of a file: the context stops there.
    Case {
        what: "an insertion at the start",
        before: b"1\n2\n3\n4\n5\n",
        after: b"0\n1\n2\n3\n4\n5\n",
        context: 3,
        diff: b"@@ -1,3 +1,4 @@\n+0\n 1\n 2\n 3\n",
    },
    Case {
        what: "an insertion at the end",
        before: b"1\n2\n3\n4\n5\n",
        after: b"1\n2\n3\n4\n5\n6\n",
        context: 3,
        diff: b"@@ -3,3 +3,4 @@\n 3\n 4\n 5\n+6\n",
    },
    Case {
        what: "a deletion at the start",
        before: b"0\n1\n2\n3\n4\n5\n",
        after: b"1\n2\n3\n4\n5\n",
        context: 3,
        diff: b"@@ -1,4 +1,3 @@\n-0\n 1\n 2\n 3\n",
    },
    Case {
        what: "a deletion at the end",
        before: b"1\n2\n3\n4\n5\n6\n",
        after: b"1\n2\n3\n4\n5\n",
        context: 3,
        diff: b"@@ -3,4 +3,3 @@\n 3\n 4\n 5\n-6\n",
    },
    Case {
        what: "a file made from nothing",
        before: b"",
        after: b"1\n2\n3\n",
        context: 3,
        diff: b"@@ -0,0 +1,3 @@\n+1\n+2\n+3\n",
    },
    Case {
        what: "a file emptied",
        before: b"1\n2\n3\n",
        after: b"",
        context: 3,
        diff: b"@@ -1,3 +0,0 @@\n-1\n-2\n-3\n",
    },
    Case {
        what: "a whole file replaced",
        before: b"a\nb\n",
        after: b"c\nd\ne\n",
        context: 3,
        diff: b"@@ -1,2 +1,3 @@\n-a\n-b\n+c\n+d\n+e\n",
    },
    // `L` of 0, 1 and 2 on each side: `,1` is left out, and an empty side names the line
    // before it, 0 at the start of the file.
    Case {
        what: "0 lines before, 1 after",
        before: b"",
        after: b"a\n",
        context: 3,
        diff: b"@@ -0,0 +1 @@\n+a\n",
    },
    Case {
        what: "1 line before, 0 after",
        before: b"a\n",
        after: b"",
        context: 3,
        diff: b"@@ -1 +0,0 @@\n-a\n",
    },
    Case {
        what: "1 line before, 1 after",
        before: b"a\n",
        after: b"b\n",
        context: 3,
        diff: b"@@ -1 +1 @@\n-a\n+b\n",
    },
    Case {
        what: "1 line before, 2 after",
        before: b"a\n",
        after: b"a\nb\n",
        context: 3,
        diff: b"@@ -1 +1,2 @@\n a\n+b\n",
    },
    Case {
        what: "2 lines before, 1 after",
        before: b"a\nb\n",
        after: b"a\n",
        context: 3,
        diff: b"@@ -1,2 +1 @@\n a\n-b\n",
    },
    Case {
        what: "2 lines before, 2 after",
        before: b"a\nb\n",
        after: b"a\nc\n",
        context: 3,
        diff: b"@@ -1,2 +1,2 @@\n a\n-b\n+c\n",
    },
    Case {
        what: "0 lines before, 2 after, in the middle, with no context",
        before: b"1\n2\n3\n4\n5\n",
        after: b"1\n2\nX\nY\n3\n4\n5\n",
        context: 0,
        diff: b"@@ -2,0 +3,2 @@\n+X\n+Y\n",
    },
    Case {
        what: "2 lines before, 0 after, in the middle, with no context",
        before: b"1\n2\nX\nY\n3\n4\n5\n",
        after: b"1\n2\n3\n4\n5\n",
        context: 0,
        diff: b"@@ -3,2 +2,0 @@\n-X\n-Y\n",
    },
    Case {
        what: "an insertion after the first line, with no context",
        before: b"1\n2\n3\n",
        after: b"1\nX\n2\n3\n",
        context: 0,
        diff: b"@@ -1,0 +2 @@\n+X\n",
    },
    Case {
        what: "an insertion at the start, with no context",
        before: b"1\n2\n3\n",
        after: b"X\n1\n2\n3\n",
        context: 0,
        diff: b"@@ -0,0 +1 @@\n+X\n",
    },
    Case {
        what: "a deletion at the start, with no context",
        before: b"X\n1\n2\n",
        after: b"1\n2\n",
        context: 0,
        diff: b"@@ -1 +0,0 @@\n-X\n",
    },
    Case {
        what: "an insertion at the end, with no context",
        before: b"1\n2\n",
        after: b"1\n2\nX\n",
        context: 0,
        diff: b"@@ -2,0 +3 @@\n+X\n",
    },
    // The lines.
    Case {
        what: "removed lines come before the lines that replace them",
        before: b"1\n2\n3\n4\n5\n",
        after: b"1\n2\nX\nY\n4\n5\n",
        context: 3,
        diff: b"@@ -1,5 +1,6 @@\n 1\n 2\n-3\n+X\n+Y\n 4\n 5\n",
    },
    Case {
        what: "lines that look like the format are not escaped",
        before: b"-a\n+b\n@@ -1 +1 @@\n",
        after: b"-a\n\\ No newline at end of file\n@@ -1 +1 @@\n",
        context: 3,
        diff: b"@@ -1,3 +1,3 @@\n -a\n-+b\n+\\ No newline at end of file\n @@ -1 +1 @@\n",
    },
    // A last line without a newline: the four cases of a changed last line, then the
    // newline alone, then an unchanged last line.
    Case {
        what: "a changed last line, with a newline on both sides",
        before: b"a\nb\n",
        after: b"a\nc\n",
        context: 3,
        diff: b"@@ -1,2 +1,2 @@\n a\n-b\n+c\n",
    },
    Case {
        what: "a changed last line, with a newline after only",
        before: b"a\nb",
        after: b"a\nc\n",
        context: 3,
        diff: b"@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+c\n",
    },
    Case {
        what: "a changed last line, with a newline before only",
        before: b"a\nb\n",
        after: b"a\nc",
        context: 3,
        diff: b"@@ -1,2 +1,2 @@\n a\n-b\n+c\n\\ No newline at end of file\n",
    },
    Case {
        what: "a changed last line, with a newline on neither side",
        before: b"a\nb",
        after: b"a\nc",
        context: 3,
        diff: b"@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+c\n\\ No newline at end of file\n",
    },
    Case {
        what: "a newline added to the last line",
        before: b"a\nb",
        after: b"a\nb\n",
        context: 3,
        diff: b"@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+b\n",
    },
    Case {
        what: "the newline of the last line removed",
        before: b"a\nb\n",
        after: b"a\nb",
        context: 3,
        diff: b"@@ -1,2 +1,2 @@\n a\n-b\n+b\n\\ No newline at end of file\n",
    },
    Case {
        what: "an unchanged last line without a newline, in the context",
        before: b"a\nb\nc",
        after: b"x\nb\nc",
        context: 3,
        diff: b"@@ -1,3 +1,3 @@\n-a\n+x\n b\n c\n\\ No newline at end of file\n",
    },
    Case {
        what: "an unchanged last line without a newline, out of the context",
        before: b"a\nb\nc",
        after: b"x\nb\nc",
        context: 0,
        diff: b"@@ -1 +1 @@\n-a\n+x\n",
    },
    Case {
        what: "a single line without a newline, replaced",
        before: b"a",
        after: b"b",
        context: 3,
        diff: b"@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+b\n\\ No newline at end of file\n",
    },
    Case {
        what: "a line without a newline, made from nothing",
        before: b"",
        after: b"a",
        context: 3,
        diff: b"@@ -0,0 +1 @@\n+a\n\\ No newline at end of file\n",
    },
    Case {
        what: "lines added after a last line without a newline",
        before: b"a",
        after: b"a\nb\n",
        context: 3,
        diff: b"@@ -1 +1,2 @@\n-a\n\\ No newline at end of file\n+a\n+b\n",
    },
    // Bytes pass as they are.
    Case {
        what: "lines that end with a carriage return",
        before: b"a\r\nb\r\nc\r\n",
        after: b"a\r\nx\r\nc\r\n",
        context: 3,
        diff: b"@@ -1,3 +1,3 @@\n a\r\n-b\r\n+x\r\n c\r\n",
    },
    Case {
        what: "a line whose carriage return is removed",
        before: b"a\r\nb\n",
        after: b"a\nb\n",
        context: 3,
        diff: b"@@ -1,2 +1,2 @@\n-a\r\n+a\n b\n",
    },
    Case {
        what: "a last line that ends with a carriage return and no newline",
        before: b"a\nb\r",
        after: b"a\nc\r",
        context: 3,
        diff: b"@@ -1,2 +1,2 @@\n a\n-b\r\n\\ No newline at end of file\n+c\r\n\\ No newline at end of file\n",
    },
    Case {
        what: "bytes that are not UTF-8",
        before: b"\xff\n\xfe\n",
        after: b"\xff\n\xc3\x28\n",
        context: 3,
        diff: b"@@ -1,2 +1,2 @@\n \xff\n-\xfe\n+\xc3\x28\n",
    },
    Case {
        what: "a NUL byte",
        before: b"a\n\0\n",
        after: b"a\n\0b\n",
        context: 3,
        diff: b"@@ -1,2 +1,2 @@\n a\n-\0\n+\0b\n",
    },
    // Changes `2 × context` lines apart share a hunk; one line further, they don't.
    Case {
        what: "two changes 2 lines apart, with one line of context",
        before: b"1\n2\n3\n4\n5\n6\n7\n8\n",
        after: b"1\nB\n3\n4\nE\n6\n7\n8\n",
        context: 1,
        diff: b"@@ -1,6 +1,6 @@\n 1\n-2\n+B\n 3\n 4\n-5\n+E\n 6\n",
    },
    Case {
        what: "two changes 3 lines apart, with one line of context",
        before: b"1\n2\n3\n4\n5\n6\n7\n8\n",
        after: b"1\nB\n3\n4\n5\nF\n7\n8\n",
        context: 1,
        diff: b"@@ -1,3 +1,3 @@\n 1\n-2\n+B\n 3\n@@ -5,3 +5,3 @@\n 5\n-6\n+F\n 7\n",
    },
    Case {
        what: "two changes 6 lines apart, with three lines of context",
        before: b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n",
        after: b"1\nB\n3\n4\n5\n6\n7\n8\nI\n10\n11\n12\n13\n14\n15\n16\n",
        context: 3,
        diff: b"@@ -1,12 +1,12 @@\n 1\n-2\n+B\n 3\n 4\n 5\n 6\n 7\n 8\n-9\n+I\n 10\n 11\n 12\n",
    },
    Case {
        what: "two changes 7 lines apart, with three lines of context",
        before: b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n",
        after: b"1\nB\n3\n4\n5\n6\n7\n8\n9\nJ\n11\n12\n13\n14\n15\n16\n",
        context: 3,
        diff: b"@@ -1,5 +1,5 @@\n 1\n-2\n+B\n 3\n 4\n 5\n@@ -7,7 +7,7 @@\n 7\n 8\n 9\n-10\n+J\n 11\n 12\n 13\n",
    },
    Case {
        what: "two changes 1 line apart, with no context",
        before: b"1\n2\n3\n4\n5\n",
        after: b"1\nB\n3\nD\n5\n",
        context: 0,
        diff: b"@@ -2 +2 @@\n-2\n+B\n@@ -4 +4 @@\n-4\n+D\n",
    },
    Case {
        what: "an insertion shifts the numbers of the next hunk in the new file",
        before: b"1\n2\n3\n4\n5\n6\n7\n8\n",
        after: b"1\nX\n2\n3\n4\n5\nF\n7\n8\n",
        context: 1,
        diff: b"@@ -1,2 +1,3 @@\n 1\n+X\n 2\n@@ -5,3 +6,3 @@\n 5\n-6\n+F\n 7\n",
    },
    Case {
        what: "an insertion and a deletion, with no context",
        before: b"1\n2\n3\n4\n5\n6\n",
        after: b"1\nX\n2\n3\n5\n6\n",
        context: 0,
        diff: b"@@ -1,0 +2 @@\n+X\n@@ -4 +4,0 @@\n-4\n",
    },
    // Equal files.
    Case {
        what: "two empty files",
        before: b"",
        after: b"",
        context: 3,
        diff: b"",
    },
    Case {
        what: "two equal files",
        before: b"a\nb\n",
        after: b"a\nb\n",
        context: 0,
        diff: b"",
    },
    Case {
        what: "two equal files without a final newline",
        before: b"a\nb",
        after: b"a\nb",
        context: u32::MAX,
        diff: b"",
    },
];
