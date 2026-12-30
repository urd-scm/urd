//! The merge of one file on the server, which a revert, a graft and a land share: the
//! decision a path's three versions call for, then the merge of a file both sides changed,
//! by the ladder of `urd-text` with the steps that run no command.
//!
//! A file merges here as it merges in a working copy that moves, with the same ladder and
//! the same rules: the rules of the attributes file of the side merged into, read under the
//! same bounds; never a formatter nor the command of `regenerate`, which a server never
//! runs. The syntax-tree step only where the caller gives one (a land, through its merger),
//! and the known resolutions of step 5 only for a land, those its ref keeps (see
//! [`crate::land`]); a revert and a graft go without either.

use std::sync::Arc;

use urd_env::Env;
use urd_meta::MetaBackend;
use urd_store::{Namespace, ObjectBackend};
use urd_text::{
    ATTRIBUTES_FILE, Attributes, Ladder, MergeRule, Resolution, Settled, Step, SyntaxMerge,
    TextError,
};
use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::hash::Domain;
use urd_types::id::{ContentId, TreeId};
use urd_types::path::RepoPath;
use urd_types::tree::{Entry, File};

use crate::engine::Engine;
use crate::{Damage, Error, MAX_MERGE_LINES, MergeConflictKind, RefName, RegionMap, RepoApi};

/// The largest attributes file a merge reads, as a working copy that moves reads it: a
/// larger one, an empty one, or one that is not a regular file, is taken for none.
pub(crate) const MAX_ATTRIBUTES_BYTES: u64 = 1 << 20;

/// What a path is in a tree, for a merge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// Nothing.
    Absent,
    /// A file.
    File(File),
    /// A directory of this many files.
    Dir(u64),
    /// Nothing, below this file.
    UnderFile(RepoPath),
    /// A conflict, which a change of the other side can't merge into until it is resolved.
    Conflict,
}

/// What a merge does at one path.
pub(crate) enum Decision {
    /// Nothing: our side has what their side leads to.
    Same,
    /// Our side takes their side: a file, or none.
    Take(Option<File>),
    /// Both sides changed the file: merged.
    Both {
        /// The file at the base, if any.
        base: Option<File>,
        /// Ours.
        ours: File,
        /// Theirs.
        theirs: File,
    },
    /// The sides disagree.
    Conflict(MergeConflictKind),
}

/// What a merge does at a path whose file is `base` at the base, `theirs` on the side
/// merged in, and `ours` on the side merged into.
pub(crate) fn decide(base: Option<File>, ours: &Place, theirs: Option<File>) -> Decision {
    let ours_file = match ours {
        Place::File(file) => Some(*file),
        Place::Conflict => return Decision::Conflict(MergeConflictKind::Content),
        Place::Absent | Place::Dir(_) | Place::UnderFile(_) => None,
    };
    if ours_file == theirs {
        return Decision::Same;
    }
    if ours_file == base {
        return Decision::Take(theirs);
    }
    // Our side changed the file too: there was a file at the base (else ours, with none,
    // would be the base).
    let Some(ours_file) = ours_file else {
        return Decision::Conflict(if matches!(ours, Place::Dir(_)) {
            MergeConflictKind::Directory
        } else {
            MergeConflictKind::Removed
        });
    };
    let Some(theirs) = theirs else {
        return Decision::Conflict(MergeConflictKind::Removed);
    };
    Decision::Both {
        base,
        ours: ours_file,
        theirs,
    }
}

/// How a file both sides changed is merged: the rules of the attributes, the syntax-tree
/// merge, and the ref whose known resolutions step 5 looks up, if any.
#[derive(Clone, Copy, Default)]
pub(crate) struct How<'a> {
    /// The rules of the attributes file.
    pub(crate) attributes: Option<&'a Arc<Attributes>>,
    /// The syntax-tree merge, step 4.
    pub(crate) syntax: Option<&'a Arc<dyn SyntaxMerge>>,
    /// The ref whose resolutions settle the conflicts left, step 5: a land's.
    pub(crate) known: Option<&'a RefName>,
}

/// What the merge of a file both sides changed gives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FileMerge {
    /// This file, and what each step settled in it.
    Merged(File, Vec<Settled>),
    /// A conflict.
    Conflict(Unsettled),
}

/// A file a merge leaves: how the sides disagree, and what the ladder tried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Unsettled {
    /// How the sides disagree.
    pub(crate) kind: MergeConflictKind,
    /// Whether the rule of the path is `regenerate`, whose command would settle it where
    /// commands run.
    pub(crate) command: bool,
    /// The steps the ladder tried on it, in their order: none but for a merge by lines.
    pub(crate) tried: Vec<Step>,
}

impl Unsettled {
    /// A conflict of `kind`, for which no step was tried.
    fn untried(kind: MergeConflictKind) -> Self {
        Self {
            kind,
            command: false,
            tried: Vec::new(),
        }
    }

    /// A file of `kind` that the ladder did not settle, with the rule `rule` and, if
    /// `syntax`, the syntax-tree step, and if `known`, the known resolutions: the steps
    /// tried, those that merge contents.
    fn tried(kind: MergeConflictKind, rule: Option<&MergeRule>, syntax: bool, known: bool) -> Self {
        let mut tried = Vec::new();
        if kind == MergeConflictKind::Content {
            tried.push(Step::Realign);
            match rule {
                Some(MergeRule::Union) => tried.push(Step::Union),
                Some(MergeRule::Ours) => tried.push(Step::Ours),
                Some(MergeRule::Theirs) => tried.push(Step::Theirs),
                _ => {}
            }
            if syntax {
                tried.push(Step::Syntax);
            }
            if known {
                tried.push(Step::Known);
            }
        }
        Self {
            kind,
            command: matches!(rule, Some(MergeRule::Regenerate(_))),
            tried,
        }
    }
}

/// The merge of a file that both sides changed, `ours` and `theirs`, from `base`: its kind,
/// then its contents, in the namespace `ns`, as `how` says. The file merged is stored there.
pub(crate) async fn both<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    ns: &Namespace,
    path: &RepoPath,
    how: How<'_>,
    base: Option<File>,
    ours: File,
    theirs: File,
) -> Result<FileMerge, Error> {
    let Some(kind) = merged_kind(base.map(|file| file.kind), ours.kind, theirs.kind) else {
        return Ok(FileMerge::Conflict(Unsettled::untried(
            MergeConflictKind::Kind,
        )));
    };
    let base_content = base.map(|file| file.content);
    let whole = |file: File| {
        Ok(FileMerge::Merged(
            File {
                content: file.content,
                size: file.size,
                kind,
            },
            Vec::new(),
        ))
    };
    if ours.content == theirs.content || base_content == Some(theirs.content) {
        return whole(ours);
    }
    if base_content == Some(ours.content) {
        return whole(theirs);
    }
    let links = [
        base.map(|file| file.kind),
        Some(ours.kind),
        Some(theirs.kind),
    ]
    .contains(&Some(FileKind::Symlink));
    if links {
        return Ok(FileMerge::Conflict(Unsettled::untried(
            MergeConflictKind::Content,
        )));
    }
    let base_bytes = match base {
        Some(file) => content(engine, ns, file.content).await?,
        None => Vec::new(),
    };
    let ours_bytes = content(engine, ns, ours.content).await?;
    let theirs_bytes = content(engine, ns, theirs.content).await?;
    if [&base_bytes, &ours_bytes, &theirs_bytes]
        .iter()
        .any(|bytes| lines(bytes) > MAX_MERGE_LINES)
    {
        return Ok(FileMerge::Conflict(Unsettled::untried(
            MergeConflictKind::TooLarge,
        )));
    }
    let rule = how
        .attributes
        .and_then(|attributes| attributes.rules(path.as_str()).merge.cloned());
    let syntax = how.syntax.is_some();
    let mut resolution =
        match laddered(engine, path, how, [base_bytes, ours_bytes, theirs_bytes]).await {
            Ok(resolution) => resolution,
            Err(kind) => {
                return Ok(FileMerge::Conflict(Unsettled::tried(
                    kind,
                    rule.as_ref(),
                    syntax,
                    false,
                )));
            }
        };
    // Step 5, for the conflicts left, in one read: never for a file the rule `regenerate`
    // makes again where commands run.
    let known = how
        .known
        .filter(|_| !resolution.is_clean())
        .filter(|_| !matches!(rule, Some(MergeRule::Regenerate(_))));
    if let Some(onto) = known {
        crate::land::known::settle(engine, onto, path, &mut resolution).await?;
    }
    let Some(bytes) = resolution.content() else {
        return Ok(FileMerge::Conflict(Unsettled::tried(
            MergeConflictKind::Content,
            rule.as_ref(),
            syntax,
            known.is_some(),
        )));
    };
    let settled = resolution.settled().to_vec();
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let ids = engine.put_all(ns, vec![(bytes, None)]).await?;
    let Some(&content) = ids.first() else {
        return Err(Error::damaged(Damage::Derived(
            urd_derive::DeriveError::Missing {
                what: urd_derive::What::Content,
                id: Hash::of(Domain::Content, b""),
            },
        )));
    };
    Ok(FileMerge::Merged(
        File {
            content,
            size,
            kind,
        },
        settled,
    ))
}

/// As [`ladder`], with the rules and the syntax-tree merge of `how`: on a thread that may
/// block when the syntax-tree merge waits on a worker.
async fn laddered<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    path: &RepoPath,
    how: How<'_>,
    [base, ours, theirs]: [Vec<u8>; 3],
) -> Result<Resolution, MergeConflictKind> {
    match how.syntax {
        Some(syntax) => {
            let (attributes, syntax) = (how.attributes.cloned(), Arc::clone(syntax));
            let text = path.as_str().to_owned();
            engine
                .env()
                .blocking(move || {
                    ladder(
                        attributes.as_deref(),
                        Some(&*syntax),
                        &text,
                        [&base, &ours, &theirs],
                    )
                })
                .await
        }
        None => ladder(
            how.attributes.map(|attributes| &**attributes),
            None,
            path.as_str(),
            [&base, &ours, &theirs],
        ),
    }
}

/// The three versions `[base, ours, theirs]` of the file at `path` merged by the ladder
/// with no command and no known resolution: what the steps settled, and the conflicts they
/// left; or how the sides disagree, for files the ladder does not merge by lines.
fn ladder(
    attributes: Option<&Attributes>,
    syntax: Option<&dyn SyntaxMerge>,
    path: &str,
    [base, ours, theirs]: [&[u8]; 3],
) -> Result<Resolution, MergeConflictKind> {
    let ladder = Ladder {
        attributes,
        commands: None,
        syntax,
        known: None,
    };
    match ladder.resolve(path, base, ours, theirs) {
        Ok(resolution) => Ok(resolution),
        Err(TextError::TooManyLines) => Err(MergeConflictKind::TooLarge),
        Err(TextError::NotText) => Err(MergeConflictKind::Binary),
        Err(_) => Err(MergeConflictKind::Content),
    }
}

/// The kind of a file merged from `base` (if the file was there), `ours` and `theirs`;
/// none if both sides changed it, differently.
pub(crate) fn merged_kind(
    base: Option<FileKind>,
    ours: FileKind,
    theirs: FileKind,
) -> Option<FileKind> {
    if ours == theirs {
        Some(ours)
    } else if base == Some(ours) {
        Some(theirs)
    } else if base == Some(theirs) {
        Some(ours)
    } else {
        None
    }
}

/// How many lines `bytes` hold: one per line break, and one more for a last line without
/// one.
#[allow(
    clippy::naive_bytecount,
    reason = "one count for each file merged, which no dependency is worth"
)]
fn lines(bytes: &[u8]) -> usize {
    let breaks = bytes.iter().filter(|&&byte| byte == b'\n').count();
    breaks + usize::from(bytes.last().is_some_and(|&byte| byte != b'\n'))
}

/// The contents `id`, in the namespace `ns`, which a known changeset names.
async fn content<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    ns: &Namespace,
    id: ContentId,
) -> Result<Vec<u8>, Error> {
    match engine.read_content_in(ns, id).await? {
        Some(bytes) => Ok(bytes),
        None => Err(Error::damaged(Damage::Derived(
            urd_derive::DeriveError::Missing {
                what: urd_derive::What::Content,
                id: id.hash(),
            },
        ))),
    }
}

/// The rules of the attributes file of the tree `tree`, if it has one the caller reads,
/// within the bounds a working copy reads it in: a regular or executable file of at most
/// [`MAX_ATTRIBUTES_BYTES`], not empty, holding a rule.
pub(crate) async fn read_attributes<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    tree: Option<TreeId>,
) -> Result<Option<Arc<Attributes>>, Error> {
    let Some(tree) = tree else {
        return Ok(None);
    };
    let Ok(path) = RepoPath::new(ATTRIBUTES_FILE) else {
        return Ok(None);
    };
    let Some(Entry::File {
        content: id,
        size,
        kind: FileKind::Regular | FileKind::Executable,
    }) = engine.lookup(tree, &path).await?
    else {
        return Ok(None);
    };
    if size == 0 || size > MAX_ATTRIBUTES_BYTES {
        return Ok(None);
    }
    match engine
        .read_content_in(&regions.namespace_of(&path), id)
        .await
    {
        Ok(Some(bytes)) => {
            // A line that does not read is left out: the others still hold.
            let (attributes, _) = Attributes::parse(&bytes);
            Ok((!attributes.is_empty()).then(|| Arc::new(attributes)))
        }
        // Rules the caller may not read are no rules.
        Ok(None) | Err(Error::Refused(_)) => Ok(None),
        Err(error) => Err(error),
    }
}
