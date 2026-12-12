//! Streams of `git fast-import` from untrusted bytes, imported into a repository in memory.
//!
//! The import must never panic, and never fail but by refusing the stream (or naming a
//! branch it lacks): whatever it is given, the repository answers. And it must keep the law
//! of a stream given again: once a stream is imported, the same stream imported again into
//! the same repository succeeds, puts no commit whose original id is mapped, and ends with
//! the same refs and tags.
//!
//! The input is the stream itself. Batches of two commits, so that a short stream makes
//! several; at most 64 marks and 4 trees held, so that the limits are met.

#![no_main]

use std::convert::Infallible;
use std::future::{Ready, ready};
use std::io::Cursor;

use libfuzzer_sys::fuzz_target;
use urd_engine::{Engine, RepoApi, SourceName};
use urd_env::RealEnv;
use urd_import::stream::{StreamError, StreamImport, StreamLimits, import_stream};
use urd_meta::MemMeta;
use urd_store::MemObjects;

/// The barrier of a repository in memory.
fn in_memory() -> impl Fn() -> Ready<Result<(), Infallible>> + Clone + Send + Sync + 'static {
    || ready(Ok(()))
}

/// The refs and the tags of `api`, by name.
async fn references<A: RepoApi>(api: &A) -> (Vec<String>, Vec<String>) {
    let refs = api.refs(None, 1000).await.expect("the refs read");
    let tags = api.tags(None, 1000).await.expect("the tags read");
    (
        refs.refs
            .iter()
            .map(|(name, reference)| format!("{name} {}", reference.head))
            .collect(),
        tags.tags
            .iter()
            .map(|(name, tag)| format!("{name} {tag:?}"))
            .collect(),
    )
}

fuzz_target!(|bytes: &[u8]| {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let env = RealEnv::new();
        let (api, _) = Engine::init(env.clone(), MemObjects::new(), MemMeta::new())
            .await
            .expect("a repository in memory");
        let import = StreamImport::new(SourceName::new("fuzz").expect("a name"))
            .with_batch(2)
            .with_limits(StreamLimits {
                marks: 64,
                trees: 4,
                blobs: 16,
            });
        let first = import_stream(
            &env,
            Cursor::new(bytes.to_vec()),
            &api,
            in_memory(),
            import.clone(),
        )
        .await;
        match first {
            Ok(_) => {}
            Err(StreamError::Refused(_)) => return,
            Err(other) => panic!("not a refusal: {other}"),
        }
        let before = references(&api).await;
        let again = import_stream(&env, Cursor::new(bytes.to_vec()), &api, in_memory(), import)
            .await
            .unwrap_or_else(|error| panic!("the stream again: {error}"));
        assert_eq!(
            again.commits.imported + again.commits.skipped,
            again.commits.read,
            "every commit put or mapped already"
        );
        assert_eq!(again.commits.skipped, again.commits.mapped);
        assert_eq!(references(&api).await, before, "the refs and tags again");
    });
});
