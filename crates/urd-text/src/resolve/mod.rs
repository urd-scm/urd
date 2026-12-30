//! The resolver: the conflicts of a three-way merge settled without a person, step by step.

mod learn;
mod realign;
mod union;

use crate::attributes::{Attributes, Command, MergeRule, PathRules};
use crate::render::{Markers, line_ending, marker_len_of, marker_run};
use crate::{Chunk, Labels, Merge, TextError, is_text, merge};

pub use learn::Learned;

/// A step of the ladder: what settled a conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Step {
    /// The conflict's lines aligned again on their own, once the lines both sides share at
    /// its edges left it.
    Realign,
    /// The three versions reformatted by the formatter the repository declares, and merged
    /// again.
    Format,
    /// The rule `union`: both sides' lines.
    Union,
    /// The rule `ours`: the whole file of our side.
    Ours,
    /// The rule `theirs`: the whole file of their side.
    Theirs,
    /// The rule `regenerate`: the file made again by the declared command, after the merge.
    Regenerate,
    /// The syntax-tree merge.
    Syntax,
    /// A resolution kept from an earlier one of the same conflict.
    Known,
}

impl Step {
    /// The step's word, as documents write it: `re-align`, `format`, `union`, `ours`,
    /// `theirs`, `regenerate`, `syntax` or `known`.
    pub fn word(self) -> &'static str {
        match self {
            Self::Realign => "re-align",
            Self::Format => "format",
            Self::Union => "union",
            Self::Ours => "ours",
            Self::Theirs => "theirs",
            Self::Regenerate => "regenerate",
            Self::Syntax => "syntax",
            Self::Known => "known",
        }
    }

    /// The step's place on the ladder, from 1 to 5: the file rules are all 3.
    pub fn number(self) -> u8 {
        match self {
            Self::Realign => 1,
            Self::Format => 2,
            Self::Union | Self::Ours | Self::Theirs | Self::Regenerate => 3,
            Self::Syntax => 4,
            Self::Known => 5,
        }
    }

    /// The step whose word is `word`.
    pub fn from_word(word: &str) -> Option<Self> {
        [
            Self::Realign,
            Self::Format,
            Self::Union,
            Self::Ours,
            Self::Theirs,
            Self::Regenerate,
            Self::Syntax,
            Self::Known,
        ]
        .into_iter()
        .find(|step| step.word() == word)
    }
}

/// How many conflicts of a file a step settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Settled {
    /// The step.
    pub step: Step,
    /// How many conflicts it settled: the hunks as they stood when they reached it.
    pub hunks: usize,
}

/// The three sides of a conflict, or of a whole file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Sides<'a> {
    /// The base's lines.
    pub base: &'a [u8],
    /// Our side's lines.
    pub ours: &'a [u8],
    /// Their side's lines.
    pub theirs: &'a [u8],
}

impl Sides<'_> {
    /// The sides with ours and theirs exchanged: the same conflict met from the other
    /// side. A store of known resolutions looks for the sides as they come, then swapped,
    /// as a person settles a conflict met from the other side in the other order (our
    /// lines then theirs, say).
    #[must_use]
    pub fn swapped(self) -> Self {
        Self {
            base: self.base,
            ours: self.theirs,
            theirs: self.ours,
        }
    }
}

/// Runs the commands the repository declares, for step 2 (formatters) and the rule
/// `regenerate`, on the client only: the server never runs a command. An implementation
/// runs a command only if the user's own configuration allows it whole, its program and
/// every argument, never through a shell, and within a time limit: the arguments of a
/// common program can make it do anything.
pub trait Commands: Send + Sync {
    /// Whether the user allows `command` to run: the program and its arguments.
    fn allows(&self, command: &Command) -> bool;

    /// What the formatter `command` writes for `input`, the file at `path`, given on its
    /// standard input; `None` if it is not allowed, fails, or takes too long.
    fn format(&self, path: &str, command: &Command, input: &[u8]) -> Option<Vec<u8>>;
}

/// The syntax-tree merge, step 4: a file merged node by node, as its language reads it.
///
/// The ladder calls it with the whole files of a merge that conflicts still, once steps 1
/// to 3 settled what they could, and takes its answer only if it settles every conflict.
pub trait SyntaxMerge: Send + Sync {
    /// The file at `path` merged by its syntax tree, if this step handles its language and
    /// leaves no conflict; `None` otherwise, and the ladder goes on with the conflicts by
    /// lines.
    fn merge(&self, path: &str, base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>>;
}

/// Resolutions kept from conflicts settled before, step 5, by the path of each conflict's
/// file and its three sides: the same sides in another file may have been settled
/// otherwise there.
pub trait Known: Send + Sync {
    /// The lines that settled the conflict `sides` of the file at `path` before, if a
    /// resolution of it is kept.
    fn get(&self, path: &str, sides: Sides<'_>) -> Option<Vec<u8>>;
}

/// The steps a merge may take, and what they need: the repository's rules, and the client's
/// commands, syntax-tree merge and known resolutions where it has them. The default takes
/// step 1 alone.
#[derive(Clone, Copy, Default)]
pub struct Ladder<'a> {
    /// The rules the repository declares in its attributes file.
    pub attributes: Option<&'a Attributes>,
    /// The commands the client may run: none on a server.
    pub commands: Option<&'a dyn Commands>,
    /// The syntax-tree merge, if there is one.
    pub syntax: Option<&'a dyn SyntaxMerge>,
    /// The known resolutions, if they are kept.
    pub known: Option<&'a dyn Known>,
}

impl std::fmt::Debug for Ladder<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ladder")
            .field("attributes", &self.attributes)
            .field("commands", &self.commands.is_some())
            .field("syntax", &self.syntax.is_some())
            .field("known", &self.known.is_some())
            .finish()
    }
}

/// A piece of a resolution: lines settled, or a conflict left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Piece {
    /// Lines the merge takes.
    Clean(Vec<u8>),
    /// A conflict: the base's, our and their lines.
    Conflict(Hunk),
}

/// The three sides of a conflict, owned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hunk {
    pub(crate) base: Vec<u8>,
    pub(crate) ours: Vec<u8>,
    pub(crate) theirs: Vec<u8>,
}

impl Hunk {
    fn sides(&self) -> Sides<'_> {
        Sides {
            base: &self.base,
            ours: &self.ours,
            theirs: &self.theirs,
        }
    }
}

/// A merge once the ladder settled what it could: the merged file, or the conflicts left
/// with the lines settled around them, and what settled what.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolution {
    pieces: Vec<Piece>,
    settled: Vec<Settled>,
    regenerate: Option<Command>,
    /// The commands the steps did not run, as the client's commands do not allow them.
    refused: Vec<Command>,
    /// The longest run of one marker character that starts a line of the three files.
    marker_run: usize,
    /// The line ending of the markers, by the three files.
    eol: &'static [u8],
}

impl Resolution {
    /// Whether no conflict is left.
    pub fn is_clean(&self) -> bool {
        self.conflicts() == 0
    }

    /// How many conflicts are left.
    pub fn conflicts(&self) -> usize {
        self.pieces
            .iter()
            .filter(|piece| matches!(piece, Piece::Conflict(_)))
            .count()
    }

    /// The merged file, if no conflict is left.
    pub fn content(&self) -> Option<Vec<u8>> {
        let mut content = Vec::new();
        for piece in &self.pieces {
            match piece {
                Piece::Clean(bytes) => content.extend_from_slice(bytes),
                Piece::Conflict(_) => return None,
            }
        }
        Some(content)
    }

    /// The conflicts left, in order, each as its three sides.
    pub fn hunks(&self) -> impl Iterator<Item = Sides<'_>> {
        self.pieces.iter().filter_map(|piece| match piece {
            Piece::Conflict(hunk) => Some(hunk.sides()),
            Piece::Clean(_) => None,
        })
    }

    /// What each step settled, in the order of the steps; a step that settled nothing is
    /// not there.
    pub fn settled(&self) -> &[Settled] {
        &self.settled
    }

    /// How many conflicts the steps settled in all.
    pub fn settled_hunks(&self) -> usize {
        self.settled.iter().map(|settled| settled.hunks).sum()
    }

    /// The command that makes the file again, if the rule `regenerate` applies, its
    /// command allowed by the ladder's [`Commands`], and conflicts were left for it: the
    /// caller runs it once the merge is written, and the file is then what it wrote (see
    /// [`Step::Regenerate`]). A command not allowed leaves the file as if it had no rule.
    pub fn regenerate(&self) -> Option<&Command> {
        self.regenerate.as_ref()
    }

    /// The commands a step would have run had the client's [`Commands`] allowed them: a
    /// formatter or a command of `regenerate` declared for the path, once conflicts reached
    /// its step. Each such step was skipped, as if no command were declared; nothing is
    /// noted without commands, as on a server.
    pub fn refused(&self) -> &[Command] {
        &self.refused
    }

    /// The resolution as one file: the merged file if no conflict is left, else the lines
    /// settled with each conflict between markers, as [`Merge::render`] writes them.
    ///
    /// # Errors
    ///
    /// [`TextError::LineBreakInLabel`] if a label holds `\n` or `\r`.
    pub fn render(&self, labels: &Labels<'_>) -> Result<Vec<u8>, TextError> {
        labels.check()?;
        if let Some(content) = self.content() {
            return Ok(content);
        }
        // A settled piece may hold lines none of the three files held, from a formatter
        // or a known resolution: no line may be taken for a marker.
        let run = self
            .pieces
            .iter()
            .filter_map(|piece| match piece {
                Piece::Clean(bytes) => Some(marker_run(bytes)),
                Piece::Conflict(_) => None,
            })
            .fold(self.marker_run, usize::max);
        let markers = Markers {
            len: marker_len_of(run),
            eol: self.eol,
        };
        let mut out = Vec::new();
        for piece in &self.pieces {
            match piece {
                Piece::Clean(bytes) => out.extend_from_slice(bytes),
                Piece::Conflict(hunk) => {
                    markers.line(&mut out, b'<', labels.left);
                    markers.side(&mut out, &hunk.ours);
                    markers.line(&mut out, b'|', labels.base);
                    markers.side(&mut out, &hunk.base);
                    markers.line(&mut out, b'=', "");
                    markers.side(&mut out, &hunk.theirs);
                    markers.line(&mut out, b'>', labels.right);
                }
            }
        }
        Ok(out)
    }

    /// The resolution of the line merge `merged` before any step: its conflicts, with the
    /// lines it takes around them.
    pub fn of_merge(merged: &Merge<'_>) -> Self {
        let files = Sides {
            base: merged.base(),
            ours: merged.left(),
            theirs: merged.right(),
        };
        Self::new(files, pieces_of(merged))
    }

    /// Step 5 alone, for a caller that looks known resolutions up only once the steps
    /// before left conflicts, as a server reads them from its store for the conflicts left:
    /// each conflict left that `known` settles, by the path of the file and the conflict's
    /// sides, as [`Ladder::resolve`] settles it given `known`. Nothing once the rule
    /// `regenerate` took the file.
    pub fn settle_known(&mut self, path: &str, known: &dyn Known) {
        if self.regenerate.is_some() {
            return;
        }
        let mut settled = 0;
        for piece in &mut self.pieces {
            if let Piece::Conflict(hunk) = piece
                && let Some(lines) = known.get(path, hunk.sides())
            {
                *piece = Piece::Clean(lines);
                settled += 1;
            }
        }
        self.pieces = joined(std::mem::take(&mut self.pieces));
        self.note(Step::Known, settled);
    }

    /// What a person or an agent settled, given the file they committed after this
    /// resolution: for each conflict left whose place in `committed` is certain, its sides
    /// and the lines that took its place. See [`Learned`].
    pub fn learn(&self, committed: &[u8]) -> Vec<Learned> {
        learn::learn(&self.pieces, committed)
    }

    /// A resolution of the whole files that is `pieces`.
    fn new(files: Sides<'_>, pieces: Vec<Piece>) -> Self {
        let pieces = joined(pieces);
        // The markers matter only where conflicts are: a clean merge reads no file again.
        let conflicted = pieces
            .iter()
            .any(|piece| matches!(piece, Piece::Conflict(_)));
        let (marker_run, eol) = if conflicted {
            (
                [files.base, files.ours, files.theirs]
                    .iter()
                    .map(|file| marker_run(file))
                    .max()
                    .unwrap_or(0),
                line_ending([files.ours, files.theirs, files.base]),
            )
        } else {
            (0, &b"\n"[..])
        };
        Self {
            pieces,
            settled: Vec::new(),
            regenerate: None,
            refused: Vec::new(),
            marker_run,
            eol,
        }
    }

    /// Notes that `step` settled `hunks` conflicts.
    fn note(&mut self, step: Step, hunks: usize) {
        if hunks == 0 {
            return;
        }
        match self.settled.iter_mut().find(|settled| settled.step == step) {
            Some(settled) => settled.hunks += hunks,
            None => self.settled.push(Settled { step, hunks }),
        }
    }

    /// Settles every conflict left with the whole file `content`, by `step`.
    fn settle_all(&mut self, step: Step, content: Vec<u8>) {
        let hunks = self.conflicts();
        self.pieces = vec![Piece::Clean(content)];
        self.note(step, hunks);
    }
}

/// `pieces` with the clean pieces that follow each other joined, and the empty ones gone.
fn joined(pieces: Vec<Piece>) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::with_capacity(pieces.len());
    for piece in pieces {
        match piece {
            Piece::Clean(bytes) if bytes.is_empty() => {}
            Piece::Clean(bytes) => match out.last_mut() {
                Some(Piece::Clean(last)) => last.extend_from_slice(&bytes),
                _ => out.push(Piece::Clean(bytes)),
            },
            conflict @ Piece::Conflict(_) => out.push(conflict),
        }
    }
    out
}

/// The pieces of a merge: each conflict owned, the lines taken between them.
fn pieces_of(merged: &Merge<'_>) -> Vec<Piece> {
    merged
        .chunks()
        .iter()
        .map(|chunk| piece_of(merged, chunk))
        .collect()
}

/// The piece of one chunk of a merge.
fn piece_of(merged: &Merge<'_>, chunk: &Chunk) -> Piece {
    let slice = |file: &[u8], range: &std::ops::Range<usize>| {
        file.get(range.clone()).unwrap_or_default().to_vec()
    };
    match merged.taken(chunk) {
        Some(taken) => Piece::Clean(taken.to_vec()),
        None => Piece::Conflict(Hunk {
            base: slice(merged.base(), &chunk.base),
            ours: slice(merged.left(), &chunk.left),
            theirs: slice(merged.right(), &chunk.right),
        }),
    }
}

impl<'a> Ladder<'a> {
    /// The command of the rule `regenerate` declared for the file at `path` that the
    /// ladder's [`Commands`] do not allow; `None` without commands. When the merge of a
    /// binary file fails with [`TextError::NotText`], it names the command the user may
    /// allow to settle it.
    pub fn refused_regenerate(&self, path: &str) -> Option<&'a Command> {
        let commands = self.commands?;
        match self.attributes?.rules(path).merge {
            Some(MergeRule::Regenerate(command)) if !commands.allows(command) => Some(command),
            _ => None,
        }
    }

    /// Merges `ours` and `theirs`, two versions of `base`, the file at `path` (a path of
    /// the repository, `/` between names), and settles what conflicts it can, step by
    /// step: see the [crate documentation](crate#the-resolver).
    ///
    /// # Errors
    ///
    /// - [`TextError::NotText`] if no whole-file case applies and a file is binary, or the
    ///   rule `binary` holds for the path, and no rule settles it.
    /// - [`TextError::TooManyLines`] if a file holds more than
    ///   [`MAX_LINES`](crate::MAX_LINES) lines.
    pub fn resolve(
        &self,
        path: &str,
        base: &[u8],
        ours: &[u8],
        theirs: &[u8],
    ) -> Result<Resolution, TextError> {
        let files = Sides { base, ours, theirs };
        let mut rules = self
            .attributes
            .map_or_else(PathRules::default, |attributes| attributes.rules(path));
        // A command the client may not run leaves the file as if it had no rule; the
        // client is told of it if conflicts reach the rule.
        let mut refused = None;
        if let Some(MergeRule::Regenerate(command)) = rules.merge
            && !self
                .commands
                .is_some_and(|commands| commands.allows(command))
        {
            rules.merge = None;
            refused = self.commands.map(|_| command);
        }
        let whole_case = ours == theirs || base == ours || base == theirs;
        let binary = !whole_case
            && (matches!(rules.merge, Some(MergeRule::Binary))
                || !(is_text(base) && is_text(ours) && is_text(theirs)));
        if binary {
            return binary_rule(files, &rules);
        }
        let merged = merge(base, ours, theirs)?;
        if let Some(content) = merged.content() {
            return Ok(Resolution::new(files, vec![Piece::Clean(content)]));
        }
        let mut resolution = Resolution::new(files, pieces_of(&merged));
        realign::run(&mut resolution);
        if !resolution.is_clean() {
            self.format(path, files, &rules, &mut resolution);
        }
        if !resolution.is_clean() {
            resolution.refused.extend(refused.cloned());
            file_rule(files, &rules, &mut resolution);
        }
        if !resolution.is_clean()
            && resolution.regenerate.is_none()
            && let Some(syntax) = self.syntax
            && let Some(content) = syntax.merge(path, base, ours, theirs)
        {
            resolution.settle_all(Step::Syntax, content);
        }
        if !resolution.is_clean() && resolution.regenerate.is_none() {
            self.known(path, &mut resolution);
        }
        Ok(resolution)
    }

    /// Step 2: the three versions reformatted by the formatter the repository declares for
    /// the path, and merged again; taken if that merge settles every conflict.
    fn format(
        &self,
        path: &str,
        files: Sides<'_>,
        rules: &PathRules<'_>,
        resolution: &mut Resolution,
    ) {
        let (Some(command), Some(commands)) = (rules.format, self.commands) else {
            return;
        };
        if !commands.allows(command) {
            resolution.refused.push(command.clone());
            return;
        }
        let format = |file: &[u8]| commands.format(path, command, file);
        let Some(base) = format(files.base) else {
            return;
        };
        let Some(ours) = format(files.ours) else {
            return;
        };
        let Some(theirs) = format(files.theirs) else {
            return;
        };
        let formatted = Sides {
            base: &base,
            ours: &ours,
            theirs: &theirs,
        };
        let Ok(merged) = merge(&base, &ours, &theirs) else {
            return;
        };
        let mut again = Resolution::new(formatted, pieces_of(&merged));
        realign::run(&mut again);
        if let Some(content) = again.content() {
            resolution.settle_all(Step::Format, content);
        }
    }

    /// Step 5: each conflict left that a known resolution settles.
    fn known(&self, path: &str, resolution: &mut Resolution) {
        if let Some(known) = self.known {
            resolution.settle_known(path, known);
        }
    }
}

/// A merge of files that are not merged by lines: settled whole by the rule `ours` or
/// `theirs`, left to the command of the rule `regenerate`, or refused.
fn binary_rule(files: Sides<'_>, rules: &PathRules<'_>) -> Result<Resolution, TextError> {
    let whole = Piece::Conflict(Hunk {
        base: files.base.to_vec(),
        ours: files.ours.to_vec(),
        theirs: files.theirs.to_vec(),
    });
    let mut resolution = Resolution::new(files, vec![whole]);
    match rules.merge {
        Some(MergeRule::Ours) => resolution.settle_all(Step::Ours, files.ours.to_vec()),
        Some(MergeRule::Theirs) => {
            resolution.settle_all(Step::Theirs, files.theirs.to_vec());
        }
        Some(MergeRule::Regenerate(command)) => resolution.regenerate = Some(command.clone()),
        _ => return Err(TextError::NotText),
    }
    Ok(resolution)
}

/// Step 3: the rule the repository declares for the path.
fn file_rule(files: Sides<'_>, rules: &PathRules<'_>, resolution: &mut Resolution) {
    match rules.merge {
        Some(MergeRule::Union) => union::run(resolution),
        Some(MergeRule::Ours) => resolution.settle_all(Step::Ours, files.ours.to_vec()),
        Some(MergeRule::Theirs) => resolution.settle_all(Step::Theirs, files.theirs.to_vec()),
        Some(MergeRule::Regenerate(command)) => resolution.regenerate = Some(command.clone()),
        // A binary path never reaches the line merge.
        Some(MergeRule::Binary) | None => {}
    }
}
