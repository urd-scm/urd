//! `urd node`: the daemon of this machine, in the foreground, until it is asked to stop.
//!
//! It is the one command that listens to the process's signals: Ctrl-C, or `SIGTERM` on the
//! systems that have it, stops it, after the calls under way.

use std::io;
use std::path::PathBuf;

use serde::Serialize;
use urd_env::{Env, Listener, Net};
use urd_node::{LOCK_FILE, Node, NodeError, NodeOptions};

use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::node;
use crate::output::{Answer, Document};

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

/// Runs `urd node`: serves the daemon of the machine on a free port of the loopback, from
/// its folder ([`node::folder_of`]), until the process is asked to stop. Says where it
/// serves on `err`, for a person.
///
/// # Errors
///
/// `in-use` if another daemon serves the folder; `io` if no folder can be named, or the
/// disk or the network fails.
pub async fn run<E: Env>(
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Stopped, Failure> {
    let env = context.env().clone();
    let dir = node::folder_of(context.vars()).ok_or_else(|| {
        let error = io::Error::new(io::ErrorKind::NotFound, "no folder of caches is named");
        let mut failure = Failure::io("can't name the folder of the daemon", None, &error);
        failure.hint = Some(format!(
            "name one in the variable {}, or set HOME (LOCALAPPDATA on Windows)",
            node::NODE_DIR_VAR
        ));
        failure
    })?;
    let daemon = Node::open(env.clone(), &dir, NodeOptions::default())
        .await
        .map_err(|error| failed(&error, &dir))?;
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
        "the daemon serves 127.0.0.1:{port}, from {}; Ctrl-C stops it",
        dir.display()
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
fn failed(error: &NodeError, dir: &std::path::Path) -> Failure {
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
