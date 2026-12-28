//! The repositories a server holds open: each opened at its first call, kept open, and
//! closed at the stop.
//!
//! A repository opens with `urd-local`, its lock taken alone and tried once: one that a
//! local command holds is not opened, and its call fails with `unavailable`, which a client
//! may try again. Once open, the server holds the lock until its stop, so a local command is
//! refused in turn; and the lock of `served` beside it, which tells that command why.
//!
//! Opening reads the disk, and the [`Resolve`] of `urd-rpc` that finds a repository for each
//! call does not wait: so an interceptor ([`Opener`]) opens the repository of a call before
//! the call is read, and the resolver only looks it up.
//!
//! A repository may have work of its own to do in the background, as the copy of the
//! history of a region's folder: it runs on a task of its own from the opening to the stop,
//! which ends it before the repository closes. Cut there, the work goes on at the next
//! opening.
//!
//! Each repository held has a feed of the moves of its refs, for the watches of its refs:
//! the server's calls are the only way its refs move while it is held, as its lock keeps
//! every other program out. The feeds end at the start of the stop, so that the watches,
//! which last until then, don't hold the stop up.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use connectrpc::{ConnectError, Interceptor, RequestHead};
use urd_engine::{OpenError as EngineOpenError, RepoApi};
use urd_env::{Env, Fs, LockKind, LockOf};
use urd_local::{Local, OpenError as LocalOpenError, Options};
use urd_rpc::{ObjectStore, RefFeed, Resolve};

use crate::folder::{self, CreateError, SERVED_FILE, STORE_DIR};
use crate::log::CallName;
use crate::names::RepoName;

/// The engine over a repository's store, opening: what makes a repository of the server.
pub(crate) type Opening<A> =
    Pin<Box<dyn Future<Output = Result<Opened<A>, EngineOpenError>> + Send>>;

/// A repository opened: its engine, and the work it does in the background while it is
/// held, if any.
pub(crate) struct Opened<A> {
    /// The engine.
    pub(crate) engine: A,
    /// The work in the background: it runs until the stop ends it.
    pub(crate) background: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

/// The repositories of a data folder that a server holds open.
pub(crate) struct Repos<E: Env, A> {
    env: E,
    /// The data folder.
    dir: PathBuf,
    open: Mutex<BTreeMap<String, Arc<Held<E, A>>>>,
    /// Taken by each opening, making and the stop, one at a time.
    one: tokio::sync::Mutex<()>,
    /// Set at the stop: nothing opens after it.
    stopping: AtomicBool,
    /// Set at the start of the stop: the feed of a repository opened after is closed.
    watches_ended: AtomicBool,
    /// Opens the engine over a store.
    engine: Box<dyn Fn(E, Local<E>) -> Opening<A> + Send + Sync>,
    /// The engine given, acting for a user.
    acting: fn(&A, &str) -> A,
}

/// A repository held open.
struct Held<E: Env, A> {
    engine: Arc<A>,
    local: Local<E>,
    /// Its store of objects, for the service of objects.
    objects: ObjectStore,
    /// The moves of its refs, for the watches of its refs.
    feed: RefFeed,
    /// The task of its work in the background, if it has some: ended at the stop.
    background: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The lock of `served`, held as long as the repository is.
    _served: LockOf<E>,
}

/// Why a repository did not open.
#[derive(Debug)]
pub(crate) enum OpenFailure {
    /// The folder holds no repository of that name.
    NoRepository,
    /// Another program holds it.
    Busy,
    /// The server is stopping.
    Stopping,
    /// The disk or a store failed.
    Failed(String),
}

impl<E: Env, A: RepoApi + 'static> Repos<E, A> {
    /// The repositories of the data folder `dir`, none open yet, whose engines `engine`
    /// opens, and `acting` gives acting for a caller.
    pub(crate) fn new(
        env: E,
        dir: &Path,
        engine: Box<dyn Fn(E, Local<E>) -> Opening<A> + Send + Sync>,
        acting: fn(&A, &str) -> A,
    ) -> Self {
        Self {
            env,
            dir: dir.to_path_buf(),
            open: Mutex::default(),
            one: tokio::sync::Mutex::new(()),
            stopping: AtomicBool::new(false),
            watches_ended: AtomicBool::new(false),
            engine,
            acting,
        }
    }

    /// The repository `name`, if it is open, acting for `user`.
    pub(crate) fn get_for(&self, name: &str, user: &str) -> Option<Arc<A>> {
        self.get(name)
            .map(|engine| Arc::new((self.acting)(&engine, user)))
    }

    /// The repository `name`, if it is open.
    pub(crate) fn get(&self, name: &str) -> Option<Arc<A>> {
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .map(|held| Arc::clone(&held.engine))
    }

    /// The store of objects of the repository `name`, if it is open.
    pub(crate) fn objects(&self, name: &str) -> Option<ObjectStore> {
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .map(|held| held.objects.clone())
    }

    /// The feed of the moves of the refs of the repository `name`, if it is open.
    pub(crate) fn ref_feed(&self, name: &str) -> Option<RefFeed> {
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .map(|held| held.feed.clone())
    }

    /// Ends the watches of the refs of every repository, and every one that starts after:
    /// at the start of the stop.
    pub(crate) fn end_watches(&self) {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        self.watches_ended.store(true, Ordering::SeqCst);
        for held in open.values() {
            held.feed.close();
        }
    }

    /// Opens the repository `name`, unless it is open.
    pub(crate) async fn open(&self, name: &RepoName) -> Result<(), OpenFailure> {
        if self.get(name.as_str()).is_some() {
            return Ok(());
        }
        let _one = self.one.lock().await;
        if self.stopping.load(Ordering::SeqCst) {
            return Err(OpenFailure::Stopping);
        }
        if self.get(name.as_str()).is_some() {
            return Ok(());
        }
        let dir = folder::repo_dir(&self.dir, name);
        match folder::holds(&self.env, &self.dir, name).await {
            Ok(true) => {}
            Ok(false) => return Err(OpenFailure::NoRepository),
            Err(error) => {
                return Err(OpenFailure::Failed(format!(
                    "can't look at {}: {error}",
                    dir.display()
                )));
            }
        }
        let (fs, served) = (self.env.fs().clone(), dir.join(SERVED_FILE));
        let held = self
            .env
            .blocking(move || fs.try_lock(&served, LockKind::Exclusive))
            .await
            .map_err(|error| OpenFailure::Failed(format!("can't lock: {error}")))?
            .ok_or(OpenFailure::Busy)?;
        let local = match Local::open(self.env.clone(), &dir.join(STORE_DIR), Options::default())
            .await
        {
            Ok(local) => local,
            Err(LocalOpenError::Busy { .. }) => return Err(OpenFailure::Busy),
            Err(LocalOpenError::NotARepository { .. }) => return Err(OpenFailure::NoRepository),
            Err(error) => return Err(OpenFailure::Failed(error.to_string())),
        };
        let opened = match (self.engine)(self.env.clone(), local.clone()).await {
            Ok(opened) => opened,
            Err(error) => {
                // The failure to report is the first one.
                let _ = local.close().await;
                return Err(OpenFailure::Failed(error.to_string()));
            }
        };
        tracing::info!(repo = name.as_str(), "opened");
        let background = opened.background.map(tokio::spawn);
        let feed = RefFeed::new();
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if self.watches_ended.load(Ordering::SeqCst) {
            feed.close();
        }
        open.insert(
            name.as_str().to_owned(),
            Arc::new(Held {
                engine: Arc::new(opened.engine),
                objects: ObjectStore::new(local.clone()),
                feed,
                background: Mutex::new(background),
                local,
                _served: held,
            }),
        );
        Ok(())
    }

    /// Makes the repository `name`, which opens at its first call.
    pub(crate) async fn create(&self, name: &RepoName) -> Result<(), CreateError> {
        let _one = self.one.lock().await;
        if self.stopping.load(Ordering::SeqCst) {
            return Err(CreateError::Failed {
                why: "the server is stopping".to_owned(),
            });
        }
        folder::create(&self.env, &self.dir, name).await?;
        tracing::info!(repo = name.as_str(), "made");
        Ok(())
    }

    /// Closes every repository, so that what each answered is durable and its locks are
    /// free; nothing opens after it.
    pub(crate) async fn close_all(&self) {
        let _one = self.one.lock().await;
        self.stopping.store(true, Ordering::SeqCst);
        let held = std::mem::take(&mut *self.open.lock().unwrap_or_else(PoisonError::into_inner));
        for (name, held) in held {
            held.feed.close();
            // The work in the background ends before the store closes: what it did is kept,
            // and it goes on at the next opening.
            let background = held
                .background
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(task) = background {
                task.abort();
                let _ = task.await;
            }
            match held.local.close().await {
                Ok(()) => tracing::info!(repo = name.as_str(), "closed"),
                Err(error) => {
                    tracing::error!(repo = name.as_str(), %error, "closed, with a failure");
                }
            }
        }
    }
}

/// What finds the repository of each call: the one [`Opener`] opened.
pub(crate) struct Resolver<E: Env, A>(pub(crate) Arc<Repos<E, A>>);

impl<E: Env, A: RepoApi + 'static> Resolve for Resolver<E, A> {
    type Repo = A;

    fn resolve(&self, name: &str) -> Option<Arc<A>> {
        self.0.get(name)
    }

    fn resolve_for(&self, name: &str, extensions: &http::Extensions) -> Option<Arc<A>> {
        match extensions.get::<urd_auth::Caller>() {
            Some(caller) => self.0.get_for(name, &caller.user),
            None => self.0.get(name),
        }
    }

    fn objects(&self, name: &str) -> Option<ObjectStore> {
        self.0.objects(name)
    }

    fn ref_feed(&self, name: &str) -> Option<RefFeed> {
        self.0.ref_feed(name)
    }
}

/// The interceptor that opens the repository of each call before the call is read, and
/// refuses a call whose repository does not open, with `not_found` for a name the folder
/// does not hold and `unavailable` for one that is busy or failed.
pub(crate) struct Opener<E: Env, A>(pub(crate) Arc<Repos<E, A>>);

#[connectrpc::async_trait]
impl<E: Env, A: RepoApi + 'static> Interceptor for Opener<E, A> {
    async fn intercept_head(&self, head: &mut RequestHead<'_>) -> Result<(), ConnectError> {
        let Some(asked) = head
            .extensions()
            .get::<CallName>()
            .map(|call| call.repo.clone())
        else {
            return Ok(());
        };
        let not_found = || ConnectError::not_found(format!("no repository named {asked:?}"));
        let Ok(name) = RepoName::new(asked.as_str()) else {
            return Err(not_found());
        };
        match self.0.open(&name).await {
            Ok(()) => Ok(()),
            Err(OpenFailure::NoRepository) => Err(not_found()),
            Err(OpenFailure::Busy) => Err(ConnectError::unavailable(format!(
                "the repository {asked:?} is in use by another program"
            ))),
            Err(OpenFailure::Stopping) => Err(ConnectError::unavailable("the server is stopping")),
            Err(OpenFailure::Failed(why)) => {
                tracing::error!(repo = asked.as_str(), why, "can't open");
                Err(ConnectError::unavailable(format!(
                    "the repository {asked:?} can't be opened: {why}"
                )))
            }
        }
    }
}
