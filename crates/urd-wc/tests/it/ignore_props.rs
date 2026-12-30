//! For generated trees with ignore files, in the simulation: a status that reads the ignore
//! files answers as one that reads none and is given a filter that applies the rules to
//! whole paths, read as plainly as the crate documentation states them. That filter shares
//! no code with the crate: it matches by trying every way, where the crate fills a table.
//!
//! Each tree is looked at three times with one cache (when nothing has settled, when
//! everything has, and when the cache vouches for every file), then once more after one of
//! its ignore files is rewritten.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::ignore_trees;
use crate::support;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use proptest::prelude::*;
use proptest::sample::Index;
use urd_env::sim::{SimBuilder, SimEnv};
use urd_types::path::RepoPath;
use urd_wc::{ExcludeNothing, MemBase, ProblemKind, StatCache, Status};

use ignore_trees::Tree;
use support::{Wc, epoch, sim_wc};

/// The name of the ignore files.
const IGNORE: &str = ".urdignore";

/// One line of an ignore file, read plainly.
#[derive(Clone, Debug)]
struct Line {
    negative: bool,
    dir_only: bool,
    /// Matched against the path from the file's directory, not the name alone.
    whole: bool,
    pattern: Vec<u8>,
}

/// The lines of an ignore file that holds `text`.
fn lines(text: &[u8]) -> Vec<Line> {
    let text = text.strip_prefix("\u{feff}".as_bytes()).unwrap_or(text);
    let mut out = Vec::new();
    for raw in text.split(|&byte| byte == b'\n') {
        if raw.is_empty() || raw[0] == b'#' {
            continue;
        }
        let mut line = raw.to_vec();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if let Some(nul) = line.iter().position(|&byte| byte == 0) {
            line.truncate(nul);
        }
        // Spaces at the end go, unless escaped; a `\` at the very end keeps them all.
        let (mut keep, mut escaped) = (0, false);
        for (i, &byte) in line.iter().enumerate() {
            if escaped || byte != b' ' {
                keep = i + 1;
            }
            escaped = !escaped && byte == b'\\';
        }
        if !escaped {
            line.truncate(keep);
        }
        let negative = line.first() == Some(&b'!');
        if negative {
            line.remove(0);
        }
        let dir_only = line.last() == Some(&b'/');
        if dir_only {
            line.pop();
        }
        let whole = line.contains(&b'/');
        if whole && line.first() == Some(&b'/') {
            line.remove(0);
        }
        out.push(Line {
            negative,
            dir_only,
            whole,
            pattern: line,
        });
    }
    out
}

/// What a class of a set holds, or `None` if there is no class of that name.
fn class(name: &[u8]) -> Option<fn(u8) -> bool> {
    let class: fn(u8) -> bool = match name {
        b"alnum" => |b: u8| b.is_ascii_alphanumeric(),
        b"alpha" => |b: u8| b.is_ascii_alphabetic(),
        b"blank" => |b: u8| b == b' ' || b == b'\t',
        b"cntrl" => |b: u8| b.is_ascii_control(),
        b"digit" => |b: u8| b.is_ascii_digit(),
        b"graph" => |b: u8| b.is_ascii_graphic(),
        b"lower" => |b: u8| b.is_ascii_lowercase(),
        b"print" => |b: u8| b.is_ascii_graphic() || b == b' ',
        b"punct" => |b: u8| b.is_ascii_punctuation(),
        b"space" => |b: u8| b"\t\n\r ".contains(&b),
        b"upper" => |b: u8| b.is_ascii_uppercase(),
        b"xdigit" => |b: u8| b.is_ascii_hexdigit(),
        _ => return None,
    };
    Some(class)
}

/// The set that starts after a `[` at `p[0]`: whether it holds `byte`, and the rest of the
/// pattern after its `]`. `None` if nothing closes it or it names a class that does not
/// exist.
fn set(p: &[u8], byte: u8) -> Option<(bool, &[u8])> {
    let negate = matches!(p.first(), Some(b'!' | b'^'));
    let mut i = usize::from(negate);
    let mut holds = false;
    // The byte before, if it can start a range.
    let mut low: Option<u8> = None;
    let mut first = true;
    loop {
        let here = *p.get(i)?;
        if here == b']' && !first {
            break;
        }
        first = false;
        if here == b'\\' {
            let next = *p.get(i + 1)?;
            holds |= next == byte;
            low = Some(next);
            i += 2;
        } else if let (b'-', Some(from), Some(&to)) = (here, low, p.get(i + 1))
            && to != b']'
        {
            let (to, skip) = if to == b'\\' {
                (*p.get(i + 2)?, 3)
            } else {
                (to, 2)
            };
            holds |= (from..=to).contains(&byte);
            low = None;
            i += skip;
        } else if here == b'[' && p.get(i + 1) == Some(&b':') {
            let end = i + 2 + p[i + 2..].iter().position(|&b| b == b']')?;
            if end > i + 2 && p[end - 1] == b':' {
                holds |= class(&p[i + 2..end - 1])?(byte);
                low = None;
                i = end + 1;
            } else {
                holds |= byte == b'[';
                low = Some(b'[');
                i += 1;
            }
        } else {
            holds |= here == byte;
            low = Some(here);
            i += 1;
        }
    }
    Some((holds != negate && byte != b'/', &p[i + 1..]))
}

/// Whether the pattern `p` matches all of `t`; `before` is the byte of the pattern before
/// `p`, if any.
fn glob(p: &[u8], t: &[u8], before: Option<u8>) -> bool {
    let Some(&first) = p.first() else {
        return t.is_empty();
    };
    match first {
        b'*' => {
            let run = p.iter().take_while(|&&b| b == b'*').count();
            let rest = &p[run..];
            let special = run > 1 && matches!(before, None | Some(b'/'));
            if special && rest.is_empty() {
                true
            } else if special && rest.first() == Some(&b'/') {
                // No directory, or any run of bytes that ends with a `/`.
                glob(&rest[1..], t, Some(b'/'))
                    || (0..t.len())
                        .any(|i| t[i] == b'/' && glob(&rest[1..], &t[i + 1..], Some(b'/')))
            } else if special && rest.starts_with(b"\\/") {
                (0..=t.len()).any(|i| glob(rest, &t[i..], Some(b'*')))
            } else {
                (0..=t.len())
                    .take_while(|&i| i == 0 || t[i - 1] != b'/')
                    .any(|i| glob(rest, &t[i..], Some(b'*')))
            }
        }
        b'?' => !t.is_empty() && t[0] != b'/' && glob(&p[1..], &t[1..], Some(b'?')),
        b'[' => match t.first() {
            Some(&byte) => set(&p[1..], byte)
                .is_some_and(|(holds, rest)| holds && glob(rest, &t[1..], Some(b']'))),
            None => false,
        },
        b'\\' => match p.get(1) {
            Some(&byte) => t.first() == Some(&byte) && glob(&p[2..], &t[1..], Some(byte)),
            None => false,
        },
        byte => t.first() == Some(&byte) && glob(&p[1..], &t[1..], Some(byte)),
    }
}

/// The ignore files whose lines apply, by the path of their directory (`""`: the root):
/// those that are UTF-8.
struct Plain {
    files: BTreeMap<String, Vec<Line>>,
}

impl Plain {
    fn of(files: &[(String, Vec<u8>)]) -> Self {
        let mut rules = BTreeMap::new();
        for (path, bytes) in files {
            let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
            if name == IGNORE && std::str::from_utf8(bytes).is_ok() {
                rules.insert(dir.to_owned(), lines(bytes));
            }
        }
        Self { files: rules }
    }

    /// What the ignore files say of the path whose names are `names`: the deepest that says
    /// something decides, and in it the last line that matches.
    fn ignored(&self, names: &[&str], is_dir: bool) -> bool {
        let name = names[names.len() - 1];
        for depth in (0..names.len()).rev() {
            let Some(lines) = self.files.get(&names[..depth].join("/")) else {
                continue;
            };
            let below = names[depth..].join("/");
            for line in lines.iter().rev() {
                let text = if line.whole { below.as_str() } else { name };
                if (is_dir || !line.dir_only) && glob(&line.pattern, text.as_bytes(), None) {
                    return !line.negative;
                }
            }
        }
        false
    }

    /// Whether `path` is left out: it is, or a directory above it is.
    fn excludes(&self, path: &str, is_dir: bool) -> bool {
        let names: Vec<&str> = path.split('/').collect();
        (1..names.len()).any(|depth| self.ignored(&names[..depth], true))
            || self.ignored(&names, is_dir)
    }

    /// Whether the ignore file of the directory `dir` is read: neither it nor a directory
    /// above it is left out.
    fn reads(&self, dir: &str) -> bool {
        dir.is_empty() || !self.excludes(dir, true)
    }
}

/// Checks `status`, of the files `files` written at `/wc`, against what a status that reads
/// no ignore file gives with the plain filter. Says what disagreed in `out`.
async fn check(
    wc: &Wc<SimEnv>,
    base: &MemBase,
    files: &[(String, Vec<u8>)],
    status: &Status,
    when: &str,
    out: &mut Vec<String>,
) {
    let plain = Plain::of(files);
    let filter = |path: &RepoPath, is_dir: bool| plain.excludes(path.as_str(), is_dir);
    let off = wc.options.clone().without_ignore_files();
    let expected = urd_wc::status(
        &wc.env,
        &wc.root,
        base,
        &filter,
        &mut StatCache::new(),
        &off,
    )
    .await
    .unwrap();
    if status.changes != expected.changes {
        out.push(format!(
            "{when}: changes {:#?}\nexpected {:#?}",
            status.changes, expected.changes
        ));
    }
    let (of_ignore_files, others): (Vec<_>, Vec<_>) = status
        .problems
        .iter()
        .cloned()
        .partition(|problem| matches!(problem.kind, ProblemKind::IgnoreNotUtf8));
    if others != expected.problems {
        out.push(format!("{when}: problems {:?}", status.problems));
    }
    // The ignore files read, and those of them that are not UTF-8.
    let (mut read, mut unreadable) = (0, Vec::new());
    for (path, bytes) in files {
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        if name == IGNORE && plain.reads(dir) {
            read += 1;
            if std::str::from_utf8(bytes).is_err() {
                unreadable.push(path.clone());
            }
        }
    }
    let reported: Vec<String> = of_ignore_files
        .iter()
        .map(|problem| problem.path().unwrap().to_string())
        .collect();
    if reported != unreadable {
        out.push(format!(
            "{when}: problems {reported:?}, expected {unreadable:?}"
        ));
    }
    if status.stats.ignore_files != read {
        out.push(format!(
            "{when}: {} ignore files read, expected {read}",
            status.stats.ignore_files
        ));
    }
}

/// Writes `tree` at `/wc` in a simulation, with the ignore file `broken` made not UTF-8,
/// and checks its statuses; then rewrites the ignore file `change` and checks again.
/// Returns what disagreed.
fn run(tree: Tree, broken: Option<Index>, change: Option<(Index, Vec<u8>)>) -> Vec<String> {
    let found = Rc::new(RefCell::new(Vec::new()));
    let out = found.clone();
    let mut sim = SimBuilder::new(1)
        .epoch(epoch())
        .tick(Duration::from_millis(100))
        .duration(Duration::from_hours(24))
        .build();
    sim.client("c", move |env| async move {
        let wc = sim_wc(env);
        let ignore_files = tree.ignore_files(IGNORE);
        let mut files = tree.files.clone();
        if let Some(pick) = broken {
            let path = pick.get(&ignore_files);
            let (_, bytes) = files.iter_mut().find(|(file, _)| file == path).unwrap();
            bytes.push(0xff);
        }
        for (path, bytes) in &files {
            wc.write(path, bytes);
        }
        let base = MemBase::from_files(
            files
                .iter()
                .filter(|(path, _)| tree.base.contains(path))
                .map(|(path, bytes)| (support::p(path), support::file(bytes))),
        )
        .unwrap();
        let mut found = Vec::new();
        let mut cache = StatCache::new();
        for (round, wait) in [Duration::ZERO, wc.wait, Duration::ZERO]
            .into_iter()
            .enumerate()
        {
            tokio::time::sleep(wait).await;
            let status = wc.status(&base, &ExcludeNothing, &mut cache).await;
            let when = format!("status {round}");
            check(&wc, &base, &files, &status, &when, &mut found).await;
            // Once everything has settled, only the ignore files that apply are read.
            if round == 2 && status.stats.read > status.stats.ignore_files {
                found.push(format!("{when}: read {:?}", status.stats));
            }
        }
        if let Some((pick, text)) = change {
            let path = pick.get(&ignore_files).clone();
            wc.write(&path, &text);
            let (_, bytes) = files.iter_mut().find(|(file, _)| *file == path).unwrap();
            *bytes = text;
            let status = wc.status(&base, &ExcludeNothing, &mut cache).await;
            check(&wc, &base, &files, &status, "after a change", &mut found).await;
        }
        *out.borrow_mut() = found;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    found.take()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn ignore_files_leave_out_what_the_plain_rules_leave_out(
        tree in ignore_trees::tree(IGNORE, 24),
        broken in proptest::option::of(any::<Index>()),
        change in proptest::option::of((any::<Index>(), ignore_trees::ignore_text())),
    ) {
        let found = run(tree, broken, change);
        prop_assert!(found.is_empty(), "{}", found.join("\n"));
    }
}
