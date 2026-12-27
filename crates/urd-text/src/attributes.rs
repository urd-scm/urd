//! The attributes file: rules a repository declares for its paths.
//!
//! Each line is a pattern, a rule, and the rule's arguments, between runs of spaces or
//! tabs. A line that is empty, or whose first character that is not a space is `#`, says
//! nothing. The rules:
//!
//! | Rule | What a merge does with a path it names |
//! |---|---|
//! | `union` | a conflict takes both sides' lines, each once (see [`MergeRule::Union`]) |
//! | `ours` | a file with a conflict left takes our side whole |
//! | `theirs` | a file with a conflict left takes their side whole |
//! | `binary` | the file is never merged by lines |
//! | `regenerate PROGRAM [ARG...]` | a file with a conflict left is made again by the command, after the merge |
//! | `format PROGRAM [ARG...]` | the formatter of the file, for step 2 |
//!
//! A path has a merge rule (the first five) and a formatter: for each, the last line whose
//! pattern matches the path wins. A command is a program and its arguments, run without a
//! shell: an argument holds no space, and nothing in it is expanded. Only a client runs
//! one, and only if its user allows that command whole, the program and every argument
//! (see [`Commands`](crate::Commands)); a server never does.
//!
//! # Patterns
//!
//! A pattern is matched against the path from the top of the repository, `/` between its
//! names. A pattern that holds no `/` (but at its end) matches a name at any depth: `*.lock`
//! names `Cargo.lock` and `web/yarn.lock`. One that holds a `/` matches from the top; a `/`
//! at its start only says so. In a name, `*` matches any run of characters and `?` any one
//! character, neither ever `/`; any other character matches itself. A name `**` matches any
//! number of names, none included: `vendor/**` is everything below `vendor`, `**/a` an `a`
//! at any depth, `a/**/b` a `b` at any depth below `a`. A pattern that ends with `/` names
//! everything below the folder it names.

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

impl Command {
    /// The command the line `line` writes, as an attributes file writes one: the words
    /// between runs of spaces or tabs, the program first; `None` if it holds no word.
    pub fn parse(line: &str) -> Option<Self> {
        let mut words = words(line);
        let program = words.next()?.to_owned();
        Some(Self {
            program,
            args: words.map(str::to_owned).collect(),
        })
    }
}

impl fmt::Display for Command {
    /// The program and its arguments, a space between each.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.program)?;
        for arg in &self.args {
            write!(f, " {arg}")?;
        }
        Ok(())
    }
}

/// How a path's merge goes, by the rule of its attributes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MergeRule {
    /// Both sides' lines, each once: for lists whose order does not matter. A conflict
    /// takes our lines, then theirs that ours lack; a line of the base that a side removed
    /// stays removed. Where the base's lines there and the lines around the conflict are in
    /// order, the lines taken are sorted. A conflict whose lines would run into each other,
    /// a side's last line having no newline, is left.
    Union,
    /// Our side's whole file wins, when a conflict is left.
    Ours,
    /// Their side's whole file wins, when a conflict is left.
    Theirs,
    /// Never merged by lines: a file both sides changed is a conflict, as a binary file is.
    Binary,
    /// Made again by the command after the merge, when a conflict is left: see
    /// [`Resolution::regenerate`](crate::Resolution::regenerate).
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
pub struct Attributes {
    lines: Vec<(Glob, Rule)>,
}

/// What a line declares.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Rule {
    Merge(MergeRule),
    Format(Command),
}

impl Attributes {
    /// The rules of the attributes file `bytes`, and the lines that don't read.
    pub fn parse(bytes: &[u8]) -> (Self, Vec<AttributeError>) {
        let mut lines = Vec::new();
        let mut errors = Vec::new();
        for (index, line) in bytes.split(|&b| b == b'\n').enumerate() {
            let number = index + 1;
            match parse_line(line) {
                Ok(Some(parsed)) => lines.push(parsed),
                Ok(None) => {}
                Err(message) => errors.push(AttributeError {
                    line: number,
                    message,
                }),
            }
        }
        (Self { lines }, errors)
    }

    /// Whether no line declares a rule.
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// The rules of the path `path`.
    pub fn rules(&self, path: &str) -> PathRules<'_> {
        let mut rules = PathRules::default();
        for (glob, rule) in self.lines.iter().rev() {
            let wanted = match rule {
                Rule::Merge(_) => rules.merge.is_none(),
                Rule::Format(_) => rules.format.is_none(),
            };
            if !wanted || !glob.matches(path) {
                continue;
            }
            match rule {
                Rule::Merge(merge) => rules.merge = Some(merge),
                Rule::Format(command) => rules.format = Some(command),
            }
            if rules.merge.is_some() && rules.format.is_some() {
                break;
            }
        }
        rules
    }
}

/// The words of `line`: what lies between runs of spaces, tabs or carriage returns.
fn words(line: &str) -> impl Iterator<Item = &str> {
    line.split([' ', '\t', '\r'])
        .filter(|word| !word.is_empty())
}

/// The pattern and the rule of a line, `None` for a line that says nothing.
fn parse_line(line: &[u8]) -> Result<Option<(Glob, Rule)>, String> {
    let line = std::str::from_utf8(line).map_err(|_| "the line is not UTF-8".to_owned())?;
    let mut words = words(line);
    let Some(pattern) = words.next() else {
        return Ok(None);
    };
    if pattern.starts_with('#') {
        return Ok(None);
    }
    let Some(name) = words.next() else {
        return Err(format!("the pattern {pattern:?} has no rule"));
    };
    let rest: Vec<String> = words.map(str::to_owned).collect();
    let alone = |rule: MergeRule| {
        if rest.is_empty() {
            Ok(Rule::Merge(rule))
        } else {
            Err(format!("the rule {name} takes no argument"))
        }
    };
    let command = || {
        let mut rest = rest.clone().into_iter();
        let program = rest
            .next()
            .ok_or_else(|| format!("the rule {name} needs a command"))?;
        Ok::<_, String>(Command {
            program,
            args: rest.collect(),
        })
    };
    let rule = match name {
        "union" => alone(MergeRule::Union)?,
        "ours" => alone(MergeRule::Ours)?,
        "theirs" => alone(MergeRule::Theirs)?,
        "binary" => alone(MergeRule::Binary)?,
        "regenerate" => Rule::Merge(MergeRule::Regenerate(command()?)),
        "format" => Rule::Format(command()?),
        other => {
            return Err(format!(
                "no rule is named {other:?}: union, ours, theirs, binary, regenerate or format"
            ));
        }
    };
    Ok(Some((Glob::new(pattern), rule)))
}

/// A pattern of paths: its names, matched against a path's names.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Glob {
    names: Vec<Name>,
}

/// A name of a pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Name {
    /// `**`: any number of names.
    Any,
    /// A name, matched character by character.
    Chars(Vec<char>),
}

impl Glob {
    fn new(pattern: &str) -> Self {
        let mut pattern = pattern;
        let mut below = false;
        if let Some(stripped) = pattern.strip_suffix('/') {
            pattern = stripped;
            below = true;
        }
        let anchored = pattern.contains('/');
        let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
        let mut names = Vec::new();
        if !anchored {
            names.push(Name::Any);
        }
        for name in pattern.split('/').filter(|name| !name.is_empty()) {
            if name == "**" {
                // Two in a row say no more than one.
                if names.last() != Some(&Name::Any) {
                    names.push(Name::Any);
                }
            } else {
                names.push(Name::Chars(name.chars().collect()));
            }
        }
        if below {
            names.push(Name::Chars(vec!['*']));
            names.push(Name::Any);
        }
        Self { names }
    }

    /// Whether the path `path` matches.
    ///
    /// The names of the pattern are matched against the path's in order, a `**` taking as
    /// few names as it can, and one more each time what follows it fails: as `*` in a
    /// name. Going back to the last `**` only is enough, so the match takes time in
    /// proportion to the lengths of the two, multiplied, and no recursion.
    fn matches(&self, path: &str) -> bool {
        let names: Vec<&str> = path.split('/').collect();
        let pattern = &self.names;
        let (mut p, mut n) = (0, 0);
        let mut back: Option<(usize, usize)> = None;
        while n < names.len() {
            match pattern.get(p) {
                Some(Name::Any) => {
                    back = Some((p, n));
                    p += 1;
                }
                Some(Name::Chars(chars))
                    if names.get(n).is_some_and(|name| chars_match(chars, name)) =>
                {
                    p += 1;
                    n += 1;
                }
                _ => match back {
                    Some((at, from)) => {
                        p = at + 1;
                        n = from + 1;
                        back = Some((at, from + 1));
                    }
                    None => return false,
                },
            }
        }
        pattern[p.min(pattern.len())..]
            .iter()
            .all(|name| *name == Name::Any)
    }
}

/// Whether the name `name` matches the pattern `chars`: `*` any run of characters, `?` any
/// one, every other character itself. As [`Glob::matches`], going back to the last `*`
/// only.
fn chars_match(chars: &[char], name: &str) -> bool {
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    let mut back: Option<(usize, usize)> = None;
    while n < name.len() {
        match chars.get(p) {
            Some('*') => {
                back = Some((p, n));
                p += 1;
            }
            Some(&c) if c == '?' || Some(&c) == name.get(n) => {
                p += 1;
                n += 1;
            }
            _ => match back {
                Some((at, from)) => {
                    p = at + 1;
                    n = from + 1;
                    back = Some((at, from + 1));
                }
                None => return false,
            },
        }
    }
    chars[p.min(chars.len())..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_with_stars_and_marks() {
        let cases = [
            ("*", "", true),
            ("*", "abc", true),
            ("a*c", "abbbc", true),
            ("a*c", "abbb", false),
            ("*.rs", "main.rs", true),
            ("*.rs", "main.rsx", false),
            ("a?c", "abc", true),
            ("a?c", "ac", false),
            ("*a*b", "xaxxb", true),
            ("*a*b", "xaxxbx", false),
            ("**", "x", true),
            ("abc", "abc", true),
            ("abc", "abd", false),
        ];
        for (pattern, name, expected) in cases {
            let chars: Vec<char> = pattern.chars().collect();
            assert_eq!(chars_match(&chars, name), expected, "{pattern} {name}");
        }
    }
}
