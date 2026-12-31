//! `urd publish [REMOTE]`: a local repository sent to a server, checked there, then used
//! through it.
//!
//! 1. The remote is the one named, or the repository's only one; a repository that has a
//!    server already is `already-remote`.
//! 2. The history to send is every changeset reachable from the refs, the tags and the
//!    head of the working copy, parents first. The server says which it holds already
//!    (`Has` of the service of objects); for the others, the contents and the nodes of
//!    their lists of file changes that it lacks are sent through `Put`, each as the
//!    compressed frame the local store holds, in batches, several at once.
//! 3. The changesets the server lacks are made known (`put_changesets`), parents first, in
//!    batches.
//! 4. The sources of imports are declared, and their maps written, but for the entries
//!    the server has already.
//! 5. Each ref is made on the server, or moved forward there, by the version read; each tag
//!    is made. `main`, or the ref `--ref` names, is made at the head of the working copy if
//!    the repository has no ref of that name.
//! 6. The check: every ref's head on the server must be the same changeset, with the same
//!    root tree, as here, and every tag the same; `not-published` otherwise, and the
//!    repository stays local.
//! 7. The workspace the working copy follows from then on is made on the server, at the
//!    head of the working copy: one of the user's own, named `<user>-<folder>` (numbered if
//!    a workspace has the name), or the one `--workspace` names, followed as it is if it is
//!    there at that head (`workspace-exists` at another). With `--ref`, the working copy
//!    follows the ref instead.
//! 8. Only then does it become remote: the checkout of the working copy is written (the
//!    workspace or the ref, at the head of the working copy), then the configuration names
//!    the remote as the repository's server. The store stays, as the cache: everything in
//!    it is on the server.
//!
//! A publish that stopped anywhere is finished by running it again: what the server holds
//! is not sent again.
//!
//! The answer is the document `urd.publish.v1`: the remote and its URL, the changesets
//! (all of them, and those sent), the objects sent and their bytes, the refs and tags, the
//! ref made at the head, the workspace the working copy follows if it follows one, and the
//! changeset it is at.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use urd_engine::{
    ChangesetRefusal, Engine, Error, MAX_BATCH, MAX_CALL_BYTES, MAX_ENTRIES, MAX_ITEMS, MAX_PAGE,
    Moves, Ref, RefName, RefRules, Refusal, RepoApi, SourceId, Tag, WorkspaceName,
};
use urd_env::Env;
use urd_meta::MetaBackend;
use urd_rpc::{MAX_OBJECT_IDS, ObjectsClient, RemoteClient};
use urd_store::ObjectBackend;
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChange, FileChangeList, FileChanges};
use urd_types::frame;
use urd_types::id::ChangesetId;
use urd_types::object::{Object as _, ObjectType};

use crate::checkout::{self, Checkout, Follows};
use crate::cli::PublishArgs;
use crate::commands::remote::{remotes_of, unknown_remote, write_remotes};
use crate::commands::ws::{personal, workspace_failure};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::output::{Answer, Document};
use crate::progress::{self, Line};
use crate::remote::{objects_failure, root_tree_key};
use crate::repo::{self, engine_failure, store_dir};
use crate::repository::Location;
use crate::url::RepoUrl;

/// How many calls of `Put` run at once.
const PUTS_AT_ONCE: usize = 4;

/// How many objects a task reads from the store before it hands them on.
const READ_CHUNK: usize = 128;

/// How many tasks read objects from the store at once.
const READS_AT_ONCE: usize = 8;

/// How many changesets a wave holds: the objects of the next wave are sent while the server
/// makes one known.
const WAVE: usize = 128;

/// The answer of `urd publish`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Published {
    /// The remote.
    pub remote: String,
    /// Its URL.
    pub url: String,
    /// The changesets of the history.
    pub changesets: u64,
    /// Those of them sent: the others the server held already.
    pub changesets_sent: u64,
    /// The objects sent: contents and nodes of lists of file changes.
    pub objects_sent: u64,
    /// The bytes of their frames.
    pub bytes_sent: u64,
    /// The entries of the maps of imports written: which changeset each commit of another
    /// system became.
    pub mapped: u64,
    /// The refs on the server, checked.
    pub refs: u64,
    /// The tags on the server, checked.
    pub tags: u64,
    /// The ref made at the head of the working copy if missing: the one the working copy
    /// follows when it follows a ref.
    pub reference: String,
    /// The workspace the working copy follows, if it follows one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The changeset the working copy is at, if any.
    pub at: Option<String>,
}

impl Document for Published {
    const SCHEMA: &'static str = "urd.publish.v1";
}

impl Answer for Published {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(
            out,
            "published to {} ({}): {} changesets, {} sent; {} objects sent, {}",
            self.remote,
            self.url,
            self.changesets,
            self.changesets_sent,
            self.objects_sent,
            progress::size(self.bytes_sent)
        )?;
        if self.mapped > 0 {
            writeln!(out, "mapped {} commits of imports", self.mapped)?;
        }
        let following = match &self.workspace {
            Some(workspace) => format!("workspace {workspace}"),
            None => self.reference.clone(),
        };
        writeln!(
            out,
            "checked {} refs and {} tags on the server: the repository works through it now, \
             following {following}",
            self.refs, self.tags
        )
    }
}

/// Runs `urd publish`, a line of progress on `err` at a terminal.
///
/// # Errors
///
/// `already-remote`; `unknown-remote`; `usage` for a ref's name that is not one;
/// `not-published` if the check fails; the failures of the server and of the store.
pub async fn run<E: Env>(
    args: &PublishArgs,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Published, Failure> {
    let location = context.repository().await?;
    let env = context.env().clone();
    let remotes = remotes_of(&env, &location).await?;
    if let Some(server) = &remotes.server {
        let url = remotes.remotes.get(server).cloned().unwrap_or_default();
        return Err(Failure::new(
            format!("the repository works through {server} already, {url}"),
            Some("a repository is published once".to_owned()),
            Details::AlreadyRemote {
                remote: server.clone(),
                url,
            },
        ));
    }
    let name = match &args.remote {
        Some(name) => name.clone(),
        None if remotes.remotes.len() == 1 => {
            remotes.remotes.keys().next().cloned().unwrap_or_default()
        }
        None => return Err(unknown_remote(None, &remotes)),
    };
    let Some(text) = remotes.remotes.get(&name) else {
        return Err(unknown_remote(Some(&name), &remotes));
    };
    let url = RepoUrl::parse(text)?;
    let given = args.reference.as_deref().unwrap_or(MAIN);
    let reference = RefName::new(given).map_err(|error| {
        Failure::new(
            format!("{given:?} is not a ref's name: {error}"),
            Some("`urd help publish` tells what it accepts".to_owned()),
            Details::Usage {
                problem: "invalid-value",
                argument: Some("--ref".to_owned()),
                value: Some(given.to_owned()),
                suggestions: Vec::new(),
            },
        )
    })?;
    let fallback = context.identity().await.ok().map(|person| person.name);
    let followed = checkout::followed(&env, &location).await?;
    let client = repo::client(context, &url).await?;
    let terminal = context.stderr_is_terminal();
    let repo = repo::open(&env, &location).await?;
    let mut line = Line::new(err, terminal);
    let sent = publish(
        &repo.engine,
        &repo.local,
        &client,
        &reference,
        &followed,
        &location,
        &mut line,
    )
    .await;
    line.end();
    let finished = match sent {
        Ok(sent) => {
            let wanted = Wanted {
                reference: args.reference.is_some().then(|| reference.clone()),
                workspace: args.workspace.clone(),
                fallback,
            };
            let follows = following(&client, &location, &wanted, sent.base).await;
            match follows {
                Ok((follows, version)) => {
                    let at = At { follows, version };
                    finish(&env, &repo, &location, &name, &remotes, at, sent).await
                }
                Err(failure) => Err(failure),
            }
        }
        Err(failure) => Err(failure),
    };
    repo.close(context).await;
    let (sent, base, follows) = finished?;
    if sent.unmapped > 0 {
        context.warn(format!(
            "{} entries of the maps of imports name changesets that no ref, tag or the working \
             copy reaches: they were not published",
            sent.unmapped
        ));
    }
    Ok(Published {
        remote: name,
        url: url.to_string(),
        changesets: sent.changesets,
        changesets_sent: sent.changesets_sent,
        objects_sent: sent.objects_sent.load(Ordering::Relaxed),
        bytes_sent: sent.bytes_sent.load(Ordering::Relaxed),
        mapped: sent.mapped,
        refs: sent.refs,
        tags: sent.tags,
        reference: reference.to_string(),
        workspace: follows.workspace().map(ToString::to_string),
        at: base.map(|base| base.to_string()),
    })
}

/// The ref made at the head of the working copy when the repository has none of that name,
/// unless `--ref` names another.
const MAIN: &str = "main";

/// What the working copy is to follow once published, as the line asks.
struct Wanted {
    /// The ref `--ref` names, if it names one.
    reference: Option<RefName>,
    /// The workspace `--workspace` names, if it names one.
    workspace: Option<WorkspaceName>,
    /// The user of a workspace of the user's own, if the server knows no one.
    fallback: Option<String>,
}

/// What the published working copy follows, and its checkout's version.
struct At {
    /// The workspace or the ref.
    follows: Follows,
    /// The version of the workspace at the head, or 0 for a ref.
    version: u64,
}

/// What the working copy at `location`, published through `client` at `base`, follows, as
/// `wanted` says, with the version its checkout starts at: the workspace made or found on
/// the server at `base`, or the ref.
///
/// # Errors
///
/// `workspace-exists` for a workspace `--workspace` names that is at another head; the
/// failures of the server.
async fn following(
    client: &RemoteClient,
    location: &Location,
    wanted: &Wanted,
    base: Option<ChangesetId>,
) -> Result<(Follows, u64), Failure> {
    if let Some(reference) = &wanted.reference {
        return Ok((Follows::Ref(reference.clone()), 0));
    }
    let Some(name) = &wanted.workspace else {
        let fallback = wanted.fallback.clone();
        let (name, info) = personal(client, location, fallback, (base, None), true).await?;
        return Ok((Follows::Workspace(name), info.version));
    };
    let info = match client.make_workspace(name, base, None).await {
        Ok(info) => info,
        Err(Error::Refused(Refusal::WorkspaceExists { owner, .. })) => {
            let info = client
                .workspace_info(name)
                .await
                .map_err(|error| engine_failure(&error, location))?;
            match info {
                Some(info) if info.head == base => info,
                _ => {
                    let at = info
                        .and_then(|info| info.head)
                        .map_or_else(|| "no changeset".to_owned(), |head| head.to_string());
                    let whose = owner
                        .as_deref()
                        .map_or_else(String::new, |owner| format!(", {owner}'s,"));
                    return Err(Failure::new(
                        format!(
                            "there is a workspace {name} already{whose} at {at}, and the \
                             working copy is elsewhere"
                        ),
                        Some(
                            "publish to a workspace of another name; the repository stays local"
                                .to_owned(),
                        ),
                        Details::WorkspaceExists {
                            workspace: name.to_string(),
                            owner,
                        },
                    ));
                }
            }
        }
        Err(error) => return Err(workspace_failure(&error, name, location)),
    };
    Ok((Follows::Workspace(name.clone()), info.version))
}

/// What a publish sent and checked.
#[derive(Debug, Default)]
pub struct Sent {
    /// The changesets of the history.
    pub changesets: u64,
    /// Those of them sent.
    pub changesets_sent: u64,
    /// The objects sent.
    pub objects_sent: AtomicU64,
    /// The bytes of their frames.
    pub bytes_sent: AtomicU64,
    /// The changesets made known so far.
    pub made: AtomicU64,
    /// The refs checked.
    pub refs: u64,
    /// The tags checked.
    pub tags: u64,
    /// The entries of the maps of imports written.
    pub mapped: u64,
    /// The entries of the maps of imports left out: their changesets are not in the history.
    pub unmapped: u64,
    /// The head of the working copy.
    pub base: Option<ChangesetId>,
    /// The heads of the refs, and the head of the working copy: their root trees go to the
    /// cache.
    pub heads: BTreeSet<ChangesetId>,
}

/// Makes the repository at `location` remote, once published: the root trees of its heads
/// recorded in the cache, its checkout written, at `at`, then its configuration naming the
/// remote `name` as its server.
async fn finish<E: Env, M: MetaBackend>(
    env: &E,
    repo: &repo::Repo<E, M>,
    location: &Location,
    name: &str,
    remotes: &crate::config::Remotes,
    at: At,
    sent: Sent,
) -> Result<(Sent, Option<ChangesetId>, Follows), Failure> {
    let failed = |error: Error| engine_failure(&error, location);
    for &head in &sent.heads {
        let tree = repo.engine.root_tree(head).await.map_err(failed)?;
        let recorded = repo
            .local
            .set_record(root_tree_key(head), tree.hash().as_bytes().to_vec())
            .await;
        if let Err(error) = recorded
            && !matches!(error, urd_store::StoreError::RecordConflict { .. })
        {
            return Err(Failure::system(
                format!("can't record a root tree in the cache: {error}"),
                &store_dir(location),
                &error,
            ));
        }
    }
    let base = sent.base;
    let checkout = Checkout {
        base,
        version: at.version,
        ..Checkout::new(at.follows.clone())
    };
    checkout::write(env, location, &checkout).await?;
    let mut remotes = remotes.clone();
    remotes.server = Some(name.to_owned());
    write_remotes(env, location, remotes).await?;
    Ok((sent, base, at.follows))
}

/// Sends the repository whose engine is `api` and whose store is `local` through `client`,
/// and checks it there, as the steps 2 to 6 of the [module documentation](self) say; the
/// head of the working copy is that of the workspace `followed`.
///
/// # Errors
///
/// `not-published` if the check fails; the failures of the server and of the store.
pub async fn publish<E: Env, B: ObjectBackend, M: MetaBackend>(
    api: &Engine<E, B, M>,
    local: &B,
    client: &RemoteClient,
    reference: &RefName,
    followed: &WorkspaceName,
    location: &Location,
    line: &mut Line<'_>,
) -> Result<Sent, Failure> {
    let failed = |error: Error| engine_failure(&error, location);
    let objects = client.objects();
    let mut sent = Sent::default();

    // The heads.
    let mut refs = all_refs(api).await.map_err(failed)?;
    let tags = all_tags(api).await.map_err(failed)?;
    let base = api
        .workspace(followed)
        .await
        .map_err(failed)?
        .and_then(|workspace| workspace.head);
    sent.base = base;
    if let Some(base) = base
        && !refs.contains_key(reference)
    {
        refs.insert(
            reference.clone(),
            Ref {
                head: base,
                rules: RefRules {
                    moves: Moves::Forward,
                    ..RefRules::default()
                },
                version: 0,
            },
        );
    }
    let mut heads: BTreeSet<ChangesetId> = refs.values().map(|r| r.head).collect();
    heads.extend(tags.values().map(|tag| tag.changeset));
    heads.extend(base);
    sent.heads = refs.values().map(|r| r.head).chain(base).collect();

    // The history, parents first.
    line.show("reading the history");
    let history = history(api, &heads.iter().copied().collect::<Vec<_>>())
        .await
        .map_err(failed)?;
    sent.changesets = history.len() as u64;
    let held = known_on_server(client, &history).await.map_err(failed)?;
    let missing: Vec<&(ChangesetId, Changeset)> = history
        .iter()
        .zip(&held)
        .filter(|(_, held)| !**held)
        .map(|(changeset, _)| changeset)
        .collect();

    // Their objects and them, a wave at a time: the objects of a wave are sent while the
    // server makes the wave before known.
    line.show(&format!("reading what {} changesets hold", missing.len()));
    let waves = waves_of(local, &objects, &missing).await.map_err(failed)?;
    let total: usize = waves.iter().map(|(_, ids)| ids.len()).sum();
    let describe = || {
        format!(
            "sent {} of {total} objects, {}; made {} of {} changesets known",
            sent.objects_sent.load(Ordering::Relaxed),
            progress::size(sent.bytes_sent.load(Ordering::Relaxed)),
            sent.made.load(Ordering::Relaxed),
            missing.len()
        )
    };
    let sending = send_waves(client, local, &objects, &waves, &sent);
    line.during(sending, describe).await.map_err(failed)?;
    sent.changesets_sent = missing.len() as u64;

    // The sources and their maps.
    line.show("writing the maps of the imports");
    let known: BTreeSet<ChangesetId> = history.iter().map(|(id, _)| *id).collect();
    let (mapped, skipped) = send_maps(api, client, &known).await.map_err(failed)?;
    sent.mapped = mapped;
    sent.unmapped = skipped;

    // The refs and the tags, then the check.
    line.show("making the refs and the tags");
    put_names(client, &refs, &tags).await.map_err(|e| match e {
        Named::Failed(error) => failed(error),
        Named::Elsewhere(names) => not_published(names, "are elsewhere on the server already"),
    })?;
    line.show("checking the refs on the server");
    check(api, client, &refs, &tags)
        .await
        .map_err(|e| match e {
            Named::Failed(error) => failed(error),
            Named::Elsewhere(names) => not_published(names, "are not on the server as here"),
        })?;
    sent.refs = refs.len() as u64;
    sent.tags = tags.len() as u64;
    Ok(sent)
}

/// Why refs or tags could not be put on the server, or checked there.
enum Named {
    /// A call failed.
    Failed(Error),
    /// These are elsewhere on the server.
    Elsewhere(Vec<String>),
}

impl From<Error> for Named {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

/// Makes each of `refs` on the server, or moves it forward there, and makes each of
/// `tags`.
async fn put_names(
    client: &RemoteClient,
    refs: &BTreeMap<RefName, Ref>,
    tags: &BTreeMap<RefName, Tag>,
) -> Result<(), Named> {
    let mut elsewhere = Vec::new();
    for (name, here) in refs {
        if !put_ref(client, name, here).await? {
            elsewhere.push(name.to_string());
        }
    }
    for (name, tag) in tags {
        match client.tag(name).await? {
            None => match client.make_tag(name, tag.clone()).await {
                Ok(()) => {}
                Err(Error::RefMoved { .. }) => elsewhere.push(name.to_string()),
                Err(error) => return Err(error.into()),
            },
            Some(there) if there == *tag => {}
            Some(_) => elsewhere.push(name.to_string()),
        }
    }
    if elsewhere.is_empty() {
        Ok(())
    } else {
        Err(Named::Elsewhere(elsewhere))
    }
}

/// Checks that each of `refs` is on the server at the same changeset, with the same root
/// tree, as in `api`, and each of `tags` the same.
async fn check<A: RepoApi>(
    api: &A,
    client: &RemoteClient,
    refs: &BTreeMap<RefName, Ref>,
    tags: &BTreeMap<RefName, Tag>,
) -> Result<(), Named> {
    let mut wrong = Vec::new();
    for (name, here) in refs {
        let same = match client.reference(name).await? {
            Some(there) if there.head == here.head => {
                client.root_tree(here.head).await? == api.root_tree(here.head).await?
            }
            _ => false,
        };
        if !same {
            wrong.push(name.to_string());
        }
    }
    for (name, tag) in tags {
        if client.tag(name).await?.as_ref() != Some(tag) {
            wrong.push(name.to_string());
        }
    }
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(Named::Elsewhere(wrong))
    }
}

/// The failure of a publish whose refs `names` are not on the server as here, as `why` says.
fn not_published(names: Vec<String>, why: &str) -> Failure {
    Failure::new(
        format!(
            "the refs or tags {} {why}: the repository stays local",
            names.join(", ")
        ),
        Some("the server holds another history under these names".to_owned()),
        Details::NotPublished { refs: names },
    )
}

/// Every ref of `api`, by name.
async fn all_refs<A: RepoApi>(api: &A) -> Result<BTreeMap<RefName, Ref>, Error> {
    let mut refs = BTreeMap::new();
    let mut after: Option<RefName> = None;
    loop {
        let page = api.refs(after.as_ref(), MAX_PAGE).await?;
        after = page.refs.last().map(|(name, _)| name.clone());
        refs.extend(page.refs);
        if !page.more || after.is_none() {
            return Ok(refs);
        }
    }
}

/// Every tag of `api`, by name.
async fn all_tags<A: RepoApi>(api: &A) -> Result<BTreeMap<RefName, Tag>, Error> {
    let mut tags = BTreeMap::new();
    let mut after: Option<RefName> = None;
    loop {
        let page = api.tags(after.as_ref(), MAX_PAGE).await?;
        after = page.tags.last().map(|(name, _)| name.clone());
        tags.extend(page.tags);
        if !page.more || after.is_none() {
            return Ok(tags);
        }
    }
}

/// Every changeset reachable from `heads`, parents first.
async fn history<A: RepoApi>(
    api: &A,
    heads: &[ChangesetId],
) -> Result<Vec<(ChangesetId, Changeset)>, Error> {
    let mut all = Vec::new();
    if heads.is_empty() {
        return Ok(all);
    }
    let (mut include, mut exclude) = (heads.to_vec(), Vec::new());
    loop {
        let page = api.history(&include, &exclude, MAX_PAGE).await?;
        all.extend(page.changesets);
        match page.rest {
            Some(rest) => (include, exclude) = (rest.include, rest.exclude),
            None => break,
        }
    }
    // Each comes after its descendants: reversed, each comes after its parents.
    all.reverse();
    Ok(all)
}

/// Whether the server knows each changeset of `history`. A changeset whose object it
/// stores may be unknown to it yet, cut off by a crash between the write of its object and
/// that of its records: it is sent again.
async fn known_on_server(
    client: &RemoteClient,
    history: &[(ChangesetId, Changeset)],
) -> Result<Vec<bool>, Error> {
    let ids: Vec<Hash> = history.iter().map(|(id, _)| id.hash()).collect();
    let mut held = has_all(&client.objects(), &ids)
        .await
        .map_err(objects_failure)?;
    let stored: Vec<usize> = (0..history.len()).filter(|&at| held[at]).collect();
    for batch in stored.chunks(MAX_ITEMS) {
        let ids: Vec<ChangesetId> = batch.iter().map(|&at| history[at].0).collect();
        let known = client.changesets(&ids).await?;
        for (&at, known) in batch.iter().zip(known) {
            held[at] = known.is_some();
        }
    }
    Ok(held)
}

/// Declares each source of `engine` on the server through `client`, and writes the
/// entries of its map that the server lacks and whose changesets `known` holds: how many it
/// wrote, and how many it left out.
async fn send_maps<E: Env, B: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, B, M>,
    client: &RemoteClient,
    known: &BTreeSet<ChangesetId>,
) -> Result<(u64, u64), Error> {
    let (mut written, mut skipped) = (0_u64, 0_u64);
    for (source, config) in engine.sources().await? {
        client.declare_source(&source, config).await?;
        let mut after: Option<SourceId> = None;
        loop {
            let (entries, more) = engine
                .map_page(&source, after.as_ref(), MAX_ENTRIES)
                .await?;
            let Some((last, _)) = entries.last() else {
                break;
            };
            after = Some(last.clone());
            let (entries, left): (Vec<_>, Vec<_>) = entries
                .into_iter()
                .partition(|(_, changeset)| known.contains(changeset));
            skipped += left.len() as u64;
            let ids: Vec<SourceId> = entries.iter().map(|(id, _)| id.clone()).collect();
            let there = if ids.is_empty() {
                Vec::new()
            } else {
                client.mapped_ids(&source, &ids).await?
            };
            let missing: Vec<(SourceId, ChangesetId)> = entries
                .into_iter()
                .zip(there)
                .filter(|(_, there)| there.is_none())
                .map(|(entry, _)| entry)
                .collect();
            if !missing.is_empty() {
                written += missing.len() as u64;
                client.map_ids(&source, missing).await?;
            }
            if !more {
                break;
            }
        }
    }
    Ok((written, skipped))
}

/// Whether the server holds each object of `ids`, asked in calls of at most
/// [`MAX_OBJECT_IDS`].
async fn has_all(
    objects: &ObjectsClient,
    ids: &[Hash],
) -> Result<Vec<bool>, urd_rpc::ObjectsError> {
    let mut held = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(MAX_OBJECT_IDS) {
        held.extend(objects.has(chunk).await?);
    }
    Ok(held)
}

/// Adds to `wanted` the objects `changeset` names that a server needs to make it known:
/// the contents of its file changes, and the nodes of its list of them if the list is
/// sharded, read from `local`.
async fn objects_of<B: ObjectBackend>(
    local: &B,
    changeset: &Changeset,
    wanted: &mut BTreeSet<Hash>,
) -> Result<(), Error> {
    let changes = |map: &BTreeMap<_, FileChange>, wanted: &mut BTreeSet<Hash>| {
        for change in map.values() {
            if let FileChange::Change { content, .. } = change {
                wanted.insert(content.hash());
            }
        }
    };
    match &changeset.file_changes {
        FileChanges::Inline(map) => changes(map, wanted),
        FileChanges::Sharded(top) => {
            let mut nodes = vec![top.hash()];
            while let Some(id) = nodes.pop() {
                if !wanted.insert(id) {
                    continue;
                }
                let stored = local
                    .get(id)
                    .await
                    .map_err(store_error)?
                    .ok_or_else(|| missing_object(id))?;
                let node =
                    FileChangeList::from_bytes(&stored.bytes).map_err(|_| missing_object(id))?;
                match node {
                    FileChangeList::Changes(map) => changes(&map, wanted),
                    FileChangeList::Pointers { pointers, .. } => {
                        nodes.extend(pointers.iter().map(|pointer| pointer.node.hash()));
                    }
                }
            }
        }
    }
    Ok(())
}

/// The error of an object the local store lacks, or holds wrong, though a changeset names it.
fn missing_object(id: Hash) -> Error {
    Error::Failed(urd_engine::Failure::Objects(urd_store::StoreError::Failed(
        std::sync::Arc::new(io::Error::other(format!(
            "the store lacks the object {id}, or holds it wrong, which a changeset names"
        ))),
    )))
}

/// Changesets to make known, parents first, with the objects to send before them.
type Wave<'a> = (&'a [&'a (ChangesetId, Changeset)], Vec<Hash>);

/// The changesets `missing` in waves of at most [`WAVE`], parents first, each with the
/// objects it names first that the server lacks.
async fn waves_of<'a, B: ObjectBackend>(
    local: &B,
    objects: &ObjectsClient,
    missing: &'a [&'a (ChangesetId, Changeset)],
) -> Result<Vec<Wave<'a>>, Error> {
    let mut seen: BTreeSet<Hash> = BTreeSet::new();
    let mut named = Vec::new();
    for wave in missing.chunks(WAVE) {
        let mut wanted = BTreeSet::new();
        for (_, changeset) in wave {
            objects_of(local, changeset, &mut wanted).await?;
        }
        wanted.retain(|id| seen.insert(*id));
        named.push((wave, wanted));
    }
    let all: Vec<Hash> = seen.into_iter().collect();
    let held = has_all(objects, &all).await.map_err(objects_failure)?;
    let held: BTreeSet<Hash> = all
        .into_iter()
        .zip(held)
        .filter_map(|(id, held)| held.then_some(id))
        .collect();
    Ok(named
        .into_iter()
        .map(|(wave, wanted)| {
            let ids = wanted.into_iter().filter(|id| !held.contains(id)).collect();
            (wave, ids)
        })
        .collect())
}

/// Sends `waves`: the objects of the first, then the changesets of each while the objects
/// of the next go, so that a changeset goes only once the objects it names are on the
/// server.
async fn send_waves<B: ObjectBackend>(
    client: &RemoteClient,
    local: &B,
    objects: &ObjectsClient,
    waves: &[Wave<'_>],
    sent: &Sent,
) -> Result<(), Error> {
    let Some((_, first)) = waves.first() else {
        return Ok(());
    };
    send_objects(local, objects, first, sent).await?;
    for (at, (changesets, _)) in waves.iter().enumerate() {
        let next = waves.get(at + 1).map_or(&[][..], |(_, ids)| ids.as_slice());
        let (objects_sent, made) = tokio::join!(
            send_objects(local, objects, next, sent),
            send_changesets(client, local, changesets),
        );
        made?;
        objects_sent?;
        sent.made
            .fetch_add(changesets.len() as u64, Ordering::Relaxed);
    }
    Ok(())
}

/// Sends the objects `ids` from `local` through `objects`, each as the frame the store
/// holds, in batches within the bounds of a call, at most [`PUTS_AT_ONCE`] at once, counted
/// in `sent` as each batch is answered. The frames are read [`READ_CHUNK`] at a time by at
/// most [`READS_AT_ONCE`] tasks, while the calls before them run.
async fn send_objects<B: ObjectBackend>(
    local: &B,
    objects: &ObjectsClient,
    ids: &[Hash],
    sent: &Sent,
) -> Result<(), Error> {
    let mut reading = tokio::task::JoinSet::new();
    let mut running = tokio::task::JoinSet::new();
    let mut chunks = ids.chunks(READ_CHUNK);
    let mut batch: Vec<Vec<u8>> = Vec::new();
    let mut raw = 0_u64;
    loop {
        while reading.len() < READS_AT_ONCE {
            let Some(chunk) = chunks.next() else {
                break;
            };
            let (local, chunk) = (local.clone(), chunk.to_vec());
            reading.spawn(async move { read_frames(&local, &chunk).await });
        }
        let Some(read) = reading.join_next().await else {
            break;
        };
        for (frame, len) in read.map_err(|error| joined(&error))?? {
            if !batch.is_empty() && (batch.len() == MAX_ITEMS || raw + len > MAX_CALL_BYTES) {
                spawn_put(&mut running, objects, std::mem::take(&mut batch));
                raw = 0;
                while running.len() >= PUTS_AT_ONCE {
                    put_done(&mut running, sent).await?;
                }
            }
            batch.push(frame);
            raw += len;
        }
    }
    if !batch.is_empty() {
        spawn_put(&mut running, objects, batch);
    }
    while !running.is_empty() {
        put_done(&mut running, sent).await?;
    }
    Ok(())
}

/// The frames of the objects `ids` in `local`, each with the length of its object whole.
async fn read_frames<B: ObjectBackend>(
    local: &B,
    ids: &[Hash],
) -> Result<Vec<(Vec<u8>, u64)>, Error> {
    let mut frames = Vec::with_capacity(ids.len());
    for &id in ids {
        let frame = local
            .frame(id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| missing_object(id))?;
        let len = frame::decode(&frame)
            .map(|(frame, _)| u64::from(frame.raw_len))
            .map_err(|_| missing_object(id))?;
        frames.push((frame, len));
    }
    Ok(frames)
}

/// Waits for one of the calls `running`, and counts what it sent in `sent`.
async fn put_done(
    running: &mut tokio::task::JoinSet<Result<(u64, u64), Error>>,
    sent: &Sent,
) -> Result<(), Error> {
    if let Some(done) = running.join_next().await {
        let (count, bytes) = done.map_err(|error| joined(&error))??;
        sent.objects_sent.fetch_add(count, Ordering::Relaxed);
        sent.bytes_sent.fetch_add(bytes, Ordering::Relaxed);
    }
    Ok(())
}

/// The error of a task that panicked or was cancelled.
fn joined(error: &tokio::task::JoinError) -> Error {
    store_error(urd_store::StoreError::Failed(std::sync::Arc::new(
        io::Error::other(error.to_string()),
    )))
}

/// Starts a call of `Put` of `frames` in `running`: it gives how many objects it sent, and
/// their bytes.
fn spawn_put(
    running: &mut tokio::task::JoinSet<Result<(u64, u64), Error>>,
    objects: &ObjectsClient,
    frames: Vec<Vec<u8>>,
) {
    let objects = objects.clone();
    running.spawn(async move {
        let count = frames.len() as u64;
        let bytes = frames.iter().map(|frame| frame.len() as u64).sum();
        objects.put(frames).await.map_err(objects_failure)?;
        Ok((count, bytes))
    });
}

/// The error of a store that failed.
fn store_error(error: urd_store::StoreError) -> Error {
    Error::Failed(urd_engine::Failure::Objects(error))
}

/// Makes the changesets `missing` known on the server through `client`, parents first, in
/// batches within the bounds of a call. A changeset whose object the server holds without
/// knowing it, as after a crash between the two, is sent again where a child needs it.
async fn send_changesets<B: ObjectBackend>(
    client: &RemoteClient,
    local: &B,
    missing: &[&(ChangesetId, Changeset)],
) -> Result<(), Error> {
    let encoded: Vec<Vec<u8>> = missing
        .iter()
        .map(|(_, changeset)| changeset.to_bytes())
        .collect();
    let mut start = 0;
    let mut resent = 0;
    while start < encoded.len() {
        let mut end = start;
        let mut bytes = 0_u64;
        while end < encoded.len()
            && end - start < MAX_BATCH
            && (end == start || bytes + encoded[end].len() as u64 <= MAX_CALL_BYTES)
        {
            bytes += encoded[end].len() as u64;
            end += 1;
        }
        match client.put_changesets(encoded[start..end].to_vec()).await {
            Ok(_) => start = end,
            Err(Error::Refused(Refusal::Changeset { why, .. }))
                if resent < missing.len() && matches!(*why, ChangesetRefusal::UnknownParent(_)) =>
            {
                let ChangesetRefusal::UnknownParent(parent) = *why else {
                    continue;
                };
                resent += 1;
                let stored = local
                    .get(parent.hash())
                    .await
                    .map_err(store_error)?
                    .filter(|stored| stored.ty == ObjectType::Changeset)
                    .ok_or_else(|| missing_object(parent.hash()))?;
                client.put_changesets(vec![stored.bytes]).await?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Makes the ref `name` on the server as `here`, or moves it forward there: whether it is
/// there now. A ref the server holds elsewhere, not behind `here`, is left as it is.
async fn put_ref(client: &RemoteClient, name: &RefName, here: &Ref) -> Result<bool, Error> {
    for _ in 0..8 {
        let outcome = match client.reference(name).await? {
            None => client
                .make_ref(name, here.head, here.rules.clone())
                .await
                .map(|_| ()),
            Some(there) if there.head == here.head => return Ok(true),
            Some(there) => {
                if !client.is_ancestor(there.head, here.head).await? {
                    return Ok(false);
                }
                client
                    .move_ref(name, here.head, there.version)
                    .await
                    .map(|_| ())
            }
        };
        match outcome {
            Ok(()) => return Ok(true),
            Err(Error::RefMoved { .. }) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}
