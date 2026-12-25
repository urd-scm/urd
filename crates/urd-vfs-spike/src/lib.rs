//! A throwaway comparison of three ways to serve a read-only virtual working copy over FUSE:
//! `fuser`, `fuse-backend-rs`, and a thin layer over `/dev/fuse`. One core answers every
//! request ([`core::SpikeFs`]) behind a request-shaped trait ([`api::RequestFs`]); each layer
//! is a program of its own in `src/bin`, driven by `spike-bench`.

pub mod api;
pub mod control;
pub mod core;
pub mod synth;
pub mod tree;
pub mod urd;
