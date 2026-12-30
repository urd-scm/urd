//! The changeset that records changes of a working copy: built the same from the same
//! changes, wherever they were found (a status of the files on disk, or the changes a
//! virtual working copy kept), so that the same changes on the same parents, with the same
//! message, author, time, change id and provenance, make the same changeset, and the same
//! id.

use urd_types::changeset::{
    BuiltFileChanges, Changeset, FileChange, FileChangesBuilder, Person, Provenance, Timestamp,
};
use urd_types::id::{ChangeId, ChangesetId};
use urd_types::path::RepoPath;
use urd_types::shard::{BuildError, NewObject};

use crate::state::FileState;
use crate::status::Change;

/// What a changeset records besides its parents and its files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// The message.
    pub message: String,
    /// The author.
    pub author: Person,
    /// When it was written, with the offset of the time zone it was written in.
    pub time: Timestamp,
    /// The logical change it is a version of.
    pub change_id: ChangeId,
    /// Who or what wrote it beside its author, as an agent working for them: `None` for
    /// the author alone.
    pub provenance: Option<Provenance>,
}

/// The file changes that record `changes`, given in the order of paths, built on `parents`,
/// the nodes of a sharded list given to `sink`: a change for each file added or modified, a
/// deletion for each file removed. But a file removed below a path that becomes a file has
/// no deletion: writing that file removes what the directory held, and the rules of
/// changesets refuse a change inside a path that is written.
///
/// # Errors
///
/// If the changes break a rule of changesets: a fault of what found them.
pub fn file_changes(
    parents: &[ChangesetId],
    changes: &[Change],
    sink: impl FnMut(NewObject),
) -> Result<BuiltFileChanges, BuildError> {
    let mut builder = FileChangesBuilder::new(parents, sink);
    // The last path written: the paths inside it come right after it, in the order of
    // paths.
    let mut written: Option<&RepoPath> = None;
    for change in changes {
        let path = change.path();
        let file_change = match change.now() {
            Some(now) => {
                written = Some(path);
                file_change(now)
            }
            None if written.is_some_and(|file| file.is_ancestor_of(path)) => continue,
            None => FileChange::Delete,
        };
        builder.push(path.clone(), file_change)?;
    }
    builder.finish()
}

/// The change that writes `state` at a path.
fn file_change(state: &FileState) -> FileChange {
    FileChange::Change {
        content: state.content,
        size: state.size,
        kind: state.kind,
        copy_from: None,
    }
}

/// The changeset on `parents` whose file changes are `built`, as `record` says.
pub fn changeset(parents: &[ChangesetId], built: BuiltFileChanges, record: Record) -> Changeset {
    let mut changeset = Changeset::new(record.author, record.time);
    changeset.parents = parents.to_vec();
    changeset.message = record.message;
    changeset.file_changes = built.file_changes;
    changeset.change_id = Some(record.change_id);
    changeset.provenance = record.provenance;
    changeset
}

#[cfg(test)]
mod tests {
    use urd_types::changeset::{FileChanges, FileKind};
    use urd_types::id::ContentId;
    use urd_types::object::Object as _;

    use super::*;

    fn path(text: &str) -> RepoPath {
        RepoPath::new(text).unwrap()
    }

    fn state(bytes: &[u8]) -> FileState {
        FileState::of(bytes, FileKind::Regular)
    }

    #[test]
    fn a_file_removed_below_one_written_has_no_deletion() {
        let changes = [
            Change::Added {
                path: path("a"),
                now: state(b"a file now\n"),
            },
            Change::Removed {
                path: path("a/inside"),
                was: state(b"was inside\n"),
            },
            Change::Removed {
                path: path("b"),
                was: state(b"b\n"),
            },
        ];
        let built = file_changes(&[], &changes, |_| unreachable!()).unwrap();
        let FileChanges::Inline(inline) = built.file_changes else {
            panic!("inline");
        };
        let paths: Vec<&str> = inline.keys().map(RepoPath::as_str).collect();
        assert_eq!(paths, ["a", "b"]);
        assert_eq!(inline[&path("b")], FileChange::Delete);
    }

    #[test]
    fn the_same_changes_and_record_make_the_same_changeset() {
        let changes = [Change::Modified {
            path: path("x"),
            was: state(b"old\n"),
            now: state(b"new\n"),
        }];
        let parents = [ChangesetId::from_hash(ContentId::of(b"p").hash())];
        let record = Record {
            message: "m".to_owned(),
            author: Person {
                name: "A".to_owned(),
                email: "a@example.com".to_owned(),
            },
            time: Timestamp {
                millis: 1,
                offset_minutes: 60,
            },
            change_id: ChangeId::from_bytes([3; ChangeId::LEN]),
            provenance: None,
        };
        let bytes = || {
            let built = file_changes(&parents, &changes, |_| unreachable!()).unwrap();
            changeset(&parents, built, record.clone()).to_bytes()
        };
        assert_eq!(bytes(), bytes());
        let made = Changeset::from_bytes(&bytes()).unwrap();
        assert_eq!(made.parents, parents);
        assert_eq!(made.change_id, Some(record.change_id));
        assert_eq!(made.author_time.offset_minutes, 60);
    }
}
