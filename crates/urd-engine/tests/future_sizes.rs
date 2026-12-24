//! The futures of the calls that make changesets known, or that name a changeset, stay
//! small: each is held by every frame of the stack that polls a command's future, in a
//! build for tests several times over, and one that grows can overflow a thread's stack,
//! first where frames are larger, as on Windows.
//!
//! The bounds are the sizes measured when they were set, and an eighth more (256 bytes more
//! for a small one), rounded up to 256 bytes. A future over its bound is made smaller by
//! boxing the large future inside it that grew, not by raising the bound.

use std::future::Future;

use urd_engine::{Engine, RepoApi};
use urd_env::sim::SimEnv;
use urd_local::Local;
use urd_meta::LocalMeta;

/// The engine of a command over a repository on disk.
type Repo = Engine<SimEnv, Local<SimEnv>, LocalMeta<SimEnv>>;

/// The size of the future a function of two arguments gives: the function is not called.
fn size2<A, B, F: Future>(_: impl FnOnce(A, B) -> F) -> usize {
    size_of::<F>()
}

/// The size of the future a function of three arguments gives: the function is not called.
fn size3<A, B, C, F: Future>(_: impl FnOnce(A, B, C) -> F) -> usize {
    size_of::<F>()
}

/// The size of the future a function of four arguments gives: the function is not called.
fn size4<A, B, C, D, F: Future>(_: impl FnOnce(A, B, C, D) -> F) -> usize {
    size_of::<F>()
}

#[test]
fn the_futures_of_the_calls_that_make_or_name_changesets_stay_small() {
    let create = size4(<Repo as RepoApi>::create_changesets);
    let workspace = size3(<Repo as RepoApi>::make_workspace);
    for (name, size, bound) in [
        ("create_changesets", create, 512),
        (
            "put_changesets",
            size2(<Repo as RepoApi>::put_changesets),
            512,
        ),
        ("map_ids", size3(<Repo as RepoApi>::map_ids), 1_536),
        ("make_ref", size4(<Repo as RepoApi>::make_ref), 1_536),
        ("move_ref", size4(<Repo as RepoApi>::move_ref), 2_304),
        ("make_tag", size3(<Repo as RepoApi>::make_tag), 1_792),
        ("make_workspace", workspace, 1_792),
    ] {
        assert!(
            size <= bound,
            "the future of {name} has {size} bytes, over its bound of {bound}"
        );
    }
}
