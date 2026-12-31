//! `urd commit-files`: a changeset of files given whole, made by the repository on a
//! workspace, without a working copy.
//!
//! A program that knows what files to write, a bot or a script, needs no checkout to commit
//! them: the files and the edits go to the repository, which builds the changeset on the
//! head of the workspace, or makes the workspace there.
//!
//! - `--put PATH=FILE` writes the bytes of `FILE`, read from the working directory, at
//!   `PATH`: a link is put as a link, an executable file as one. `PATH` is from the top of
//!   the repository, and holds no `=`. `--delete PATH` deletes a file, `--copy FROM=TO`
//!   copies the file at `FROM` in the head to `TO`. A path is named once. The bytes put
//!   take at most 4 MiB in all.
//! - The repository is the working copy's, or the one `--url` names, as `urd clone` takes
//!   it; with `--url`, `--workspace` names the workspace, which otherwise is the one the
//!   working copy follows.
//! - A workspace that is not there is made, at `--base`, or at the head of `main` if the
//!   repository has that ref; `--base` with a workspace that is there is
//!   `workspace-exists`.
//! - `--provenance MODEL`, with `--agent-id` and `--agent-program`, or `URD_PROVENANCE` and
//!   its variables, name the agent that commits for the user, as `urd commit` takes them
//!   (see [`crate::agent`]): the changeset's provenance. A model that breaks its form is
//!   `usage`, before anything is read or sent.
//! - The changeset is made on the condition that the workspace is at the version read:
//!   `workspace-moved` otherwise, and nothing changes. On the workspace the working copy
//!   follows, the working copy must hold no change (`uncommitted-changes`), and its files
//!   then move to the new head, as `urd switch` moves them; the files of no other working
//!   copy move.
//!
//! The answer is the document `urd.commit-files.v1`: the workspace, its new version, the
//! changeset made and its parent, how many files were put, deleted and copied, whether the
//! working copy moved, and the files it wrote and removed.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde::Serialize;
use urd_engine::{
    Base, CommitFiles, Contents, Edit, MAX_INLINE_BYTES, RefName, RepoApi, WorkspaceName,
};
use urd_env::{EntryKind, Env, File, Fs, OpenOptions};
use urd_meta::MetaBackend;
use urd_types::agent::Agent;
use urd_types::changeset::{FileKind, Person};
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;

use crate::checkout::Follows;
use crate::cli::CommitFilesArgs;
use crate::commands::apply::failure;
use crate::commands::commit::message_of;
use crate::commands::switch::{Destination, go};
use crate::commands::sync::clean;
use crate::commands::ws::named;
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::git::IgnoreRules;
use crate::output::{Answer, Document};
use crate::progress::Line;
use crate::repo::{self, Access, Opened, engine_failure};
use crate::repository::Location;
use crate::resolve::Resolver;
use crate::url::RepoUrl;

/// The answer of `urd commit-files`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FilesCommitted {
    /// The workspace.
    pub workspace: String,
    /// Its new version.
    pub version: u64,
    /// The changeset made, the new head.
    pub changeset: String,
    /// Its parent; `None` for the first changeset of a repository.
    pub parent: Option<String>,
    /// The files put.
    pub put: u64,
    /// The files deleted.
    pub deleted: u64,
    /// The files copied.
    pub copied: u64,
    /// Whether the working copy follows the workspace, and moved to the new head.
    pub moved: bool,
    /// The files of the working copy written.
    pub written: u64,
    /// The files of the working copy removed.
    pub removed: u64,
}

impl Document for FilesCommitted {
    const SCHEMA: &'static str = "urd.commit-files.v1";
}

impl Answer for FilesCommitted {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let short: String = self
            .changeset
            .chars()
            .take(crate::commands::commit::SHORT_ID_DIGITS)
            .collect();
        write!(
            out,
            "{}: committed {short}, version {}: {} files put, {} deleted, {} copied",
            self.workspace, self.version, self.put, self.deleted, self.copied
        )?;
        if self.moved {
            write!(
                out,
                "; the working copy moved: {} files written, {} removed",
                self.written, self.removed
            )?;
        }
        writeln!(out)
    }
}

/// The edits of a command line, read.
struct Edits {
    by_path: BTreeMap<RepoPath, Edit>,
    put: u64,
    deleted: u64,
    copied: u64,
}

/// Runs `urd commit-files`, a line of progress on `err` at a terminal.
///
/// # Errors
///
/// `usage` for a path or an edit that does not read, or a path named twice; `io` for a file
/// that can't be read; `empty-message`, `no-identity`; `workspace-exists` for `--base` with
/// a workspace that is there; `uncommitted-changes`, `workspace-moved`; `no-such-path` for
/// a copy from a path the head lacks; the failures of resolving `--base`, of the
/// repository and of the disk.
pub async fn run<E: Env>(
    args: &CommitFilesArgs,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<FilesCommitted, Failure> {
    let message = message_of(&args.messages)?;
    let agent = crate::agent::agent(&args.provenance, context.vars())?;
    let author = context.identity().await?;
    let edits = read_edits(context.env(), context.cwd(), args)?;
    let asked = Asked {
        workspace: args.workspace.clone(),
        base: args.base.as_deref(),
        message,
        author,
        agent,
    };
    if let Some(url) = &args.url {
        let url = RepoUrl::parse(url)?;
        let name = args
            .workspace
            .clone()
            .unwrap_or_else(WorkspaceName::default_workspace);
        // In the workspace it commits to: the server keeps what it sends in its bubble.
        let client = repo::client(context, &url).await?.in_workspace(&name);
        let location = Location::of_top(context.cwd().to_path_buf());
        let committed = Box::pin(commit(&client, &location, &name, None, asked, edits)).await?;
        return Ok(committed.answer(&name, None));
    }
    let location = context.repository().await?;
    let rules = context.ignore_rules().await?;
    let env = context.env().clone();
    let terminal = context.stderr_is_terminal();
    let opened = repo::open_api(context, &location, Access::Writing).await?;
    let mut warnings = Vec::new();
    let mut line = Line::new(err, terminal);
    let committed = in_working_copy(
        &env,
        &opened,
        &location,
        (asked, edits),
        &rules,
        &mut line,
        &mut warnings,
    )
    .await;
    line.end();
    opened.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    committed
}

/// What the command line asks, but the edits.
struct Asked<'a> {
    workspace: Option<WorkspaceName>,
    base: Option<&'a str>,
    message: String,
    author: Person,
    agent: Option<Agent>,
}

/// What a commit made.
struct Committed {
    version: u64,
    head: ChangesetId,
    parent: Option<ChangesetId>,
    put: u64,
    deleted: u64,
    copied: u64,
}

impl Committed {
    /// The answer, for the workspace `name`, the working copy moved as `moved` says.
    fn answer(&self, name: &WorkspaceName, moved: Option<(u64, u64)>) -> FilesCommitted {
        let (written, removed) = moved.unwrap_or((0, 0));
        FilesCommitted {
            workspace: name.to_string(),
            version: self.version,
            changeset: self.head.to_string(),
            parent: self.parent.map(|id| id.to_string()),
            put: self.put,
            deleted: self.deleted,
            copied: self.copied,
            moved: moved.is_some(),
            written,
            removed,
        }
    }
}

/// Commits `edits` as `asked` says, through the working copy of `opened`: on the workspace
/// it follows, unless another is named, its files then moved to the new head.
async fn in_working_copy<E: Env, M: MetaBackend>(
    env: &E,
    opened: &Opened<E, M>,
    location: &Location,
    (asked, edits): (Asked<'_>, Edits),
    rules: &IgnoreRules,
    line: &mut Line<'_>,
    warnings: &mut Vec<String>,
) -> Result<FilesCommitted, Failure> {
    let follows = opened.follows();
    let followed = match &follows {
        Follows::Workspace(name) => Some(name.clone()),
        Follows::Ref(_) => None,
    };
    let name = named(asked.workspace.as_ref(), &follows)?;
    if followed.as_ref() != Some(&name) {
        let committed =
            Box::pin(commit(&opened.engine, location, &name, None, asked, edits)).await?;
        return Ok(committed.answer(&name, None));
    }
    let scanned = repo::scan(env, &opened.engine, location, rules, warnings).await?;
    clean(&scanned, "a commit of files", true)?;
    let known = Some((scanned.workspace.head, scanned.workspace.version));
    let committed = Box::pin(commit(&opened.engine, location, &name, known, asked, edits)).await?;
    let to = Destination {
        follows: Follows::Workspace(name.clone()),
        head: Some(committed.head),
        version: Some(committed.version),
    };
    let from = scanned.workspace.head;
    let moved = go(env, opened, location, from, to, line, warnings).await?;
    Ok(committed.answer(&name, Some((moved.written, moved.removed))))
}

/// Commits `edits` as `asked` says on the workspace `name`, through `api`: at the head and
/// version `known`, as the working copy holds them, or as the repository answers now.
async fn commit<A: RepoApi>(
    api: &A,
    location: &Location,
    name: &WorkspaceName,
    known: Option<(Option<ChangesetId>, u64)>,
    asked: Asked<'_>,
    edits: Edits,
) -> Result<Committed, Failure> {
    let failed = |error: &urd_engine::Error| engine_failure(error, location);
    let (head, expected) = match known {
        Some(known) => known,
        None => api
            .workspace(name)
            .await
            .map_err(|error| failed(&error))?
            .map_or((None, 0), |workspace| (workspace.head, workspace.version)),
    };
    let (base, parent) = if expected == 0 {
        let at = match asked.base {
            Some(text) => Some(Resolver::new(api, location).parse(text).await?),
            None => main(api).await.map_err(|error| failed(&error))?,
        };
        (at.map(Base::Changeset), at)
    } else if asked.base.is_some() {
        return Err(exists(name));
    } else {
        (None, head)
    };
    let call = CommitFiles {
        workspace: name.clone(),
        expected,
        base,
        edits: edits.by_path,
        message: asked.message,
        author: Some(asked.author),
        land: None,
        agent: asked.agent.map(Box::new),
    };
    let created = api
        .commit_files(call)
        .await
        .map_err(|error| failure(&error, name, expected, false, location))?;
    Ok(Committed {
        version: created.version,
        head: created.head,
        parent,
        put: edits.put,
        deleted: edits.deleted,
        copied: edits.copied,
    })
}

/// The head of `main`, read through `api`, if the repository has that ref.
async fn main<A: RepoApi>(api: &A) -> Result<Option<ChangesetId>, urd_engine::Error> {
    let Ok(main) = RefName::new("main") else {
        return Ok(None);
    };
    Ok(api.reference(&main).await?.map(|found| found.head))
}

/// The failure of `--base` with the workspace `name`, which is there.
fn exists(name: &WorkspaceName) -> Failure {
    Failure::new(
        format!("the workspace {name} is there already: --base names where a new one starts"),
        Some(format!("leave --base out to commit on the head of {name}")),
        Details::WorkspaceExists {
            workspace: name.to_string(),
            owner: None,
        },
    )
}

/// The edits of `args`, the files put read from `cwd` in `env`.
///
/// # Errors
///
/// `usage` for an edit or a path that does not read, or a path named twice; `io` for a file
/// that can't be read.
fn read_edits<E: Env>(env: &E, cwd: &Path, args: &CommitFilesArgs) -> Result<Edits, Failure> {
    let mut edits = Edits {
        by_path: BTreeMap::new(),
        put: 0,
        deleted: 0,
        copied: 0,
    };
    let mut left = MAX_INLINE_BYTES;
    for text in &args.put {
        let (path, file) = pair("--put", text)?;
        let path = repo_path("--put", text, path)?;
        let (bytes, kind) = read_put(env, &cwd.join(file), left)?;
        left = left.saturating_sub(bytes.len() as u64);
        let contents = Contents::Bytes(bytes);
        add(
            &mut edits.by_path,
            "--put",
            text,
            path,
            Edit::Put { contents, kind },
        )?;
        edits.put += 1;
    }
    for text in &args.delete {
        let path = repo_path("--delete", text, text)?;
        add(&mut edits.by_path, "--delete", text, path, Edit::Delete)?;
        edits.deleted += 1;
    }
    for text in &args.copy {
        let (from, to) = pair("--copy", text)?;
        let from = repo_path("--copy", text, from)?;
        let to = repo_path("--copy", text, to)?;
        add(&mut edits.by_path, "--copy", text, to, Edit::Copy { from })?;
        edits.copied += 1;
    }
    Ok(edits)
}

/// The two sides of `text`, a value of `option` written `A=B`, split at its first `=`.
fn pair<'a>(option: &'static str, text: &'a str) -> Result<(&'a str, &'a str), Failure> {
    text.split_once('=')
        .filter(|(left, right)| !left.is_empty() && !right.is_empty())
        .ok_or_else(|| invalid(option, text, "is not written as two sides joined by `=`"))
}

/// The path of the repository `path`, part of `text`, a value of `option`.
fn repo_path(option: &'static str, text: &str, path: &str) -> Result<RepoPath, Failure> {
    RepoPath::new(path)
        .map_err(|error| invalid(option, text, &format!("names a bad path: {error}")))
}

/// Adds the edit `edit` of `path`, from `text`, a value of `option`, to `edits`.
fn add(
    edits: &mut BTreeMap<RepoPath, Edit>,
    option: &'static str,
    text: &str,
    path: RepoPath,
    edit: Edit,
) -> Result<(), Failure> {
    if edits.contains_key(&path) {
        return Err(invalid(option, text, "names a path another edit names"));
    }
    edits.insert(path, edit);
    Ok(())
}

/// The failure of `text`, a value of `option`, which `problem` says is wrong: `usage`.
fn invalid(option: &'static str, text: &str, problem: &str) -> Failure {
    Failure::new(
        format!("{option} {text} {problem}"),
        Some("`urd commit-files --help` says how edits are written".to_owned()),
        Details::Usage {
            problem: "invalid-value",
            argument: Some(option.to_owned()),
            value: Some(text.to_owned()),
            suggestions: Vec::new(),
        },
    )
}

/// The bytes and the kind of the file at `path` in `env`, read up to one byte past `left`:
/// a link's target, as a link.
fn read_put<E: Env>(env: &E, path: &Path, left: u64) -> Result<(Vec<u8>, FileKind), Failure> {
    let failed = |error: &io::Error| Failure::io("can't read", Some(path), error);
    let fs = env.fs();
    let metadata = fs.metadata(path).map_err(|error| failed(&error))?;
    match metadata.kind {
        EntryKind::Symlink => {
            let target = fs.read_link(path).map_err(|error| failed(&error))?;
            let target = target.to_str().ok_or_else(|| {
                failed(&io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the link's target is not UTF-8",
                ))
            })?;
            Ok((target.as_bytes().to_vec(), FileKind::Symlink))
        }
        EntryKind::File => {
            let bytes = read_capped(fs, path, left).map_err(|error| failed(&error))?;
            let kind = if metadata.executable == Some(true) {
                FileKind::Executable
            } else {
                FileKind::Regular
            };
            Ok((bytes, kind))
        }
        _ => Err(failed(&io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a file",
        ))),
    }
}

/// The bytes of the file at `path`, read up to one byte past `left`: the repository
/// refuses what goes past it.
fn read_capped<F: Fs>(fs: &F, path: &Path, left: u64) -> io::Result<Vec<u8>> {
    let file = fs.open(path, &OpenOptions::read_only())?;
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        match file.read_at(&mut chunk, bytes.len() as u64) {
            Ok(0) => return Ok(bytes),
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
        if bytes.len() as u64 > left {
            return Ok(bytes);
        }
    }
}
