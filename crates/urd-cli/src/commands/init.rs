//! `urd init [DIR]`: makes a repository whose working copy is `DIR`, or finishes one whose
//! making was cut short.
//!
//! The directory named is `DIR`; else the one `-R` or `URD_REPOSITORY` names, as for every
//! command; else the working directory. It is made if missing, with its parents. Then, in
//! this order, each made durable before the next: `DIR/.urd` and `DIR/.urd/wc`, the store
//! in `DIR/.urd/store`, and last the engine's state, which makes the repository whole (see
//! [`repo`]). So a crash at any point leaves no repository, or a whole one, or
//! one that `init` run again finishes; and run on a whole repository it changes nothing and
//! fails with `already-a-repository`.
//!
//! A repository can't be made inside the working copy of another: `inside-repository`, if
//! a directory above `DIR` holds a `.urd`.

use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use urd_engine::{Engine, Initialised, OpenError as EngineOpenError};
use urd_env::{Env, Fs};
use urd_local::{Local, OpenError as LocalOpenError};

use crate::context::{Context, REPOSITORY_VAR};
use crate::failure::{Code, Details, Failure};
use crate::output::{Answer, Document};
use crate::repo::{self, engine_open_failure, local_failure, store_dir, store_options, wc_dir};
use crate::repository::{self, Location};

/// The answer of `urd init`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Init {
    /// The top of the working copy: an absolute path.
    #[serde(serialize_with = "crate::failure::path_text")]
    pub top: PathBuf,
}

impl Document for Init {
    const SCHEMA: &'static str = "urd.init.v1";
}

impl Answer for Init {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(out, "made a repository in {}", self.top.display())
    }
}

/// Runs `urd init`, for the directory `dir` if one is named.
///
/// # Errors
///
/// `inside-repository` if a directory above holds a repository; `already-a-repository` if
/// a whole one is there; the failures of opening a store (`in-use`, `unknown-format`,
/// `damaged-repository`); `io` if the disk fails.
pub async fn run<E: Env>(dir: Option<PathBuf>, context: &mut Context<E>) -> Result<Init, Failure> {
    let top = top_of(dir, context);
    let location = Location::of_top(top.clone());
    let env = context.env().clone();
    if let Some(parent) = top.parent() {
        match repository::find(&env, parent).await {
            Ok(outer) => return Err(inside(&top, &outer.top)),
            Err(failure) if failure.code == Code::NotARepository => {}
            Err(failure) => return Err(failure),
        }
    }
    let (fs, at) = (env.fs().clone(), location.clone());
    env.blocking(move || make_dirs(&fs, &at)).await?;
    let store = store_dir(&location);
    let local = match Local::init(env.clone(), &store, store_options()).await {
        Ok(local) => local,
        Err(LocalOpenError::Exists { .. }) => Local::open(env.clone(), &store, store_options())
            .await
            .map_err(|error| local_failure(&error, &location))?,
        Err(error) => return Err(local_failure(&error, &location)),
    };
    let made = make_state(&env, &local, &location).await;
    repo::close_local(&local, &location, context).await;
    made?;
    Ok(Init { top })
}

/// The top of the working copy to make: `dir`, else what `-R` or the variable names, else
/// the working directory; from the working directory if relative. Its names are kept as
/// given, but for `.` and repeated separators, which are dropped.
fn top_of<E: Env>(dir: Option<PathBuf>, context: &Context<E>) -> PathBuf {
    let named = dir
        .or_else(|| context.repository_option().map(Path::to_path_buf))
        .or_else(|| context.vars().get(REPOSITORY_VAR).map(PathBuf::from));
    let top = match named {
        Some(dir) => context.cwd().join(dir),
        None => context.cwd().to_path_buf(),
    };
    top.components().collect()
}

/// Makes the top of the working copy at `location` if missing, with its parents, then
/// `.urd` and `.urd/wc` in it; and syncs each directory that may have gained an entry, from
/// the nearest that was there down to `.urd`, so that a crash after can't lose them.
fn make_dirs<F: Fs>(fs: &F, location: &Location) -> Result<(), Failure> {
    let wc = wc_dir(location);
    // The directories to sync: those made, and the one above the highest of them.
    let mut synced = vec![location.dir.clone()];
    let mut dir = Some(location.top.as_path());
    while let Some(here) = dir {
        synced.push(here.to_path_buf());
        match fs.metadata(here) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => dir = here.parent(),
            Err(error) => return Err(Failure::io("can't look at", Some(here), &error)),
        }
    }
    fs.create_dir_all(&wc)
        .map_err(|error| Failure::io("can't make", Some(&wc), &error))?;
    for dir in synced.iter().rev() {
        fs.sync_dir(dir)
            .map_err(|error| Failure::io("can't sync", Some(dir), &error))?;
    }
    Ok(())
}

/// Makes the engine's state in the store `local`, unless it is there: then the repository
/// was whole already.
async fn make_state<E: Env>(env: &E, local: &Local<E>, location: &Location) -> Result<(), Failure> {
    let meta = local.meta().clone();
    match Engine::open(env.clone(), local.clone(), meta.clone()).await {
        Ok(_) => return Err(already(location)),
        Err(EngineOpenError::NotInitialised) => {}
        Err(error) => return Err(engine_open_failure(&error, location)),
    }
    match Engine::init(env.clone(), local.clone(), meta).await {
        Ok((_, Initialised::Made)) => Ok(()),
        // Another made it meanwhile, though the lock is held: it is whole all the same.
        Ok((_, Initialised::WasThere)) => Err(already(location)),
        Err(error) => Err(engine_open_failure(&error, location)),
    }
}

/// The failure of `init` where a whole repository is.
fn already(location: &Location) -> Failure {
    Failure::new(
        format!("{} is a repository already", location.top.display()),
        Some("`urd status` shows what changed in it".to_owned()),
        Details::AlreadyARepository {
            top: location.top.clone(),
        },
    )
}

/// The failure of `init` in `top`, inside the working copy whose top is `outer`.
fn inside(top: &Path, outer: &Path) -> Failure {
    Failure::new(
        format!(
            "{} is inside the working copy of the repository in {}",
            top.display(),
            outer.display()
        ),
        Some("a working copy can't hold another: make the repository elsewhere".to_owned()),
        Details::InsideRepository {
            top: top.to_path_buf(),
            outer: outer.to_path_buf(),
        },
    )
}
