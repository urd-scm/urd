//! The commands that read, against a naive model, by property: random histories with
//! merges and several roots, made through the engine, and random questions. The model
//! finds ancestors by search and orders them as a dense `urd_graph::Graph` does; it holds
//! each tree as a map from path to file.
//!
//! Then the laws of pages: the pages of each listing, chained (`rest` for a history,
//! `--after` the last path for the others), for random limits, are the whole listing;
//! `more` and `rest` are right on a last page that is exactly full; and for a person, the
//! answer without `--limit` is the text of the pages end to end.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use proptest::prelude::*;
use serde_json::{Value, json};
use support::history::{self, Files, Meta, path};
use support::{in_sim, init, no_vars, urd, urd_raw};
use urd_cli::commands::cat::base64;
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_env::sim::SimEnv;
use urd_graph::Graph;
use urd_types::changeset::FileKind;
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;
use urd_wc::Change;

/// The paths of the files of the trees: `f` is a file in some trees and a directory in
/// others, and `d.x` sorts after everything in `d`.
const PATHS: [&str; 8] = ["a", "b", "d/x", "d/y", "d/e/z", "d.x", "f", "f/g"];

/// The paths that the questions name: those of files and directories, and one of nothing.
const NAMED: [&str; 10] = [
    "a", "b", "d", "d/e", "d/x", "d/e/z", "d.x", "f", "f/g", "zz",
];

const CONTENTS: [&[u8]; 4] = [b"", b"1\n", b"1\n2\n", b"\xff\n"];

const KINDS: [FileKind; 3] = [FileKind::Regular, FileKind::Executable, FileKind::Symlink];

/// A changeset of a random history: its parents, by their places earlier in the history,
/// and its tree.
#[derive(Clone, Debug)]
struct Spec {
    parents: Vec<usize>,
    files: Files,
}

fn tree() -> impl Strategy<Value = Files> {
    prop::collection::vec(
        prop::option::weighted(0.6, (0..CONTENTS.len(), 0..KINDS.len())),
        PATHS.len(),
    )
    .prop_map(|chosen| {
        let mut files = Files::new();
        for (at, choice) in PATHS.iter().zip(chosen) {
            if let Some((content, kind)) = choice {
                let kind = KINDS[kind];
                // A link holds a target, never empty.
                let bytes = if kind == FileKind::Symlink {
                    format!("t{content}").into_bytes()
                } else {
                    CONTENTS[content].to_vec()
                };
                files.insert(path(at), (bytes, kind));
            }
        }
        // `f` and `f/g` can't both be files.
        if files.contains_key(&path("f")) {
            files.remove(&path("f/g"));
        }
        files
    })
}

fn history() -> impl Strategy<Value = Vec<Spec>> {
    prop::collection::vec((0..4usize, 0..8usize, 0..8usize, tree()), 1..=6).prop_map(|drawn| {
        drawn
            .into_iter()
            .enumerate()
            .map(|(i, (choice, a, b, files))| {
                let parents = match (i, choice) {
                    (0, _) | (_, 0) => Vec::new(),
                    (_, 3) if a % i != b % i => vec![a % i, b % i],
                    _ => vec![a % i],
                };
                Spec { parents, files }
            })
            .collect()
    })
}

/// A revision as a question names it.
#[derive(Clone, Copy, Debug)]
enum Rev {
    /// The changeset at this place of the history (modulo its length), by its whole id or
    /// by its first 12 digits.
    Id(usize, bool),
    /// `@~N`.
    At(u64),
}

/// A question to the commands.
#[derive(Clone, Debug)]
enum Question {
    Log {
        revisions: Vec<Rev>,
        exclude: Vec<Rev>,
        limit: Option<usize>,
    },
    Show {
        revision: Option<Rev>,
        after: Option<usize>,
        limit: Option<usize>,
    },
    Diff {
        from: Option<Rev>,
        to: Rev,
        after: Option<usize>,
        limit: Option<usize>,
    },
    Ls {
        revision: Rev,
        path: Option<usize>,
        recursive: bool,
        after: Option<usize>,
        limit: Option<usize>,
    },
    Cat {
        revision: Rev,
        path: usize,
    },
}

fn rev() -> impl Strategy<Value = Rev> {
    prop_oneof![
        3 => (0..8usize, any::<bool>()).prop_map(|(i, whole)| Rev::Id(i, whole)),
        1 => (0..4u64).prop_map(Rev::At),
    ]
}

fn named() -> impl Strategy<Value = usize> {
    0..NAMED.len()
}

fn limit() -> impl Strategy<Value = Option<usize>> {
    prop::option::of(1..=5usize)
}

fn question() -> impl Strategy<Value = Question> {
    prop_oneof![
        (
            prop::collection::vec(rev(), 0..3),
            prop::collection::vec(rev(), 0..2),
            limit()
        )
            .prop_map(|(revisions, exclude, limit)| Question::Log {
                revisions,
                exclude,
                limit
            }),
        (prop::option::of(rev()), prop::option::of(named()), limit()).prop_map(
            |(revision, after, limit)| Question::Show {
                revision,
                after,
                limit
            }
        ),
        (
            prop::option::of(rev()),
            rev(),
            prop::option::of(named()),
            limit()
        )
            .prop_map(|(from, to, after, limit)| Question::Diff {
                from,
                to,
                after,
                limit
            }),
        (
            rev(),
            prop::option::of(named()),
            any::<bool>(),
            prop::option::of(named()),
            limit()
        )
            .prop_map(|(revision, path, recursive, after, limit)| Question::Ls {
                revision,
                path,
                recursive,
                after,
                limit
            }),
        (rev(), named()).prop_map(|(revision, path)| Question::Cat { revision, path }),
    ]
}

/// The model of a history: its ids, its trees, and its graph.
struct Model {
    ids: Vec<ChangesetId>,
    specs: Vec<Spec>,
    graph: Graph,
}

/// What a question should fail with: its code, and the reason of an unknown revision.
type Failed = (&'static str, Option<&'static str>);

impl Model {
    fn head(&self) -> usize {
        self.ids.len() - 1
    }

    /// The text that names `rev`.
    fn text(&self, rev: Rev) -> String {
        match rev {
            Rev::Id(i, true) => self.ids[i % self.ids.len()].to_string(),
            Rev::Id(i, false) => self.ids[i % self.ids.len()].to_string()[..12].to_owned(),
            Rev::At(0) => "@".to_owned(),
            Rev::At(n) => format!("@~{n}"),
        }
    }

    /// The place of the changeset that `rev` names.
    fn resolve(&self, rev: Rev) -> Result<usize, Failed> {
        match rev {
            Rev::Id(i, _) => Ok(i % self.ids.len()),
            Rev::At(n) => {
                let mut at = self.head();
                for _ in 0..n {
                    at = *self.specs[at]
                        .parents
                        .first()
                        .ok_or(("unknown-revision", Some("past-root")))?;
                }
                Ok(at)
            }
        }
    }

    /// The places of `starts` and of their ancestors, by search.
    fn ancestors(&self, starts: &[usize]) -> BTreeSet<usize> {
        let mut found = BTreeSet::new();
        let mut todo = starts.to_vec();
        while let Some(at) = todo.pop() {
            if found.insert(at) {
                todo.extend(&self.specs[at].parents);
            }
        }
        found
    }

    /// The history of `include` but `exclude`, in the order of the graph.
    fn log(&self, include: &[usize], exclude: &[usize]) -> Vec<ChangesetId> {
        let left_out = self.ancestors(exclude);
        let mut ids: Vec<ChangesetId> = self
            .ancestors(include)
            .difference(&left_out)
            .map(|&at| self.ids[at])
            .collect();
        ids.sort_by_key(|id| (Reverse(self.graph.generation(*id).unwrap()), *id));
        ids
    }

    fn files(&self, at: Option<usize>) -> Files {
        match at {
            Some(at) => self.specs[at].files.clone(),
            None => Files::new(),
        }
    }
}

/// What a document writes of a file.
fn state(bytes: &[u8], kind: FileKind) -> Value {
    json!({
        "content": ContentId::of(bytes).to_string(),
        "size": bytes.len(),
        "kind": kind_word(kind),
    })
}

fn kind_word(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Regular => "regular",
        FileKind::Executable => "executable",
        FileKind::Symlink => "symlink",
    }
}

/// The changes from `was` to `now`, after `after`, at most `limit`, as a document writes
/// them, and whether more follow.
fn changes(was: &Files, now: &Files, after: Option<&RepoPath>, limit: usize) -> (Value, bool) {
    let entries: Vec<Value> = history::changes(was, now)
        .iter()
        .filter(|change| after.is_none_or(|after| change.path() > after))
        .map(|change| {
            let side = |side: Option<&(Vec<u8>, FileKind)>| {
                side.map_or(Value::Null, |(bytes, kind)| state(bytes, *kind))
            };
            let word = match change {
                Change::Added { .. } => "added",
                Change::Removed { .. } => "removed",
                Change::Modified { .. } => "modified",
            };
            json!({
                "path": change.path().as_str(),
                "change": word,
                "was": side(was.get(change.path())),
                "now": side(now.get(change.path())),
            })
        })
        .collect();
    let more = entries.len() > limit;
    (
        Value::Array(entries.into_iter().take(limit).collect()),
        more,
    )
}

/// The entries of the listing of `dir` (the top if `None`) in `files`, without the ids of
/// directories' trees, after `after`, at most `limit`, and whether more follow.
fn listing(
    files: &Files,
    dir: Option<&RepoPath>,
    recursive: bool,
    after: Option<&RepoPath>,
    limit: usize,
) -> Result<(Value, bool), Failed> {
    let inside = |at: &RepoPath| dir.is_none_or(|dir| dir.is_ancestor_of(at));
    let file_entry = |at: &RepoPath, (bytes, kind): &(Vec<u8>, FileKind)| {
        json!({
            "name": at.name(),
            "path": at.as_str(),
            "kind": kind_word(*kind),
            "content": ContentId::of(bytes).to_string(),
            "size": bytes.len(),
        })
    };
    let mut entries: Vec<(RepoPath, Value)> = Vec::new();
    if let Some(dir) = dir {
        if let Some(file) = files.get(dir) {
            if after.is_some() {
                return Err(("usage", None));
            }
            return Ok((json!([file_entry(dir, file)]), false));
        }
        if !files.keys().any(inside) {
            return Err(("no-such-path", None));
        }
    }
    if let Some(after) = after
        && !inside(after)
    {
        return Err(("usage", None));
    }
    let depth = dir.map_or(0, |dir| dir.components().count());
    for (at, file) in files.iter().filter(|(at, _)| inside(at)) {
        if recursive || at.components().count() == depth + 1 {
            entries.push((at.clone(), file_entry(at, file)));
        } else {
            let name = at.components().nth(depth).unwrap();
            let child = match dir {
                Some(dir) => RepoPath::new(format!("{dir}/{name}")).unwrap(),
                None => path(name),
            };
            if entries.iter().all(|(seen, _)| *seen != child) {
                entries.push((
                    child.clone(),
                    json!({"name": name, "path": child.as_str(), "kind": "directory"}),
                ));
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let entries: Vec<Value> = entries
        .into_iter()
        .filter(|(at, _)| after.is_none_or(|after| at > after))
        .map(|(_, entry)| entry)
        .collect();
    let more = entries.len() > limit;
    Ok((
        Value::Array(entries.into_iter().take(limit).collect()),
        more,
    ))
}

/// A document without the ids of the trees of directories, which the model does not know.
fn without_trees(mut document: Value) -> Value {
    if let Some(entries) = document["entries"].as_array_mut() {
        for entry in entries {
            if let Some(entry) = entry.as_object_mut() {
                entry.remove("tree");
            }
        }
    }
    document
}

/// The line of `question`, with `--json`, and what the model says it gives: the parts of
/// the document it knows, or a failure.
#[expect(
    clippy::too_many_lines,
    reason = "one arm for each command, side by side"
)]
fn ask(model: &Model, question: &Question) -> (Vec<String>, Result<Value, Failed>) {
    let doc_limit = |limit: Option<usize>| limit.unwrap_or(100);
    let mut line: Vec<String> = Vec::new();
    let expected = match question {
        Question::Log {
            revisions,
            exclude,
            limit,
        } => {
            line.push("log".to_owned());
            line.extend(revisions.iter().map(|rev| model.text(*rev)));
            for rev in exclude {
                line.extend(["--exclude".to_owned(), model.text(*rev)]);
            }
            (|| {
                let mut include: Vec<usize> = revisions
                    .iter()
                    .map(|rev| model.resolve(*rev))
                    .collect::<Result<_, _>>()?;
                let exclude: Vec<usize> = exclude
                    .iter()
                    .map(|rev| model.resolve(*rev))
                    .collect::<Result<_, _>>()?;
                if include.is_empty() {
                    include.push(model.head());
                }
                let ids = model.log(&include, &exclude);
                let limit = doc_limit(*limit);
                Ok(json!({
                    "ids": ids.iter().take(limit).map(ToString::to_string).collect::<Vec<_>>(),
                    "rest": ids.len() > limit,
                }))
            })()
        }
        Question::Show {
            revision,
            after,
            limit,
        } => {
            line.push("show".to_owned());
            line.extend(revision.map(|rev| model.text(rev)));
            let after = after.map(|at| path(NAMED[at]));
            if let Some(after) = &after {
                line.extend(["--after".to_owned(), after.to_string()]);
            }
            (|| {
                let at = model.resolve(revision.unwrap_or(Rev::At(0)))?;
                let first = model.specs[at].parents.first().copied();
                let (changes, more) = changes(
                    &model.files(first),
                    &model.files(Some(at)),
                    after.as_ref(),
                    doc_limit(*limit),
                );
                Ok(json!({"id": model.ids[at].to_string(), "changes": changes, "more": more}))
            })()
        }
        Question::Diff {
            from,
            to,
            after,
            limit,
        } => {
            line.push("diff".to_owned());
            if let Some(from) = from {
                line.extend(["--from".to_owned(), model.text(*from)]);
            }
            line.extend(["--to".to_owned(), model.text(*to)]);
            let after = after.map(|at| path(NAMED[at]));
            if let Some(after) = &after {
                line.extend(["--after".to_owned(), after.to_string()]);
            }
            (|| {
                let from = model.resolve(from.unwrap_or(Rev::At(0)))?;
                let to = model.resolve(*to)?;
                let (changes, more) = changes(
                    &model.files(Some(from)),
                    &model.files(Some(to)),
                    after.as_ref(),
                    doc_limit(*limit),
                );
                Ok(json!({"changes": changes, "more": more}))
            })()
        }
        Question::Ls {
            revision,
            path: dir,
            recursive,
            after,
            limit,
        } => {
            line.push("ls".to_owned());
            let dir = dir.map(|at| path(NAMED[at]));
            let after = after.map(|at| path(NAMED[at]));
            line.push(match &dir {
                Some(dir) => format!("{}:{dir}", model.text(*revision)),
                None => model.text(*revision),
            });
            if *recursive {
                line.push("--recursive".to_owned());
            }
            if let Some(after) = &after {
                line.extend(["--after".to_owned(), after.to_string()]);
            }
            (|| {
                let at = model.resolve(*revision)?;
                let (entries, more) = listing(
                    &model.files(Some(at)),
                    dir.as_ref(),
                    *recursive,
                    after.as_ref(),
                    doc_limit(*limit),
                )?;
                Ok(json!({"entries": entries, "more": more}))
            })()
        }
        Question::Cat { revision, path: at } => {
            let at = path(NAMED[*at]);
            line.extend(["cat".to_owned(), format!("{}:{at}", model.text(*revision))]);
            (|| {
                let changeset = model.resolve(*revision)?;
                let files = model.files(Some(changeset));
                match files.get(&at) {
                    Some((bytes, kind)) => {
                        let mut document = json!({
                            "changeset": model.ids[changeset].to_string(),
                            "path": at.as_str(),
                            "kind": kind_word(*kind),
                            "content": ContentId::of(bytes).to_string(),
                            "size": bytes.len(),
                        });
                        match std::str::from_utf8(bytes) {
                            Ok(text) => document["text"] = json!(text),
                            Err(_) => document["base64"] = json!(base64(bytes)),
                        }
                        Ok(document)
                    }
                    None if files.keys().any(|file| at.is_ancestor_of(file)) => {
                        Err(("not-a-file", None))
                    }
                    None => Err(("no-such-path", None)),
                }
            })()
        }
    };
    let limit = match question {
        Question::Log { limit, .. }
        | Question::Show { limit, .. }
        | Question::Diff { limit, .. }
        | Question::Ls { limit, .. } => *limit,
        Question::Cat { .. } => None,
    };
    if let Some(limit) = limit {
        line.extend(["--limit".to_owned(), limit.to_string()]);
    }
    line.push("--json".to_owned());
    (line, expected)
}

/// The parts of `document`, the answer to `question`, that the model knows.
fn known(question: &Question, document: &Value) -> Value {
    match question {
        Question::Log { .. } => json!({
            "ids": document["changesets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|changeset| changeset["id"].clone())
                .collect::<Vec<_>>(),
            "rest": !document["rest"].is_null(),
        }),
        Question::Show { .. } => json!({
            "id": document["changeset"]["id"],
            "changes": document["changes"],
            "more": document["more"],
        }),
        Question::Diff { .. } => json!({"changes": document["changes"], "more": document["more"]}),
        Question::Ls { .. } => {
            let document = without_trees(document.clone());
            json!({"entries": document["entries"], "more": document["more"]})
        }
        Question::Cat { .. } => {
            let mut document = document.clone();
            document.as_object_mut().unwrap().remove("schema");
            document
        }
    }
}

/// Makes the history `specs` through the engine in the repository at `w`, and its model.
async fn make(env: &SimEnv, specs: Vec<Spec>) -> Model {
    let w = PathBuf::from("/w");
    init(env, &w).await;
    let opened = repo::open(env, &Location::of_top(w)).await.unwrap();
    let mut ids: Vec<ChangesetId> = Vec::new();
    let mut graph = Graph::new();
    for (i, spec) in specs.iter().enumerate() {
        let parents: Vec<ChangesetId> = spec.parents.iter().map(|&at| ids[at]).collect();
        let base = match spec.parents.first() {
            Some(&at) => specs[at].files.clone(),
            None => Files::new(),
        };
        let id = history::make(
            &opened.engine,
            &parents,
            &base,
            &spec.files,
            &Meta::message(&format!("changeset {i}")),
        )
        .await;
        graph.add(id, &parents).unwrap();
        ids.push(id);
    }
    opened.local.close().await.unwrap();
    Model { ids, specs, graph }
}

/// Runs `line` in the repository of the tests.
async fn run(env: &SimEnv, line: &[String]) -> support::Ran {
    let line: Vec<&str> = line.iter().map(String::as_str).collect();
    urd(env, &PathBuf::from("/w"), &no_vars(), &line).await
}

/// Runs `line` for a person in the repository of the tests: its exit code and the bytes of
/// its answer, which a patch may hold that are not UTF-8.
async fn run_raw(env: &SimEnv, line: &[String]) -> (urd_cli::Exit, Vec<u8>) {
    let line: Vec<&str> = line.iter().map(String::as_str).collect();
    let (exit, out, _) = urd_raw(env, &PathBuf::from("/w"), &no_vars(), &line).await;
    (exit, out)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    #[test]
    fn the_commands_answer_as_the_model(
        specs in history(),
        questions in prop::collection::vec(question(), 1..10),
    ) {
        in_sim(|env| async move {
            let model = make(&env, specs).await;
            for question in &questions {
                let (line, expected) = ask(&model, question);
                let ran = run(&env, &line).await;
                let document: Value = serde_json::from_str(&ran.out).unwrap();
                match expected {
                    Ok(expected) => assert_eq!(
                        known(question, &document),
                        expected,
                        "{line:?}: {ran:?}"
                    ),
                    Err((code, reason)) => {
                        assert_eq!(document["code"], code, "{line:?}: {ran:?}");
                        if let Some(reason) = reason {
                            assert_eq!(document["details"]["reason"], reason, "{line:?}");
                        }
                    }
                }
            }
        });
    }
}

/// The pages of the listing `first` (a line with `--json`), each of at most `limit`, chained
/// until the end; and the text a person reads of each page, from the same line without
/// `--json`. `next` gives the line of the page after a document, or `None` at the end.
async fn pages(
    env: &SimEnv,
    first: Vec<String>,
    limit: usize,
    next: impl Fn(&[String], &Value) -> Option<Vec<String>>,
) -> (Vec<Value>, Vec<u8>) {
    let mut line = first;
    let mut documents = Vec::new();
    let mut text = Vec::new();
    loop {
        // No listing of these histories and trees holds as many as 40 items: pages that
        // don't end go round in a loop.
        assert!(documents.len() < 40, "the pages of {line:?} do not end");
        let mut paged = line.clone();
        paged.extend(["--limit".to_owned(), limit.to_string()]);
        let mut json = paged.clone();
        json.push("--json".to_owned());
        let ran = run(env, &json).await;
        let document: Value = serde_json::from_str(&ran.out).unwrap();
        assert!(document["code"].is_null(), "{json:?}: {ran:?}");
        let (exit, out) = run_raw(env, &paged).await;
        assert_eq!(exit, urd_cli::Exit::Ok, "{paged:?}");
        text.extend(out);
        let following = next(&line, &document);
        documents.push(document);
        match following {
            Some(following) => line = following,
            None => return (documents, text),
        }
    }
}

/// The line that goes on after `document`, a page of a listing in the order of paths: the
/// same with `--after` the last path, if more follow. Only the first page of `show` shows
/// its changeset: the next ones go on with the patch alone.
fn after_last(line: &[String], document: &Value, list: &str) -> Option<Vec<String>> {
    if document["more"] != true {
        return None;
    }
    let final_path = document[list].as_array().unwrap().last().unwrap()["path"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut line: Vec<String> = line.to_vec();
    if let Some(at) = line.iter().position(|word| word == "--after") {
        line.drain(at..at + 2);
    }
    line.extend(["--after".to_owned(), final_path]);
    Some(line)
}

/// The items of the pages `documents` of a listing whose items are in `list`, end to end.
fn items(documents: &[Value], list: &str) -> Vec<Value> {
    documents
        .iter()
        .flat_map(|document| document[list].as_array().unwrap().clone())
        .collect()
}

/// Checks the laws of pages of the listing `line` (without `--json` or `--limit`), whose
/// items are in `list`, for `limit`: the pages chained are the whole listing; a page
/// exactly full that ends it says no more follow; the person's pages are the whole text.
async fn check_pages(env: &SimEnv, line: Vec<String>, list: &str, limit: usize) {
    let next = |line: &[String], document: &Value| {
        if list == "changesets" {
            let rest = &document["rest"];
            if rest.is_null() {
                return None;
            }
            let mut line = vec!["log".to_owned()];
            for id in rest["include"].as_array().unwrap() {
                line.push(id.as_str().unwrap().to_owned());
            }
            for id in rest["exclude"].as_array().unwrap() {
                line.extend(["--exclude".to_owned(), id.as_str().unwrap().to_owned()]);
            }
            Some(line)
        } else {
            after_last(line, document, list)
        }
    };
    let (documents, text) = pages(env, line.clone(), limit, next).await;
    // The whole listing: the largest limit, and every item fits in it.
    let (whole, _) = pages(env, line.clone(), 1000, next).await;
    assert_eq!(whole.len(), 1, "{line:?}");
    let all = items(&whole, list);
    assert_eq!(items(&documents, list), all, "{line:?} by {limit}");
    // Every page but the last is full.
    for document in &documents[..documents.len() - 1] {
        assert_eq!(document[list].as_array().unwrap().len(), limit, "{line:?}");
    }
    // A page exactly full that ends the listing says that none follow.
    if !all.is_empty() {
        let (exact, _) = pages(env, line.clone(), all.len(), next).await;
        assert_eq!(exact.len(), 1, "{line:?}: {exact:?}");
        if all.len() > 1 {
            let (short, _) = pages(env, line.clone(), all.len() - 1, next).await;
            assert_eq!(short.len(), 2, "{line:?}: {short:?}");
        }
    }
    // For a person: the whole answer is the pages end to end.
    let (exit, out) = run_raw(env, &line).await;
    assert_eq!(exit, urd_cli::Exit::Ok, "{line:?}");
    assert_eq!(out, text, "{line:?} by {limit}");
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

    #[test]
    fn the_pages_chained_are_the_listing(
        specs in history(),
        limit in 1..=4usize,
        from in 0..8usize,
        to in 0..8usize,
        recursive in any::<bool>(),
        dir in prop::option::of(prop::sample::select(vec!["d", "d/e", "f"])),
    ) {
        in_sim(|env| async move {
            let model = make(&env, specs).await;
            let n = model.ids.len();
            let at = to % n;
            let (from, to) = (model.ids[from % n].to_string(), model.ids[at].to_string());
            let words = |words: &[&str]| -> Vec<String> {
                words.iter().map(|word| (*word).to_owned()).collect()
            };
            check_pages(&env, words(&["log", &to, &from]), "changesets", limit).await;
            check_pages(&env, words(&["log", &to, "--exclude", &from]), "changesets", limit).await;
            check_pages(&env, words(&["show", &to]), "changes", limit).await;
            check_pages(&env, words(&["diff", "--from", &from, "--to", &to]), "changes", limit)
                .await;
            let target = match dir {
                Some(dir) if model.specs[at].files.keys().any(|file| path(dir).is_ancestor_of(file)) => {
                    format!("{to}:{dir}")
                }
                _ => to.clone(),
            };
            let mut line = words(&["ls", &target]);
            if recursive {
                line.push("--recursive".to_owned());
            }
            check_pages(&env, line, "entries", limit).await;
            // The files of `to` on disk, against `from`.
            lay_out(&env, &PathBuf::from("/w"), &model.specs[at].files).await;
            check_pages(&env, words(&["diff", "--from", &from]), "changes", limit).await;
        });
    }
}

/// Writes the files of `files` in the working copy `w`, with their kinds.
async fn lay_out(env: &SimEnv, w: &Path, files: &Files) {
    for (at, (bytes, kind)) in files {
        let full = at
            .components()
            .fold(w.to_path_buf(), |dir, name| dir.join(name));
        if *kind == FileKind::Symlink {
            let target = std::str::from_utf8(bytes).unwrap();
            assert!(support::symlink(env, Path::new(target), &full).await);
        } else {
            support::write(env, &full, bytes).await;
            support::executable(env, &full, *kind == FileKind::Executable).await;
        }
    }
}
