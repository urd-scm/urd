//! Git's files of configuration, read as git reads them, for one value: `core.excludesFile`.
//!
//! The syntax, as git's own reader takes it: lines; `#` and `;` start a comment outside
//! quotes; a section is `[name]`, `[name "subsection"]` (with `\"` and `\\` in the quotes),
//! or the old `[name.subsection]`; names of sections and keys are read without regard to
//! case, subsections with it (but the old form's); a key may follow its section on the same
//! line; `key = value`, or `key` alone (true). A value keeps its inner white space, loses it
//! at its two ends unless quoted, takes `\n`, `\t`, `\b`, `\"` and `\\`, and goes on to the
//! next line after a `\` that ends a line. A byte order mark at the start is dropped.

use std::path::{Path, PathBuf};

use urd_env::Fs;

/// How many files deep includes are followed, as in git.
const MAX_DEPTH: usize = 10;

/// The last value of `core.excludesFile` that `files` give, in their order, each with the
/// files it includes (`include.path`); `home` is where `~/` leads. A file that is missing
/// gives nothing; one that can't be read, or has a line that does not parse, is a warning
/// in `warnings`, and its values before the fault count.
pub(super) fn excludes_file<F: Fs>(
    fs: &F,
    files: &[PathBuf],
    home: Option<&Path>,
    warnings: &mut Vec<String>,
) -> Option<String> {
    let mut found = None;
    for file in files {
        read_file(fs, file, home, 0, &mut found, warnings);
    }
    found
}

/// Reads the file `file`, `depth` includes deep, into `found`.
fn read_file<F: Fs>(
    fs: &F,
    file: &Path,
    home: Option<&Path>,
    depth: usize,
    found: &mut Option<String>,
    warnings: &mut Vec<String>,
) {
    let bytes = match super::read_small(fs, file) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return,
        Err(error) => {
            warnings.push(format!(
                "can't read git's configuration {}: {error}: it is passed over",
                file.display()
            ));
            return;
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    let parsed = parse(&text, |section, subsection, key, value| {
        // A key without a value is an error to git; here, it says nothing.
        let Some(value) = value else {
            return;
        };
        match (section, subsection, key) {
            ("core", None, "excludesfile") => *found = Some(value.to_owned()),
            // Read where it is: what the file says after it wins over it.
            ("include", None, "path") if depth < MAX_DEPTH => {
                let dir = file.parent().unwrap_or(file);
                if let Some(path) = super::pathname(value, home, dir) {
                    read_file(fs, &path, home, depth + 1, found, warnings);
                }
            }
            _ => {}
        }
    });
    if let Err(line) = parsed {
        warnings.push(format!(
            "git's configuration {} does not parse at line {line}: what follows is passed over",
            file.display()
        ));
    }
}

/// Reads `text`, calling `each` with every value it sets: the section and the key in
/// lowercase, the subsection, and the value (`None` for a key alone). `Err` with the line,
/// from 1, of the first fault: the values before it were given.
fn parse(
    text: &str,
    mut each: impl FnMut(&str, Option<&str>, &str, Option<&str>),
) -> Result<(), usize> {
    let mut reader = Reader {
        chars: text
            .strip_prefix('\u{feff}')
            .unwrap_or(text)
            .chars()
            .peekable(),
        line: 1,
    };
    let (mut section, mut subsection) = (None::<String>, None::<String>);
    loop {
        let Some(c) = reader.next() else {
            return Ok(());
        };
        // The line where the item starts: where a fault in it is said to be.
        let at = reader.line;
        match c {
            '\n' => {}
            c if c.is_whitespace() => {}
            '#' | ';' => reader.skip_line(),
            '[' => {
                let (name, sub) = reader.section().ok_or(at)?;
                section = Some(name);
                subsection = sub;
            }
            c if c.is_ascii_alphabetic() => {
                let key = reader.key(c);
                let value = reader.value().ok_or(at)?;
                let Some(section) = &section else {
                    return Err(at);
                };
                let value = match &value {
                    Value::Alone => None,
                    Value::Is(text) => Some(text.as_str()),
                };
                each(section, subsection.as_deref(), &key, value);
            }
            _ => return Err(at),
        }
    }
}

/// What follows a key.
enum Value {
    /// Nothing: the key alone, which says true.
    Alone,
    /// `=` and this value.
    Is(String),
}

/// The text of a file of git's configuration, a character at a time, and the line it is at.
struct Reader<'t> {
    chars: std::iter::Peekable<std::str::Chars<'t>>,
    line: usize,
}

impl Reader<'_> {
    fn next(&mut self) -> Option<char> {
        let c = self.chars.next()?;
        if c == '\n' {
            self.line += 1;
        }
        Some(c)
    }

    fn skip_line(&mut self) {
        while let Some(c) = self.next() {
            if c == '\n' {
                return;
            }
        }
    }

    /// The rest of a section's header, after its `[`: its name in lowercase, and its
    /// subsection.
    fn section(&mut self) -> Option<(String, Option<String>)> {
        let mut name = String::new();
        loop {
            match self.next()? {
                ']' => {
                    // The old form, `[name.sub]`: the subsection in lowercase.
                    return Some(match name.split_once('.') {
                        Some((name, sub)) => (name.to_owned(), Some(sub.to_owned())),
                        None => (name, None),
                    });
                }
                c if c.is_ascii_alphanumeric() || c == '-' || c == '.' => {
                    name.push(c.to_ascii_lowercase());
                }
                c if c == ' ' || c == '\t' => break,
                _ => return None,
            }
        }
        // `[name "subsection"]`.
        let mut c = self.next()?;
        while c == ' ' || c == '\t' {
            c = self.next()?;
        }
        if c != '"' {
            return None;
        }
        let mut sub = String::new();
        loop {
            match self.next()? {
                '"' => break,
                '\n' => return None,
                '\\' => match self.next()? {
                    '\n' => return None,
                    c => sub.push(c),
                },
                c => sub.push(c),
            }
        }
        (self.next()? == ']').then_some((name, Some(sub)))
    }

    /// A key that starts with `first`: in lowercase.
    fn key(&mut self, first: char) -> String {
        let mut key = String::from(first.to_ascii_lowercase());
        while let Some(&c) = self.chars.peek() {
            if !(c.is_ascii_alphanumeric() || c == '-') {
                break;
            }
            key.push(c.to_ascii_lowercase());
            self.chars.next();
        }
        key
    }

    /// What follows a key; `None` if it does not parse. The line's end is read.
    fn value(&mut self) -> Option<Value> {
        loop {
            match self.next() {
                None | Some('\n') => return Some(Value::Alone),
                Some(' ' | '\t' | '\r') => {}
                Some('#' | ';') => {
                    self.skip_line();
                    return Some(Value::Alone);
                }
                Some('=') => break,
                Some(_) => return None,
            }
        }
        let (mut value, mut quoted, mut comment) = (String::new(), false, false);
        // Where the value ends if what follows is white space outside quotes.
        let mut kept = 0;
        loop {
            let c = self.next();
            match c {
                None | Some('\n') => {
                    if quoted {
                        return None;
                    }
                    value.truncate(kept);
                    return Some(Value::Is(value));
                }
                Some(_) if comment => {}
                Some(c) if c.is_whitespace() && !quoted => {
                    if !value.is_empty() {
                        value.push(c);
                    }
                }
                Some('#' | ';') if !quoted => comment = true,
                Some('\\') => {
                    match self.next()? {
                        '\n' => {}
                        'n' => value.push('\n'),
                        't' => value.push('\t'),
                        'b' => value.push('\u{8}'),
                        c @ ('\\' | '"') => value.push(c),
                        _ => return None,
                    }
                    kept = value.len();
                }
                Some('"') => {
                    quoted = !quoted;
                    kept = value.len();
                }
                Some(c) => {
                    value.push(c);
                    kept = value.len();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The values `text` sets, each as `section.subsection.key=value`.
    fn values(text: &str) -> Result<Vec<String>, usize> {
        let mut found = Vec::new();
        parse(text, |section, subsection, key, value| {
            let sub = subsection.map_or_else(String::new, |sub| format!("{sub}."));
            found.push(format!(
                "{section}.{sub}{key}={}",
                value.unwrap_or("(none)")
            ));
        })
        .map(|()| found)
    }

    #[test]
    fn values_as_git_reads_them() {
        let cases: [(&str, &[&str]); 9] = [
            ("[core]\n\texcludesFile = /a\n", &["core.excludesfile=/a"]),
            (
                "[Core] ExcludesFile=  spaced  out  \n",
                &["core.excludesfile=spaced  out"],
            ),
            ("[core]\nx = \" kept \" ; gone\n", &["core.x= kept "]),
            ("[core]\nx = a\\\nb\n", &["core.x=ab"]),
            ("[core]\nx = \"a\\\"b\\\\c\\td\"\n", &["core.x=a\"b\\c\td"]),
            ("[core]\nflag\n", &["core.flag=(none)"]),
            ("# c\n; c\n[a \"Sub \\\" x\"]\nk=v\n", &["a.Sub \" x.k=v"]),
            ("[a.B]\nk=v\n", &["a.b.k=v"]),
            ("\u{feff}[core]\r\nx = y\r\n", &["core.x=y"]),
        ];
        for (text, expected) in cases {
            assert_eq!(
                values(text),
                Ok(expected.iter().map(|v| (*v).to_owned()).collect()),
                "{text:?}"
            );
        }
    }

    #[test]
    fn what_does_not_parse_says_at_which_line() {
        for (text, line) in [
            ("[core\nx = 1\n", 1),
            ("x = 1\n", 1),
            ("[core]\nx = \"open\n", 2),
            ("[core]\n\nx = \\q\n", 3),
            ("[core]\n1x = 1\n", 2),
            ("[a \"b\"c]\n", 1),
        ] {
            assert_eq!(values(text).map(|_| ()), Err(line), "{text:?}");
        }
    }
}
