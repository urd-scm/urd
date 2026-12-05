//! Which of the paths that the base lacks are left out: ignored files.
//!
//! The filter is only asked about paths that the base does not hold. A path that the base
//! holds is never left out, whatever the filter would say: a tracked file stays tracked.
//! This crate ships no syntax for ignore rules, only the question.

use urd_types::path::RepoPath;

/// Says which paths that the base lacks are left out of a status.
///
/// Any `Fn(&RepoPath, bool) -> bool` is one.
pub trait Filter: Sync {
    /// Whether the entry at `path`, which the base lacks, is left out. `is_dir` says
    /// whether it is a directory; a directory left out is not entered.
    fn excludes(&self, path: &RepoPath, is_dir: bool) -> bool;
}

/// The filter that leaves nothing out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExcludeNothing;

impl Filter for ExcludeNothing {
    fn excludes(&self, _path: &RepoPath, _is_dir: bool) -> bool {
        false
    }
}

impl<F> Filter for F
where
    F: Fn(&RepoPath, bool) -> bool + Sync,
{
    fn excludes(&self, path: &RepoPath, is_dir: bool) -> bool {
        self(path, is_dir)
    }
}
