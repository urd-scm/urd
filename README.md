# Urd

An open-source, self-contained version control system in Rust, built for repositories where
most of the code is written by AI agents: tens of thousands of merges a day, thousands of
parallel workspaces, millions of checkouts.

The command is `urd`, the daemon is `urdd`.

> **Status: early development.** The storage layers and the data model are built and tested.
> The local command line is being built on top of them. Nothing is ready for real work yet,
> and every format may still change.

## In one paragraph

Clients are always online and the server does the heavy lifting. A **changeset** stores only
the files that changed; trees, history, blame and the commit graph are **derived data**. Commits,
rebases and merges happen on the server and cost O(size of the change). Workspaces are
**virtual filesystems** that mount in about a second and report status in milliseconds. Objects
travel through tiered caches with a **want-only** protocol, so every response is cacheable. And
it all ships as two static binaries, with **no external database, object store or identity
provider**. It runs as a local repository, a three-node team cluster, or a multi-region fleet.

## How it differs from git

Urd has its own data model. It does not read or write git repositories in place: history
comes in through an import and leaves through an export.

| | git | Urd |
|---|---|---|
| What a commit holds | a snapshot: the id of a whole tree | a **changeset**: the files that changed from its first parent. The tree is computed from it and kept as derived data |
| Ids | SHA-1 (or SHA-256) of each object | BLAKE3 of a canonical encoding: one object has exactly one sequence of bytes |
| A large directory | one tree object, written again whole when an entry changes | split into shards by content: a change rewrites a few small nodes, and two versions share the rest |
| Renames and copies | guessed from similarity when a diff is shown | recorded in the changeset by whoever made the change |
| Questions on history | answered by walking commits | each changeset has a stored record with its generation and skip pointers: ancestry and merge bases read a handful of records, whatever the length of the history |
| Where the work happens | on the client; the server stores and transfers | on the server: it rebases and merges, and clients fetch only the objects they ask for |
| The working copy | a full checkout | a full checkout in a local repository; a virtual filesystem against a server |
| The staging area | `git add`, then commit | none: a commit records what `status` shows |
| A change across rebases | no identity of its own | a `change_id` that stays the same when the changeset is rewritten |
| Who wrote it | an author and a committer | the same, plus a `provenance` field for what a tool or an agent did |
| Output for programs | differs by command | every command takes `--json` and prints exactly one JSON document, with stable failure codes and exit codes; no command ever prompts |

Some of this is built and some is only designed: see [Crates](#crates) for what exists.

### Coming from git, and going back

A git history is imported commit by commit into changesets, and the import is checked, not
trusted: for every changeset, git's id of the tree is computed again from what Urd stored
and compared with the original. Export writes a stream that `git fast-import` reads, and aims
at the same commit ids for history that came from git. Neither is built yet.

## Usage

The first commands are for a local repository. **They are being built and none is on the
main branch yet**; names and options may still change.

```console
$ urd init                      # make a repository here (a directory .urd)
$ urd status                    # what changed since the last commit
$ urd commit -m "Fix the parser"
$ urd log                       # history, newest first
$ urd show @                    # a changeset: its message and its patch
$ urd diff                      # what a commit would record, as a patch `git apply` reads
$ urd cat @~1:src/main.rs       # a file as it was one changeset ago
$ urd ls @:src                  # a directory as it was
```

- **Revisions**: `@` is the changeset the working copy is at; a changeset is also named by
  the first digits of its id; `~N` goes `N` first parents back; `revision:path` names a
  file or a directory in it.
- **For programs**: `--json` on any command gives one JSON document, whether the command
  succeeds or fails, and its first key names its schema:

  ```json
  {"schema":"urd.version.v1","version":"0.0.0"}
  ```

  Exit codes: 0 done, 1 failed, 2 a conflict to resolve, 3 refused by a rule of the
  repository, 4 worth trying again as it is.
- **Identity** is never guessed from the system. Set it once, in
  `~/.config/urd/config.toml` (`%APPDATA%\urd\config.toml` on Windows):

  ```toml
  [user]
  name = "Ada Lovelace"
  email = "ada@example.com"
  ```

- **Ignored files** are listed in `.urdignore` files, with the syntax of `.gitignore`.

Later: `urd import git` and `urd export`, then the server, `urdd`, and workspaces that are
mounted instead of copied.

## Architecture

A repository is two stores and one library in front of them:

```
        urd (command line)            urdd (server, not started)
                 \                       /
              the interface to a repository          urd-engine
        contents, workspaces, changesets, queries
           /              |                \
   derived data      working copy      import, export
    urd-derive          urd-wc            urd-git
           \              |
   a store of objects        a store of metadata
   immutable, named by hash   small, transactional, compare-and-set
   urd-store, urd-segstore    urd-meta
                 \            /
            the environment: disk, clock, tasks        urd-env
            real, or simulated with crashes and faults
```

- **Objects never change.** Contents, changesets and tree nodes are named by their hash and
  written once. Everything that moves (the head of a workspace) is a small value in the
  metadata store, changed by a transaction that states the version it expects.
- **Derived data is a cache with rules.** The tree of a changeset and its record in the
  commit graph are computed from the changeset and its parents, written once, and can
  always be computed again.
- **Every caller goes through one interface**, whether the repository is a local directory
  or, later, a server across a network. It takes and gives plain values, never a handle on
  a store.
- **No code touches the disk, the clock or a thread directly.** It asks the environment,
  which is either the real system or a simulation driven by a seed. In the simulation the
  disk loses power at any write, returns errors, and tears what was not synced; the same
  seed replays the same run.

### Crates

| Crate | What it is | State |
|---|---|---|
| `urd-types` | ids, the canonical encoding, paths, changesets, trees, sharded directories and change lists, and the comparison of two trees | built |
| `urd-env` | the environment: files, locks, clock, tasks; the real one and the simulated one | built |
| `urd-text` | line diffs, three-way merges with conflict markers, unified diffs | built |
| `urd-graph` | the commit graph: generations, skip pointers, ancestry, merge bases, ranges | built |
| `urd-segstore` | objects in append-only segment files, with group commit and recovery after a crash | built |
| `urd-meta` | the metadata store: conditional transactions, in memory and on disk | built |
| `urd-store` | the interface of a store of objects, a store in memory, and the tests every store must pass | built |
| `urd-derive` | derived data: the tree of a changeset, its record in the graph | built |
| `urd-local` | the directory of a local repository: its layout, its lock, its stores | built |
| `urd-wc` | the working copy: the scan, the cache of file states, status, ignore files | built |
| `urd-cli` | the `urd` command: arguments, output, failures, configuration | built |
| `urd-engine` | the interface to a repository, and the engine behind it | in progress |
| `urd-git` | git's objects read and written byte for byte, for import and export | in progress |
| `urd-fuse` | the FUSE protocol over `/dev/fuse` on Linux: the kernel's structures, mounting without privileges, a session of worker threads, replies and notifications | built |
| `urd-nfs` | NFS version 3 and MOUNT over ONC RPC on the loopback: a server of a workspace's core for the system's NFS client, file handles that outlive the server, mounting and unmounting | built |

"In progress" means not on the main branch yet.

## How it is tested

- **By property**: a decoder gives back what was encoded and refuses everything else; a
  tree updated in place equals the tree built from nothing; a query on the stored graph
  answers as a plain walk does.
- **By simulation**: each store runs under a seeded adversary that cuts the power, fails
  reads, writes and syncs, and restarts. After every restart the rules of the store are
  checked from outside.
- **Against deliberate bugs**: each rule that matters is broken on purpose, behind a
  feature for tests, to show that the tests notice.
- **Against git itself**, where a format is shared: the patches `urd-text` writes are
  applied by `git apply`.
- **Fuzzing** of every decoder.

## Building

```console
$ cargo build --workspace
$ cargo test --workspace --all-features
```

Rust 1.99 or newer. Linux, macOS and Windows are all tested.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion
in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.
