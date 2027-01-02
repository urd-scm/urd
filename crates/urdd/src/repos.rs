//! The repositories a server holds open: each opened at its first call, kept open, and
//! closed at the stop.
//!
//! A repository opens with `urd-local`, its lock taken alone and tried once: one that a
//! local command holds is not opened, and its call fails with `unavailable`, which a client
//! may try again. Once open, the server holds the lock until its stop, so a local command is
//! refused in turn; and the lock of `served` beside it, which tells that command why.
//!
//! It opens deferring durability to barriers, which its writes share through its
//! [`Coalescer`]: the engine's stores are the coalescer's, and the interceptor that opens
//! the repository of a call leaves the coalescer in the call's extensions, for the answer to
//! wait on (see [`durable`](crate::durable)). At the stop, the coalescer closes it, with a
//! last barrier.
//!
//! Opening reads the disk, and the [`Resolve`] of `urd-rpc` that finds a repository for each
//! call does not wait: so an interceptor ([`Opener`]) opens the repository of a call before
//! the call is read, and the resolver only looks it up.
//!
//! A repository may have work of its own to do in the background, as the copy of the
//! history of a region's folder: it runs on a task of its own from the opening to the stop,
//! which ends it before the repository closes. Cut there, the work goes on at the next
//! opening. The other tasks that hold a repository, the lands of its refs and the moves of
//! its workspaces told to its watches, run in its set of [`Tasks`]: its closing waits for
//! them up to the stop's time limit, then cuts them, before its store closes.
//!
//! **Openings, closings and purges run on tasks of their own**, in the repositories' set of
//! tasks, which the stop waits for whole: a call cut while its repository opens, or closes,
//! leaves that to end. Cut half way, an opening would let go of a store open, whose lock
//! frees only once the store closed, in the background: after the stop, or under the next
//! opening.
//!
//! The repositories held are keyed by their ids: a call reaches the one the server found
//! for its name ([`crate::found`]), by its id, so a rename changes nothing of what is open.
//! **A repository deleted or purged** is closed as at the stop, alone: no call reaches it
//! from the change of the table on, its watches end, the calls in flight on it end, up to
//! the time a stop waits for them, then it closes with a last barrier, its locks and its
//! group's files freed, so that its directory can be removed on every system.
//!
//! Each repository held has a feed of the moves of its refs, for the watches of its refs:
//! the server's calls are the only way its refs move while it is held, as its lock keeps
//! every other program out. It has one of the moves of its workspaces too, for the watches
//! of its workspaces, which its engine tells of each move once it is durable. The feeds end
//! at the start of the stop, so that the watches, which last until then, don't hold the
//! stop up.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use connectrpc::{ConnectError, Interceptor, RequestHead};
use tokio::sync::oneshot;
use tokio::time::Instant;
use urd_engine::{OpenError as EngineOpenError, RepoApi, WorkspaceName};
use urd_env::{Env, Fs, LockKind, LockOf};
use urd_local::{Local, OPEN_BUBBLES, OpenError as LocalOpenError, Options};
use urd_rpc::{ObjectStore, RefFeed, Resolve, WorkspaceFeed};

use crate::durable::{Coalescer, Durability};
use crate::folder::{self, SERVED_FILE, STORE_DIR};
use crate::lifecycle::{self, LifeError};
use crate::log::CallName;
use crate::making::{self, MakeError, Making};
use crate::names::RepoName;
use crate::registry::{Entry, Record, Registry, RepoId};
use crate::roster::Roster;
use crate::store::ObjectsOn;
use crate::tasks::Tasks;

/// The engine over a repository's store, opening: what makes a repository of the server.
pub(crate) type Opening<A> =
    Pin<Box<dyn Future<Output = Result<Opened<A>, EngineOpenError>> + Send>>;

/// What opens the engine of a repository over the stores of its coalescer, telling the feed
/// of its workspaces of each move of one, and spawning the tasks that hold the repository in
/// its set, which its closing ends.
pub(crate) type OpenEngine<E, A> =
    Box<dyn Fn(E, Arc<Coalescer<E>>, WorkspaceFeed, Arc<Tasks>) -> Opening<A> + Send + Sync>;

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
    /// The server's node in the group of each repository.
    node: u64,
    /// The table of the repositories' names, which says where each is.
    registry: Arc<Registry>,
    /// The users, whom the first grants of a repository made are given to.
    roster: Arc<Roster>,
    open: Mutex<BTreeMap<RepoId, Arc<Held<E, A>>>>,
    /// How long a repository closed alone waits for its calls in flight: as a stop does.
    stop_time: Duration,
    /// The openings, the closings alone and the purges that run, each on a task of its own,
    /// which the stop waits for.
    tasks: Tasks,
    /// Taken by each opening, each closing alone as it takes the repository out of the
    /// table, and the stop, one at a time.
    one: tokio::sync::Mutex<()>,
    /// Taken by each making, change and beginning of a purge, one at a time, and by the
    /// stop, before `one`.
    making: tokio::sync::Mutex<()>,
    /// Set at the stop: nothing opens after it.
    stopping: AtomicBool,
    /// Set at the start of the stop: the feed of a repository opened after is closed.
    watches_ended: AtomicBool,
    /// Opens the engine over the stores of a coalescer.
    engine: OpenEngine<E, A>,
    /// The engine given, acting for a user, who writes the repository or does not.
    acting: fn(&A, &str, bool) -> A,
    /// The engine given, acting in a workspace a call names.
    in_workspace: fn(&A, &WorkspaceName) -> A,
    /// The most stores of bubbles each repository keeps open.
    open_bubbles: usize,
    /// Where each repository's objects are, if on the store nodes of the cluster.
    objects_on: Option<ObjectsOn<E>>,
}

/// A repository held open.
struct Held<E: Env, A> {
    /// Its name when it opened, for the log.
    name: String,
    engine: Arc<A>,
    /// What its writes share their barriers through, and its answers wait on.
    coalescer: Arc<Coalescer<E>>,
    /// Its store of objects, for the service of objects.
    objects: ObjectStore,
    /// The moves of its refs, for the watches of its refs.
    feed: RefFeed,
    /// The moves of its workspaces, which its engine tells, for the watches of its
    /// workspaces.
    workspaces: WorkspaceFeed,
    /// The task of its work in the background, if it has some: ended at the stop.
    background: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The other tasks that hold it: its lands, the moves of its workspaces told.
    tasks: Arc<Tasks>,
    /// Held for reading by each call on it, from its opening to its end; for writing by its
    /// closing alone, which waits so for the calls in flight.
    calls: Arc<tokio::sync::RwLock<()>>,
    /// The lock of `served`, held as long as the repository is.
    _served: LockOf<E>,
}

/// What a call on a repository holds in its extensions until it ends: its closing alone
/// waits for it.
#[derive(Clone)]
pub(crate) struct InFlight(
    #[allow(dead_code, reason = "held, never read")] Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
);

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
    /// The repositories of the data folder `dir`, which `registry` names, none open yet,
    /// the server being the node `node` of the group of each, whose engines `engine` opens over the stores of their coalescers, and `acting` gives
    /// acting for a caller; the first grants of those made go to the users of `roster`.
    pub(crate) fn new(
        (env, dir, node): (E, &Path, u64),
        (registry, roster): (Arc<Registry>, Arc<Roster>),
        engine: OpenEngine<E, A>,
        acting: fn(&A, &str, bool) -> A,
        in_workspace: fn(&A, &WorkspaceName) -> A,
    ) -> Self {
        Self {
            env,
            dir: dir.to_path_buf(),
            node,
            registry,
            roster,
            open: Mutex::default(),
            stop_time: crate::config::Limits::default().stop_time,
            tasks: Tasks::new(),
            one: tokio::sync::Mutex::new(()),
            making: tokio::sync::Mutex::new(()),
            stopping: AtomicBool::new(false),
            watches_ended: AtomicBool::new(false),
            engine,
            acting,
            in_workspace,
            open_bubbles: OPEN_BUBBLES,
            objects_on: None,
        }
    }

    /// The same repositories, whose objects are on the store nodes of the cluster as
    /// `objects_on` gives them for each.
    #[must_use]
    pub(crate) fn with_objects_on(mut self, objects_on: Option<ObjectsOn<E>>) -> Self {
        self.objects_on = objects_on;
        self
    }

    /// The same, each repository keeping at most `stores` stores of bubbles open (see
    /// [`Options::with_open_bubbles`]).
    #[must_use]
    pub(crate) fn with_open_bubbles(mut self, stores: usize) -> Self {
        self.open_bubbles = stores;
        self
    }

    /// The same repositories, whose closing alone waits `stop_time` for their calls in
    /// flight, as the stop does.
    pub(crate) fn with_stop_time(mut self, stop_time: Duration) -> Self {
        self.stop_time = stop_time;
        self
    }

    /// The id of the repository `key` names: `id:` and its id, as the server found it for a
    /// call ([`crate::found`]); or a name, or an old name, of a live repository.
    fn id_of(&self, key: &str) -> Option<RepoId> {
        match key.strip_prefix(urd_auth::ID_PREFIX) {
            Some(id) => id.parse().ok(),
            None => self.registry.resolve(key).map(|entry| entry.record.id),
        }
    }

    /// The repository `key` names, if it is open.
    fn held(&self, key: &str) -> Option<Arc<Held<E, A>>> {
        let id = self.id_of(key)?;
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .cloned()
    }

    /// The repository `key` names, if it is open, acting for `user`, who writes it if
    /// `writes`.
    pub(crate) fn get_for(&self, key: &str, user: &str, writes: bool) -> Option<Arc<A>> {
        self.get(key)
            .map(|engine| Arc::new((self.acting)(&engine, user, writes)))
    }

    /// The repository `key` names, if it is open.
    pub(crate) fn get(&self, key: &str) -> Option<Arc<A>> {
        self.held(key).map(|held| Arc::clone(&held.engine))
    }

    /// The store of objects of the repository `key` names, if it is open.
    pub(crate) fn objects(&self, key: &str) -> Option<ObjectStore> {
        self.held(key).map(|held| held.objects.clone())
    }

    /// The feed of the moves of the refs of the repository `key` names, if it is open.
    pub(crate) fn ref_feed(&self, key: &str) -> Option<RefFeed> {
        self.held(key).map(|held| held.feed.clone())
    }

    /// The feed of the moves of the workspaces of the repository `key` names, if it is
    /// open.
    pub(crate) fn workspace_feed(&self, key: &str) -> Option<WorkspaceFeed> {
        self.held(key).map(|held| held.workspaces.clone())
    }

    /// A call on the repository `id`, which is open: its coalescer, and what the call holds
    /// until it ends; `None` if it is not open, or closing.
    fn enter(&self, id: RepoId) -> Option<(Arc<Coalescer<E>>, InFlight)> {
        let held = self
            .open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .cloned()?;
        let calls = Arc::clone(&held.calls).try_read_owned().ok()?;
        Some((Arc::clone(&held.coalescer), InFlight(Arc::new(calls))))
    }

    /// Ends the watches of the refs and of the workspaces of every repository, and every
    /// one that starts after: at the start of the stop.
    pub(crate) fn end_watches(&self) {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        self.watches_ended.store(true, Ordering::SeqCst);
        for held in open.values() {
            held.feed.close();
            held.workspaces.close();
        }
    }

    /// Whether the repository `id` is open.
    fn is_open(&self, id: RepoId) -> bool {
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&id)
    }

    /// Opens the repository `id`, if it is live, unless it is open: on a task of its own,
    /// which the stop waits for, so that a call cut meanwhile leaves the opening to end.
    pub(crate) async fn open(self: &Arc<Self>, id: RepoId) -> Result<(), OpenFailure> {
        if self.is_open(id) {
            return Ok(());
        }
        let (answer, answered) = oneshot::channel();
        let repos = Arc::clone(self);
        let opening = async move { drop(answer.send(repos.open_now(id).await)) };
        if !self.tasks.spawn(opening) {
            return Err(OpenFailure::Stopping);
        }
        answered
            .await
            .unwrap_or_else(|_| Err(OpenFailure::Failed("the opening stopped".to_owned())))
    }

    /// Opens the repository `id`, if it is live, unless it is open, or the stop began.
    async fn open_now(&self, id: RepoId) -> Result<(), OpenFailure> {
        let _one = self.one.lock().await;
        if self.stopping.load(Ordering::SeqCst) {
            return Err(OpenFailure::Stopping);
        }
        if self.is_open(id) {
            return Ok(());
        }
        let entry = self
            .registry
            .by_id(id)
            .filter(|entry| entry.is_live())
            .ok_or(OpenFailure::NoRepository)?;
        let name = &entry.record.name;
        let dir = folder::repo_dir(&self.dir, entry.record.id);
        let (fs, served) = (self.env.fs().clone(), dir.join(SERVED_FILE));
        let held = self
            .env
            .blocking(move || fs.try_lock(&served, LockKind::Exclusive))
            .await
            .map_err(|error| OpenFailure::Failed(format!("can't lock: {error}")))?
            .ok_or(OpenFailure::Busy)?;
        let options = Options::default()
            .with_defer(true)
            .with_group(self.node)
            .with_open_bubbles(self.open_bubbles);
        let local = match Local::open(self.env.clone(), &dir.join(STORE_DIR), options).await {
            Ok(local) => local,
            Err(LocalOpenError::Busy { .. }) => return Err(OpenFailure::Busy),
            Err(LocalOpenError::NotARepository { .. }) => return Err(OpenFailure::NoRepository),
            Err(error) => return Err(OpenFailure::Failed(error.to_string())),
        };
        if local.converted() {
            tracing::info!(
                repo = name.as_str(),
                id = %entry.record.id,
                "converted: its metadata is a group of one voter, this server"
            );
        }
        let replicated = self
            .objects_on
            .as_ref()
            .map(|on| on(entry.record.id.to_bytes()));
        let coalescer = Coalescer::with_objects(name.as_str(), local, replicated);
        let (workspaces, tasks) = (WorkspaceFeed::new(), Arc::new(Tasks::new()));
        let opening = (self.engine)(
            self.env.clone(),
            Arc::clone(&coalescer),
            workspaces.clone(),
            Arc::clone(&tasks),
        );
        let opened = match opening.await {
            Ok(opened) => opened,
            Err(error) => {
                tasks.end(Some(Instant::now())).await;
                // The failure to report is the first one.
                let _ = coalescer.close().await;
                return Err(OpenFailure::Failed(error.to_string()));
            }
        };
        tracing::info!(repo = name.as_str(), id = %entry.record.id, "opened");
        let background = opened.background.map(tokio::spawn);
        let feed = RefFeed::new();
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if self.watches_ended.load(Ordering::SeqCst) {
            feed.close();
            workspaces.close();
        }
        open.insert(
            id,
            Arc::new(Held {
                name: name.as_str().to_owned(),
                calls: Arc::default(),
                engine: Arc::new(opened.engine),
                objects: ObjectStore::new(coalescer.objects()),
                feed,
                workspaces,
                background: Mutex::new(background),
                tasks,
                coalescer,
                _served: held,
            }),
        );
        Ok(())
    }

    /// Makes the repository `making`, which opens at its first call ([`making::make`]).
    pub(crate) async fn create(&self, making: &Making) -> Result<RepoId, MakeError> {
        let _making = self.making.lock().await;
        if self.stopping.load(Ordering::SeqCst) {
            return Err(MakeError::Failed("the server is stopping".to_owned()));
        }
        making::make(
            &self.env,
            &self.dir,
            &self.registry,
            Some(&self.roster),
            making,
        )
        .await
    }

    /// Makes the repository `id`, which is live, public or private: its record written,
    /// then the table changed, so that the next call reads it so. One at a time, as the
    /// makings.
    ///
    /// # Errors
    ///
    /// [`MakeError::Failed`] if the disk fails, or the repository is gone.
    pub(crate) async fn set_public(&self, id: RepoId, public: bool) -> Result<(), MakeError> {
        let _making = self.making.lock().await;
        let entry = self
            .registry
            .by_id(id)
            .filter(|entry| entry.is_live())
            .ok_or_else(|| MakeError::Failed("the repository is gone".to_owned()))?;
        if entry.record.public == public {
            return Ok(());
        }
        let record = Record {
            public,
            ..entry.record.clone()
        };
        folder::write_record(&self.env, &self.dir, &record)
            .await
            .map_err(|error| MakeError::Failed(error.to_string()))?;
        self.registry.insert(Entry {
            record,
            pending: false,
        });
        Ok(())
    }

    /// The table of the repositories' names.
    pub(crate) fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    /// Closes every repository, each with a last barrier, so that what it holds back is
    /// durable and its locks are free once it returns; nothing opens, is made, changed or
    /// purged after it begins. First the openings, closings alone and purges under way end,
    /// whole; then each repository closes ([`Repos::shut`]), its tasks waited for until
    /// `until`, the stop's time limit, and cut past it.
    pub(crate) async fn close_all(&self, until: Instant) {
        {
            // With both held, no making, change or purge is half way past its look at
            // `stopping`, and the purges begun are in the set of tasks.
            let _making = self.making.lock().await;
            let _one = self.one.lock().await;
            self.stopping.store(true, Ordering::SeqCst);
        }
        self.tasks.end(None).await;
        let held = {
            let _one = self.one.lock().await;
            std::mem::take(&mut *self.open.lock().unwrap_or_else(PoisonError::into_inner))
        };
        for (_, held) in held {
            Self::shut(&held, until).await;
        }
    }

    /// Closes the repository `held`, out of the table of those open: its watches end, then
    /// its work in the background, then its other tasks, waited for until `until` and cut
    /// past it, then its store, with a last barrier, which frees its locks.
    async fn shut(held: &Held<E, A>, until: Instant) {
        held.feed.close();
        held.workspaces.close();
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
        // The lands under way get the time the stop has left: cut, a land's transaction
        // committed or not, and a land sent again answers which.
        held.tasks.end(Some(until)).await;
        let closed = held.coalescer.close().await;
        let counts = held.coalescer.counts();
        match closed {
            Ok(()) => tracing::info!(
                repo = held.name.as_str(),
                writes = counts.writes,
                barriers = counts.barriers,
                "closed"
            ),
            Err(error) => {
                tracing::error!(repo = held.name.as_str(), %error, "closed, with a failure");
            }
        }
    }

    /// Closes the repository `id` alone, as [`Repos::close_now`] does, on a task of its own
    /// that the stop waits for, so that a call cut meanwhile leaves the closing to end; and
    /// returns once it closed. Once the stop began, it leaves the repository to the stop,
    /// which closes it.
    async fn close(self: &Arc<Self>, id: RepoId) {
        let (done, closed) = oneshot::channel();
        let repos = Arc::clone(self);
        let closing = async move {
            repos.close_now(id).await;
            let _ = done.send(());
        };
        if self.tasks.spawn(closing) {
            let _ = closed.await;
        }
    }

    /// Closes the repository `id` alone, if it is open, once its calls in flight ended, up
    /// to the time a stop waits for them: no call reaches it meanwhile, as the table no
    /// longer says it is live. Its locks, and the files of its group, are free once it
    /// returns. On a task that nothing cuts: a task of the repositories' set.
    async fn close_now(&self, id: RepoId) {
        let held = {
            let _one = self.one.lock().await;
            self.open
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id)
        };
        let Some(held) = held else {
            return;
        };
        held.feed.close();
        held.workspaces.close();
        let until = Instant::now() + self.stop_time;
        let ended = tokio::time::timeout_at(until, Arc::clone(&held.calls).write_owned()).await;
        if ended.is_err() {
            tracing::warn!(
                repo = held.name.as_str(),
                "closing with calls in flight, past the time a stop waits for them"
            );
        }
        Self::shut(&held, until).await;
    }

    /// Reads the users' files again, once a change of a repository moved names: the
    /// rights the next call reads name each repository as the table does.
    async fn names_moved(&self) {
        if let Err(error) = self.roster.look(&self.env, &self.dir).await {
            tracing::warn!(target: "urdd::users", %error, "can't look at the users");
        }
    }

    /// Deletes the repository `id`, live, to the trash ([`lifecycle::delete`]), then
    /// closes it once its calls in flight end. One change at a time, as the makings.
    ///
    /// # Errors
    ///
    /// [`LifeError`].
    pub(crate) async fn delete(self: &Arc<Self>, id: RepoId) -> Result<Record, LifeError> {
        let _making = self.making.lock().await;
        let record = lifecycle::delete(&self.env, &self.dir, &self.registry, id).await?;
        self.close(id).await;
        self.names_moved().await;
        Ok(record)
    }

    /// Restores the repository `id` from the trash ([`lifecycle::restore`]).
    ///
    /// # Errors
    ///
    /// [`LifeError`].
    pub(crate) async fn restore(&self, id: RepoId) -> Result<Record, LifeError> {
        let _making = self.making.lock().await;
        let record = lifecycle::restore(&self.env, &self.dir, &self.registry, id).await?;
        self.names_moved().await;
        Ok(record)
    }

    /// Renames the repository `id`, live, `to` ([`lifecycle::rename`]).
    ///
    /// # Errors
    ///
    /// [`LifeError`].
    pub(crate) async fn rename(&self, id: RepoId, to: &RepoName) -> Result<Record, LifeError> {
        let _making = self.making.lock().await;
        if self.stopping.load(Ordering::SeqCst) {
            return Err(LifeError::Failed("the server is stopping".to_owned()));
        }
        let record = lifecycle::rename(&self.env, &self.dir, &self.registry, id, to).await?;
        self.names_moved().await;
        Ok(record)
    }

    /// Purges the repository `id`, live or in the trash: begins its purge
    /// ([`lifecycle::begin_purge`]) and returns, then closes it and finishes the purge in
    /// the background, which the stop waits for.
    ///
    /// # Errors
    ///
    /// [`LifeError`]: the purge did not begin.
    pub(crate) async fn purge(self: &Arc<Self>, id: RepoId) -> Result<Record, LifeError> {
        self.begin_purge(id).await.map(|(record, _)| record)
    }

    /// Begins the purge of the repository `id`, and finishes it on a task of its own, which
    /// the stop waits for: its record, and what tells once the purge ended.
    async fn begin_purge(
        self: &Arc<Self>,
        id: RepoId,
    ) -> Result<(Record, oneshot::Receiver<()>), LifeError> {
        let _making = self.making.lock().await;
        if self.stopping.load(Ordering::SeqCst) {
            return Err(LifeError::Failed("the server is stopping".to_owned()));
        }
        let record = lifecycle::begin_purge(&self.env, &self.dir, &self.registry, id).await?;
        let (done, ended) = oneshot::channel();
        let repos = Arc::clone(self);
        // Spawned with the makings held, which the stop takes before it waits for the set:
        // so the set, still open, takes it, and the stop waits for it.
        self.tasks.spawn(async move {
            repos.finish_purge(id).await;
            let _ = done.send(());
        });
        Ok((record, ended))
    }

    /// Closes the repository `id`, whose purge began, and finishes its purge
    /// ([`lifecycle::finish_purge`]); a failure is left for the next start, logged. On a
    /// task of the repositories' set.
    async fn finish_purge(&self, id: RepoId) {
        self.close_now(id).await;
        if let Err(error) = lifecycle::finish_purge(&self.env, &self.dir, &self.registry, id).await
        {
            tracing::error!(
                target: "urdd::lifecycle",
                id = %id,
                %error,
                "can't finish the purge: the next start finishes it"
            );
        }
        self.names_moved().await;
    }

    /// Purges, one at a time, the repositories in the trash for `days` days or more, at the
    /// start and then every [`lifecycle::SWEEP_EVERY`], for ever: the task of a server,
    /// which its stop ends.
    ///
    /// It sleeps on `tokio::time`, which the simulation drives, and reads the time of the
    /// environment, as every timer of the server.
    pub(crate) async fn sweep(self: Arc<Self>, days: u32) {
        // At the start, then every period: a server restarted more often than that sweeps
        // all the same.
        let mut every = tokio::time::interval(lifecycle::SWEEP_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            let now = crate::users::seconds(&self.env);
            for id in lifecycle::expired(&self.registry, days, now) {
                tracing::info!(
                    target: "urdd::lifecycle",
                    id = %id,
                    days,
                    "purging: in the trash for the days the configuration keeps it"
                );
                match self.begin_purge(id).await {
                    // Cut here at the stop, the purge goes on, and the stop waits for it.
                    Ok((_, ended)) => drop(ended.await),
                    Err(error) => {
                        tracing::error!(target: "urdd::lifecycle", id = %id, %error, "can't purge");
                    }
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

    /// The repository `name`, acting for the caller the guard left, who writes it if the
    /// guard said so ([`urd_rpc::Writes`], which it says for a call that attests): the
    /// repository as it is open for a call without a caller.
    fn resolve_for(&self, name: &str, extensions: &http::Extensions) -> Option<Arc<A>> {
        let repo = match extensions.get::<urd_auth::Caller>() {
            Some(caller) => {
                let writes = extensions
                    .get::<urd_rpc::Writes>()
                    .is_some_and(|writes| writes.0);
                self.0.get_for(name, &caller.user, writes)
            }
            None => self.0.get(name),
        }?;
        // In the workspace the call names, if it names one: what it writes goes to the
        // workspace's bubble.
        Some(match extensions.get::<urd_rpc::InWorkspace>() {
            Some(urd_rpc::InWorkspace(workspace)) => {
                Arc::new((self.0.in_workspace)(&repo, workspace))
            }
            None => repo,
        })
    }

    fn objects(&self, name: &str) -> Option<ObjectStore> {
        self.0.objects(name)
    }

    fn ref_feed(&self, name: &str) -> Option<RefFeed> {
        self.0.ref_feed(name)
    }

    fn workspace_feed(&self, name: &str) -> Option<WorkspaceFeed> {
        self.0.workspace_feed(name)
    }
}

/// The interceptor that opens the repository of each call before the call is read, and
/// refuses a call whose repository does not open, with `not_found` for a name the folder
/// does not hold, or a repository that is not live, and `unavailable` for one that is busy
/// or failed. The repository is the one the server found for the call ([`urd_rpc::Found`]).
/// It leaves the repository's coalescer in the extensions of the call, for its answer to
/// wait on, and what the call holds until it ends, which a closing of the repository alone
/// waits for.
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
        let Some(id) = head
            .extensions()
            .get::<urd_rpc::Found>()
            .and_then(|found| found.id.parse::<RepoId>().ok())
        else {
            return Err(not_found());
        };
        match self.0.open(id).await {
            Ok(()) => {
                let (coalescer, in_flight) = self.0.enter(id).ok_or_else(not_found)?;
                head.extensions_mut().insert(Durability(coalescer));
                head.extensions_mut().insert(in_flight);
                Ok(())
            }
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
