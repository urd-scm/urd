//! The reader over git and the reader in memory, given the same history, answer the same:
//! references, `HEAD`, objects, and the commits parents first. Each walk is also checked
//! against `git rev-list` itself.
//!
//! The histories are drawn from fixed seeds: the same on every run and every system.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "the tests make repositories with git, on a real disk"
)]

mod support;

use std::collections::BTreeSet;
use std::path::Path;

use support::{History, RefFormat, Rng, Scratch, absent_id, history, parents_first};
use urd_git::oid::Oid;
use urd_import::error::Error;
use urd_import::git::GitRepository;
use urd_import::source::{CommitParents, Head, ObjectReader, Repository};

/// How many histories are drawn.
const CASES: u64 = 40;

/// Whether this system lets a repository of `format` hold names of references that are not
/// UTF-8: reference tables hold them anywhere; files only where the file system takes any
/// bytes in a name.
fn unusual_names_allowed(format: RefFormat) -> bool {
    format == RefFormat::Reftable || cfg!(target_os = "linux")
}

/// Makes the repository of `history` in `scratch`, keeping its references in `format`, and
/// packing objects and references or not.
fn make(scratch: &Scratch, history: &History, format: RefFormat, pack: bool) -> std::path::PathBuf {
    let repo = scratch.init_bare("r.git", format);
    scratch.write_objects(&repo, &history.objects);
    scratch.set_references(&repo, history);
    if pack {
        scratch.ok_in(&repo, &["repack", "-a", "-d", "-q"], b"");
        if format == RefFormat::Files {
            scratch.ok_in(&repo, &["pack-refs", "--all"], b"");
        }
    }
    repo
}

/// A walk run to its end, its commits in its order.
fn walk<R: Repository>(
    source: &R,
    reach: &[Oid],
    leave_out: &[Oid],
) -> Result<Vec<CommitParents>, Error> {
    source.commits(reach, leave_out)?.collect()
}

/// Checks that both readers and git agree on the walk from `reach`, leaving out
/// `leave_out`.
fn check_walk<A: Repository, B: Repository>(
    scratch: &Scratch,
    repo: &Path,
    git: &A,
    memory: &B,
    reach: &[Oid],
    leave_out: &[Oid],
) {
    let by_git = walk(git, reach, leave_out).unwrap();
    let in_memory = walk(memory, reach, leave_out).unwrap();
    assert!(parents_first(&by_git), "git's walk, not parents first");
    assert!(
        parents_first(&in_memory),
        "the walk in memory, not parents first"
    );
    let by_git: BTreeSet<CommitParents> = by_git.into_iter().collect();
    let in_memory: BTreeSet<CommitParents> = in_memory.into_iter().collect();
    let listed: BTreeSet<CommitParents> = scratch
        .rev_list(repo, reach, leave_out)
        .into_iter()
        .collect();
    assert_eq!(by_git, listed, "the walk over git and git rev-list");
    assert_eq!(in_memory, listed, "the walk in memory and git rev-list");
}

#[test]
fn both_readers_answer_the_same() {
    let Some(_) = Scratch::new() else {
        return;
    };
    for seed in 0..CASES {
        let scratch = Scratch::new().unwrap();
        let mut rng = Rng::new(1000 + seed);
        let format = if seed.is_multiple_of(2) {
            RefFormat::Files
        } else {
            RefFormat::Reftable
        };
        let history = history(seed, unusual_names_allowed(format) && rng.percent(70));
        let repo = make(&scratch, &history, format, rng.percent(50));
        let git = GitRepository::open(&repo).unwrap();
        let memory = history.memory();

        // References and HEAD.
        let references = git.references().unwrap();
        assert_eq!(references, memory.references().unwrap(), "seed {seed}");
        assert_eq!(git.head().unwrap(), history.head, "seed {seed}");
        assert_eq!(memory.head().unwrap(), history.head, "seed {seed}");

        // Objects: every one git has, a few it has not, with limits that cut some.
        let mut ids: Vec<Oid> = scratch
            .all_objects(&repo)
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        assert_eq!(
            ids.iter().copied().collect::<BTreeSet<_>>(),
            history.ids(),
            "seed {seed}"
        );
        for _ in 0..3 {
            let at = rng.below(ids.len() + 1);
            ids.insert(at, absent_id(&mut rng));
        }
        let mut git_reader = git.reader().unwrap();
        let mut memory_reader = memory.reader().unwrap();
        for limit in [0, 64, u64::MAX] {
            let by_git: Vec<_> = git_reader
                .read_many(ids.clone(), limit)
                .collect::<Result<_, _>>()
                .unwrap();
            let in_memory: Vec<_> = memory_reader
                .read_many(ids.clone(), limit)
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(by_git, in_memory, "seed {seed}, limit {limit}");
        }
        for &id in ids.iter().take(5) {
            assert_eq!(
                git_reader.read(id, 100).unwrap(),
                memory_reader.read(id, 100).unwrap(),
                "seed {seed}"
            );
        }

        // Walks: from every reference, then from random ends, leaving out others.
        let all: Vec<Oid> = references.iter().map(|r| r.target).collect();
        check_walk(&scratch, &repo, &git, &memory, &all, &[]);
        check_walk(&scratch, &repo, &git, &memory, &[], &[]);
        for _ in 0..4 {
            let reach: Vec<Oid> = (0..=rng.below(4))
                .map(|_| rng.pick(&history.ends))
                .collect();
            let leave_out: Vec<Oid> = (0..rng.below(3)).map(|_| rng.pick(&history.ends)).collect();
            check_walk(&scratch, &repo, &git, &memory, &reach, &leave_out);
        }
        // Everything left out.
        check_walk(
            &scratch,
            &repo,
            &git,
            &memory,
            &history.commits,
            &history.commits,
        );

        // An id that is not there, given to reach or to leave out: both name it.
        let absent = absent_id(&mut rng);
        for (reach, leave_out) in [(vec![absent], vec![]), (all.clone(), vec![absent])] {
            for result in [
                walk(&git, &reach, &leave_out),
                walk(&memory, &reach, &leave_out),
            ] {
                match result {
                    Err(Error::Missing(id)) => assert_eq!(id, absent),
                    other => panic!("seed {seed}: {other:?}"),
                }
            }
        }
    }
}

#[test]
fn a_walk_starts_from_a_commit_or_a_tag_and_ignores_the_rest() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let history = history(7, false);
    let repo = make(&scratch, &history, RefFormat::Files, false);
    let git = GitRepository::open(&repo).unwrap();
    let memory = history.memory();
    for end in history.ends.iter().copied() {
        check_walk(&scratch, &repo, &git, &memory, &[end], &[]);
        check_walk(&scratch, &repo, &git, &memory, &history.commits, &[end]);
    }
}

#[test]
fn head_is_read_whole_whatever_its_name_holds() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let history = history(10, false);
    let repo = make(&scratch, &history, RefFormat::Files, false);
    // Git refuses a space in the name of a reference, and lists none that has one; but
    // `HEAD` written by hand may name one, and git gives that name as it is.
    std::fs::write(repo.join("HEAD"), "ref: refs/heads/a b\n").unwrap();
    let git = GitRepository::open(&repo).unwrap();
    let head = Head::Symbolic(b"refs/heads/a b".to_vec());
    assert_eq!(git.head().unwrap(), head);
    let mut memory = history.memory();
    memory.set_head(head.clone());
    assert_eq!(memory.head().unwrap(), head);
}

#[test]
fn a_symbolic_reference_that_names_nothing_is_not_listed() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let mut history = history(8, false);
    history.references.push((
        b"refs/remotes/origin/HEAD".to_vec(),
        support::Target::Symbolic(b"refs/heads/gone".to_vec()),
    ));
    history.references.sort();
    history.references.dedup_by(|a, b| a.0 == b.0);
    let repo = make(&scratch, &history, RefFormat::Files, false);
    let git = GitRepository::open(&repo).unwrap();
    let references = git.references().unwrap();
    assert!(
        references
            .iter()
            .all(|r| r.name != b"refs/remotes/origin/HEAD"),
        "{references:?}"
    );
    assert_eq!(references, history.memory().references().unwrap());
}

/// Git before 2.44 peels a tag of a tag one step only in `for-each-ref`: the reader peels
/// it to its end all the same. A program in the place of git gives the answers of such a
/// git: the fields of the tag itself, which name the object one step down.
#[cfg(unix)]
#[test]
fn a_tag_of_a_tag_is_peeled_to_its_end_whatever_git_peels() {
    use std::os::unix::fs::PermissionsExt as _;

    let Some(scratch) = Scratch::new() else {
        return;
    };
    let program = scratch.path("peel-once-git");
    std::fs::write(
        &program,
        "#!/bin/sh\nif [ \"$1\" = for-each-ref ]; then\n  exec git for-each-ref '--format=%(objectname)%00%(object)%00%(type)%00%(symref)%00%(refname)'\nfi\nexec git \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Every history with an annotated tag has a tag of it, and some a tag of that.
    let mut tags_of_tags = 0;
    for seed in 0..12 {
        let history = history(seed, false);
        let repo = make(&scratch, &history, RefFormat::Files, false);
        let git = GitRepository::open_with(&program, &repo).unwrap();
        let expected = history.memory().references().unwrap();
        tags_of_tags += expected
            .iter()
            .filter(|r| r.name == b"refs/tags/outer")
            .count();
        assert_eq!(git.references().unwrap(), expected, "seed {seed}");
        std::fs::remove_dir_all(&repo).unwrap();
    }
    assert!(tags_of_tags > 3, "{tags_of_tags} tags of tags");
}
