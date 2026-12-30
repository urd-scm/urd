//! The tests of urd-env's simulation, in one program, built only with the feature `sim`:
//! each file beside this one is a module of it, declared below. A new test of the
//! simulation goes here too, with its `mod` line.

#[path = "../contract/mod.rs"]
mod contract;

mod sim_contract;
mod sim_dir_sync;
mod sim_disk;
mod sim_harness;
mod sim_identity;
mod sim_lock;
mod sim_metadata;
