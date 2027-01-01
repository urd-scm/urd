# Fuzzing

Coverage-guided fuzz targets for the decoders of `urd-types`, its update and its comparison
of stored trees, the tree that `urd-derive` makes of changes, the three-way merge and the
unified diffs of `urd-text`, and the merge by syntax trees of `urd-syntax`, run with
[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) and libFuzzer.
Each target checks properties, not only that nothing panics: the comment at the top of each
file in `fuzz_targets/` says which.

`conflict_decode` fuzzes the decoder of conflicts, the objects that keep what the sides of
a merge hold at a path where they disagree: a conflict it takes follows their rules and is
in canonical form, and it refuses more bytes than a conflict takes before reading them.

The targets named `git_*` fuzz the readers of `urd-git`: a commit, a tag and a tree, each
as the bytes `git cat-file` prints, the line of a person, and the stream of
`git fast-import` (`git_stream`, which also writes back what it reads). `import_stream`
imports a stream into a repository of `urd-import` in memory: it refuses a stream or takes
it, never anything else, and the same stream given again changes nothing.

`fuse_request` fuzzes the parser of the requests the FUSE kernel writes to `/dev/fuse`, in
`urd-fuse` (Linux only): a request it takes hands over only what lies inside its bytes, and
one it refuses keeps its header.

`nfs_request` fuzzes the parser of the calls of ONC RPC to NFS version 3 and MOUNT version 3
that a client sends over TCP, in `urd-nfs`: a call it takes hands over only what lies inside
its record, within the bounds of the protocol, and one it refuses answers a reply with its
xid.

`privhelper_request` fuzzes the parser of the requests the privileged helper takes from
its callers, as root, in `urd-privhelper` (and of its responses): a body it takes is
exactly one message, encodes back to its bytes, and carries only paths the helper takes.
Its seeds are message bodies, without the 4 bytes of a frame's length.

`syntax_request` and `syntax_answer` fuzz the frames between a pool of syntax workers and
its workers, in `urd-syntax`: the requests a worker reads, and the answers and the hello
the pool reads of a worker that a crafted file may have taken over. A body either side
takes is exactly one frame, within its bounds, and encodes back to its bytes. Their seeds
are bodies too.

`ssh_signature` fuzzes the reader of SSH keys and signatures in `urd-auth`, which a server
runs on what anyone who signs in sends: the blob of a signature, its armored text, and the
line of a public key. What it takes has one form, and reads back to itself once written
again; a check refuses a namespace not the signature's. Its seeds are the vectors of the
tests of `urd-auth`, as blobs, armored and as lines.

`cluster_parse` fuzzes what a node of a cluster reads from others, in `urd-ca`: the text of
a join token and the public key of the node that joins, which the authority's node reads
from anyone who joins; the list of revoked certificates; and the names of a certificate a
handshake presents, once webpki has read it. A token it takes writes back to the text it
read; a serial, a node and roles read back to themselves. Its seeds are a token, a list
and a node's certificate.

This directory is a cargo workspace of its own, because it builds only with a nightly
toolchain. The CI job in `.github/workflows/fuzz.yml` pins the nightly it uses.

## Run a target

```sh
rustup toolchain install nightly --profile minimal
cargo install cargo-fuzz --locked

# From the root of the repository.
cargo +nightly fuzz list
mkdir -p fuzz/corpus/cbor_decode
cargo +nightly fuzz run cbor_decode fuzz/corpus/cbor_decode fuzz/seeds/cbor_decode -- -max_total_time=300
```

The first directory receives the inputs the fuzzer finds; the seeds are only read. Neither
the corpus nor the failing inputs are committed.

## Reproduce a failure

A failing input is saved in `fuzz/artifacts/<target>/`. Run it alone, then shrink it:

```sh
cargo +nightly fuzz run cbor_decode fuzz/artifacts/cbor_decode/crash-<hash>
cargo +nightly fuzz tmin cbor_decode fuzz/artifacts/cbor_decode/crash-<hash>
```

Then turn the shrunk input into a regression test in the `tests/` directory of the crate
the target fuzzes, where it runs with every `cargo test` on every system, and fix the bug.

## Add a seed

A seed is a small input, valid or nearly so, that shows the fuzzer what the format looks
like. Write its exact bytes to a new file in `fuzz/seeds/<target>/`, named after what it
holds; the expected bytes in the tests of the crate it fuzzes are the best source.
`path_parse` reads UTF-8 text: one path, or two separated by a NUL byte. `text_merge` reads
three files, base, left and right, each separated from the next by two NUL bytes.
`syntax_merge` reads one byte that chooses the language (its value modulo the number of
languages the fuzz crate builds, in the order of `Language::ALL`: the features in
`fuzz/Cargo.toml` build 17, TypeScript bringing TSX and OCaml its interfaces), then three
files, base, ours and theirs, each separated from the next by two NUL bytes.
`text_unified` reads one byte for the context (`0xff` for the largest, any other byte its
value modulo 8), then two files, old and new, separated by two NUL bytes. It checks the
diffs with the reader in `crates/urd-text/tests/unified_reader/`, which the property tests
of that crate use too. `tree_update` reads a directory, then rounds of edits, four bytes each:
the comment at the top of its file gives the format.
`tree_diff` reads a tree, then edits of four bytes each that make a second tree from it: the
comment at the top of its file gives the format. `derive_tree`, which checks the tree
that `urd-derive` makes of changes, reads the size of a large directory, then files and
changes, three bytes each, with a record whose first byte is `0xff` between them: the
comment at the top of its file gives the format.
`tree_after` reads a tree as `tree_diff` does, with keys to start after, four bytes each,
before the edits: the comment at the top of its file gives the format.
`fuse_request` reads one byte that chooses the connection (bit 0 agrees on `SETXATTR_EXT`,
bit 1 makes good the length in the header, the bits above the minor version from 7.31), then
one request as the kernel lays it out.
`nfs_request` reads one byte that chooses the input (bit 0 puts a good header of a call
first, bit 1 makes it a call of MOUNT rather than NFS), then the number of the procedure and
its arguments as XDR lays them out; without bit 0, the record itself.
