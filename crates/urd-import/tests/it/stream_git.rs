//! The import of streams `git fast-export` writes of histories made by git, drawn from
//! seeds (merges, roots, links, executables, submodules, files that become directories,
//! encodings, signed commits, tags of every kind):
//!
//! - every commit is mapped through its `original-oid`, and carries git's tree: `verify`,
//!   the check behind `urd import verify git`, passes on every commit;
//! - each changeset is the one the import of git makes of the same commit, but for the
//!   commit's id (`import.git.sha1`), which a stream does not carry, and for what the stream
//!   can't carry of it (a `mergetag`);
//! - the refs and tags are those the import of git makes, but for the branch `HEAD` names,
//!   which a stream does not say.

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

use crate::imports;
use crate::streams;
use crate::support;

use std::collections::BTreeMap;
use std::path::Path;

use urd_engine::{RepoApi, SourceId};
use urd_env::RealEnv;
use urd_git::oid::Oid;
use urd_import::config::Config;
use urd_import::convert::{HEADERS, SHA1};
use urd_import::git::GitRepository;
use urd_import::names::propose;
use urd_import::pipeline::{Import, import};
use urd_import::source::Repository as _;
use urd_import::stream::StreamLimits;
use urd_import::verify::{Verify, verify};
use urd_types::changeset::{FileChange, FileChanges};
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;

use imports::{MemoryApi, in_memory, memory_api};
use streams::{extra_bytes, import_bytes, import_of, imported, source};
use support::Scratch;
use support::maker::{Seen, make, references};

/// The stream `git fast-export` writes of every reference of `repo`, with each commit's id
/// as its `original-oid`.
fn fast_export(scratch: &Scratch, repo: &Path) -> Vec<u8> {
    scratch.ok_in(
        repo,
        &[
            "fast-export",
            "--all",
            "--show-original-ids",
            "--reencode=no",
            "--mark-tags",
            "--signed-tags=verbatim",
            "--signed-commits=verbatim",
            "--tag-of-filtered-object=drop",
        ],
        b"",
    )
}

/// The file changes of `id`, in order.
async fn file_changes(api: &MemoryApi, id: ChangesetId) -> Vec<(RepoPath, FileChange)> {
    let mut changes = Vec::new();
    let mut after = None;
    loop {
        let page = api.file_changes(id, after.as_ref(), 1000).await.unwrap();
        after = page.changes.last().map(|(path, _)| path.clone());
        changes.extend(page.changes);
        if !page.more {
            return changes;
        }
    }
}

/// Each commit's changeset in `api`, by the map of `source`.
async fn map_of<A: RepoApi>(
    api: &A,
    source: &urd_engine::SourceName,
    commits: &[Oid],
) -> BTreeMap<Oid, ChangesetId> {
    let ids: Vec<SourceId> = commits
        .iter()
        .map(|id| SourceId::new(id.as_bytes().to_vec()).unwrap())
        .collect();
    let mapped = api.mapped_ids(source, &ids).await.unwrap();
    commits
        .iter()
        .zip(mapped)
        .map(|(&commit, changeset)| {
            (
                commit,
                changeset.unwrap_or_else(|| panic!("{commit} is not mapped")),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(
    clippy::too_many_lines,
    reason = "one history after another, each checked whole"
)]
async fn streams_of_git_import_every_commit_with_its_tree() {
    let mut seen = Seen::default();
    let (mut commits_checked, mut same_as_git, mut headers_lost, mut reloads) = (0, 0, 0, 0);
    for seed in 0..12 {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let (repo, made) = make(&scratch, seed, &mut seen);
        references(&scratch, &repo, &made, seed, &mut seen);
        // The commits a stream of every reference holds: those they reach.
        let commits = support::ids(&scratch.ok_in(&repo, &["rev-list", "--all"], b""));
        let stream = fast_export(&scratch, &repo);

        let api = memory_api().await;
        let report = imported(&api, &stream).await;
        assert_eq!(report.commits.read, commits.len() as u64, "seed {seed}");
        assert_eq!(report.commits.mapped, commits.len() as u64, "seed {seed}");
        // Holding no tree but the branches', it reads every other first parent's again from the
        // repository, with what it keeps outside Urd's tree: the same changesets.
        let reread = memory_api().await;
        let report = import_bytes(
            &reread,
            &stream,
            import_of().with_batch(3).with_limits(StreamLimits {
                trees: 0,
                ..StreamLimits::default()
            }),
        )
        .await
        .unwrap();
        reloads += report.stages.reload.count;
        assert_eq!(
            imports::end_state(&reread, &source(), &commits).await,
            imports::end_state(&api, &source(), &commits).await,
            "seed {seed}: holding no tree"
        );

        // Every commit carries its tree, as `urd import verify git` checks it.
        let mut mismatches = Vec::new();
        let verified = verify(
            &RealEnv::new(),
            GitRepository::open(&repo).unwrap(),
            &api,
            &Verify::new(source()),
            |checked| {
                if !checked.is_match() {
                    mismatches.push(checked.clone());
                }
            },
        )
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: {error}"));
        assert_eq!(mismatches, Vec::new(), "seed {seed}");
        assert_eq!(verified.walked, commits.len() as u64);
        assert_eq!(verified.mapped, verified.walked, "seed {seed}");
        assert_eq!(verified.checked, verified.walked);
        commits_checked += commits.len();

        // The import of git, of the same history.
        let git = memory_api().await;
        let git_repo = GitRepository::open(&repo).unwrap();
        let proposal = propose(&git_repo.references().unwrap(), &git_repo.head().unwrap());
        import(
            &RealEnv::new(),
            git_repo,
            &git,
            in_memory(),
            Import::new(imports::source(), Config::default()).with_proposal(&proposal),
        )
        .await
        .unwrap();
        let ours = map_of(&api, &source(), &commits).await;
        // The import of git imports what the references it names reach: not those only a
        // branch of a name Urd can't take reaches.
        let named: Vec<Oid> = {
            let ids: Vec<SourceId> = commits
                .iter()
                .map(|id| SourceId::new(id.as_bytes().to_vec()).unwrap())
                .collect();
            let mapped = git.mapped_ids(&imports::source(), &ids).await.unwrap();
            commits
                .iter()
                .zip(mapped)
                .filter_map(|(&commit, at)| at.map(|_| commit))
                .collect()
        };
        assert!(
            named.len() * 2 > commits.len(),
            "seed {seed}: {} named",
            named.len()
        );
        let theirs = map_of(&git, &imports::source(), &named).await;
        let commit_of: BTreeMap<ChangesetId, Oid> = ours
            .iter()
            .map(|(&commit, &changeset)| (changeset, commit))
            .collect();
        let git_commit_of: BTreeMap<ChangesetId, Oid> = theirs
            .iter()
            .map(|(&commit, &changeset)| (changeset, commit))
            .collect();
        for &commit in &named {
            let a = streams::changeset(&api, ours[&commit]).await;
            let b = streams::changeset(&git, theirs[&commit]).await;
            seen.sharded += usize::from(matches!(a.file_changes, FileChanges::Sharded(_)));
            let parents = |of: &BTreeMap<ChangesetId, Oid>, ids: &[ChangesetId]| -> Vec<Oid> {
                ids.iter().map(|id| of[id]).collect()
            };
            assert_eq!(
                parents(&commit_of, &a.parents),
                parents(&git_commit_of, &b.parents),
                "seed {seed}: the parents of {commit}"
            );
            assert_eq!(
                (
                    &a.author,
                    a.author_time,
                    &a.committer,
                    a.commit_time,
                    &a.message
                ),
                (
                    &b.author,
                    b.author_time,
                    &b.committer,
                    b.commit_time,
                    &b.message
                ),
                "seed {seed}: {commit}"
            );
            assert_eq!(
                file_changes(&api, ours[&commit]).await,
                file_changes(&git, theirs[&commit]).await,
                "seed {seed}: the file changes of {commit}"
            );
            let mut expected = b.extra.clone();
            expected.remove(SHA1);
            let mergetag = extra_bytes(&b, HEADERS)
                .is_some_and(|headers| headers.windows(8).any(|w| w == b"mergetag"));
            if mergetag {
                headers_lost += 1;
                expected.remove(HEADERS);
            }
            assert_eq!(a.extra, expected, "seed {seed}: what {commit} keeps");
            same_as_git += 1;
        }

        // The refs and tags of the import of git, but `main`, which the branch `HEAD`
        // names becomes there: a stream does not say which.
        let ours_refs = api.refs(None, 1000).await.unwrap();
        let git_refs = git.refs(None, 1000).await.unwrap();
        let named = |page: &urd_engine::RefsPage, of: &BTreeMap<ChangesetId, Oid>| {
            page.refs
                .iter()
                .map(|(name, reference)| (name.as_str().to_owned(), of[&reference.head]))
                .collect::<BTreeMap<String, Oid>>()
        };
        let ours_named = named(&ours_refs, &commit_of);
        let mut git_named = named(&git_refs, &git_commit_of);
        if let Some(main) = git_named.remove("main") {
            let head = proposal
                .refs
                .iter()
                .find(|named| named.name.as_str() == "main")
                .unwrap();
            let branch =
                String::from_utf8(head.reference.name["refs/heads/".len()..].to_vec()).unwrap();
            if urd_engine::RefName::new(&branch).is_ok() {
                git_named.insert(branch, main);
            }
        }
        for (name, commit) in &git_named {
            assert_eq!(
                ours_named.get(name),
                Some(commit),
                "seed {seed}: the ref {name}"
            );
        }
        let ours_tags = api.tags(None, 1000).await.unwrap();
        let git_tags = git.tags(None, 1000).await.unwrap();
        let tagged = |page: &urd_engine::TagsPage, of: &BTreeMap<ChangesetId, Oid>| {
            page.tags
                .iter()
                .map(|(name, tag)| (name.as_str().to_owned(), of[&tag.changeset]))
                .collect::<BTreeMap<String, Oid>>()
        };
        assert_eq!(
            tagged(&ours_tags, &commit_of),
            tagged(&git_tags, &git_commit_of),
            "seed {seed}: the tags"
        );
    }
    println!(
        "{commits_checked} commits checked by their trees, {same_as_git} the same as git's \
         import makes them, {headers_lost} with a `mergetag` the stream can't carry; {seen:?}"
    );
    assert!(seen.merges > 0 && seen.gitlinks_added > 0 && seen.encodings > 0 && seen.signed > 0);
    assert!(seen.sharded > 0, "no commit of many files");
    assert!(headers_lost > 0, "no commit with a mergetag");
    assert!(reloads > 30, "{reloads} trees read again");
}
