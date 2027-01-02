//! The integration tests of urdd, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

#[path = "../common/mod.rs"]
mod common;
// The generators, the comparison of answers and the runs of the store's own tests: the
// metadata a cluster serves must agree with the store in memory as a plain store does.
#[path = "../../../urd-meta/tests/it/support/mod.rs"]
mod support;

mod accounts;
mod amend_speed;
mod attach_speed;
mod attest_speed;
mod auth;
mod bubbles;
mod catalog;
mod cluster;
mod cluster_process;
mod cluster_speed;
mod connections;
mod dates;
mod directory;
mod durable;
mod folder;
mod generated;
mod groups;
mod ids;
mod land_load;
mod lifecycle;
mod lifecycle_speed;
mod lifecycle_trials;
mod limits;
mod live_rights;
mod live_rights_speed;
mod login;
mod login_speed;
mod making_speed;
mod meta;
mod meta_process;
mod meta_speed;
mod mint_speed;
mod minting;
mod process;
mod public;
mod regions;
mod registry_speed;
mod serve;
mod shared_registry;
mod speed;
mod ssh_keygen;
mod stop;
mod stop_frees;
mod sync_speed;
mod syntax;
mod tls;
mod upgrade;
mod users;
