//! Values derived from changesets, computed once and stored.
//!
//! A changeset stores what changed: a list of paths, each with a new file or a deletion. It
//! does not store what the repository looks like after it. What shows files (a checkout, a
//! status, a diff, a listing) needs the directory tree of the changeset: it is **derived**,
//! computed from the changeset and from the tree of its first parent, stored, and never
//! computed again.
//!
//! Likewise, what asks about history (is one changeset an ancestor of another, where do two
//! lines meet, what does one have that the other has not) needs the graph record of each
//! changeset, computed from its parents' records.
//!
//! This crate holds what every derived value shares, and three of them: the tree of a
//! changeset ([`RootTree`]), its graph record ([`GraphRecord`]), with the store as a source
//! of records for the queries of [`urd_graph::stored`] ([`StoredRecords`]), and git's tree of
//! it ([`GitTree`]), which proves an import from git and gives an export the same ids. Beside
//! them, what is derived from the bytes of each content: its size and its git blob id
//! ([`ContentInfo`]), and the alias from that git id to the content, so that neither has to
//! be read again. It reads and writes only through a store
//! ([`ObjectBackend`](urd_store::ObjectBackend)): it reads no clock, draws no random number,
//! spawns no task and opens no file. Which changesets to derive, and when, is left to its
//! callers.
//!
//! # A derived value
//!
//! A type of derived value implements [`Derived`]: a name and a version, how to compute the
//! value of a changeset from the changeset and the values of its parents, and the bytes the
//! value is stored as. [`derive()`] gives the value of a changeset, deriving and storing on the
//! way what is missing; [`derived`] reads it if it was derived, and derives nothing.
//!
//! A type may also take **help** from its caller ([`DerivedWith`]), such as a cache of
//! facts that never change, which [`derive_with`] passes to the derivation of each
//! changeset. Help changes what is read, never what is derived: the values, and everything
//! stored on the way, are those of [`derive()`], byte for byte. Git's tree of a changeset
//! takes a cache of git's ids so ([`GitIdCache`], see [Facts held in
//! memory](#facts-held-in-memory)).
//!
//! ```
//! use std::collections::BTreeMap;
//!
//! use urd_derive::{RootTree, derive, derived};
//! use urd_store::{MemObjects, ObjectBackendExt};
//! use urd_types::changeset::{Changeset, FileChange, FileKind, Person, Timestamp};
//! use urd_types::path::RepoPath;
//! use urd_types::tree::{self, Entry};
//!
//! # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
//! let store = MemObjects::new();
//! let author = Person { name: "Ada".into(), email: "ada@example.com".into() };
//! let hello = store.put_content(b"hello\n".to_vec()).await?;
//! let file = FileChange::Change {
//!     content: hello,
//!     size: 6,
//!     kind: FileKind::Regular,
//!     copy_from: None,
//! };
//!
//! // A first changeset writes two files, the second deletes one.
//! let mut first = Changeset::new(author.clone(), Timestamp { millis: 0, offset_minutes: 0 });
//! first.file_changes = BTreeMap::from([
//!     (RepoPath::new("src/hello.txt")?, file.clone()),
//!     (RepoPath::new("hello.txt")?, file),
//! ])
//! .into();
//! let first = store.put_object(&first).await?;
//! let mut second = Changeset::new(author, Timestamp { millis: 1, offset_minutes: 0 });
//! second.parents = vec![first];
//! second.file_changes = BTreeMap::from([(RepoPath::new("hello.txt")?, FileChange::Delete)]).into();
//! let second = store.put_object(&second).await?;
//!
//! // Deriving the tree of the second derives the first's on the way.
//! assert_eq!(derived::<RootTree, _>(&store, first).await?, None);
//! let RootTree(root) = derive::<RootTree, _>(&store, second).await?;
//! assert!(derived::<RootTree, _>(&store, first).await?.is_some());
//!
//! // The tree is in the store: one directory, `src`, with one file.
//! let src = tree::lookup_async(root, "src", urd_store::StoreFetch::new(&store)).await?;
//! assert!(matches!(src, Some(Entry::Dir { rollup, .. }) if rollup.files == 1));
//! let gone = tree::lookup_async(root, "hello.txt", urd_store::StoreFetch::new(&store)).await?;
//! assert_eq!(gone, None);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! # }).unwrap();
//! ```
//!
//! # The mapping
//!
//! The value of type `T` for a changeset is a set-once record of the store (see
//! [`urd_store`]), its **mapping**:
//!
//! - key: the ASCII bytes `derived/<NAME>/<VERSION>/`, then the 32 bytes of the changeset's
//!   id, `NAME` and `VERSION` being those of `T`, the version in decimal with no leading zero
//!   ([`mapping_key`]);
//! - value: [`Derived::to_bytes`] of the value.
//!
//! Another version is another set of mappings: a type whose values change meaning, or
//! bytes, takes a new version, and the mappings of the old one stay, unread.
//!
//! # The rules
//!
//! 1. **Closure.** A mapping is written only when everything its value points to is in the
//!    store and durable, and the mappings of **all** the changeset's parents are written.
//!    So if a mapping is there, its data is there, and so are the mappings of every
//!    ancestor.
//! 2. **Order.** [`derive()`] reads the mapping. If it is missing, it finds the ancestors
//!    without one, reading changesets from the store and walking to their parents, and
//!    stops at every ancestor that has one. It derives them parents first, each once, each
//!    as soon as its parents have their values: from the changeset the walk read, and the
//!    values of its parents the walk read or derived.
//! 3. **No recursion on history, no history in memory.** Nothing recurses once per
//!    changeset, and what is held for each changeset waiting to be derived is its id and
//!    its parents' ids; its content and its parents' values only for the 64 nearest the
//!    changeset asked, so that one derived on its own is never read twice. A chain of
//!    100,000 changesets never derived is derived in one call, on a small stack, holding
//!    64 changesets; the others are read again to be derived, and so are their parents'
//!    mappings.
//! 4. **Races are harmless.** Two derivations of one changeset at the same time, in one
//!    process or two, write the same objects and the same mapping, and both succeed.
//!    Nothing takes a lock.
//! 5. **A mapping that differs is a bug, said loudly.** If the store holds another value
//!    for a mapping being written, [`DeriveError::Conflict`] names the type, the changeset
//!    and both values. It is never retried, never overwritten.
//! 6. **Errors keep their kind**: the store failed ([`DeriveError::Store`], worth a retry);
//!    an object that must be there is missing ([`DeriveError::Missing`], with its id, or
//!    [`DeriveError::MissingNamed`] for the mapping that another value names, with both
//!    changesets); an object does not decode, or a stored map is not laid out as its rule
//!    says, or stored values contradict each other ([`DeriveError::Damaged`]); the
//!    changeset is refused ([`DeriveError::Refused`]).
//!    After any error, rule 1 still holds for everything in the store, and the same call
//!    again finishes the work.
//! 7. No clock, no randomness, no task spawned, no file: only the store.
//!
//! # The tree of a changeset
//!
//! Think of a tree as a set of files, `path → (contents, size, kind)`. Directories are what
//! the paths imply: a directory with no file under it does not exist.
//!
//! The files of a changeset are the files of its first parent, or none for a changeset
//! without parents, with its file changes applied. The other parents are not looked at: a
//! merge lists every path where it differs from its first parent. For each change, in the
//! order of the list:
//!
//! | Change | Requires | Effect |
//! |---|---|---|
//! | deletion of `p` | a **file** at `p` in the first parent's files | the file is gone |
//! | file at `p`, where there is a file | nothing | the file is replaced, even by the same file |
//! | file at `p`, where there is a directory | nothing | every file under `p` is gone, and `p` is the file |
//! | file at `p`, where there is nothing | no ancestor of `p` is a file, unless the changeset deletes it | the file is there |
//!
//! So two kinds of changesets are **refused** ([`Refusal`]), each with the path at fault: a
//! deletion where the first parent has no file (nothing there, or a directory): the
//! changeset was made against another tree; and a file written below a path where the first
//! parent has a file that the changeset does not delete. A refusal is a function of the
//! changeset and its ancestors alone, the same on every machine, forever: it is not stored.
//! A caller about to make a changeset checks it first with [`apply`].
//!
//! The rules of changesets already refuse, when a changeset is decoded, two changed paths
//! one inside the other, unless the outer one is deleted. This crate relies on it for
//! inline changes. A sharded list is decoded one node at a time, and the pair can fall on
//! both sides of a cut: the derivation refuses it there ([`Refusal::Nested`]).
//!
//! The tree of the changeset is the tree that [`Tree::build`](urd_types::tree::Tree::build)
//! gives for its set of files, at every directory. That is the law: whatever way the
//! derivation takes, the id of the root is the id of a build from nothing. A changeset with
//! no file has the empty tree, which is a stored object like any other.
//!
//! # Cost
//!
//! Deriving the tree of a changeset costs what its changes touch, not what the tree holds.
//! A directory with no change under it is never read: its entry is kept by its id. In each
//! directory on the path of a change, the derivation reads the entry of the next name, a
//! lookup that reads one object per level of the directory's layout, and the entry a
//! deletion removes; when it leaves the directory, it updates it with
//! [`tree::update`](urd_types::tree::update), which reads and makes about one object per
//! level for each edit (see "Updating" in [`shard`](urd_types::shard)). The objects of a
//! directory read for its lookups are kept until the directory is left, so its update does
//! not read them again: no object is read twice.
//!
//! So for `k` changes whose paths have at most `p` components, in directories whose
//! layouts have at most `l` levels (1 for a directory of one object), the derivation reads
//! at most `3 × k × p × l` objects of the tree and writes at most `2 × k × p × l`, whatever
//! the number of files in the tree. Besides, it reads each node of a sharded list of
//! changes once, the changeset once, and the mapping of each parent once.
//!
//! The tests hold it to that bound on a tree of 100,000 files, paths of three components at
//! most, one directory of which holds 50,000 entries in three levels (`p = l = 3`). Counted
//! there, in objects of the tree:
//!
//! | Changes | Read | Written |
//! |---|---|---|
//! | one file changed at the bottom of the tree | 3 | 3 |
//! | one file added to the large directory | 4 | 4 |
//! | ten files changed or deleted, spread over the tree | 18 | 18 |
//! | one file in a new directory at the root | 1 | 2 |
//!
//! The bound is the update's: a directory whose names make its cuts never fall on the old
//! ones again, which [`shard`](urd_types::shard) describes, costs one update of it as much
//! as reading it and building it again.
//!
//! ## The trees of a batch
//!
//! A caller that makes many changesets known at once, as a server does when a thousand are
//! published, derives their trees together ([`TreeBatch`]). It adds each changeset, parents
//! first; the batch computes its tree in memory, by the pass of [`RootTree`], on the tree of
//! its first parent; then it writes what it holds.
//!
//! - **The same bytes.** Every tree, every object and every mapping is the one [`derive()`]
//!   gives one changeset at a time, byte for byte: the pass is the same, on the same tree,
//!   with the same changes. A batch changes what is read and when it is written, never what
//!   is written.
//! - **What it reads.** The objects made by the changesets added before are held in memory
//!   and read there before the store: the tree of a parent derived in the batch is never
//!   read from the store, nor is its changeset or its mapping. The batch reads the mapping
//!   of each changeset added, to find it missing, and that of each parent outside the batch.
//! - **What it writes, and in which order.** Nothing, until [`TreeBatch::write`]: then every
//!   object held, at the same time, so that a store that groups its writes makes a few
//!   syncs for the whole batch, where one after the other each object waited for its own;
//!   then, once all are durable, the mapping of each changeset, one after the other, in the
//!   order they were added. So rule 1 holds: a mapping is written once what it points to is
//!   durable and the mappings of its parents are written. A caller may give the batch
//!   objects of its own to write with its own, before any mapping ([`TreeBatch::hold`]),
//!   such as the changesets themselves.
//! - **A refusal** leaves nothing in the batch: the objects that the pass of the refused
//!   changeset made are dropped (one at a time, those of the directories it left before the
//!   change at fault are written, and nothing names them), and the batch goes on.
//! - **Memory.** The batch holds every object it made until it writes them: its caller
//!   bounds it, writing the batch when [`TreeBatch::held_bytes`] grows past its bound.
//!
//! Counted on a tree of 10,000 files in 100 directories, its mapping in the store, a line of
//! 20 changesets that each write five files: one at a time reads 255 objects, the 20
//! changesets among them, and a batch 126, none of them one it made; both write the same
//! 235. An engine over `urd-local` that makes 64 changesets of eight files each known so, in
//! one batch, makes one sync of its store of objects for the changesets and their trees,
//! where one at a time it made 768.
//!
//! # The graph record of a changeset
//!
//! The graph record of a changeset ([`GraphRecord`]) is what [`urd_graph`] records for it:
//! its parents, its generation, its depths along the first-parent tree and the skip tree,
//! and its jump pointers on both ([`Record`](urd_graph::stored::Record); the crate
//! documentation of [`urd_graph`] says what each is for). It is a function of the history
//! below the changeset alone, so it is stored once: its mapping is named `graph`, version
//! 1, and its value is the bytes of the record
//! ([`Record::encode`](urd_graph::stored::Record::encode)), with nothing around them.
//!
//! The framework gives the records of the changeset's parents, read from their mappings;
//! [`new_record`](urd_graph::stored::new_record) computes the record from them, the parents
//! in the changeset's order. It reads besides a few records further down, from their
//! mappings too: on each tree, the jump target of the parent the changeset hangs from; for
//! a merge, the records on the way to the nearest common ancestor of its parents in the
//! skip tree. These are ancestors, so rule 1 puts their mappings in the store before the
//! derivation needs them.
//!
//! **The law**: for any history, the record derived for each changeset is the record that
//! [`Graph`](urd_graph::Graph) gives for it, whatever the order the changesets were derived
//! in, one call at a time or one call at the head.
//!
//! ## Queries over a store
//!
//! [`StoredRecords`] is a store as a source of records
//! ([`Records`](urd_graph::stored::Records)): each record it gives is one mapping read. So
//! the queries of [`urd_graph::stored`] (ancestry, the `n`-th first parent, merge bases and
//! ranges) run on a store as they are, reading a few records, not a whole history:
//!
//! ```
//! use urd_derive::{GraphRecord, StoredRecords, derive};
//! use urd_graph::stored::{first_parent_ancestor, is_ancestor, merge_bases};
//! use urd_store::{MemObjects, ObjectBackendExt};
//! use urd_types::changeset::{Changeset, Person, Timestamp};
//!
//! # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
//! let store = MemObjects::new();
//! let author = Person { name: "Ada".into(), email: "ada@example.com".into() };
//! let at = |millis| Timestamp { millis, offset_minutes: 0 };
//!
//! // A first changeset, two lines from it, and a merge of the two.
//! let root = store.put_object(&Changeset::new(author.clone(), at(0))).await?;
//! let mut left = Changeset::new(author.clone(), at(1));
//! left.parents = vec![root];
//! let left = store.put_object(&left).await?;
//! let mut right = Changeset::new(author.clone(), at(2));
//! right.parents = vec![root];
//! let right = store.put_object(&right).await?;
//! let mut merge = Changeset::new(author, at(3));
//! merge.parents = vec![left, right];
//! let merge = store.put_object(&merge).await?;
//!
//! // Deriving the record of the merge derives those of its ancestors on the way.
//! let GraphRecord(record) = derive::<GraphRecord, _>(&store, merge).await?;
//! assert_eq!((record.generation, record.skip_parent), (3, Some(root)));
//!
//! // The queries read the records from the store.
//! let source = StoredRecords::new(&store);
//! assert!(is_ancestor(source, root, merge).await?);
//! assert!(!is_ancestor(source, left, right).await?);
//! assert_eq!(merge_bases(source, left, right).await?, [root]);
//! assert_eq!(first_parent_ancestor(source, merge, 2).await?, Some(root));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! # }).unwrap();
//! ```
//!
//! **A query derives nothing.** Over changesets whose records are not derived, it fails with
//! its own error: [`QueryError::Unknown`](urd_graph::stored::QueryError::Unknown) for a
//! changeset it was given, [`QueryError::Missing`](urd_graph::stored::QueryError::Missing)
//! for one that a record names, with both ids. The caller derives first: deriving the
//! record of a head derives those of all its ancestors. Nothing is kept from one query to
//! the next: a cache of records is the caller's.
//!
//! ## Cost
//!
//! Counted in calls to the store. Deriving the record of a changeset whose parents are
//! derived reads the changeset once (to find its parents, kept to derive it), its own
//! mapping once (to find it missing), the mapping of each parent once (to find it there,
//! kept for its value), and what [`new_record`](urd_graph::stored::new_record) reads
//! besides; it writes one mapping, and no object. With one parent, `new_record` reads at
//! most the jump target of the parent on each tree: on a line, where the two trees are one,
//! at most one mapping. A merge reads the walks to the nearest common ancestor of its
//! parents in the skip tree, a small multiple of log2 of their depth there.
//!
//! A query reads what [`urd_graph`] says a query over a source reads, each record one
//! mapping, and nothing else: no changeset, no write.
//!
//! The tests hold these to bounds on a line of 100,000 derived changesets, with a branch of
//! 8 forked 99,000 below its tip (`L` is ⌈log2(100,000)⌉ = 17). Counted there, in mappings
//! read:
//!
//! | Operation | Read | Bound |
//! |---|---|---|
//! | deriving a child of a changeset of the line | 3 at most | 3 |
//! | deriving a child of a changeset above a merge, where the two trees differ | 4 at most | 4 |
//! | deriving a merge of the tip and the branch's tip | 40 | 3 + 2·L + 8 |
//! | `is_ancestor` of the root and the tip | 10 | L + 2 |
//! | `is_ancestor` of a changeset halfway and the tip | 39 | 6·L + 2 |
//! | `first_parent_ancestor` from the tip to the root | 10 | L + 1 |
//! | `merge_bases` of the tip and the branch's tip | 52 | 9·L + 2·8 + 8 |
//! | the first ten changesets of a `range` from the tip | 11 | 11 |
//!
//! Deriving a history from nothing, by one call at its head, reads each changeset twice
//! but the 64 nearest the head, once, and writes each mapping once, and reads a few
//! mappings per changeset: 31,722 for 10,000 changesets with a merge every 64 (the bound
//! is 4 per changeset).
//!
//! ## Errors
//!
//! The errors of a derivation keep their kind (rule 6). The store's failure is
//! [`DeriveError::Store`]. A mapping whose bytes are not a record is
//! [`DeriveError::Damaged`], naming its changeset. A record that the walk needs and the
//! store lacks is [`DeriveError::MissingNamed`], with the changeset whose record names it:
//! rule 1 says it is there, so a mapping was lost, or a record names a changeset that is
//! not an ancestor. Records that contradict each other, a hop from one to the next that
//! does not go down, are [`DeriveError::Damaged`] at the changeset whose record the walk
//! found wrong.
//!
//! A query fails with a [`QueryError`](urd_graph::stored::QueryError) of its own, whose
//! [`Source`](urd_graph::stored::QueryError::Source) holds the store's failure or a damaged
//! mapping. Not every query sees every wrong record: each checks the hops it makes, and an
//! answer from wrong records may be wrong; it only ends (see "Why any source ends" in
//! [`urd_graph`]).
//!
//! # Git's tree of a changeset
//!
//! An import from git is proved by ids: for every changeset imported, the id git gives the
//! tree computed from Urd's tree must be the id of the tree its commit names. Equal ids prove
//! that the files, their modes and what Urd keeps outside its tree are git's, byte for byte,
//! for every commit. An export needs the same id to write the commit back with its id.
//! [`GitTree`] is that id, as a derived value: its mapping is named `git-tree`, version 1.
//!
//! **Git's tree of a changeset** is the tree git writes for:
//!
//! - every file of the changeset's tree, at its path: mode `100644` for a regular file,
//!   `100755` for an executable one, `120000` for a link; its id the git blob id of its
//!   contents ([`ContentInfo::git`]), read in the public namespace, or for contents stored
//!   in a region's namespace (a file of a region), in that region's;
//! - every directory: mode `40000`, its id git's id of what it holds;
//! - the entries the changeset keeps outside Urd's tree (see below), each at its path with
//!   its mode as git wrote it and its id. A directory that holds only such entries (a folder
//!   with only a submodule) is a directory of git's tree all the same;
//! - then the modes the changeset keeps: an entry of the tree above, file or directory, at
//!   the path of a mode takes the mode's text (`100664`, `040000`), if the mode means what
//!   the entry is (a file, an executable file, a link, a directory: as git reads the mode).
//!   A mode at a path where there is no such entry changes nothing.
//!
//! Each directory's entries are in git's order of a tree ([`urd_git::tree::compare`]: a
//! directory's name compares as if it ended with `/`), each name the last component of the
//! path, as bytes. A changeset with no file and nothing kept has git's empty tree,
//! `4b825dc642cb6eb9a060e54bf8d69288fbee4904`.
//!
//! What can't be computed is said as a value, never guessed ([`NoGitTree`]): a file whose
//! contents have no git blob id (SHA-1's detection of collision attacks refuses them, as git
//! does), or a tree that detection refuses; an entry kept outside at a path where Urd's tree
//! has an entry, at it or below it, or below a file of Urd's tree (a changeset made in Urd
//! that wrote a file where a submodule is): a clash; and what is kept outside not known,
//! because a key of the changeset or of an ancestor on its line of first parents does not
//! decode or does not apply. The first found is said: the tree is walked depth first in the
//! order of names, and the clashes of a directory are found before what is below it.
//!
//! ## What is kept outside Urd's tree
//!
//! A changeset imported from git says, in two keys of its `extra`, how what it keeps outside
//! Urd's tree changes from its first parent's. Each is a canonical CBOR array of changes,
//! sorted by path in Urd's order of paths applied to the bytes (the byte `/` read as 0),
//! each path at most once; a key whose array would be empty is absent.
//!
//! - **`import.git.outside`** ([`OUTSIDE_KEY`]): `{0: path, 1: mode, 2: id}` for an entry put,
//!   `{0: path}` for one removed. The path is a byte string, its components separated by
//!   `/`, none empty, no byte 0 (it need not be UTF-8); the mode a text string of octal
//!   digits, as git wrote it (`160000` for a gitlink, `40000` for a whole directory Urd can't
//!   hold); the id the 20 bytes of git's id. An entry is a leaf of git's tree: no entry kept
//!   is at or below the path of another.
//! - **`import.git.modes`** ([`MODES_KEY`]): `{0: path, 1: mode}` for a mode put, `{0:
//!   path}` for one removed. The path is a text string, a path of Urd's; the mode a text
//!   string, a mode git reads as a file, an executable file, a link or a directory, and not
//!   the one git writes for it (`100664`, `040000`).
//!
//! **What a changeset keeps** ([`Kept`]) is what its first parent keeps (nothing for a
//! changeset without parents), with the changes of `import.git.outside`, then those of
//! `import.git.modes`, applied in order ([`Kept::after`]). Every removal is said: nothing is
//! dropped because Urd's tree changed, and a changeset made in Urd, which has neither key,
//! keeps what its first parent keeps. A key that is not laid out as above, a removal of a
//! path that is not kept, or an entry put at or below another entry kept, or above one, is
//! damage of the changeset ([`KeptDamage`]): what it keeps is not known, and nor is what its
//! descendants keep.
//!
//! ## The value
//!
//! The value of a mapping is canonical CBOR, a map:
//!
//! | Key | Value | Present |
//! |----:|-------|---------|
//! | 0 | the 20 bytes of git's id of the tree | when it has one |
//! | 1 | why it has none: a map, below | when it has none |
//! | 2 | what is kept: the map `{0: entries, 1: modes}`, each an array of the items that put them, as in the keys above, left out when empty ([`Kept::to_bytes`]) | when something is kept, in at most [`MAX_HELD`] bytes |
//! | 3 | the 32 bytes of the id of a content whose bytes are what is kept, as for key 2 | when something is kept, in more than [`MAX_HELD`] bytes |
//!
//! Neither 2 nor 3 is present when nothing is kept, or when it is not known. Why a tree has
//! no git id is a map whose key 0 says which case it is:
//!
//! | Case | Map |
//! |------|-----|
//! | [`NoGitTree::NoBlobId`] | `{0: 0, 1: path (text), 2: the 32 bytes of the contents' id}` |
//! | [`NoGitTree::Clash`] | `{0: 1, 1: the path kept outside (bytes), 2: the path in Urd's tree (text)}` |
//! | [`NoGitTree::Damaged`] | `{0: 2, 1: the 32 bytes of the changeset's id, 2: the key (0 outside, 1 modes), 3: the problem, 4: the index of the item}`, the problem 0 for a value not laid out as an array of changes (with no index), 1 an item not laid out as it must be, 2 an item out of order, 3 a removal of a path not kept, 4 an entry nested in another |
//! | [`NoGitTree::Collision`] | `{0: 3, 1: the directory's path (bytes, empty for the root)}` |
//! | [`NoGitTree::Conflict`] | `{0: 4, 1: the path of the conflict (text)}` |
//!
//! Decoding is strict: what [`Derived::to_bytes`] does not write is refused.
//!
//! ## Kept per directory
//!
//! Git's id of a directory of Urd's tree depends on its [`TreeId`](urd_types::id::TreeId)
//! alone when no entry kept outside and no mode is below it: such a directory is **plain**.
//! Git's id of a plain directory is a set-once record of the store, beside the mappings:
//!
//! | Key | Value |
//! |---|---|
//! | `tree/git/1/`, then the 32 bytes of the directory's tree id ([`git_tree_key`]) | the 20 bytes of git's id of the directory |
//!
//! It is written once the directory's id is computed, and read before a plain directory is
//! read: so the git id of a changeset is computed from the records of the directories its
//! first parent's computation recorded, reading only the directories that differ. A
//! directory on the way to something kept is not plain, and is computed again for each
//! changeset that needs it: they are few, the paths to submodules.
//!
//! What is kept is held in the value when it is small. Past [`MAX_HELD`] bytes it is stored
//! as a content, once for every changeset that keeps the same: a history that keeps nothing
//! writes nothing for it.
//!
//! ## Cost
//!
//! Computing git's tree of a changeset whose first parent's is derived reads the changeset,
//! the mappings of its parents and of its tree, what its first parent keeps (when it is
//! stored apart), the record of its root when nothing is kept, and, for each directory that
//! is not recorded (one that differs from the first parent's, or one on the way to something
//! kept): every node of the directory, the info of each file in it and the record of each
//! plain directory in it. It writes the record of each plain directory it computes, and its
//! mapping. So its reads follow the directories that differ, and their sizes: a file
//! changed in a directory of 100 files reads the infos of those 100, not of the 10,000 of
//! the tree (the record of a directory holds its git id, not the ids of its entries). With
//! a cache of git's ids ([`derive_with`]), it reads only what the cache does not hold: see
//! [Facts held in memory](#facts-held-in-memory).
//!
//! The infos and the records a directory needs are read together, once its nodes are read,
//! in reads of many records ([`records`](urd_store::ObjectBackend::records)), at most
//! [`MAX_RECORDS_READ`](urd_store::MAX_RECORDS_READ) each, made at the same time: on a disk,
//! one read for a directory of up to 1,024 entries, where a read per entry made one each.
//! An info that is missing is healed where it is met, one at a time. The records of the
//! directories computed are written at the same time, once the walk ends. A store that
//! groups writes does so for them, where one after the other each would wait for the one
//! before.
//!
//! The tests hold it to that on a tree of 10,000 files in 100 directories of 100, its first
//! parent's derived. Counted there:
//!
//! | Changes | Nodes read | Infos read | Records of directories read | Records written |
//! |---|---|---|---|---|
//! | ten files in five directories (in five directories above them) | 11 | 500 | 61 | 11, and the mapping |
//! | one file, with a submodule kept in another directory | 5 | 200 | 28 | 2, and the mapping |
//! | none, with that submodule | 3 | 100 | 18 | the mapping |
//!
//! The first of these reads its infos and records in 12 calls of the store: one for the
//! root's record, one for each directory read.
//!
//! ## Facts held in memory
//!
//! Two facts the records hold never change, wherever and whenever they are computed: the
//! git blob id of a content is a function of its bytes, and git's id of a plain directory a
//! function of its [`TreeId`](urd_types::id::TreeId). A caller that asks git's tree of many
//! changesets, as an import does to prove each commit, holds them in a [`GitIdCache`] and
//! derives with it ([`derive_with`]): a fact the cache holds is not read, and every fact
//! read, or written, the cache learns. So a changed directory reads the infos of the files
//! the cache does not hold, which in a line of changesets are the files that changed, and
//! the records of the directories it does not hold, which are those that changed.
//!
//! - **Same values.** A value derived with a cache is the value derived without one, byte
//!   for byte, whatever the cache holds, and so is every record written: a directory is
//!   learned once its record is written, so a fact the cache holds is in the store, and a
//!   derivation computes the directories it would compute without the cache.
//! - **Only facts.** A content's git id is learned only from an info that has one; a
//!   directory's git id only for a plain directory, the one a record holds; the root, only
//!   when nothing is kept.
//! - **Bounded.** The cache holds at most the bytes it is given, every byte counted, and
//!   evicts the facts used least recently: see [`GitIdCache`].
//!
//! Counted on the tree above, one changeset after another changing one file in a directory
//! of 100, with a cache that holds the tree: each reads the info of the file it wrote and
//! no other, and the record of each of its three changed directories once, finding none,
//! in four calls of the store besides its mappings.
//!
//! # What a store knows of a content
//!
//! A changeset names the contents of each file it writes, and states their size, which must
//! be checked; an import from git meets the same blob in thousands of commits, under git's
//! id of it; proving an import, and exporting, need git's id of every file. None of these
//! should read the contents to learn what their bytes give once and for all. So each content
//! has an **info** ([`ContentInfo`]): its length and the id git gives a blob of its bytes,
//! computed with its own id in one pass over the bytes ([`ContentInfo::of`]); and each git
//! blob id has an **alias** to the content. Both are set-once records of the store, beside
//! the mappings: facts of the bytes alone, the same on every machine, forever.
//!
//! | Key | Value |
//! |---|---|
//! | `content/info/1/`, then the 32 bytes of the content's id ([`info_key`]) | canonical CBOR, the map `{0: size, 1: git blob id}`: the length in bytes, and the 20 bytes of git's id; field 1 is left out when SHA-1's detection of collision attacks refuses the bytes, which then have no git id ([`ContentInfo::to_bytes`]) |
//! | `content/git/1/`, then the 20 bytes of a git blob id ([`alias_key`]) | the 32 bytes of the content's id ([`encode_alias`]) |
//!
//! Decoding is strict: bytes that are not canonical CBOR, a field missing, unknown, or of
//! the wrong type or length, and an alias that is not 32 bytes, are refused with the key
//! ([`RecordError`]).
//!
//! The records above are those of the public namespace of the store. A content put in the
//! namespace of a region (see [`urd_store::Namespace`]) has its records there: the same
//! values, under `content/region/`, the region's id, `/`, then `info/1/` or `git/1/` and the
//! id ([`info_key_in`], [`alias_key_in`]). So the records of a namespace say what that
//! namespace holds and no other, and the rules below hold in each: an info names a content
//! stored in its namespace, and a content put in two namespaces is stored, with its
//! records, in each. Every function on contents has a form that takes the namespace
//! ([`put_content_in`], [`content_info_in`], [`healed_info_in`], [`blob_content_in`],
//! [`ContentPut::read_in`]); the forms without one are those of the public namespace.
//!
//! ## The rules
//!
//! 1. **Order of writes**: the content, then its info, then its alias, each once the one
//!    before is durable. Each names only what is durable, so after any crash or error: an
//!    info names a stored content and says the truth about it; an alias names a content
//!    whose info holds its git id.
//! 2. **The reverse may not hold.** A content may have no info (a put stopped between the
//!    two, or a content put straight into a store), and an info may have no alias yet.
//!    Nothing fails for it: a content without info is **healed where it is met**
//!    ([`healed_info`]): read once, its info and its alias written, and the caller goes on.
//!    A put writes what is missing ([`put_content`]).
//! 3. **Put again, nothing is written.** A put reads the info first, then, if it is there,
//!    the alias: a content found with both writes nothing.
//! 4. **Two contents with one git blob id** cannot happen unless SHA-1 is broken in a way its
//!    detection does not see. The alias is set once: the second content's alias is refused,
//!    with an error of its own that names the git id and both contents
//!    ([`ContentError::GitCollision`]); the content stays stored with its info, and the alias
//!    stays with the first. Healing gives the info all the same: nothing in a repository
//!    needs the alias but what reads from git and writes to it.
//!
//! A caller that puts many contents at once joins each step over all of them
//! ([`ContentPut`]): every content, then every info, then every alias, so that a store that
//! groups its writes makes a few of them, not one per content.
//!
//! ```
//! use urd_derive::{ContentInfo, blob_content, content_info, healed_info, put_content};
//! use urd_store::{MemObjects, ObjectBackendExt};
//!
//! # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
//! let store = MemObjects::new();
//! let id = put_content(&store, b"hello\n".to_vec()).await?;
//! let info = content_info(&store, id).await?.unwrap();
//! assert_eq!(info.size, 6);
//! let blob = info.git.unwrap();
//! assert_eq!(blob.to_string(), "ce013625030ba8dba906f756967f9e9ca394464a");
//! assert_eq!(blob_content(&store, blob).await?, Some(id));
//!
//! // A content put straight into the store has no info, until it is met.
//! let other = store.put_content(b"other\n".to_vec()).await?;
//! assert_eq!(content_info(&store, other).await?, None);
//! assert_eq!(healed_info(&store, other).await?, Some(ContentInfo::of(b"other\n").1));
//! assert!(content_info(&store, other).await?.is_some());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! # }).unwrap();
//! ```

mod content;
mod derived;
mod error;
mod git_cache;
mod git_tree;
mod graph;
mod join;
mod kept;
mod tree;

pub use content::{
    ALIAS_PREFIX, ContentError, ContentInfo, ContentPut, INFO_PREFIX, REGION_PREFIX, RecordError,
    RecordProblem, alias_key, alias_key_in, blob_content, blob_content_in, content_info,
    content_info_in, decode_alias, encode_alias, heal_info, heal_info_in, healed_info,
    healed_info_in, info_key, info_key_in, put_content, put_content_in,
};
pub use derived::{Derived, DerivedWith, derive, derive_with, derived, mapping_key};
pub use error::{DeriveError, Refusal, What};
pub use git_cache::GitIdCache;
pub use git_tree::{GIT_TREE_PREFIX, GitTree, KeptValue, MAX_HELD, NoGitTree, git_tree_key};
pub use graph::{GraphRecord, StoredRecords};
pub use kept::{Kept, KeptDamage, KeptKey, KeptProblem, MODES_KEY, OUTSIDE_KEY};
pub use tree::{RootTree, TreeBatch, apply};
