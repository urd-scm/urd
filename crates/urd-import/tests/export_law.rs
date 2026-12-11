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

mod exports;
mod imports;
mod support;

use std::fmt::Write as _;
use std::path::Path;

use urd_git::oid::Oid;
use urd_import::config::Config;
use urd_import::export::Reason;

use exports::{check_law, everything_as_in, fast_import, imported, references_of, stream_of};
use support::Scratch;
use support::maker::{Seen, make, references};

/// How many histories are drawn.
const SEEDS: u64 = 6;

/// The tree, then the entries of the tree of `commit` in `repo`, recursively: mode, id and
/// path.
fn entries_of(scratch: &Scratch, repo: &Path, commit: Oid) -> Vec<(String, Oid, String)> {
    let out = scratch.ok_in(
        repo,
        &["ls-tree", "-r", "--full-tree", &commit.to_string()],
        b"",
    );
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|line| {
            let (meta, path) = line.split_once('\t').unwrap();
            let mut fields = meta.split(' ');
            let mode = fields.next().unwrap().to_owned();
            let _kind = fields.next();
            let id = Oid::from_hex(fields.next().unwrap().as_bytes()).unwrap();
            (mode, id, path.to_owned())
        })
        .collect()
}

/// A tree of `entries`, made by git from an index.
fn tree_of(scratch: &Scratch, repo: &Path, entries: &[(String, Oid, String)]) -> Oid {
    let index = scratch.path("export-index");
    let _ = std::fs::remove_file(&index);
    let mut lines = String::new();
    for (mode, id, path) in entries {
        writeln!(lines, "{mode} {id}\t{path}").unwrap();
    }
    let mut git = scratch.git();
    git.env("GIT_DIR", repo)
        .env("GIT_INDEX_FILE", &index)
        .args(["update-index", "--index-info"])
        .stdin(std::process::Stdio::piped());
    let mut child = git.spawn().unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), lines.as_bytes()).unwrap();
    assert!(child.wait().unwrap().success());
    let mut git = scratch.git();
    git.env("GIT_DIR", repo)
        .env("GIT_INDEX_FILE", &index)
        .arg("write-tree");
    let out = git.output().unwrap();
    assert!(out.status.success());
    Oid::from_hex(out.stdout.trim_ascii()).unwrap()
}

/// Writes the commit of `bytes` in `repo`, as it is.
fn write_commit(scratch: &Scratch, repo: &Path, bytes: &[u8]) -> Oid {
    let out = scratch.ok_in(
        repo,
        &[
            "hash-object",
            "-t",
            "commit",
            "-w",
            "--literally",
            "--stdin",
        ],
        bytes,
    );
    Oid::from_hex(out.trim_ascii()).unwrap()
}

/// Commits by hand on top of `last`: an author in the zone `-0000`, then a committer in
/// it too, then a file renamed; the branch `by-hand` at the last.
fn by_hand(scratch: &Scratch, repo: &Path, last: Oid) {
    let entries = entries_of(scratch, repo, last);
    let tree = tree_of(scratch, repo, &entries);
    let first = write_commit(
        scratch,
        repo,
        format!(
            "tree {tree}\nparent {last}\nauthor A U Thor <a@example.com> 1500000000 -0000\ncommitter C O Mitter <c@example.com> 1500000100 +0200\n\nthe zone -0000\n"
        )
        .as_bytes(),
    );
    let second = write_commit(
        scratch,
        repo,
        format!(
            "tree {tree}\nparent {first}\nauthor A U Thor <a@example.com> 1500000200 -0000\ncommitter A U Thor <a@example.com> 1500000200 -0000\n\nboth in -0000\n"
        )
        .as_bytes(),
    );
    // A file renamed: the same blob at a new path.
    let mut renamed = entries.clone();
    if let Some(file) = renamed.iter_mut().find(|(mode, _, _)| mode == "100644") {
        file.2 = format!("renamed/{}", file.2.replace('/', "-"));
    }
    let tree = tree_of(scratch, repo, &renamed);
    let third = write_commit(
        scratch,
        repo,
        format!(
            "tree {tree}\nparent {second}\nauthor A U Thor <a@example.com> 1500000300 +0000\ncommitter A U Thor <a@example.com> 1500000300 +0000\n\na file renamed\n"
        )
        .as_bytes(),
    );
    scratch.ok_in(
        repo,
        &["update-ref", "refs/heads/by-hand", &third.to_string()],
        b"",
    );
}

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
