//! The users of a server, in memory: what the checker of its tokens reads at each call.
//!
//! A person's token, of a sign-in or minted at the call of a service acting for people,
//! holds no right of its own ([`urd_auth::Person`]): at each call, the server gives it what
//! its user may do then, from the [`Roster`].
//!
//! - **A sign-in's token** allows the user's grants within the scope of the key that signed,
//!   lowered to its cap ([`User::rights_with`]), the key as the user holds it at the call.
//! - **A minted token** allows the user's grants on the repositories asked that the asking
//!   token's mint right covered, lowered to the operation asked ([`User::rights_capped`]),
//!   and never the users right.
//! - **A user who is gone**, or whose file does not read, and **a key the user no longer
//!   holds**: the token is refused as unauthenticated, at the next call.
//!
//! The roster is read whole at the server's start. Each write of the server's own (the
//! service of users) changes it in the same step as the file, under the lock of the users:
//! the call that wrote is answered once the next call sees it. **A change by hand**, by a
//! command of the program such as `urdd user grant` or in an editor, is seen at the next
//! look: every [`LOOK_EVERY`] (2 seconds), the server reads each file of `users/` and takes
//! those whose bytes changed since it last read them, and drops the users whose files are
//! gone. A sign-in, a mint and a user shown read their user's file at once.
//!
//! A key's scope may be the repositories a user made (`+created:<user>`): at each call, those
//! the records say the user made then ([`Registry::made_by`]), so that the key reaches a
//! repository made after it was added. The users' files name repositories by id, which the
//! roster reads as names through the same records.
//!
//! **The rights it gives name each repository by its id**, with its name beside it
//! ([`urd_auth::Repos::Id`]): a call reaches the repository by its name or an old one, and
//! a right never reaches another repository that takes an old name. A minted token asked
//! for repositories by id: the roster reads each id as the name it has at the call.
//!
//! A version, moved on after each change of the users or of the records, tells the checker
//! when the rights it read and the answers it gave stop holding.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use urd_auth::{Gone, Held, ID_PREFIX, Op, People, Repos, Via};
use urd_env::{Env, Fs};

use crate::folder;
use crate::registry::Registry;
use crate::users::{self, CREATED_SCOPE, User, UserKey, UserName, UsersError};

/// How often the server looks at the files of `users/` for changes by hand.
pub const LOOK_EVERY: Duration = Duration::from_secs(2);

/// A user as the roster holds it.
#[derive(Debug)]
enum Entry {
    /// The user, and the fingerprint of each of its keys, in their order.
    Read {
        user: User,
        fingerprints: Vec<String>,
    },
    /// Its file does not read, for this reason.
    Unread(String),
}

impl Entry {
    /// The entry of `user`.
    fn of(user: User) -> Self {
        let fingerprints = user
            .keys
            .iter()
            .map(|key| key.line.key.fingerprint())
            .collect();
        Self::Read { user, fingerprints }
    }
}

/// The users of a server, in memory: see the [module documentation](self).
#[derive(Debug, Default)]
pub struct Roster {
    users: RwLock<BTreeMap<String, Arc<Entry>>>,
    /// Moved on after each change of `users`.
    version: AtomicU64,
    /// The repositories, which name those of the users' files, and say who made each.
    registry: Arc<Registry>,
    /// The version of the records when the files were last read: the files are read
    /// again whole once it moves, so that a repository made since is named.
    names_at: AtomicU64,
    /// The bytes of each file as last read. Held by each look and each write of the
    /// server's, from the read of a file to the change of `users` it leads to, so that a
    /// look never puts back what a write replaced.
    read: Mutex<BTreeMap<String, Vec<u8>>>,
}

impl Roster {
    /// The roster of the users of the data folder `dir`, read whole, its repositories
    /// named by the records of the folder ([`folder::registry`]).
    ///
    /// # Errors
    ///
    /// [`UsersError::Folder`] for the first file that can't be read or does not read, or
    /// if the records can't be read.
    pub async fn load<E: Env>(env: &E, dir: &Path) -> Result<Arc<Self>, UsersError> {
        let registry = folder::registry(env, dir).await?;
        Self::load_with(env, dir, registry).await
    }

    /// As [`Roster::load`], its repositories named by `registry`.
    ///
    /// # Errors
    ///
    /// [`UsersError::Folder`] for the first file that can't be read or does not read.
    pub async fn load_with<E: Env>(
        env: &E,
        dir: &Path,
        registry: Arc<Registry>,
    ) -> Result<Arc<Self>, UsersError> {
        let roster = Arc::new(Self {
            names_at: AtomicU64::new(registry.version()),
            registry,
            ..Self::default()
        });
        let (fs, dir, loading) = (env.fs().clone(), dir.to_path_buf(), Arc::clone(&roster));
        env.blocking(move || {
            let mut read = loading.read.lock().unwrap_or_else(PoisonError::into_inner);
            for name in users::names_in(&fs, &dir)? {
                let Some((bytes, parsed)) = users::read_bytes(&fs, &dir, &name, &loading.registry)?
                else {
                    continue;
                };
                let user = parsed.map_err(|why| users::unread(&dir, &name, why))?;
                loading.set(name.as_str(), Some(Entry::of(user)));
                read.insert(name.as_str().to_owned(), bytes);
            }
            Ok::<_, UsersError>(())
        })
        .await?;
        Ok(roster)
    }

    /// Looks at the files of the data folder `dir` again: takes those whose bytes changed
    /// since they were last read, and drops the users whose files are gone. A file that
    /// does not read refuses its user's tokens until it reads again.
    ///
    /// # Errors
    ///
    /// [`UsersError::Folder`] if `users/` can't be listed: the roster stays as it was.
    pub async fn look<E: Env>(self: &Arc<Self>, env: &E, dir: &Path) -> Result<(), UsersError> {
        let (fs, dir, roster) = (env.fs().clone(), dir.to_path_buf(), Arc::clone(self));
        env.blocking(move || roster.look_now(&fs, &dir)).await
    }

    /// As [`Roster::look`], on this thread.
    fn look_now<F: Fs>(&self, fs: &F, dir: &Path) -> Result<(), UsersError> {
        let mut read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        let names = users::names_in(fs, dir)?;
        let names_at = self.registry.version();
        if self.names_at.swap(names_at, Ordering::AcqRel) != names_at {
            read.clear();
        }
        for known in self.names() {
            if !names.iter().any(|name| name.as_str() == known) {
                read.remove(&known);
                self.set(&known, None);
                tracing::info!(target: "urdd::users", user = known, "the user's file is gone");
            }
        }
        for name in &names {
            self.take(&mut read, fs, dir, name);
        }
        Ok(())
    }

    /// The user `name` of the data folder `dir`, its file read now and taken if it changed:
    /// what a sign-in, a mint and a user shown read.
    ///
    /// # Errors
    ///
    /// [`UsersError::Folder`] if the file can't be read or does not read.
    pub async fn fresh<E: Env>(
        self: &Arc<Self>,
        env: &E,
        dir: &Path,
        name: &UserName,
    ) -> Result<Option<User>, UsersError> {
        let (fs, dir, roster, name) = (
            env.fs().clone(),
            dir.to_path_buf(),
            Arc::clone(self),
            name.clone(),
        );
        env.blocking(move || {
            let mut read = roster.read.lock().unwrap_or_else(PoisonError::into_inner);
            roster.take(&mut read, &fs, &dir, &name);
            match roster.entry(name.as_str()).as_deref() {
                None => Ok(None),
                Some(Entry::Read { user, .. }) => Ok(Some(user.clone())),
                Some(Entry::Unread(why)) => Err(users::unread(&dir, &name, why.clone())),
            }
        })
        .await
    }

    /// Reads the file of `name` in the data folder `dir`, and takes it if its bytes are not
    /// those `read` records, which then records them; drops the user if there is no file. A
    /// file that can't be read, or does not read, refuses the user's tokens until it reads;
    /// one that can't be read is read again at the next look.
    fn take<F: Fs>(
        &self,
        read: &mut BTreeMap<String, Vec<u8>>,
        fs: &F,
        dir: &Path,
        name: &UserName,
    ) {
        let unread = |why: String| {
            tracing::error!(
                target: "urdd::users",
                user = %name,
                why,
                "the user's file does not read: its tokens are refused"
            );
            Entry::Unread(why)
        };
        match users::read_bytes(fs, dir, name, &self.registry) {
            Ok(None) => {
                read.remove(name.as_str());
                if self.entry(name.as_str()).is_some() {
                    self.set(name.as_str(), None);
                }
            }
            Ok(Some((bytes, parsed))) => {
                if read.get(name.as_str()) == Some(&bytes) {
                    return;
                }
                read.insert(name.as_str().to_owned(), bytes);
                self.set(name.as_str(), Some(parsed.map_or_else(unread, Entry::of)));
            }
            Err(error) => {
                read.remove(name.as_str());
                self.set(name.as_str(), Some(unread(error.to_string())));
            }
        }
    }

    /// The entry of `name`, if the roster has one.
    fn entry(&self, name: &str) -> Option<Arc<Entry>> {
        self.users
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned()
    }

    /// Makes `entry` that of `name`, or drops it for `None`, and moves the version on.
    fn set(&self, name: &str, entry: Option<Entry>) {
        let mut users = self.users.write().unwrap_or_else(PoisonError::into_inner);
        match entry {
            Some(entry) => users.insert(name.to_owned(), Arc::new(entry)),
            None => users.remove(name),
        };
        drop(users);
        self.version.fetch_add(1, Ordering::Release);
    }

    /// Records that the server wrote `bytes` as the file of `user`, under the lock of the
    /// users: the roster holds it from now on.
    pub(crate) fn wrote(&self, user: &User, bytes: Vec<u8>) {
        let mut read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        read.insert(user.name.as_str().to_owned(), bytes);
        self.set(user.name.as_str(), Some(Entry::of(user.clone())));
    }

    /// The repositories, which name those of the users' files.
    pub(crate) fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    /// The scope of `key` at this moment: the repositories its user made now in place of
    /// each scope of what a user made.
    fn scope_now(&self, key: &UserKey) -> BTreeSet<String> {
        let mut scope = BTreeSet::new();
        for repo in &key.scope {
            match repo.strip_prefix(CREATED_SCOPE) {
                Some(user) => scope.extend(
                    self.registry
                        .made_by(user)
                        .into_iter()
                        .filter_map(|id| self.registry.name_of(id)),
                ),
                None => {
                    scope.insert(repo.clone());
                }
            }
        }
        scope
    }

    /// `repo`, a repository of a user's file by its name, named by its id, with its name:
    /// the rights the roster gives reach a repository by any of its names, its old ones
    /// included, and never another repository that takes one of them. `*` stays.
    fn by_id(&self, repo: Repos) -> Repos {
        match repo {
            Repos::One(name) => match self.registry.id_of(&name) {
                Some(id) => Repos::of_id(&id.to_string(), &name),
                None => Repos::One(name),
            },
            other => other,
        }
    }

    /// The names, now, of the repositories a minted token asked for: each by its id the
    /// name it has now, one no longer there left out; each by its name that name.
    fn asked(&self, repos: &[Repos]) -> BTreeSet<String> {
        repos
            .iter()
            .filter_map(|repo| match repo {
                Repos::Id { id, .. } => {
                    let id = id.strip_prefix(ID_PREFIX)?.parse().ok()?;
                    self.registry.name_of(id)
                }
                other => Some(other.as_str().to_owned()),
            })
            .collect()
    }

    /// The names of the users, in increasing order.
    pub fn names(&self) -> Vec<String> {
        self.users
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Looks at the files of the data folder `dir` every [`LOOK_EVERY`], for ever: the task
    /// of a server, which its stop ends.
    ///
    /// It sleeps on `tokio::time`, which is the environment's timer: in the simulation, the
    /// simulated clock drives it, as every timer of the server (see [`urd_env`]).
    pub(crate) async fn keep_looking<E: Env>(self: Arc<Self>, env: E, dir: PathBuf) {
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            if let Err(error) = self.look(&env, &dir).await {
                tracing::warn!(target: "urdd::users", %error, "can't look at the users");
            }
        }
    }
}

impl People for Roster {
    /// The version of the users and of the records together: it moves with either.
    fn version(&self) -> u64 {
        self.version
            .load(Ordering::Acquire)
            .wrapping_add(self.registry.version())
    }

    fn rights(&self, user: &str, via: &Via) -> Result<Held, Gone> {
        let entry = self.entry(user).ok_or(Gone::User)?;
        let (user, fingerprints) = match &*entry {
            Entry::Read { user, fingerprints } => (user, fingerprints),
            Entry::Unread(_) => return Err(Gone::Unread),
        };
        let (grants, users) = match via {
            Via::Key(fingerprint) => {
                let at = fingerprints
                    .iter()
                    .position(|held| held == fingerprint)
                    .ok_or(Gone::Key)?;
                let key = &user.keys[at];
                user.rights_capped(&self.scope_now(key), key.cap())
            }
            Via::Asked { repos, op } => {
                // Never the users right, whatever was asked.
                let op = (*op).min(Op::Write);
                (user.rights_capped(&self.asked(repos), op).0, Vec::new())
            }
        };
        let grants = grants
            .into_iter()
            .map(|(repo, op)| (self.by_id(repo), op))
            .collect();
        let users = users.into_iter().map(|repo| self.by_id(repo)).collect();
        Ok(Held { grants, users })
    }

    fn made(&self, user: &str, repo: &str) -> bool {
        self.registry.made(user, repo)
    }
}

#[cfg(test)]
mod tests;
