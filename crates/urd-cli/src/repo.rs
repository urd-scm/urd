//! A local repository, open: what `.urd` holds, how a command opens and closes it, and what
//! the failures of the layers below become.
//!
//! `.urd` holds three things:
//!
//! | Name | What it is |
//! |---|---|
//! | `config.toml` | the repository's configuration (see [`config`]) |
//! | `store/` | the stores of objects and metadata, the directory `urd-local` owns |
//! | `wc/` | the files of the working copy: `wc/stat-cache`, what each file looked like when last read; `wc/clock`, which a status writes to read the file system's clock; and `wc/lock`, the lock of the stat cache's save |
//!
//! **A repository is whole once the engine's state is made**: `urd init` makes it last,
//! after the directories and the stores. A `.urd` without it is `incomplete-repository` for
//! every command but `init`, which finishes it.
//!
//! **A command that writes runs alone; commands that only read run together.** Opening the
//! store takes its lock for the whole command: alone for `init` and `commit`, shared for the
//! others, so that any number of commands that only read run at once, and none while one
//! writes. A command waits up to [`LOCK_WAIT`] for the lock, then fails with `in-use`; one
//! that only reads and finds the store left by a crash waits up to as long again, to repair
//! it alone (see `urd-local`). A command closes the repository before it answers, so that
//! the lock is free when it does. A command that writes and waits holds the lock's
//! turnstile, `store/intent`, which every command passes before it takes the lock: commands
//! that only read and come after it wait behind it, so that they can't keep a commit out.
//!
//! **A command that only reads opens the store for reading** ([`open_reading`]): `status`,
//! `diff`, `log`, `show`, `cat` and `ls`, and `export` and `import verify` until they find
//! a changeset whose git tree was never derived, which they must store: then they open it
//! for writing, and ask again. Once the store was closed cleanly, such a command writes no
//! byte to it and syncs nothing; after a crash, it repairs the store first, as [`open`]
//! would. `init`, `commit` and `import git` open it for writing.
//!
//! **The stat cache is saved under its own lock**, `wc/lock`, taken alone and tried once,
//! never waited for ([`save_stat_cache`]): several statuses at once may each want to save
//! it, and its save goes through one file beside it. A status that finds the lock held
//! saves nothing and says nothing: the other is saving a cache just as good, and at worst
//! the next status reads a few files more. A commit saves it the same way.

use std::error::Error as StdError;
use std::path::{Path, PathBuf};
use std::time::Duration;

use urd_derive::Refusal as TreeRefusal;
use urd_engine::{
    ChangesetRefusal, Engine, Error as EngineError, MAX_LISTING, OpenError as EngineOpenError,
    RefRulesRefusal, Refusal, RegionAccess, RepoApi, Transport, TransportKind, Workspace,
    WorkspaceName,
};
use urd_env::{Env, Fs, LockKind};
use urd_local::{Local, OpenError as LocalOpenError, Options};
use urd_meta::MetaBackend;
use urd_rpc::RemoteClient;
use urd_store::RegionId;
use urd_types::Hash;
use urd_types::id::{ChangesetId, ConflictId, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_types::tree::Entry;
use urd_wc::{
    BaseEntry, BaseTree, ExcludeNothing, FileState, Options as WcOptions, StatCache, StatusError,
    Token,
};

use crate::api::Api;
use crate::checkout::{self, Follows};
use crate::config::{self, Remotes};
use crate::context::Context;
use crate::failure::{Details, Failure, io_kind};
use crate::git::IgnoreRules;
use crate::node::Route;
use crate::remote::Remote;
use crate::repository::Location;
use crate::tokens;
use crate::url::RepoUrl;

/// The directory of the stores, in `.urd`.
pub const STORE_DIR: &str = "store";

/// The directory of the working copy's own files, in `.urd`.
pub const WC_DIR: &str = "wc";

/// The stat cache, in [`WC_DIR`].
pub const STAT_CACHE_FILE: &str = "stat-cache";

/// The clock file, in [`WC_DIR`]: a status that reads files written just before writes it,
/// and reads back its time, the file system's clock (see `urd-wc`). With the stat cache and
/// the lock of its save, it is all of `.urd` that a status may write.
pub const CLOCK_FILE: &str = "clock";

/// The lock of the save of the stat cache, in [`WC_DIR`].
pub const STAT_CACHE_LOCK: &str = "lock";

/// How long a command waits for the lock of the store, when another command holds it.
pub const LOCK_WAIT: Duration = Duration::from_secs(5);

/// The options of the store: wait [`LOCK_WAIT`] for its lock.
pub(crate) fn store_options() -> Options {
    Options::default().with_lock_wait(LOCK_WAIT)
}

/// A repository, open: its place, its store, and the engine over it. The store's lock is
/// held until [`Repo::close`].
pub struct Repo<E: Env, M> {
    /// Where it is.
    pub location: Location,
    /// Its store.
    pub local: Local<E>,
    /// The engine over the store: the one door to the repository.
    pub engine: Engine<E, Local<E>, M>,
}

/// The directory of the store of the repository at `location`.
pub fn store_dir(location: &Location) -> PathBuf {
    location.dir.join(STORE_DIR)
}

/// The directory of the working copy's own files.
pub fn wc_dir(location: &Location) -> PathBuf {
    location.dir.join(WC_DIR)
}

/// Opens the repository at `location`: its store, waiting for the lock up to
/// [`LOCK_WAIT`], then the engine over it.
///
/// # Errors
///
/// `incomplete-repository` if its making did not finish; `in-use` if another command holds
/// the lock for the whole wait; `unknown-format` if a later version made it;
/// `damaged-repository` if a store is missing or does not open; `io` if the disk fails.
pub async fn open<E: Env>(
    env: &E,
    location: &Location,
) -> Result<Repo<E, impl MetaBackend + use<E>>, Failure> {
    let store = store_dir(location);
    let local = match Local::open(env.clone(), &store, store_options()).await {
        Ok(local) => local,
        Err(error) => return Err(open_failure(env, &error, location).await),
    };
    over(env, local, location).await
}

/// Opens the repository at `location` as [`open`] does, deferring durability to a barrier:
/// what the command writes answers once applied, and is durable only after
/// [`Local::barrier`] or the close (see `urd-local`). For `commit`, whose close is its
/// barrier, made before it answers.
///
/// # Errors
///
/// As [`open`].
pub async fn open_deferred<E: Env>(
    env: &E,
    location: &Location,
) -> Result<Repo<E, impl MetaBackend + use<E>>, Failure> {
    let store = store_dir(location);
    let local = match Local::open(env.clone(), &store, store_options().with_defer(true)).await {
        Ok(local) => local,
        Err(error) => return Err(open_failure(env, &error, location).await),
    };
    over(env, local, location).await
}

/// Opens the repository at `location` for reading only, for a command that writes nothing
/// to the store: after a clean close it writes no byte and syncs nothing, and after a crash
/// it repairs the store first (see `urd-local`). The lock is taken shared, with the other
/// commands that only read; to repair, alone.
///
/// # Errors
///
/// As [`open`].
pub async fn open_reading<E: Env>(
    env: &E,
    location: &Location,
) -> Result<Repo<E, impl MetaBackend + use<E>>, Failure> {
    let store = store_dir(location);
    let local = match Local::open_reading(env.clone(), &store, store_options()).await {
        Ok(local) => local,
        Err(error) => return Err(open_failure(env, &error, location).await),
    };
    over(env, local, location).await
}

/// The repository at `location` over its store `local`, open: the engine over it.
async fn over<E: Env>(
    env: &E,
    local: Local<E>,
    location: &Location,
) -> Result<Repo<E, impl MetaBackend + use<E>>, Failure> {
    let meta = local.meta().clone();
    match Engine::open(env.clone(), local.clone(), meta).await {
        Ok(engine) => Ok(Repo {
            location: location.clone(),
            local,
            engine,
        }),
        Err(error) => {
            // The failure to report is the first one.
            let _ = local.close().await;
            Err(engine_open_failure(&error, location))
        }
    }
}

impl<E: Env, M> Repo<E, M> {
    /// Closes the store, and frees its lock. A failure to close is a warning in `context`:
    /// what the command wrote was durable before it returned.
    pub async fn close(self, context: &mut Context<E>) {
        close_local(&self.local, &self.location, context).await;
    }
}

/// Closes the store `local` of the repository at `location`, and frees its lock. A failure
/// to close is a warning: what the command wrote was durable before it returned.
pub(crate) async fn close_local<E: Env>(
    local: &Local<E>,
    location: &Location,
    context: &mut Context<E>,
) {
    if let Err(error) = local.close().await {
        context.warn(format!(
            "can't close the store {}: {error}",
            store_dir(location).display()
        ));
    }
}

/// How a command opens the store of a repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// For reading only ([`open_reading`]).
    Reading,
    /// For writing, durability deferred to the close ([`open_deferred`]).
    Deferred,
    /// For writing ([`open`]).
    Writing,
}

/// The store of the repository at `location`, opened as `access` says.
///
/// # Errors
///
/// As [`open`], but for the engine's state, which this does not read.
pub async fn open_store<E: Env>(
    env: &E,
    location: &Location,
    access: Access,
) -> Result<Local<E>, Failure> {
    let store = store_dir(location);
    let opened = match access {
        Access::Reading => Local::open_reading(env.clone(), &store, store_options()).await,
        Access::Deferred => {
            Local::open(env.clone(), &store, store_options().with_defer(true)).await
        }
        Access::Writing => Local::open(env.clone(), &store, store_options()).await,
    };
    match opened {
        Ok(local) => Ok(local),
        Err(error) => Err(open_failure(env, &error, location).await),
    }
}

/// The interface a command reaches a repository through: the engine over its store, or its
/// server, with the store as a cache.
pub type RepoOf<E, M> = Api<Engine<E, Local<E>, M>, Remote<E>>;

/// A repository, open, local or on a server: its place, its store, and the interface to it.
/// The store's lock is held until [`Opened::close`] or [`Opened::finish`].
pub struct Opened<E: Env, M> {
    /// Where it is.
    pub location: Location,
    /// Its store: the repository, or the cache of a repository on a server.
    pub local: Local<E>,
    /// The interface to it.
    pub engine: RepoOf<E, M>,
    /// How the store was opened.
    access: Access,
    /// The environment.
    env: E,
}

/// Opens the repository at `location` as `access` says: the engine over its store if it is
/// local; if its configuration names a server (`server.remote`), the client of that server,
/// with the token kept for it, the checkout of the working copy, and the store as a cache.
/// Nothing is sent to the server until a call needs it.
///
/// # Errors
///
/// The errors of [`open`]; `invalid-config` if the repository's configuration is not
/// valid; `invalid-url` if the server's URL can't be reached; `damaged-repository` if a
/// remote repository has no checkout.
pub async fn open_api<E: Env>(
    context: &mut Context<E>,
    location: &Location,
    access: Access,
) -> Result<Opened<E, impl MetaBackend + use<E>>, Failure> {
    let env = context.env().clone();
    let remotes = config::remotes(&env, &location.dir.join(config::FILE_NAME)).await?;
    let local = open_store(&env, location, access).await?;
    let meta = local.meta().clone();
    let engine = match &remotes.server {
        None => match local_api(context, location, &local, meta).await {
            Ok(engine) => Ok(engine),
            Err(failure) => Err(failure),
        },
        Some(server) => connect(context, location, &remotes, server, local.clone())
            .await
            .map(|remote| remote_api(remote, &meta)),
    };
    match engine {
        Ok(engine) => Ok(Opened {
            location: location.clone(),
            local,
            engine,
            access,
            env,
        }),
        Err(failure) => {
            // The failure to report is the first one.
            let _ = local.close().await;
            Err(failure)
        }
    }
}

/// The interface of the local repository at `location`, over its store `local`: the engine,
/// acting for the configured user if there is one, and the workspace its working copy
/// follows.
async fn local_api<E: Env, M: MetaBackend>(
    context: &mut Context<E>,
    location: &Location,
    local: &Local<E>,
    meta: M,
) -> Result<RepoOf<E, M>, Failure> {
    let env = context.env().clone();
    let followed = checkout::followed(&env, location).await?;
    let engine = Engine::open(env, local.clone(), meta)
        .await
        .map_err(|error| engine_open_failure(&error, location))?;
    // Who makes and moves its workspaces, if the configuration says: a command that reads
    // needs no one.
    let engine = match context.identity().await {
        Ok(person) => engine.acting_for(person.name),
        Err(_) => engine,
    };
    Ok(Api::Local(engine, followed))
}

/// `remote` as the interface of a repository whose local engine would be over a store
/// whose metadata is of the type of `_meta`.
fn remote_api<E: Env, M>(remote: Remote<E>, _meta: &M) -> RepoOf<E, M> {
    Api::Remote(remote)
}

/// The client of the server `server` of the repository at `location`, whose remotes are
/// `remotes`, with `cache` as its cache.
///
/// # Errors
///
/// `invalid-url` if the server's URL can't be reached; the errors of reading the token and
/// the checkout.
pub async fn connect<E: Env>(
    context: &Context<E>,
    location: &Location,
    remotes: &Remotes,
    server: &str,
    cache: Local<E>,
) -> Result<Remote<E>, Failure> {
    let env = context.env();
    let text = remotes.remotes.get(server).map_or("", String::as_str);
    let url = RepoUrl::parse(text)?;
    let clients = clients(context, &url).await?;
    let checkout = checkout::read(env, location).await?.ok_or_else(|| {
        let path = checkout::file(location);
        Failure::new(
            format!(
                "the repository works through {url}, and its working copy has no checkout, {}",
                path.display()
            ),
            Some("clone the repository again".to_owned()),
            Details::DamagedRepository { path },
        )
    })?;
    let regions = crate::access::read(env, location).await?;
    let clients = in_followed(clients, &checkout.follows);
    let remote = Remote::new(
        env.clone(),
        location.clone(),
        (server, url.to_string()),
        clients,
        cache,
        checkout,
    );
    remote.hold_regions(regions);
    Ok(remote)
}

/// `clients`, the client of a repository and the way to it through the daemon, their calls
/// made in the workspace a working copy `follows`, if it follows one: so that the server
/// keeps what a command writes in the workspace's bubble, and reads there first. The daemon
/// passes the workspace on.
pub fn in_followed(
    (client, route): (RemoteClient, Option<Route>),
    follows: &Follows,
) -> (RemoteClient, Option<Route>) {
    match follows {
        Follows::Workspace(name) => (
            client.in_workspace(name),
            route.map(|route| Route::new(route.client.in_workspace(name))),
        ),
        Follows::Ref(_) => (client, route),
    }
}

/// The client of the repository at `url`, with the token the user keeps for its server, if
/// any, for a call in `context`.
///
/// # Errors
///
/// `invalid-url` if the URL may not be reached; the errors of reading the token.
pub async fn client<E: Env>(context: &Context<E>, url: &RepoUrl) -> Result<RemoteClient, Failure> {
    Ok(with_token(context, url).await?.0)
}

/// The client of the repository at `url`, as [`client`] gives it, and the way to it through
/// the daemon of the machine with the same token, if one runs: for a command that reads the
/// repository ([`crate::node`]).
///
/// # Errors
///
/// As [`client`].
pub async fn clients<E: Env>(
    context: &Context<E>,
    url: &RepoUrl,
) -> Result<(RemoteClient, Option<Route>), Failure> {
    let (client, token) = with_token(context, url).await?;
    let route = crate::node::route(context, url, token.as_ref()).await;
    Ok((client, route))
}

/// The client of the repository at `url`, with the token the user keeps for its server, and
/// that token: a new one if the token of a sign-in with an SSH key was about to expire and
/// the key signs again asking nothing of anyone (see [`crate::commands::login`]).
pub(crate) async fn with_token<E: Env>(
    context: &Context<E>,
    url: &RepoUrl,
) -> Result<(RemoteClient, Option<urd_auth::Token>), Failure> {
    let env = context.env();
    url.check_reachable(context.vars())?;
    let file = tokens::file(context.vars(), context.cwd());
    let renewed = match &file {
        Some(file) if tokens::from_var(context.vars())?.is_none() => {
            Box::pin(crate::commands::login::renew(context, url, file)).await
        }
        _ => None,
    };
    let token = match renewed {
        Some(token) => Some(token),
        None => tokens::token(env, context.vars(), file.as_deref(), url).await?,
    };
    let client = RemoteClient::new(env, &url.to_string())
        .map_err(|error| crate::url::invalid_url(&url.to_string(), &error.to_string()))?;
    let client = match &token {
        Some(token) => client.with_token(token),
        None => client,
    };
    Ok((client, token))
}

impl<E: Env, M> Opened<E, M> {
    /// What its working copy follows: a workspace of a local repository; the workspace or
    /// the ref its checkout names, for a repository on a server.
    pub fn follows(&self) -> Follows {
        match &self.engine {
            Api::Local(_, followed) => Follows::Workspace(followed.clone()),
            Api::Remote(remote) => remote.checkout().follows,
        }
    }

    /// The repository on a server it is, if it is one.
    pub fn remote(&self) -> Option<&Remote<E>> {
        match &self.engine {
            Api::Local(..) => None,
            Api::Remote(remote) => Some(remote),
        }
    }

    /// Closes the store, and frees its lock, as [`Repo::close`] does; for a repository on a
    /// server, writes to the cache first what the command fetched, and gives the warnings
    /// of its calls.
    pub async fn close(self, context: &mut Context<E>) {
        let location = self.location.clone();
        let (closed, warnings) = self.finish().await;
        for warning in warnings {
            context.warn(warning);
        }
        if let Err(error) = closed {
            context.warn(format!(
                "can't close the store {}: {error}",
                store_dir(&location).display()
            ));
        }
    }

    /// Closes the store as [`close`](Self::close) does, and gives the outcome of the close
    /// with the warnings, for a command whose close is its barrier.
    pub async fn finish(self) -> (Result<(), urd_store::StoreError>, Vec<String>) {
        let Api::Remote(remote) = &self.engine else {
            return (self.local.close().await, Vec::new());
        };
        let mut warnings = remote.take_notes();
        let fetched = remote.take_fetched();
        if self.access != Access::Reading {
            let written = fetched.write(&self.local).await;
            if let Err(error) = written {
                warnings.push(cache_warning(&self.location, &error));
            }
            return (self.local.close().await, warnings);
        }
        let closed = self.local.close().await;
        if closed.is_ok() && !fetched.is_empty() {
            // The store was open for reading: it is opened again to write, briefly, if no
            // other command holds it.
            let options = Options::default().with_lock_wait(CACHE_LOCK_WAIT);
            let store = store_dir(&self.location);
            if let Ok(local) = Local::open(self.env.clone(), &store, options).await {
                let written = fetched.write(&local).await;
                let closed = local.close().await;
                if let Err(error) = written.and(closed) {
                    warnings.push(cache_warning(&self.location, &error));
                }
            }
        }
        (closed, warnings)
    }
}

/// How long a command that only read waits for the lock of the store, to write to the
/// cache what it fetched: briefly, as another command holds it, and the cache can wait.
pub const CACHE_LOCK_WAIT: Duration = Duration::from_millis(200);

/// The warning of a cache that could not keep what a command fetched.
fn cache_warning(location: &Location, error: &urd_store::StoreError) -> String {
    format!(
        "can't keep what was fetched in the cache {}: {error}: the next command fetches it again",
        store_dir(location).display()
    )
}

/// A status of the working copy, and the workspace it was taken against.
#[derive(Clone, Debug)]
pub struct Scanned {
    /// The workspace `default` as it was read before the status: its head is the base. A
    /// workspace not made yet is at version 0, with no head.
    pub workspace: Workspace,
    /// What the status found.
    pub status: urd_wc::Status,
    /// The regions it went by ([`RepoApi::region_access`]): the folders of those the user
    /// doesn't read were left out of the base, and nothing of them is said removed.
    pub access: RegionAccess,
    /// The conflicts the working copy shows, whose files the status took for the head's
    /// (see [`conflicts`](crate::conflicts)).
    pub conflicts: crate::conflicts::Record,
}

impl Scanned {
    /// The changes of the status that a move of the files would overwrite: all of them but
    /// those in a folder the user doesn't read, which no move writes.
    pub fn in_the_way(&self) -> impl Iterator<Item = &urd_wc::Change> {
        self.status
            .changes
            .iter()
            .filter(|change| self.access.unread(change.path()).is_none())
    }
}

/// Reads the workspace `default` through `api`, and compares the working copy at
/// `location` with the tree of its head: what `urd status` does, and the first step of
/// `urd commit`. The stat cache is loaded first, and saved after if the status gained
/// something by it ([`StatCache::worth_saving`]: not for files that have not settled, which
/// the next status reads again anyway, unless the file system's clock, taken from
/// [`CLOCK_FILE`], vouches for them), under its lock, tried once ([`save_stat_cache`]):
/// a save that fails is a warning, pushed to `warnings`, as the next status only reads more
/// files for it. The cache records which directories are level with the head, so that the
/// next status lists nothing of the head's tree there. The status follows `rules`: with
/// git's, it reads git's files outside the tree first ([`IgnoreRules::options`]); where the
/// system makes no links, a file where the head has a link is that link. The folders of the
/// regions the user doesn't read are left out of the head's tree ([`Hiding`]).
///
/// # Errors
///
/// `io` if the cache or the working copy can't be read, or if a store fails;
/// `damaged-repository` if the engine finds the repository damaged; `invalid-config` if
/// one of git's files can't be applied.
pub async fn scan<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    location: &Location,
    rules: &IgnoreRules,
    warnings: &mut Vec<String>,
) -> Result<Scanned, Failure> {
    let workspace = api
        .workspace(&WorkspaceName::default_workspace())
        .await
        .map_err(|error| engine_failure(&error, location))?
        .unwrap_or(Workspace {
            head: None,
            version: 0,
        });
    let access = api
        .region_access()
        .await
        .map_err(|error| engine_failure(&error, location))?;
    let conflicts = crate::conflicts::read(env, location).await?;
    let base = Base {
        base: workspace.head,
        head: true,
    };
    let status = scan_base(
        env,
        api,
        location,
        (base, &conflicts, &access),
        rules,
        warnings,
    )
    .await?;
    Ok(Scanned {
        workspace,
        status,
        access,
        conflicts,
    })
}

/// Compares the working copy at `location` with the tree of `base` (the tree of no file if
/// `None`), read through `api`: the status of [`scan`] against another changeset. The stat
/// cache is loaded and saved as [`scan`] does; it records what it found of the base only if
/// the base is the head of the workspace `default`, so that a status against another
/// changeset does not undo what it recorded of the head.
///
/// # Errors
///
/// As [`scan`].
pub async fn scan_against<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    location: &Location,
    base: Option<ChangesetId>,
    rules: &IgnoreRules,
    warnings: &mut Vec<String>,
) -> Result<urd_wc::Status, Failure> {
    let head = api
        .workspace(&WorkspaceName::default_workspace())
        .await
        .map_err(|error| engine_failure(&error, location))?
        .and_then(|workspace| workspace.head);
    let access = api
        .region_access()
        .await
        .map_err(|error| engine_failure(&error, location))?;
    // Against the head, the files of its conflicts are those the working copy wrote.
    let conflicts = if base == head {
        crate::conflicts::read(env, location).await?
    } else {
        crate::conflicts::Record::default()
    };
    let base = Base {
        base,
        head: base == head,
    };
    scan_base(
        env,
        api,
        location,
        (base, &conflicts, &access),
        rules,
        warnings,
    )
    .await
}

/// The changeset a status compares the working copy with: `None` for the tree of no file;
/// and whether it is the head.
#[derive(Clone, Copy, Debug)]
struct Base {
    base: Option<ChangesetId>,
    head: bool,
}

/// The status of [`scan_against`] against `base`, the folders of the regions `access` says
/// the user doesn't read left out; against the head, the files of the conflicts the
/// working copy wrote, `conflicts`, taken for the head's.
async fn scan_base<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    location: &Location,
    (base, conflicts, access): (Base, &crate::conflicts::Record, &RegionAccess),
    rules: &IgnoreRules,
    warnings: &mut Vec<String>,
) -> Result<urd_wc::Status, Failure> {
    let Base { base, head } = base;
    let path = stat_cache(location);
    let mut cache = StatCache::load(env, &path)
        .await
        .map_err(|error| Failure::io("can't read", Some(&path), &error))?;
    let mut tree = ApiBase::new(api, base);
    tree.conflicts = conflicts.clone();
    let base = Hiding::new(tree, access);
    let options = WcOptions::default().with_clock_file(&wc_dir(location).join(CLOCK_FILE));
    let options = rules.options(env, &location.top, options, warnings).await?;
    let options = if head {
        options.against_head()
    } else {
        options
    };
    let status = urd_wc::status(
        env,
        &location.top,
        &base,
        &ExcludeNothing,
        &mut cache,
        &options,
    )
    .await
    .map_err(|error| match error {
        StatusError::Io { path, error } => Failure::io("can't read", Some(&path), &error),
        StatusError::Base(error) => engine_failure(&error, location),
    })?;
    if cache.worth_saving() {
        save_stat_cache(env, location, &cache, warnings).await;
    }
    Ok(status)
}

/// The file of the stat cache of the working copy at `location`.
pub fn stat_cache(location: &Location) -> PathBuf {
    wc_dir(location).join(STAT_CACHE_FILE)
}

/// The lock of the save of the stat cache of the working copy at `location`.
pub fn stat_cache_lock(location: &Location) -> PathBuf {
    wc_dir(location).join(STAT_CACHE_LOCK)
}

/// Saves `cache` as the stat cache of the working copy at `location`, under the cache's
/// lock, taken alone and tried once. If another command holds it, it saves nothing and says
/// nothing: the other saves a cache just as good. A save that fails is a warning, pushed to
/// `warnings`, as the next status only reads more files for it.
pub async fn save_stat_cache<E: Env>(
    env: &E,
    location: &Location,
    cache: &StatCache,
    warnings: &mut Vec<String>,
) {
    let path = stat_cache(location);
    let lock = stat_cache_lock(location);
    let (fs, at) = (env.fs().clone(), lock.clone());
    let failed = match env
        .blocking(move || fs.try_lock(&at, LockKind::Exclusive))
        .await
    {
        Ok(Some(held)) => {
            let saved = cache.save(env, &path).await;
            drop(held);
            saved.err().map(|error| error.to_string())
        }
        // Another command is saving it.
        Ok(None) => None,
        Err(error) => Some(format!("can't take its lock {}: {error}", lock.display())),
    };
    if let Some(error) = failed {
        warnings.push(format!(
            "can't save the stat cache {}: {error}: the next status reads the files again",
            path.display()
        ));
    }
}

/// The tree of a changeset, read through the engine's interface one directory at a time:
/// the base of a status. Its token for a directory is the id of the stored directory: the
/// same id, the same entries to any depth. The top is listed by its changeset, and every
/// other directory by the id that the listing of its parent gave, which the status gives
/// back with it ([`RepoApi::list_tree`]), so that each node of the tree is read once, never
/// the tree again from its top; a directory whose id it is not given is listed by its path.
/// Each is listed when the status asks for it, page after page. The token of the top is
/// asked for alone ([`RepoApi::root_tree`]), which reads no node: where the cache found the
/// working copy level with a directory, nothing of it is listed.
#[derive(Debug)]
pub struct ApiBase<'a, A> {
    /// The interface.
    pub api: &'a A,
    /// The changeset whose tree it is: `None` for the empty tree.
    pub head: Option<ChangesetId>,
    /// The conflicts the working copy wrote: a conflict of the tree recorded there lists as
    /// the files written for it, one unrecorded not at all.
    pub conflicts: crate::conflicts::Record,
}

impl<'a, A> ApiBase<'a, A> {
    /// The tree of `head` (the empty tree if `None`), read through `api`, with no conflict
    /// recorded.
    pub fn new(api: &'a A, head: Option<ChangesetId>) -> Self {
        Self {
            api,
            head,
            conflicts: crate::conflicts::Record::default(),
        }
    }

    /// The entries the working copy wrote for the conflict `id` named `name` in the
    /// directory `dir`, if it recorded that conflict there.
    fn written(
        &self,
        dir: Option<&RepoPath>,
        name: &Name,
        id: ConflictId,
    ) -> Vec<(Name, BaseEntry)> {
        let path = match dir {
            Some(dir) => dir.join(name),
            None => RepoPath::new(name.as_str()),
        };
        let Some(shown) = path
            .ok()
            .and_then(|path| Some((self.conflicts.held.get(&path)?, path)))
            .filter(|(shown, _)| shown.conflict == id)
        else {
            return Vec::new();
        };
        let (shown, path) = shown;
        shown
            .form
            .files(&path)
            .into_iter()
            .filter_map(|(written, file)| {
                let name = Name::new(written.as_str().rsplit('/').next()?).ok()?;
                let state = FileState {
                    content: file.content,
                    size: file.size,
                    kind: file.kind,
                };
                Some((name, BaseEntry::File(state)))
            })
            .collect()
    }
}

impl<A: RepoApi> BaseTree for ApiBase<'_, A> {
    type Error = EngineError;

    async fn list(
        &self,
        dir: Option<&RepoPath>,
        token: Option<&Token>,
    ) -> Result<Vec<(Name, BaseEntry)>, EngineError> {
        let Some(head) = self.head else {
            return Ok(Vec::new());
        };
        // The top by its changeset; below, by the id its parent's listing gave.
        let tree = dir
            .and(token)
            .map(|token| TreeId::from_hash(Hash::from_bytes(token.to_bytes())));
        let mut entries: Vec<(Name, BaseEntry)> = Vec::new();
        // The files written for conflicts, whose names may sort anywhere.
        let mut written: Vec<(Name, BaseEntry)> = Vec::new();
        let mut last: Option<Name> = None;
        loop {
            let listing = match tree {
                Some(tree) => self.api.list_tree(tree, last.as_ref(), MAX_LISTING).await?,
                None => {
                    self.api
                        .list_dir(head, dir, last.as_ref(), MAX_LISTING)
                        .await?
                }
            };
            // A page that is empty can't say where the next one starts.
            let more = listing.more && !listing.entries.is_empty();
            last = listing
                .entries
                .last()
                .map(|(name, _)| name.clone())
                .or(last);
            for (name, entry) in listing.entries {
                match entry {
                    Entry::Conflict { conflict } => {
                        written.extend(self.written(dir, &name, conflict));
                    }
                    entry => entries.extend(base_entry(entry).map(|entry| (name, entry))),
                }
            }
            if !more {
                break;
            }
        }
        if !written.is_empty() {
            // A name the tree holds is its own.
            written.retain(|(name, _)| {
                entries
                    .binary_search_by(|(other, _)| other.cmp(name))
                    .is_err()
            });
            entries.extend(written);
            entries.sort_by(|(a, _), (b, _)| a.cmp(b));
        }
        Ok(entries)
    }

    async fn root_token(&self) -> Result<Option<Token>, EngineError> {
        let Some(head) = self.head else {
            return Ok(None);
        };
        let tree = self.api.root_tree(head).await?;
        Ok(Some(Token::from_bytes(*tree.hash().as_bytes())))
    }
}

/// A base that leaves out the folders of the regions the user doesn't read, with every
/// folder inside them: the base of the status of a working copy that leaves them out. The
/// directories above them are listed by their paths and given no token, as what they list
/// is not all their stored directories hold; every other directory is listed as the base it
/// wraps lists it. With no folder to leave out, it is that base.
#[derive(Debug)]
pub struct Hiding<B> {
    /// The base it wraps.
    pub inner: B,
    /// The folders left out.
    pub hidden: Vec<RepoPath>,
}

impl<B> Hiding<B> {
    /// `inner`, without the folders of the regions `access` says the user doesn't read.
    pub fn new(inner: B, access: &RegionAccess) -> Self {
        let hidden = access
            .hidden()
            .into_iter()
            .map(|region| region.folder.clone())
            .collect();
        Self { inner, hidden }
    }

    /// Whether `path` is a folder left out, or inside one.
    fn left_out(&self, path: &RepoPath) -> bool {
        self.hidden
            .iter()
            .any(|folder| folder == path || folder.is_ancestor_of(path))
    }

    /// Whether the directory at `dir` (`None`: the top) holds a folder left out, to any
    /// depth.
    fn above(&self, dir: Option<&RepoPath>) -> bool {
        match dir {
            None => !self.hidden.is_empty(),
            Some(dir) => self.hidden.iter().any(|folder| dir.is_ancestor_of(folder)),
        }
    }
}

impl<B: BaseTree> BaseTree for Hiding<B> {
    type Error = B::Error;

    async fn list(
        &self,
        dir: Option<&RepoPath>,
        token: Option<&Token>,
    ) -> Result<Vec<(Name, BaseEntry)>, B::Error> {
        if self.hidden.is_empty() {
            return self.inner.list(dir, token).await;
        }
        if dir.is_some_and(|dir| self.left_out(dir)) {
            return Ok(Vec::new());
        }
        if !self.above(dir) {
            return self.inner.list(dir, token).await;
        }
        let mut entries = self.inner.list(dir, None).await?;
        entries.retain_mut(|(name, entry)| {
            let path = match dir {
                Some(dir) => dir.join(name),
                None => RepoPath::new(name.as_str()),
            };
            let Ok(path) = path else {
                return true;
            };
            if self.hidden.contains(&path) {
                return false;
            }
            if let BaseEntry::Dir(token) = entry
                && self.above(Some(&path))
            {
                *token = None;
            }
            true
        });
        Ok(entries)
    }

    async fn root_token(&self) -> Result<Option<Token>, B::Error> {
        if self.hidden.is_empty() {
            self.inner.root_token().await
        } else {
            Ok(None)
        }
    }
}

/// The entry of a base for the entry `entry` of a tree: a directory has the id of the
/// stored directory as its token. `None` for a conflict, which a working copy doesn't show.
fn base_entry(entry: Entry) -> Option<BaseEntry> {
    Some(match entry {
        Entry::File {
            content,
            size,
            kind,
        } => BaseEntry::File(FileState {
            content,
            size,
            kind,
        }),
        Entry::Dir { tree, .. } => BaseEntry::Dir(Some(Token::from_bytes(*tree.hash().as_bytes()))),
        Entry::Conflict { .. } => return None,
    })
}

/// What a failure of a call of the engine on the repository at `location` is, but a lost
/// race, which only a creation meets and handles: `io` if a store failed, `denied` for a
/// write of a workspace of another, or a read or a write of a region by one who is not of
/// its people (a changeset included), `rejected` if the engine refused the call otherwise,
/// the failures of [`transport_failure`] for a call to a server that failed on the way,
/// `damaged-repository` otherwise.
pub(crate) fn engine_failure(error: &EngineError, location: &Location) -> Failure {
    match error {
        EngineError::Failed(_) => Failure::system(
            format!("the repository's store failed: {error}"),
            &store_dir(location),
            error,
        ),
        EngineError::Refused(Refusal::NotOwner { name, owner }) => {
            not_owner(name, owner.as_deref())
        }
        EngineError::Refused(Refusal::WorkspaceDropped {
            name: Some(name),
            removed,
        }) => crate::commands::ws::workspace_dropped(name, *removed),
        EngineError::Refused(
            refusal @ (Refusal::NotReader { region } | Refusal::NotWriter { region }),
        ) => not_of_region(region, refusal),
        EngineError::Refused(refusal @ Refusal::Changeset { why, .. }) => match why.as_ref() {
            ChangesetRefusal::NotWriter { region, .. } => not_of_region(region, refusal),
            _ => rejected(refusal),
        },
        EngineError::Refused(Refusal::ChangedDuringCall) => changed_during_call(),
        EngineError::Refused(refusal) => rejected(refusal),
        EngineError::Transport(transport) => transport_failure(transport),
        _ => damaged(error, store_dir(location)),
    }
}

/// The failure of a write of the workspace `name`, whose owner is `owner`, by another:
/// `denied`, naming the owner.
fn not_owner(name: &WorkspaceName, owner: Option<&str>) -> Failure {
    let message = match owner {
        Some(user) => format!(
            "the workspace {name} is {user}'s: only its owner writes it, or a token that \
             administers the repository"
        ),
        None => format!(
            "the workspace {name} is another's: only its owner writes it, or a token that \
             administers the repository"
        ),
    };
    Failure::new(
        message,
        Some(format!(
            "make a workspace of your own, as with `urd ws new NAME --from {name}`, and switch \
             to it"
        )),
        Details::Denied {
            detail: format!("not the owner of {name}"),
        },
    )
}

/// The failure of a call under which the repository changed each time it was tried:
/// `changed-during-call`, which a run again goes through.
fn changed_during_call() -> Failure {
    Failure::new(
        "the repository changed while the call ran, each time it was tried: nothing was written",
        Some("run the command again".to_owned()),
        Details::ChangedDuringCall {},
    )
}

/// The failure of a read or a write of the region `region` by a user who is not of its
/// people, as `refusal` says: `denied`, naming it.
pub(crate) fn not_of_region(region: &RegionId, refusal: &Refusal) -> Failure {
    Failure::new(
        refusal.to_string(),
        Some(format!(
            "`urd region show {region}` names its people: an admin of the repository adds \
             users to them"
        )),
        Details::Denied {
            detail: format!("not of the people of the region {region}"),
        },
    )
}

/// What a call to a server that failed on the way, as `transport` says, is: `unreachable`
/// if the server could not be reached or did not answer, `unauthenticated` and `denied`
/// for a token it refused, `server-failed` otherwise.
pub(crate) fn transport_failure(transport: &Transport) -> Failure {
    let detail = transport.detail.clone();
    let (message, hint, details) = match transport.kind {
        TransportKind::Unreachable | TransportKind::Broken | TransportKind::TimedOut => {
            let kind = match transport.kind {
                TransportKind::Unreachable => "unreachable",
                TransportKind::Broken => "broken",
                _ => "timed-out",
            };
            (
                format!("can't reach the server: {detail}"),
                "check the server and the network, then run the command again: what the cache \
                 holds is read without the server",
                Details::Unreachable { kind, detail },
            )
        }
        TransportKind::Unauthenticated => (
            format!("the server wants a token it takes: {detail}"),
            "sign in to the server with `urd login REMOTE`, or keep a token with `urd login \
             REMOTE --token`, the token on standard input",
            Details::Unauthenticated { detail },
        ),
        TransportKind::Denied => (
            format!("the server denied the call: {detail}"),
            "the token does not allow it: ask the server's admin for the right, then sign in \
             again with `urd login REMOTE`",
            Details::Denied { detail },
        ),
        TransportKind::NoRepository => (
            format!("the server has no such repository, or none the token reads: {detail}"),
            "check the remote's URL with `urd remote list`; a repository the token does not \
             read is answered as one that is not there: sign in as a user who reads it with \
             `urd login REMOTE`",
            Details::ServerFailed {
                kind: "no-repository",
                detail,
            },
        ),
        TransportKind::Rejected => (
            format!("the server refused the call: {detail}"),
            "the server's admin can tell why",
            Details::ServerFailed {
                kind: "rejected",
                detail,
            },
        ),
        _ => (
            format!("the server's answer does not read: {detail}"),
            "is it a server of repositories, of this version of urd?",
            Details::ServerFailed {
                kind: "malformed",
                detail,
            },
        ),
    };
    Failure::new(message, Some(hint.to_owned()), details)
}

/// Whether `error`, or one of its causes, is a store's refusal to write in a repository
/// opened for reading only: a command that reads found a derived value that was never
/// stored, which it must store to answer (git's tree of a changeset made in Urd, for one).
/// Such a command opens the repository for writing, and asks again.
pub(crate) fn refused_read_only(error: &(dyn StdError + 'static)) -> bool {
    let mut next = Some(error);
    while let Some(error) = next {
        if matches!(
            error.downcast_ref::<urd_local::CallError>(),
            Some(urd_local::CallError::ReadOnly)
        ) || matches!(
            error.downcast_ref::<urd_meta::MetaError>(),
            Some(urd_meta::MetaError::ReadOnly)
        ) {
            return true;
        }
        next = error.source();
    }
    false
}

/// The hint of a failure that urd itself caused: a commit sends nothing that a repository
/// refuses.
pub(crate) const FAULT_HINT: &str =
    "this is a fault of urd: the working copy and the repository are as they were";

/// The failure of a call that the engine refused: `rejected`, with the rule broken as a
/// word, and the changeset and the path at fault when the refusal names them.
pub(crate) fn rejected(refusal: &Refusal) -> Failure {
    let (reason, changeset, path) = match refusal {
        Refusal::TooManyItems { .. } => ("too-many-items", None, None),
        Refusal::TooManyBytes { .. } => ("too-many-bytes", None, None),
        Refusal::NotAChangeList { .. } => ("not-a-change-list", None, None),
        Refusal::EmptyBatch => ("empty-batch", None, None),
        Refusal::Changeset { id, why, .. } => {
            let (reason, path) = changeset_refusal(why);
            (
                reason,
                Some(id.to_string()),
                path.map(|path| path.as_str().to_owned()),
            )
        }
        Refusal::Land(why) => {
            let (reason, changeset, path) = land_refusal(why);
            (
                reason,
                changeset.map(|id| id.to_string()),
                path.map(|path| path.as_str().to_owned()),
            )
        }
        Refusal::RefRules(why) => (ref_rules_refusal(why), None, None),
        Refusal::Amend(why) => {
            let (reason, changeset) = amend_refusal(why);
            (reason, changeset.map(|id| id.to_string()), None)
        }
        // A refusal of a later engine.
        _ => ("other", None, None),
    };
    if let Refusal::RefRules(why) = refusal {
        let hint = match why {
            RefRulesRefusal::LandsOnly { name } => format!(
                "`urd land` moves it, checking its rules; or an admin turns them off with `urd \
                 ref rules {name} --no-...` (`urd ref rules {name}` shows them)"
            ),
            _ => "give rules within the bounds `urd ref rules --help` names".to_owned(),
        };
        return Failure::new(
            format!("the repository refused: {why}"),
            Some(hint),
            Details::Rejected {
                reason,
                changeset,
                path,
            },
        );
    }
    if let Refusal::Land(why) = refusal {
        return Failure::new(
            format!("the land was refused: {why}"),
            Some(LAND_HINT.to_owned()),
            Details::Rejected {
                reason,
                changeset,
                path,
            },
        );
    }
    if let Refusal::Amend(why) = refusal {
        return Failure::new(
            format!("the amend was refused: {why}"),
            Some(
                "nothing changed: amend a changeset of the stack the repository can make again                  (`urd log` shows it), or commit on top"
                    .to_owned(),
            ),
            Details::Rejected {
                reason,
                changeset,
                path,
            },
        );
    }
    Failure::new(
        format!("the repository refused the changeset: {refusal}"),
        Some(FAULT_HINT.to_owned()),
        Details::Rejected {
            reason,
            changeset,
            path,
        },
    )
}

/// Why the engine refused a changeset, as a word, and the path at fault if there is one.
/// What to do about a land a rule of lands refused.
const LAND_HINT: &str = "nothing landed: change the stack so that it keeps the rule (`urd log` shows it), then land \
     it again";

/// The word of the rule of lands that `why` says was broken, the changeset at fault and the
/// path at fault, if any.
fn land_refusal(
    why: &urd_engine::LandRefusal,
) -> (&'static str, Option<ChangesetId>, Option<&RepoPath>) {
    use urd_engine::LandRefusal as L;
    match why {
        L::Conflicts(_) => ("conflicts", None, None),
        L::StackHasMerge { id } => ("stack-has-merge", Some(*id), None),
        L::Snapshot { id } => ("snapshot", Some(*id), None),
        L::AlreadyLanded { id, .. } => ("already-landed", Some(*id), None),
        L::FileTooLarge { id, path, .. } => ("file-too-large", Some(*id), Some(path)),
        L::TooManyFiles { .. } => ("too-many-files", None, None),
        L::StackTooLong { .. } => ("stack-too-long", None, None),
        L::Unsupported => ("unsupported", None, None),
        L::SquashRequired => ("squash-required", None, None),
        // The first changeset that lacks approvals.
        L::Unapproved { changesets, .. } => {
            ("unapproved", changesets.first().map(|one| one.id), None)
        }
        L::Untested { .. } => ("untested", None, None),
        _ => ("other", None, None),
    }
}

/// The word of a refusal of an amend, and the changeset it names, if any: `not-in-stack`
/// and `conflicts` have failures of their own where the command expects them.
fn amend_refusal(why: &urd_engine::AmendRefusal) -> (&'static str, Option<ChangesetId>) {
    use urd_engine::AmendRefusal as A;
    match why {
        A::NotInStack { changeset } => ("not-in-stack", Some(*changeset)),
        A::Conflicts { above, .. } => ("conflicts", Some(*above)),
        A::StackHasMerge { id } => ("stack-has-merge", Some(*id)),
        A::Snapshot { id } => ("snapshot", Some(*id)),
        A::StackTooLong { .. } => ("stack-too-long", None),
        A::Unsupported => ("unsupported", None),
        _ => ("other", None),
    }
}

/// The word of a refusal of the rules of a ref.
fn ref_rules_refusal(why: &RefRulesRefusal) -> &'static str {
    match why {
        RefRulesRefusal::NotKept => "rules-not-kept",
        RefRulesRefusal::Approvals { .. } => "approvals",
        RefRulesRefusal::TooManyPaths { .. } => "too-many-paths",
        RefRulesRefusal::LandsOnly { .. } => "lands-only",
        RefRulesRefusal::NoTesters => "no-testers",
        RefRulesRefusal::TooManyUsers { .. } => "too-many-users",
        RefRulesRefusal::BadUser { .. } => "bad-user",
        RefRulesRefusal::TwiceInApproveBy { .. } => "twice-in-approve-by",
        RefRulesRefusal::TooManyModels { .. } => "too-many-models",
        RefRulesRefusal::ModelsForPerson { .. } => "models-for-person",
        _ => "other",
    }
}

fn changeset_refusal(why: &ChangesetRefusal) -> (&'static str, Option<&RepoPath>) {
    match why {
        ChangesetRefusal::TooLong { .. } => ("too-long", None),
        ChangesetRefusal::Undecodable(_) => ("undecodable", None),
        ChangesetRefusal::UnknownParent(_) => ("unknown-parent", None),
        ChangesetRefusal::Snapshot => ("snapshot", None),
        ChangesetRefusal::MissingNode(_) => ("missing-node", None),
        ChangesetRefusal::ChangeList(_) => ("change-list", None),
        ChangesetRefusal::MissingContent { path, .. } => ("missing-content", Some(path)),
        ChangesetRefusal::WrongSize { path, .. } => ("wrong-size", Some(path)),
        ChangesetRefusal::CopySource { path, .. } => ("copy-source", Some(path)),
        ChangesetRefusal::BadProvenance(_) => ("bad-provenance", None),
        ChangesetRefusal::Tree(
            TreeRefusal::DeleteMissing { path }
            | TreeRefusal::DeleteDirectory { path }
            | TreeRefusal::BelowFile { path, .. }
            | TreeRefusal::Nested { path, .. },
        ) => ("tree", Some(path)),
        // A refusal of a later engine.
        _ => ("other", None),
    }
}

/// The failure of a repository at `location` whose making did not finish.
pub(crate) fn incomplete(location: &Location) -> Failure {
    Failure::new(
        format!(
            "the repository in {} is incomplete: its making did not finish",
            location.dir.display()
        ),
        Some(format!(
            "run `urd init` again in {} to finish it",
            location.top.display()
        )),
        Details::IncompleteRepository {
            dir: location.dir.clone(),
        },
    )
}

/// The lock file that a server of repositories, `urdd`, holds in a repository's directory
/// for as long as it holds the repository open: an empty file, which only the server
/// creates. A command whose store is busy looks at it to tell why.
pub const SERVED_FILE: &str = "served";

/// What a failure to open or make the store of the repository at `location` is: as
/// [`local_failure`] says, but a store busy because a server holds the repository says so.
pub(crate) async fn open_failure<E: Env>(
    env: &E,
    error: &LocalOpenError,
    location: &Location,
) -> Failure {
    let LocalOpenError::Busy { lock } = error else {
        return local_failure(error, location);
    };
    let (fs, served) = (env.fs().clone(), location.dir.join(SERVED_FILE));
    let held = env
        .blocking(move || {
            // Never made here: a lock taken on a missing file would make it.
            fs.metadata(&served).is_ok()
                && matches!(fs.try_lock(&served, LockKind::Shared), Ok(None))
        })
        .await;
    if !held {
        return local_failure(error, location);
    }
    Failure::new(
        format!(
            "the repository is served by urdd, which holds it open: its lock is {}",
            lock.display()
        ),
        Some("reach it through the server, or stop the server to use it here".to_owned()),
        Details::InUse { lock: lock.clone() },
    )
}

/// What a failure to open or make the store of the repository at `location` is.
pub(crate) fn local_failure(error: &LocalOpenError, location: &Location) -> Failure {
    match error {
        LocalOpenError::Busy { lock } => Failure::new(
            format!(
                "the repository is in use: another command holds its lock, {}",
                lock.display()
            ),
            Some("try again once the other command is done".to_owned()),
            Details::InUse { lock: lock.clone() },
        ),
        LocalOpenError::NotARepository { .. } => incomplete(location),
        LocalOpenError::UnknownFormat { file, found } => {
            unknown_format(error, Some(file.clone()), found)
        }
        LocalOpenError::MissingStore { path } => damaged(error, path.clone()),
        LocalOpenError::Io { path, .. } => {
            Failure::system(format!("can't open the repository: {error}"), path, error)
        }
        LocalOpenError::Objects { dir: path, .. } | LocalOpenError::Meta { file: path, .. } => {
            if io_kind(error).is_some() {
                Failure::system(format!("can't open the repository: {error}"), path, error)
            } else {
                damaged(error, path.clone())
            }
        }
        // `Exists` only comes from making a store, which `init` handles; and any later kind.
        _ => damaged(error, store_dir(location)),
    }
}

/// What a failure to open the engine over the store of the repository at `location` is.
pub(crate) fn engine_open_failure(error: &EngineOpenError, location: &Location) -> Failure {
    match error {
        EngineOpenError::NotInitialised => incomplete(location),
        EngineOpenError::UnknownFormat { found } => unknown_format(error, None, found),
        EngineOpenError::Failed(_) => Failure::system(
            format!("can't open the repository: {error}"),
            &store_dir(location),
            error,
        ),
        _ => damaged(error, store_dir(location)),
    }
}

/// The failure of a repository whose format, `found` in `file`, this version can't read.
fn unknown_format(error: &dyn StdError, file: Option<PathBuf>, found: &[u8]) -> Failure {
    Failure::new(
        format!("can't open the repository: {error}"),
        Some("a later version of urd made it: use that version".to_owned()),
        Details::UnknownFormat {
            file,
            found: found.escape_ascii().to_string(),
        },
    )
}

/// The failure of a repository that is damaged at `path`, as `error` says.
pub(crate) fn damaged(error: &dyn StdError, path: PathBuf) -> Failure {
    Failure::new(
        format!("the repository is damaged: {error}"),
        None,
        Details::DamagedRepository { path },
    )
}

/// The path of `target` from `cwd`, for a person: relative, with `..` where needed, and the
/// system's separator. Both are absolute. Where no relative path leads from one to the
/// other (two drives of Windows), `target` as it is.
///
/// It compares the names of the two, never what the disk holds: a link on the way is not
/// followed.
pub fn for_person(cwd: &Path, target: &Path) -> PathBuf {
    let mut from = cwd.components().peekable();
    let mut to = target.components().peekable();
    // A path that starts elsewhere, as on another drive, can't be reached from `cwd`.
    match (from.peek(), to.peek()) {
        (Some(a), Some(b)) if a == b => {}
        _ => return target.to_path_buf(),
    }
    while let (Some(a), Some(b)) = (from.peek(), to.peek()) {
        if a != b {
            break;
        }
        from.next();
        to.next();
    }
    let mut path = PathBuf::new();
    for _ in from {
        path.push("..");
    }
    for name in to {
        path.push(name);
    }
    if path.as_os_str().is_empty() {
        path.push(".");
    }
    path
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::failure::{Code, Exit};

    #[test]
    fn a_call_the_repository_changed_under_is_worth_running_again_and_a_region_denies() {
        let location = Location::of_top(PathBuf::from("w"));
        let changed = engine_failure(&EngineError::Refused(Refusal::ChangedDuringCall), &location);
        assert_eq!(changed.code, Code::ChangedDuringCall);
        assert_eq!(changed.code.exit(), Exit::Retry);
        let region = RegionId::new("hr").unwrap();
        for refusal in [
            Refusal::NotReader {
                region: region.clone(),
            },
            Refusal::NotWriter { region },
        ] {
            let denied = engine_failure(&EngineError::Refused(refusal), &location);
            assert_eq!(denied.code, Code::Denied);
        }
    }
}
