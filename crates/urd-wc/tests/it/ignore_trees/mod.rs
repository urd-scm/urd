//! Generated trees with ignore files, for the tests that compare a status with git and with
//! a plain reading of the rules.
//!
//! Names are ones that every system takes, and no two differ only by case. The lines of the
//! ignore files are built from pieces that reach every rule of the syntax: the special
//! characters, spaces, escapes, comments, negations, sets and classes, the names of the
//! tree, a byte order mark, and line ends with and without a CR.

#![allow(dead_code, reason = "each test crate uses a part of it")]

use proptest::prelude::*;
use proptest::sample::Index;

/// The names of files and directories. `Q` is the one capital: a pattern `q` must not match
/// it, on any system.
pub(crate) const NAMES: [&str; 15] = [
    "a", "b", "c", "ab", "a.o", "b.o", "x.c", "#a", "!b", "[a]", "a b", "-", "d", "out", "Q",
];

/// The pieces of the lines of ignore files, besides the names.
pub(crate) const PIECES: [&str; 23] = [
    "*",
    "*",
    "**",
    "**/",
    "?",
    "[",
    "]",
    "[a-c]",
    "[!a]",
    "[[:alpha:]]",
    "[[:x:]]",
    "!",
    "/",
    "/",
    "\\",
    "#",
    " ",
    "a",
    "o",
    ".",
    "q",
    "-",
    "^",
];

/// A tree: its files, with their bytes, and which of them the base holds.
#[derive(Clone, Debug)]
pub(crate) struct Tree {
    /// Every file, ignore files included, by path with `/` between names, in order.
    pub(crate) files: Vec<(String, Vec<u8>)>,
    /// The paths of the files that the base holds.
    pub(crate) base: Vec<String>,
}

impl Tree {
    /// The paths of the ignore files named `name`.
    pub(crate) fn ignore_files(&self, name: &str) -> Vec<String> {
        self.files
            .iter()
            .map(|(path, _)| path)
            .filter(|path| path.rsplit('/').next() == Some(name))
            .cloned()
            .collect()
    }
}

/// One name of a pattern: a name of the tree, as it is or with wildcards in place of some
/// of its bytes, or a run of stars. (Two stars after a byte are one star.)
fn pattern_name() -> impl Strategy<Value = Vec<u8>> {
    (0..NAMES.len(), 0..9).prop_map(|(i, how)| {
        let name = NAMES[i].as_bytes();
        let (first, last) = (&name[..1], &name[name.len() - 1..]);
        match how {
            0 | 1 => name.to_vec(),
            2 => [b"?", &name[1..]].concat(),
            3 => [first, b"*"].concat(),
            4 => [b"*", last].concat(),
            5 => [b"[a-c]", &name[1..]].concat(),
            6 => [first, b"**"].concat(),
            7 => b"*".to_vec(),
            _ => b"**".to_vec(),
        }
    })
}

/// A line that names paths of the tree: `!` or not, then `/`, `**/` or nothing, then one or
/// two names, then `/` or not.
fn path_line() -> impl Strategy<Value = Vec<u8>> {
    (
        0..4,
        0..4,
        prop::collection::vec(pattern_name(), 1..3),
        0..4,
    )
        .prop_map(|(negative, start, names, end)| {
            let mut line = Vec::new();
            if negative == 0 {
                line.push(b'!');
            }
            match start {
                0 => line.push(b'/'),
                1 => line.extend_from_slice(b"**/"),
                _ => {}
            }
            line.extend(names.join(&b'/'));
            if end == 0 {
                line.push(b'/');
            }
            line
        })
}

/// The text of one ignore file.
pub(crate) fn ignore_text() -> impl Strategy<Value = Vec<u8>> {
    let piece = prop_oneof![
        3 => (0..PIECES.len()).prop_map(|i| PIECES[i].as_bytes().to_vec()),
        2 => (0..NAMES.len()).prop_map(|i| NAMES[i].as_bytes().to_vec()),
    ];
    let line = prop_oneof![
        2 => path_line(),
        1 => prop::collection::vec(piece, 1..5).prop_map(|pieces| pieces.concat()),
    ];
    let line = (line, any::<bool>());
    (prop::collection::vec(line, 0..6), any::<bool>()).prop_map(|(lines, bom)| {
        let mut text = Vec::new();
        if bom {
            text.extend_from_slice("\u{feff}".as_bytes());
        }
        for (line, cr) in lines {
            text.extend(line);
            text.extend_from_slice(if cr { b"\r\n" } else { b"\n" });
        }
        text
    })
}

/// The path of the names `names`.
fn joined(names: &[usize]) -> String {
    names
        .iter()
        .map(|&i| NAMES[i])
        .collect::<Vec<_>>()
        .join("/")
}

/// A tree of fewer than `max_files` files besides its ignore files, at most three
/// directories deep, with up to four ignore files named `ignore_file`: one at the root, the
/// others in any of its directories. A random part of its files is the base.
pub(crate) fn tree(ignore_file: &'static str, max_files: usize) -> impl Strategy<Value = Tree> {
    let path = prop::collection::vec(0..NAMES.len(), 1..4);
    (
        prop::collection::vec(path, 1..max_files),
        prop::collection::vec((any::<Index>(), ignore_text()), 1..5),
        any::<u64>(),
    )
        .prop_map(move |(paths, ignores, pick)| {
            let mut files: Vec<(String, Vec<u8>)> = Vec::new();
            let mut dirs = vec![String::new()];
            for names in paths {
                let path = joined(&names);
                // A path is never both a file and a directory.
                let clash = files.iter().any(|(file, _)| {
                    *file == path
                        || path.starts_with(&format!("{file}/"))
                        || file.starts_with(&format!("{path}/"))
                });
                if clash {
                    continue;
                }
                for depth in 1..names.len() {
                    let dir = joined(&names[..depth]);
                    if !dirs.contains(&dir) {
                        dirs.push(dir);
                    }
                }
                files.push((path.clone(), path.into_bytes()));
            }
            for (n, (at, text)) in ignores.into_iter().enumerate() {
                // The first at the root, where most paths are below it.
                let dir = if n == 0 { "" } else { at.get(&dirs) };
                let path = if dir.is_empty() {
                    ignore_file.to_owned()
                } else {
                    format!("{dir}/{ignore_file}")
                };
                if !files.iter().any(|(file, _)| *file == path) {
                    files.push((path, text));
                }
            }
            files.sort();
            let base = files
                .iter()
                .enumerate()
                .filter(|(i, _)| pick >> (i % 64) & 1 == 1)
                .map(|(_, (path, _))| path.clone())
                .collect();
            Tree { files, base }
        })
}
