//! The syntax-tree merge of the moves of the virtual working copies: step 4 of the ladder
//! of `urd-text`, by `urd-syntax`, with every language it builds.

use urd_syntax::Merged;

/// Step 4 of the ladder: a file merged node by node, by the grammar of the language its
/// path names, taken only if it leaves no conflict.
///
/// A file in a language `urd-syntax` does not know, one a grammar can't parse, one past its
/// limits (larger than 4 MiB, or a merge that needs too much work: see
/// [`urd_syntax::Limits`]), and one its merge leaves with conflicts, settle nothing here:
/// the ladder goes on with the conflicts by lines. The move runs it outside its lock, as
/// it does a formatter (see `urd_vfs::Merging`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SyntaxTrees;

impl urd_text::SyntaxMerge for SyntaxTrees {
    fn merge(&self, path: &str, base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
        match urd_syntax::merge_path(path, base, ours, theirs) {
            Merged::Clean(merged) => Some(merged),
            Merged::Conflicts(_) | Merged::NotHandled(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use urd_text::SyntaxMerge as _;

    use super::SyntaxTrees;

    const BASE: &str = "fn one() -> u32 {\n    1\n}\n";

    fn with(function: &str) -> String {
        format!("{BASE}\n{function}")
    }

    const TWO: &str = "fn two() -> u32 {\n    2\n}\n";
    const THREE: &str = "fn three() -> u32 {\n    3\n}\n";

    #[test]
    fn a_rust_file_where_both_sides_add_a_function_at_one_place_holds_both() {
        let (ours, theirs) = (with(TWO), with(THREE));
        let lines = urd_text::merge(BASE.as_bytes(), ours.as_bytes(), theirs.as_bytes()).unwrap();
        assert!(lines.content().is_none(), "the line merge conflicts");
        let merged = SyntaxTrees.merge(
            "src/lib.rs",
            BASE.as_bytes(),
            ours.as_bytes(),
            theirs.as_bytes(),
        );
        let both = format!("{BASE}\n{TWO}\n{THREE}");
        assert_eq!(merged.as_deref(), Some(both.as_bytes()));
    }

    #[test]
    fn a_node_both_sides_change_in_two_ways_settles_nothing() {
        let ours = BASE.replace("    1", "    2");
        let theirs = BASE.replace("    1", "    3");
        let merged = SyntaxTrees.merge(
            "src/lib.rs",
            BASE.as_bytes(),
            ours.as_bytes(),
            theirs.as_bytes(),
        );
        assert_eq!(merged, None);
    }

    #[test]
    fn a_file_of_no_language_it_knows_settles_nothing() {
        let (ours, theirs) = (with(TWO), with(THREE));
        for path in ["notes.txt", "README", "src/lib.rs.orig"] {
            let merged =
                SyntaxTrees.merge(path, BASE.as_bytes(), ours.as_bytes(), theirs.as_bytes());
            assert_eq!(merged, None, "{path}");
        }
    }

    #[test]
    fn a_file_past_the_limits_of_the_merge_settles_nothing() {
        let filler = "// a line\n".repeat(urd_syntax::Limits::default().max_bytes / 10 + 1);
        let base = format!("{filler}{BASE}");
        let (ours, theirs) = (format!("{base}\n{TWO}"), format!("{base}\n{THREE}"));
        let merged = SyntaxTrees.merge(
            "src/lib.rs",
            base.as_bytes(),
            ours.as_bytes(),
            theirs.as_bytes(),
        );
        assert_eq!(merged, None);
    }
}
