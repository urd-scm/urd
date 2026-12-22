//! `urd init [DIR]`: makes a repository whose working copy is `DIR`, or finishes one whose
//! making was cut short.
//!
//! The directory named is `DIR`; else the one `-R` or `URD_REPOSITORY` names, as for every
//! command; else the working directory. It is made if missing, with its parents. Then, in
//! this order, each made durable before the next: `DIR/.urd` and `DIR/.urd/wc`, the store
//! in `DIR/.urd/store`, in a git checkout git's rules (below), and last the engine's state,
//! which makes the repository whole (see [`repo`]). So a crash at any point leaves no
//! repository, or a whole one, or one that `init` run again finishes; and run on a whole
//! repository it changes nothing and fails with `already-a-repository`.
//!
//! A repository can be made anywhere, inside the working copy of another too: the outer
//! one's status then reports it as a problem until an ignore line leaves it out (see
//! `urd-wc`). Commands find the nearest repository above them.
//!
//! **In a git checkout**, where `DIR` holds an entry `.git` (a directory, or a file as in
//! git's worktrees and submodules), the repository follows git's ignore rules: `init` sets
//! `ignore.git = true` in `.urd/config.toml` (unless that file says something of it
//! already), and adds the line `/.urd/` to git's own exclusions (see [`git`]),
//! made if missing, unless a line equal to it is there, so that git leaves Urd's directory
//! out. Its answer says both. Neither changes later if `.git` appears or goes: the key can
//! be set or removed by hand.

use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use urd_engine::{Engine, Initialised, OpenError as EngineOpenError};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_local::{Local, OpenError as LocalOpenError};

use crate::config::{self, IGNORE_GIT, Read};
use crate::context::{Context, REPOSITORY_VAR};
use crate::failure::{Details, Failure};
use crate::git::{self, GIT_DIR};
use crate::output::{Answer, Document};
use crate::repo::{self, engine_open_failure, open_failure, store_dir, store_options, wc_dir};
use crate::repository::Location;

/// The answer of `urd init`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Init {
    /// The top of the working copy: an absolute path.
    #[serde(serialize_with = "crate::failure::path_text")]
    pub top: PathBuf,
    /// In a git checkout, what was done for git; `None` elsewhere.
    pub git: Option<GitInit>,
}

/// What `urd init` did in a git checkout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GitInit {
    /// Whether the repository follows git's ignore rules, as its configuration says
    /// (`ignore.git`).
    pub ignore_rules: bool,
    /// Git's own exclusions, which leave out `/.urd/`; `None` if `.git` leads to no
    /// directory of git's.
    #[serde(serialize_with = "crate::failure::optional_path_text")]
    pub exclude: Option<PathBuf>,
    /// Whether this call added the line `/.urd/` there, rather than finding it.
    pub added: bool,
}

impl Document for Init {
    const SCHEMA: &'static str = "urd.init.v1";
}

impl Answer for Init {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(out, "made a repository in {}", self.top.display())?;
        let Some(git) = &self.git else {
            return Ok(());
        };
        let config = Location::of_top(self.top.clone())
            .dir
            .join(config::FILE_NAME);
        if git.ignore_rules {
            writeln!(
                out,
                "in a git checkout: it follows git's ignore rules (`{IGNORE_GIT}` in {})",
                config.display()
            )?;
        } else {
            writeln!(
                out,
                "in a git checkout: it does not follow git's ignore rules, as `{IGNORE_GIT}` \
                 in {} says",
                config.display()
            )?;
        }
        match (&git.exclude, git.added) {
            (Some(exclude), true) => {
                writeln!(out, "added {} to {}", git::exclusion(), exclude.display())
            }
            (Some(exclude), false) => writeln!(
                out,
                "{} leaves out {} already",
                exclude.display(),
                git::exclusion()
            ),
            (None, _) => Ok(()),
        }
    }
}

/// Runs `urd init`, for the directory `dir` if one is named.
///
/// # Errors
///
/// `already-a-repository` if a whole one is there; the failures of opening a store
/// (`in-use`, `unknown-format`, `damaged-repository`); in a git checkout, `invalid-config`
/// if `.urd/config.toml` is there and not valid; `io` if the disk fails.
pub async fn run<E: Env>(dir: Option<PathBuf>, context: &mut Context<E>) -> Result<Init, Failure> {
    let top = top_of(dir, context);
    let location = Location::of_top(top.clone());
    let env = context.env().clone();
    let (fs, at) = (env.fs().clone(), location.clone());
    env.blocking(move || make_dirs(&fs, &at)).await?;
    let store = store_dir(&location);
    let local = match Local::init(env.clone(), &store, store_options()).await {
        Ok(local) => local,
        Err(LocalOpenError::Exists { .. }) => {
            match Local::open(env.clone(), &store, store_options()).await {
                Ok(local) => local,
                Err(error) => return Err(open_failure(&env, &error, &location).await),
            }
        }
        Err(error) => return Err(open_failure(&env, &error, &location).await),
    };
    let mut warnings = Vec::new();
    let made = make_state(&env, &local, &location, &mut warnings).await;
    repo::close_local(&local, &location, context).await;
    for warning in warnings {
        context.warn(warning);
    }
    Ok(Init { top, git: made? })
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
/// was whole already. Before it, in a git checkout, git's rules: what was done for them.
async fn make_state<E: Env>(
    env: &E,
    local: &Local<E>,
    location: &Location,
    warnings: &mut Vec<String>,
) -> Result<Option<GitInit>, Failure> {
    let meta = local.meta().clone();
    match Engine::open(env.clone(), local.clone(), meta.clone()).await {
        Ok(_) => return Err(already(location)),
        Err(EngineOpenError::NotInitialised) => {}
        Err(error) => return Err(engine_open_failure(&error, location)),
    }
    let (fs, at) = (env.fs().clone(), location.clone());
    let (git, found) = env.blocking(move || git_rules(&fs, &at)).await?;
    warnings.extend(found);
    match Engine::init(env.clone(), local.clone(), meta).await {
        Ok((_, Initialised::Made)) => Ok(git),
        // Another made it meanwhile, though the lock is held: it is whole all the same.
        Ok((_, Initialised::WasThere)) => Err(already(location)),
        Err(error) => Err(engine_open_failure(&error, location)),
    }
}

/// The configuration `init` writes in a git checkout, where there is none.
const GIT_CONFIG: &str = "# Made by `urd init` in a git checkout: a status follows git's ignore \
                          rules too.\n[ignore]\ngit = true\n";

/// In a git checkout at `location`, git's rules: the key in the repository's configuration
/// and the line in git's exclusions, each durable. `None` if the top holds no `.git`. With
/// the warnings to give.
fn git_rules<F: Fs>(
    fs: &F,
    location: &Location,
) -> Result<(Option<GitInit>, Vec<String>), Failure> {
    let mut warnings = Vec::new();
    let held = git::holds_git(fs, &location.top)
        .map_err(|error| Failure::io("can't look at", Some(&location.top.join(GIT_DIR)), &error))?;
    if !held {
        return Ok((None, warnings));
    }
    let ignore_rules = record_git_rules(fs, location, &mut warnings)?;
    let exclude = git::exclude_file(fs, &location.top, &mut warnings);
    let added = match &exclude {
        Some(file) => git::exclude_urd(fs, file)?,
        None => false,
    };
    let git = GitInit {
        ignore_rules,
        exclude,
        added,
    };
    Ok((Some(git), warnings))
}

/// Sets `ignore.git = true` in the configuration of the repository at `location`, made if
/// missing, unless it says something of it already: whether the repository follows git's
/// rules after it. Durable when it returns.
fn record_git_rules<F: Fs>(
    fs: &F,
    location: &Location,
    warnings: &mut Vec<String>,
) -> Result<bool, Failure> {
    let path = location.dir.join(config::FILE_NAME);
    let read = config::read_capped(fs, &path)
        .map_err(|error| Failure::io("can't read", Some(&path), &error))?;
    let text = match read {
        Read::Missing => GIT_CONFIG.to_owned(),
        Read::TooLarge => {
            return Err(config::invalid_config(
                &path,
                None,
                None,
                &format!("it is larger than {} bytes", config::MAX_FILE_LEN),
            ));
        }
        Read::Bytes(bytes) => {
            let (settings, _) = config::parse(&path, &bytes)?;
            if let Some(follows) = settings.ignore_git {
                return Ok(follows);
            }
            // Valid UTF-8: it parsed.
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if config::sets(&text, "ignore") {
                warnings.push(format!(
                    "{} has a table `ignore` without `git`: add `git = true` to it to follow \
                     git's ignore rules",
                    path.display()
                ));
                return Ok(false);
            }
            if text.trim().is_empty() {
                GIT_CONFIG.to_owned()
            } else {
                let end = if text.ends_with('\n') { "" } else { "\n" };
                format!("{text}{end}\n[ignore]\ngit = true\n")
            }
        }
    };
    write_durably(fs, &location.dir, &path, text.as_bytes())?;
    Ok(true)
}

/// Writes `bytes` as the file `path` in the directory `dir`: a new file beside it, synced,
/// renamed over it, and the directory synced.
fn write_durably<F: Fs>(fs: &F, dir: &Path, path: &Path, bytes: &[u8]) -> Result<(), Failure> {
    let new = dir.join(format!("{}.new", config::FILE_NAME));
    let options = OpenOptions {
        truncate: true,
        ..OpenOptions::create()
    };
    fs.open(&new, &options)
        .and_then(|file| {
            file.write_all_at(bytes, 0)?;
            file.sync_data()
        })
        .and_then(|()| fs.rename(&new, path))
        .and_then(|()| fs.sync_dir(dir))
        .map_err(|error| Failure::io("can't write", Some(path), &error))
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
