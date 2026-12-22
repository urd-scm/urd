//! Places in a list sorted in the order of paths ([`RepoPath`]'s), where the paths below a
//! path come right after it: a path's bytes compare with `/` read as 0, below every byte a
//! name holds.

use urd_types::path::RepoPath;

/// A path that sorts before `path`, with few paths between them, to start a page "after"
/// it and still find `path`: `path` without its last character, or its parent when its
/// name is one character long, or `None`, the start of the list, for such a name at the
/// top.
///
/// Between the two lie only paths that start with the shorter one: in a list of the
/// changes of a changeset, the few whose names differ from `path`'s by their last
/// character, and what is below them.
pub(crate) fn before(path: &RepoPath) -> Option<RepoPath> {
    if path.name().chars().nth(1).is_some() {
        let mut shorter = path.as_str().to_owned();
        shorter.pop();
        // A name cut to `.` or `..` is no name: the parent is before `path` too.
        if let Ok(shorter) = RepoPath::new(shorter) {
            return Some(shorter);
        }
    }
    path.parent()
}

/// Whether `at` is `path`, or a path below it.
pub(crate) fn within(path: &RepoPath, at: &RepoPath) -> bool {
    at == path || path.is_ancestor_of(at)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn path(text: &str) -> RepoPath {
        RepoPath::new(text).unwrap()
    }

    #[test]
    fn before_is_the_path_cut_by_a_character_or_its_parent() {
        assert_eq!(before(&path("src/lib.rs")), Some(path("src/lib.r")));
        assert_eq!(before(&path("src/é")), Some(path("src")));
        assert_eq!(before(&path("src/éé")), Some(path("src/é")));
        assert_eq!(before(&path("a/b")), Some(path("a")));
        assert_eq!(before(&path("...")), None);
        assert_eq!(before(&path("x/...")), Some(path("x")));
        assert_eq!(before(&path("b")), None);
        assert_eq!(before(&path("ab")), Some(path("a")));
    }

    #[test]
    fn within_is_the_path_and_below() {
        assert!(within(&path("a"), &path("a")));
        assert!(within(&path("a"), &path("a/b/c")));
        assert!(!within(&path("a"), &path("ab")));
        assert!(!within(&path("a/b"), &path("a")));
    }

    /// A name of a path in the tests: short, so that paths share their starts.
    fn name() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("a".to_owned()),
            Just("b".to_owned()),
            Just("ab".to_owned()),
            Just("a.".to_owned()),
            Just("...".to_owned()),
            Just("é".to_owned()),
            "[a-c]{1,3}",
        ]
    }

    fn any_path() -> impl Strategy<Value = RepoPath> {
        prop::collection::vec(name(), 1..4).prop_map(|names| path(&names.join("/")))
    }

    proptest! {
        /// `before` is before the path, and the paths within it come right after it in
        /// the order of paths: a sorted list holds them in one run, which starts after
        /// `before`.
        #[test]
        fn the_paths_within_a_path_follow_it(
            target in any_path(),
            others in prop::collection::btree_set(any_path(), 0..40),
        ) {
            if let Some(start) = before(&target) {
                prop_assert!(start < target);
            }
            let all: Vec<&RepoPath> = others.iter().collect();
            let inside: Vec<usize> = all
                .iter()
                .enumerate()
                .filter(|(_, at)| within(&target, at))
                .map(|(index, _)| index)
                .collect();
            if let (Some(first), Some(last)) = (inside.first(), inside.last()) {
                prop_assert_eq!(last - first + 1, inside.len());
                prop_assert!(all[*first] >= &target);
            }
        }
    }
}
