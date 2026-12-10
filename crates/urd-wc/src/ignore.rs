//! Ignore files: the files of a working copy that name what a status leaves out.
//!
//! An ignore file holds patterns, one per line, in the syntax of git's `.gitignore` and
//! with its meaning: "Ignored files" in the [crate documentation](crate) gives the rules.
//! [`Patterns`] is what one file says; the status reads the files as it walks, and applies
//! them from the deepest up.
//!
//! The matcher is written here rather than taken from a library of regular expressions: the
//! syntax is small, its corners are git's own, and the cost of a match must stay bounded
//! for any pattern a file holds (see the `glob` module: at most (pattern length + 1) ×
//! (path length + 1) steps).

mod glob;

use glob::Glob;

/// The largest ignore file that applies, in bytes: 1 MiB. A larger one is a problem, and
/// none of its lines apply.
pub const MAX_LEN: u64 = 1 << 20;

/// Git's ignore rules, as a status follows them in a git checkout: see "Git's rules" in the
/// [crate documentation](crate).
///
/// They hold the patterns of the files that git reads outside the tree, which the caller
/// finds and reads once per status (git's own exclusions, `info/exclude`, then the user's
/// global file): they apply from the root, after every ignore file of the tree, the first
/// given deciding first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitRules {
    outside: Vec<Patterns>,
}

impl GitRules {
    /// Git's rules, with no patterns from outside the tree.
    pub fn new() -> Self {
        Self::default()
    }

    /// The same, with `patterns` from a file outside the tree, deciding after those given
    /// before.
    #[must_use]
    pub fn with_patterns(mut self, patterns: Patterns) -> Self {
        self.outside.push(patterns);
        self
    }

    /// The patterns from outside the tree, the first deciding first.
    pub fn outside(&self) -> &[Patterns] {
        &self.outside
    }
}

/// The patterns of one ignore file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Patterns {
    /// The lines that can match something, in the order of the file.
    lines: Vec<Line>,
}

/// One line that can match something.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Line {
    /// It starts with `!`: it includes again what it matches.
    negative: bool,
    /// It ends with `/`: it matches directories only.
    dir_only: bool,
    /// It has a `/` at the start or in the middle: it is matched against the whole path
    /// from the file's directory, rather than against the last name.
    whole_path: bool,
    glob: Glob,
}

impl Patterns {
    /// The patterns of an ignore file that holds `text`.
    ///
    /// Never fails: a line that can't match anything matches nothing, as in git.
    pub fn parse(text: &str) -> Self {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let lines = text
            .split('\n')
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(|line| Line::parse(line.as_bytes()))
            .collect();
        Self { lines }
    }

    /// What the file says of `path`, relative to the file's directory and with `/` between
    /// names: `Some(true)` left out, `Some(false)` included again, `None` nothing. `is_dir`
    /// says whether it is a directory. The last line that matches decides.
    pub fn decide(&self, path: &str, is_dir: bool) -> Option<bool> {
        let name = path.rsplit('/').next().unwrap_or(path);
        self.lines
            .iter()
            .rev()
            .filter(|line| is_dir || !line.dir_only)
            .find(|line| {
                let text = if line.whole_path { path } else { name };
                line.glob.matches(text.as_bytes())
            })
            .map(|line| !line.negative)
    }

    /// Whether no line can match anything: the file says nothing of any path.
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

impl Line {
    /// The pattern of `line`, without its newline; `None` if it can match nothing.
    fn parse(line: &[u8]) -> Option<Self> {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        // Git reads each line as text that ends at a NUL byte.
        let line = line
            .iter()
            .position(|&byte| byte == 0)
            .map_or(line, |nul| &line[..nul]);
        let line = trim_trailing_spaces(line);
        let (negative, line) = match line.strip_prefix(b"!") {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let (dir_only, line) = match line.strip_suffix(b"/") {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let whole_path = line.contains(&b'/');
        let pattern = if whole_path {
            line.strip_prefix(b"/").unwrap_or(line)
        } else {
            line
        };
        if pattern.is_empty() {
            return None;
        }
        Some(Self {
            negative,
            dir_only,
            whole_path,
            glob: Glob::compile(pattern)?,
        })
    }
}

/// `line` without the spaces at its end, unless they are escaped with `\`. A `\` that ends
/// the line keeps them all.
fn trim_trailing_spaces(line: &[u8]) -> &[u8] {
    // Where the run of spaces that ends the line, if any, starts.
    let mut spaces = None;
    let mut at = 0;
    while let Some(&byte) = line.get(at) {
        match byte {
            b' ' => {
                spaces.get_or_insert(at);
            }
            b'\\' => {
                at += 1;
                if at == line.len() {
                    return line;
                }
                spaces = None;
            }
            _ => spaces = None,
        }
        at += 1;
    }
    spaces.map_or(line, |start| &line[..start])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spaces_at_the_end_go_unless_escaped() {
        let trim = |line: &str| String::from_utf8(trim_trailing_spaces(line.as_bytes()).to_vec());
        assert_eq!(trim("a  ").unwrap(), "a");
        assert_eq!(trim("a b").unwrap(), "a b");
        assert_eq!(trim("a\\  ").unwrap(), "a\\ ");
        assert_eq!(trim("a \\").unwrap(), "a \\");
        assert_eq!(trim("a\t ").unwrap(), "a\t");
        assert_eq!(trim("   ").unwrap(), "");
    }

    #[test]
    fn a_line_says_what_it_is() {
        let line = Line::parse(b"!/a/b/ ").unwrap();
        assert!(line.negative && line.dir_only && line.whole_path);
        let line = Line::parse(b"a\r").unwrap();
        assert!(!line.negative && !line.dir_only && !line.whole_path);
        assert_eq!(Line::parse(b"!/"), None);
        assert_eq!(Line::parse(b"\\"), None);
    }
}
