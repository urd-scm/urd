# Urd

An open-source, self-contained version control system in Rust, built for repositories where
most of the code is written by AI agents: tens of thousands of merges a day, thousands of
parallel workspaces, millions of checkouts.

> **Status: early development.** Nothing is usable yet.

## The name

In Norse mythology, **Urðr** (Urd) is the Norn of the past: her name means "what has
become". With her sisters she waters the world tree from her well so that it never rots,
and the Norns carve the fates of men into wood. A keeper of history who tends a tree.

The command is `urd`, the daemon is `urdd`.

## In one paragraph

Clients are always online and the server does the heavy lifting. A **changeset** stores only
the files that changed; trees, history, blame and the commit graph are **derived data**. Commits,
rebases and merges happen on the server and cost O(size of the change). Workspaces are
**virtual filesystems** that mount in about a second and report status in milliseconds. Objects
travel through tiered caches with a **want-only** protocol, so every response is cacheable. And
it all ships as two static binaries, with **no external database, object store or identity
provider**. It runs as a local repository, a three-node team cluster, or a multi-region fleet.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion
in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.
