//! The matcher of one pattern: a list of tokens, and a table of where each may end.
//!
//! A pattern is compiled once into tokens: a byte, `?`, a set, `*`, a run of anything
//! (`**` at the end), and zero or more directories (`**/`). Matching does not backtrack: it
//! fills a table of which tokens can end at which byte of the path, one token at a time, one
//! row per token. So one match costs at most (tokens + 1) × (path length + 1) steps,
//! whatever the pattern, where a matcher that tries each way to split the path for each `*`
//! can take a time exponential in the number of stars. A pattern that starts or ends with
//! plain bytes is first compared at the ends of the path, which settles most paths at once.
//!
//! The rules are the ones of the [crate documentation](crate), down to git's: a set never
//! matches `/`, a set that never closes or names an unknown class makes the pattern match
//! nothing, and the special `**` are recognized as git does (see [`Glob::compile`]).

/// A set of bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Bytes([u64; 4]);

impl Bytes {
    fn insert(&mut self, byte: u8) {
        self.0[usize::from(byte >> 6)] |= 1 << (byte & 63);
    }

    fn contains(&self, byte: u8) -> bool {
        self.0[usize::from(byte >> 6)] & (1 << (byte & 63)) != 0
    }

    /// Adds the bytes from `low` to `high`, both included: none if `low` is above `high`.
    fn insert_range(&mut self, low: u8, high: u8) {
        for byte in low..=high {
            self.insert(byte);
        }
    }

    /// Adds the class named `name`, as git defines it (ASCII only); `None` if no class has
    /// that name.
    fn insert_class(&mut self, name: &[u8]) -> Option<()> {
        let test: fn(u8) -> bool = match name {
            b"alnum" => |b| b.is_ascii_alphanumeric(),
            b"alpha" => |b| b.is_ascii_alphabetic(),
            b"blank" => |b| b == b' ' || b == b'\t',
            b"cntrl" => |b| b < 0x20 || b == 0x7f,
            b"digit" => |b| b.is_ascii_digit(),
            b"graph" => |b| (0x21..=0x7e).contains(&b),
            b"lower" => |b| b.is_ascii_lowercase(),
            b"print" => |b| (0x20..=0x7e).contains(&b),
            b"punct" => |b| b.is_ascii_punctuation(),
            // Git's: neither the vertical tab nor the form feed.
            b"space" => |b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'),
            b"upper" => |b| b.is_ascii_uppercase(),
            b"xdigit" => |b| b.is_ascii_hexdigit(),
            _ => return None,
        };
        for byte in (0..=0x7f).filter(|&byte| test(byte)) {
            self.insert(byte);
        }
        Some(())
    }

    /// The bytes not in the set.
    fn complement(&self) -> Self {
        Self(self.0.map(|word| !word))
    }
}

/// One step of a pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    /// This byte.
    Byte(u8),
    /// `?`: any byte but `/`.
    One,
    /// `[...]`: a byte of the set, which never holds `/`.
    Set(Box<Bytes>),
    /// `*`: any run of bytes but `/`, the empty one included.
    Star,
    /// A special `**` at the end, or before `\/`: any run of bytes, `/` included.
    Anything,
    /// A special `**/`: nothing, or any run of bytes that ends with `/`.
    Dirs,
}

/// A compiled pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Glob {
    tokens: Vec<Token>,
    /// How many tokens match exactly one byte: the least length of a path that matches.
    fixed: usize,
    /// The plain bytes the pattern starts with: all of them if it is plain.
    head: Box<[u8]>,
    /// The plain bytes it ends with, if it is not plain.
    tail: Box<[u8]>,
}

impl Glob {
    /// Compiles `pattern`: the bytes of a line without its `!`, its final `/`, and, where
    /// it is matched against a whole path, its first `/`. `None` if it can match nothing: a
    /// set that never closes or names an unknown class, or a `\` at the end.
    ///
    /// A run of two or more `*` is special when it starts the pattern or follows a `/`, and
    /// ends it, comes before a `/` or before `\/`: at the end, any run of bytes; before
    /// `/`, nothing or any run that ends with `/`; before `\/`, as git has it, any run of
    /// bytes, which the `/` must then follow. Any other run is a `*`.
    pub(super) fn compile(pattern: &[u8]) -> Option<Self> {
        let mut tokens = Vec::new();
        let mut at = 0;
        while let Some(&byte) = pattern.get(at) {
            at += 1;
            let token = match byte {
                b'\\' => {
                    let escaped = *pattern.get(at)?;
                    at += 1;
                    Token::Byte(escaped)
                }
                b'?' => Token::One,
                b'[' => {
                    let (set, close) = set(pattern, at)?;
                    at = close + 1;
                    Token::Set(Box::new(set))
                }
                b'*' => {
                    let first = at - 1;
                    while pattern.get(at) == Some(&b'*') {
                        at += 1;
                    }
                    let run = at - first;
                    let after_slash = first == 0 || pattern.get(first - 1) == Some(&b'/');
                    match &pattern[at..] {
                        _ if run == 1 || !after_slash => Token::Star,
                        [] | [b'\\', b'/', ..] => Token::Anything,
                        [b'/', ..] => {
                            at += 1;
                            Token::Dirs
                        }
                        _ => Token::Star,
                    }
                }
                _ => Token::Byte(byte),
            };
            tokens.push(token);
        }
        let fixed = tokens
            .iter()
            .filter(|token| matches!(token, Token::Byte(_) | Token::One | Token::Set(_)))
            .count();
        let byte = |token: &Token| match token {
            Token::Byte(byte) => Some(*byte),
            _ => None,
        };
        let head: Box<[u8]> = tokens.iter().map_while(byte).collect();
        let tail: Box<[u8]> = if head.len() == tokens.len() {
            Box::default()
        } else {
            let mut tail: Vec<u8> = tokens.iter().rev().map_while(byte).collect();
            tail.reverse();
            tail.into()
        };
        Some(Self {
            tokens,
            fixed,
            head,
            tail,
        })
    }

    /// Whether the pattern matches all of `text`.
    pub(super) fn matches(&self, text: &[u8]) -> bool {
        self.run(text, &mut 0)
    }

    /// [`Glob::matches`], adding to `steps` the cells of the table it filled.
    fn run(&self, text: &[u8], steps: &mut u64) -> bool {
        let (head, tail) = (self.head.len(), self.tail.len());
        if head == self.tokens.len() {
            return *text == *self.head;
        }
        if text.len() < self.fixed || !text.starts_with(&self.head) || !text.ends_with(&self.tail) {
            return false;
        }
        // Both ends are plain bytes, at least `fixed` of which the text has.
        let middle = &self.tokens[head..self.tokens.len() - tail];
        table(middle, &text[head..text.len() - tail], steps)
    }
}

/// The set of a bracket expression whose first byte after `[` is at `at`, read as git
/// reads it, and where its `]` is; `None` if it never closes or names an unknown class.
///
/// The first byte (after a `!` or `^`, which negate) is part of the set even if it is `]`.
/// `\` escapes the next byte. `-` between two bytes makes a range, but not first, last, or
/// right after a range or a class. `[:name:]` is a class; a `[` that starts no class is a
/// byte of the set.
fn set(pattern: &[u8], mut at: usize) -> Option<(Bytes, usize)> {
    let mut set = Bytes::default();
    let negated = matches!(pattern.get(at), Some(b'!' | b'^'));
    if negated {
        at += 1;
    }
    // The byte before, if it can start a range.
    let mut before: Option<u8> = None;
    loop {
        let byte = *pattern.get(at)?;
        before = match byte {
            b'\\' => {
                at += 1;
                let escaped = *pattern.get(at)?;
                set.insert(escaped);
                Some(escaped)
            }
            b'-' if before.is_some() && pattern.get(at + 1).is_some_and(|&next| next != b']') => {
                at += 1;
                let mut high = *pattern.get(at)?;
                if high == b'\\' {
                    at += 1;
                    high = *pattern.get(at)?;
                }
                set.insert_range(before.unwrap_or(high), high);
                None
            }
            b'[' if pattern.get(at + 1) == Some(&b':') => {
                let name_at = at + 2;
                let close = name_at + pattern.get(name_at..)?.iter().position(|&b| b == b']')?;
                if close > name_at && pattern[close - 1] == b':' {
                    set.insert_class(&pattern[name_at..close - 1])?;
                    at = close;
                    None
                } else {
                    set.insert(b'[');
                    Some(b'[')
                }
            }
            _ => {
                set.insert(byte);
                Some(byte)
            }
        };
        at += 1;
        if *pattern.get(at)? == b']' {
            break;
        }
    }
    let mut set = if negated { set.complement() } else { set };
    set.0[0] &= !(1 << b'/');
    Some((set, at))
}

/// Whether `tokens` match all of `text`: the table of which tokens can end where, filled
/// one row per token, adding to `steps` the cells it filled.
fn table(tokens: &[Token], text: &[u8], steps: &mut u64) -> bool {
    // `row[j]`: whether the tokens so far can match the first `j` bytes of the text.
    let mut row = vec![false; text.len() + 1];
    row[0] = true;
    let mut next = vec![false; text.len() + 1];
    for token in tokens {
        next[0] = matches!(token, Token::Star | Token::Anything | Token::Dirs) && row[0];
        // Whether the tokens so far match some prefix shorter than the one at hand.
        let mut before = row[0];
        for (j, &byte) in text.iter().enumerate() {
            let (here, end) = (row[j], j + 1);
            next[end] = match token {
                Token::Byte(expected) => here && byte == *expected,
                Token::One => here && byte != b'/',
                Token::Set(set) => here && set.contains(byte),
                Token::Star => row[end] || next[j] && byte != b'/',
                Token::Anything => row[end] || next[j],
                Token::Dirs => row[end] || before && byte == b'/',
            };
            before |= row[end];
        }
        *steps += text.len() as u64 + 1;
        std::mem::swap(&mut row, &mut next);
        if !row.contains(&true) {
            return false;
        }
    }
    row[text.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glob(pattern: &str) -> Glob {
        Glob::compile(pattern.as_bytes()).unwrap()
    }

    fn steps(pattern: &str, text: &str) -> (bool, u64) {
        let mut steps = 0;
        let found = glob(pattern).run(text.as_bytes(), &mut steps);
        (found, steps)
    }

    #[test]
    fn a_pattern_compiles_to_its_tokens() {
        use Token::{Anything, Byte, Dirs, One, Star};
        assert_eq!(glob("a?*").tokens, [Byte(b'a'), One, Star]);
        assert_eq!(
            glob("**/a/**").tokens,
            [Dirs, Byte(b'a'), Byte(b'/'), Anything]
        );
        assert_eq!(glob("a/**\\/b").tokens[2..4], [Anything, Byte(b'/')]);
        assert_eq!(glob("a**b").tokens, [Byte(b'a'), Star, Byte(b'b')]);
        assert_eq!(
            glob("a**/b").tokens,
            [Byte(b'a'), Star, Byte(b'/'), Byte(b'b')]
        );
        assert_eq!(
            glob("a/**b").tokens,
            [Byte(b'a'), Byte(b'/'), Star, Byte(b'b')]
        );
        assert_eq!(glob("\\*\\[").tokens, [Byte(b'*'), Byte(b'[')]);
        let set = glob("[a-c]").tokens;
        let Token::Set(set) = &set[0] else {
            panic!("{set:?}")
        };
        assert!(set.contains(b'b') && !set.contains(b'd'));
    }

    #[test]
    fn what_can_match_nothing_does_not_compile() {
        for pattern in ["[", "a[b", "[!]", "[[:alpha:]", "[[:nope:]]", "a\\", "[a\\"] {
            assert_eq!(Glob::compile(pattern.as_bytes()), None, "{pattern}");
        }
    }

    #[test]
    fn a_set_never_holds_a_slash() {
        let set = |pattern: &str| match &glob(pattern).tokens[0] {
            Token::Set(set) => (**set).clone(),
            other => panic!("{other:?}"),
        };
        for pattern in ["[/]", "[!a]", "[--0]", "[[:punct:]]", "[^x]"] {
            assert!(!set(pattern).contains(b'/'), "{pattern}");
        }
        assert!(set("[!a]").contains(0xff));
        assert!(!set("[[:alpha:]]").contains(0xe9));
    }

    #[test]
    fn fifty_stars_cost_at_most_the_size_of_the_table() {
        // `*a` fifty times, against a path of `a`s too short by one, then `b`s: a matcher
        // that tries every way to split the path for each star takes ages. Neither end is
        // plain, so the table is filled.
        let pattern = "*a".repeat(50) + "*";
        let text = "a".repeat(49) + &"b".repeat(200);
        let (found, cost) = steps(&pattern, &text);
        assert!(!found);
        assert!(cost > 0, "the table was not filled");
        let bound = (pattern.len() as u64 + 1) * (text.len() as u64 + 1);
        assert!(cost <= bound, "{cost} steps, more than {bound}");
        // And with one more `a`, it matches.
        let text = "a".repeat(50) + &"b".repeat(200);
        assert!(steps(&pattern, &text).0);
    }

    #[test]
    fn many_directories_cost_at_most_the_size_of_the_table() {
        // Thirty directories `a`, at any depth, against a path that has one fewer.
        let pattern = "**/a/".repeat(30) + "b*";
        let text = "x/a/".repeat(29) + &"x/".repeat(100) + "b";
        let (found, cost) = steps(&pattern, &text);
        assert!(!found);
        assert!(cost > 0, "the table was not filled");
        let bound = (pattern.len() as u64 + 1) * (text.len() as u64 + 1);
        assert!(cost <= bound, "{cost} steps, more than {bound}");
        let text = "x/a/".repeat(30) + &"x/".repeat(100) + "b";
        assert!(!steps(&pattern, &text).0, "`b` must follow the last `a/`");
        let text = "x/a/".repeat(30) + "b";
        assert!(steps(&pattern, &text).0);
    }

    #[test]
    fn plain_ends_settle_a_path_without_the_table() {
        assert_eq!(steps("a*b", "xyzb"), (false, 0));
        assert_eq!(steps("*.o", "a.c"), (false, 0));
        assert_eq!(steps("abc", "abc"), (true, 0));
        assert_eq!(steps("ab?", "ab"), (false, 0));
    }
}
