//! What the tests of the export share: a history of git imported into a repository in
//! memory, the stream of an export given to `git fast-import` in a new repository, and the
//! law that the ids git makes are those the report predicted; for the exact export, git's
//! objects written to a repository, and the law that each object and reference is there at
//! the id it had.

#![allow(
    dead_code,
    unreachable_pub,
    reason = "each test file uses its own part of the support"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests make repositories with git, on a real disk"
)]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

pub mod made;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use urd_engine::RepoApi;
use urd_git::commit::Commit;
use urd_git::oid::{Kind, Oid};
use urd_git::tag::Tag as GitTag;
use urd_git::tree::{EntryKind, entries};
use urd_import::config::Config;
use urd_import::export::exact::{GitReport, GitTarget, to_git};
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

/// The tree, then the entries of the tree of `commit` in `repo`, recursively: mode, id and
/// path.
pub fn entries_of(scratch: &Scratch, repo: &Path, commit: Oid) -> Vec<(String, Oid, String)> {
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
pub fn tree_of(scratch: &Scratch, repo: &Path, entries: &[(String, Oid, String)]) -> Oid {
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
pub fn write_commit(scratch: &Scratch, repo: &Path, bytes: &[u8]) -> Oid {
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
pub fn by_hand(scratch: &Scratch, repo: &Path, last: Oid) {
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

/// Exports `export` of `api` exactly to `target`: gives the report and each commit's, in the
/// order written.
pub async fn to_git_of<A: RepoApi>(
    api: &A,
    export_: &Export,
    target: &GitTarget,
) -> (GitReport, Vec<CommitReport>) {
    let env = urd_env::RealEnv::new();
    let mut each = Vec::new();
    let report = to_git(&env, api, export_, target, |commit| {
        each.push(commit.clone());
    })
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    (report, each)
}

/// Every object of `repo`, with its kind.
pub fn objects_of(scratch: &Scratch, repo: &Path) -> BTreeMap<Oid, Kind> {
    scratch
        .all_objects(repo)
        .into_iter()
        .map(|(id, kind, _)| (id, kind))
        .collect()
}

/// The objects `git rev-list --objects` reaches from `ids` in `repo`: the tags on the way,
/// the commits, their trees and blobs; never what a gitlink names.
pub fn reachable(scratch: &Scratch, repo: &Path, ids: &[Oid]) -> BTreeSet<Oid> {
    let mut input = String::new();
    for id in ids {
        writeln!(input, "{id}").unwrap();
    }
    let out = scratch.ok_in(
        repo,
        &["rev-list", "--objects", "--no-object-names", "--stdin"],
        input.as_bytes(),
    );
    crate::support::ids(&out).into_iter().collect()
}

/// What the directory of packs of `repo` holds: its packs, their indexes, and anything
/// else.
pub fn pack_dir(repo: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(repo.join("objects/pack"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    found.sort();
    found
}

/// The most deltas a chain of the export holds, as `git gc` makes them by default.
pub const MAX_DEPTH: u32 = 50;

/// An entry of a pack, as `git verify-pack -v` lists it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackEntry {
    pub id: Oid,
    pub kind: Kind,
    pub offset: u64,
    /// For a delta, its depth and its base.
    pub delta: Option<(u32, Oid)>,
}

/// The objects of the pack `pack` of `repo`, as `git verify-pack -v` lists them: id and
/// kind, in the order of their offsets.
pub fn pack_objects(scratch: &Scratch, repo: &Path, pack: &Path) -> Vec<(Oid, Kind)> {
    pack_entries(scratch, repo, pack)
        .into_iter()
        .map(|entry| (entry.id, entry.kind))
        .collect()
}

/// The entries of the pack `pack` of `repo`, as `git verify-pack -v` lists them, in the
/// order of their offsets.
pub fn pack_entries(scratch: &Scratch, repo: &Path, pack: &Path) -> Vec<PackEntry> {
    let out = scratch.ok_in(
        repo,
        &[
            OsStr::new("verify-pack"),
            OsStr::new("-v"),
            pack.as_os_str(),
        ],
        b"",
    );
    let mut listed: Vec<PackEntry> = String::from_utf8(out)
        .unwrap()
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let kind = Kind::from_name(fields.get(1)?.as_bytes())?;
            // An entry that is a delta has two fields more: its depth and its base.
            let delta = match fields.len() {
                5 => None,
                7 => Some((
                    fields[5].parse().unwrap(),
                    Oid::from_hex(fields[6].as_bytes()).unwrap(),
                )),
                _ => panic!("an entry of verify-pack: {line}"),
            };
            Some(PackEntry {
                id: Oid::from_hex(fields[0].as_bytes()).unwrap(),
                kind,
                offset: fields[4].parse().unwrap(),
                delta,
            })
        })
        .collect();
    listed.sort_by_key(|entry| entry.offset);
    listed
}

/// The objects the object `id`, of kind `kind`, of `repo` names: a tree's entries but its
/// gitlinks, a commit's tree and parents, a tag's object.
pub fn named_by(scratch: &Scratch, repo: &Path, id: Oid, kind: Kind) -> Vec<Oid> {
    let bytes = scratch.cat(repo, kind, id);
    match kind {
        Kind::Blob => Vec::new(),
        Kind::Tree => entries(&bytes)
            .map(Result::unwrap)
            .filter(|entry| {
                matches!(
                    entry.mode().kind(),
                    Some(
                        EntryKind::File
                            | EntryKind::Executable
                            | EntryKind::Symlink
                            | EntryKind::Directory
                    )
                )
            })
            .map(|entry| entry.oid())
            .collect(),
        Kind::Commit => {
            let commit = Commit::parse(&bytes).unwrap();
            commit
                .tree()
                .into_iter()
                .chain(commit.parents().iter().copied())
                .collect()
        }
        Kind::Tag => GitTag::parse(&bytes)
            .unwrap()
            .object()
            .into_iter()
            .collect(),
    }
}

/// Checks the packs of `repo`: no object is written twice, in one pack or in two, but those
/// of `again`; each comes after every object it names that its pack holds; a delta is of an
/// object of its kind before it in its pack, at most [`MAX_DEPTH`] deep. Gives the objects
/// of each pack.
pub fn check_packs(scratch: &Scratch, repo: &Path, again: &[Oid]) -> Vec<Vec<(Oid, Kind)>> {
    let mut all = BTreeSet::new();
    let mut packs = Vec::new();
    for pack in pack_dir(repo) {
        if pack.extension() != Some(OsStr::new("pack")) {
            continue;
        }
        let entries = pack_entries(scratch, repo, &pack);
        let kinds: BTreeMap<Oid, (u64, Kind)> = entries
            .iter()
            .map(|entry| (entry.id, (entry.offset, entry.kind)))
            .collect();
        for entry in &entries {
            if let Some((depth, base)) = entry.delta {
                assert!(depth <= MAX_DEPTH, "{entry:?}: too deep");
                assert_eq!(
                    kinds
                        .get(&base)
                        .map(|&(offset, kind)| (offset < entry.offset, kind)),
                    Some((true, entry.kind)),
                    "{entry:?}: its base is of its kind, before it in its pack"
                );
            }
        }
        let objects: Vec<(Oid, Kind)> =
            entries.iter().map(|entry| (entry.id, entry.kind)).collect();
        let at: BTreeMap<Oid, usize> = objects
            .iter()
            .enumerate()
            .map(|(n, (id, _))| (*id, n))
            .collect();
        for (n, (id, kind)) in objects.iter().enumerate() {
            assert!(all.insert(*id) || again.contains(id), "{id} written twice");
            for named in named_by(scratch, repo, *id, *kind) {
                if let Some(&before) = at.get(&named) {
                    assert!(
                        before < n,
                        "the {kind} {id} is written before {named}, which it names"
                    );
                }
            }
        }
        packs.push(objects);
    }
    packs
}

/// Whether `git fsck --strict` finds nothing wrong in `repo`.
pub fn fsck_strict(scratch: &Scratch, repo: &Path) -> bool {
    scratch
        .run_in(repo, &["fsck", "--strict", "--no-dangling"], b"")
        .status
        .success()
}

/// Checks the law of an exact export of the history of `source`, imported, to `target`,
/// empty before, whose report is `report` and the report of each commit `each`:
///
/// - every commit is written at the id it had;
/// - the target holds each reference the report names, at the id it had in `source`, and
///   no other;
/// - the target holds exactly the objects those reach in `source`, but those the report
///   says could not be written, each once in its packs, after those it names;
/// - the counts of the report are those of the target, and each pack it says is there, of
///   its size, holding as many objects as it says;
/// - `git fsck --strict` passes in the target where it passes in `source`.
pub fn check_exact(
    scratch: &Scratch,
    source: &Path,
    target: &Path,
    report: &GitReport,
    each: &[CommitReport],
) {
    for commit in each {
        assert_eq!(commit.original, Some(commit.id), "{commit:?} at its id");
        assert_eq!(commit.reason, None, "{commit:?}");
    }
    assert_eq!(report.commits.exported, each.len() as u64);
    assert_eq!(report.commits.exact, each.len() as u64);
    let source_refs = references_of(scratch, source);
    let target_refs = references_of(scratch, target);
    let mut expected = BTreeMap::new();
    for out in &report.refs {
        assert!(out.is_exact(), "{out:?}");
        expected.insert(out.branch.clone(), out.id);
    }
    for tag in &report.tags {
        assert!(tag.is_exact(), "{tag:?}");
        assert_eq!(tag.reason, None, "{tag:?}");
        let name = [b"refs/tags/".as_slice(), tag.name.as_str().as_bytes()].concat();
        expected.insert(name, tag.id);
    }
    assert_eq!(target_refs, expected, "the references set");
    for (name, id) in &target_refs {
        assert_eq!(
            source_refs.get(name),
            Some(id),
            "{} as it was",
            name.escape_ascii()
        );
    }
    let ends: Vec<Oid> = target_refs.values().copied().collect();
    let wanted = reachable(scratch, source, &ends);
    let objects = objects_of(scratch, target);
    let held: BTreeSet<Oid> = objects.keys().copied().collect();
    // What could not be written, and what only it reaches, is not there; all else is.
    let missing: Vec<Oid> = report.missing.iter().map(|missing| missing.id).collect();
    let below_missing = if missing.is_empty() {
        BTreeSet::new()
    } else {
        reachable(scratch, source, &missing)
    };
    for id in &missing {
        assert!(wanted.contains(id), "{id} is reached");
        assert!(!held.contains(id), "{id} is said to be missing");
    }
    assert!(
        held.is_subset(&wanted),
        "the target holds what is not reached"
    );
    let lacking: BTreeSet<Oid> = wanted.difference(&held).copied().collect();
    assert!(
        lacking.is_subset(&below_missing),
        "the objects of the target lack {lacking:?}"
    );
    if missing.is_empty() {
        assert_eq!(held, wanted, "the objects of the target");
    }
    let packs = check_packs(scratch, target, &[]);
    assert_eq!(packs.len(), report.packs.len());
    let files = pack_dir(target)
        .into_iter()
        .filter(|path| path.extension() == Some(OsStr::new("pack")));
    let held_by: BTreeMap<PathBuf, usize> = files
        .zip(&packs)
        .map(|(path, objects)| (path, objects.len()))
        .collect();
    for pack in &report.packs {
        let path = target
            .join("objects/pack")
            .join(format!("pack-{}.pack", pack.checksum));
        assert_eq!(
            held_by.get(&path).copied(),
            usize::try_from(pack.objects).ok(),
            "the objects of {}",
            path.display()
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            pack.bytes,
            "the size of {}",
            path.display()
        );
    }
    let count = |kind: Kind| objects.values().filter(|&&k| k == kind).count() as u64;
    assert_eq!(report.written.commits, count(Kind::Commit));
    assert_eq!(report.written.trees, count(Kind::Tree));
    assert_eq!(report.written.blobs, count(Kind::Blob));
    assert_eq!(report.written.tags, count(Kind::Tag));
    assert_eq!(report.written.total(), objects.len() as u64);
    if report.missing.is_empty() && fsck_strict(scratch, source) {
        assert!(
            fsck_strict(scratch, target),
            "git fsck --strict in the target"
        );
    }
}
