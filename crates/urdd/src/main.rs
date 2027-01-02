//! The `urdd` program: makes a data folder, serves it, makes and lists its repositories,
//! mints its tokens.
//!
//! ```text
//! urdd init <DIR> [--listen ADDR] [--admin ADDR]
//! urdd serve <DIR> [--insecure-plain] [--join ADDRESS --token-file FILE [--roles ROLES]]
//! urdd repo create <NAME> [--dir DIR]
//! urdd repo list [--trashed] [--dir DIR]
//! urdd repo rename <NAME> <NEW_NAME> [--dir DIR]
//! urdd repo delete <NAME> [--dir DIR]
//! urdd repo restore <NAME> [--dir DIR]
//! urdd repo purge <NAME> --confirm <NAME> [--dir DIR]
//! urdd key public [--dir DIR]
//! urdd token mint --user USER --repo <NAME|*> --op <read|write|admin> --ttl TTL [--dir DIR]
//! urdd token mint --user USER --repo <NAME|*>... --op mint --ttl TTL [--dir DIR]
//! urdd token mint --user USER --op create [--op <read|users|mint|manage> --repo +created]... --ttl TTL [--dir DIR]
//! urdd token mint --user USER --repo <NAME|*|+created>... --op manage --ttl TTL [--dir DIR]
//! urdd user add <NAME> [--dir DIR]
//! urdd user show <NAME> [--dir DIR]
//! urdd user list [--dir DIR]
//! urdd user grant <NAME> --repo <NAME|*> --op <read|write|admin|users|none> [--dir DIR]
//! urdd user key add <NAME> <FILE> [--scope <NAME|*|+created:USER>]... [--max-op <read|write|admin>] [--dir DIR]
//! urdd user key remove <NAME> <FINGERPRINT> [--dir DIR]
//! urdd cluster init [--roles ROLES] [--dir DIR]
//! urdd cluster join-token --roles ROLES [--ttl TTL] [--dir DIR]
//! urdd cluster join <ADDRESS> --token-file FILE [--roles ROLES] [--dir DIR]
//! urdd cluster remove-node <NODE> [--dir DIR]
//! urdd cluster hello <ADDRESS> [--dir DIR]
//! urdd cluster show [--dir DIR]
//! urdd cluster status [--dir DIR]
//! ```
//!
//! The commands of users change the registry through the server that holds the folder,
//! which every node serving calls reads from its next call; with none running, a server
//! alone's on its folder, and a node of a cluster refuses them. A server takes sign-ins
//! only at the
//! addresses it knows as its own: `[login] addresses` in `urdd.toml`, or else the DNS names
//! of its certificate of TLS. One that knows none, plain HTTP with no `[login] addresses`,
//! takes no sign-in, and says so in its log at its start.
//!
//! `urdd token mint --op mint` makes the token of a service that acts for people, such as a
//! forge: it has the server mint tokens for its users on the repositories it names, and
//! allows nothing else. `--op create` makes repositories, and allows nothing else either;
//! `--repo +created` reaches the repositories the token's user made, then and later. `--op`
//! repeats, for a token of several rights.
//!
//! `urdd token mint --repo <NAME>` names the repository by its id, which stays through a
//! rename: the repository is made first.
//!
//! `urdd repo delete` moves a repository to the trash, where no call reaches it; the server
//! purges it once it stayed there `[repos] trash_days` days (30 by default), unless `urdd
//! repo restore` gives it back first. `urdd repo purge` removes it for good at once, with
//! its grants, live or in the trash, and asks for its name twice. `urdd repo rename` gives
//! it a new name: the name it had still reaches it, until another repository takes it.
//!
//! `urdd token revoke <ID>` revokes a token by the id `urdd token mint` printed, and every
//! token narrowed from it: through the server that holds the folder, which refuses it on
//! every node once it answered; or on the folder of a server alone when none does.
//!
//! The repositories, the users and the revoked tokens are the registry, in the folder's
//! directory, a cluster's for a node of one: the commands that change them go through the
//! server that holds the folder; with none running, a server alone's are changed on its
//! folder, and a node of a cluster refuses them.
//!
//! `urdd cluster` makes a cluster of data folders, each a node: `init` on the first, which
//! holds the cluster's authority; `join-token` there, which prints a token that joins one
//! node; `join` on the new node, or `serve --join`, which read the token from a file, never
//! from the command line, where other users of the machine read it. A node serves its
//! cluster on `[cluster] listen` in `urdd.toml`. See the crate's `cluster` module.
//!
//! This is the only code of the crate that reads the process: its arguments, its working
//! directory, its signals, and its standard error, where the log goes.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use urd_auth::{Op, Repos};
use urd_env::{Env as _, Net as _, RealEnv};
use urdd::users::{self, Access};
use urdd::{Config, Done, Options, Revocations, Server, admin, folder, tokens};

/// The server of Urd's repositories.
#[derive(Parser)]
#[command(name = "urdd", version, about)]
struct Line {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Make a data folder: its configuration, its key, and a place for repositories.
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
    /// Serve every repository of a data folder, until SIGTERM or Ctrl-C. SIGHUP reads the
    /// revoked tokens again from the directory.
    Serve {
        /// The data folder.
        dir: PathBuf,
        /// Serve plain HTTP on an address that is not on the loopback: anyone on the
        /// network between can read and change the repositories.
        #[arg(long)]
        insecure_plain: bool,
        /// Join the cluster whose authority's node is at this address, `host:port`, before
        /// serving, unless the folder is in a cluster already.
        #[arg(long, requires = "token_file", value_name = "ADDRESS")]
        join: Option<String>,
        /// The file of the join token, for --join.
        #[arg(long, requires = "join", value_name = "FILE")]
        token_file: Option<PathBuf>,
        /// The roles to take, for --join, separated by commas: `api`, `store`, `meta`,
        /// `cache`, `derive`; all those of the token by default.
        #[arg(long, requires = "join", value_parser = roles)]
        roles: Option<urd_ca::Roles>,
    },
    /// The cluster of data folders this one is a node of: made, joined, its nodes removed.
    Cluster {
        #[command(subcommand)]
        command: ClusterCommand,
    },
    /// Make or list repositories: through the server that holds the folder, or on the
    /// folder when none does.
    Repo {
        #[command(subcommand)]
        command: RepoCommand,
    },
    /// The data folder's key, which signs its tokens.
    Key {
        #[command(subcommand)]
        command: KeyCommand,
    },
    /// Make tokens, on the data folder, with no server; revoke them.
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    /// The users who sign in with an SSH key: made, shown, granted repositories, given and
    /// taken keys, on the data folder, whether a server serves it or not.
    ///
    /// The server takes sign-ins only at the addresses it knows as its own, so that no
    /// server in the middle relays a user's signature in its own name: `[login] addresses`
    /// in `urdd.toml`, as clients name the server in their URLs (`host` or `host:port`), or
    /// else the DNS names of its certificate of TLS. A server of plain HTTP with no
    /// `[login] addresses` takes no sign-in, and says so in its log at its start.
    User {
        #[command(subcommand)]
        command: UserCommand,
    },
}

#[derive(Subcommand)]
enum ClusterCommand {
    /// Make a cluster, of which this folder is the first node, and the holder of its
    /// authority, which signs the certificates of its nodes.
    Init {
        /// The node's roles, separated by commas: `api`, `store`, `meta`, `cache`,
        /// `derive`; all by default.
        #[arg(long, value_parser = roles)]
        roles: Option<urd_ca::Roles>,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Print a token that joins one node to the cluster, on standard output, and its id on
    /// standard error: on the node of the authority.
    JoinToken {
        /// The roles the node may take, separated by commas.
        #[arg(long, value_parser = roles)]
        roles: urd_ca::Roles,
        /// How long the token may be used: such as 30m, 1h or 2d; at most 7d.
        #[arg(long, value_parser = tokens::parse_ttl, default_value = "1h")]
        ttl: std::time::Duration,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Join this folder to a cluster, with a token of its authority.
    Join {
        /// The cluster address of the authority's node: `host:port`.
        address: String,
        /// The file of the token, as `urdd cluster join-token` printed it.
        #[arg(long)]
        token_file: PathBuf,
        /// The roles to take, separated by commas; all those of the token by default.
        #[arg(long, value_parser = roles)]
        roles: Option<urd_ca::Roles>,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Remove a node from the cluster, on the node of the authority: refuse it, whatever
    /// certificate it shows. Through the server that holds the folder, which takes it at
    /// once, or on the folder if none does.
    RemoveNode {
        /// The node's number, in hexadecimal.
        node: urd_ca::NodeId,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Show the cluster, through the server that holds the folder: its members, and each
    /// group's leader, voters, learners, and how far behind its leader each node is.
    Status {
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Greet a node of the cluster over a link: both sides check each other's certificate.
    Hello {
        /// Its cluster address: `host:port`.
        address: String,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Show this folder's node of its cluster.
    Show {
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
}

/// The roles `text` names.
fn roles(text: &str) -> Result<urd_ca::Roles, String> {
    text.parse()
        .map_err(|error: urd_ca::InvalidName| error.to_string())
}

#[derive(Subcommand)]
enum UserCommand {
    /// Make a user, with no key and no grant.
    Add {
        /// Its name: 1 to 64 of `a-z`, `0-9`, `.`, `_`, `-`, starting with a letter or a digit.
        name: String,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Show a user: its grants, its users right and its keys.
    Show {
        /// The user.
        name: String,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// List the users, one name per line.
    List {
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Set what a user may do on a repository.
    Grant {
        /// The user.
        name: String,
        /// The repository, or `*` for every one.
        #[arg(long)]
        repo: String,
        /// `read`, `write` or `admin`, which replaces what the user may do there; `users`,
        /// which adds the right to manage the users of the repository; `none`, which takes
        /// both away.
        #[arg(long)]
        op: Access,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// A user's SSH keys.
    Key {
        #[command(subcommand)]
        command: UserKeyCommand,
    },
}

#[derive(Subcommand)]
enum UserKeyCommand {
    /// Add a key, from the file of its public key as `ssh-keygen` writes it: an Ed25519 or
    /// ECDSA P-256 key, a hardware key's included.
    Add {
        /// The user.
        name: String,
        /// The file of the public key, such as `id_ed25519.pub`.
        file: PathBuf,
        /// A repository a sign-in with the key reaches, `*` for every one, the default, or
        /// `+created:USER` for those the user USER made, then and later.
        #[arg(long = "scope")]
        scope: Vec<String>,
        /// The most a sign-in with the key does, `read` or `write`, whatever the user is
        /// granted: no cap if it is not given.
        #[arg(long = "max-op", value_name = "OP")]
        max_op: Option<Op>,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Remove a key.
    Remove {
        /// The user.
        name: String,
        /// The key's fingerprint, as `ssh-keygen -l` prints it: `SHA256:...`.
        fingerprint: String,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum KeyCommand {
    /// Print the public key, which checks the folder's tokens.
    Public {
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Print a token on standard output, and its id, which revokes it, on standard error.
    Mint {
        /// Who holds it.
        #[arg(long)]
        user: String,
        /// The repository it reaches, `*` for every one, or `+created` for those the token's
        /// user made, then and later; for `--op users` and `--op mint`, one or more, each
        /// with its `--repo`; none for `--op create` alone.
        #[arg(long = "repo")]
        repos: Vec<Repos>,
        /// What it allows, once or more: `read`; `write`, which reads too; `admin`, which
        /// allows every call, the admin service's when it reaches every repository; `users`,
        /// which manages the users of the repositories, granting `read` and `write` at most;
        /// `mint`, which allows a service acting for people, such as a forge, to have the
        /// server mint their tokens on the repositories, reading or writing as each may, for
        /// 15 minutes at most; or `create`, which makes repositories, and nothing else.
        #[arg(long = "op", required = true)]
        ops: Vec<tokens::Allows>,
        /// How long it lasts: such as 90s, 30m, 8h, 7d or 1d12h.
        #[arg(long, value_parser = tokens::parse_ttl)]
        ttl: std::time::Duration,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Revoke tokens by their ids, as `urdd token mint` prints them, and every token
    /// narrowed from them: through the server that holds the folder, once every node
    /// refuses them; or on the folder of a server alone when none does.
    Revoke {
        /// The ids, in hexadecimal.
        #[arg(required = true)]
        ids: Vec<String>,
        /// How long until the tokens expire, such as 8h or 30d, after which the registry
        /// forgets them; kept for ever if not given.
        #[arg(long, value_parser = tokens::parse_ttl)]
        expires_in: Option<std::time::Duration>,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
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
        /// The repositories in the trash, each with its id and when it is purged.
        #[arg(long)]
        trashed: bool,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Give a repository a new name: the name it had still reaches it, until another
    /// repository takes it.
    Rename {
        /// Its name, or one of its old names.
        name: String,
        /// Its new name.
        new_name: String,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Delete a repository to the trash, from where it is restored, until it is purged.
    Delete {
        /// Its name.
        name: String,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Restore a repository from the trash, as it was.
    Restore {
        /// Its name.
        name: String,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Purge a repository, live or in the trash, for good, with its grants.
    Purge {
        /// Its name.
        name: String,
        /// Its name again: what nothing is purged without.
        #[arg(long, value_name = "NAME")]
        confirm: String,
        /// The data folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
}

fn main() -> ExitCode {
    // Started as a worker of the merge by syntax trees, the process is that and nothing
    // else, from here: before a runtime or a thread starts.
    #[cfg(target_os = "linux")]
    urdd::syntax::run_worker_if_asked();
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
            join,
            token_file,
            roles,
        } => {
            let dir = cwd.join(dir);
            if let (Some(address), Some(file)) = (join, token_file) {
                let roles = roles.unwrap_or(urd_ca::Roles::NONE);
                Box::pin(join_first(&env, &dir, &address, &cwd.join(file), roles)).await?;
            }
            Box::pin(serve(&dir, insecure_plain)).await
        }
        Command::Cluster { command } => Box::pin(cluster(&env, command, cwd)).await,
        Command::Repo { command } => match command {
            RepoCommand::List {
                trashed: false,
                dir,
            } => {
                let (names, _) = admin::list(&env, &cwd.join(dir))
                    .await
                    .map_err(|error| error.to_string())?;
                for name in names {
                    println!("{name}");
                }
                Ok(())
            }
            command => Box::pin(life(&env, command, cwd)).await,
        },
        Command::Key {
            command: KeyCommand::Public { dir },
        } => {
            let key = tokens::public_key(&env, &cwd.join(dir))
                .await
                .map_err(|error| error.to_string())?;
            println!("{key}");
            Ok(())
        }
        Command::Token { command } => Box::pin(token(&env, command, cwd)).await,
        Command::User { command } => user(&env, command, cwd).await,
    }
}

/// Runs the command of tokens `command`, with relative paths from `cwd`: a minting or a
/// revocation.
async fn token(env: &RealEnv, command: TokenCommand, cwd: &Path) -> Result<(), String> {
    match command {
        TokenCommand::Mint {
            user,
            repos,
            ops,
            ttl,
            dir,
        } => {
            let dir = cwd.join(dir);
            let repos = Box::pin(tokens::by_id(env, &dir, &repos))
                .await
                .map_err(|error| error.to_string())?;
            let token = match (ops.as_slice(), repos.as_slice()) {
                ([tokens::Allows::Op(op)], [repo]) if *repo != Repos::Created => {
                    Box::pin(tokens::mint(env, &dir, &user, repo, *op, ttl)).await
                }
                (ops, repos) => {
                    Box::pin(tokens::mint_allowing(env, &dir, &user, ops, repos, ttl)).await
                }
            }
            .map_err(|error| error.to_string())?;
            let ids = token.ids().map_err(|error| error.to_string())?;
            println!("{}", token.as_str());
            if let Some(id) = ids.first() {
                eprintln!("id {id}: `urdd token revoke {id}` revokes the token");
            }
            Ok(())
        }
        TokenCommand::Revoke {
            ids,
            expires_in,
            dir,
        } => {
            let expires =
                expires_in.map_or(0, |ttl| users::seconds(env).saturating_add(ttl.as_secs()));
            let (revoked, done) = Box::pin(admin::revoke(env, &cwd.join(dir), &ids, expires))
                .await
                .map_err(|error| error.to_string())?;
            eprintln!(
                "revoked {revoked} token(s) not revoked before{}",
                match done {
                    Done::ByServer => ", through the server: every node refuses them",
                    Done::OnFolder => ", on the folder",
                }
            );
            Ok(())
        }
    }
}

/// Runs the command of repositories `command`, with relative paths from `cwd`: a making, a
/// rename, a delete, a restore, a purge, or the list of the trash.
async fn life(env: &RealEnv, command: RepoCommand, cwd: &Path) -> Result<(), String> {
    let said = |error: admin::CommandError| error.to_string();
    let (done, what) = match command {
        RepoCommand::Rename {
            name,
            new_name,
            dir,
        } => (
            admin::rename(env, &cwd.join(dir), &name, &new_name)
                .await
                .map_err(said)?,
            format!(
                "renamed the repository {name} {new_name}: {name} reaches it until another repository takes the name"
            ),
        ),
        RepoCommand::Delete { name, dir } => (
            admin::delete(env, &cwd.join(dir), &name)
                .await
                .map_err(said)?,
            format!(
                "deleted the repository {name} to the trash: `urdd repo restore {name}` gives it back"
            ),
        ),
        RepoCommand::Restore { name, dir } => (
            admin::restore(env, &cwd.join(dir), &name)
                .await
                .map_err(said)?,
            format!("restored the repository {name}"),
        ),
        RepoCommand::Purge { name, confirm, dir } => {
            if confirm != name {
                return Err(format!(
                    "--confirm {confirm} is not {name}: nothing was purged"
                ));
            }
            (
                admin::purge(env, &cwd.join(dir), &name)
                    .await
                    .map_err(said)?,
                format!("purged the repository {name}"),
            )
        }
        RepoCommand::List { dir, .. } => {
            let (trashed, _) = admin::list_trashed(env, &cwd.join(dir))
                .await
                .map_err(said)?;
            for repo in trashed {
                println!(
                    "{} {} deleted {} purged {}",
                    repo.name, repo.id, repo.deleted, repo.purged
                );
            }
            return Ok(());
        }
        RepoCommand::Create { name, dir } => (
            admin::create(env, &cwd.join(dir), &name)
                .await
                .map_err(said)?,
            format!("made the repository {name}"),
        ),
    };
    let by = match done {
        Done::ByServer => " (by the server)",
        Done::OnFolder => "",
    };
    println!("{what}{by}");
    Ok(())
}

/// Runs the command of users `command`, with relative paths from `cwd`.
async fn user(env: &RealEnv, command: UserCommand, cwd: &Path) -> Result<(), String> {
    let by = users::PROGRAM;
    let said = |error: users::UsersError| error.to_string();
    match command {
        UserCommand::Add { name, dir } => {
            users::add(env, &cwd.join(dir), &name, by)
                .await
                .map_err(said)?;
            println!("made the user {name}");
        }
        UserCommand::Show { name, dir } => {
            let named = users::UserName::new(&name).map_err(said)?;
            let found = users::read(env, &cwd.join(dir), &named)
                .await
                .map_err(said)?
                .ok_or_else(|| said(users::UsersError::NoUser(name)))?;
            print!("{}", users::shown(&found));
        }
        UserCommand::List { dir } => {
            for name in users::list(env, &cwd.join(dir)).await.map_err(said)? {
                println!("{name}");
            }
        }
        UserCommand::Grant {
            name,
            repo,
            op,
            dir,
        } => {
            users::grant(env, &cwd.join(dir), &name, &repo, op, by)
                .await
                .map_err(said)?;
            println!("granted {op} on {repo} to {name}");
        }
        UserCommand::Key {
            command:
                UserKeyCommand::Add {
                    name,
                    file,
                    scope,
                    max_op,
                    dir,
                },
        } => {
            let line = users::read_public_key(env, &cwd.join(file))
                .await
                .map_err(said)?;
            let scope = if scope.is_empty() {
                std::iter::once("*".to_owned()).collect()
            } else {
                scope.into_iter().collect()
            };
            let key = users::add_key(env, &cwd.join(dir), &name, &line, scope, max_op, by)
                .await
                .map_err(said)?;
            println!("added the key {} to {name}", key.line.key.fingerprint());
        }
        UserCommand::Key {
            command:
                UserKeyCommand::Remove {
                    name,
                    fingerprint,
                    dir,
                },
        } => {
            users::remove_key(env, &cwd.join(dir), &name, &fingerprint, by)
                .await
                .map_err(said)?;
            println!("removed the key {fingerprint} from {name}");
        }
    }
    Ok(())
}

/// Joins the data folder `dir` to the cluster at `address` with the token of `file`, with
/// `roles`, or all those of the token if none, unless it is in a cluster already, as a
/// restart with the same arguments finds it.
async fn join_first(
    env: &RealEnv,
    dir: &Path,
    address: &str,
    file: &Path,
    roles: urd_ca::Roles,
) -> Result<(), String> {
    let said = |error: urdd::cluster::ClusterError| error.to_string();
    match urdd::cluster::show(env, dir).await {
        Ok(member) => {
            tracing::info!(node = %member.node, "in a cluster already: --join is not needed");
            return Ok(());
        }
        Err(urdd::cluster::ClusterError::NoCluster { .. }) => {}
        Err(error) => return Err(said(error)),
    }
    let token = urdd::cluster::read_token_file(env, file)
        .await
        .map_err(said)?;
    let member = urdd::cluster::join(env, dir, address, &token, roles)
        .await
        .map_err(said)?;
    tracing::info!(
        node = %member.node,
        roles = %member.roles,
        fingerprint = %member.fingerprint,
        "joined the cluster"
    );
    Ok(())
}

/// Runs the command of the cluster `command`, with relative paths from `cwd`.
async fn cluster(env: &RealEnv, command: ClusterCommand, cwd: &Path) -> Result<(), String> {
    use urdd::cluster;
    let said = |error: cluster::ClusterError| error.to_string();
    match command {
        ClusterCommand::Init { roles, dir } => {
            let roles = roles.unwrap_or_else(urd_ca::Roles::all);
            let member = cluster::init(env, &cwd.join(dir), roles)
                .await
                .map_err(said)?;
            println!(
                "made a cluster: this folder is its node {} ({}), and holds its authority {}",
                member.node, member.roles, member.fingerprint
            );
        }
        ClusterCommand::JoinToken { roles, ttl, dir } => {
            let token = cluster::join_token(env, &cwd.join(dir), roles, ttl)
                .await
                .map_err(said)?;
            println!("{}", token.expose().as_str());
            eprintln!(
                "id {}: joins one node, with the roles {roles} at most, until {}",
                token.id(),
                cluster::shown(env.now() + ttl)
            );
        }
        ClusterCommand::Join {
            address,
            token_file,
            roles,
            dir,
        } => {
            let token = cluster::read_token_file(env, &cwd.join(token_file))
                .await
                .map_err(said)?;
            let asked = roles.unwrap_or(urd_ca::Roles::NONE);
            let member = cluster::join(env, &cwd.join(dir), &address, &token, asked)
                .await
                .map_err(said)?;
            println!(
                "joined the cluster {}: this folder is its node {} ({}), until {}",
                member.fingerprint,
                member.node,
                member.roles,
                cluster::shown(member.validity.not_after)
            );
        }
        ClusterCommand::RemoveNode { node, dir } => {
            let (revoked, done) = cluster::remove_node(env, &cwd.join(dir), node)
                .await
                .map_err(said)?;
            let by = match done {
                Done::ByServer => "by the server, at once",
                Done::OnFolder => "on the folder: a server reads it within seconds",
            };
            println!("removed the node {node} ({by}): revoked {revoked} certificates");
        }
        ClusterCommand::Hello { address, dir } => {
            let greeting = cluster::hello(env, &cwd.join(dir), &address)
                .await
                .map_err(said)?;
            println!(
                "node {} ({}) answered, and sees this node as {} ({}), certificate {}",
                greeting.node,
                greeting.roles,
                greeting.caller,
                greeting.caller_roles,
                greeting.caller_serial
            );
        }
        ClusterCommand::Show { dir } => {
            let member = cluster::show(env, &cwd.join(dir)).await.map_err(said)?;
            print!("{}", shown_member(&member));
        }
        ClusterCommand::Status { dir } => {
            let status = cluster::status(env, &cwd.join(dir)).await.map_err(said)?;
            print!("{}", shown_status(&status));
        }
    }
    Ok(())
}

/// The cluster `status` shows, one member or group per line.
fn shown_status(status: &urdd::pb::ClusterStatusResponse) -> String {
    use std::fmt::Write as _;
    let mut out = format!("epoch {}\n", status.epoch);
    for member in &status.members {
        let leaving = if member.leaving { " leaving" } else { "" };
        let address = if member.address.is_empty() {
            "-"
        } else {
            member.address.as_str()
        };
        let _ = writeln!(
            out,
            "member {} {address} {}{leaving}",
            member.node, member.roles
        );
    }
    for group in &status.groups {
        let name = if group.group == 0 {
            "directory".to_owned()
        } else {
            String::from_utf8_lossy(&group.repository).into_owned()
        };
        let leader = if group.leader.is_empty() {
            "none"
        } else {
            group.leader.as_str()
        };
        let lags: Vec<String> = group
            .lags
            .iter()
            .map(|lag| {
                if lag.known {
                    format!("{}:{}", lag.node, lag.entries)
                } else {
                    format!("{}:?", lag.node)
                }
            })
            .collect();
        let _ = writeln!(
            out,
            "group {} {name} leader {leader} voters [{}] learners [{}] lag [{}]",
            group.group,
            group.voters.join(" "),
            group.learners.join(" "),
            lags.join(" ")
        );
    }
    for held in &status.held {
        let _ = writeln!(
            out,
            "held {} {} by {}",
            held.repository, held.name, held.node
        );
    }
    out
}

/// What `member` is, one thing per line.
fn shown_member(member: &urdd::cluster::Member) -> String {
    let authority = if member.authority {
        "held here".to_owned()
    } else {
        format!("its node at {}", member.address)
    };
    format!(
        "node {}\nroles {}\nserial {}\nfrom {}\nuntil {}\nauthority {} ({})\n",
        member.node,
        member.roles,
        member.serial,
        urdd::cluster::shown(member.validity.not_before),
        urdd::cluster::shown(member.validity.not_after),
        member.fingerprint,
        authority
    )
}

/// `urdd serve`: serves the data folder `dir` until SIGTERM or Ctrl-C.
async fn serve(dir: &Path, insecure_plain: bool) -> Result<(), String> {
    // The program serves as its own worker of the syntax-tree merge of lands.
    let server = Server::open(RealEnv::new(), dir, Options { insecure_plain })
        .await
        .map_err(|error| error.to_string())?
        .with_syntax(None);
    // A descriptor for each connection served at once, before the first is taken.
    urdd::open_files::raise(server.config().limits.connections);
    // The workers kept ahead for lands, started before the server serves: a few
    // milliseconds; where none can start, the log says why, once.
    server.prepare_syntax();
    let (listen, admin) = (server.config().listen, server.config().admin);
    let cluster = match server.config().cluster.listen {
        Some(at) => Some(
            RealEnv::new()
                .with_listen_ip(at.ip())
                .net()
                .bind(at.port())
                .await
                .map_err(|error| format!("can't listen on {at}: {error}"))?,
        ),
        None => None,
    };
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
    // Set before the server serves: a SIGHUP that comes first would end the process.
    let reloads = reload_on_hangup(server.revocations());
    let outcome = server
        .run_with_cluster(listener, admin_listener, cluster, stop())
        .await
        .map_err(|error| error.to_string());
    if let Some(reloads) = reloads {
        reloads.abort();
    }
    outcome
}

/// Reads the revoked tokens again from the directory at each SIGHUP, as long as the server
/// runs: the handler is set at once, the reading done on a task of its own.
#[cfg(unix)]
fn reload_on_hangup(revocations: Revocations) -> Option<tokio::task::JoinHandle<()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut hangup = match signal(SignalKind::hangup()) {
        Ok(hangup) => hangup,
        Err(error) => {
            tracing::warn!("no handler of SIGHUP, revoked tokens are read at the start: {error}");
            return None;
        }
    };
    Some(tokio::spawn(async move {
        while hangup.recv().await.is_some() {
            match revocations.reload().await {
                Ok(len) => tracing::info!(
                    revoked = len,
                    "read the revoked tokens again from the directory: `urdd token revoke` \
                     revokes one"
                ),
                Err(error) => tracing::warn!(
                    "can't read the revoked tokens again, those before stay: {error}"
                ),
            }
        }
    }))
}

/// Without SIGHUP, revoked tokens are read at the start alone.
#[cfg(not(unix))]
fn reload_on_hangup(_: Revocations) -> Option<tokio::task::JoinHandle<()>> {
    None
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
