//! Who did a piece of work beside its person, when an agent did it: the model it runs on,
//! named exactly, and the id and the program it gives.
//!
//! An agent has no account: it works with its person's token or key, so its work is its
//! person's. What it declares of itself is told beside the person, and kept with what it
//! makes: in the [`Provenance`] of a changeset, and with an attestation. It is declared, not
//! proven: a missing or wrong one is no security matter, since whose work it is is known,
//! and nothing is checked beyond its format.
//!
//! # The model
//!
//! A [`Model`] is three parts separated by commas, `provider,family,version`, as
//! `acme,large,2.1`: never fewer, so that one model has one spelling. Each part holds
//! lowercase letters, digits, `.`, `_` and `-`, and is not empty. The version starts with
//! numbers separated by dots, each without a leading zero (`2`, `2.1`, `10.0.3`): those are
//! what rules compare, a missing number counting as 0. What follows a `-` after them is
//! kept and shown, never compared (`2.1-preview`). A model is at most [`MAX_MODEL_LEN`]
//! bytes.
//!
//! Versions compare within one provider and family alone ([`Model::compare_version`]):
//! nothing says whether one family is above another. A [`ModelPattern`] is what a rule
//! names: a model, and a `+` for that version or a later one (`acme,large,2.1+`), or none
//! for that version alone.
//!
//! # Beside the model
//!
//! An agent may also give its **id** ([`AgentId`]), which tells two agents of one person
//! apart, and its **program** with its version ([`AgentProgram`], as `acme-cli/3.1`). Each
//! is 1 to 128 bytes, with no control character and no white space. Only the model is
//! required: an agent that had to give all three would rather give none.
//!
//! # In a changeset
//!
//! The fields of [`Provenance`] hold it, with no change of format
//! ([`Agent::provenance`]): `model` is the model's text; `agent`, which the format requires,
//! is the program, or [`UNKNOWN_PROGRAM`] when none was given; `session` is the id. A
//! provenance without a model names no agent ([`Agent::from_provenance`]).

use std::cmp::Ordering;
use std::fmt;

use crate::changeset::Provenance;

/// The longest model, in bytes.
pub const MAX_MODEL_LEN: usize = 128;

/// The longest id of an agent, in bytes.
pub const MAX_AGENT_ID_LEN: usize = 128;

/// The longest program of an agent, in bytes.
pub const MAX_PROGRAM_LEN: usize = 128;

/// The program a provenance names when the agent gave none: the field is required.
pub const UNKNOWN_PROGRAM: &str = "unknown";

/// The model an agent runs on: `provider,family,version`. See the [module
/// documentation](self).
///
/// ```
/// use urd_types::agent::Model;
///
/// let model = Model::new("acme,large,2.10-preview")?;
/// assert_eq!(model.family(), "large");
/// assert_eq!(model.numbers(), [2, 10]);
/// assert_eq!(model.suffix(), Some("preview"));
/// assert!(Model::new("acme,large").is_err());
/// # Ok::<(), urd_types::agent::AgentError>(())
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Model {
    /// The text, as given.
    text: String,
    /// Where the family starts: after the first comma.
    family: usize,
    /// Where the version starts: after the second comma.
    version: usize,
    /// The numbers the version starts with.
    numbers: Vec<u64>,
}

/// Which part of an agent's identity is wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentPart {
    /// The model as a whole.
    Model,
    /// The model's provider, its first part.
    Provider,
    /// The model's family, its second part.
    Family,
    /// The model's version, its third part.
    Version,
    /// The agent's id.
    Id,
    /// The agent's program.
    Program,
}

/// What is wrong with a part of an agent's identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentProblem {
    /// The part is not there: the model has fewer than three parts.
    Missing,
    /// The part is empty.
    Empty,
    /// The part is longer than it may be.
    TooLong,
    /// The part holds a character it may not.
    Char(char),
    /// The model has more than three parts.
    TooManyParts,
    /// The version does not start with numbers separated by dots, each without a leading
    /// zero and within 64 bits, followed by nothing or by a `-` and more.
    Version,
}

/// Why a model, an id or a program is refused: which part, and what is wrong with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AgentError {
    /// The part.
    pub part: AgentPart,
    /// What is wrong with it.
    pub problem: AgentProblem,
}

impl AgentError {
    const fn new(part: AgentPart, problem: AgentProblem) -> Self {
        Self { part, problem }
    }
}

/// How a model is written, for the errors that need an example.
const MODEL_FORM: &str = "a model is provider,family,version, as acme,large,2.1";

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let part = match self.part {
            AgentPart::Model => "the model",
            AgentPart::Provider => "the model's provider",
            AgentPart::Family => "the model's family",
            AgentPart::Version => "the model's version",
            AgentPart::Id => "the agent's id",
            AgentPart::Program => "the agent's program",
        };
        let of_model = !matches!(self.part, AgentPart::Id | AgentPart::Program);
        match self.problem {
            AgentProblem::Missing => {
                let missing = match self.part {
                    AgentPart::Provider => "provider",
                    AgentPart::Family => "family",
                    _ => "version",
                };
                write!(f, "the model has no {missing}: {MODEL_FORM}")
            }
            AgentProblem::Empty if of_model => write!(f, "{part} is empty: {MODEL_FORM}"),
            AgentProblem::Empty => write!(f, "{part} is empty"),
            AgentProblem::TooLong => {
                let max = match self.part {
                    AgentPart::Id => MAX_AGENT_ID_LEN,
                    AgentPart::Program => MAX_PROGRAM_LEN,
                    _ => MAX_MODEL_LEN,
                };
                write!(f, "{part} is longer than {max} bytes")
            }
            AgentProblem::Char(c) if of_model => write!(
                f,
                "{part} holds {c:?}: a part of a model holds lowercase letters, digits, '.', \
                 '_' and '-'"
            ),
            AgentProblem::Char(c) => write!(
                f,
                "{part} holds {c:?}: it holds no control character and no white space"
            ),
            AgentProblem::TooManyParts => {
                write!(f, "the model has more than three parts: {MODEL_FORM}")
            }
            AgentProblem::Version => write!(
                f,
                "{part} does not start with numbers separated by dots, each without a leading \
                 zero: as 2.1, or 2.1-preview"
            ),
        }
    }
}

impl std::error::Error for AgentError {}

/// Whether `c` may be in a part of a model.
const fn model_char(c: char) -> bool {
    matches!(c, 'a'..='z' | '0'..='9' | '.' | '_' | '-')
}

/// Checks `part`, the part `which` of a model: not empty, of the characters of a model.
fn check_part(part: &str, which: AgentPart) -> Result<(), AgentError> {
    if part.is_empty() {
        return Err(AgentError::new(which, AgentProblem::Empty));
    }
    match part.chars().find(|&c| !model_char(c)) {
        Some(c) => Err(AgentError::new(which, AgentProblem::Char(c))),
        None => Ok(()),
    }
}

/// The numbers the version `version` starts with, and its suffix: what follows the `-`.
fn version_numbers(version: &str) -> Result<Vec<u64>, AgentError> {
    let bad = AgentError::new(AgentPart::Version, AgentProblem::Version);
    let numbers = match version.split_once('-') {
        Some((_, "")) => return Err(bad),
        Some((numbers, _)) => numbers,
        None => version,
    };
    let mut parsed = Vec::new();
    for number in numbers.split('.') {
        let digits = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
        if !digits || (number.len() > 1 && number.starts_with('0')) {
            return Err(bad);
        }
        parsed.push(number.parse().map_err(|_| bad)?);
    }
    Ok(parsed)
}

impl Model {
    /// Reads `text` as a model.
    ///
    /// # Errors
    ///
    /// The first part, in order, that is missing, empty, or holds a character it may not;
    /// more than three parts; a version that does not start with numbers; a model longer
    /// than [`MAX_MODEL_LEN`].
    pub fn new(text: &str) -> Result<Self, AgentError> {
        if text.is_empty() {
            return Err(AgentError::new(AgentPart::Model, AgentProblem::Empty));
        }
        if text.len() > MAX_MODEL_LEN {
            return Err(AgentError::new(AgentPart::Model, AgentProblem::TooLong));
        }
        let mut parts = text.splitn(4, ',');
        let mut found = [""; 3];
        let which = [AgentPart::Provider, AgentPart::Family, AgentPart::Version];
        for (slot, which) in found.iter_mut().zip(which) {
            let part = parts
                .next()
                .ok_or(AgentError::new(which, AgentProblem::Missing))?;
            check_part(part, which)?;
            *slot = part;
        }
        if parts.next().is_some() {
            return Err(AgentError::new(
                AgentPart::Model,
                AgentProblem::TooManyParts,
            ));
        }
        let [provider, family, version] = found;
        let numbers = version_numbers(version)?;
        Ok(Self {
            text: text.to_owned(),
            family: provider.len() + 1,
            version: provider.len() + family.len() + 2,
            numbers,
        })
    }

    /// The model as text.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Its provider, the first part.
    pub fn provider(&self) -> &str {
        &self.text[..self.family - 1]
    }

    /// Its family, the second part.
    pub fn family(&self) -> &str {
        &self.text[self.family..self.version - 1]
    }

    /// Its version, the third part, whole.
    pub fn version(&self) -> &str {
        &self.text[self.version..]
    }

    /// The numbers its version starts with.
    pub fn numbers(&self) -> &[u64] {
        &self.numbers
    }

    /// What follows the `-` after the numbers of its version, if anything: kept and shown,
    /// never compared.
    pub fn suffix(&self) -> Option<&str> {
        self.version().split_once('-').map(|(_, suffix)| suffix)
    }

    /// Whether `other` is of the same provider and family.
    pub fn same_family(&self, other: &Self) -> bool {
        self.provider() == other.provider() && self.family() == other.family()
    }

    /// The order of its version and `other`'s, by their numbers, a missing number counting
    /// as 0: `None` for a model of another provider or family, which has no order with it.
    pub fn compare_version(&self, other: &Self) -> Option<Ordering> {
        if !self.same_family(other) {
            return None;
        }
        let len = self.numbers.len().max(other.numbers.len());
        let at = |numbers: &[u64], n: usize| numbers.get(n).copied().unwrap_or(0);
        Some(
            (0..len)
                .map(|n| at(&self.numbers, n).cmp(&at(&other.numbers, n)))
                .find(|order| order.is_ne())
                .unwrap_or(Ordering::Equal),
        )
    }
}

impl fmt::Display for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl fmt::Debug for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Model({:?})", self.text)
    }
}

impl std::str::FromStr for Model {
    type Err = AgentError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::new(text)
    }
}

/// The models a rule takes: a model, and with a `+`, its version or a later one of its
/// provider and family (`acme,large,2.1+`); without, that version alone (`acme,large,2.1`).
///
/// ```
/// use urd_types::agent::{Model, ModelPattern};
///
/// let pattern = ModelPattern::new("acme,large,2.1+")?;
/// assert!(pattern.matches(&Model::new("acme,large,2.10")?));
/// assert!(!pattern.matches(&Model::new("acme,small,9")?));
/// # Ok::<(), urd_types::agent::AgentError>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelPattern {
    /// The model.
    model: Model,
    /// Whether later versions match too.
    or_later: bool,
}

impl ModelPattern {
    /// Reads `text` as a pattern: a model, perhaps followed by `+`.
    ///
    /// # Errors
    ///
    /// Those of [`Model::new`] for the model.
    pub fn new(text: &str) -> Result<Self, AgentError> {
        let (model, or_later) = match text.strip_suffix('+') {
            Some(model) => (model, true),
            None => (text, false),
        };
        Ok(Self {
            model: Model::new(model)?,
            or_later,
        })
    }

    /// The model it names.
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// Whether later versions than its model's match too.
    pub fn or_later(&self) -> bool {
        self.or_later
    }

    /// Whether `model` is one it takes: of its provider and family, of its version, or a
    /// later one if it says so.
    pub fn matches(&self, model: &Model) -> bool {
        match model.compare_version(&self.model) {
            Some(Ordering::Equal) => true,
            Some(Ordering::Greater) => self.or_later,
            Some(Ordering::Less) | None => false,
        }
    }
}

impl fmt::Display for ModelPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.model.as_str())?;
        if self.or_later {
            f.write_str("+")?;
        }
        Ok(())
    }
}

impl std::str::FromStr for ModelPattern {
    type Err = AgentError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::new(text)
    }
}

/// Checks `text` as a part `which` of an agent beside its model: 1 to `max` bytes, no
/// control character, no white space.
fn check_text(text: &str, which: AgentPart, max: usize) -> Result<(), AgentError> {
    if text.is_empty() {
        return Err(AgentError::new(which, AgentProblem::Empty));
    }
    if text.len() > max {
        return Err(AgentError::new(which, AgentProblem::TooLong));
    }
    match text.chars().find(|c| c.is_control() || c.is_whitespace()) {
        Some(c) => Err(AgentError::new(which, AgentProblem::Char(c))),
        None => Ok(()),
    }
}

/// The id an agent gives itself, which tells two agents of one person apart: 1 to
/// [`MAX_AGENT_ID_LEN`] bytes, no control character, no white space.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AgentId(String);

impl AgentId {
    /// Checks `text` as an id.
    ///
    /// # Errors
    ///
    /// An empty id, one too long, or one with a control character or white space.
    pub fn new(text: &str) -> Result<Self, AgentError> {
        check_text(text, AgentPart::Id, MAX_AGENT_ID_LEN).map(|()| Self(text.to_owned()))
    }

    /// The id as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The program an agent runs in, with its version (`acme-cli/3.1`): 1 to
/// [`MAX_PROGRAM_LEN`] bytes, no control character, no white space.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AgentProgram(String);

impl AgentProgram {
    /// Checks `text` as a program.
    ///
    /// # Errors
    ///
    /// An empty program, one too long, or one with a control character or white space.
    pub fn new(text: &str) -> Result<Self, AgentError> {
        check_text(text, AgentPart::Program, MAX_PROGRAM_LEN).map(|()| Self(text.to_owned()))
    }

    /// The program as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AgentProgram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An agent, as it declares itself beside its person: its model, and its id and its program
/// when it gives them.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Agent {
    /// The model, exactly.
    pub model: Model,
    /// Its id, if it gave one.
    pub id: Option<AgentId>,
    /// Its program, if it gave one.
    pub program: Option<AgentProgram>,
}

impl Agent {
    /// An agent of `model` that gave nothing else.
    pub fn of(model: Model) -> Self {
        Self {
            model,
            id: None,
            program: None,
        }
    }

    /// The provenance of a changeset it makes: the model, the program or
    /// [`UNKNOWN_PROGRAM`], and the id as the session.
    pub fn provenance(&self) -> Provenance {
        Provenance {
            agent: self
                .program
                .as_ref()
                .map_or(UNKNOWN_PROGRAM, AgentProgram::as_str)
                .to_owned(),
            model: Some(self.model.as_str().to_owned()),
            session: self.id.as_ref().map(|id| id.as_str().to_owned()),
            on_behalf_of: None,
            transcript: None,
            extra: std::collections::BTreeMap::new(),
        }
    }

    /// The agent `provenance` names: none if it names no model.
    ///
    /// # Errors
    ///
    /// A model, a session or a program (other than [`UNKNOWN_PROGRAM`]) that is not one an
    /// agent may give.
    pub fn from_provenance(provenance: &Provenance) -> Result<Option<Self>, AgentError> {
        let Some(model) = &provenance.model else {
            return Ok(None);
        };
        let model = Model::new(model)?;
        let id = provenance
            .session
            .as_deref()
            .map(AgentId::new)
            .transpose()?;
        let program = match provenance.agent.as_str() {
            UNKNOWN_PROGRAM => None,
            program => Some(AgentProgram::new(program)?),
        };
        Ok(Some(Self { model, id, program }))
    }
}

impl fmt::Display for Agent {
    /// The model, then the program and the id when known: `acme,large,2.1 (acme-cli/3.1,
    /// id 7f3a)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.model.as_str())?;
        match (&self.program, &self.id) {
            (None, None) => Ok(()),
            (Some(program), None) => write!(f, " ({program})"),
            (None, Some(id)) => write!(f, " (id {id})"),
            (Some(program), Some(id)) => write!(f, " ({program}, id {id})"),
        }
    }
}
