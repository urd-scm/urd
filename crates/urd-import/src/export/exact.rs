//! The exact export: a history written to a repository of git as git's own objects, so
//! that every commit, tree, blob and tag an import brought in comes back at its id, and
//! every ref and tag points where it pointed.
//!
//! The stream ([`export`](super::export)) can't give back every id: it has no command for
//! some headers, and writes some modes otherwise. [`to_git`] writes the objects themselves:
//!
//! - **commits** as [`convert::git_commit`] writes them back, with their tree and their
//!   parents' ids, from the bytes kept whole when they were; a changeset made in Urd as
//!   `git_commit` makes it of its fields, or, where it holds a person no line of git can (a
//!   `<` in a name), as the stream writes it;
//! - **trees** from Urd's trees with what each changeset keeps outside them (entries Urd
//!   can't hold, gitlinks, modes as git wrote them), as `git-tree-id` hashes them: the tree
//!   of each changeset is checked against the id the repository gives
//!   ([`RepoApi::git_tree`]) before anything is given to git;
//! - **blobs** from the contents, each hashed again and checked against its git blob id;
//! - **tags** from the bytes an import keeps of them, the inner tags of a tag of a tag
//!   included; a tag made in Urd as the stream writes it.
//!
//! Each object is written once, after the objects it names, as an entry of a pack
//! compressed with zlib (see `urd_git::pack`). A tree or a content is written as a delta of
//! the last one written at the same path in the same pack, when that is under half its
//! size, in chains of at most 50, as `git gc` makes them; anything else whole. So a file
//! changed a little at each commit costs its change, and git has the less to read. An entry
//! kept outside Urd's tree whose object Urd never had (a whole directory of a name Urd can't
//! hold) is not written; the export says so ([`GitReport::missing`]), and its tree still
//! names it.
//!
//! # The target
//!
//! A repository of git, made bare if nothing is at its path. Its references are read first:
//! with [`GitTarget::source`], each that holds a commit the source's map names gives a
//! changeset the target has, which neither it nor its ancestors are written ([`Export::has`]
//! gives others). Of the objects the export would write, a target that holds any objects is
//! asked which it has, through `git cat-file --batch-check`: those are not written again.
//!
//! The pack goes to `git index-pack --stdin --fix-thin` in the target, which checks and
//! keeps it; then the refs and tags are set by one `git update-ref --stdin`, each from the
//! id it held when the export read it, all or none. Last, the export reads the references
//! again, and fails if one is not at the id it set.
//!
//! # Nothing given to git before every tree is checked
//!
//! A pack's header says how many objects it holds, which the export knows only at its end:
//! the entries go to a temporary file in the target, named as git names its own
//! (`objects/pack/tmp_pack_…`), and git is given the pack once it is whole. So a tree that
//! is not the repository's ([`ExportError::TreeDiffers`]), or any other error, stops the
//! export before git has a byte of it, and the file is removed.
//!
//! # Memory
//!
//! - The order of the changesets, as the stream holds it: 36 bytes each.
//! - The changesets whose children are still to come, with what their trees keep outside
//!   Urd's tree.
//! - **The objects of the pack being written**, by id, so that none is written twice: at
//!   most [`GitTarget::pack_limit`] of them, some 40 bytes each. Past that, the pack is given
//!   to git, and a new one started: the objects written before are then the target's, and
//!   asked of it. So the set of objects written is bounded in memory, and the rest of it is
//!   on disk, in the target's packs.
//! - Git's ids of up to 65,536 directories and as many contents, for the trees of later
//!   changesets; and, for up to 4,096 directories walked last, the contents of their files
//!   with their git ids: a file whose contents are found there again is neither looked up
//!   nor offered again.
//! - The last tree and the last content written at each path, as the bases of deltas: at
//!   most 16 MiB of trees and 64 MiB of contents, those written longest ago let go of
//!   first.
//! - The contents a changeset writes, read ahead of their entries, all of a window at the
//!   same time: up to 256 of them and 64 MiB, or one larger content alone.
//! - The objects of up to 16 jobs of about a megabyte each, being made into entries on
//!   blocking threads, and a megabyte of entries before they go to the file.
//!
//! With several packs, a tree found wrong after the first was given leaves the objects
//! given in the target, which no reference names.

mod bases;
mod pack;
mod target;
mod trees;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use urd_engine::{MAX_ITEMS, NoGitTree, RepoApi, SourceId, SourceName};
use urd_env::{Env, Fs as _};
use urd_git::oid::{Kind, Oid, oid};
pub use urd_git::pack::Level;
use urd_store::RegionId;
use urd_types::changeset::Changeset;
use urd_types::id::{ChangesetId, ContentId, TreeId};

use self::bases::Bases;
use self::pack::{Object, PackFile};
use self::target::{Present, Target, by_name};
use self::trees::{Candidate, Tracked, Trees, git_blobs_in, read_in};
use super::contents::{WINDOW, WINDOW_ITEMS};
use super::form::{CommitForm, tag_layers};
use super::order::{Scope, sha1};
use super::predict::{form_error, outside_id};
use super::{
    BATCH, CommitReport, Commits, Export, ExportError, Reason, RefReport, TagReason, TagReport,
    keys,
};
use crate::convert::{self, GitCommitError, INNER, MODES, OUTSIDE, RAW, SHA1};
use crate::export::join::join_all;
use crate::source::Reference;

/// The most objects a pack holds by default: the most the set of objects written holds,
/// about 80 MiB of it.
pub const PACK_LIMIT: usize = 1 << 21;

/// The most objects that could not be written that a report lists.
pub const MAX_MISSING: usize = 1000;

/// The directories, and the contents, whose git ids are kept.
const TREES: usize = 1 << 16;

/// The most bytes of trees kept as the bases of deltas.
const TREE_BASES: usize = 16 << 20;

/// The most bytes of contents kept as the bases of deltas.
const BLOB_BASES: usize = 64 << 20;

/// Where an exact export goes, and how.
#[derive(Clone, Debug)]
pub struct GitTarget {
    /// The repository of git: made bare if nothing is there.
    pub path: PathBuf,
    /// The program of git, found as the system finds a program.
    pub program: OsString,
    /// The source whose map says which changesets the commits of the target's references
    /// are: they and their ancestors are not written. `None`: the references are not
    /// looked up.
    pub source: Option<SourceName>,
    /// The level the objects are compressed at.
    pub level: Level,
    /// The most objects a pack holds; past it, the pack is given to git and another one
    /// started.
    pub pack_limit: usize,
    /// The regions whose contents are read, besides the public namespace: each content is
    /// looked for in the public namespace, then in each of them, in their order. Git's ids
    /// cover every file, so an export of a repository with regions needs them all.
    pub regions: Vec<RegionId>,
}

impl GitTarget {
    /// The repository at `path`, with the program `git`, no source, the fastest level that
    /// compresses, and packs of at most [`PACK_LIMIT`] objects.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            program: OsString::from("git"),
            source: None,
            level: Level::FAST,
            pack_limit: PACK_LIMIT,
            regions: Vec::new(),
        }
    }

    /// The same, reading the contents of `regions` too.
    #[must_use]
    pub fn with_regions(mut self, regions: impl IntoIterator<Item = RegionId>) -> Self {
        self.regions = regions.into_iter().collect();
        self
    }

    /// The same, with the program `program`.
    #[must_use]
    pub fn with_program(mut self, program: impl Into<OsString>) -> Self {
        self.program = program.into();
        self
    }

    /// The same, the target's references looked up in the map of `source`.
    #[must_use]
    pub fn with_source(mut self, source: SourceName) -> Self {
        self.source = Some(source);
        self
    }

    /// The same, compressed at `level`.
    #[must_use]
    pub fn with_level(mut self, level: Level) -> Self {
        self.level = level;
        self
    }

    /// The same, with packs of at most `limit` objects (at least one).
    #[must_use]
    pub fn with_pack_limit(mut self, limit: usize) -> Self {
        self.pack_limit = limit.max(1);
        self
    }
}

/// How many objects of each kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Objects {
    /// Commits.
    pub commits: u64,
    /// Trees.
    pub trees: u64,
    /// Blobs.
    pub blobs: u64,
    /// Tags.
    pub tags: u64,
}

impl Objects {
    /// Counts one object of kind `kind`.
    fn count(&mut self, kind: Kind) {
        let count = match kind {
            Kind::Commit => &mut self.commits,
            Kind::Tree => &mut self.trees,
            Kind::Blob => &mut self.blobs,
            Kind::Tag => &mut self.tags,
        };
        *count += 1;
    }

    /// How many in all.
    pub fn total(&self) -> u64 {
        self.commits + self.trees + self.blobs + self.tags
    }
}

/// An entry kept outside Urd's tree whose object neither the repository nor the target has:
/// its tree names it, and it is not written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Missing {
    /// The first changeset written whose tree names it.
    pub changeset: ChangesetId,
    /// The path of the entry there, as git's bytes.
    pub path: Vec<u8>,
    /// Its mode, as git wrote it.
    pub mode: String,
    /// The object.
    pub id: Oid,
}

/// A pack given to git.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackWritten {
    /// The objects it holds.
    pub objects: u32,
    /// Its size in bytes: header, entries and trailer.
    pub bytes: u64,
    /// Its trailer, the SHA-1 of its bytes, which names it in the target.
    pub checksum: Oid,
}

/// What an exact export held at most, besides one batch of changesets, one directory being
/// made and one content.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GitHeld {
    /// The changesets of the export, in order.
    pub order: usize,
    /// The changesets whose children were not all written yet.
    pub waiting: usize,
    /// The objects of the pack being written, and those found in the target since.
    pub objects: usize,
    /// The directories whose git ids are kept.
    pub trees: usize,
    /// The bytes of the trees and contents kept as the bases of deltas.
    pub bases: usize,
}

/// What an exact export did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitReport {
    /// What became of the commits: `exported` counts the changesets gone through, each
    /// written or found in the target.
    pub commits: Commits,
    /// The objects written, in packs.
    pub written: Objects,
    /// The objects the target had already, not written.
    pub found: Objects,
    /// Each ref set, in the order given: the branch, the id it holds.
    pub refs: Vec<RefReport>,
    /// Each tag set, in the order given.
    pub tags: Vec<TagReport>,
    /// The objects that could not be written, each once, the first [`MAX_MISSING`].
    pub missing: Vec<Missing>,
    /// How many objects could not be written.
    pub missing_count: u64,
    /// The packs given to git, in order.
    pub packs: Vec<PackWritten>,
    /// The time `git index-pack` took, all packs together.
    pub index_pack: Duration,
    /// Whether the target was made.
    pub created: bool,
    /// The references the target held before, that the export moved: whole name, then the
    /// id it held.
    pub moved: Vec<(Vec<u8>, Oid)>,
    /// What the export held at most.
    pub held: GitHeld,
}

/// Exports `export` of `api` to the repository of git `target`, as git's own objects: see
/// the [module documentation](self). Each commit's report goes to `each`, parents first.
/// The [`Export::target_has`] of the stream is not used: the target is asked.
///
/// # Errors
///
/// An [`ExportError`]: [`ExportError::Git`] for the target (not a repository, git missing
/// or failing), [`ExportError::TreeDiffers`] for a tree that is not the repository's,
/// [`ExportError::Moved`] if a reference is not where it was set, and those of the stream's
/// export. Every one but the last two comes before git has anything, but with packs of a
/// bounded size, after the first.
pub async fn to_git<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    export: &Export,
    target: &GitTarget,
    mut each: impl FnMut(&CommitReport),
) -> Result<GitReport, ExportError> {
    // A repository that is there is read first; one that is not is made once what to write
    // is known, so that an export refused at once leaves nothing behind.
    let existing = if missing(env, &target.path).await? {
        None
    } else {
        Some(open(env, export, target, false).await?)
    };
    let references = match &existing {
        Some(repo) => blocking(env, repo, Target::references).await?,
        None => Vec::new(),
    };
    let before = by_name(&references);
    let mut export = export.clone();
    export.target_has = None;
    if let Some(source) = &target.source {
        for (changeset, id) in mapped(api, source, &references).await? {
            export = export.with_has(changeset, id);
        }
    }
    let scope = Scope::make(api, &export).await?;
    let (repo, created, ask) = match existing {
        Some(repo) => {
            let ask = blocking(env, &repo, Target::has_objects).await?;
            (repo, false, ask)
        }
        None => (open(env, &export, target, true).await?, true, false),
    };
    let mut out = Out {
        env,
        target: repo.clone(),
        regions: target.regions.clone(),
        level: target.level,
        limit: target.pack_limit,
        known: BTreeSet::new(),
        lacking: BTreeSet::new(),
        ask,
        present: None,
        empty_written: false,
        pack: None,
        ahead: BTreeMap::new(),
        tree_bases: Bases::new(TREE_BASES),
        blob_bases: Bases::new(BLOB_BASES),
        report: GitReport {
            created,
            ..GitReport::default()
        },
    };
    out.report.held.order = scope.order.items.len();
    let mut trees = Trees::new(TREES).with_regions(target.regions.clone());
    let written = match write(api, &scope, &mut out, &mut trees, &mut each).await {
        Ok(written) => written,
        Err(error) => return Err(out.abandon(error).await),
    };
    out.give().await?;
    let mut report = out.report;
    report.refs = written.refs;
    report.tags = written.tags;
    report.held.trees = trees.len();
    set_references(env, &repo, &before, &mut report).await?;
    Ok(report)
}

/// Whether nothing is at `path`.
async fn missing<E: Env>(env: &E, path: &std::path::Path) -> Result<bool, ExportError> {
    let (fs, at) = (env.fs().clone(), path.to_path_buf());
    match env.blocking(move || fs.metadata(&at)).await {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(ExportError::File {
            path: path.to_path_buf(),
            error,
        }),
    }
}

/// The repository of `target`; made first if `make`, bare, its `HEAD` on the branch of the
/// ref `main` if `export` has it, else of its first ref.
async fn open<E: Env>(
    env: &E,
    export: &Export,
    target: &GitTarget,
    make: bool,
) -> Result<Target, ExportError> {
    let initial = export
        .refs
        .iter()
        .find(|out| out.name.as_str() == "main")
        .or_else(|| export.refs.first())
        .map(|out| out.branch.as_bytes().to_vec());
    let (program, path) = (target.program.clone(), target.path.clone());
    Ok(env
        .blocking(move || Target::open_or_make(&program, &path, make, initial.as_deref()))
        .await?)
}

/// Runs `call` on `target` in a blocking work of `env`.
async fn blocking<E: Env, T: Send + 'static>(
    env: &E,
    target: &Target,
    call: fn(&Target) -> Result<T, crate::error::Error>,
) -> Result<T, ExportError> {
    let target = target.clone();
    Ok(env.blocking(move || call(&target)).await?)
}

/// The changesets that the commits `references` hold became, by the map of `source`, each
/// with the commit's id.
async fn mapped<A: RepoApi>(
    api: &A,
    source: &SourceName,
    references: &[Reference],
) -> Result<Vec<(ChangesetId, Oid)>, ExportError> {
    let ids: BTreeSet<Oid> = references
        .iter()
        .filter(|reference| reference.symbolic.is_none())
        .map(|reference| reference.peeled.unwrap_or(reference.target))
        .collect();
    let ids: Vec<Oid> = ids.into_iter().collect();
    let mut has = Vec::new();
    for chunk in ids.chunks(MAX_ITEMS) {
        let source_ids: Vec<SourceId> = chunk
            .iter()
            .filter_map(|id| SourceId::new(id.as_bytes().to_vec()).ok())
            .collect();
        let found = api.mapped_ids(source, &source_ids).await?;
        for (id, changeset) in chunk.iter().zip(found) {
            if let Some(changeset) = changeset {
                has.push((changeset, *id));
            }
        }
    }
    Ok(has)
}

/// What is known of a changeset while its children are still to come.
struct Known {
    /// The id of its commit in the target; `None` for a changeset the target has whose id
    /// was not given, nor follows from one given.
    id: Option<Oid>,
    /// The id of the commit it was imported from, if it was.
    original: Option<Oid>,
    /// What its tree keeps outside Urd's tree, for its children; for a changeset not
    /// written, found when a child first needs it.
    tracked: Option<Arc<Tracked>>,
    /// Its children still to come.
    left: u32,
}

/// What the export set: its refs and tags, as the report says them.
struct Written {
    refs: Vec<RefReport>,
    tags: Vec<TagReport>,
}

/// A changeset read, with what the export needs of it: its children in the export, git's
/// tree the repository gives it, and its root.
type Fetched = (ChangesetId, u32, Changeset, Result<Oid, NoGitTree>, TreeId);

/// Writes every changeset of `scope`, parents first, then its tags, to `out`.
async fn write<E: Env, A: RepoApi>(
    api: &A,
    scope: &Scope,
    out: &mut Out<'_, E>,
    trees: &mut Trees,
    each: &mut impl FnMut(&CommitReport),
) -> Result<Written, ExportError> {
    let mut known: BTreeMap<ChangesetId, Known> = BTreeMap::new();
    for (&parent, &left) in &scope.order.outside {
        let (id, original) = outside_id(api, scope, parent).await?;
        known.insert(
            parent,
            Known {
                id,
                original,
                tracked: None,
                left,
            },
        );
    }
    // Each batch is read while the one before it is written.
    let mut chunks = scope.order.items.rchunks(BATCH);
    let mut ready = match chunks.next() {
        Some(chunk) => fetch(api, chunk).await?,
        None => Vec::new(),
    };
    while !ready.is_empty() {
        let next = chunks.next();
        let batch = std::mem::take(&mut ready);
        let (fetched, done) = tokio::join!(
            async {
                match next {
                    Some(chunk) => fetch(api, chunk).await,
                    None => Ok(Vec::new()),
                }
            },
            async {
                for (id, children, changeset, git_tree, root) in batch {
                    let (commit, original, tracked) = one(
                        api, out, trees, &mut known, id, &changeset, git_tree, root, each,
                    )
                    .await?;
                    for parent in &changeset.parents {
                        if let Some(known_parent) = known.get_mut(parent) {
                            known_parent.left = known_parent.left.saturating_sub(1);
                            if known_parent.left == 0 && !scope.pinned.contains(parent) {
                                known.remove(parent);
                            }
                        }
                    }
                    if children > 0 || scope.pinned.contains(&id) {
                        known.insert(
                            id,
                            Known {
                                id: Some(commit),
                                original,
                                tracked: Some(tracked),
                                left: children,
                            },
                        );
                    }
                    out.report.held.waiting = out.report.held.waiting.max(known.len());
                }
                Ok::<(), ExportError>(())
            }
        );
        done?;
        ready = fetched?;
    }
    references(api, scope, &known, out).await
}

/// The refs and tags of `scope`, the changesets they name known as `known` says or not
/// written; each tag object written to `out`.
async fn references<E: Env, A: RepoApi>(
    api: &A,
    scope: &Scope,
    known: &BTreeMap<ChangesetId, Known>,
    out: &mut Out<'_, E>,
) -> Result<Written, ExportError> {
    let mut refs = Vec::with_capacity(scope.refs.len());
    for (ref_out, head) in &scope.refs {
        let (id, original) = id_of(api, scope, known, *head).await?;
        refs.push(RefReport {
            name: ref_out.name.clone(),
            branch: [b"refs/heads/".as_slice(), ref_out.branch.as_bytes()].concat(),
            changeset: *head,
            original,
            id,
        });
    }
    let mut tags = Vec::with_capacity(scope.tags.len());
    for (name, tag) in &scope.tags {
        let (commit, commit_original) = id_of(api, scope, known, tag.changeset).await?;
        let commit_differs = commit_original.is_some_and(|original| original != commit);
        let Some(annotation) = &tag.annotation else {
            tags.push(TagReport {
                name: name.clone(),
                changeset: tag.changeset,
                annotated: false,
                original: commit_original,
                id: commit,
                reason: commit_differs.then_some(TagReason::Commit),
            });
            continue;
        };
        let TagObjects {
            objects,
            id,
            original,
            reason,
        } = tag_objects(tag.changeset, name, annotation, commit, commit_differs)?;
        out.put(api, tag.changeset, objects).await?;
        tags.push(TagReport {
            name: name.clone(),
            changeset: tag.changeset,
            annotated: true,
            original,
            id,
            reason,
        });
    }
    Ok(Written { refs, tags })
}

/// The changesets of `chunk`, from its end, each with its number of children, git's tree
/// the repository gives it and its root: all read at the same time.
async fn fetch<A: RepoApi>(
    api: &A,
    chunk: &[(ChangesetId, u32)],
) -> Result<Vec<Fetched>, ExportError> {
    let ids: Vec<ChangesetId> = chunk.iter().rev().map(|(id, _)| *id).collect();
    let (changesets, git_trees, roots) = tokio::join!(
        api.changesets(&ids),
        join_all(ids.iter().map(|&id| api.git_tree(id))),
        join_all(ids.iter().map(|&id| api.root_tree(id)))
    );
    let mut batch = Vec::with_capacity(ids.len());
    for (((&(id, children), changeset), git_tree), root) in chunk
        .iter()
        .rev()
        .zip(changesets?)
        .zip(git_trees)
        .zip(roots)
    {
        let Some(changeset) = changeset else {
            return Err(ExportError::Api(urd_engine::Error::Unknown(id)));
        };
        batch.push((id, children, changeset, git_tree?, root?));
    }
    Ok(batch)
}

/// Writes the commit of `changeset`, of id `id`, whose git tree the repository gives as
/// `git_tree` and whose root is `root`, and what its tree names that was not written; gives
/// its commit's id, the id it was imported from, and what its tree keeps.
#[allow(
    clippy::too_many_arguments,
    reason = "what the export holds, and the changeset with what was read of it"
)]
async fn one<E: Env, A: RepoApi>(
    api: &A,
    out: &mut Out<'_, E>,
    trees: &mut Trees,
    known: &mut BTreeMap<ChangesetId, Known>,
    id: ChangesetId,
    changeset: &Changeset,
    git_tree: Result<Oid, NoGitTree>,
    root: TreeId,
    each: &mut impl FnMut(&CommitReport),
) -> Result<(Oid, Option<Oid>, Arc<Tracked>), ExportError> {
    let original = sha1(id, changeset)?;
    let mut parents = Vec::with_capacity(changeset.parents.len());
    let mut differs = None;
    for parent in &changeset.parents {
        let Some(known_parent) = known.get(parent) else {
            return Err(ExportError::Damaged {
                changeset: id,
                what: format!("its parent {parent} comes after it"),
            });
        };
        let Some(parent_id) = known_parent.id else {
            return Err(ExportError::Unknown {
                changeset: id,
                parent: *parent,
            });
        };
        if differs.is_none() && known_parent.original != Some(parent_id) {
            differs = Some(*parent);
        }
        parents.push(parent_id);
    }
    let base = match changeset.parents.first() {
        None => Arc::new(Tracked::default()),
        Some(first) => tracked_of(api, known, *first).await?,
    };
    let tracked = if changeset.extra.contains_key(OUTSIDE) || changeset.extra.contains_key(MODES) {
        Arc::new(
            base.after(changeset)
                .map_err(|damage| ExportError::Damaged {
                    changeset: id,
                    what: damage.to_string(),
                })?,
        )
    } else {
        base
    };
    let expected = git_tree.map_err(|why| ExportError::NoGitTree { changeset: id, why })?;
    let mut candidates = Vec::new();
    let tree = trees
        .tree(api, id, root, &tracked, &out.known, &mut candidates)
        .await?;
    if tree != expected {
        return Err(ExportError::TreeDiffers {
            changeset: id,
            expected,
            written: tree,
        });
    }
    let bytes = commit_bytes(id, changeset, tree, &parents)?;
    let commit = oid(Kind::Commit, &bytes).map_err(|_| ExportError::Damaged {
        changeset: id,
        what: "its commit is refused by SHA-1's detection of collisions".to_owned(),
    })?;
    let reason = match (original, differs) {
        (Some(original), _) if original == commit => None,
        (Some(_), Some(parent)) => Some(Reason::Parent(parent)),
        (Some(original), None) => {
            return Err(ExportError::Damaged {
                changeset: id,
                what: format!(
                    "written back, its commit is {commit}, not {original}, which it was \
                     imported from"
                ),
            });
        }
        (None, _) => None,
    };
    candidates.push(Candidate::Commit { id: commit, bytes });
    out.put(api, id, candidates).await?;
    let commits = &mut out.report.commits;
    commits.exported += 1;
    match (original, &reason) {
        (None, _) => commits.made += 1,
        (Some(_), None) => commits.exact += 1,
        (Some(_), Some(_)) => commits.differ += 1,
    }
    each(&CommitReport {
        changeset: id,
        original,
        id: commit,
        reason,
    });
    Ok((commit, original, tracked))
}

/// What the tree of the first parent `first` keeps: known, or read along its first parents
/// if it is not written, and kept for its other children.
async fn tracked_of<A: RepoApi>(
    api: &A,
    known: &mut BTreeMap<ChangesetId, Known>,
    first: ChangesetId,
) -> Result<Arc<Tracked>, ExportError> {
    if let Some(tracked) = known.get(&first).and_then(|known| known.tracked.clone()) {
        return Ok(tracked);
    }
    let tracked = Arc::new(Tracked::of(keys::kept_at(api, first).await?));
    if let Some(known_first) = known.get_mut(&first) {
        known_first.tracked = Some(Arc::clone(&tracked));
    }
    Ok(tracked)
}

/// The bytes of the commit of `changeset`, of id `id`, whose tree is `tree` and whose
/// parents are the commits `parents`: as it was imported, kept whole or written back from
/// its keys; or as `git_commit` writes it from its fields; or, if it holds a person no line
/// of git holds, or was kept whole naming other parents, as the stream writes it.
fn commit_bytes(
    id: ChangesetId,
    changeset: &Changeset,
    tree: Oid,
    parents: &[Oid],
) -> Result<Vec<u8>, ExportError> {
    let damaged = |error: GitCommitError| ExportError::Damaged {
        changeset: id,
        what: error.to_string(),
    };
    if let Some(raw) = convert::raw_bytes(changeset).map_err(damaged)? {
        let kept = urd_git::commit::Commit::parse(&raw).map_err(|error| ExportError::Damaged {
            changeset: id,
            what: format!("the commit kept whole: {error}"),
        })?;
        let mut named: Vec<Oid> = Vec::with_capacity(kept.parents().len());
        for parent in kept.parents() {
            if !named.contains(parent) {
                named.push(*parent);
            }
        }
        if kept.tree() == Some(tree) && named == parents {
            return Ok(raw);
        }
        let form = CommitForm::of(changeset).map_err(|error| form_error(id, error))?;
        return Ok(form.bytes(tree, parents));
    }
    match convert::git_commit(changeset, tree, parents) {
        Ok(bytes) => Ok(bytes),
        Err(GitCommitError::Person(_)) => {
            let form = CommitForm::of(changeset).map_err(|error| form_error(id, error))?;
            Ok(form.bytes(tree, parents))
        }
        Err(error) => Err(damaged(error)),
    }
}

/// The id of the commit of `changeset`, a ref's or a tag's, and the id it was imported
/// from.
async fn id_of<A: RepoApi>(
    api: &A,
    scope: &Scope,
    known: &BTreeMap<ChangesetId, Known>,
    changeset: ChangesetId,
) -> Result<(Oid, Option<Oid>), ExportError> {
    if let Some(Known {
        id: Some(id),
        original,
        ..
    }) = known.get(&changeset)
    {
        return Ok((*id, *original));
    }
    match outside_id(api, scope, changeset).await? {
        (Some(id), original) => Ok((id, original)),
        (None, _) => Err(ExportError::Unknown {
            changeset,
            parent: changeset,
        }),
    }
}

/// The objects of an annotated tag.
struct TagObjects {
    /// Each tag object, innermost first.
    objects: Vec<Candidate>,
    /// The id of the last, which the reference holds.
    id: Oid,
    /// The id it was imported from, if it was.
    original: Option<Oid>,
    /// Why `id` is not `original`, if it is not.
    reason: Option<TagReason>,
}

/// The objects of the annotated tag `name`, of `changeset`, whose commit is `commit`.
fn tag_objects(
    changeset: ChangesetId,
    name: &urd_engine::RefName,
    annotation: &urd_engine::Annotation,
    commit: Oid,
    commit_differs: bool,
) -> Result<TagObjects, ExportError> {
    let damaged = |what: String| ExportError::Damaged { changeset, what };
    let key = |key: &str| -> Result<Option<Vec<u8>>, ExportError> {
        annotation
            .extra
            .get(key)
            .map(|value| match urd_types::cbor::decode(value) {
                Ok(urd_types::cbor::Value::Bytes(bytes)) => Ok(bytes),
                _ => Err(damaged(format!("the key `{key}` of the tag {name}"))),
            })
            .transpose()
    };
    if let Some(raw) = key(RAW)? {
        let original = match key(SHA1)? {
            Some(bytes) => Some(Oid::from_sha1(
                <[u8; 20]>::try_from(bytes)
                    .map_err(|_| damaged(format!("the key `{SHA1}` of the tag {name}")))?,
            )),
            None => None,
        };
        // The tags a tag of a tag names in turn, outermost first, then itself.
        let mut chain: Vec<Vec<u8>> = match annotation.extra.get(INNER) {
            None => Vec::new(),
            Some(value) => match urd_types::cbor::decode(value) {
                Ok(urd_types::cbor::Value::Array(items)) => items
                    .into_iter()
                    .map(|item| match item {
                        urd_types::cbor::Value::Bytes(bytes) => Ok(bytes),
                        _ => Err(damaged(format!("the key `{INNER}` of the tag {name}"))),
                    })
                    .collect::<Result<_, _>>()?,
                _ => return Err(damaged(format!("the key `{INNER}` of the tag {name}"))),
            },
        };
        chain.reverse();
        chain.push(raw);
        // Each names the one before it, and the innermost the commit: then they are
        // written as they were.
        let mut objects = Vec::with_capacity(chain.len());
        let (mut object, mut kind) = (commit, Kind::Commit);
        for bytes in chain {
            let Ok(tag) = urd_git::tag::Tag::parse(&bytes) else {
                return Err(damaged(format!("a tag kept whole of the tag {name}")));
            };
            if tag.object() != Some(object) || tag.kind() != Some(kind) {
                objects.clear();
                break;
            }
            let id = oid(Kind::Tag, &bytes)
                .map_err(|_| damaged(format!("the tag {name} is refused by SHA-1")))?;
            objects.push(Candidate::Tag { id, bytes });
            (object, kind) = (id, Kind::Tag);
        }
        if !objects.is_empty() {
            return Ok(TagObjects {
                objects,
                id: object,
                original,
                reason: (original != Some(object)).then_some(TagReason::Irregular),
            });
        }
    }
    // Made in Urd, or naming a commit written at another id: as the stream writes it.
    let (layers, original) =
        tag_layers(name, annotation).map_err(|error| form_error(changeset, error))?;
    let mut objects = Vec::with_capacity(layers.len());
    let (mut object, mut kind) = (commit, Kind::Commit);
    for layer in &layers {
        let bytes = layer.bytes(name, object, kind);
        let id = oid(Kind::Tag, &bytes)
            .map_err(|_| damaged(format!("the tag {name} is refused by SHA-1")))?;
        objects.push(Candidate::Tag { id, bytes });
        (object, kind) = (id, Kind::Tag);
    }
    let reason = match original {
        Some(original) if original != object => Some(if commit_differs {
            TagReason::Commit
        } else {
            layers
                .last()
                .and_then(|outer| outer.lost.clone())
                .unwrap_or(TagReason::Irregular)
        }),
        _ => None,
    };
    Ok(TagObjects {
        objects,
        id: object,
        original,
        reason,
    })
}

/// Sets the refs and tags of `report` in `target`, each from the id `before` says it held,
/// then reads them again: each must be where it was set.
async fn set_references<E: Env>(
    env: &E,
    target: &Target,
    before: &BTreeMap<Vec<u8>, Oid>,
    report: &mut GitReport,
) -> Result<(), ExportError> {
    let wanted: Vec<(Vec<u8>, Oid)> = report
        .refs
        .iter()
        .map(|out| (out.branch.clone(), out.id))
        .chain(report.tags.iter().map(|tag| {
            (
                [b"refs/tags/".as_slice(), tag.name.as_str().as_bytes()].concat(),
                tag.id,
            )
        }))
        .collect();
    let mut updates = Vec::new();
    for (name, id) in &wanted {
        let old = before.get(name).copied();
        if old != Some(*id) {
            if let Some(old) = old {
                report.moved.push((name.clone(), old));
            }
            updates.push((name.clone(), *id, old));
        }
    }
    let repo = target.clone();
    env.blocking(move || repo.update_refs(&updates)).await?;
    let after = by_name(&blocking(env, target, Target::references).await?);
    for (name, id) in wanted {
        let found = after.get(&name).copied();
        if found != Some(id) {
            return Err(ExportError::Moved {
                reference: name,
                expected: id,
                found,
            });
        }
    }
    Ok(())
}

/// Where the objects go: the pack being written, what it holds, and what the target has.
struct Out<'e, E: Env> {
    env: &'e E,
    target: Target,
    /// The regions whose contents are read, besides the public namespace.
    regions: Vec<RegionId>,
    level: Level,
    limit: usize,
    /// The objects of the pack being written, and those found in the target: never
    /// written again.
    known: BTreeSet<Oid>,
    /// The objects neither the repository nor the target has: said once.
    lacking: BTreeSet<Oid>,
    /// Whether the target may have objects: then each object is asked of it first.
    ask: bool,
    /// Who answers that.
    present: Option<Present>,
    /// Whether the empty tree was written, in any pack.
    empty_written: bool,
    /// The pack being written.
    pack: Option<PackFile<'e, E>>,
    /// The contents read ahead of their entries, not written yet: `None` for one missing.
    ahead: BTreeMap<ContentId, Option<Vec<u8>>>,
    /// The last tree, and the last content, written at each path in the pack being
    /// written: the bases of deltas.
    tree_bases: Bases,
    blob_bases: Bases,
    report: GitReport,
}

impl<E: Env> Out<'_, E> {
    /// Writes each of `candidates`, named by the changeset `changeset`, that is not written
    /// yet and that the target lacks, in their order.
    async fn put<A: RepoApi>(
        &mut self,
        api: &A,
        changeset: ChangesetId,
        candidates: Vec<Candidate>,
    ) -> Result<(), ExportError> {
        let empty = empty_tree();
        let mut here = BTreeSet::new();
        let mut new: Vec<Candidate> = candidates
            .into_iter()
            .filter(|candidate| {
                let id = candidate.id();
                if id == empty {
                    return !self.empty_written && here.insert(id);
                }
                !self.known.contains(&id) && !self.lacking.contains(&id) && here.insert(id)
            })
            .collect();
        if new.is_empty() {
            return Ok(());
        }
        if self.ask {
            // Git says that it has the empty tree, which it makes of nothing, whether it
            // holds it or not, and `git fsck` wants it held: it is not asked, and written
            // once by each export that names it.
            let ids: Vec<Oid> = new
                .iter()
                .map(Candidate::id)
                .filter(|&id| id != empty)
                .collect();
            let has = self.ask(ids).await?;
            let mut has = has.into_iter();
            new.retain(|candidate| {
                if candidate.id() == empty || has.next() != Some(true) {
                    return true;
                }
                self.known.insert(candidate.id());
                self.report.found.count(kind_of(candidate));
                false
            });
        }
        let contents = self.outside_contents(api, &new).await?;
        // The contents of the new blobs, in the order they are written, read a window at a
        // time: the store is not left idle between them.
        let blobs = contents_of(&new);
        let mut unread = blobs.as_slice();
        for candidate in new {
            let id = candidate.id();
            match candidate {
                Candidate::Blob {
                    content,
                    size,
                    path,
                    ..
                } => {
                    if !self.ahead.contains_key(&content) {
                        unread = self.read_ahead(api, unread).await?;
                    }
                    self.blob(api, changeset, id, content, size, Some(&path))
                        .await?;
                }
                Candidate::Tree { bytes, path, .. } => self.tree(id, bytes, &path).await?,
                Candidate::Commit { bytes, .. } => self.add(Kind::Commit, bytes).await?,
                Candidate::Tag { bytes, .. } => self.add(Kind::Tag, bytes).await?,
                Candidate::Outside {
                    path, mode, kind, ..
                } => {
                    if kind == urd_git::tree::EntryKind::Directory && id == empty {
                        self.add(Kind::Tree, Vec::new()).await?;
                    } else if let Some(Some(content)) = contents.get(&id) {
                        self.blob(api, changeset, id, *content, None, None).await?;
                    } else {
                        self.lacking.insert(id);
                        self.report.missing_count += 1;
                        if self.report.missing.len() < MAX_MISSING {
                            self.report.missing.push(Missing {
                                changeset,
                                path,
                                mode,
                                id,
                            });
                        }
                        continue;
                    }
                }
            }
            self.empty_written |= id == empty;
            self.known.insert(id);
        }
        self.report.held.objects = self.report.held.objects.max(self.known.len());
        let bases = self.tree_bases.held() + self.blob_bases.held();
        self.report.held.bases = self.report.held.bases.max(bases);
        if self.known.len() >= self.limit {
            self.give().await?;
        }
        Ok(())
    }

    /// Writes the tree `id` of bytes `bytes`, as a delta of the last tree written at its
    /// path `path` if that is worth it.
    async fn tree(&mut self, id: Oid, bytes: Vec<u8>, path: &[u8]) -> Result<(), ExportError> {
        let bytes = Arc::new(bytes);
        let base = self.tree_bases.next(path, id, &bytes);
        self.object(
            Kind::Tree,
            Object::Made {
                kind: Kind::Tree,
                bytes,
                base,
            },
        )
        .await
    }

    /// Reads the first contents of `unread`, all at the same time: up to [`WINDOW_ITEMS`]
    /// of them and [`WINDOW`] bytes, or the first alone if it is larger. Gives the others.
    async fn read_ahead<'u, A: RepoApi>(
        &mut self,
        api: &A,
        unread: &'u [(ContentId, u64)],
    ) -> Result<&'u [(ContentId, u64)], ExportError> {
        let mut bytes = 0;
        let count = unread
            .iter()
            .take(WINDOW_ITEMS)
            .take_while(|(_, size)| {
                bytes += size;
                bytes <= WINDOW
            })
            .count()
            .max(1)
            .min(unread.len());
        let (window, rest) = unread.split_at(count);
        let regions = &self.regions;
        let read = join_all(
            window
                .iter()
                .map(|(content, _)| read_in(api, regions, *content)),
        )
        .await;
        for ((content, _), read) in window.iter().zip(read) {
            self.ahead.insert(*content, read?);
        }
        Ok(rest)
    }

    /// The contents of the files kept outside Urd's tree among `candidates`, by their git
    /// blob ids: those the repository holds.
    async fn outside_contents<A: RepoApi>(
        &self,
        api: &A,
        candidates: &[Candidate],
    ) -> Result<BTreeMap<Oid, Option<ContentId>>, ExportError> {
        let blobs: Vec<Oid> = candidates
            .iter()
            .filter_map(|candidate| match candidate {
                Candidate::Outside { id, kind, .. }
                    if *kind != urd_git::tree::EntryKind::Directory =>
                {
                    Some(*id)
                }
                _ => None,
            })
            .collect();
        let mut found = BTreeMap::new();
        for chunk in blobs.chunks(MAX_ITEMS) {
            for (id, content) in chunk
                .iter()
                .zip(git_blobs_in(api, &self.regions, chunk).await?)
            {
                found.insert(*id, content);
            }
        }
        Ok(found)
    }

    /// Writes the contents `content`, whose git blob id is `id` and size `size` if known,
    /// after checking its size here, and its id as its entry is made; as a delta of the last
    /// content written at its path `path`, if one is given and that is worth it.
    #[allow(
        clippy::too_many_arguments,
        reason = "the contents, with what is known of them and where they are"
    )]
    async fn blob<A: RepoApi>(
        &mut self,
        api: &A,
        changeset: ChangesetId,
        id: Oid,
        content: ContentId,
        size: Option<u64>,
        path: Option<&[u8]>,
    ) -> Result<(), ExportError> {
        let read = match self.ahead.remove(&content) {
            Some(read) => read,
            None => read_in(api, &self.regions, content).await?,
        };
        let Some(bytes) = read else {
            return Err(ExportError::Damaged {
                changeset,
                what: format!("the content {content} is missing"),
            });
        };
        if size.is_some_and(|size| size != bytes.len() as u64) {
            return Err(ExportError::Damaged {
                changeset,
                what: format!("the content {content} is not of its size"),
            });
        }
        let bytes = Arc::new(bytes);
        let base = path.and_then(|path| self.blob_bases.next(path, id, &bytes));
        self.object(
            Kind::Blob,
            Object::Blob {
                bytes,
                base,
                id,
                content,
                changeset,
            },
        )
        .await
    }

    /// Adds the object of kind `kind` and bytes `bytes`, made by the export, to the pack,
    /// whole.
    async fn add(&mut self, kind: Kind, bytes: Vec<u8>) -> Result<(), ExportError> {
        let bytes = Arc::new(bytes);
        self.object(
            kind,
            Object::Made {
                kind,
                bytes,
                base: None,
            },
        )
        .await
    }

    /// Adds `object`, of kind `kind`, to the pack.
    async fn object(&mut self, kind: Kind, object: Object) -> Result<(), ExportError> {
        if self.pack.is_none() {
            self.pack = Some(PackFile::create(self.env, self.target.git_dir(), self.level).await?);
        }
        if let Some(pack) = &mut self.pack {
            pack.add(object).await?;
        }
        self.report.written.count(kind);
        Ok(())
    }

    /// Whether the target has each of `ids`.
    async fn ask(&mut self, ids: Vec<Oid>) -> Result<Vec<bool>, ExportError> {
        let present = match self.present.take() {
            Some(present) => present,
            None => blocking(self.env, &self.target, Target::present).await?,
        };
        let (present, answers) = self
            .env
            .blocking(move || {
                let mut present = present;
                let answers = present.ask(&ids);
                (present, answers)
            })
            .await;
        self.present = Some(present);
        Ok(answers?)
    }

    /// Gives the pack being written to git, if it holds anything: the objects written so
    /// far are then the target's, and later ones are asked of it.
    async fn give(&mut self) -> Result<(), ExportError> {
        let Some(pack) = self.pack.take() else {
            return Ok(());
        };
        let objects = pack.count();
        let start = tokio::time::Instant::now();
        let (bytes, checksum) = pack.give(&self.target).await?;
        self.report.index_pack += start.elapsed();
        self.report.packs.push(PackWritten {
            objects,
            bytes,
            checksum: Oid::from_sha1(checksum),
        });
        self.known.clear();
        // The bases of deltas are in the pack given.
        self.tree_bases.clear();
        self.blob_bases.clear();
        // A process started before the pack may not see it.
        self.present = None;
        self.ask = true;
        Ok(())
    }

    /// Removes the pack being written, after `error`: git never sees it. Gives the error of
    /// an entry still being made that failed, if one did, as it came first; else `error`.
    async fn abandon(&mut self, error: ExportError) -> ExportError {
        let Some(mut pack) = self.pack.take() else {
            return error;
        };
        let first = pack.failed().await;
        pack.remove().await;
        first.unwrap_or(error)
    }
}

/// The contents of the blobs among `candidates`, in their order, with their sizes (0 if
/// unknown).
fn contents_of(candidates: &[Candidate]) -> Vec<(ContentId, u64)> {
    candidates
        .iter()
        .filter_map(|candidate| match candidate {
            Candidate::Blob { content, size, .. } => Some((*content, size.unwrap_or(0))),
            _ => None,
        })
        .collect()
}

/// The kind of object `candidate` is.
fn kind_of(candidate: &Candidate) -> Kind {
    match candidate {
        Candidate::Blob { .. } => Kind::Blob,
        Candidate::Tree { .. } => Kind::Tree,
        Candidate::Commit { .. } => Kind::Commit,
        Candidate::Tag { .. } => Kind::Tag,
        Candidate::Outside { kind, .. } => kind.object_kind(),
    }
}

/// The id of the empty tree.
fn empty_tree() -> Oid {
    super::tree::empty_tree()
}
