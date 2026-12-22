//! The `urdd` program: makes a data folder, serves it, makes and lists its repositories.
//!
//! ```text
//! urdd init <DIR> [--listen ADDR] [--admin ADDR]
//! urdd serve <DIR> [--insecure-plain]
//! urdd repo create <NAME> [--dir DIR]
//! urdd repo list [--dir DIR]
//! ```
//!
//! This is the only code of the crate that reads the process: its arguments, its working
//! directory, its signals, and its standard error, where the log goes.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use urd_env::{Env as _, Net as _, RealEnv};
use urdd::{Config, Done, Options, Server, admin, folder};

/// The server of Urd's repositories.
#[derive(Parser)]
#[command(name = "urdd", version, about)]
struct Line {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Make a data folder: its configuration, and a place for repositories.
    Init {
        /// The folder, made if missing.
        dir: PathBuf,
        /// The address to serve the repositories on.
        #[arg(long, default_value_t = urdd::config::DEFAULT_LISTEN)]
        listen: SocketAddr,
        /// The address of the admin service: a loopback address.
        #[arg(long, default_value_t = urdd::config::DEFAULT_ADMIN)]
        admin: SocketAddr,
    },
    /// Serve every repository of a data folder, until SIGTERM or Ctrl-C.
    Serve {
        /// The data folder.
        dir: PathBuf,
        /// Serve plain HTTP on an address that is not on the loopback: anyone on the
        /// network between can read and change the repositories.
        #[arg(long)]
        insecure_plain: bool,
    },
    /// Make or list repositories: through the server that holds the folder, or on the
    /// folder when none does.
    Repo {
        #[command(subcommand)]
        command: RepoCommand,
    },
}

#[derive(Subcommand)]
enum RepoCommand {
    /// Make an empty repository.
    Create {
        /// Its name: lowercase letters, digits, `.`, `_`, `-`, components separated by `/`.
        name: String,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// List the repositories, one name per line.
    List {
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
}

fn main() -> ExitCode {
    let line = Line::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::INFO)
        .init();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return fail(&format!("can't start: {error}")),
    };
    #[allow(
        clippy::disallowed_methods,
        reason = "the program reads its working directory here, once, to make paths absolute"
    )]
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => return fail(&format!("can't read the working directory: {error}")),
    };
    match runtime.block_on(run(line.command, &cwd)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&error),
    }
}

/// Says `error` on standard error, and gives the exit code of a failure.
fn fail(error: &str) -> ExitCode {
    eprintln!("urdd: {error}");
    ExitCode::FAILURE
}

/// Runs `command`, with relative paths from `cwd`.
async fn run(command: Command, cwd: &Path) -> Result<(), String> {
    let env = RealEnv::new();
    match command {
        Command::Init { dir, listen, admin } => {
            let dir = cwd.join(dir);
            let config = Config {
                listen,
                admin,
                ..Config::default()
            };
            // The same checks as a configuration read from the file.
            Config::parse(&config.to_toml()).map_err(|error| error.to_string())?;
            folder::init(&env, &dir, &config)
                .await
                .map_err(|error| error.to_string())?;
            println!("made a data folder in {}", dir.display());
            Ok(())
        }
        Command::Serve {
            dir,
            insecure_plain,
        } => serve(&cwd.join(dir), insecure_plain).await,
        Command::Repo { command } => match command {
            RepoCommand::Create { name, dir } => {
                let done = admin::create(&env, &cwd.join(dir), &name)
                    .await
                    .map_err(|error| error.to_string())?;
                let by = match done {
                    Done::ByServer => " (by the server)",
                    Done::OnFolder => "",
                };
                println!("made the repository {name}{by}");
                Ok(())
            }
            RepoCommand::List { dir } => {
                let (names, _) = admin::list(&env, &cwd.join(dir))
                    .await
                    .map_err(|error| error.to_string())?;
                for name in names {
                    println!("{name}");
                }
                Ok(())
            }
        },
    }
}

/// `urdd serve`: serves the data folder `dir` until SIGTERM or Ctrl-C.
async fn serve(dir: &Path, insecure_plain: bool) -> Result<(), String> {
    let server = Server::open(RealEnv::new(), dir, Options { insecure_plain })
        .await
        .map_err(|error| error.to_string())?;
    let (listen, admin) = (server.config().listen, server.config().admin);
    let listener = RealEnv::new()
        .with_listen_ip(listen.ip())
        .net()
        .bind(listen.port())
        .await
        .map_err(|error| format!("can't listen on {listen}: {error}"))?;
    let admin_listener = RealEnv::new()
        .with_listen_ip(admin.ip())
        .net()
        .bind(admin.port())
        .await
        .map_err(|error| format!("can't listen on {admin}: {error}"))?;
    server
        .run(listener, admin_listener, stop())
        .await
        .map_err(|error| error.to_string())
}

/// Resolves at the first SIGTERM or Ctrl-C.
async fn stop() {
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
    // Without a handler, the process ends as the system ends it.
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}
