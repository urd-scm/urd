//! The syntax-tree merge of the moves of the virtual working copies: step 4 of the ladder
//! of `urd-text`, by `urd-syntax`.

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
