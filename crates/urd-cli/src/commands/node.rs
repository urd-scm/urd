//! `urd node`: the daemon of this machine, in the foreground, until it is asked to stop;
//! `urd node status`: whether it runs, what its caches take on the disk, and the virtual
//! working copies it mounts (on Linux).
//!
//! It is the one command that listens to the process's signals: Ctrl-C, or `SIGTERM` on the
//! systems that have it, stops it, after the calls under way.
//!
//! Its caches take at most the bound that `URD_NODE_CACHE_LIMIT` says, else the user's
//! configuration (`node.cache-limit`), else [`DEFAULT_CACHE_LIMIT`].
//!
//! Its virtual working copies fetch with the token the user keeps for each server (see
//! [`tokens`]), as it is when they fetch: a login or a logout holds for them at once. If it
//! was started with `URD_TOKEN`, they send that one to every server, as a command does.
//!
//! `urd node status` says why one is not mounted, and when the daemon tries again to mount
//! it, if a try may; what the folders of the paths they redirect take, which never count
//! toward the bound of the caches; and why the merges of their moves go without their
//! syntax step, if they do (the processes that parse the files can't run there).

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Serialize;
use urd_env::{Env, Listener, Net};
use urd_node::{DEFAULT_CACHE_LIMIT, LOCK_FILE, Node, NodeError, NodeOptions};

use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::node;
use crate::output::{Answer, Document};
use crate::progress::size;
use crate::tokens;

/// What `urd node` says once its daemon stopped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Stopped {
    /// The daemon's folder.
    pub dir: String,
    /// The port of the loopback it listened on.
    pub port: u16,
}

impl Document for Stopped {
    const SCHEMA: &'static str = "urd.node.v1";
}

impl Answer for Stopped {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(out, "the daemon of {} stopped", self.dir)
    }
}

/// What `urd node status` says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Status {
    /// The daemon's folder.
    pub dir: String,
    /// The port of the loopback a daemon serves the folder on, if one runs.
    pub port: Option<u16>,
    /// The bytes its caches take on the disk, measured now: with the files its virtual
    /// working copies read.
    pub bytes: u64,
    /// How many caches there are: one per repository of a server.
    pub caches: usize,
    /// How many files its virtual working copies read are kept.
    pub files: usize,
    /// The most they take: the running daemon's bound, or else the one a daemon started now
    /// would have.
    pub limit: u64,
    /// The bytes the folders of the paths its virtual working copies redirect take on the
    /// disk, measured now: apart from the caches, and never evicted.
    pub redirected: u64,
    /// The virtual working copies the running daemon keeps, in the order of their folders.
    pub mounts: Vec<MountEntry>,
    /// Why the merges of their moves go without their syntax step, as the running daemon
    /// says, if they do: the processes that parse the files can't run on its system or
    /// processor, or can't start or lock themselves down. Left out when they merge by
    /// syntax trees, and when no daemon runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub syntax_off: Option<String>,
}

/// A virtual working copy of the daemon, as `urd node status` writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MountEntry {
    /// The folder it is mounted at.
    pub top: String,
    /// Its id, at the daemon.
    pub workspace: String,
    /// The URL of its repository.
    pub url: String,
    /// What it follows: `workspace NAME` or `ref NAME`.
    pub follows: String,
    /// Whether it is mounted now.
    pub mounted: bool,
    /// Why it is not, if it is not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// When the daemon tries again to mount it, if it is not mounted and a try may mount
    /// it: in milliseconds since the Unix epoch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_try: Option<u64>,
    /// How long until that try, when the daemon was asked, in whole seconds rounded up.
    #[serde(skip)]
    pub next_try_in: Option<u64>,
    /// Who made its mount: `helper` (Urd's privileged helper), `fusermount3`, `root` or
    /// `sudo`; left out while it is not mounted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mounted_by: Option<String>,
    /// Whether the reads of its large files are passed through to the files of the caches.
    pub passthrough: bool,
    /// Whether root may enter its mount.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_root: bool,
}

impl Document for Status {
    const SCHEMA: &'static str = "urd.node.status.v1";
}

impl Answer for Status {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        match self.port {
            Some(port) => writeln!(out, "a daemon serves {} on 127.0.0.1:{port}", self.dir)?,
            None => writeln!(out, "no daemon serves {}", self.dir)?,
        }
        let files = match self.files {
            0 => String::new(),
            1 => " and 1 file read by virtual working copies".to_owned(),
            files => format!(" and {files} files read by virtual working copies"),
        };
        writeln!(
            out,
            "its caches take {} of at most {}, in {} cache{}{files}",
            size(self.bytes),
            size(self.limit),
            self.caches,
            if self.caches == 1 { "" } else { "s" }
        )?;
        if self.redirected > 0 {
            writeln!(out, "its redirected folders take {}", size(self.redirected))?;
        }
        if let Some(why) = &self.syntax_off {
            writeln!(out, "its moves merge without the syntax step: {why}")?;
        }
        for mount in &self.mounts {
            match &mount.error {
                None => {
                    let how = match (&mount.mounted_by, mount.passthrough) {
                        (Some(by), true) => format!(", by {by}, reads passed through"),
                        (Some(by), false) => format!(", by {by}"),
                        (None, _) => String::new(),
                    };
                    let root = if mount.allow_root {
                        ", root may enter"
                    } else {
                        ""
                    };
                    writeln!(
                        out,
                        "{} mounts {} ({}{how}{root})",
                        mount.top, mount.url, mount.follows
                    )?;
                }
                Some(error) => {
                    let again = match mount.next_try_in {
                        Some(secs) => format!(" (next try in {secs} s)"),
                        None => String::new(),
                    };
                    writeln!(
                        out,
                        "{} is not mounted ({}, {}): {error}{again}",
                        mount.top, mount.url, mount.follows
                    )?;
                }
            }
        }
        Ok(())
    }
}

/// The daemon's folder, for the variables of `context`.
fn folder<E: Env>(context: &Context<E>) -> Result<PathBuf, Failure> {
    node::folder_of(context.vars()).ok_or_else(|| {
        let error = io::Error::new(io::ErrorKind::NotFound, "no folder of caches is named");
        let mut failure = Failure::io("can't name the folder of the daemon", None, &error);
        failure.hint = Some(format!(
            "name one in the variable {}, or set HOME (LOCALAPPDATA on Windows)",
            node::NODE_DIR_VAR
        ));
        failure
    })
}

/// The bound of the daemon's caches: the variable's, else the configuration's, else the
/// default.
///
/// # Errors
///
/// `usage` if the variable says no size; the errors of [`Context::config`].
pub async fn cache_limit<E: Env>(context: &mut Context<E>) -> Result<u64, Failure> {
    if let Some(value) = context.vars().get(node::CACHE_LIMIT_VAR) {
        let text = value.to_string_lossy();
        return node::parse_size(&text).ok_or_else(|| {
            Failure::new(
                format!("{} is no size: {text:?}", node::CACHE_LIMIT_VAR),
                Some("give bytes, or a number and a unit: 10GiB, 500 MiB".to_owned()),
                Details::Usage {
                    problem: "invalid-value",
                    argument: Some(node::CACHE_LIMIT_VAR.to_owned()),
                    value: Some(text.into_owned()),
                    suggestions: Vec::new(),
                },
            )
        });
    }
    let config = context.config().await?;
    Ok(config
        .node_cache_limit
        .as_ref()
        .map_or(DEFAULT_CACHE_LIMIT, |setting| setting.value))
}

/// What the caches in the daemon's folder `dir` take, for a person or a program.
async fn measured<E: Env>(env: &E, dir: &Path) -> Result<urd_node::Usage, Failure> {
    urd_node::usage(env, dir)
        .await
        .map_err(|error| Failure::io("can't measure the caches of the daemon", Some(dir), &error))
}

/// Runs `urd node status`: whether a daemon serves its folder, and what its caches take on
/// the disk, against their bound.
///
/// # Errors
///
/// `io` if no folder can be named or the disk fails; the errors of [`cache_limit`].
pub async fn status<E: Env>(context: &mut Context<E>) -> Result<Status, Failure> {
    let env = context.env().clone();
    let dir = folder(context)?;
    let found = urd_node::find(&env, &dir)
        .await
        .map_err(|error| Failure::io("can't look for the daemon", Some(&dir), &error))?;
    let usage = measured(&env, &dir).await?;
    let redirected = urd_node::redirected_bytes(&env, &dir)
        .await
        .map_err(|error| {
            Failure::io(
                "can't measure the redirected folders of the daemon",
                Some(&dir),
                &error,
            )
        })?;
    let limit = match found.as_ref().and_then(|found| found.limit) {
        Some(limit) => limit,
        None => cache_limit(context).await?,
    };
    let (mut mounts, mut syntax_off) = (Vec::new(), None);
    if cfg!(target_os = "linux")
        && let Some(found) = &found
    {
        match listed(&env, found).await {
            Ok((listed, off)) => (mounts, syntax_off) = (listed, off),
            Err(why) => context.warn(format!("can't list the daemon's working copies: {why}")),
        }
    }
    Ok(Status {
        dir: dir.display().to_string(),
        port: found.map(|found| found.port),
        bytes: usage.bytes,
        caches: usage.caches,
        files: usage.files,
        limit,
        redirected,
        mounts,
        syntax_off,
    })
}

/// The virtual working copies of the daemon `found`, in the order of their folders, and why
/// their moves go without the syntax step, if they do; or why they can't be listed.
async fn listed<E: Env>(
    env: &E,
    found: &urd_node::Found,
) -> Result<(Vec<MountEntry>, Option<String>), String> {
    let control = urd_node::control(env, found).map_err(|error| error.why.to_owned())?;
    let listing = match control.listing().await {
        Ok(listing) => listing,
        // A daemon that mounts nothing serves no such service.
        Err(urd_engine::Error::Transport(urd_engine::Transport {
            kind: urd_engine::TransportKind::NoRepository,
            ..
        })) => return Ok((Vec::new(), None)),
        Err(error) => return Err(error.to_string()),
    };
    let syntax_off = (!listing.syntax_off.is_empty()).then_some(listing.syntax_off);
    let listed = listing.workspaces;
    let now = env
        .now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        });
    let mut mounts: Vec<MountEntry> = listed
        .into_iter()
        .map(|workspace| {
            let next_try = (workspace.next_try != 0).then_some(workspace.next_try);
            MountEntry {
                top: workspace.top,
                workspace: workspace.id,
                url: workspace.url,
                follows: workspace.follows,
                mounted: workspace.mounted,
                error: (!workspace.error.is_empty()).then_some(workspace.error),
                next_try,
                next_try_in: next_try.map(|at| at.saturating_sub(now).div_ceil(1_000)),
                mounted_by: (!workspace.mounted_by.is_empty()).then_some(workspace.mounted_by),
                passthrough: workspace.passthrough,
                allow_root: workspace.allow_root,
            }
        })
        .collect();
    mounts.sort_by(|a, b| a.top.cmp(&b.top));
    Ok((mounts, syntax_off))
}

/// Runs `urd node`: serves the daemon of the machine on a free port of the loopback, from
/// its folder ([`node::folder_of`]), until the process is asked to stop. Says where it
/// serves, and what its caches take, on `err`, for a person.
///
/// # Errors
///
/// `in-use` if another daemon serves the folder; `io` if no folder can be named, or the
/// disk or the network fails; the errors of [`cache_limit`].
pub async fn run<E: Env>(
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Stopped, Failure> {
    let env = context.env().clone();
    let dir = folder(context)?;
    let limit = cache_limit(context).await?;
    // On Linux it mounts the virtual working copies too, which fetch with the user's token.
    let mut options = NodeOptions::default()
        .with_cache_limit(limit)
        .with_mounts(cfg!(target_os = "linux"));
    if let Some(file) = tokens::file(context.vars(), context.cwd()) {
        options = options.with_tokens_file(file);
    }
    if let Some(token) = tokens::from_var(context.vars())? {
        options = options.with_token(token);
    }
    if context
        .vars()
        .get(node::HELPER_VAR)
        .is_some_and(|value| value == "off")
    {
        options = options.with_helper(false);
    }
    if let Some(value) = context.vars().get(node::PASSTHROUGH_MIN_VAR) {
        let text = value.to_string_lossy();
        let min = if text == "off" {
            Some(u64::MAX)
        } else {
            node::parse_size(&text)
        };
        let min = min.ok_or_else(|| {
            Failure::new(
                format!("{} is no size: {text:?}", node::PASSTHROUGH_MIN_VAR),
                Some("give bytes, a number and a unit (64KiB), or off".to_owned()),
                Details::Usage {
                    problem: "invalid-value",
                    argument: Some(node::PASSTHROUGH_MIN_VAR.to_owned()),
                    value: Some(text.into_owned()),
                    suggestions: Vec::new(),
                },
            )
        })?;
        options = options.with_passthrough_min(min);
    }
    let daemon = Node::open(env.clone(), &dir, options)
        .await
        .map_err(|error| failed(&error, &dir))?;
    let usage = measured(&env, &dir).await?;
    let listener = env
        .net()
        .bind(0)
        .await
        .map_err(|error| Failure::io("can't listen on the loopback", None, &error))?;
    let port = listener
        .local_port()
        .map_err(|error| Failure::io("can't read the port listened on", None, &error))?;
    let _ = writeln!(
        err,
        "the daemon serves 127.0.0.1:{port}, from {}, whose caches take {} of at most {}; \
         Ctrl-C stops it",
        dir.display(),
        size(usage.bytes),
        size(limit)
    );
    let _ = err.flush();
    daemon
        .run(listener, asked_to_stop())
        .await
        .map_err(|error| failed(&error, &dir))?;
    Ok(Stopped {
        dir: dir.display().to_string(),
        port,
    })
}

/// The failure of the daemon of the folder `dir`.
fn failed(error: &NodeError, dir: &Path) -> Failure {
    match error {
        NodeError::Running { .. } => {
            let lock: PathBuf = dir.join(LOCK_FILE);
            Failure::new(
                format!("a daemon already serves {}", dir.display()),
                Some("one daemon serves a folder: leave the running one".to_owned()),
                Details::InUse { lock },
            )
        }
        NodeError::Io { what, error } => Failure::io(what, Some(dir), error),
        other => Failure::io(
            "the daemon failed",
            Some(dir),
            &io::Error::other(other.to_string()),
        ),
    }
}

/// Resolves once the process is asked to stop: Ctrl-C, or `SIGTERM` on Unix.
async fn asked_to_stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                biased;
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    // Without a way to hear Ctrl-C, the daemon runs until it is killed.
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(redirected: u64) -> String {
        let status = Status {
            dir: "/node".to_owned(),
            port: None,
            bytes: 0,
            caches: 1,
            files: 0,
            limit: 1 << 30,
            redirected,
            mounts: Vec::new(),
            syntax_off: None,
        };
        let mut out = Vec::new();
        status.write_text(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn why_the_moves_go_without_the_syntax_step_is_said_only_when_they_do() {
        assert!(!text(0).contains("syntax"), "{}", text(0));
        let status = Status {
            dir: "/node".to_owned(),
            port: Some(1),
            bytes: 0,
            caches: 0,
            files: 0,
            limit: 1 << 30,
            redirected: 0,
            mounts: Vec::new(),
            syntax_off: Some("no seccomp".to_owned()),
        };
        let mut out = Vec::new();
        status.write_text(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.ends_with("its moves merge without the syntax step: no seccomp\n"),
            "{out}"
        );
    }

    #[test]
    fn the_redirected_folders_are_said_only_when_they_take_something() {
        assert!(!text(0).contains("redirected"), "{}", text(0));
        assert!(
            text(1).contains("its redirected folders take "),
            "{}",
            text(1)
        );
    }
}
