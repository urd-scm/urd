//! `urd export git PATH`: refs and tags, and their history, written to a repository of git
//! as git's own objects, so that a history imported from git comes back with every id it
//! had (see `urd-import`'s `export::exact`).
//!
//! **What it exports**: as `urd export` does, every ref and every tag, each ref as the
//! branch of its own name; or, with `--ref NAME[=BRANCH]` and `--tag NAME`, those given
//! only. `--has CHANGESET=GIT-ID` says the repository has that changeset already, as that
//! commit.
//!
//! **The repository** at `PATH` is made bare if nothing is there, its `HEAD` on the branch
//! the ref `main` becomes (else the first ref's). Its branches and tags are read first: each
//! commit they hold that the map of `--source` (`git` if absent) names is a changeset it has,
//! with its history, and is not written again; of what would be written, a repository that
//! holds objects is asked which it has.
//!
//! **Regions**: git's ids cover every file, so the export reads the contents of every
//! region, each in its region. A user who doesn't read every region is refused before
//! anything is written, `denied`, naming those the user doesn't read; the regions are asked
//! of the server, for a repository on one.
//!
//! **Each tree is checked** against git's tree of its changeset before git is given a byte:
//! one that differs fails the command, `export-failed`, and the repository is as it was. The
//! objects go to git as a pack, which `git index-pack` checks and keeps; then the refs and
//! tags are set, all of them or none, and read again.
//!
//! The repository of Urd is opened for reading, with the other commands that read; should a
//! changeset lack git's id of its tree, as one made in Urd does until an export derives it,
//! the export opens it for writing and starts again: deriving that id stores it.
//!
//! **The answer**: for a person, the counts, the refs and tags whose ids differ from those
//! they had, what could not be written, and the first commits that differ; for a program,
//! the whole report (`urd.export-git.v1`).

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use urd_engine::RepoApi;
use urd_env::{Env, Fs as _};
use urd_import::export::exact::{GitReport, GitTarget, Missing, Objects, to_git};
use urd_import::export::{CommitReport, ExportError};
use urd_store::RegionId;

use crate::cli::ExportGitArgs;
use crate::commands::commit::short;
use crate::commands::export::{
    Attempt, Chosen, CommitsEntry, FIRST_LISTED, RefEntry, TagEntry, api_failure, export_failure,
};
use crate::commands::import::{git_failure, source_name};
use crate::context::Context;
use crate::failure::{Details, Failure, path_text};
use crate::output::{Answer, Document, Stop};
use crate::repo::{self, FAULT_HINT};
use crate::repository::Location;

/// The answer of `urd export git`: what the export did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExportedToGit {
    /// The repository of git written to.
    #[serde(serialize_with = "path_text")]
    pub target: PathBuf,
    /// The path given, for a person.
    #[serde(skip)]
    pub given: PathBuf,
    /// Whether the repository was made.
    pub created: bool,
    /// What became of the commits: `exported` counts the changesets gone through, each
    /// written, or found in the repository.
    pub commits: CommitsEntry,
    /// The objects written.
    pub written: ObjectsEntry,
    /// The objects the repository had already, not written.
    pub found: ObjectsEntry,
    /// Each ref set.
    pub refs: Vec<RefEntry>,
    /// Each tag set.
    pub tags: Vec<TagEntry>,
    /// The objects that could not be written, the first of them.
    pub missing: Vec<MissingEntry>,
    /// How many objects could not be written.
    pub missing_count: u64,
    /// The packs given to git.
    pub packs: Vec<PackEntry>,
    /// The time `git index-pack` took, in milliseconds.
    pub index_pack_ms: u64,
    /// The references of the repository the export moved, with the ids they held.
    pub moved: Vec<MovedEntry>,
    /// What the export held at most.
    pub held: HeldEntry,
    /// The first commits that differ, for a person.
    #[serde(skip)]
    pub first: Vec<CommitReport>,
}

/// How many objects of each kind, as a document writes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ObjectsEntry {
    /// Commits.
    pub commits: u64,
    /// Trees.
    pub trees: u64,
    /// Blobs.
    pub blobs: u64,
    /// Tags.
    pub tags: u64,
}

/// An object that could not be written, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MissingEntry {
    /// The first changeset whose tree names it.
    pub changeset: String,
    /// The path of the entry there, with U+FFFD for what is not UTF-8.
    pub path: String,
    /// Its mode, as git wrote it.
    pub mode: String,
    /// The object.
    pub id: String,
}

/// A pack given to git, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PackEntry {
    /// Its objects.
    pub objects: u32,
    /// Its size, in bytes.
    pub bytes: u64,
    /// Its checksum, which names it in the repository.
    pub checksum: String,
}

/// A reference the export moved, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MovedEntry {
    /// Its whole name.
    pub reference: String,
    /// The id it held.
    pub from: String,
}

/// What the export held at most, as a document writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct HeldEntry {
    /// Changesets of the export, in order.
    pub order: usize,
    /// Changesets whose children were not all written.
    pub waiting: usize,
    /// Objects of the pack being written, kept by id.
    pub objects: usize,
    /// Directories whose git ids are kept.
    pub trees: usize,
}

impl Document for ExportedToGit {
    const SCHEMA: &'static str = "urd.export-git.v1";
}

impl Answer for ExportedToGit {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(
            out,
            "exported to {}{}",
            self.given.display(),
            if self.created { ", made bare" } else { "" }
        )?;
        let commits = &self.commits;
        writeln!(
            out,
            "commits: {} exported: {} exact, {} differ, {} made in Urd",
            commits.exported, commits.exact, commits.differ, commits.made
        )?;
        if commits.made > 0 {
            writeln!(
                out,
                "  each of the {} made in Urd has no id to keep: it is the commit its fields \
                 make, as git writes one",
                commits.made
            )?;
        }
        let bytes: u64 = self.packs.iter().map(|pack| pack.bytes).sum();
        writeln!(
            out,
            "written: {} in {} {} of {} (git index-pack: {:.1} s)",
            objects_text(&self.written),
            self.packs.len(),
            if self.packs.len() == 1 {
                "pack"
            } else {
                "packs"
            },
            size_text(bytes),
            seconds(self.index_pack_ms)
        )?;
        if self.found != ObjectsEntry::from(Objects::default()) {
            writeln!(
                out,
                "found in the repository: {}",
                objects_text(&self.found)
            )?;
        }
        self.write_references(out)?;
        if self.missing_count > 0 {
            writeln!(
                out,
                "not written: {} objects that Urd never had, which the trees name:",
                self.missing_count
            )?;
            for missing in &self.missing {
                writeln!(
                    out,
                    "  {} {} `{}` (first in {})",
                    missing.mode,
                    missing.id,
                    missing.path,
                    missing.changeset.get(..12).unwrap_or(&missing.changeset)
                )?;
            }
        }
        if !self.first.is_empty() {
            let more = if commits.differ > self.first.len() as u64 {
                format!(", the first {}", self.first.len())
            } else {
                String::new()
            };
            writeln!(out, "commits that differ{more}:")?;
            for commit in &self.first {
                writeln!(
                    out,
                    "  {} -> {} ({}): {}",
                    commit
                        .original
                        .map_or_else(String::new, |id| id.to_string()),
                    commit.id,
                    short(&commit.changeset),
                    commit
                        .reason
                        .as_ref()
                        .map_or_else(String::new, ToString::to_string)
                )?;
            }
        }
        Ok(())
    }
}

impl ExportedToGit {
    /// The refs and tags, for a person: the counts, then each whose id differs from the one
    /// it had, and each reference moved.
    fn write_references(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(
            out,
            "refs: {} set, {} exact",
            self.refs.len(),
            self.refs.iter().filter(|entry| entry.exact).count()
        )?;
        for entry in &self.refs {
            if entry.original.is_some() && !entry.exact {
                writeln!(
                    out,
                    "  differs: ref {} ({}): {} is now {}",
                    entry.name,
                    entry.branch,
                    entry.original.as_deref().unwrap_or_default(),
                    entry.id
                )?;
            }
        }
        writeln!(
            out,
            "tags: {} set, {} exact",
            self.tags.len(),
            self.tags.iter().filter(|entry| entry.exact).count()
        )?;
        for entry in &self.tags {
            if entry.original.is_some() && !entry.exact {
                writeln!(
                    out,
                    "  differs: tag {}: {}",
                    entry.name,
                    entry.reason.as_deref().unwrap_or_default()
                )?;
            }
        }
        for moved in &self.moved {
            writeln!(out, "moved: {}, from {}", moved.reference, moved.from)?;
        }
        Ok(())
    }
}

impl From<Objects> for ObjectsEntry {
    fn from(objects: Objects) -> Self {
        Self {
            commits: objects.commits,
            trees: objects.trees,
            blobs: objects.blobs,
            tags: objects.tags,
        }
    }
}

/// The counts of `objects`, for a person.
fn objects_text(objects: &ObjectsEntry) -> String {
    format!(
        "{} commits, {} trees, {} blobs, {} tags",
        objects.commits, objects.trees, objects.blobs, objects.tags
    )
}

/// A size in bytes, for a person.
#[allow(
    clippy::cast_precision_loss,
    reason = "a size shown to a person, to the tenth of a mebibyte"
)]
fn size_text(bytes: u64) -> String {
    if bytes < 1 << 20 {
        format!("{bytes} bytes")
    } else {
        format!("{:.1} MiB", bytes as f64 / f64::from(1 << 20))
    }
}

/// Milliseconds as seconds, for a person.
#[allow(
    clippy::cast_precision_loss,
    reason = "a time shown to a person, to the tenth of a second"
)]
fn seconds(millis: u64) -> f64 {
    millis as f64 / 1000.0
}

/// Runs `urd export git`.
///
/// # Errors
///
/// See the [module documentation](self); and the failures of finding, opening and closing
/// the repository.
pub async fn run<E: Env>(
    args: &ExportGitArgs,
    context: &mut Context<E>,
) -> Result<ExportedToGit, Failure> {
    let chosen = Chosen::of(&args.refs, &args.tags, &args.has)?;
    let source = source_name(&args.source)?;
    let location = context.repository().await?;
    let env = context.env().clone();
    let path = context.cwd().join(&args.path);
    let existed = {
        let (fs, path) = (env.fs().clone(), path.clone());
        env.blocking(move || fs.metadata(&path)).await.is_ok()
    };
    let opened = repo::open_api(context, &location, repo::Access::Reading).await?;
    let regions = match every_region(&opened, &location).await {
        Ok(regions) => regions,
        Err(failure) => {
            opened.close(context).await;
            return Err(failure);
        }
    };
    let target = GitTarget::new(&path)
        .with_source(source)
        .with_regions(regions);
    let how = How {
        location: &location,
        chosen: &chosen,
        given: &args.path,
        target: &target,
    };
    let first = how.attempt(&env, &opened.engine).await;
    opened.close(context).await;
    let (report, first) = match first {
        Err(Attempt::ReadOnly) => {
            let opened = repo::open_api(context, &location, repo::Access::Deferred).await?;
            let second = how.attempt(&env, &opened.engine).await;
            let (closed, notes) = opened.finish().await;
            for note in notes {
                context.warn(note);
            }
            let done = match second {
                Ok(done) => done,
                Err(Attempt::Stop(stop)) => return Err(stopped(stop)),
                Err(Attempt::ReadOnly) => {
                    return Err(Failure::new(
                        "the repository refused a write while open for writing",
                        Some(FAULT_HINT.to_owned()),
                        Details::DamagedRepository {
                            path: repo::store_dir(&location),
                        },
                    ));
                }
            };
            closed.map_err(|error| {
                Failure::system(
                    format!("can't store what the export derived: {error}"),
                    &repo::store_dir(&location),
                    &error,
                )
            })?;
            done
        }
        Err(Attempt::Stop(stop)) => return Err(stopped(stop)),
        Ok(done) => done,
    };
    Ok(answer(&path, &args.path, !existed, &report, first))
}

/// The regions of the repository of `opened`, at `location`, each of which the export reads:
/// asked of the server, for a repository on one.
///
/// # Errors
///
/// `denied` if the user doesn't read one of them, naming those; the failures of the
/// repository.
async fn every_region<E: Env, M: urd_meta::MetaBackend>(
    opened: &repo::Opened<E, M>,
    location: &Location,
) -> Result<Vec<RegionId>, Failure> {
    let access = match opened.remote() {
        Some(remote) => remote.client().region_access().await,
        None => opened.engine.region_access().await,
    }
    .map_err(|error| repo::engine_failure(&error, location))?;
    let regions = access.map.regions();
    let unread: Vec<String> = regions
        .iter()
        .filter(|region| !access.reads.contains(&region.id))
        .map(|region| format!("{} ({})", region.id, region.folder))
        .collect();
    if !unread.is_empty() {
        return Err(Failure::new(
            format!(
                "an export to git holds every file, and you don't read the regions {}",
                unread.join(", ")
            ),
            Some("nothing was written; a reader of every region exports the repository".to_owned()),
            Details::Denied {
                detail: format!("not of the readers of the regions {}", unread.join(", ")),
            },
        ));
    }
    Ok(regions
        .into_iter()
        .map(|region| region.id.clone())
        .collect())
}

/// The failure of an attempt that stopped: nothing is written to standard output here, so
/// its reader never goes away.
fn stopped(stop: Stop) -> Failure {
    match stop {
        Stop::Failed(failure) => failure,
        Stop::Gone => Failure::new(
            "the reader of the answer went away",
            None,
            Details::Io {
                path: None,
                kind: "broken-pipe".to_owned(),
            },
        ),
    }
}

/// What an attempt needs besides the repository.
struct How<'a> {
    location: &'a Location,
    chosen: &'a Chosen,
    given: &'a Path,
    target: &'a GitTarget,
}

impl How<'_> {
    /// One attempt of the export through `api`: its report, and the first commits that
    /// differ.
    async fn attempt<E: Env, A: RepoApi>(
        &self,
        env: &E,
        api: &A,
    ) -> Result<(GitReport, Vec<CommitReport>), Attempt> {
        let export = self.chosen.export(api, self.location).await?;
        let mut first: Vec<CommitReport> = Vec::new();
        let report = to_git(env, api, &export, self.target, |commit| {
            if commit.original.is_some() && !commit.is_exact() && first.len() < FIRST_LISTED {
                first.push(commit.clone());
            }
        })
        .await
        .map_err(|error| self.failure(error))?;
        Ok((report, first))
    }

    /// What a failure of the export is.
    fn failure(&self, error: ExportError) -> Attempt {
        let failed = |message: String, problem: &'static str, changeset: Option<String>| {
            Attempt::from(Failure::new(
                message,
                None,
                Details::ExportFailed { problem, changeset },
            ))
        };
        match error {
            ExportError::Api(error) => api_failure(&error, self.location),
            ExportError::Git(error) => Attempt::from(git_failure(&error, self.given)),
            ExportError::File { path, error } => {
                Attempt::from(Failure::io("can't write", Some(&path), &error))
            }
            error @ ExportError::TreeDiffers { changeset, .. } => failed(
                error.to_string(),
                "tree-differs",
                Some(changeset.to_string()),
            ),
            error @ ExportError::Moved { .. } => failed(error.to_string(), "moved", None),
            error => export_failure(error, self.location),
        }
    }
}

/// The answer of an export of `report` to the repository at `path`, given as `given`.
fn answer(
    path: &Path,
    given: &Path,
    created: bool,
    report: &GitReport,
    first: Vec<CommitReport>,
) -> ExportedToGit {
    let id = |id: Option<urd_engine::Oid>| id.map(|id| id.to_string());
    let missing = |missing: &Missing| MissingEntry {
        changeset: missing.changeset.to_string(),
        path: String::from_utf8_lossy(&missing.path).into_owned(),
        mode: missing.mode.clone(),
        id: missing.id.to_string(),
    };
    ExportedToGit {
        target: path.to_path_buf(),
        given: given.to_path_buf(),
        created,
        commits: CommitsEntry {
            exported: report.commits.exported,
            exact: report.commits.exact,
            differ: report.commits.differ,
            made: report.commits.made,
        },
        written: report.written.into(),
        found: report.found.into(),
        refs: report
            .refs
            .iter()
            .map(|out| RefEntry {
                name: out.name.as_str().to_owned(),
                branch: String::from_utf8_lossy(&out.branch).into_owned(),
                changeset: out.changeset.to_string(),
                original: id(out.original),
                id: out.id.to_string(),
                exact: out.is_exact(),
            })
            .collect(),
        tags: report
            .tags
            .iter()
            .map(|tag| TagEntry {
                name: tag.name.as_str().to_owned(),
                changeset: tag.changeset.to_string(),
                annotated: tag.annotated,
                original: id(tag.original),
                id: tag.id.to_string(),
                exact: tag.is_exact(),
                reason: tag.reason.as_ref().map(ToString::to_string),
            })
            .collect(),
        missing: report.missing.iter().map(missing).collect(),
        missing_count: report.missing_count,
        packs: report
            .packs
            .iter()
            .map(|pack| PackEntry {
                objects: pack.objects,
                bytes: pack.bytes,
                checksum: pack.checksum.to_string(),
            })
            .collect(),
        index_pack_ms: millis(report.index_pack),
        moved: report
            .moved
            .iter()
            .map(|(reference, from)| MovedEntry {
                reference: String::from_utf8_lossy(reference).into_owned(),
                from: from.to_string(),
            })
            .collect(),
        held: HeldEntry {
            order: report.held.order,
            waiting: report.held.waiting,
            objects: report.held.objects,
            trees: report.held.trees,
        },
        first,
    }
}

/// A duration in whole milliseconds.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use urd_engine::Oid;
    use urd_import::export::Reason;
    use urd_types::Hash;
    use urd_types::id::ChangesetId;

    use super::*;

    /// An export that wrote one commit, as it was, in one pack of `bytes` bytes that git
    /// indexed in 2.5 seconds; and found, set, missed and moved nothing.
    fn exported(bytes: u64) -> ExportedToGit {
        ExportedToGit {
            target: PathBuf::from("/there/t.git"),
            given: PathBuf::from("t.git"),
            created: false,
            commits: CommitsEntry {
                exported: 1,
                exact: 1,
                differ: 0,
                made: 0,
            },
            written: ObjectsEntry {
                commits: 1,
                trees: 1,
                blobs: 1,
                tags: 0,
            },
            found: ObjectsEntry::from(Objects::default()),
            refs: Vec::new(),
            tags: Vec::new(),
            missing: Vec::new(),
            missing_count: 0,
            packs: vec![PackEntry {
                objects: 3,
                bytes,
                checksum: "c".repeat(40),
            }],
            index_pack_ms: 2500,
            moved: Vec::new(),
            held: HeldEntry {
                order: 1,
                waiting: 0,
                objects: 3,
                trees: 1,
            },
            first: Vec::new(),
        }
    }

    /// What `exported` says to a person.
    fn text(exported: &ExportedToGit) -> String {
        let mut out = Vec::new();
        exported.write_text(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn id(byte: u8) -> String {
        Oid::from_sha1([byte; 20]).to_string()
    }

    fn changeset(byte: u8) -> ChangesetId {
        ChangesetId::from_hash(Hash::from_bytes([byte; 32]))
    }

    /// A ref named `name`, imported if `original`, at the commit it had if `exact`.
    fn ref_entry(name: &str, original: bool, exact: bool) -> RefEntry {
        RefEntry {
            name: name.to_owned(),
            branch: format!("refs/heads/{name}"),
            changeset: changeset(1).to_string(),
            original: original.then(|| id(1)),
            id: if exact { id(1) } else { id(2) },
            exact,
        }
    }

    /// A tag named `name`, as [`ref_entry`] makes a ref.
    fn tag_entry(name: &str, original: bool, exact: bool) -> TagEntry {
        TagEntry {
            name: name.to_owned(),
            changeset: changeset(1).to_string(),
            annotated: true,
            original: original.then(|| id(3)),
            id: if exact { id(3) } else { id(4) },
            exact,
            reason: (original && !exact).then(|| "its commit differs".to_owned()),
        }
    }

    /// The commit of changeset `byte` that differs, its parent being written at another id.
    fn differs(byte: u8) -> CommitReport {
        CommitReport {
            changeset: changeset(byte),
            original: Some(Oid::from_sha1([byte; 20])),
            id: Oid::from_sha1([byte.wrapping_add(100); 20]),
            reason: Some(Reason::Parent(changeset(0))),
        }
    }

    #[test]
    fn what_there_is_none_of_is_not_said() {
        assert_eq!(
            text(&exported(1000)),
            "exported to t.git\n\
             commits: 1 exported: 1 exact, 0 differ, 0 made in Urd\n\
             written: 1 commits, 1 trees, 1 blobs, 0 tags in 1 pack of 1000 bytes \
             (git index-pack: 2.5 s)\n\
             refs: 0 set, 0 exact\n\
             tags: 0 set, 0 exact\n"
        );
    }

    #[test]
    fn what_there_is_is_said_and_only_the_refs_and_tags_that_differ() {
        let mut exported = exported(0);
        exported.created = true;
        exported.commits = CommitsEntry {
            exported: 5,
            exact: 1,
            differ: 2,
            made: 2,
        };
        exported.found = ObjectsEntry {
            commits: 0,
            trees: 2,
            blobs: 3,
            tags: 0,
        };
        // Two packs of a mebibyte together.
        exported.packs = vec![
            PackEntry {
                objects: 2,
                bytes: (1 << 20) - 100,
                checksum: "a".repeat(40),
            },
            PackEntry {
                objects: 1,
                bytes: 100,
                checksum: "b".repeat(40),
            },
        ];
        // Of each kind, one as it was, one made in Urd, one that differs: only the last
        // is said.
        exported.refs = vec![
            ref_entry("kept", true, true),
            ref_entry("made", false, false),
            ref_entry("moved", true, false),
        ];
        exported.tags = vec![
            tag_entry("v1", true, true),
            tag_entry("v2", false, false),
            tag_entry("v3", true, false),
        ];
        exported.missing_count = 3;
        exported.missing = vec![
            MissingEntry {
                changeset: changeset(5).to_string(),
                path: "a\u{fffd}".to_owned(),
                mode: "100644".to_owned(),
                id: id(5),
            },
            MissingEntry {
                changeset: changeset(6).to_string(),
                path: "d".to_owned(),
                mode: "40000".to_owned(),
                id: id(6),
            },
        ];
        exported.moved = vec![MovedEntry {
            reference: "refs/heads/moved".to_owned(),
            from: id(9),
        }];
        exported.first = vec![differs(7), differs(8)];
        let (c5, c6) = (changeset(5).to_string(), changeset(6).to_string());
        let (c7, c8) = (short(&changeset(7)), short(&changeset(8)));
        let reason = Reason::Parent(changeset(0));
        assert_eq!(
            text(&exported),
            format!(
                "exported to t.git, made bare\n\
                 commits: 5 exported: 1 exact, 2 differ, 2 made in Urd\n  \
                 each of the 2 made in Urd has no id to keep: it is the commit its fields \
                 make, as git writes one\n\
                 written: 1 commits, 1 trees, 1 blobs, 0 tags in 2 packs of 1.0 MiB \
                 (git index-pack: 2.5 s)\n\
                 found in the repository: 0 commits, 2 trees, 3 blobs, 0 tags\n\
                 refs: 3 set, 1 exact\n  \
                 differs: ref moved (refs/heads/moved): {} is now {}\n\
                 tags: 3 set, 1 exact\n  \
                 differs: tag v3: its commit differs\n\
                 moved: refs/heads/moved, from {}\n\
                 not written: 3 objects that Urd never had, which the trees name:\n  \
                 100644 {} `a\u{fffd}` (first in {})\n  \
                 40000 {} `d` (first in {})\n\
                 commits that differ:\n  \
                 {} -> {} ({c7}): {reason}\n  \
                 {} -> {} ({c8}): {reason}\n",
                id(1),
                id(2),
                id(9),
                id(5),
                &c5[..12],
                id(6),
                &c6[..12],
                id(7),
                id(107),
                id(8),
                id(108),
            )
        );

        // More commits differ than are listed: it says so.
        exported.commits.differ = 25;
        let said = text(&exported);
        assert!(
            said.contains("\ncommits that differ, the first 2:\n"),
            "{said}"
        );
    }

    #[test]
    fn the_time_git_took_is_in_whole_milliseconds() {
        let report = GitReport {
            index_pack: Duration::from_micros(2_500_700),
            ..GitReport::default()
        };
        let path = Path::new("t.git");
        let exported = answer(path, path, false, &report, Vec::new());
        assert_eq!(exported.index_pack_ms, 2500);
        assert!(
            text(&exported).contains("(git index-pack: 2.5 s)"),
            "{}",
            text(&exported)
        );
        let report = GitReport {
            index_pack: Duration::MAX,
            ..GitReport::default()
        };
        assert_eq!(
            answer(path, path, false, &report, Vec::new()).index_pack_ms,
            u64::MAX
        );
    }
}
