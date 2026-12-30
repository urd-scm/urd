//! Marks across streams: the marks one import ends with, written in git's format with Urd's
//! ids and given to the next, let the next stream continue the last. A history split in two
//! streams so gives the repository one stream gives.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests make repositories with git, on a real disk"
)]

use crate::imports;
use crate::streams;
use crate::support;

use urd_engine::RepoApi;
use urd_git::stream::Mark;
use urd_import::stream::{MarksError, Problem, read_marks, write_marks};
use urd_types::Hash;

use imports::{end_state, memory_api};
use streams::{import_bytes, import_of, imported, ref_at, refusal, source, text_files};
use support::Scratch;
use support::maker::{Seen, make, references};

const PEOPLE: &str = "committer C O Mitter <c@example.com> 1700000100 -0230\n";

fn mark(number: u64) -> Mark {
    Mark::new(number).unwrap()
}

#[test]
fn marks_are_written_as_git_writes_them_and_read_back() {
    let marks = vec![
        (mark(1), Hash::from_bytes([1; 32])),
        (mark(2), Hash::from_bytes([0xab; 32])),
        (mark(40), Hash::from_bytes([0; 32])),
    ];
    let mut bytes = Vec::new();
    write_marks(&mut bytes, &marks).unwrap();
    let text = String::from_utf8(bytes.clone()).unwrap();
    assert_eq!(
        text,
        format!(
            ":1 {}\n:2 {}\n:40 {}\n",
            "01".repeat(32),
            "ab".repeat(32),
            "00".repeat(32)
        )
    );
    assert_eq!(read_marks(&bytes[..]).unwrap(), marks);
    assert_eq!(read_marks(&b""[..]).unwrap(), Vec::new());
}

#[test]
fn a_marks_file_that_does_not_read_is_refused_with_its_line() {
    let good = format!(":1 {}\n", "01".repeat(32));
    for (bad, line) in [
        (format!("{good}:0 {}\n", "01".repeat(32)), 2),
        (format!("{good}1 {}\n", "01".repeat(32)), 2),
        (format!("{good}:2 {}\n", "0".repeat(63)), 2),
        (format!("{good}:2 {}\n", "zz".repeat(32)), 2),
        (format!(":3 {}", "01".repeat(32)), 1),
        (format!("{good}:4  {}\n", "01".repeat(32)), 2),
        // A git id: these marks are not Urd's.
        (format!("{good}{good}:5 {}\n", "01".repeat(20)), 3),
    ] {
        match read_marks(bad.as_bytes()) {
            Err(MarksError::Line { line: at, .. }) => assert_eq!(at, line, "{bad}"),
            other => panic!("{bad}: {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_stream_names_the_marks_of_the_first() {
    let first = format!(
        "blob\nmark :1\ndata 3\none\ncommit refs/heads/main\nmark :2\n{PEOPLE}data 1\na\n\
         M 100644 :1 f\n\ndone\n"
    );
    let second = format!(
        "commit refs/heads/main\nmark :3\n{PEOPLE}data 1\nb\nfrom :2\nM 100755 :1 g\n\n\
         reset refs/heads/old\nfrom :2\n\ndone\n"
    );
    let api = memory_api().await;
    let report = import_bytes(&api, first.as_bytes(), import_of().exporting_marks())
        .await
        .unwrap();
    assert_eq!(report.marks.len(), 2);
    let mut file = Vec::new();
    write_marks(&mut file, &report.marks).unwrap();
    let marks = read_marks(&file[..]).unwrap();
    let report = import_bytes(
        &api,
        second.as_bytes(),
        import_of().with_marks(marks).exporting_marks(),
    )
    .await
    .unwrap();
    // The marks of both, the first's given back too.
    assert_eq!(
        report
            .marks
            .iter()
            .map(|(mark, _)| mark.get())
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    let main = ref_at(&api, "main").await.unwrap();
    let old = ref_at(&api, "old").await.unwrap();
    assert_eq!(streams::changeset(&api, main).await.parents, [old]);
    assert_eq!(
        text_files(&api, main).await,
        [
            (
                "f".to_owned(),
                urd_types::changeset::FileKind::Regular,
                "one".to_owned()
            ),
            (
                "g".to_owned(),
                urd_types::changeset::FileKind::Executable,
                "one".to_owned()
            ),
        ]
    );
    // Without the marks, the second stream names a mark never set.
    let alone = memory_api().await;
    let refused = refusal(import_bytes(&alone, second.as_bytes(), import_of()).await);
    assert!(
        matches!(refused.problem, Problem::UnknownMark(_)),
        "{refused}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_later_stream_moves_a_ref_forward_only() {
    let first = format!(
        "blob\nmark :1\ndata 3\none\ncommit refs/heads/main\nmark :2\n{PEOPLE}data 1\na\n\
         M 100644 :1 f\n\ncommit refs/heads/main\nmark :3\n{PEOPLE}data 1\nb\n\
         M 100644 :1 g\n\ndone\n"
    );
    let api = memory_api().await;
    let report = import_bytes(&api, first.as_bytes(), import_of().exporting_marks())
        .await
        .unwrap();
    let head = ref_at(&api, "main").await.unwrap();
    // The branch rewritten at the source: back to its first commit, then on elsewhere.
    for second in [
        "reset refs/heads/main\nfrom :2\n\ndone\n".to_owned(),
        format!(
            "commit refs/heads/main\nmark :4\n{PEOPLE}data 1\nc\nfrom :2\nM 100644 :1 h\n\ndone\n"
        ),
    ] {
        let report = import_bytes(
            &api,
            second.as_bytes(),
            import_of().with_marks(report.marks.clone()),
        )
        .await
        .unwrap();
        assert_eq!(ref_at(&api, "main").await, Some(head), "{second}");
        assert!(
            matches!(
                report.refs[0].outcome,
                urd_import::pipeline::RefOutcome::Refused(
                    urd_import::pipeline::RefRefused::NotForward { .. }
                )
            ),
            "{:?}",
            report.refs
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mark_given_that_names_nothing_held_is_refused_where_it_is_used() {
    let stream = format!("commit refs/heads/main\nmark :3\n{PEOPLE}data 1\nb\nfrom :2\n\ndone\n");
    let api = memory_api().await;
    let marks = vec![(mark(2), Hash::from_bytes([7; 32]))];
    let refused =
        refusal(import_bytes(&api, stream.as_bytes(), import_of().with_marks(marks)).await);
    assert_eq!((refused.line, refused.command), (1, Some("commit")));
    assert!(
        matches!(refused.problem, Problem::NotHeld { .. }),
        "{refused}"
    );
}

/// The changesets the refs and tags of `api` reach.
async fn reached<A: RepoApi>(api: &A) -> usize {
    let mut heads: Vec<_> = api
        .refs(None, 1000)
        .await
        .unwrap()
        .refs
        .into_iter()
        .map(|(_, reference)| reference.head)
        .collect();
    heads.extend(
        api.tags(None, 1000)
            .await
            .unwrap()
            .tags
            .into_iter()
            .map(|(_, tag)| tag.changeset),
    );
    api.history(&heads, &[], 1000)
        .await
        .unwrap()
        .changesets
        .len()
}

/// The stream `git fast-export` writes of `revisions` of `repo`, with the original ids,
/// reading and writing git's marks with `marks`.
fn fast_export(
    scratch: &Scratch,
    repo: &std::path::Path,
    marks: &[String],
    revisions: &[&str],
) -> Vec<u8> {
    let mut args: Vec<String> = [
        "fast-export",
        "--show-original-ids",
        "--reencode=no",
        "--mark-tags",
        "--signed-tags=verbatim",
        "--signed-commits=verbatim",
        "--tag-of-filtered-object=drop",
    ]
    .iter()
    .map(|arg| (*arg).to_owned())
    .collect();
    args.extend(marks.iter().cloned());
    args.extend(revisions.iter().map(|revision| (*revision).to_owned()));
    scratch.ok_in(repo, &args, b"")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_history_split_in_two_streams_gives_the_repository_one_stream_gives() {
    for seed in 0..6 {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let mut seen = Seen::default();
        let (repo, made) = make(&scratch, seed, &mut seen);
        references(&scratch, &repo, &made, seed, &mut seen);
        let half = made[made.len() / 2];
        scratch.ok_in(
            &repo,
            &["update-ref", "refs/heads/half", &half.to_string()],
            b"",
        );
        // The commits a stream of every reference holds: those they reach.
        let commits = support::ids(&scratch.ok_in(&repo, &["rev-list", "--all"], b""));
        let whole = fast_export(&scratch, &repo, &[], &["--all"]);
        let git_marks = scratch.path(&format!("git-marks-{seed}"));
        let first = fast_export(
            &scratch,
            &repo,
            &[format!("--export-marks={}", git_marks.display())],
            &["refs/heads/half"],
        );
        let second = fast_export(
            &scratch,
            &repo,
            &[format!("--import-marks={}", git_marks.display())],
            &["--all"],
        );

        let one = memory_api().await;
        imported(&one, &whole).await;
        let two = memory_api().await;
        let report = import_bytes(&two, &first, import_of().exporting_marks())
            .await
            .unwrap();
        let mut file = Vec::new();
        write_marks(&mut file, &report.marks).unwrap();
        import_bytes(
            &two,
            &second,
            import_of().with_marks(read_marks(&file[..]).unwrap()),
        )
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: {error}"));
        let expected = end_state(&one, &source(), &commits).await;
        let got = end_state(&two, &source(), &commits).await;
        assert!(
            expected.map.iter().all(|(_, at)| at.is_some()),
            "seed {seed}"
        );
        assert_eq!(got, expected, "seed {seed}");
        // Not one changeset more than one stream makes.
        assert_eq!(reached(&two).await, reached(&one).await, "seed {seed}");
    }
}
