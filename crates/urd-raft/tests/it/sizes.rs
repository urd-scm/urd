//! The futures a group hands its callers stay small: a caller that awaits one inline, as a
//! repository's every read and close does, carries it in its own future.

use std::mem::size_of_val;
use std::path::PathBuf;

use urd_meta::{KeyRange, MetaBackend, Txn};
use urd_raft::{GroupOptions, RaftMeta};

use crate::support::in_sim;

/// The most bytes of each future of a group.
const MOST: usize = 1024;

#[test]
fn the_futures_of_a_group_are_small() {
    let sizes = in_sim(1, |env| async move {
        let dir = PathBuf::from("/data");
        let group = RaftMeta::open(env, &dir, GroupOptions::new(1))
            .await
            .map_err(|error| error.to_string())?;
        let sizes = [
            (
                "txn",
                size_of_val(&group.txn(Txn::new(Vec::new(), Vec::new()))),
            ),
            ("get", size_of_val(&group.get(b"key"))),
            ("get_many", size_of_val(&group.get_many(Vec::new()))),
            ("scan", size_of_val(&group.scan(KeyRange::all(), 1))),
            ("barrier", size_of_val(&group.barrier())),
            ("close", size_of_val(&group.close())),
        ];
        group.close().await.map_err(|error| error.to_string())?;
        Ok(sizes)
    })
    .unwrap();
    for (name, size) in sizes {
        assert!(
            size <= MOST,
            "the future of {name} holds {size} bytes: {sizes:?}"
        );
    }
}
