//! What the command line says of a text that is not a revision: the failure
//! `invalid-revision`, with the place and what was expected, and a hint that gives every
//! form. The grammar itself is tested with it, in `urd-view`.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_cli::revision::{self, AtPath, Base, Revision};
use urd_cli::{Code, Details};
use urd_types::path::RepoPath;

fn at(back: u64) -> Revision {
    Revision {
        base: Base::WorkingCopy,
        back,
    }
}

#[allow(clippy::unnecessary_wraps, reason = "the table compares options")]
fn path(text: &str) -> Option<RepoPath> {
    Some(RepoPath::new(text).unwrap())
}

#[test]
fn a_refusal_is_the_failure_invalid_revision() {
    let failure = revision::revision("@~x").unwrap_err();
    assert_eq!(failure.code, Code::InvalidRevision);
    assert_eq!(
        failure.message,
        "invalid revision `@~x`: at character 3, expected `~` or the end"
    );
    assert_eq!(
        *failure.details,
        Details::InvalidRevision {
            text: "@~x".to_owned(),
            position: 2,
            expected: "`~` or the end".to_owned(),
        }
    );
    let failure = revision::at_path("ABC:x").unwrap_err();
    assert_eq!(
        failure.message,
        "invalid revision `ABC:x`: at character 4, expected a hex digit: the start of an id \
         has at least 4"
    );
    let failure = revision::revision("maIn").unwrap_err();
    assert_eq!(
        failure.message,
        "invalid revision `maIn`: at character 3, expected a lowercase ASCII letter, a digit, \
         `.`, `_`, `-` or `/`: a name has no upper case"
    );
    // The hint gives every form, with an example of each.
    let hint = failure.hint.unwrap();
    for form in [
        "@~2",
        "1a2b3c4d",
        "main",
        "ref#main",
        "tag#v1.0",
        "git#1a2b3c4",
        "urd help revisions",
    ] {
        assert!(hint.contains(form), "{form}: {hint}");
    }
    assert_eq!(revision::revision("@~2"), Ok(at(2)));
    assert_eq!(
        revision::at_path("@:a"),
        Ok(AtPath {
            revision: at(0),
            path: path("a"),
        })
    );
}
