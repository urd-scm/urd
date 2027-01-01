# Urd

An open-source, self-contained version control system in Rust, built for repositories where
most of the code is written by AI agents: tens of thousands of merges a day, thousands of
parallel workspaces, millions of checkouts.

The command is `urd`, the server is `urdd`.

> **Status: early development.** Urd runs its own history today, but it is not ready for
> anyone's real work yet, and every format may still change. See
> [What works today](#what-works-today).

## In one paragraph

Clients are always online and the server does the heavy lifting. A **changeset** stores only
the files that changed; trees, history, blame and the commit graph are **derived data**. Commits,
rebases and merges happen on the server and cost O(size of the change). Workspaces are
**virtual filesystems** that mount in a fraction of a second and report status in
milliseconds. Objects travel through tiered caches with a **want-only** protocol, so every
response is cacheable. And it all ships as static binaries, with **no external database,
object store or identity provider**. It is designed to run as a local repository, a
three-node team cluster, or a multi-region fleet.

## What works today

- **A local repository.** `init`, `status`, `commit`, `log`, `show`, `diff`, `cat`, `ls`,
  refs and tags, in a working copy of ordinary files.
- **Git in and out.** `urd import git` turns every commit into a changeset and checks it
  against git's own tree id before recording it. `urd export git` writes a git repository
  back, with every commit, tree, blob and tag at the id it had. Both are checked on the whole
  history of git itself.
- **A server, `urdd`.** Repositories served over Connect, gRPC and gRPC-Web, with TLS,
  signed tokens narrowed by repository and by right (read, write, admin), revocation, limits
  and logs. `urd publish` sends a local repository to it; `urd clone` makes a working copy
  of one.
- **Workspaces on the server.** Each clone works in a workspace of its own, which another
  machine or agent can open and carry on. A workspace keeps a log of every move of its head,
  so `undo` and `restore` work across machines. Shared refs such as `main` only move forward.
- **Regions.** Folders that only named people read and write. Their contents are stored
  apart, every call is checked, and a working copy leaves out the folders its user can't read.
- **A daemon per machine, `urd node`.** One object cache for every working copy and agent on
  the machine. Identical fetches in flight are joined, and the server pushes ref changes to it.
- **Virtual working copies, on Linux.** The daemon mounts a working copy through FUSE, or
  through NFS version 3 on the loopback, and fetches each file when it is first read. Build
  output can be redirected to ordinary local folders. On a repository of 80,000 files in
  5,000 folders, with a warm daemon:

  | | virtual working copy | ordinary files | git |
  |---|---|---|---|
  | new working copy | 252 ms | 25.7 s | 8.0 s (`git worktree add`) |
  | status, 100 files changed | 3.3 ms | 193 ms | 157 ms |
  | commit of 100 files | 112 ms | 345 ms | 141 ms |
  | sync, 100 changesets behind | 25.6 ms | 3.4 s | 625 ms (`git pull`) |

- **Landing.** `urd land` puts a workspace's changesets on a shared ref such as `main`, on the
  server. Work that landed meanwhile is rebased onto, and files both sides changed are merged
  there, with the same resolver as below; what can't be merged cleanly is refused with the
  list of conflicts. Lands on one ref are taken in rounds, so many agents land at once: several
  hundred lands a second on a shared CI runner. A ref can require approvals, a CI result for
  the exact tree that lands, or one changeset per land (`--squash`).
- **Conflicts resolved without a model, where possible.** Before a conflict reaches a person
  or an agent, a merge re-aligns both sides, applies the rules a repository declares for its
  files (keep both sides of a list, regenerate a lock file, reformat), and reuses resolutions
  already made. `urd-syntax` merges source files by their syntax trees, for 66 languages.
- **For programs.** Every command answers with one JSON document under `--json`, with stable
  failure codes and exit codes, and never prompts.

**Not built yet:** several servers as one cluster (under way), history queries at scale
(`blame`, `log --follow`), and virtual working copies on macOS and Windows, where ordinary
working copies work today.

## How it differs from git

Urd has its own data model. It does not read or write git repositories in place: history
comes in through an import and leaves through an export.

| | git | Urd |
|---|---|---|
| What a commit holds | a snapshot: the id of a whole tree | a **changeset**: the files that changed from its first parent. The tree is computed from it and kept as derived data |
| Ids | SHA-1 (or SHA-256) of each object | BLAKE3 of a canonical encoding: one object has exactly one sequence of bytes |
| A large directory | one tree object, written again whole when an entry changes | split into small pieces by content: a change rewrites a few of them, and two versions share the rest |
| Renames and copies | guessed from similarity when a diff is shown | recorded in the changeset by whoever made the change |
| Questions on history | answered by walking commits | each changeset has a stored record with its generation and skip pointers: ancestry and merge bases read a handful of records, whatever the length of the history |
| Where the work happens | on the client; the server stores and transfers | on the server: it rebases and merges, and clients fetch only the objects they ask for |
| The working copy | a full checkout | a virtual filesystem that fetches files as they are read, or a full checkout |
| The staging area | `git add`, then commit | none: a commit records what `status` shows |
| A change across rebases | no identity of its own | a `change_id` that stays the same when the changeset is rewritten |
| Who wrote it | an author and a committer | the same, plus a `provenance` field for what a tool or an agent did |
| Who may read what | the whole repository, or none of it | regions: folders only named people read and write, in one repository |
| Output for programs | differs by command | every command takes `--json` and prints exactly one JSON document, with stable failure codes and exit codes; no command ever prompts |

Some of this is built and some is only designed: see [What works today](#what-works-today).

## Usage

### A local repository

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
  the first digits of its id, a ref or a tag; `~N` goes `N` first parents back;
  `revision:path` names a file or a directory in it; `git#1a2b3c4` is the changeset a git
  commit became. `urd help revisions` has the rest.
- **Ignored files** are listed in `.urdignore` files, with the syntax of `.gitignore`. A
  repository made in a git checkout follows git's ignore rules too, read from git's own
  files at every status, so they never drift.

### Git in and out

```console
$ urd import git ../project               # every branch and tag, each commit checked
$ urd export git ../copy.git              # a git repository, every id as it was
```

An import stopped anywhere, by a signal, a crash or a power cut, goes on from where it
stopped when run again, and run later, imports what is new. `urd import stream` reads a
`git fast-import` stream from any system, and `urd export` writes one.

### A server

```console
$ urdd init data                          # a data folder: configuration, key, repositories
$ urdd repo create demo --dir data
$ urdd serve data &                       # on 127.0.0.1:7700; TLS in data/urdd.toml
$ urdd token mint --dir data --user ada --repo demo --op write --ttl 30d \
    | urd login http://127.0.0.1:7700/demo     # the token is read on standard input

$ urd remote add origin http://127.0.0.1:7700/demo
$ urd publish                             # send this repository, check it there

$ urd node &                              # the machine's daemon, for virtual working copies
$ urd clone http://127.0.0.1:7700/demo work   # a virtual working copy (Linux)
$ urd clone --materialized http://127.0.0.1:7700/demo work2   # ordinary files, any system
```

In a working copy of a server's repository:

```console
$ urd sync                      # move to the head of the workspace, merging local changes
$ urd ws list                   # the workspaces, each with its owner and its head
$ urd switch other-workspace    # follow another workspace, files and all
$ urd undo                      # put the workspace back before its last move
$ urd promote main @            # move a ref forward to a changeset that descends from it
$ urd redirect add target       # a build's output on the local disk, outside the mount
$ urd region set payments --folder services/payments --write ada,bob
$ urd attest @                  # approve the change of a changeset: a clean rebase keeps it
$ urd attestations @            # who vouches for its change and its tree
$ urd attach plan.md            # a plan beside the workspace, outside every tree
$ urd attach notes.md --kind notes --change @   # tied to a change through amends and rebases
$ urd attachments --change @    # the attachments of a change; `urd show` lists them too
```

### Merges

A repository declares rules for its files in `.urdattributes`, one pattern and one rule a
line:

```text
# a conflict takes both sides' lines
CHANGELOG.md   union
# a lock file with a conflict is made again
Cargo.lock     regenerate cargo generate-lockfile
# the formatter of Rust files
*.rs           format rustfmt --edition 2024
```

A command in this file runs only on a client, and only if its user allows that exact command
in `merge.commands` of their own configuration. A server never runs one.

### For programs

`--json` on any command gives one JSON document, whether the command succeeds or fails, and
its first key names its schema:

```json
{"schema":"urd.version.v1","version":"0.0.0"}
```

Exit codes: 0 done, 1 failed, 2 a conflict to resolve, 3 refused by a rule of the repository,
4 worth trying again as it is. `urd help --json` describes every command as data.

### Identity

Identity is never guessed from the system. Set it once, in `~/.config/urd/config.toml`
(`%APPDATA%\urd\config.toml` on Windows):

```toml
[user]
name = "Ada Lovelace"
email = "ada@example.com"
```

## Architecture

### How the pieces run

```mermaid
flowchart LR
    git[("a git repository")]
    subgraph machine["A developer's or an agent's machine"]
        cli["<b>urd</b><br/>command line,<br/>for people and programs"]
        local[("local repository<br/>.urd")]
        node["<b>urd node</b><br/>the machine's daemon:<br/>one object cache"]
        vwc["virtual working copy<br/>FUSE or NFS mount"]
        helper["<b>urd-privhelper</b><br/>root, optional:<br/>mounts, fast reads"]
    end
    subgraph server["A server"]
        urdd["<b>urdd</b><br/>repositories, workspaces,<br/>tokens, regions"]
        data[("objects and metadata<br/>on its own disk")]
    end
    forge["<b>forge</b><br/>web interface"]

    git <-->|"import, export"| cli
    cli --- local
    cli --> node
    node --> vwc
    helper -.-> vwc
    cli <-->|"Connect, gRPC"| urdd
    node <-->|"Connect, gRPC"| urdd
    urdd --- data
    forge -->|"Connect"| urdd
```

- **Locally**, `urd` works on a repository in `.urd`, next to a working copy of ordinary
  files.
- **Against a server**, `urd` and the machine's daemon talk to `urdd`. The daemon keeps one
  cache of objects for every working copy on the machine and serves the virtual ones. The
  privileged helper, a small root service, makes the mounts a user can't make alone and
  lets the kernel read large files straight from the disk; without it, everything still
  works, a little slower.
- [Cubikel](https://github.com/urd-vcs/cubikel), the forge: a web interface to browse repositories, is
  a separate project that uses only the server's public interface.

### Inside: the crates, in layers

Each layer uses only the layers below it.

```mermaid
flowchart TB
    subgraph programs["Programs"]
        direction TB
        p1["<b>urd-cli</b><br/>urd"]
        p2["<b>urdd</b><br/>the server"]
        p3["<b>urd-node</b><br/>urd node"]
        p4["<b>urd-privhelper</b><br/>root helper"]
    end
    subgraph network["Over the network"]
        direction TB
        n1["<b>urd-rpc</b> · <b>urd-proto</b><br/>Connect, gRPC,<br/>gRPC-Web"]
        n2["<b>urd-auth</b><br/>signed tokens"]
    end
    subgraph copies["Working copies"]
        direction TB
        w1["<b>urd-wc</b><br/>ordinary files,<br/>status"]
        w2["<b>urd-vfs</b><br/>virtual: inodes,<br/>overlay, journal"]
        w3["<b>urd-fuse</b><br/>Linux"]
        w4["<b>urd-nfs</b><br/>NFS on the loopback"]
    end
    subgraph repo["The one interface to a repository"]
        direction TB
        r1["<b>urd-engine</b><br/>contents, workspaces,<br/>changesets, refs"]
        r2["<b>urd-view</b><br/>revisions, history,<br/>diffs"]
        r3["<b>urd-import</b><br/>histories in and out"]
    end
    subgraph computed["Computed from the history"]
        direction TB
        c1["<b>urd-derive</b><br/>trees, graph records,<br/>git ids"]
        c2["<b>urd-graph</b><br/>ancestry,<br/>merge bases"]
        c3["<b>urd-text</b> · <b>urd-syntax</b><br/>diffs, merges by line<br/>and by syntax tree"]
        c4["<b>urd-git</b><br/>git's objects,<br/>byte for byte"]
    end
    subgraph storage["Storage"]
        direction TB
        s1["<b>urd-store</b> · <b>urd-segstore</b><br/>immutable objects,<br/>named by hash"]
        s2["<b>urd-meta</b><br/>small state, conditional<br/>transactions"]
        s3["<b>urd-local</b><br/>a repository<br/>in one folder"]
    end
    subgraph base["Foundations"]
        direction TB
        b1["<b>urd-env</b><br/>disk, clock, network, tasks:<br/>real or simulated"]
        b2["<b>urd-types</b><br/>ids, canonical encoding,<br/>changesets, trees"]
    end

    programs --> network --> copies --> repo --> computed --> storage --> base
```

- **Objects never change.** Contents, changesets and tree nodes are named by their hash and
  written once. Everything that moves (the head of a workspace, a ref) is a small value in
  the metadata store, changed by a transaction that states the version it expects.
- **Derived data is a cache with rules.** The tree of a changeset and its record in the
  commit graph are computed from the changeset and its parents, written once, and can
  always be computed again.
- **Every caller goes through one interface**, whether the repository is a local directory
  or a server across the network. It takes and gives plain values, never a handle on a
  store.
- **No code touches the disk, the clock or a thread directly.** It asks the environment,
  which is either the real system or a simulation driven by a seed. In the simulation the
  disk loses power at any write, returns errors, and tears what was not synced; the same
  seed replays the same run.

### Crates

| Crate | What it is |
|---|---|
| **Programs** | |
| `urd-cli` | the `urd` command: arguments, answers for people and for programs, failures and exit codes |
| `urdd` | the server: every repository of a data folder, with its limits, its logs and a clean stop |
| `urd-node` | the daemon of a machine: one cache of objects, fetches in flight joined, refs pushed by the server, virtual working copies mounted |
| `urd-privhelper` | a small root service that mounts, binds and registers files for fast reads for the user who asks, with fixed verbs and checks; and its client |
| **Over the network** | |
| `urd-rpc` | a server for any repository's interface, and a client that is one |
| `urd-proto` | the protobuf definitions of that interface, and the code generated from them |
| `urd-auth` | tokens signed by a server's key, narrowed by their holders, checked on each call |
| `urd-ca` | the cluster's own authority: the certificates of servers that run together, one-time tokens to join, and links of TLS checked on both sides |
| **Working copies** | |
| `urd-wc` | a working copy of ordinary files: which differ from a base tree, with a stat cache that never trusts what it can't vouch for |
| `urd-vfs` | the portable core of a virtual working copy: inodes over a base tree, an overlay of changed files, a journal and a status |
| `urd-fuse` | the FUSE protocol over `/dev/fuse` on Linux: the kernel's structures, mounting, worker threads, replies and notifications |
| `urd-nfs` | NFS version 3 and MOUNT over ONC RPC on the loopback, for the system's NFS client |
| **The interface to a repository** | |
| `urd-engine` | the one door to a repository: contents, workspaces, changesets and refs, checked and stored |
| `urd-view` | readable views through that door: revisions resolved, changesets decoded, history by path, diffs |
| `urd-import` | histories from other systems: git read through git itself, fast-import streams, and the export back |
| **Computed from the history** | |
| `urd-derive` | values derived once and stored: the tree, the graph record and git's tree id of each changeset |
| `urd-graph` | the graph of changesets: ancestry, merge bases and ranges of history |
| `urd-text` | text as lines: diffs, three-way merges, conflict markers, and the steps that resolve conflicts without asking |
| `urd-syntax` | three-way merges of source files by their syntax trees, for 66 languages |
| `urd-git` | git's objects to the byte: ids, commits, trees and tags read and written, and packs |
| **Storage** | |
| `urd-store` | what Urd asks of a store of objects: the trait, a store in memory, and the tests every store must pass |
| `urd-segstore` | the local store of objects: append-only segment files, with group commit and recovery after a crash |
| `urd-meta` | the small mutable state of a repository: an ordered map changed only by conditional transactions |
| `urd-local` | a repository's stores in one directory: its layout, its format mark, its lock |
| **Foundations** | |
| `urd-env` | the one door to the outside world: time, randomness, the network and the disk, real or simulated |
| `urd-types` | ids, the canonical encoding, paths, changesets, trees and their pieces |
| **Tools** | |
| `urd-bench` | the same repositories made for Urd and for git, and the same commands timed on both |

## How it is tested

- **By property**: a decoder gives back what was encoded and refuses everything else; a
  tree updated in place equals the tree built from nothing; a query on the stored graph
  answers as a plain walk does.
- **By simulation**: each store runs under a seeded adversary that cuts the power, fails
  reads, writes and syncs, and restarts. After every restart the rules of the store are
  checked from outside.
- **Against a model**: a virtual working copy, mounted for real, is compared step by step
  with a model filesystem doing the same operations.
- **Against git itself**: the whole history of git is imported, checked commit by commit,
  and exported back to the same ids; the patches `urd-text` writes are applied by
  `git apply`.
- **Against deliberate bugs**: each rule that matters is broken on purpose, behind a feature
  for tests, to show that the tests notice; mutation testing checks the same across the code.
- **Fuzzing** of every decoder and parser, and **crash trials** of the working copy under
  a seeded adversary, with many seeds.
- **Against time budgets**: the main commands are timed against git on the same
  repositories, each held to a budget.

## Building

```console
$ cargo build --workspace
$ cargo test --workspace --all-features
```

Rust 1.99 or newer, and a C compiler for the tree-sitter grammars. Linux, macOS and Windows
are all tested; virtual working copies need Linux for now.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion
in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.
