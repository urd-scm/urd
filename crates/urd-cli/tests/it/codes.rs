//! The table of codes in the crate documentation is the code's: every code listed once,
//! with its exit code.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::BTreeMap;

use urd_cli::{Code, Exit};

/// The rows `| `code` | exit | ... |` of the crate documentation.
fn table() -> Vec<(String, u8)> {
    include_str!("../../src/lib.rs")
        .lines()
        .filter_map(|line| line.strip_prefix("//! | `"))
        .map(|row| {
            let (code, rest) = row.split_once('`').unwrap();
            let exit = rest.trim_start_matches(" |").split('|').next().unwrap();
            (code.to_owned(), exit.trim().parse().unwrap())
        })
        .collect()
}

#[test]
fn every_code_is_in_the_table_once_with_its_exit_code() {
    let rows = table();
    let listed: BTreeMap<String, u8> = rows.iter().cloned().collect();
    assert_eq!(listed.len(), rows.len(), "a code is listed twice: {rows:?}");
    let codes: BTreeMap<String, u8> = Code::ALL
        .iter()
        .map(|code| (code.as_str().to_owned(), code.exit().code()))
        .collect();
    assert_eq!(listed, codes);
}

#[test]
fn codes_have_distinct_names_in_lowercase_words() {
    let names: Vec<&str> = Code::ALL.iter().map(|code| code.as_str()).collect();
    for name in &names {
        assert!(
            name.split('-')
                .all(|word| !word.is_empty() && word.bytes().all(|b| b.is_ascii_lowercase())),
            "{name}"
        );
    }
    let mut unique = names.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), names.len());
}

#[test]
fn all_holds_every_code() {
    // A code added to the enum fails to compile here until it is placed in `Code::ALL`.
    for code in Code::ALL {
        match code {
            Code::Usage
            | Code::NotARepository
            | Code::InvalidConfig
            | Code::NoIdentity
            | Code::InvalidRevision
            | Code::UnknownRevision
            | Code::AmbiguousRevision
            | Code::NoSuchPath
            | Code::NotAFile
            | Code::Io
            | Code::IncompleteRepository
            | Code::AlreadyARepository
            | Code::InUse
            | Code::UnknownFormat
            | Code::DamagedRepository
            | Code::EmptyMessage
            | Code::Problems
            | Code::NothingToCommit
            | Code::ChangedDuringRead
            | Code::WorkspaceMoved
            | Code::Rejected
            | Code::NotAGitRepository
            | Code::GitFailed
            | Code::OtherConfiguration
            | Code::NoSuchReference
            | Code::UnknownSource
            | Code::ImportFailed
            | Code::NotVerified
            | Code::NotExact
            | Code::ExportFailed
            | Code::StreamRefused
            | Code::InvalidMarks
            | Code::InvalidUrl
            | Code::UnknownRemote
            | Code::RemoteExists
            | Code::InvalidToken
            | Code::CannotSign
            | Code::Unreachable
            | Code::Unauthenticated
            | Code::Denied
            | Code::ServerFailed
            | Code::AlreadyRemote
            | Code::NotRemote
            | Code::NotPublished
            | Code::UncommittedChanges
            | Code::Diverged
            | Code::NotEmpty
            | Code::NoSuchWorkspace
            | Code::WorkspaceExists
            | Code::WorkspaceDropped
            | Code::NotForward
            | Code::RefMoved
            | Code::NoSuchVersion
            | Code::NothingToUndo
            | Code::NotAWorkspace
            | Code::Followed
            | Code::NoSuchRegion
            | Code::ChangedDuringCall
            | Code::RegionsChanged
            | Code::VirtualWorkingCopy
            | Code::NoDaemon
            | Code::NotMounted
            | Code::RedirectRefused
            | Code::Conflict
            | Code::MergeConflicts
            | Code::NoSuchParent
            | Code::MergeNeedsParent
            | Code::NotInStack
            | Code::RebaseConflict
            | Code::Conflicted
            | Code::ConflictsLeft => {}
        }
    }
    assert_eq!(Code::ALL.len(), 71);
}

#[test]
fn the_table_of_exit_codes_has_each_once() {
    let listed: Vec<u8> = include_str!("../../src/lib.rs")
        .lines()
        .filter_map(|line| line.strip_prefix("//! | "))
        .filter_map(|row| row.split(' ').next()?.parse().ok())
        .collect();
    assert_eq!(listed, [0, 1, 2, 3, 4]);
}

#[test]
fn exit_codes_are_fixed() {
    assert_eq!(
        [
            Exit::Ok,
            Exit::Error,
            Exit::Conflict,
            Exit::Rejected,
            Exit::Retry
        ]
        .map(Exit::code),
        [0, 1, 2, 3, 4]
    );
}
