//! The law of the export, against git itself.
//!
//! Histories are drawn from seeds and made by git (see the support's `maker`): merges,
//! several roots, executable files, links, files that become directories and the reverse,
//! directories removed whole, submodules added, moved and removed, names beyond ASCII and
//! with spaces, signed commits, commits with a merged tag, commits with an `encoding`, a
//! commit of many files now and then; branches, tags lightweight and annotated, a tag of a
//! tag, a tag without a tagger, signed tags. On top of each, a few commits made by hand: an
//! author whose zone is `-0000`, a committer whose zone is `-0000` too, a file renamed.
//!
//! Each history is imported into a repository in memory, exported whole, every branch under
//! the name git had for it, and the stream given to `git fast-import` in a new repository.
//! There, every commit the report calls exact has the id it had, and every other the id
//! the report predicted; nothing else is there; every branch and tag is at the id
//! predicted, and an exact one at the id it had in the history.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests make repositories with git, on a real disk"
)]

use crate::exports;
use crate::support;

use urd_import::config::Config;
use urd_import::export::Reason;

use exports::{
    by_hand, check_law, everything_as_in, fast_import, imported, references_of, stream_of,
};
use support::Scratch;
use support::maker::{Seen, make, references};

/// How many histories are drawn.
const SEEDS: u64 = 6;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_makes_the_ids_the_report_predicts() {
    let mut seen = Seen::default();
    let mut exact = 0;
    let mut reasons = urd_import::export::Reasons::default();
    let mut exact_tags = 0;
    for seed in 0..SEEDS {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let (repo, commits) = make(&scratch, seed, &mut seen);
        by_hand(&scratch, &repo, *commits.last().unwrap());
        references(&scratch, &repo, &commits, seed, &mut seen);
        let source_refs = references_of(&scratch, &repo);

        let api = imported(&repo, Config::default()).await;
        let export = everything_as_in(&api, &repo).await;
        let (stream, report, each) = stream_of(&api, &export).await;
        let target = scratch.path("target.git");
        fast_import(&scratch, &target, &stream);
        check_law(&scratch, &target, &report, &each);

        // An exact branch or tag is where it was in the history.
        let made = references_of(&scratch, &target);
        for out in &report.refs {
            if out.is_exact() {
                assert_eq!(source_refs.get(&out.branch), made.get(&out.branch));
            }
        }
        for tag in &report.tags {
            let name = [b"refs/tags/".as_slice(), tag.name.as_str().as_bytes()].concat();
            if tag.is_exact() {
                assert_eq!(source_refs.get(&name), Some(&tag.id), "{tag:?}");
                exact_tags += 1;
            }
        }
        eprintln!(
            "seed {seed}: {:?}, {:?}, {} of {} tags exact",
            report.commits,
            report.reasons,
            report.tags.iter().filter(|tag| tag.is_exact()).count(),
            report.tags.len()
        );
        exact += report.commits.exact;
        let r = report.reasons;
        reasons.header += r.header;
        reasons.parent += r.parent;
        reasons.person += r.person;
        // A commit with a merged tag differs for that header, and only for it.
        for commit in &each {
            if let Some(Reason::Header(name)) = &commit.reason {
                assert_eq!(name, b"mergetag");
            }
        }
    }
    assert!(exact > 0, "no commit came back exact");
    assert!(exact_tags > 0, "no tag came back exact");
    assert!(reasons.header > 0, "no commit lost a header");
    assert!(reasons.parent > 0, "no commit lost a parent");
    // Every case happened at least once.
    let counts = [
        seen.merges,
        seen.roots,
        seen.executables,
        seen.links,
        seen.file_to_dir,
        seen.dir_to_file,
        seen.dirs_removed,
        seen.gitlinks_added,
        seen.gitlinks_moved,
        seen.gitlinks_removed,
        seen.encodings,
        seen.signed,
        seen.branches,
        seen.lightweight_tags,
        seen.annotated_tags,
        seen.tags_of_tags,
        seen.tags_without_tagger,
        seen.signed_tags,
    ];
    assert!(counts.iter().all(|&n| n > 0), "a case never met: {seen:?}");
}
