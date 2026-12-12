//! What the import of a stream refuses: each refusal names the line of the command and the
//! command, and nothing of the batch it is in is mapped, nor any ref or tag made.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod imports;
mod streams;
mod support;

use std::fmt::Write as _;

use urd_engine::RepoApi as _;
use urd_git::oid::{Kind, Oid, oid};
use urd_git::stream::{Mark, ReadErrorKind};
use urd_import::stream::{Problem, Refusal, StreamLimits};

use imports::memory_api;
use streams::{import_bytes, import_of, imported, mapped, refusal};

const PEOPLE: &str = "author A U Thor <author@example.com> 1700000000 +0100\n\
                      committer C O Mitter <c@example.com> 1700000100 -0230\n";

/// The 20 bytes the commit marked `mark` gives as its original id.
fn original(mark: u64) -> Vec<u8> {
    let mut id = [0; 20];
    id[12..].copy_from_slice(&mark.to_be_bytes());
    id.to_vec()
}

/// A commit on `main` marked `mark`, its file commands `body`.
fn commit(mark: u64, body: &str) -> String {
    let id = Oid::from_sha1(<[u8; 20]>::try_from(original(mark)).unwrap());
    format!("commit refs/heads/main\nmark :{mark}\noriginal-oid {id}\n{PEOPLE}data 2\nm\n{body}\n")
}

/// A blob marked 1, then four commits, the fourth with the file command `bad`; gives the
/// stream and the line of `bad`.
fn with_bad_command(bad: &str) -> (String, u64) {
    let mut stream = "blob\nmark :1\ndata 4\none\n\n".to_owned();
    for mark in 10..13 {
        stream.push_str(&commit(mark, &format!("M 100644 :1 f{mark}\n")));
    }
    let line = stream.lines().count() as u64 + 8;
    stream.push_str(&commit(13, &format!("M 100644 :1 g\n{bad}\n")));
    stream.push_str("done\n");
    (stream, line)
}

/// Imports `stream` in batches of two commits, and checks that it is refused: at `line`,
/// in the command `command`, that the third commit of the stream (in the batch of the
/// fourth) is not mapped, and that no ref is made. Gives the refusal.
async fn refused_at(stream: &str, line: u64, command: &str) -> Refusal {
    let api = memory_api().await;
    let refused = refusal(import_bytes(&api, stream.as_bytes(), import_of().with_batch(2)).await);
    assert_eq!(
        (refused.line, refused.command),
        (line, Some(command)),
        "{refused}"
    );
    assert_eq!(
        mapped(&api, &original(12)).await,
        None,
        "the batch is mapped"
    );
    assert_eq!(mapped(&api, &original(13)).await, None);
    let refs = api.refs(None, 10).await.unwrap();
    assert!(refs.refs.is_empty(), "a ref was made: {refs:?}");
    // What it says names the line.
    assert!(
        refused.to_string().contains(&format!("line {line}")),
        "{refused}"
    );
    refused
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mark_used_before_it_is_set() {
    let (stream, line) = with_bad_command("M 100644 :9 h");
    let refused = refused_at(&stream, line + 1, "M").await;
    assert!(
        matches!(refused.problem, Problem::UnknownMark(mark) if mark == Mark::new(9).unwrap()),
        "{refused}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mark_of_another_kind() {
    // A commit's mark as a file's contents.
    let (stream, line) = with_bad_command("M 100644 :10 h");
    let refused = refused_at(&stream, line + 1, "M").await;
    assert!(
        matches!(refused.problem, Problem::MarkKind { .. }),
        "{refused}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_from_to_an_unknown_commit() {
    let unknown = Oid::from_sha1([7; 20]);
    for from in [
        format!("from {unknown}"),
        "from refs/heads/nowhere".to_owned(),
        "from :99".to_owned(),
        "from :1".to_owned(),
    ] {
        let mut stream = "blob\nmark :1\ndata 4\none\n\n".to_owned();
        for mark in 10..13 {
            stream.push_str(&commit(mark, &format!("M 100644 :1 f{mark}\n")));
        }
        let line = stream.lines().count() as u64 + 1;
        let id = Oid::from_sha1(<[u8; 20]>::try_from(original(13)).unwrap());
        write!(
            stream,
            "commit refs/heads/main\nmark :13\noriginal-oid {id}\n{PEOPLE}data 2\nm\n{from}\n\
             M 100644 :1 g\n\ndone\n"
        )
        .unwrap();
        let refused = refused_at(&stream, line, "commit").await;
        assert!(
            matches!(
                refused.problem,
                Problem::UnknownCommit { .. } | Problem::UnknownMark(_) | Problem::MarkKind { .. }
            ),
            "{from}: {refused}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mode_urd_cant_hold() {
    let tree = oid(Kind::Tree, b"100644 f\0aaaaaaaaaaaaaaaaaaaa").unwrap();
    for bad in [
        // A directory by its git id: Urd has no tree of git.
        format!("M 040000 {tree} d"),
        // A gitlink to a commit of the stream, whose git id Urd does not know.
        "M 160000 :10 sub".to_owned(),
    ] {
        let (stream, line) = with_bad_command(&bad);
        let refused = refused_at(&stream, line + 1, "M").await;
        assert!(
            matches!(refused.problem, Problem::Mode { .. }),
            "{bad}: {refused}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_directory_by_id_is_a_removal_as_in_git() {
    let empty = oid(Kind::Tree, b"").unwrap();
    let stream = format!(
        "blob\nmark :1\ndata 4\none\n\n{}{}done\n",
        commit(10, "M 100644 :1 d/f\nM 100644 :1 g\n"),
        commit(11, &format!("M 040000 {empty} d\n"))
    );
    let api = memory_api().await;
    imported(&api, stream.as_bytes()).await;
    let at = mapped(&api, &original(11)).await.unwrap();
    let files = streams::files(&api, at).await;
    assert_eq!(files.keys().map(String::as_str).collect::<Vec<_>>(), ["g"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_path_that_is_not_one_of_urds() {
    let long = "n".repeat(256);
    for bad in [
        "M 100644 :1 \"caf\\351\"".to_owned(),
        format!("M 100644 :1 {long}"),
        "C f10 \"caf\\351\"".to_owned(),
    ] {
        let (stream, line) = with_bad_command(&bad);
        let command = &bad[..1];
        let refused = refused_at(&stream, line + 1, command).await;
        assert!(
            matches!(refused.problem, Problem::Path { .. }),
            "{bad}: {refused}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_or_a_rename_of_nothing() {
    for bad in ["C nowhere x", "R nowhere x"] {
        let (stream, line) = with_bad_command(bad);
        let refused = refused_at(&stream, line + 1, &bad[..1]).await;
        assert!(
            matches!(refused.problem, Problem::NoSource(_)),
            "{bad}: {refused}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notes() {
    let (stream, line) = with_bad_command("N :1 :10");
    let refused = refused_at(&stream, line + 1, "N").await;
    assert!(matches!(refused.problem, Problem::Notes), "{refused}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_cut_short() {
    // `feature done`, and no `done`.
    let (stream, _) = with_bad_command("M 100644 :1 h");
    let mut cut = format!("feature done\n{stream}");
    cut.truncate(cut.len() - "done\n".len());
    let line = cut.lines().count() as u64 + 1;
    let api = memory_api().await;
    let refused = refusal(import_bytes(&api, cut.as_bytes(), import_of().with_batch(2)).await);
    assert_eq!(refused.line, line, "{refused}");
    assert!(
        matches!(&refused.problem, Problem::Read(error) if matches!(error.kind(), ReadErrorKind::NoDone)),
        "{refused}"
    );
    assert_eq!(mapped(&api, &original(12)).await, None);
    assert_eq!(api.refs(None, 10).await.unwrap().refs.len(), 0);
    // Cut inside a data, with or without `feature done`.
    for whole in [stream.clone(), format!("feature done\n{stream}")] {
        let at = whole.find("data 4\none").unwrap() + 7;
        let api = memory_api().await;
        let refused = refusal(import_bytes(&api, &whole.as_bytes()[..at], import_of()).await);
        assert!(
            matches!(&refused.problem, Problem::Read(error) if matches!(error.kind(), ReadErrorKind::End { .. })),
            "{refused}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_feature_or_an_option_urd_does_not_honour() {
    let (stream, _) = with_bad_command("M 100644 :1 h");
    for (head, problem) in [
        ("option git frobnicate\n", "option"),
        ("option git rewrite-submodules-to=x:y\n", "option"),
        ("feature force\n", "feature"),
        ("feature notes\n", "feature"),
        ("feature date-format=rfc2822\n", "feature"),
        ("feature date-format=now\n", "feature"),
        ("feature export-marks=marks\n", "feature"),
        ("feature import-marks=marks\n", "feature"),
        ("feature relative-marks\n", "feature"),
    ] {
        let api = memory_api().await;
        let refused =
            refusal(import_bytes(&api, format!("{head}{stream}").as_bytes(), import_of()).await);
        assert_eq!(
            (refused.line, refused.command),
            (1, Some(problem)),
            "{refused}"
        );
        match (&refused.problem, problem) {
            (Problem::Option(text), "option") | (Problem::Feature(text), "feature") => {
                assert_eq!(
                    format!("{problem} {}\n", String::from_utf8_lossy(text)),
                    head
                );
            }
            _ => panic!("{head}: {refused}"),
        }
        assert_eq!(mapped(&api, &original(10)).await, None);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_features_and_options_urd_honours() {
    let (stream, _) = with_bad_command("M 100644 :1 h");
    for head in [
        "feature done\n",
        "feature date-format=raw\n",
        "feature date-format=raw-permissive\n",
        "feature alias\n",
        "option git quiet\n",
        "option git stats\n",
        "option git active-branches=10\n",
        "option hg anything\n",
    ] {
        let api = memory_api().await;
        imported(&api, format!("{head}{stream}").as_bytes()).await;
        assert!(mapped(&api, &original(13)).await.is_some(), "{head}");
    }
    // The marks files, when the command line gives them: theirs are used.
    let api = memory_api().await;
    let import = import_of().with_marks(Vec::new()).exporting_marks();
    import_bytes(
        &api,
        format!("feature import-marks=a\nfeature export-marks=b\n{stream}").as_bytes(),
        import,
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marks_past_the_limit() {
    let (stream, _) = with_bad_command("M 100644 :1 h");
    let api = memory_api().await;
    let import = import_of().with_limits(StreamLimits {
        marks: 3,
        ..StreamLimits::default()
    });
    let refused = refusal(import_bytes(&api, stream.as_bytes(), import).await);
    assert!(
        matches!(refused.problem, Problem::TooManyMarks { limit: 3 }),
        "{refused}"
    );
    assert_eq!(refused.command, Some("commit"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blob_by_an_id_the_repository_does_not_know() {
    let (stream, line) = with_bad_command(&format!("M 100644 {} h", Oid::from_sha1([9; 20])));
    let refused = refused_at(&stream, line + 1, "M").await;
    assert!(
        matches!(refused.problem, Problem::UnknownBlob(_)),
        "{refused}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tag_or_a_ref_of_a_blob_is_reported_not_refused() {
    let stream = format!(
        "blob\nmark :1\ndata 4\none\n\n{}tag of-blob\nfrom :1\ndata 2\nt\n\
         reset refs/tags/light-blob\nfrom :1\n\nreset refs/heads/branch-blob\nfrom :1\n\ndone\n",
        commit(10, "M 100644 :1 f\n")
    );
    let api = memory_api().await;
    let report = imported(&api, stream.as_bytes()).await;
    assert_eq!(report.tags.len(), 2);
    for tag in &report.tags {
        assert!(
            matches!(
                tag.outcome,
                urd_import::pipeline::TagOutcome::Refused(
                    urd_import::pipeline::TagRefused::NotACommit { kind: Kind::Blob }
                )
            ),
            "{tag:?}"
        );
    }
    let refs: Vec<_> = report
        .refs
        .iter()
        .map(|done| (done.name.as_str().to_owned(), done.outcome.clone()))
        .collect();
    assert_eq!(refs.len(), 2, "{refs:?}");
    assert!(refs.iter().any(|(name, outcome)| name == "branch-blob"
        && matches!(
            outcome,
            urd_import::pipeline::RefOutcome::Refused(
                urd_import::pipeline::RefRefused::NotACommit { kind: Kind::Blob }
            )
        )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_original_id_given_to_two_commits() {
    let id = Oid::from_sha1([5; 20]);
    let stream = format!(
        "blob\nmark :1\ndata 4\none\n\n\
         commit refs/heads/a\nmark :2\noriginal-oid {id}\n{PEOPLE}data 2\nm\nM 100644 :1 f\n\n\
         commit refs/heads/b\nmark :3\noriginal-oid {id}\n{PEOPLE}data 2\nm\nM 100644 :1 g\n\n\
         done\n"
    );
    let api = memory_api().await;
    let refused = refusal(import_bytes(&api, stream.as_bytes(), import_of()).await);
    assert_eq!(
        (refused.line, refused.command),
        (15, Some("commit")),
        "{refused}"
    );
    assert!(
        matches!(refused.problem, Problem::MapConflict { .. }),
        "{refused}"
    );
    // Twice to the same commit is one commit.
    let same = format!(
        "blob\nmark :1\ndata 4\none\n\n\
         commit refs/heads/a\nmark :2\noriginal-oid {id}\n{PEOPLE}data 2\nm\nM 100644 :1 f\n\n\
         reset refs/heads/b\n\n\
         commit refs/heads/b\nmark :3\noriginal-oid {id}\n{PEOPLE}data 2\nm\nM 100644 :1 f\n\n\
         done\n"
    );
    let api = memory_api().await;
    imported(&api, same.as_bytes()).await;
    assert!(mapped(&api, id.as_bytes()).await.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_content_too_large_two_signatures_of_a_kind_and_a_time_out_of_reach() {
    let api = memory_api().await;
    let refused = refusal(
        import_bytes(&api, b"blob\nmark :1\ndata 70000000\nshort\n", import_of()).await,
    );
    assert_eq!(
        (refused.line, refused.command),
        (1, Some("blob")),
        "{refused}"
    );
    assert!(
        matches!(refused.problem, Problem::TooLarge { size: 70_000_000 }),
        "{refused}"
    );
    let signed = format!(
        "commit refs/heads/main\n{PEOPLE}gpgsig sha1 openpgp\ndata 3\none\n\
         gpgsig sha1 openpgp\ndata 3\ntwo\ndata 2\nm\n\ndone\n"
    );
    let refused = refusal(import_bytes(&api, signed.as_bytes(), import_of()).await);
    assert_eq!(
        (refused.line, refused.command),
        (1, Some("commit")),
        "{refused}"
    );
    assert!(
        matches!(refused.problem, Problem::Signatures(_)),
        "{refused}"
    );
    let far = "commit refs/heads/main\ncommitter C <c@x> 18446744073709551615 +0000\ndata 0\n\n";
    let refused = refusal(import_bytes(&api, far.as_bytes(), import_of()).await);
    assert_eq!(
        (refused.line, refused.command),
        (1, Some("commit")),
        "{refused}"
    );
    assert!(matches!(refused.problem, Problem::Time { .. }), "{refused}");
}
