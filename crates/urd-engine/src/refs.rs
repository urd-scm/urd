//! Refs and tags: names of known changesets. A ref is made at one and moved under a
//! condition on its version, its log written by the transaction that makes or moves it; a
//! tag is made once. Within each set, no name is the directory of another.

use urd_env::Env;
use urd_meta::{Cond, KeyRange, Limits, MetaBackend, MetaError, Outcome, Txn, Write};
use urd_store::ObjectBackend;
use urd_types::id::ChangesetId;

use crate::bubbles::promote;
use crate::engine::Engine;
use crate::query::{is_ancestor, page_limit};
use crate::regions::is_user_name;
use crate::state::{
    DIR_VALUE, REF_DIR_PREFIX, REF_PREFIX, RefCause, RefMove, RefRulesChange, TAG_DIR_PREFIX,
    TAG_PREFIX, decode_ref, decode_tag, decode_tag_changeset, encode_ref, encode_tag, ref_key,
    ref_log_prefix, tag_key,
};
use crate::{
    ApproveBy, Approver, Damage, Error, MAX_APPROVAL_PATHS, MAX_APPROVALS, MAX_RULE_MODELS,
    MAX_RULE_USERS, Moves, Ref, RefName, RefRules, RefRulesRefusal, RefsPage, Refusal, Tag,
    TagChangesetsPage, TagsPage,
};

/// The keys of one set of names, refs or tags: of a name, and of a directory of names.
struct Names {
    prefix: &'static [u8],
    dirs: &'static [u8],
}

const REFS: Names = Names {
    prefix: REF_PREFIX,
    dirs: REF_DIR_PREFIX,
};

const TAGS: Names = Names {
    prefix: TAG_PREFIX,
    dirs: TAG_DIR_PREFIX,
};

impl Names {
    fn key(&self, name: &str) -> Vec<u8> {
        [self.prefix, name.as_bytes()].concat()
    }

    fn dir_key(&self, dir: &str) -> Vec<u8> {
        [self.dirs, dir.as_bytes()].concat()
    }

    /// What keeps a making of `name` from clashing with a name of the set: the conditions
    /// that no name is `name` (first), nor one of its directories (shortest first), nor
    /// below it (last); and the writes that say a name is below each of its directories.
    fn guard(&self, name: &RefName) -> (Vec<Cond>, Vec<Write>) {
        let dirs: Vec<&str> = name.dirs().collect();
        let mut conditions = vec![Cond::Absent(self.key(name.as_str()))];
        conditions.extend(dirs.iter().map(|dir| Cond::Absent(self.key(dir))));
        conditions.push(Cond::Absent(self.dir_key(name.as_str())));
        let writes = dirs
            .iter()
            .map(|dir| Write::Put(self.dir_key(dir), DIR_VALUE.to_vec()))
            .collect();
        (conditions, writes)
    }

    /// What a making of `name` met, from the conditions of its [`guard`](Self::guard) that
    /// `failed`: `None` if the name is there, else the name it clashes with.
    async fn in_the_way<E: Env, O: ObjectBackend, M: MetaBackend>(
        &self,
        engine: &Engine<E, O, M>,
        name: &RefName,
        failed: &[usize],
    ) -> Result<Option<RefName>, Error> {
        let dirs: Vec<&str> = name.dirs().collect();
        match failed.first() {
            None | Some(0) => Ok(None),
            Some(&at) if at <= dirs.len() => {
                let dir = dirs[at - 1];
                RefName::new(dir)
                    .map(Some)
                    .map_err(|_| Error::damaged(Damage::NameKey { key: self.key(dir) }))
            }
            Some(_) => self.below(engine, name).await.map(Some),
        }
    }

    /// The first name below the directory `name`.
    async fn below<E: Env, O: ObjectBackend, M: MetaBackend>(
        &self,
        engine: &Engine<E, O, M>,
        name: &RefName,
    ) -> Result<RefName, Error> {
        let prefix = [self.prefix, name.as_str().as_bytes(), b"/"].concat();
        let read = engine
            .meta
            .scan(KeyRange::prefix(&prefix), 1)
            .await
            .map_err(Error::meta)?;
        match read.value.into_iter().next() {
            Some((key, _)) => self.name_of(key),
            None => Err(Error::damaged(Damage::Directory {
                key: self.dir_key(name.as_str()),
            })),
        }
    }

    /// The name in `key`, a key of the set.
    fn name_of(&self, key: Vec<u8>) -> Result<RefName, Error> {
        let name = key
            .strip_prefix(self.prefix)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .and_then(|text| RefName::new(text).ok());
        name.ok_or_else(|| Error::damaged(Damage::NameKey { key }))
    }

    /// A page of the names of the set after `after`, of at most `limit` (cut to a page),
    /// each with its key and its entry; and whether more follow. One scan, of the page and
    /// one more key.
    async fn page<E: Env, O: ObjectBackend, M: MetaBackend>(
        &self,
        engine: &Engine<E, O, M>,
        after: Option<&RefName>,
        limit: usize,
    ) -> Result<(Vec<(RefName, Vec<u8>, urd_meta::Entry)>, bool), Error> {
        let limit = page_limit(limit)?;
        let mut range = KeyRange::prefix(self.prefix);
        if let Some(after) = after {
            range = range.after(&self.key(after.as_str()));
        }
        let read = engine
            .meta
            .scan(range, limit + 1)
            .await
            .map_err(Error::meta)?;
        let more = read.value.len() > limit;
        let page = read
            .value
            .into_iter()
            .take(limit)
            .map(|(key, entry)| Ok((self.name_of(key.clone())?, key, entry)))
            .collect::<Result<_, Error>>()?;
        Ok((page, more))
    }
}

/// The ref of `key`, from its entry.
pub(crate) fn decode(key: &[u8], entry: &urd_meta::Entry) -> Result<Ref, Error> {
    let (head, rules) = decode_ref(key, &entry.value)?;
    Ok(Ref {
        head,
        rules,
        version: entry.version,
    })
}

/// The ref `name`, if there is one: one read.
pub(crate) async fn reference<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &RefName,
) -> Result<Option<Ref>, Error> {
    let key = ref_key(name);
    let read = engine.meta.get(&key).await.map_err(Error::meta)?;
    read.value.map(|entry| decode(&key, &entry)).transpose()
}

/// A page of the refs after `after`, of at most `limit`.
pub(crate) async fn refs<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    after: Option<&RefName>,
    limit: usize,
) -> Result<RefsPage, Error> {
    let (page, more) = REFS.page(engine, after, limit).await?;
    let refs = page
        .into_iter()
        .map(|(name, key, entry)| Ok((name, decode(&key, &entry)?)))
        .collect::<Result<_, Error>>()?;
    Ok(RefsPage { refs, more })
}

/// Commits a making, a move or a change of the rules of the ref `name`: `conditions`, the
/// write of the ref `put`, the entry of its log, `entry`, and `writes` besides, in one
/// transaction.
async fn commit<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &RefName,
    conditions: Vec<Cond>,
    put: Write,
    entry: Vec<u8>,
    mut writes: Vec<Write>,
) -> Result<Outcome, Error> {
    let log = Write::Append {
        prefix: ref_log_prefix(name),
        value: entry,
    };
    writes.insert(0, put);
    if planted!(engine, RefLogApart) {
        let outcome = engine
            .meta
            .txn(Txn::new(conditions, writes))
            .await
            .map_err(Error::meta)?;
        if let Outcome::Committed { .. } = outcome {
            engine
                .meta
                .txn(Txn::new(Vec::new(), vec![log]))
                .await
                .map_err(Error::meta)?;
        }
        return Ok(outcome);
    }
    writes.push(log);
    engine
        .meta
        .txn(Txn::new(conditions, writes))
        .await
        .map_err(Error::meta)
}

/// Makes the ref `name` at `head` with `rules`. See
/// [`RepoApi::make_ref`](crate::RepoApi::make_ref).
pub(crate) async fn make_ref<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &RefName,
    head: ChangesetId,
    rules: RefRules,
) -> Result<Ref, Error> {
    let rules = kept(rules)?;
    // A ref names only what the permanent store holds: never a workspace's bubble. Named
    // by a caller in a workspace, its work is promoted first.
    if !Box::pin(promote::for_ref(engine, head)).await? {
        return Err(Error::Refused(Refusal::UnknownChangeset(head)));
    }
    Box::pin(refuse_conflicted(engine, head)).await?;
    let (conditions, writes) = REFS.guard(name);
    let put = Write::Put(ref_key(name), encode_ref(head, &rules));
    let made = RefMove {
        before: None,
        after: head,
        millis: engine.millis(),
        cause: RefCause::Made,
    };
    match commit(engine, name, conditions, put, made.encode(), writes).await? {
        Outcome::Committed { revision } => Ok(Ref {
            head,
            rules,
            version: revision,
        }),
        Outcome::Conflict { failed } => match REFS.in_the_way(engine, name, &failed).await? {
            Some(other) => Err(Error::Refused(Refusal::RefClash {
                name: name.clone(),
                other,
            })),
            // Made already: as this call would have made it, its answer lost, or otherwise.
            None => match reference(engine, name).await? {
                Some(now) if now.head == head && now.rules == rules => Ok(now),
                now => Err(Error::RefMoved { now }),
            },
        },
    }
}

/// Refuses a ref at `head`, a known changeset, if its tree or an ancestor's holds conflicts:
/// a ref would take them, and they live in workspaces alone.
async fn refuse_conflicted<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    head: ChangesetId,
) -> Result<(), Error> {
    match crate::conflicted::conflicted(engine, head).await? {
        Some((changeset, paths)) => Err(Error::Refused(Refusal::Conflicted { changeset, paths })),
        None => Ok(()),
    }
}

/// Moves the ref `name` to `to` if it is at version `expected`. See
/// [`RepoApi::move_ref`](crate::RepoApi::move_ref).
pub(crate) async fn move_ref<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &RefName,
    to: ChangesetId,
    expected: u64,
) -> Result<Ref, Error> {
    // A ref names only what the permanent store holds: never a workspace's bubble. Named
    // by a caller in a workspace, its work is promoted first.
    if !Box::pin(promote::for_ref(engine, to)).await? {
        return Err(Error::Refused(Refusal::UnknownChangeset(to)));
    }
    Box::pin(refuse_conflicted(engine, to)).await?;
    let Some(now) = reference(engine, name).await? else {
        return Err(Error::RefMoved { now: None });
    };
    // There already: moved by this call, its answer lost, or by another.
    if now.head == to {
        return Ok(now);
    }
    let unconditional = planted!(engine, RefMoveWithoutCondition);
    if now.version != expected && !unconditional {
        return Err(Error::RefMoved { now: Some(now) });
    }
    // Its rules of lands are checked by a land alone.
    if now.rules.has_land_rules() {
        return Err(Error::Refused(Refusal::RefRules(
            RefRulesRefusal::LandsOnly { name: name.clone() },
        )));
    }
    if now.rules.moves == Moves::Forward && !is_ancestor(engine, now.head, to).await? {
        return Err(Error::Refused(Refusal::NotForward {
            name: name.clone(),
            head: now.head,
            to,
        }));
    }
    let key = ref_key(name);
    let conditions = if unconditional {
        Vec::new()
    } else {
        vec![Cond::VersionEq(key.clone(), expected)]
    };
    let put = Write::Put(key, encode_ref(to, &now.rules));
    let moved = RefMove {
        before: Some(now.head),
        after: to,
        millis: engine.millis(),
        cause: RefCause::Moved,
    };
    match commit(engine, name, conditions, put, moved.encode(), Vec::new()).await? {
        Outcome::Committed { revision } => Ok(Ref {
            head: to,
            rules: now.rules,
            version: revision,
        }),
        Outcome::Conflict { .. } => match reference(engine, name).await? {
            Some(now) if now.head == to => Ok(now),
            now => Err(Error::RefMoved { now }),
        },
    }
}

/// `rules` as a ref keeps them, the paths of its approvals and the users of its rules in
/// their order, each once; or the refusal of a bound they break.
fn kept(mut rules: RefRules) -> Result<RefRules, Error> {
    let refused = |why| Err(Error::Refused(Refusal::RefRules(why)));
    if let Some(tested) = &mut rules.tested {
        kept_users(&mut tested.by)?;
        if tested.by.is_empty() {
            return refused(RefRulesRefusal::NoTesters);
        }
    }
    if let Some(approvals) = &mut rules.approvals {
        kept_users(&mut approvals.approvers)?;
        if approvals.count == 0 || approvals.count > MAX_APPROVALS {
            return refused(RefRulesRefusal::Approvals {
                count: approvals.count,
                max: MAX_APPROVALS,
            });
        }
        approvals.paths.sort();
        approvals.paths.dedup();
        if approvals.paths.len() > MAX_APPROVAL_PATHS {
            return refused(RefRulesRefusal::TooManyPaths {
                count: approvals.paths.len(),
                max: MAX_APPROVAL_PATHS,
            });
        }
        kept_approve_by(&mut approvals.by)?;
    }
    // Bounded so, with kinds, paths and users bounded, the ref's value stays far below the
    // largest value of the store.
    Ok(rules)
}

/// `by`, the entries of a rule of who approves, the one for everyone first, then by user,
/// each with its models in their order, each once; or the refusal of a user's name that
/// breaks the rules of a user, a user named twice, more than [`MAX_RULE_USERS`] users, more
/// than [`MAX_RULE_MODELS`] models in an entry, or models for a person.
fn kept_approve_by(by: &mut [ApproveBy]) -> Result<(), Error> {
    let refused = |why| Err(Error::Refused(Refusal::RefRules(why)));
    for entry in by.iter_mut() {
        if let Some(user) = entry.user.as_ref().filter(|user| !is_user_name(user)) {
            return refused(RefRulesRefusal::BadUser { user: user.clone() });
        }
        entry.models.sort();
        entry.models.dedup();
        if entry.models.len() > MAX_RULE_MODELS {
            return refused(RefRulesRefusal::TooManyModels {
                count: entry.models.len(),
                max: MAX_RULE_MODELS,
            });
        }
        if entry.approver == Approver::Person && !entry.models.is_empty() {
            return refused(RefRulesRefusal::ModelsForPerson {
                user: entry.user.clone(),
            });
        }
    }
    by.sort_by(|a, b| a.user.cmp(&b.user));
    if let Some(twice) = by.windows(2).find(|pair| pair[0].user == pair[1].user) {
        return refused(RefRulesRefusal::TwiceInApproveBy {
            user: twice[0].user.clone(),
        });
    }
    let users = by.iter().filter(|entry| entry.user.is_some()).count();
    if users > MAX_RULE_USERS {
        return refused(RefRulesRefusal::TooManyUsers {
            count: users,
            max: MAX_RULE_USERS,
        });
    }
    Ok(())
}

/// `users`, the users a rule names, in their order, each once; or the refusal of a name
/// that breaks the rules of a user, or of more than [`MAX_RULE_USERS`].
fn kept_users(users: &mut Vec<String>) -> Result<(), Error> {
    let refused = |why| Err(Error::Refused(Refusal::RefRules(why)));
    if let Some(bad) = users.iter().find(|user| !is_user_name(user)) {
        return refused(RefRulesRefusal::BadUser { user: bad.clone() });
    }
    users.sort();
    users.dedup();
    if users.len() > MAX_RULE_USERS {
        return refused(RefRulesRefusal::TooManyUsers {
            count: users.len(),
            max: MAX_RULE_USERS,
        });
    }
    Ok(())
}

/// Sets the rules of the ref `name` to `rules` if it is at version `expected`. See
/// [`RepoApi::set_ref_rules`](crate::RepoApi::set_ref_rules).
pub(crate) async fn set_ref_rules<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &RefName,
    rules: RefRules,
    expected: u64,
) -> Result<Ref, Error> {
    let rules = kept(rules)?;
    let Some(now) = reference(engine, name).await? else {
        return Err(Error::RefMoved { now: None });
    };
    // As they are already: set by this call, its answer lost, or by another.
    if now.rules == rules {
        return Ok(now);
    }
    if now.version != expected {
        return Err(Error::RefMoved { now: Some(now) });
    }
    let key = ref_key(name);
    let conditions = vec![Cond::VersionEq(key.clone(), expected)];
    let put = Write::Put(key, encode_ref(now.head, &rules));
    let change = RefRulesChange {
        head: now.head,
        millis: engine.millis(),
        previous: now.version,
        by: engine.actor().map(str::to_owned),
        before: now.rules,
        after: rules.clone(),
    };
    match commit(engine, name, conditions, put, change.encode(), Vec::new()).await? {
        Outcome::Committed { revision } => Ok(Ref {
            head: now.head,
            rules,
            version: revision,
        }),
        Outcome::Conflict { .. } => match reference(engine, name).await? {
            Some(now) if now.rules == rules => Ok(now),
            now => Err(Error::RefMoved { now }),
        },
    }
}

/// The tag `name`, if there is one: one read.
pub(crate) async fn tag<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &RefName,
) -> Result<Option<Tag>, Error> {
    let key = tag_key(name);
    let read = engine.meta.get(&key).await.map_err(Error::meta)?;
    Ok(read
        .value
        .map(|entry| decode_tag(&key, &entry.value))
        .transpose()?)
}

/// A page of the tags after `after`, of at most `limit`.
pub(crate) async fn tags<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    after: Option<&RefName>,
    limit: usize,
) -> Result<TagsPage, Error> {
    let (page, more) = TAGS.page(engine, after, limit).await?;
    let tags = page
        .into_iter()
        .map(|(name, key, entry)| Ok((name, decode_tag(&key, &entry.value)?)))
        .collect::<Result<_, Error>>()?;
    Ok(TagsPage { tags, more })
}

/// A page of the tags after `after`, of at most `limit`, each with the changeset it names,
/// read from the head of its value only. See
/// [`RepoApi::tag_changesets`](crate::RepoApi::tag_changesets).
pub(crate) async fn tag_changesets<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    after: Option<&RefName>,
    limit: usize,
) -> Result<TagChangesetsPage, Error> {
    let (page, more) = TAGS.page(engine, after, limit).await?;
    let tags = page
        .into_iter()
        .map(|(name, key, entry)| Ok((name, decode_tag_changeset(&key, &entry.value)?)))
        .collect::<Result<_, Error>>()?;
    Ok(TagChangesetsPage { tags, more })
}

/// Makes the tag `name`, `tag`, unless it is there with that value. See
/// [`RepoApi::make_tag`](crate::RepoApi::make_tag).
pub(crate) async fn make_tag<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &RefName,
    made: Tag,
) -> Result<(), Error> {
    let value = encode_tag(&made);
    let max = Limits::default().max_value_len;
    if value.len() > max {
        return Err(Error::Refused(Refusal::TagTooLarge {
            len: value.len(),
            max,
        }));
    }
    // A tag names only what the permanent store holds: never a workspace's bubble. Named
    // by a caller in a workspace, its work is promoted first.
    if !Box::pin(promote::for_ref(engine, made.changeset)).await? {
        return Err(Error::Refused(Refusal::UnknownChangeset(made.changeset)));
    }
    // A tag names a changeset with its ancestors, as a ref does.
    Box::pin(refuse_conflicted(engine, made.changeset)).await?;
    let (conditions, mut writes) = TAGS.guard(name);
    let put = Write::Put(tag_key(name), value);
    writes.push(put.clone());
    let failed = match engine
        .meta
        .txn(Txn::new(conditions, writes))
        .await
        .map_err(Error::meta)?
    {
        Outcome::Committed { .. } => return Ok(()),
        Outcome::Conflict { failed } => failed,
    };
    if let Some(other) = TAGS.in_the_way(engine, name, &failed).await? {
        return Err(Error::Refused(Refusal::TagClash {
            name: name.clone(),
            other,
        }));
    }
    if planted!(engine, TagOverwritten) {
        engine
            .meta
            .txn(Txn::new(Vec::new(), vec![put]))
            .await
            .map_err(Error::meta)?;
        return Ok(());
    }
    // Made already: as this call would have made it, its answer lost, or otherwise.
    match tag(engine, name).await? {
        Some(there) if there == made => Ok(()),
        Some(there) => Err(Error::Refused(Refusal::TagExists {
            name: name.clone(),
            there: Box::new(there),
        })),
        // A tag is never removed: a store that says it is there, then not, contradicts
        // itself. Asking again is safe.
        None => Err(contradiction(&tag_key(name))),
    }
}

/// The failure of a metadata store that held a condition on `key` broken, then read no
/// value there: a key of a ref, a tag or a declaration is never removed.
pub(crate) fn contradiction(key: &[u8]) -> Error {
    Error::meta(MetaError::Internal(format!(
        "\"{}\" was there to a condition, then not to a read",
        key.escape_ascii()
    )))
}
