//! The attributes file: rules a repository declares for its paths.

use std::fmt;

/// The name of the attributes file, at the top of a repository.
pub const ATTRIBUTES_FILE: &str = ".urdattributes";

/// A line of an attributes file that does not read: it is skipped.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AttributeError {
    /// Its number, from 1.
    pub line: usize,
    /// What is wrong with it, for a person.
    pub message: String,
}

impl fmt::Display for AttributeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for AttributeError {}

/// A command the repository declares: a program and its arguments, run without a shell.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Command {
    /// The program, as the user's configuration names it to allow it.
    pub program: String,
    /// Its arguments.
    pub args: Vec<String>,
}

/// How a path's merge goes, by the rule of its attributes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MergeRule {
    /// Both sides' lines, each once.
    Union,
    /// Our side's whole file wins.
    Ours,
    /// Their side's whole file wins.
    Theirs,
    /// Never merged by lines.
    Binary,
    /// Made again by the command after the merge.
    Regenerate(Command),
}

/// The rules of one path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PathRules<'a> {
    /// How its merge goes.
    pub merge: Option<&'a MergeRule>,
    /// Its formatter.
    pub format: Option<&'a Command>,
}

/// The rules of an attributes file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attributes {}

impl Attributes {
    /// The rules of the attributes file `bytes`, and the lines that don't read.
    pub fn parse(bytes: &[u8]) -> (Self, Vec<AttributeError>) {
        let _ = bytes;
        (Self::default(), Vec::new())
    }

    /// Whether no line declares a rule.
    pub fn is_empty(&self) -> bool {
        true
    }

    /// The rules of the path `path`.
    pub fn rules(&self, path: &str) -> PathRules<'_> {
        let _ = path;
        PathRules::default()
    }
}
