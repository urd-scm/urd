//! What the tests of the export share: a history of git imported into a repository in
//! memory, the stream of an export given to `git fast-import` in a new repository, and the
//! law that the ids git makes are those the report predicted.

#![allow(
    dead_code,
    unreachable_pub,
    reason = "each test file uses its own part of the support"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use urd_engine::RepoApi;
use urd_git::oid::Oid;
use urd_import::config::Config;
use urd_import::export::{CommitReport, Export, Report, export};
use urd_import::git::GitRepository;
use urd_import::names::propose;
use urd_import::pipeline::{Import, import};
use urd_import::source::Repository as _;

use crate::imports::{MemoryApi, in_memory, memory_api, source};
use crate::support::Scratch;

/// Imports the repository of git `repo` into a new repository in memory, every branch and
/// tag `propose` names, under `config`.
pub async fn imported(repo: &Path, config: Config) -> MemoryApi {
    let api = memory_api().await;
    import_into(&api, repo, config).await;
    api
}

/// Imports the repository of git `repo` into `api`, every branch and tag `propose` names,
/// under `config`.
pub async fn import_into<A: RepoApi + Clone + 'static>(api: &A, repo: &Path, config: Config) {
    let env = urd_env::RealEnv::new();
    let git = GitRepository::open(repo).unwrap();
    let proposal = propose(&git.references().unwrap(), &git.head().unwrap());
    import(
        &env,
        git,
        api,
        in_memory(),
        Import::new(source(), config).with_proposal(&proposal),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
}

/// The export of every ref and tag of `api`, each ref as the branch git had for it in
/// `repo`, which `api` imported.
pub async fn everything_as_in<A: RepoApi>(api: &A, repo: &Path) -> Export {
    let git = GitRepository::open(repo).unwrap();
    let proposal = propose(&git.references().unwrap(), &git.head().unwrap());
    let mut export = Export::everything(api).await.unwrap();
    for out in &mut export.refs {
        if let Some(named) = proposal.refs.iter().find(|named| named.name == out.name) {
            let branch = named
                .reference
                .name
                .strip_prefix(b"refs/heads/")
                .unwrap()
                .to_vec();
            out.branch = urd_git::stream::RefName::new(branch).unwrap();
        }
    }
    export
}

/// The stream of `export` of `api`, its report, and the report of each commit in the
/// order written.
pub async fn stream_of<A: RepoApi>(
    api: &A,
    export_: &Export,
) -> (Vec<u8>, Report, Vec<CommitReport>) {
    let mut each = Vec::new();
    let (report, stream) = export(api, export_, Vec::new(), |commit| {
        each.push(commit.clone());
    })
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    (stream, report, each)
}

/// Gives `stream` to `git fast-import` in `target`, made bare if it is not there, and
/// checks that git took it.
pub fn fast_import(scratch: &Scratch, target: &Path, stream: &[u8]) {
    if !target.exists() {
        let output = scratch
            .git()
            .args(["init", "-q", "--bare"])
            .arg(target)
            .output()
            .unwrap();
        assert!(output.status.success(), "git init: {output:?}");
    }
    let output = scratch.run_in(target, &["fast-import", "--quiet"], stream);
    assert!(
        output.status.success(),
        "git fast-import: {}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&stream[..stream.len().min(4000)])
    );
}

/// The references of `repo`, by whole name.
pub fn references_of(scratch: &Scratch, repo: &Path) -> BTreeMap<Vec<u8>, Oid> {
    let out = scratch.ok_in(
        repo,
        &["for-each-ref", "--format=%(objectname) %(refname)"],
        b"",
    );
    out.split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (id, name) = line.split_at(40);
            (name[1..].to_vec(), Oid::from_hex(id).unwrap())
        })
        .collect()
}

/// Every commit `repo` holds that its references reach.
pub fn commits_of(scratch: &Scratch, repo: &Path) -> BTreeSet<Oid> {
    let out = scratch.ok_in(repo, &["rev-list", "--all"], b"");
    crate::support::ids(&out).into_iter().collect()
}

/// Checks the law of an export into the new repository `target`: every commit is there at
/// the id the report predicted, which is the id it had where the report calls it exact;
/// nothing else is there; each ref and tag is at its predicted id, and at the one it had
/// where the report calls it exact.
pub fn check_law(scratch: &Scratch, target: &Path, report: &Report, each: &[CommitReport]) {
    let commits = commits_of(scratch, target);
    let predicted: BTreeSet<Oid> = each.iter().map(|commit| commit.id).collect();
    assert_eq!(
        predicted.len(),
        each.len(),
        "two commits predicted at one id"
    );
    assert_eq!(commits, predicted, "the commits git made");
    assert_eq!(report.commits.exported, each.len() as u64);
    let mut exact = 0;
    let mut made = 0;
    for commit in each {
        match commit.original {
            Some(original) if commit.reason.is_none() => {
                assert_eq!(commit.id, original, "{commit:?} is exact");
                exact += 1;
            }
            Some(original) => assert_ne!(commit.id, original, "{commit:?} differs"),
            None => {
                assert_eq!(commit.reason, None, "{commit:?} has no id to keep");
                made += 1;
            }
        }
    }
    assert_eq!(report.commits.exact, exact);
    assert_eq!(report.commits.made, made);
    assert_eq!(
        report.commits.differ,
        report.commits.exported - exact - made
    );
    let references = references_of(scratch, target);
    let mut expected = BTreeMap::new();
    for out in &report.refs {
        expected.insert(out.branch.clone(), out.id);
        assert_eq!(out.is_exact(), out.original == Some(out.id));
    }
    for tag in &report.tags {
        let name = [b"refs/tags/".as_slice(), tag.name.as_str().as_bytes()].concat();
        expected.insert(name, tag.id);
        match tag.original {
            Some(original) => assert_eq!(
                tag.reason.is_none(),
                original == tag.id,
                "{tag:?}: exact when it has no reason"
            ),
            None => assert_eq!(tag.reason, None),
        }
    }
    assert_eq!(references, expected, "the references git made");
}

/// A path for a new repository of git in `scratch`.
pub fn new_repo(scratch: &Scratch, name: &str) -> PathBuf {
    scratch.path(name)
}
