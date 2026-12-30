//! What an export holds does not grow with what it writes: a content of the largest size
//! goes out once, without a second copy, and a long history holds, besides its order (an
//! id and a count per changeset), only the changesets whose children are still to come.
//!
//! The largest content a repository holds is 64 MiB (`MAX_PAYLOAD_LEN`): the export reads
//! it whole, as the interface of a repository gives it, and writes it straight to the
//! output.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod imports;
mod support;

use std::io::{self, Write};

use urd_engine::{RefName, RefRules, RepoApi};
use urd_import::export::{Export, export};
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_types::id::ChangesetId;
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::RepoPath;

use imports::memory_api;

/// An output that keeps only how many bytes it was given, and the largest write.
#[derive(Default)]
struct Counted {
    bytes: u64,
    largest: usize,
}

impl Write for Counted {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes += buf.len() as u64;
        self.largest = self.largest.max(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A changeset of `parents` setting `path` to `content`, of `size` bytes, at `seconds`.
fn changeset(
    parents: &[ChangesetId],
    path: &str,
    content: urd_types::id::ContentId,
    size: u64,
    seconds: i64,
) -> (Vec<u8>, ChangesetId) {
    let mut changeset = Changeset::new(
        Person {
            name: "A".to_owned(),
            email: "a@example.com".to_owned(),
        },
        Timestamp {
            millis: seconds * 1000,
            offset_minutes: 0,
        },
    );
    changeset.parents = parents.to_vec();
    changeset.message = format!("at {seconds}\n");
    changeset.file_changes = FileChanges::Inline(
        [(
            RepoPath::new(path).unwrap(),
            FileChange::Change {
                content,
                size,
                kind: FileKind::Regular,
                copy_from: None,
            },
        )]
        .into(),
    );
    let bytes = changeset.to_bytes();
    let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
    (bytes, id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_content_of_the_largest_size_goes_out_once() {
    let api = memory_api().await;
    let size = MAX_PAYLOAD_LEN as usize;
    let big: Vec<u8> = (0..size).map(|i| u8::try_from(i % 251).unwrap()).collect();
    let content = api.put_contents(vec![big]).await.unwrap()[0];
    let (first, first_id) = changeset(&[], "big", content, size as u64, 1);
    // The same content again, at another path: named by its git id, not written again.
    let (second, second_id) = changeset(&[first_id], "again", content, size as u64, 2);
    api.put_changesets(vec![first, second]).await.unwrap();
    api.make_ref(
        &RefName::new("main").unwrap(),
        second_id,
        RefRules::default(),
    )
    .await
    .unwrap();
    let export_ = Export::new().with_ref(RefName::new("main").unwrap());
    let (report, out) = export(&api, &export_, Counted::default(), |_| {})
        .await
        .unwrap();
    assert!(out.bytes > size as u64, "the content is written");
    assert!(out.bytes < 2 * size as u64, "the content is written once");
    assert_eq!(report.held.contents, 1);
}

/// Puts a line of `count` changesets, each changing one of 16 files, and the ref `main` at
/// its end.
async fn line<A: RepoApi>(api: &A, count: usize) {
    let contents = api
        .put_contents(
            (0..16)
                .map(|i| format!("content {i}\n").into_bytes())
                .collect(),
        )
        .await
        .unwrap();
    let mut parent: Option<ChangesetId> = None;
    let mut batch = Vec::new();
    for i in 0..count {
        let (bytes, id) = changeset(
            parent.as_slice(),
            &format!("f{}", i % 16),
            contents[i % 16],
            format!("content {}\n", i % 16).len() as u64,
            i64::try_from(i).unwrap(),
        );
        batch.push(bytes);
        if batch.len() == 1000 {
            api.put_changesets(std::mem::take(&mut batch))
                .await
                .unwrap();
        }
        parent = Some(id);
    }
    if !batch.is_empty() {
        api.put_changesets(batch).await.unwrap();
    }
    api.make_ref(
        &RefName::new("main").unwrap(),
        parent.unwrap(),
        RefRules::default(),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_held_does_not_grow_with_the_history() {
    let mut held = Vec::new();
    for count in [500, 2000] {
        let api = memory_api().await;
        line(&api, count).await;
        let export_ = Export::new().with_ref(RefName::new("main").unwrap());
        let (report, out) = export(&api, &export_, Counted::default(), |_| {})
            .await
            .unwrap();
        assert_eq!(report.commits.exported, count as u64);
        assert_eq!(
            report.held.order, count,
            "the order: one entry per changeset"
        );
        assert_eq!(report.held.contents, 16);
        assert!(out.largest <= 64 << 10, "no write holds the stream");
        held.push(report.held);
    }
    assert_eq!(held[0].waiting, held[1].waiting, "what waits does not grow");
    assert!(held[1].waiting <= 2, "{:?}", held[1]);
}

/// A history of 100,000 changesets, with what the export held: printed. Run in a release
/// build, by hand:
///
/// ```sh
/// cargo test --release -p urd-import --test export_memory -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a measurement, run by hand in release"]
async fn a_history_of_a_hundred_thousand_changesets() {
    let api = memory_api().await;
    line(&api, 100_000).await;
    let export_ = Export::new().with_ref(RefName::new("main").unwrap());
    let start = tokio::time::Instant::now();
    let (report, out) = export(&api, &export_, Counted::default(), |_| {})
        .await
        .unwrap();
    // The peak memory of the process, where the system says it (Linux): the history in
    // memory is most of it.
    #[allow(
        clippy::disallowed_methods,
        reason = "a measurement reads what the system says of the process"
    )]
    let peak = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .map(str::to_owned)
        })
        .unwrap_or_default();
    println!(
        "100,000 changesets: {:.2} s, {} bytes written; held at most {:?}; {peak}",
        start.elapsed().as_secs_f64(),
        out.bytes,
        report.held
    );
    assert_eq!(report.held.order, 100_000);
    assert!(report.held.waiting <= 2);
}
