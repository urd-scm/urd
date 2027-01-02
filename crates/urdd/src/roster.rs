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
//! - **A user who is gone**, or whose entry does not read, and **a key the user no longer
//!   holds**: the token is refused as unauthenticated, at the next call.
//!
//! The roster is a copy of the users the cluster's directory holds, one entry per user,
//! built from it and kept by following it ([`crate::copies`]): every change of a user, by
//! the service of users or by a command of the program, is one transaction of the
//! directory, which every node's roster takes as its node applies it. A refusal is given
//! only after the node read the directory linearizably and found it still so, so a user or
//! a key added through another node is never refused at the next call; and a change that
//! takes rights away is answered only once every node's roster holds it (see
//! [`crate::copies`]). The files of `users/` are read no more once imported into the
//! directory.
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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use urd_auth::{Gone, Held, ID_PREFIX, Op, People, Repos, Via};

use crate::registry::Registry;
use crate::users::{CREATED_SCOPE, User, UserKey};

/// A user as the roster holds it.
#[derive(Debug)]
enum Entry {
    /// The user, and the fingerprint of each of its keys, in their order.
    Read {
        user: User,
        fingerprints: Vec<String>,
    },
    /// Its entry does not read, for this reason.
    Unread(String),
}

impl Entry {
    /// The entry of `user`, or of why it does not read.
    fn of(user: Result<User, String>) -> Self {
        match user {
            Ok(user) => {
                let fingerprints = user
                    .keys
                    .iter()
                    .map(|key| key.line.key.fingerprint())
                    .collect();
                Self::Read { user, fingerprints }
            }
            Err(why) => Self::Unread(why),
        }
    }
}

/// The users of a server, in memory: see the [module documentation](self).
#[derive(Debug, Default)]
pub struct Roster {
    users: RwLock<BTreeMap<String, Arc<Entry>>>,
    /// Moved on after each change of `users`.
    version: AtomicU64,
    /// The repositories, which name those of the users' entries, and say who made each.
    registry: Arc<Registry>,
}

impl Roster {
    /// A roster with no user, its repositories named by `registry`.
    pub fn new(registry: Arc<Registry>) -> Arc<Self> {
        Arc::new(Self {
            registry,
            ..Self::default()
        })
    }

    /// The users of the data folder `dir`, with the table of its repositories, as its
    /// registry holds them: through the server that holds the folder, or on the folder's
    /// directory if none does ([`crate::admin`]). For what checks tokens with no server.
    ///
    /// # Errors
    ///
    /// [`UsersError::Folder`] if the folder can't be read; [`UsersError::Failed`] if the
    /// server or the directory fails.
    pub async fn load<E: urd_env::Env>(
        env: &E,
        dir: &std::path::Path,
    ) -> Result<Arc<Self>, crate::users::UsersError> {
        crate::admin::roster(env, dir)
            .await
            .map_err(|error| match error {
                crate::CommandError::Folder(error) => crate::users::UsersError::Folder(error),
                error => crate::users::UsersError::Failed(error.to_string()),
            })
    }

    /// The user `name`, or why its entry does not read; `None` if there is none.
    pub(crate) fn user(&self, name: &str) -> Option<Result<User, String>> {
        match &*self.entry(name)? {
            Entry::Read { user, .. } => Some(Ok(user.clone())),
            Entry::Unread(why) => Some(Err(why.clone())),
        }
    }

    /// Makes `users` the roster's, and no other, in one step.
    pub(crate) fn replace(&self, users: Vec<(String, Result<User, String>)>) {
        let users = users
            .into_iter()
            .map(|(name, user)| (name, Arc::new(Entry::of(user))))
            .collect();
        *self.users.write().unwrap_or_else(PoisonError::into_inner) = users;
        self.version.fetch_add(1, Ordering::Release);
    }

    /// Makes each user of `updates` as it says, or drops it for `None`, in one step.
    pub(crate) fn update(&self, updates: Vec<(String, Option<Result<User, String>>)>) {
        if updates.is_empty() {
            return;
        }
        let mut users = self.users.write().unwrap_or_else(PoisonError::into_inner);
        for (name, user) in updates {
            match user {
                Some(user) => users.insert(name, Arc::new(Entry::of(user))),
                None => users.remove(&name),
            };
        }
        drop(users);
        self.version.fetch_add(1, Ordering::Release);
    }

    /// Makes `user` the roster's, over the one of its name: for the tests and the
    /// measures, as the copy of the registry takes a change.
    #[doc(hidden)]
    pub fn put(&self, user: &User) {
        self.update(vec![(
            user.name.as_str().to_owned(),
            Some(Ok(user.clone())),
        )]);
    }

    /// The entry of `name`, if the roster has one.
    fn entry(&self, name: &str) -> Option<Arc<Entry>> {
        self.users
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned()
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

    /// `repo`, a repository of a user's entry by its name, named by its id, with its name:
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
