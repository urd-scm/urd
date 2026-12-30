//! The integration tests of urd-types, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

mod agent;
mod build_speed;
mod cbor;
mod cbor_props;
mod changeset;
mod conflict;
mod decode_speed;
mod fetch;
mod file_change_list;
mod frame;
mod frame_props;
mod frame_zstd;
mod hash;
mod id;
mod id_prefix;
mod large_maps;
mod node_refusals;
mod object;
mod object_props;
mod patch_id;
mod path;
mod path_props;
mod read_speed;
mod seek;
mod shard;
mod tree;
mod tree_diff;
mod tree_shard;
mod tree_update;
