//! The commands that read a repository, `urd log`, `urd show`, `urd diff`, `urd cat` and
//! `urd ls`, on a new repository, after one commit and after several; from the top, from a
//! directory below it and from outside with `-R`; for a person and for a program. On the
//! simulated disk and on a real one.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use support::history::{self, Files, Meta, path};
use support::{
    answered, executable, head, identity, init, no_vars, remove, shown, symlink, under, urd,
    urd_raw, write,
};
use urd_cli::changeset::time_text;
use urd_cli::repository::Location;
use urd_cli::{Exit, repo};
use urd_env::Env;
use urd_types::changeset::{Changeset, FileKind};
use urd_types::id::{ChangesetId, ContentId};

/// The first digits of `id` that a person is shown.
fn short(id: ChangesetId) -> String {
    id.to_string()[..12].to_owned()
}

/// What a person reads of the changeset `id`.
fn person(id: ChangesetId, changeset: &Changeset) -> String {
    let mut text = format!("changeset {}\n", short(id));
    if changeset.parents.len() != 1 {
        let parents: Vec<String> = changeset.parents.iter().map(|id| short(*id)).collect();
        let parents = if parents.is_empty() {
            "none".to_owned()
        } else {
            parents.join(" ")
        };
        let _ = writeln!(text, "parents   {parents}");
    }
    let _ = write!(
        text,
        "author    {} <{}>\ndate      {}\n\n",
        changeset.author.name,
        changeset.author.email,
        time_text(changeset.author_time)
    );
    for line in changeset.message.lines() {
        if line.is_empty() {
            text.push('\n');
        } else {
            let _ = writeln!(text, "    {line}");
        }
    }
    text + "\n"
}

/// The changeset `id` as a document writes it.
fn entry(id: ChangesetId, changeset: &Changeset) -> String {
    let parents: Vec<String> = changeset
        .parents
        .iter()
        .map(|id| format!("\"{id}\""))
        .collect();
    let change_id = changeset
        .change_id
        .map_or("null".to_owned(), |id| format!("\"{id}\""));
    format!(
        "{{\"id\":\"{id}\",\"parents\":[{}],\"author\":{{\"name\":{},\"email\":{}}},\
         \"author_time\":{{\"millis\":{},\"offset_minutes\":{}}},\"committer\":null,\
         \"commit_time\":null,\"change_id\":{change_id},\"message\":{},\"provenance\":null,\
         \"snapshot\":false,\"extra\":{{}},\"signature\":null,\"refs\":[],\"tags\":[],\
         \"git_commit\":null}}",
        parents.join(","),
        serde_json::to_string(&changeset.author.name).unwrap(),
        serde_json::to_string(&changeset.author.email).unwrap(),
        changeset.author_time.millis,
        changeset.author_time.offset_minutes,
        serde_json::to_string(&changeset.message).unwrap(),
    )
}

/// A file as a document writes what it holds.
fn state(bytes: &[u8], kind: &str) -> String {
    format!(
        "{{\"content\":\"{}\",\"size\":{},\"kind\":\"{kind}\"}}",
        ContentId::of(bytes),
        bytes.len()
    )
}

/// A change as a document writes it.
fn change(at: &str, was: Option<(&[u8], &str)>, now: Option<(&[u8], &str)>) -> String {
    let word = match (was, now) {
        (None, _) => "added",
        (_, None) => "removed",
        _ => "modified",
    };
    let side = |side: Option<(&[u8], &str)>| side.map_or("null".to_owned(), |(b, k)| state(b, k));
    format!(
        "{{\"path\":\"{at}\",\"change\":\"{word}\",\"was\":{},\"now\":{}}}",
        side(was),
        side(now)
    )
}

/// The failure of `@` in a repository without history, as a document.
fn no_history(text: &str) -> String {
    format!(
        "{{\"schema\":\"urd.error.v1\",\"code\":\"unknown-revision\",\"exit\":1,\"message\":\
         \"unknown revision `{text}`: the repository has no history yet\",\"hint\":\
         \"`urd commit` makes the first changeset\",\"details\":{{\"text\":\"{text}\",\
         \"reason\":\"no-history\",\"from\":null}}}}\n"
    )
}

/// The text of standard error of that failure.
fn no_history_err(text: &str) -> String {
    format!(
        "urd: unknown revision `{text}`: the repository has no history yet\nhint: `urd commit` \
         makes the first changeset\n"
    )
}

#[expect(
    clippy::too_many_lines,
    reason = "one story, from a new repository to a merge, each step on the state the last left"
)]
async fn scenarios<E: Env>(env: E, root: PathBuf) {
    let me = identity();
    let none = no_vars();
    let w = under(&root, "w");
    init(&env, &w).await;
    // Where the system keeps no executable bit, a file keeps the kind it had.
    let keeps_bit = !cfg!(windows) || root == Path::new("/");

    // A new repository: no history.
    assert_eq!(urd(&env, &w, &none, &["log"]).await, answered(""));
    assert_eq!(
        urd(&env, &w, &none, &["log", "--json"]).await,
        answered("{\"schema\":\"urd.log.v1\",\"changesets\":[],\"rest\":null}\n")
    );
    assert_eq!(urd(&env, &w, &none, &["diff"]).await, answered(""));
    assert_eq!(
        urd(&env, &w, &none, &["diff", "--json"]).await,
        answered(
            "{\"schema\":\"urd.diff.v1\",\"from\":null,\"to\":null,\"changes\":[],\
             \"more\":false,\"problems\":[]}\n"
        )
    );
    for (line, text) in [
        (&["show", "--json"][..], "@"),
        (&["ls", "--json"], "@"),
        (&["cat", "@~1:f", "--json"], "@~1"),
        (&["log", "@", "--json"], "@"),
        (&["diff", "--from", "@", "--json"], "@"),
    ] {
        assert_eq!(
            urd(&env, &w, &none, line).await,
            support::failed_json(
                Exit::Error,
                no_history(text).trim_end(),
                &no_history_err(text)
            ),
            "{line:?}"
        );
    }

    // One commit.
    write(&env, &under(&w, "f"), b"hello\n").await;
    write(&env, &under(&w, "dir/g"), b"one\ntwo\n").await;
    write(&env, &under(&w, "bin"), b"\xff\xfe\n").await;
    let linked = symlink(&env, Path::new("f"), &under(&w, "link")).await;
    let ran = urd(&env, &w, &me, &["commit", "-m", "first"]).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    let one = head(&env, &w).await.unwrap();
    let first = support::changeset(&env, &w, one).await;

    assert_eq!(
        urd(&env, &w, &none, &["log"]).await,
        answered(&person(one, &first))
    );
    assert_eq!(
        urd(&env, &w, &none, &["log", "--json"]).await,
        answered(&format!(
            "{{\"schema\":\"urd.log.v1\",\"changesets\":[{}],\"rest\":null}}\n",
            entry(one, &first)
        ))
    );

    // The show of a root: everything added.
    let mut patch = b"diff --git a/bin b/bin\nnew file mode 100644\n--- /dev/null\n+++ b/bin\n\
        @@ -0,0 +1 @@\n+\xff\xfe\n"
        .to_vec();
    patch.extend_from_slice(
        b"diff --git a/dir/g b/dir/g\nnew file mode 100644\n--- /dev/null\n+++ b/dir/g\n\
          @@ -0,0 +1,2 @@\n+one\n+two\n\
          diff --git a/f b/f\nnew file mode 100644\n--- /dev/null\n+++ b/f\n@@ -0,0 +1 @@\n\
          +hello\n",
    );
    if linked {
        patch.extend_from_slice(
            b"diff --git a/link b/link\nnew file mode 120000\n--- /dev/null\n+++ b/link\n\
              @@ -0,0 +1 @@\n+f\n\\ No newline at end of file\n",
        );
    }
    let shown_root = [person(one, &first).into_bytes(), patch.clone()].concat();
    assert_eq!(
        urd_raw(&env, &w, &none, &["show"]).await,
        (Exit::Ok, shown_root, String::new())
    );
    let mut changes = vec![
        change("bin", None, Some((b"\xff\xfe\n", "regular"))),
        change("dir/g", None, Some((b"one\ntwo\n", "regular"))),
        change("f", None, Some((b"hello\n", "regular"))),
    ];
    if linked {
        changes.push(change("link", None, Some((b"f", "symlink"))));
    }
    assert_eq!(
        urd(&env, &w, &none, &["show", "--json"]).await,
        answered(&format!(
            "{{\"schema\":\"urd.show.v1\",\"changeset\":{},\"changes\":[{}],\"more\":false}}\n",
            entry(one, &first),
            changes.join(",")
        ))
    );
    // The working copy is as committed: nothing differs.
    assert_eq!(urd(&env, &w, &none, &["diff"]).await, answered(""));
    assert_eq!(
        urd(&env, &w, &none, &["diff", "--json"]).await,
        answered(&format!(
            "{{\"schema\":\"urd.diff.v1\",\"from\":\"{one}\",\"to\":null,\"changes\":[],\
             \"more\":false,\"problems\":[]}}\n"
        ))
    );

    // ls of the top, of a directory, of a file, and recursive.
    let link_line = if linked { "link\n" } else { "" };
    assert_eq!(
        urd(&env, &w, &none, &["ls"]).await,
        answered(&format!("bin\ndir/\nf\n{link_line}"))
    );
    assert_eq!(
        urd(&env, &w, &none, &["ls", "--recursive"]).await,
        answered(&format!("bin\n{}\nf\n{link_line}", shown(&["dir", "g"])))
    );
    assert_eq!(
        urd(&env, &w, &none, &["ls", "@:dir"]).await,
        answered(&format!("{}\n", shown(&["dir", "g"])))
    );
    assert_eq!(urd(&env, &w, &none, &["ls", "@:f"]).await, answered("f\n"));

    // cat of a regular file, a link, and a file that is not UTF-8.
    assert_eq!(
        urd(&env, &w, &none, &["cat", "@:f"]).await,
        answered("hello\n")
    );
    if linked {
        assert_eq!(
            urd(&env, &w, &none, &["cat", "@:link"]).await,
            answered("f")
        );
    }
    assert_eq!(
        urd_raw(&env, &w, &none, &["cat", "@:bin"]).await,
        (Exit::Ok, b"\xff\xfe\n".to_vec(), String::new())
    );
    assert_eq!(
        urd(&env, &w, &none, &["cat", "@:bin", "--json"]).await,
        answered(&format!(
            "{{\"schema\":\"urd.cat.v1\",\"changeset\":\"{one}\",\"path\":\"bin\",\
             \"kind\":\"regular\",\"content\":\"{}\",\"size\":3,\"base64\":\"//4K\"}}\n",
            ContentId::of(b"\xff\xfe\n")
        ))
    );

    // A second commit: a file modified, a bit set, a file added, the link removed.
    write(&env, &under(&w, "f"), b"hello\nworld\n").await;
    if keeps_bit {
        executable(&env, &under(&w, "dir/g"), true).await;
    }
    write(&env, &under(&w, "dir/h"), b"new\n").await;
    if linked {
        remove(&env, &under(&w, "link")).await;
    }
    let ran = urd(
        &env,
        &w,
        &me,
        &["commit", "-m", "second", "-m", "with a body"],
    )
    .await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    let two = head(&env, &w).await.unwrap();
    let second = support::changeset(&env, &w, two).await;
    let both = format!("{}{}", person(two, &second), person(one, &first));
    assert_eq!(urd(&env, &w, &none, &["log"]).await, answered(&both));

    // From a directory below the top, and from outside it with -R: the same history.
    assert_eq!(
        urd(&env, &under(&w, "dir"), &none, &["log"]).await,
        answered(&both)
    );
    assert_eq!(
        urd(&env, &root, &none, &["-R", "w", "log"]).await,
        answered(&both)
    );
    assert_eq!(
        urd(&env, &root, &none, &["-R", "w", "log", "@~1"]).await,
        answered(&person(one, &first))
    );

    // What the second changed, shown, and as the diff of the two changesets.
    let mut patch = String::new();
    if keeps_bit {
        patch += "diff --git a/dir/g b/dir/g\nold mode 100644\nnew mode 100755\n";
    }
    patch += "diff --git a/dir/h b/dir/h\nnew file mode 100644\n--- /dev/null\n+++ b/dir/h\n\
              @@ -0,0 +1 @@\n+new\n\
              diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1,2 @@\n hello\n+world\n";
    if linked {
        patch += "diff --git a/link b/link\ndeleted file mode 120000\n--- a/link\n\
                  +++ /dev/null\n@@ -1 +0,0 @@\n-f\n\\ No newline at end of file\n";
    }
    assert_eq!(
        urd(&env, &w, &none, &["show"]).await,
        answered(&format!("{}{patch}", person(two, &second)))
    );
    assert_eq!(
        urd(&env, &w, &none, &["diff", "--from", "@~1", "--to", "@"]).await,
        answered(&patch)
    );
    let mut changes = Vec::new();
    if keeps_bit {
        changes.push(change(
            "dir/g",
            Some((b"one\ntwo\n", "regular")),
            Some((b"one\ntwo\n", "executable")),
        ));
    }
    changes.push(change("dir/h", None, Some((b"new\n", "regular"))));
    changes.push(change(
        "f",
        Some((b"hello\n", "regular")),
        Some((b"hello\nworld\n", "regular")),
    ));
    if linked {
        changes.push(change("link", Some((b"f", "symlink")), None));
    }
    assert_eq!(
        urd(
            &env,
            &w,
            &none,
            &["diff", "--from", "@~1", "--to", "@", "--json"]
        )
        .await,
        answered(&format!(
            "{{\"schema\":\"urd.diff.v1\",\"from\":\"{one}\",\"to\":\"{two}\",\"changes\":[{}],\
             \"more\":false,\"problems\":[]}}\n",
            changes.join(",")
        ))
    );

    // The disk against @, and against an older changeset.
    write(&env, &under(&w, "f"), b"hello\nthere\n").await;
    let against_head = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n hello\n-world\n\
                        +there\n";
    assert_eq!(
        urd(&env, &w, &none, &["diff"]).await,
        answered(against_head)
    );
    // From a directory below the top: the paths of a patch are from the top.
    assert_eq!(
        urd(&env, &under(&w, "dir"), &none, &["diff"]).await,
        answered(against_head)
    );
    let mut patch = String::new();
    if keeps_bit {
        patch += "diff --git a/dir/g b/dir/g\nold mode 100644\nnew mode 100755\n";
    }
    patch += "diff --git a/dir/h b/dir/h\nnew file mode 100644\n--- /dev/null\n+++ b/dir/h\n\
              @@ -0,0 +1 @@\n+new\n\
              diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1,2 @@\n hello\n+there\n";
    if linked {
        patch += "diff --git a/link b/link\ndeleted file mode 120000\n--- a/link\n\
                  +++ /dev/null\n@@ -1 +0,0 @@\n-f\n\\ No newline at end of file\n";
    }
    assert_eq!(
        urd(&env, &w, &none, &["diff", "--from", &short(one)]).await,
        answered(&patch)
    );
    assert_eq!(
        urd(&env, &root, &none, &["-R", "w", "diff", "--json"]).await,
        answered(&format!(
            "{{\"schema\":\"urd.diff.v1\",\"from\":\"{two}\",\"to\":null,\"changes\":[{}],\
             \"more\":false,\"problems\":[]}}\n",
            change(
                "f",
                Some((b"hello\nworld\n", "regular")),
                Some((b"hello\nthere\n", "regular"))
            )
        ))
    );

    // ls from a directory below the top: paths from there.
    assert_eq!(
        urd(&env, &under(&w, "dir"), &none, &["ls"]).await,
        answered(&format!(
            "{}\n./\n{}\n",
            shown(&["..", "bin"]),
            shown(&["..", "f"])
        ))
    );
    assert_eq!(
        urd(&env, &under(&w, "dir"), &none, &["ls", "@:dir"]).await,
        answered("g\nh\n")
    );
    let kind = if keeps_bit { "executable" } else { "regular" };
    assert_eq!(
        urd(&env, &w, &none, &["ls", "@:dir", "--json"]).await,
        answered(&format!(
            "{{\"schema\":\"urd.ls.v1\",\"changeset\":\"{two}\",\"path\":\"dir\",\
             \"recursive\":false,\"entries\":[\
             {{\"name\":\"g\",\"path\":\"dir/g\",\"kind\":\"{kind}\",\"content\":\"{}\",\
             \"size\":8}},\
             {{\"name\":\"h\",\"path\":\"dir/h\",\"kind\":\"regular\",\"content\":\"{}\",\
             \"size\":4}}],\"more\":false}}\n",
            ContentId::of(b"one\ntwo\n"),
            ContentId::of(b"new\n")
        ))
    );
    assert_eq!(
        urd(&env, &w, &none, &["cat", "@~1:f"]).await,
        answered("hello\n")
    );

    // A merge, made through the engine: shown against its first parent alone.
    let location = Location::of_top(w.clone());
    let (merge, other) = {
        let opened = repo::open(&env, &location).await.unwrap();
        let mut base: Files = Files::new();
        base.insert(path("bin"), (b"\xff\xfe\n".to_vec(), FileKind::Regular));
        base.insert(
            path("dir/g"),
            (
                b"one\ntwo\n".to_vec(),
                if keeps_bit {
                    FileKind::Executable
                } else {
                    FileKind::Regular
                },
            ),
        );
        base.insert(path("dir/h"), (b"new\n".to_vec(), FileKind::Regular));
        base.insert(path("f"), (b"hello\nworld\n".to_vec(), FileKind::Regular));
        let other_files = history::files(&[("other", "from another root\n")]);
        let other = history::make(
            &opened.engine,
            &[],
            &Files::new(),
            &other_files,
            &Meta::message("another root"),
        )
        .await;
        let mut merged = base.clone();
        merged.extend(other_files);
        let merge = history::make(
            &opened.engine,
            &[two, other],
            &base,
            &merged,
            &Meta::message("merge"),
        )
        .await;
        opened.local.close().await.unwrap();
        (merge, other)
    };
    let merged = support::changeset(&env, &w, merge).await;
    assert!(person(merge, &merged).contains(&format!(
        "parents   {} {}\n",
        short(two),
        short(other)
    )));
    assert_eq!(
        urd(&env, &w, &none, &["show", &merge.to_string()]).await,
        answered(&format!(
            "{}diff --git a/other b/other\nnew file mode 100644\n--- /dev/null\n+++ b/other\n\
             @@ -0,0 +1 @@\n+from another root\n",
            person(merge, &merged)
        ))
    );
    assert_eq!(
        urd(&env, &w, &none, &["show", "--json"]).await,
        answered(&format!(
            "{{\"schema\":\"urd.show.v1\",\"changeset\":{},\"changes\":[{}],\"more\":false}}\n",
            entry(merge, &merged),
            change("other", None, Some((b"from another root\n", "regular")))
        ))
    );
    // The history of the merge: both lines, each changeset before its parents.
    let ran = urd(&env, &w, &none, &["log", "--json"]).await;
    let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    let ids: Vec<&str> = document["changesets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|changeset| changeset["id"].as_str().unwrap())
        .collect();
    // The two roots have the same generation: the smaller id comes first.
    let mut roots = [one.to_string(), other.to_string()];
    roots.sort();
    assert_eq!(
        ids,
        [
            merge.to_string(),
            two.to_string(),
            roots[0].clone(),
            roots[1].clone()
        ]
    );
    // A root of the merge's: its parents are none.
    let other_changeset = support::changeset(&env, &w, other).await;
    assert!(person(other, &other_changeset).contains("parents   none\n"));
}

#[test]
fn the_scenarios_on_the_simulated_disk() {
    support::in_sim(|env| scenarios(env, PathBuf::from("/")));
}

#[test]
fn the_scenarios_on_a_real_disk() {
    support::on_real(scenarios);
}
