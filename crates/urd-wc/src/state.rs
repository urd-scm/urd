//! What a file of the working copy holds, as the base tree records it.

use urd_types::changeset::FileKind;
use urd_types::id::ContentId;

/// What a file holds: its content, its size and its kind.
///
/// For a regular or executable file, the content is its bytes. For a symbolic link, it is
/// its target as text (see the [crate documentation](crate)), and the size is the length of
/// that text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileState {
    /// The identifier of the content.
    pub content: ContentId,
    /// The size of the content, in bytes.
    pub size: u64,
    /// What kind of file it is.
    pub kind: FileKind,
}

impl FileState {
    /// The state of a file of `kind` whose content is `bytes`.
    pub fn of(bytes: &[u8], kind: FileKind) -> Self {
        Self {
            content: ContentId::of(bytes),
            size: bytes.len() as u64,
            kind,
        }
    }
}

/// The kind of a file: a link's, or, for a regular file, the one its executable bit says.
/// Where the system keeps no such bit (`executable` is `None`), the kind that the base has
/// for the path if it is executable, and regular otherwise. Where the system makes no links
/// (`links` is false: see [`Options::without_links`](crate::Options::without_links)), a
/// regular file at a path where the base has a link is that link, whatever its bit.
pub(crate) fn kind_of(
    link: bool,
    executable: Option<bool>,
    base: Option<FileKind>,
    links: bool,
) -> FileKind {
    if link || (!links && base == Some(FileKind::Symlink)) {
        return FileKind::Symlink;
    }
    if executable.unwrap_or(base == Some(FileKind::Executable)) {
        FileKind::Executable
    } else {
        FileKind::Regular
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_is_the_content_id_and_the_length_of_the_bytes() {
        let state = FileState::of(b"hello", FileKind::Executable);
        assert_eq!(state.content, ContentId::of(b"hello"));
        assert_eq!(state.size, 5);
        assert_eq!(state.kind, FileKind::Executable);
        assert_ne!(state, FileState::of(b"hello", FileKind::Regular));
    }

    #[test]
    fn the_kind_comes_from_the_bit_or_else_from_the_base() {
        use FileKind::{Executable, Regular, Symlink};
        for links in [true, false] {
            for base in [None, Some(Regular), Some(Executable), Some(Symlink)] {
                assert_eq!(kind_of(true, None, base, links), Symlink);
                assert_eq!(kind_of(true, Some(true), base, links), Symlink);
            }
            for base in [None, Some(Regular), Some(Executable)] {
                assert_eq!(kind_of(false, Some(true), base, links), Executable);
                assert_eq!(kind_of(false, Some(false), base, links), Regular);
            }
            assert_eq!(kind_of(false, None, Some(Executable), links), Executable);
            assert_eq!(kind_of(false, None, Some(Regular), links), Regular);
            assert_eq!(kind_of(false, None, None, links), Regular);
        }
        // Where links are made, a file is a file, whatever the base has.
        assert_eq!(kind_of(false, Some(true), Some(Symlink), true), Executable);
        assert_eq!(kind_of(false, Some(false), Some(Symlink), true), Regular);
        assert_eq!(kind_of(false, None, Some(Symlink), true), Regular);
    }

    #[test]
    fn where_no_links_are_made_a_file_where_the_base_has_a_link_is_that_link() {
        use FileKind::Symlink;
        for executable in [None, Some(false), Some(true)] {
            assert_eq!(kind_of(false, executable, Some(Symlink), false), Symlink);
        }
    }
}
