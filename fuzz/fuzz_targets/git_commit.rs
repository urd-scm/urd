//! Commits of git from untrusted bytes.
//!
//! `Commit::parse` must never panic, and must keep the law: a commit it accepts is written
//! back to the very bytes it was read from. It refuses exactly what the reading of headers
//! refuses, plus ids that are not ids where the block holds one. A regular commit is made
//! again from its typed parts alone to the same bytes; what is irregular names headers that
//! exist.

#![no_main]

use std::borrow::Cow;

use libfuzzer_sys::fuzz_target;
use urd_git::commit::Commit;
use urd_git::headed::{Headed, Irregularity};
use urd_git::oid::{Kind, oid};

fuzz_target!(|bytes: &[u8]| {
    let headed = Headed::parse(bytes);
    let commit = match Commit::parse(bytes) {
        Ok(commit) => commit,
        Err(error) => {
            // A refusal of the headers is the same whichever way they are read.
            if let Err(header_error) = headed {
                assert_eq!(error, header_error);
            }
            return;
        }
    };
    assert_eq!(
        commit.to_bytes(),
        bytes,
        "accepted bytes it does not give back"
    );
    assert_eq!(commit.headed(), &headed.unwrap());
    assert_eq!(commit.oid(), oid(Kind::Commit, bytes));
    assert_eq!(Commit::parse(bytes).unwrap().into_owned().to_bytes(), bytes);

    let headers = commit.headers().len();
    for irregularity in commit.irregularities() {
        match irregularity {
            Irregularity::Missing { index, .. } => assert!(*index <= headers),
            other => assert!(other.index() < headers),
        }
    }
    if commit.is_regular() {
        let made = Commit::new(
            commit.tree().unwrap(),
            commit.parents(),
            &commit.author().unwrap(),
            &commit.committer().unwrap(),
            commit.rest().to_vec(),
            commit.message().map(Cow::Borrowed),
        );
        assert_eq!(made.to_bytes(), bytes, "a regular commit not made again");
        assert_eq!(made, commit);
    }
});
