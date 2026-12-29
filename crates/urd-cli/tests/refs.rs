//! Refs, tags and imported commits on the command line: what a revision that names one
//! resolves to, and each refusal with its reason and its forms; `urd refs` and `urd tags`
//! for a person and for a program, in pages; and the names and imported ids that `urd log`
//! and `urd show` give, read once per command.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use support::git;
use support::history::{self, Files, Meta};
use support::spy::{Calls, Spy, Trick};
use support::{Ran, in_sim, init, no_vars, urd};
use urd_cli::cli::{LogArgs, ShowArgs};
use urd_cli::commands::{log, show};
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_cli::{Exit, Parts};
use urd_engine::{
    Annotation, Moves, RefName, RefRules, RepoApi, SourceId, SourceName, Tag, Tagger,
};
use urd_env::sim::SimEnv;
use urd_types::Hash;
use urd_types::cbor::{self, Value as Cbor};
use urd_types::changeset::{Changeset, Person, Timestamp};
use urd_types::id::ChangesetId;
use urd_types::object::{Object, ObjectType};

fn name(text: &str) -> RefName {
    RefName::new(text).unwrap()
}

fn source(text: &str) -> SourceName {
    SourceName::new(text).unwrap()
}

/// The id of a git commit: 20 bytes, `first` then `rest`.
fn git_id(first: &[u8], rest: u8) -> SourceId {
    let mut bytes = first.to_vec();
    bytes.resize(20, rest);
    SourceId::new(bytes).unwrap()
}

/// The digits of `id` that a person is shown.
fn short(id: ChangesetId) -> String {
    id.to_string()[..12].to_owned()
}

/// Four hex digits that start the id of none of `ids`.
fn unused_digits(ids: &[ChangesetId]) -> String {
    (0..u16::MAX)
        .map(|n| format!("{n:04x}"))
        .find(|digits| {
            digits.bytes().any(|byte| byte.is_ascii_alphabetic())
                && ids.iter().all(|id| !id.to_string().starts_with(digits))
        })
        .unwrap()
}

/// What the repository of these tests holds.
#[derive(Clone, Debug)]
struct Fixture {
    /// A line of three changesets, then one imported from git on it, the head.
    c: Vec<ChangesetId>,
    /// The ids of commits of the source `git`: `a` to `c[0]`, `b` to `c[1]` (the two start
    /// with `abcd`), `i` to `c[3]`; and `a` again, of the source `other`, to `c[2]`.
    a: SourceId,
    b: SourceId,
    i: SourceId,
    /// A ref named as the first four digits of `c[1]`'s id.
    hex: String,
    /// A ref named as four hex digits that start no id, at `c[0]`.
    free: String,
}

/// The changeset on `parent` imported from the commit `id`: its id kept under
/// `import.git.sha1`, as an import keeps it.
fn imported(parent: ChangesetId, id: &SourceId) -> (ChangesetId, Vec<u8>) {
    let (_, bytes, _) =
        history::encode(&[parent], &Files::new(), &Files::new(), &Meta::message("i"));
    let mut changeset = Changeset::from_bytes(&bytes).unwrap();
    changeset.extra = BTreeMap::from([(
        "import.git.sha1".to_owned(),
        cbor::encode(&Cbor::Bytes(id.as_bytes().to_vec())).unwrap(),
    )]);
    let bytes = changeset.to_bytes();
    (
        ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes)),
        bytes,
    )
}

/// Makes the repository of these tests at `/w`.
async fn fixture(env: &SimEnv) -> Fixture {
    let top = PathBuf::from("/w");
    init(env, &top).await;
    let opened = repo::open(env, &Location::of_top(top.clone()))
        .await
        .unwrap();
    let api = &opened.engine;
    let mut c = history::line(api, None, 3).await;
    let tip_id = git_id(&[0x12, 0x34], 0x56);
    let (tip, bytes) = imported(c[2], &tip_id);
    history::create(api, vec![bytes]).await;
    c.push(tip);

    let forward = RefRules::default();
    let anywhere = RefRules {
        moves: Moves::Anywhere,
        ..RefRules::default()
    };
    api.make_ref(&name("main"), c[3], forward.clone()).await.unwrap();
    api.make_ref(&name("dev"), c[1], anywhere).await.unwrap();
    api.make_ref(&name("both"), c[0], forward.clone()).await.unwrap();
    api.make_ref(&name("release/1.0"), c[1], forward.clone())
        .await
        .unwrap();
    // The first digits of `c[1]`, at least four, to the first letter: upper case changes
    // them.
    let digits = c[1].to_string();
    let len = (4..=64)
        .find(|&len| digits[..len].bytes().any(|byte| byte.is_ascii_alphabetic()))
        .unwrap();
    let hex = digits[..len].to_owned();
    api.make_ref(&name(&hex), c[1], forward.clone()).await.unwrap();
    let free = unused_digits(&c);
    api.make_ref(&name(&free), c[0], forward.clone()).await.unwrap();

    let tagger = Tagger {
        person: Person {
            name: "Tess Tagger".to_owned(),
            email: "tess@example.com".to_owned(),
        },
        time: Timestamp {
            millis: 1_796_734_991_000,
            offset_minutes: 60,
        },
    };
    let annotated = |at: ChangesetId, tagger: Option<Tagger>, message: &str| Tag {
        changeset: at,
        annotation: Some(Annotation {
            tagger,
            message: message.to_owned(),
            extra: BTreeMap::new(),
        }),
    };
    api.make_tag(&name("both"), annotated(c[1], None, "the tag both"))
        .await
        .unwrap();
    api.make_tag(
        &name("v1"),
        annotated(c[1], Some(tagger), "Release 1\n\nWith a body."),
    )
    .await
    .unwrap();
    api.make_tag(
        &name("v0"),
        Tag {
            changeset: c[0],
            annotation: None,
        },
    )
    .await
    .unwrap();

    let a = git_id(&[0xab, 0xcd, 0x00], 0x01);
    let b = git_id(&[0xab, 0xcd, 0x11], 0x02);
    let maps = [
        (
            "git",
            vec![(a.clone(), c[0]), (b.clone(), c[1]), (tip_id.clone(), c[3])],
        ),
        ("other", vec![(a.clone(), c[2])]),
        // A source whose ids are of several lengths: `abcd` is whole, and starts `abcdef`.
        (
            "long",
            vec![
                (SourceId::new(vec![0xab, 0xcd]).unwrap(), c[0]),
                (SourceId::new(vec![0xab, 0xcd, 0xef]).unwrap(), c[1]),
            ],
        ),
    ];
    for (n, (name, entries)) in (1..).zip(maps) {
        api.declare_source(&source(name), Hash::from_bytes([n; 32]))
            .await
            .unwrap();
        api.map_ids(&source(name), entries).await.unwrap();
    }
    opened.local.close().await.unwrap();
    Fixture {
        c,
        a,
        b,
        i: tip_id,
        hex,
        free,
    }
}

/// Runs each of `lines` in the repository of these tests, and gives what each gave.
fn in_fixture(lines: impl FnOnce(&Fixture) -> Vec<Vec<String>> + 'static) -> (Fixture, Vec<Ran>) {
    in_sim(|env: SimEnv| async move {
        let fixture = fixture(&env).await;
        let mut ran = Vec::new();
        for line in lines(&fixture) {
            let line: Vec<&str> = line.iter().map(String::as_str).collect();
            ran.push(urd(&env, Path::new("/w"), &no_vars(), &line).await);
        }
        (fixture, ran)
    })
}

fn words(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

fn document(ran: &Ran) -> Value {
    serde_json::from_str(&ran.out).unwrap_or_else(|error| panic!("{error}: {ran:?}"))
}

/// The changeset a `urd show --json` names.
fn shown(ran: &Ran) -> String {
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    document(ran)["changeset"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn a_name_is_a_ref_else_a_tag_and_each_form_names_one() {
    let texts = [
        "main",
        "ref#main",
        "dev",
        "v1",
        "tag#v1",
        "v0",
        "ref#both",
        "tag#both",
        "release/1.0",
        "main~1",
        "v1~1",
        "ref#both~0",
        "tag#both~1",
        "release/1.0~1",
    ];
    let (fixture, ran) = in_fixture(move |_| {
        texts
            .iter()
            .map(|text| words(&["show", text, "--json"]))
            .collect()
    });
    let c: Vec<String> = fixture.c.iter().map(ToString::to_string).collect();
    let expected = [
        &c[3], &c[3], &c[1], &c[1], &c[1], &c[0], &c[0], &c[1], &c[1], &c[2], &c[0], &c[0], &c[0],
        &c[0],
    ];
    for ((text, ran), expected) in texts.iter().zip(&ran).zip(expected) {
        assert_eq!(&shown(ran), expected, "{text}");
    }
}

/// The failure of `text`, as a document.
fn failure(ran: &Ran, code: &str) -> Value {
    let document = document(ran);
    assert_eq!(document["code"], code, "{ran:?}");
    assert_eq!(ran.exit, Exit::Error, "{ran:?}");
    document
}

#[test]
fn a_ref_and_a_tag_of_one_name_are_refused_with_both_forms() {
    let (_, ran) = in_fixture(|_| {
        vec![
            words(&["show", "both", "--json"]),
            words(&["log", "both~1"]),
        ]
    });
    let document = failure(&ran[0], "ambiguous-revision");
    assert_eq!(
        document["message"],
        "ambiguous revision `both`: a ref and a tag have that name"
    );
    assert_eq!(
        document["hint"],
        "name one of them: `ref#both`, or `tag#both`"
    );
    assert_eq!(
        document["details"],
        serde_json::json!({
            "text": "both",
            "matches": [],
            "more": false,
            "forms": ["ref#both", "tag#both"],
        })
    );
    // For a person, the text as written, and the forms.
    assert_eq!(
        ran[1].err,
        "urd: ambiguous revision `both~1`: a ref and a tag have that name\nhint: name one of \
         them: `ref#both`, or `tag#both`\n"
    );
}

#[test]
fn hex_digits_that_name_a_ref_and_start_an_id_are_refused_with_every_form() {
    let (fixture, ran) = in_fixture(|fixture| {
        vec![
            words(&["show", &fixture.hex, "--json"]),
            // In upper case, an id only.
            words(&["show", &fixture.hex.to_uppercase(), "--json"]),
            words(&["show", &format!("ref#{}", fixture.hex), "--json"]),
            // Hex digits that start no id name the ref.
            words(&["show", &fixture.free, "--json"]),
            words(&[
                "show",
                &format!("{}~1", fixture.hex.to_uppercase()),
                "--json",
            ]),
        ]
    });
    let c1 = fixture.c[1].to_string();
    let document = failure(&ran[0], "ambiguous-revision");
    let hex = &fixture.hex;
    assert_eq!(
        document["message"],
        format!(
            "ambiguous revision `{hex}`: a ref has that name, and it starts the id of a changeset"
        )
    );
    assert_eq!(
        document["hint"],
        format!(
            "name one of them: `ref#{hex}`, or more digits of an id: {hex} starts {}",
            short(fixture.c[1])
        )
    );
    assert_eq!(
        document["details"],
        serde_json::json!({
            "text": hex,
            "matches": [c1],
            "more": false,
            "forms": [format!("ref#{hex}")],
        })
    );
    assert_eq!(shown(&ran[1]), c1);
    assert_eq!(shown(&ran[2]), c1);
    assert_eq!(shown(&ran[3]), fixture.c[0].to_string());
    assert_eq!(shown(&ran[4]), fixture.c[0].to_string());
}

#[test]
fn a_commit_of_a_source_by_its_id_there() {
    let (fixture, ran) = in_fixture(|fixture| {
        let (a, b, i) = (
            fixture.a.to_string(),
            fixture.b.to_string(),
            fixture.i.to_string(),
        );
        vec![
            words(&["show", &format!("git#{a}"), "--json"]),
            words(&["show", &format!("git#{}", &b[..7]), "--json"]),
            words(&["show", &format!("git#{}", i[..4].to_uppercase()), "--json"]),
            words(&["show", &format!("other#{}", &a[..4]), "--json"]),
            words(&["show", &format!("git#{}~2", &i[..8]), "--json"]),
            words(&["show", &format!("git#{}~1", &b[..5]), "--json"]),
            // Held twice, held by none, a source never imported.
            words(&["show", "git#abcd", "--json"]),
            words(&["show", "git#abce", "--json"]),
            words(&["show", "svn#abcd", "--json"]),
            // A whole id names its commit, though a longer id starts with it.
            words(&["show", "long#abcd", "--json"]),
            words(&["show", "long#ABCDE", "--json"]),
            words(&["show", "long#abcd0", "--json"]),
        ]
    });
    let c: Vec<String> = fixture.c.iter().map(ToString::to_string).collect();
    assert_eq!(shown(&ran[0]), c[0]);
    assert_eq!(shown(&ran[1]), c[1]);
    assert_eq!(shown(&ran[2]), c[3]);
    // Each source answers its own.
    assert_eq!(shown(&ran[3]), c[2]);
    assert_eq!(shown(&ran[4]), c[1]);
    assert_eq!(shown(&ran[5]), c[0]);
    let twice = failure(&ran[6], "ambiguous-revision");
    let (a, b) = (fixture.a.to_string(), fixture.b.to_string());
    assert_eq!(
        twice["message"],
        "ambiguous revision `git#abcd`: the ids of several commits of `git` start with abcd"
    );
    assert_eq!(
        twice["hint"],
        format!(
            "give more digits of the id: abcd starts git#{}, git#{}",
            &a[..12],
            &b[..12]
        )
    );
    assert_eq!(
        twice["details"],
        serde_json::json!({"text": "git#abcd", "matches": [a, b], "more": false, "forms": []})
    );
    let none = failure(&ran[7], "unknown-revision");
    assert_eq!(
        none["message"],
        "unknown revision `git#abce`: no commit imported from `git` has an id that starts with \
         abce"
    );
    assert_eq!(
        none["details"],
        serde_json::json!({"text": "git#abce", "reason": "not-mapped", "from": null})
    );
    let unknown = failure(&ran[8], "unknown-revision");
    assert_eq!(
        unknown["message"],
        "unknown revision `svn#abcd`: nothing was imported from a source `svn`"
    );
    assert_eq!(unknown["details"]["reason"], "unknown-source");
    assert_eq!(shown(&ran[9]), c[0]);
    assert_eq!(shown(&ran[10]), c[1]);
    assert_eq!(
        failure(&ran[11], "unknown-revision")["details"]["reason"],
        "not-mapped"
    );
}

#[test]
fn a_name_that_is_neither_a_ref_nor_a_tag() {
    let (_, ran) = in_fixture(|_| {
        vec![
            words(&["show", "nope", "--json"]),
            words(&["show", "ref#v1", "--json"]),
            words(&["show", "tag#main", "--json"]),
            words(&["show", "abc", "--json"]),
            words(&["show", "main~9", "--json"]),
        ]
    });
    let reasons: Vec<Value> = ran
        .iter()
        .map(|ran| failure(ran, "unknown-revision")["details"]["reason"].clone())
        .collect();
    assert_eq!(
        reasons,
        ["no-name", "no-ref", "no-tag", "no-name", "past-root"]
    );
    let document = document(&ran[0]);
    assert_eq!(
        document["message"],
        "unknown revision `nope`: no ref or tag has that name"
    );
    assert_eq!(document["hint"], "`urd refs` and `urd tags` list them");
    assert_eq!(
        self::document(&ran[3])["hint"],
        "`urd refs` and `urd tags` list them; the start of a changeset's id has at least 4 \
         digits"
    );
    assert_eq!(
        self::document(&ran[1])["message"],
        "unknown revision `ref#v1`: no ref has that name"
    );
}

#[test]
fn what_is_not_a_revision_is_refused_before_anything_is_looked_for() {
    let (_, ran) = in_fixture(|_| {
        [
            "ref#", "#x", "git#", "git#abc", "Main", "maIn", "ref#Main", "a..b",
        ]
        .iter()
        .map(|text| words(&["show", text, "--json"]))
        .collect()
    });
    let at: Vec<(Value, Value)> = ran
        .iter()
        .map(|ran| {
            let details = failure(ran, "invalid-revision")["details"].clone();
            (details["position"].clone(), details["expected"].clone())
        })
        .collect();
    let positions: Vec<u64> = at
        .iter()
        .map(|(position, _)| position.as_u64().unwrap())
        .collect();
    assert_eq!(positions, [4, 0, 4, 7, 0, 2, 4, 2]);
    assert_eq!(at[0].1, "the name of a ref or a tag");
    assert_eq!(
        at[1].1,
        "the name of a source, or `ref` or `tag`, before `#`"
    );
    assert_eq!(
        at[5].1,
        "a lowercase ASCII letter, a digit, `.`, `_`, `-` or `/`: a name has no upper case"
    );
}

#[test]
fn import_refuses_ref_and_tag_as_names_of_sources() {
    let (_, ran) = in_fixture(|_| {
        vec![
            words(&["import", "git", "/nowhere", "--source", "ref", "--json"]),
            words(&[
                "import", "verify", "git", "/nowhere", "--source", "tag", "--json",
            ]),
        ]
    });
    for (ran, kept) in ran.iter().zip(["ref", "tag"]) {
        let document = failure(ran, "usage");
        assert_eq!(
            document["message"],
            format!(
                "the source `{kept}` is not a name: `ref` and `tag` are kept for revisions, and \
                 name no source"
            )
        );
        assert_eq!(document["details"]["argument"], "--source");
    }
}

#[test]
fn refs_are_listed_with_their_changesets_in_pages() {
    let (fixture, ran) = in_fixture(|_| {
        vec![
            words(&["refs"]),
            words(&["refs", "--json"]),
            words(&["refs", "--json", "--limit", "2"]),
            words(&["refs", "--json", "--limit", "2", "--after", "dev"]),
            words(&["refs", "--limit", "2"]),
            words(&["refs", "--after", "Dev"]),
        ]
    });
    let c = &fixture.c;
    // In the order of names: hex digits before letters.
    let mut names: Vec<(String, ChangesetId, &str)> = vec![
        ("both".to_owned(), c[0], "forward"),
        ("dev".to_owned(), c[1], "anywhere"),
        ("main".to_owned(), c[3], "forward"),
        ("release/1.0".to_owned(), c[1], "forward"),
        (fixture.hex.clone(), c[1], "forward"),
        (fixture.free.clone(), c[0], "forward"),
    ];
    names.sort();
    let lines: Vec<String> = names
        .iter()
        .map(|(name, at, _)| format!("{}  {name}\n", short(*at)))
        .collect();
    let text = lines.concat();
    assert_eq!(ran[0], support::answered(&text));
    let entries: Vec<Value> = names
        .iter()
        .map(|(name, at, moves)| {
            serde_json::json!({"name": name, "changeset": at.to_string(), "moves": moves})
        })
        .collect();
    assert_eq!(
        document(&ran[1]),
        serde_json::json!({"schema": "urd.refs.v1", "refs": entries, "more": false})
    );
    assert_eq!(
        document(&ran[2]),
        serde_json::json!({"schema": "urd.refs.v1", "refs": entries[..2], "more": true})
    );
    // Hex digits sort before letters: `main` and `release/1.0` follow `dev`, and no more.
    let after_dev: Vec<Value> = entries
        .iter()
        .filter(|entry| entry["name"].as_str().unwrap() > "dev")
        .cloned()
        .collect();
    assert_eq!(after_dev.len(), 2);
    assert_eq!(
        document(&ran[3]),
        serde_json::json!({"schema": "urd.refs.v1", "refs": after_dev, "more": false})
    );
    assert_eq!(ran[4].out, lines[..2].concat());
    assert_eq!(
        ran[4].err,
        format!(
            "warning: more refs follow: `--after {}` goes on\n",
            names[1].0
        )
    );
    assert_eq!(ran[5].exit, Exit::Error);
}

#[test]
fn tags_are_listed_with_their_annotations_in_pages() {
    let (fixture, ran) = in_fixture(|_| {
        vec![
            words(&["tags"]),
            words(&["tags", "--json"]),
            words(&["tags", "--json", "--limit", "1", "--after", "both"]),
        ]
    });
    let c = &fixture.c;
    assert_eq!(
        ran[0],
        support::answered(&format!(
            "{}  both  the tag both\n{}  v0\n{}  v1  2026-12-08 14:03:11 +0100  Tess Tagger \
             <tess@example.com>  Release 1\n",
            short(c[1]),
            short(c[0]),
            short(c[1]),
        ))
    );
    let both = serde_json::json!({
        "name": "both",
        "changeset": c[1].to_string(),
        "annotation": {"tagger": null, "tagger_time": null, "message": "the tag both"},
    });
    let v0 = serde_json::json!({"name": "v0", "changeset": c[0].to_string(), "annotation": null});
    let v1 = serde_json::json!({
        "name": "v1",
        "changeset": c[1].to_string(),
        "annotation": {
            "tagger": {"name": "Tess Tagger", "email": "tess@example.com"},
            "tagger_time": {"millis": 1_796_734_991_000_i64, "offset_minutes": 60},
            "message": "Release 1\n\nWith a body.",
        },
    });
    assert_eq!(
        document(&ran[1]),
        serde_json::json!({"schema": "urd.tags.v1", "tags": [both, v0, v1], "more": false})
    );
    // The schema and its keys in their order.
    assert!(
        ran[1]
            .out
            .starts_with("{\"schema\":\"urd.tags.v1\",\"tags\":[{\"name\":\"both\",\"changeset\":")
    );
    assert_eq!(
        document(&ran[2]),
        serde_json::json!({"schema": "urd.tags.v1", "tags": [v0], "more": true})
    );
}

#[test]
fn log_and_show_give_the_names_and_the_imported_id() {
    let (fixture, ran) = in_fixture(|_| {
        vec![
            words(&["log", "--json"]),
            words(&["log"]),
            words(&["show", "main", "--json"]),
            words(&["show", "main"]),
            words(&["show", "v1"]),
        ]
    });
    let c = &fixture.c;
    let log = document(&ran[0]);
    let changesets = log["changesets"].as_array().unwrap();
    let names: Vec<(Value, Value, Value)> = changesets
        .iter()
        .map(|entry| {
            (
                entry["refs"].clone(),
                entry["tags"].clone(),
                entry["git_commit"].clone(),
            )
        })
        .collect();
    let mut at_c1 = vec!["dev", "release/1.0", fixture.hex.as_str()];
    at_c1.sort_unstable();
    let mut at_c0 = vec!["both", fixture.free.as_str()];
    at_c0.sort_unstable();
    assert_eq!(
        names,
        [
            (
                serde_json::json!(["main"]),
                serde_json::json!([]),
                serde_json::json!(fixture.i.to_string())
            ),
            (serde_json::json!([]), serde_json::json!([]), Value::Null),
            (
                serde_json::json!(at_c1),
                serde_json::json!(["both", "v1"]),
                Value::Null
            ),
            (
                serde_json::json!(at_c0),
                serde_json::json!(["v0"]),
                Value::Null
            ),
        ]
    );
    // The keys come after the fields of the changeset.
    assert!(
        ran[0].out.contains(&format!(
            "\"signature\":null,\"refs\":[\"main\"],\"tags\":[],\"git_commit\":\"{}\"}}",
            fixture.i
        )),
        "{}",
        ran[0].out
    );
    // For a person: the names after the id, and no imported id in a history.
    let lines: Vec<&str> = ran[1]
        .out
        .lines()
        .filter(|line| line.starts_with("changeset "))
        .collect();
    assert_eq!(
        lines,
        [
            format!("changeset {} (main)", short(c[3])),
            format!("changeset {}", short(c[2])),
            format!(
                "changeset {} ({}, tag: both, tag: v1)",
                short(c[1]),
                at_c1.join(", ")
            ),
            format!("changeset {} ({}, tag: v0)", short(c[0]), at_c0.join(", ")),
        ]
    );
    assert!(!ran[1].out.contains("imported"), "{}", ran[1].out);

    let show = document(&ran[2]);
    assert_eq!(show["changeset"]["refs"], serde_json::json!(["main"]));
    assert_eq!(show["changeset"]["git_commit"], fixture.i.to_string());
    let mut lines = ran[3].out.lines();
    assert_eq!(
        lines.next().unwrap(),
        format!("changeset {} (main)", short(c[3]))
    );
    assert_eq!(
        lines.next().unwrap(),
        format!("imported  git#{}", &fixture.i.to_string()[..12])
    );
    // A changeset not imported has no such line.
    assert!(!ran[4].out.contains("imported"), "{}", ran[4].out);
    assert!(
        ran[4].out.starts_with(&format!(
            "changeset {} ({}, tag: both, tag: v1)\n",
            short(c[1]),
            at_c1.join(", ")
        )),
        "{}",
        ran[4].out
    );
}

/// What `log::write` and `show::page` ask of the engine, through a spy that plays `trick`,
/// in the repository at `/w`: the calls of each, and what the log wrote.
async fn spied(env: &SimEnv, trick: Trick, log_args: &LogArgs) -> ((Calls, String), Calls) {
    let location = Location::of_top(PathBuf::from("/w"));
    let opened = repo::open(env, &location).await.unwrap();
    let spy = Spy::new(&opened.engine, trick);
    let mut out = Vec::new();
    log::write(
        &spy,
        &location,
        log_args,
        &mut Parts::new(&mut out),
        &mut Vec::new(),
    )
    .await
    .unwrap();
    let logged = (spy.calls(), String::from_utf8(out).unwrap());
    let spy = Spy::new(&opened.engine, trick);
    show::page(&spy, &location, &ShowArgs::default())
        .await
        .unwrap();
    let showed = spy.calls();
    opened.local.close().await.unwrap();
    (logged, showed)
}

#[test]
fn the_names_are_read_once_per_command_and_every_page_of_them() {
    let ((logged, out), showed) = in_sim(|env: SimEnv| async move {
        fixture(&env).await;
        // A longer history on the head, which a person reads in several pages.
        let opened = repo::open(&env, &Location::of_top(PathBuf::from("/w")))
            .await
            .unwrap();
        let head = opened
            .engine
            .reference(&name("main"))
            .await
            .unwrap()
            .unwrap()
            .head;
        history::line(&opened.engine, Some(head), 250).await;
        opened.local.close().await.unwrap();
        // Pages of two refs and two tags: every page is read.
        spied(&env, Trick::SmallPages, &LogArgs::default()).await
    });
    assert_eq!(logged.history, 3, "{logged:?}");
    // Six refs and three tags, in pages of two.
    // The tags as names and changesets only, never the full question.
    assert_eq!(
        (logged.refs, logged.tag_changesets, logged.tags),
        (3, 2, 0),
        "{logged:?}"
    );
    assert_eq!((logged.reference, logged.tag), (0, 0), "{logged:?}");
    assert_eq!(
        (showed.refs, showed.tag_changesets, showed.tags),
        (3, 2, 0),
        "{showed:?}"
    );
    // The names of the last page of tags are given too.
    assert!(out.contains("tag: v1)"), "{out}");
    assert!(out.contains("tag: v0)"), "{out}");
}

#[test]
fn a_repository_with_no_refs_asks_one_empty_page_of_each() {
    let ((logged, out), showed) = in_sim(|env: SimEnv| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        let opened = repo::open(&env, &Location::of_top(w.clone()))
            .await
            .unwrap();
        history::line(&opened.engine, None, 250).await;
        opened.local.close().await.unwrap();
        spied(&env, Trick::None, &LogArgs::default()).await
    });
    assert_eq!(logged.history, 3, "{logged:?}");
    assert_eq!(
        (
            logged.refs,
            logged.tag_changesets,
            logged.reference,
            logged.tag
        ),
        (1, 1, 0, 0),
        "{logged:?}"
    );
    assert_eq!(
        (
            showed.refs,
            showed.tag_changesets,
            showed.reference,
            showed.tag
        ),
        (1, 1, 0, 0),
        "{showed:?}"
    );
    assert_eq!(out.matches("changeset ").count(), 250);
    assert!(!out.contains('('), "{out}");
}

#[test]
fn revisions_name_what_an_import_of_git_made() {
    if !git::available() {
        return;
    }
    let (small, ran) = support::on_real(|env, scratch| async move {
        let small = git::small(&scratch);
        let w = scratch.join("w");
        init(&env, &w).await;
        let path = small.repo.dir.to_str().unwrap().to_owned();
        let merge = small.commits[3].clone();
        let first = small.commits[0].clone();
        let mut ran = Vec::new();
        for line in [
            words(&["import", "git", &path, "--json"]),
            words(&["show", &format!("git#{}", &merge[..7]), "--json"]),
            words(&["show", "v2", "--json"]),
            words(&["show", "main~1", "--json"]),
            words(&["show", &format!("git#{first}"), "--json"]),
            words(&["log", "main", "--limit", "1", "--json"]),
            words(&["show", "main"]),
            words(&["tags"]),
            words(&["refs", "--json"]),
        ] {
            let line: Vec<&str> = line.iter().map(String::as_str).collect();
            ran.push(urd(&env, &w, &no_vars(), &line).await);
        }
        (small, ran)
    });
    let [first, _, second, merge] = &small.commits[..] else {
        panic!("{:?}", small.commits);
    };
    assert_eq!(ran[0].exit, Exit::Ok, "{:?}", ran[0]);
    let git_commit = |ran: &Ran| {
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        document(ran)["changeset"]["git_commit"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(&git_commit(&ran[1]), merge);
    assert_eq!(&git_commit(&ran[2]), merge);
    // The first parent of the merge.
    assert_eq!(&git_commit(&ran[3]), second);
    assert_eq!(&git_commit(&ran[4]), first);
    let log = document(&ran[5]);
    let entry = &log["changesets"][0];
    assert_eq!(entry["git_commit"], merge.as_str());
    assert_eq!(entry["refs"], serde_json::json!(["main"]));
    // `v3`, a tag of `v2`, names the merge too.
    assert_eq!(entry["tags"], serde_json::json!(["v2", "v3"]));
    let mut lines = ran[6].out.lines();
    assert!(
        lines.next().unwrap().ends_with(" (main, tag: v2, tag: v3)"),
        "{}",
        ran[6].out
    );
    lines.next();
    assert_eq!(
        lines.next().unwrap(),
        format!("imported  git#{}", &merge[..12])
    );
    let tags: Vec<&str> = ran[7].out.lines().collect();
    assert_eq!(tags.len(), 3, "{}", ran[7].out);
    assert!(tags[0].ends_with("  v1"), "{}", ran[7].out);
    assert!(
        tags[1].contains("  v2  ")
            && tags[1].ends_with("C O Mitter <committer@example.com>  version 2"),
        "{}",
        ran[7].out
    );
    let refs = document(&ran[8]);
    let names: Vec<&str> = refs["refs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["main", "topic"]);
}

#[test]
fn help_tells_the_grammar_of_revisions_with_an_example_of_each_form() {
    let (_, ran) = in_fixture(|_| {
        vec![
            words(&["help", "revisions"]),
            words(&["help", "revisions", "--json"]),
            words(&["help"]),
        ]
    });
    assert_eq!(ran[0].exit, Exit::Ok);
    for form in [
        "@~2",
        "1a2b3c4d",
        "1A2B3C4D",
        "main",
        "ref#main",
        "tag#v2.40.0",
        "git#1a2b3c4",
        "main~2",
        "main:src/lib.rs",
    ] {
        assert!(ran[0].out.contains(form), "{form}: {}", ran[0].out);
    }
    let topic = document(&ran[1]);
    assert_eq!(topic["schema"], "urd.topic.v1");
    assert_eq!(topic["name"], "revisions");
    assert_eq!(topic["text"], ran[0].out);
    assert!(ran[2].out.contains("urd help revisions"), "{}", ran[2].out);
}
