//! `urd import verify git PATH`: each commit imported from a repository of git checked
//! again, by the id of its tree (see `urd-import`'s `verify`).
//!
//! For every commit the branches and tags of the repository of git reach that the source's
//! map names (`--source`, `git` if absent), the commit is read from git, its bytes hashed
//! to its id, and git's id of the tree of the changeset the map names is compared with the
//! commit's tree. It reads the derived values the repository keeps; it does not derive
//! them again.
//!
//! - `--sample N` checks `N` of the mapped commits instead, drawn over the whole history
//!   from a seed: `--seed`, or one drawn at random, which the answer says, so that the same
//!   sample can be checked again.
//! - **Each mismatch is listed**: the commit, its changeset, both tree ids. Any mismatch
//!   makes the command fail, `not-verified`, once all are checked.
//! - A source nothing was imported from is `unknown-source`.
//!
//! The repository is opened for reading, with the other commands that read. Should a
//! changeset the map names lack git's id of its tree, which only an import stores, the
//! check opens it for writing and asks again, as storing that id writes.
//!
//! **For a person**, each mismatch as it is found, then the counts, and the seed of a
//! sample. **For a program**, the document `urd.import-verify.v1`, or the failure, whose
//! details list the first 100 mismatches.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use serde::Serialize;
use urd_engine::{RepoApi, SourceName};
use urd_env::Env;
use urd_import::git::GitRepository;
use urd_import::verify::{self, Checked, Sample, Verified, Verify, VerifyError};

use crate::cli::VerifyGitArgs;
use crate::commands::commit::short;
use crate::commands::import::{git_failure, source_name};
use crate::context::Context;
use crate::failure::{Details, Failure, MismatchEntry, path_text};
use crate::output::{Document, Parts, Stop};
use crate::repo::{self, FAULT_HINT, engine_failure, refused_read_only};
use crate::repository::Location;

/// The most mismatches the details of a failure list.
pub const MISMATCHES_LISTED: usize = 100;

/// The document of `urd import verify git`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VerifyDocument {
    /// The source checked.
    pub source: String,
    /// The repository of git, as git found it.
    #[serde(serialize_with = "path_text")]
    pub repository: PathBuf,
    /// The commits its branches and tags reach.
    pub walked: u64,
    /// Of them, those the map names.
    pub mapped: u64,
    /// Of them, those checked: all, or the sample.
    pub checked: u64,
    /// Those that do not verify: none, or the command fails.
    pub mismatches: Vec<MismatchEntry>,
    /// The sample checked, if one was.
    pub sample: Option<SampleEntry>,
    /// The time the check took, in milliseconds.
    pub time_ms: u64,
}

/// A sample, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SampleEntry {
    /// The commits asked for.
    pub size: u64,
    /// The seed that drew them.
    pub seed: u64,
    /// The commits checked, in the order of git's walk.
    pub commits: Vec<String>,
}

impl Document for VerifyDocument {
    const SCHEMA: &'static str = "urd.import-verify.v1";
}

/// What a check found, besides each commit checked.
struct Found {
    verified: Verified,
    source: SourceName,
    repository: PathBuf,
    mismatches: Vec<MismatchEntry>,
    sampled: Vec<String>,
}

/// Runs `urd import verify git` for a program.
///
/// # Errors
///
/// See the [module documentation](self).
pub async fn document<E: Env>(
    args: &VerifyGitArgs,
    context: &mut Context<E>,
) -> Result<VerifyDocument, Failure> {
    let found = check(args, context, &mut |_| {}).await?;
    let document = VerifyDocument {
        source: found.source.as_str().to_owned(),
        repository: found.repository.clone(),
        walked: found.verified.walked,
        mapped: found.verified.mapped,
        checked: found.verified.checked,
        mismatches: Vec::new(),
        sample: found.verified.sample.map(|sample| SampleEntry {
            size: sample.size,
            seed: sample.seed,
            commits: found.sampled.clone(),
        }),
        time_ms: u64::try_from(found.verified.time.as_millis()).unwrap_or(u64::MAX),
    };
    if found.verified.mismatches > 0 {
        return Err(not_verified(found));
    }
    Ok(document)
}

/// Runs `urd import verify git` for a person: each mismatch written as it is found, then
/// the counts.
///
/// # Errors
///
/// See the [module documentation](self); and the stops of the output.
pub async fn text<E: Env>(
    args: &VerifyGitArgs,
    context: &mut Context<E>,
    parts: &mut Parts<'_>,
) -> Result<(), Stop> {
    let mut stopped: Option<Stop> = None;
    let found = check(args, context, &mut |checked| {
        if checked.is_match() || stopped.is_some() {
            return;
        }
        let line = mismatch_line(checked);
        if let Err(stop) = parts.write(|out| writeln!(out, "{line}")) {
            stopped = Some(stop);
        }
    })
    .await?;
    if let Some(stop) = stopped {
        return Err(stop);
    }
    let verified = &found.verified;
    parts.write(|out| {
        write!(
            out,
            "checked {} commits of {} mapped, of {} walked (source {}): ",
            verified.checked, verified.mapped, verified.walked, found.source
        )?;
        if verified.mismatches == 0 {
            writeln!(out, "all verify")?;
        } else {
            writeln!(out, "{} do not verify", verified.mismatches)?;
        }
        if let Some(sample) = verified.sample {
            writeln!(
                out,
                "the sample was drawn with the seed {0}: --seed {0} draws it again",
                sample.seed
            )?;
        }
        writeln!(out, "took {:.1} s", verified.time.as_secs_f64())
    })?;
    if verified.mismatches > 0 {
        return Err(Stop::Failed(not_verified(found)));
    }
    Ok(())
}

/// A mismatch, for a person.
fn mismatch_line(checked: &Checked) -> String {
    let found = match &checked.found {
        Ok(found) => format!("is {found}"),
        Err(why) => format!("has none: {why:?}"),
    };
    format!(
        "{} {}: its tree is {}, its changeset's {found}",
        checked.commit,
        short(&checked.changeset),
        checked.tree
    )
}

/// The failure of a check that found mismatches.
fn not_verified(found: Found) -> Failure {
    let verified = &found.verified;
    Failure::new(
        format!(
            "{} of {} commits checked do not verify",
            verified.mismatches, verified.checked
        ),
        Some(
            "each changeset named does not give its commit's tree: the repository holds \
             something wrong, or the map names the wrong changeset"
                .to_owned(),
        ),
        Details::NotVerified {
            source: found.source.as_str().to_owned(),
            checked: verified.checked,
            mismatched: verified.mismatches,
            mismatches: found.mismatches,
        },
    )
}

/// The entry of a mismatch in a document.
fn mismatch_entry(checked: &Checked) -> MismatchEntry {
    MismatchEntry {
        commit: checked.commit.to_string(),
        changeset: checked.changeset.to_string(),
        tree: checked.tree.to_string(),
        found: checked.found.as_ref().ok().map(ToString::to_string),
        why: checked.found.as_ref().err().map(|why| format!("{why:?}")),
    }
}

/// Checks as `args` say, each commit checked given to `each`, once.
async fn check<E: Env>(
    args: &VerifyGitArgs,
    context: &mut Context<E>,
    each: &mut dyn FnMut(&Checked),
) -> Result<Found, Failure> {
    let source = source_name(&args.source)?;
    let location = context.repository().await?;
    let env = context.env().clone();
    let path = context.cwd().join(&args.path);
    let git = {
        let path = path.clone();
        env.blocking(move || GitRepository::open(&path))
            .await
            .map_err(|error| git_failure(&error, &args.path))?
    };
    let repository = git.git_dir().to_path_buf();
    let mut how = Verify::new(source.clone());
    if let Some(size) = args.sample {
        let seed = match args.seed {
            Some(seed) => seed,
            None => env
                .random_u64()
                .map_err(|error| Failure::io("can't draw a seed", None, &error))?,
        };
        how = how.with_sample(Sample { size, seed });
    }
    let mut mismatches = Vec::new();
    let mut sampled = Vec::new();
    // How many commits an attempt for reading only gave already, and how many this one
    // gave: the walk and the map give them in the same order each time.
    let (given, seen) = (Cell::new(0_u64), Cell::new(0_u64));
    let mut on_check = |checked: &Checked| {
        seen.set(seen.get() + 1);
        if seen.get() <= given.get() {
            return;
        }
        if how.sample.is_some() {
            sampled.push(checked.commit.to_string());
        }
        if !checked.is_match() && mismatches.len() < MISMATCHES_LISTED {
            mismatches.push(mismatch_entry(checked));
        }
        each(checked);
    };
    let opened = repo::open_api(context, &location, repo::Access::Reading).await?;
    let first = attempt(&env, git.clone(), &opened.engine, &how, &mut on_check).await;
    opened.close(context).await;
    let verified = match first {
        Err(VerifyError::Repository { error, .. }) if refused_read_only(&error) => {
            given.set(seen.replace(0));
            let opened = repo::open_api(context, &location, repo::Access::Deferred).await?;
            let second = attempt(&env, git, &opened.engine, &how, &mut on_check).await;
            let (closed, notes) = opened.finish().await;
            for note in notes {
                context.warn(note);
            }
            let verified = second.map_err(|error| verify_failure(error, &args.path, &location))?;
            closed.map_err(|error| {
                Failure::system(
                    format!("can't store what the check derived: {error}"),
                    &repo::store_dir(&location),
                    &error,
                )
            })?;
            verified
        }
        first => first.map_err(|error| verify_failure(error, &args.path, &location))?,
    };
    Ok(Found {
        verified,
        source,
        repository,
        mismatches,
        sampled,
    })
}

/// One check of the map in `api` against `git`.
async fn attempt<E: Env, A: RepoApi + Clone + 'static>(
    env: &E,
    git: GitRepository,
    api: &A,
    how: &Verify,
    each: &mut dyn FnMut(&Checked),
) -> Result<Verified, VerifyError> {
    verify::verify(env, git, api, how, each).await
}

/// What a failure of the check of the import from the repository of git given as `path`,
/// into the repository at `location`, is.
fn verify_failure(error: VerifyError, path: &Path, location: &Location) -> Failure {
    match error {
        VerifyError::Undeclared(source) => Failure::new(
            format!("nothing was imported from the source {source}"),
            Some("`urd import git` imports, under the source --source names".to_owned()),
            Details::UnknownSource {
                source: source.as_str().to_owned(),
            },
        ),
        VerifyError::Read(error) => git_failure(&error, path),
        VerifyError::Repository { doing, error } => {
            let mut failure = engine_failure(&error, location);
            failure.message = format!("{doing}: {}", failure.message);
            failure
        }
        error => Failure::new(
            error.to_string(),
            Some(FAULT_HINT.to_owned()),
            Details::ImportFailed {
                problem: "stopped",
                commit: None,
            },
        ),
    }
}
