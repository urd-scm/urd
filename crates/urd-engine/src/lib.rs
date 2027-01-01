//! The one door to a repository.
//!
//! The crates below store an object, keep a small state under conditions, derive a tree and
//! answer questions on the graph. None of them knows what a repository is: that a changeset
//! enters only with its parents and its files' contents, that a workspace's head moves only
//! under a condition, that a crash between the two leaves nothing half done. This crate
//! knows it, and every way of reaching a repository goes through its interface,
//! [`RepoApi`]: the command line on a local repository today, a server's handlers and a
//! client across a network later. No caller knows whether the engine runs in its own
//! process: the interface takes and gives plain values, never a handle on a store.
//!
//! [`Engine`] implements it over two store interfaces, a store of objects
//! ([`ObjectBackend`](urd_store::ObjectBackend)) and a metadata store
//! ([`MetaBackend`](urd_meta::MetaBackend)), and a clock ([`Env`](urd_env::Env)). It has no
//! notion of where the stores are: the same engine runs over the stores in memory in its
//! tests and over a directory of `urd-local`. It reads the clock for the time of a log
//! entry, and nothing else of the environment: no file, no network, no randomness, no task
//! spawned. Between two calls it keeps only facts that never change, in a bounded cache of
//! git's ids ([`GitIdCache`]): the git blob id of a content, and git's id of a directory
//! that holds nothing kept outside Urd's tree. They are the facts its records hold, so two
//! engines over the same stores are one repository.
//!
//! The interface holds contents, with what is known of each without reading it (its size
//! and its git blob id); workspaces, creating changesets and the reads that show what was
//! created; the questions on history: changesets found by the first digits of their ids,
//! ranges of history in pages, ancestry, merge bases and first parents; what changed: the
//! file changes of a changeset, and the files that differ between two; and what an import
//! needs to record a history no workspace is on: changesets made known without moving a
//! head, refs and tags, the map from the ids a source gave its commits to the changesets
//! they became, and git's tree id of a changeset, which proves an import by ids. A
//! workspace has an owner, the user its engine acts for ([`Engine::acting_for`]), and a log
//! of every move of its head, which a reader reads back a page at a time and a restore puts
//! the head back to. Not here yet: landing, rebasing, merging, who may move a ref, removing
//! one, snapshots, policies on paths, signatures (stored as given, never verified), the
//! check of who may write a workspace (the server makes it, as it knows the caller).
//!
//! # The model
//!
//! - A **repository** is a store of objects and a metadata store.
//! - A changeset is **known** when its object is stored **and** its derived values are: its
//!   tree ([`RootTree`](urd_derive::RootTree)) and its graph record
//!   ([`GraphRecord`](urd_derive::GraphRecord)). The rules of derived values (see
//!   [`urd_derive`]) make this hold for every ancestor too. Only known changesets are ever
//!   named by the state.
//! - A **workspace** is a name ([`WorkspaceName`]) and a head: a known changeset, or none in
//!   a repository without history. Its **version** is the version the metadata store gives
//!   its key: the revision of the transaction that last wrote it. A head moves only by a
//!   transaction conditional on that version.
//! - A repository starts with one workspace, [`default`](WorkspaceName::DEFAULT), with no
//!   head and no owner. [`RepoApi::make_workspace`] makes a workspace of another name at a
//!   changeset; a creation that expects version 0 makes one too, at the parent of its first
//!   changeset. Either way its owner is the user the engine acts for, if any.
//! - Every move of a workspace's head is a **version** of its log, kept: who moved it,
//!   when, from where to where, and why (made, changesets created, restored, undone,
//!   deleted, landed, amended, synced). A workspace may name the ref its work goes onto,
//!   given at its making; [`RepoApi::set_workspace_onto`] sets it again, as a version of
//!   its log whose head does not move. [`RepoApi::restore_workspace`] puts the head back to
//!   the head of any version, as a new version; [`RepoApi::delete_workspace`] deletes the
//!   workspace, whose changesets and log stay.
//!
//! # The state
//!
//! The engine keeps its state in the metadata store, under prefixes of keys it owns (a
//! store of objects may keep its records in the same metadata store, under another prefix).
//! The [`state`] module gives the keys and the bytes:
//!
//! | Key | Value | Written |
//! |---|---|---|
//! | `engine/format` | the ASCII bytes `1` | once, by [`Engine::init`] |
//! | `ws/<name>` | the workspace: canonical CBOR, the map `{0: head, 1: owner, 2: base, 3: made, 4: moved, 5: onto}` with the 32 bytes of the ids, the owner as text, the times in milliseconds since the Unix epoch and the name of the ref its work goes onto as text, each left out when there is none (the empty map, `a0`, for `default` as `init` makes it) | by `init`, by its making, and by each move |
//! | `wsown/`, a byte: the length of the owner, the owner, then the name | empty: the workspace is the owner's | in the transaction that makes the workspace, deleted with it |
//! | `wslog/<name>/`, then 8 bytes: the revision of the transaction, big-endian | one move: the map `{0: head before, 1: head after, 2: time in milliseconds since the Unix epoch, 3: cause, 4: by, 5: previous, 6: restored}`, a head left out when there was none; cause `0` = made, `1` = changesets created, `2` = restored (with `6`, the version whose head it took), `3` = deleted, `4` = landed, `5` = the ref its work goes onto set, the head where it was; `4` the user who moved it, `5` the version before, left out for the first entry of a life of the name | in the transaction of each move |
//! | `idx/cs/`, then the 32 bytes of a changeset's id | empty | once the changeset is known, before a head moves to it or past it, and before a ref, a tag or an entry names it |
//! | `ref/<name>` | the ref: the map `{0: head, 1: rules}`, the rules the map `{0: how it moves}`, `0` only forward, `1` anywhere | by its making, and by each move |
//! | `reflog/<name>`, the byte 0, then 8 bytes: the revision, big-endian | one move, as a workspace's: `{0: head before, 1: head after, 2: time, 3: cause}`, the head before left out when the ref was made; cause `0` = made, `1` = moved | in the transaction of each making and move |
//! | `refdir/<directory>` | empty: a ref is named below the directory | in the transaction that makes such a ref |
//! | `tag/<name>` | the tag: `{0: changeset, 1: annotation}`, the annotation `{0: tagger {0: name, 1: email}, 1: [milliseconds, minutes of the zone], 2: message, 3: [[key, bytes], …]}`, the tagger (its person and its time) left out together when there is none, as empty fields and no annotation | once |
//! | `tagdir/<directory>` | empty: a tag is named below the directory | in the transaction that makes such a tag |
//! | `src/<source>` | the declaration of a source: `{0: the 32 bytes of the hash of its configuration}` | once, and put again unchanged by each write of its map |
//! | `map/<source>/`, then the bytes of an id | the entry: `{0: changeset}` | once, by a write of the map |
//!
//! The format stays `1`: these keys came after it, under prefixes of their own, and a
//! repository made before them reads as one with no ref, no tag and no source.
//!
//! Decoding is strict: bytes that are not canonical, an unknown key of a map, a field of the
//! wrong type and an unknown cause are refused, with the key ([`state::StateError`]).
//!
//! - [`Engine::init`] is one transaction: if `engine/format` is absent, put it, put
//!   `ws/default`, and append its first log entry. Run again, it changes nothing and says
//!   the repository was there ([`Initialised::WasThere`]).
//! - [`Engine::open`] reads `engine/format`: absent is [`OpenError::NotInitialised`] (a
//!   caller that made the stores and stopped before `init` runs `init` again); any other
//!   value than `1` is refused with what was found.
//! - The log of a workspace is the truth about its past: its entries, in the order of their
//!   keys, form a chain (each "before" is the "after" of the entry before it, and each
//!   "previous" the version of the entry before it), and the last "after" is the head. A
//!   deletion ends a life of the name; a making starts the next. Entries written before
//!   "by" and "previous" were kept have neither, and read as they were.
//! - The index `idx/cs/` lists every changeset the repository knows, by id. An entry may
//!   name a changeset that no workspace reaches (the batch of a lost race), never the
//!   reverse: every changeset a head reaches has its entry.
//!
//! # Creating changesets
//!
//! [`RepoApi::create_changesets`] takes the encoded changesets of a batch, parents before
//! children, and checks each, in order:
//!
//! 1. it decodes, as [`Changeset`](urd_types::changeset::Changeset) reads it (canonical
//!    bytes, distinct parents, the rules of paths, a copy that names a parent); its id is
//!    the hash of its bytes, which the caller computes alike;
//! 2. its parents are known, in the repository or earlier in the batch;
//! 3. it is not a snapshot;
//! 4. if its file changes are a sharded list, the list is whole and right
//!    ([`check_file_changes_async`](urd_types::changeset::check_file_changes_async)): every
//!    node is there, the rules that cross nodes hold, and the layout is the one a build
//!    gives;
//! 5. every changed file's contents are there, in the namespace of its path (see
//!    [Regions](#regions)), of the size it states, as the info of the contents there says
//!    (see [Contents](#contents)), looked up once each;
//! 6. every copy's source is a file in the tree of the parent it names;
//! 7. its changes apply to the tree of its first parent ([`urd_derive::apply`]'s rules).
//!
//! Steps 5 and 6 go over the changed paths once, in order, so the first path at fault is
//! the one refused; a sharded list is read one node at a time, never whole. A changeset
//! known already passed every check once, and is taken as it is.
//!
//! Its tree is derived then, in memory, with those of the changesets of the batch before it
//! ([`TreeBatch`](urd_derive::TreeBatch)): the tree is where step 7 refuses. The changesets
//! checked are then made known together, in the order the rules of derived values need: the
//! objects of the changesets and of their trees are written at the same time; then the
//! mappings of their trees, one after the other; then, for each in turn, its graph record and
//! its index entry. They are made known at the end of the batch, before a refusal (so that
//! the changesets before it are known, as if each had come alone), before a copy reads the
//! tree of one of them, and whenever the objects held pass 16 MiB. When every changeset of
//! the batch is known, one transaction moves the head: "if `ws/<name>` is at version
//! `expected` (absent, for 0): put the last changeset of the batch, append the log entry".
//!
//! - **All or nothing for the head.** After a refusal or any error the head did not move.
//!   What was made known before stays known, and nothing names it: harmless, as contents
//!   that no changeset names are. The object of a changeset whose tree is refused stays
//!   stored, unknown: harmless too. After a failure of a store, the changesets checked
//!   before it may not be known yet, and some of their objects may be stored: the same call
//!   again makes them known.
//! - **Sent twice.** When the version no longer matches but the head is the last changeset
//!   of the batch, the answer is the workspace as it is: a creation whose answer was lost
//!   succeeds again, with the same head. Any other mismatch is the lost race,
//!   [`Error::Moved`], with the workspace as it is now. A batch whose last changeset is the
//!   head already moves nothing.
//! - The new head need not descend from the old one: an amended changeset replaces its
//!   predecessor. The condition on the version is the only guard, and it is enough.
//! - **Two callers at once**, in one process or through two engines over the same stores:
//!   on one workspace exactly one transaction wins and the other answers the lost race; on
//!   different workspaces both win. Nothing takes a lock, nothing is retried by the engine.
//!
//! [`RepoApi::put_changesets`] is a creation without its head: the same code checks each
//! changeset of the batch and makes it known, and nothing moves. A history that no
//! workspace is on, as an import records, is made known so.
//!
//! # Refs and tags
//!
//! A **ref** ([`Ref`]) is a name ([`RefName`]) and a head, a known changeset, never none, with
//! its rules ([`RefRules`]): whether it moves only forward, the default, or anywhere. Its
//! version is the version of its key, as a workspace's. [`RepoApi::make_ref`] makes one, and
//! [`RepoApi::move_ref`] moves it if it is at the version the caller read; a ref that moves
//! only forward moves only to a descendant of its head, which the graph records say. Each
//! making and each move is one transaction, with the entry of its log: the entries of a
//! ref's log chain as a workspace's, from where it was made to its head. Sent twice, a
//! making or a move whose ref is where it would put it answers with the ref as it is; any
//! other mismatch is the lost race, [`Error::RefMoved`], with the ref as it is now.
//!
//! A **tag** ([`Tag`]) is a name and a known changeset, perhaps with an annotation (a
//! tagger, its person and time together, or none as git's oldest tags; a message; an
//! `extra` map as a changeset's), made once and never moved: made again with the same value
//! it succeeds, with another it is refused, naming what is there. Its value is at most the
//! largest value of the metadata store. A caller that only shows the tags at each changeset
//! asks [`RepoApi::tag_changesets`], which reads each value only as far as its changeset,
//! checked as the full read checks it ([`state::decode_tag_changeset`]): an import keeps the
//! whole tag of git in each annotation, and a history that names its changesets needs none
//! of it.
//!
//! Refs and tags are two sets of names. Within each, **no name is the directory of
//! another** (`a` and `a/b`), as in git, so that the refs and tags of any repository can be
//! written to git: the transaction that makes a name holds the conditions that no name of
//! the set is one of its directories, nor is below it, and notes its directories, so that
//! two makings that clash can't both commit. A making refused so names the other.
//!
//! # Landing
//!
//! A ref moves too by a **land** ([`RepoApi::land`], see [`land`]): the stack of a
//! workspace, its changesets the ref lacks, rebased onto the ref's head and the ref moved to
//! the last of them, in one transaction with the workspace's move, on the conditions of the
//! versions of both. The paths of the stack are checked against what landed since its base,
//! entry by entry in the two trees, and a path both sides changed is refused, as a conflict.
//! The entry of the ref's log names what landed, and each changeset landed has a record of
//! what it became (`landed/<id>`), set once: no changeset lands twice, and a land sent again
//! answers the same. A server lands many requests onto one ref in one transaction
//! ([`Engine::land_batch`]).
//!
//! # The map of an import
//!
//! A **source** of an import ([`SourceName`]) is declared once
//! ([`RepoApi::declare_source`]) with the hash of the configuration of the import: the same
//! configuration gives the same changesets, so a resumed import with another one is
//! refused rather than forking the history. Its **map** ([`RepoApi::map_ids`]) takes each id
//! the source gave a commit ([`SourceId`]) to the changeset it became, set once, written
//! after the changeset is known; [`RepoApi::mapped_ids`] reads it, and a resumed import
//! reads it first to skip what is done. An import writes contents, then changesets, then the
//! map, then refs: each names only what is known before it.
//!
//! A person names a commit of a source by the first digits of its id there
//! ([`SourceIdPrefix`]). [`RepoApi::find_mapped_ids`] gives the entries whose ids start with
//! them, as [`RepoApi::find_changesets`] gives changesets: none, one, or the first
//! [`MAX_MATCHES`] and whether more follow ([`FoundMapped`]). The entries of a map lie in the
//! order of their ids, under a prefix that ends with `/`, which no name of a source holds: so
//! the answer is one scan of at most [`MAX_MATCHES`]` + 1` keys, that never reaches into the
//! map of another source. `ref` and `tag` name no source ([`SourceName::KEPT`]): a revision
//! names a commit of a source as `source#id`, and a ref or a tag as `ref#name` and
//! `tag#name`.
//!
//! A write of the map is one transaction, of at most [`MAX_ENTRIES`] entries: the entries
//! not there yet, and the declaration of the source put again unchanged on the condition of
//! its version, which keeps two writes of one map one after the other (a condition on each
//! entry would leave a transaction room for half as many). A write that finds the
//! declaration moved reads the entries again: those the other write made that name the same
//! changesets are success, another changeset is refused. It does so at most 16 times, then
//! fails as a busy store does: one source is written by one import at a time, so that is
//! seldom more than once.
//!
//! # Contents
//!
//! Each content has, beside it in the store of objects, two set-once records that
//! `urd-derive` defines (see [its documentation](urd_derive#what-a-store-knows-of-a-content)):
//! its **info** ([`ContentInfo`]), its size and its git blob id, and the **alias** from that
//! git blob id to it. [`RepoApi::put_contents`] writes them: it reads what the records of
//! each content hold, then writes every content, every info and every alias of the call,
//! each step joined over the call and started once the one before is durable; contents found
//! with their records write nothing. So an info names only a stored content, and an alias
//! only a content with its info, whatever stops a put.
//!
//! The reverse may not hold: a content may be stored without its info, by a put stopped
//! between the two or put straight into a store. Nothing fails for it: whatever needs its
//! info, a creation or [`RepoApi::content_infos`], reads it once, writes its info and its
//! alias, and goes on. [`RepoApi::contents_of_git_blobs`] finds contents by their git blob
//! ids, from the aliases.
//!
//! Two contents with one git blob id, which only a break of SHA-1 past its detection of
//! collision attacks can make, are both stored with their infos, and the put of each
//! succeeds; the alias stays with the first. A changeset may name either. Nothing in a
//! repository needs the alias, only what reads from git and what writes to it: they find
//! the first under that id, and must check it.
//!
//! # Regions
//!
//! A **region** protects the contents of the files of one folder ([`Region`]): they are
//! kept in the region's namespace of the store of objects ([`urd_store::Namespace`]), and
//! read only from there, while names, paths, sizes, listings, changesets and their messages
//! stay public. Ids never depend on regions: a changeset, its tree and their ids are the
//! same with or without them. The regions are kept in the metadata store, with a log of
//! every change ([`RepoApi::set_region`], [`RepoApi::remove_region`],
//! [`RepoApi::region_log`]); the map of them ([`RepoApi::regions`], a [`RegionMap`]) is
//! public.
//!
//! - **Contents in their namespace.** The forms of the content calls that take a namespace
//!   ([`RepoApi::put_contents_in`] and the rest) put, read and look for contents there, with
//!   their records there (see [`urd_derive`]); a caller puts the contents of each file in
//!   the namespace of its path ([`RegionMap::namespace_of`]). A region the repository does
//!   not have is refused, [`Refusal::UnknownRegion`].
//! - **Creating changesets** checks each changed file's contents in the namespace of its
//!   path (step 5 below), with the regions read when the batch starts: contents put only in
//!   the public namespace, for a path in a region, are missing
//!   ([`ChangesetRefusal::MissingContent`]). Each changeset is made known on the condition
//!   that the regions are still those it was checked against; if they changed, the batch
//!   runs again, a few times.
//! - **A region keeps its folder.** Declared over a folder with no file in history, it is
//!   active at once. Declared over a folder with files in history, it is copying
//!   ([`RegionState::Copying`]): a job in the background ([`Engine::copy_regions`], which
//!   goes on from where a stop cut it) copies the contents of every past version of them
//!   into its namespace, then withdraws the public copies that no public path in any
//!   changeset uses, and makes it active. Meanwhile a read of its namespace finds what it
//!   lacks where its files were. A withdrawn public copy is missing to every public read
//!   ([`RepoApi::withdrawn`]), and to a changeset that names it at a public path, until its
//!   bytes are put there again; the bytes stay in the store. What was read before stays
//!   with whoever read it.
//! - **Removing a region** copies its contents where its files fall without it, which
//!   makes their withdrawn public copies public again, then removes it, then drops its
//!   namespace.
//! - **Deriving** trees and comparing them reads no content, in a region or not. Git's tree
//!   of a changeset ([`RepoApi::git_tree`]) reads the records of the public namespace alone:
//!   it is not yet asked of a changeset with files in a region, whose contents have no
//!   public records.
//!
//! An engine checks who reads and writes a region only for a caller
//! ([`Engine::checked_for`]), as a server makes one for the user its token names: a reader
//! of a region reads its namespace, a writer puts there and changes its paths, and nested
//! regions are read and written by who is in them all. The command line acts for its
//! configured user on a repository it holds, and checks nothing.
//!
//! # Bubbles
//!
//! A workspace made now keeps its unlanded objects in a **bubble** of its own: a namespace
//! of the store of objects ([`urd_store::Namespace::Bubble`]) whose id its record holds
//! ([`WorkspaceInfo::bubble`]), so that dropping the workspace drops them whole, without
//! reading them. A workspace made before bubbles has none, and writes the permanent store
//! as it always did.
//!
//! - **Acting in a workspace.** An engine acts in a workspace only when told
//!   ([`Engine::in_workspace`]), as a server does for a call that names one, and the command
//!   line for the workspace a checkout on a server follows. What it puts then goes to the
//!   bubble, what it reads is looked for there and then in the permanent store, and the
//!   records it sets (derived values) go under the bubble's prefix. Otherwise it reads and
//!   writes the permanent store alone, and never sees a bubble. A call that writes a
//!   workspace, made by an engine in another, acts in the workspace it names.
//! - **The index.** The entry of a changeset made in a bubble names the bubble
//!   ([`state::decode_index`]): the changeset is known to the engines that read the bubble,
//!   unknown to the others. Two workspaces may make the same changeset: its entry names the
//!   first, and the other knows it by its own copy. An entry is never written over by a
//!   bubble's name: a changeset of the permanent store stays known to all, whoever makes it
//!   again. A round of lands knows the changesets of the bubbles of the workspaces landing.
//!   A ref, a tag, an entry of a map and the base of a new workspace name only changesets
//!   of the permanent store.
//! - **Landing promotes.** A land copies what lands out of the bubble of each workspace
//!   landing into the permanent store, before its transaction: for each changeset of the
//!   stack, what its tree holds and its parent's does not, the contents each to the
//!   namespace of its path; then a changeset that lands as it is, its lists of changes and
//!   its records. A round walks the promotions of all its members first, then writes them
//!   with what it made, in two steps for the whole round: the objects, the changesets with
//!   them, then the records, in one call that makes them durable in their order. Its
//!   transaction writes the index entries of the promoted changesets anew, empty. A
//!   ref or a tag made or moved by an engine in a workspace promotes its work the same way
//!   first.
//!   A snapshot, and a changeset whose tree holds a conflict, are refused: neither leaves
//!   its bubble. So every object a ref reaches is in the permanent store, and stays when
//!   the bubble goes.
//! - **No expiry unless set.** A workspace is dropped only when someone deletes it
//!   ([`RepoApi::delete_workspace`]), or once an expiry someone set passes
//!   ([`RepoApi::set_workspace_expiry`], [`Engine::drop_expired`]).
//! - **Dropping** keeps the workspace's record, marked dropped, and moves its bubble to the
//!   store's trash, where reads find nothing and puts are refused.
//!   [`RepoApi::undelete_workspace`] brings back both until [`Engine::trash_days`] days
//!   have passed ([`TRASH_DAYS`] by default); [`Engine::sweep_trash`] then removes the
//!   bubble for good, and an undeletion is refused after it
//!   ([`Refusal::WorkspaceDropped`]), as is a call that writes a workspace dropped.
//!
//! # The order of writes, and crashes
//!
//! Objects first, then derived values, then index entries, then the state. Nothing is ever
//! undone or deleted, but the bubble of a workspace dropped once its days in the trash are
//! over (see [Bubbles](#bubbles)). So after a crash at any point, or after any error:
//!
//! - every head is a known changeset: the head moves only after its changeset and every
//!   changeset before it in the batch are known, by the transaction that moves it;
//! - every log is a chain that ends at its head: the entry is appended by the transaction
//!   that moves the head, which is conditional on the version the entry starts from;
//! - every index entry names a known changeset, and every changeset a head reaches has its
//!   entry: the entry of a changeset is written once it is known, before the next one of
//!   the batch is made known and before the head moves; a parent found known without its
//!   entry (a creation stopped between the two) gets it before a changeset names it, and so
//!   does a changeset a ref, a tag or an entry of a map is to name;
//! - every ref, tag and entry of a map names a known changeset, with its index entry, and
//!   every log of a ref chains to its head, for the same reasons as a workspace's;
//! - every object a ref reaches is in the permanent store: what a land or a move of a ref
//!   promotes out of a bubble is copied, what a node names before the node, before the
//!   transaction that moves the ref.
//!
//! A crash before the head moves leaves known changesets that nothing names, and perhaps
//! objects and derived values of a changeset not yet known: the same call again finishes
//! the work, since every write is idempotent.
//!
//! # Costs
//!
//! Putting the contents of one call hashes each once, for its id and its git blob id in one
//! pass, reads the records of each, and joins each step of the writes, in the task of the
//! call: a store that groups its writes, as `urd-local` does, makes a few syncs for a
//! thousand contents, where writes one after the other would make thousands. Put again, it
//! reads two records of each and writes nothing.
//!
//! Creating a changeset of `k` changed files reads:
//!
//! - the info of each contents its changes name, once: one record, never the contents,
//!   unless they have no info, which they are read once to heal;
//! - the tree nodes its changes touch, in proportion to `k` and to the depth of the tree,
//!   and it writes as many; those that a changeset earlier in the batch made are read from
//!   memory, not from the store;
//! - a sharded list three times, one node at a time: to check it, to check its files, and
//!   to derive the tree;
//! - a few records of derived values, its parents' among them, and a few keys of the state.
//!
//! Never a number that grows with the tree or with the history. The objects of the
//! changesets of a batch and of their trees are written at the same time: a store that
//! groups its writes, as `urd-local` does, makes a few syncs for a batch, where written one
//! after the other each object would wait for one of its own. Besides the objects, it
//! writes the mappings of each changeset's tree and graph record, one after the other, one
//! transaction per changeset for its index entry, and one that moves the head. A listing reads one node per level to find its
//! place: [`RepoApi::list_dir`] from the top of the changeset's tree, after reading its
//! records, and [`RepoApi::list_tree`] from the directory whose id a listing gave, so that
//! a walk of a whole tree, as a status takes, reads each node of it once.
//! [`RepoApi::root_tree`] gives the id of the top, reading the tree's record alone: a caller
//! that keeps what it found under an id knows, from the id alone, a directory it met before.
//!
//! A put of changesets costs what their creation costs, less the read of the workspace and
//! the transaction that moves its head. Making or moving a ref, or making a tag, is one
//! transaction, after the look that its changeset is known; a move forward reads the graph
//! records [`RepoApi::is_ancestor`] reads, and nothing else. Reading a ref, a tag or a
//! declaration is one read; a page of refs or tags, one scan of the page and one more key. A
//! write of `n` new entries of a map reads the declaration, then the `n` entries at the same
//! time, then the index entries of their changesets at the same time, and is one
//! transaction; reading `n` is `n` reads at the same time, and no transaction. Finding the
//! entries of a prefix is one scan of at most [`MAX_MATCHES`]` + 1` keys.
//!
//! # Changesets by the first digits of their ids
//!
//! A person names a changeset by the first few digits of its id.
//! [`RepoApi::find_changesets`] gives the known changesets whose ids start with a prefix
//! ([`IdPrefix`](urd_types::id::IdPrefix), 1 to 64 hex digits): none, one, or the first
//! [`MAX_MATCHES`] in the order of ids and whether more follow. The ids a prefix names lie
//! together in the order of keys, so the answer is **one scan** of the index `idx/cs/`, of
//! at most [`MAX_MATCHES`]` + 1` keys, whatever the number of changesets. The index lists
//! every changeset a head reaches, and may list a changeset that no head reaches: one known
//! through a lost race or a refused batch is found too. A key of the index that is not an
//! id is damage ([`Damage::IndexKey`]).
//!
//! A prefix of 64 digits is an id, and is looked at as every question looks at a changeset
//! given: known with its index entry or without it. A creation stopped between its
//! records and its index entry leaves a changeset known without it, which a shorter prefix
//! does not find until the call is sent again or a child of it is created (either writes
//! the entry).
//!
//! # History in pages
//!
//! [`RepoApi::history`] gives a range of history, the changesets of some heads and their
//! ancestors but those of others ([`HistoryRange`]), a page at a time, in the order of
//! `urd-graph`: highest generation first, then smaller id, so that a changeset comes after
//! all its descendants. A page holds at most [`MAX_PAGE`] changesets, each with its object,
//! and the **rest** of the page is itself a range: the changesets waiting on the side the
//! range starts from, and the frontier of the side it stops at, brought down to where the
//! page ended. Its size is that of the two frontiers, not of what the pages gave so far: on
//! a line, one changeset a side. A caller keeps nothing between two pages but the rest,
//! and a page asked twice is the same page. A page that ends the range has no rest, even
//! when it is full: the engine takes one more step to know.
//!
//! A side names at most [`MAX_RANGE`] changesets, in a question and in a rest: a history
//! so wide that a rest would name more is refused ([`Refusal::TooWide`]), with the bound,
//! rather than answered with a rest no question could hold.
//!
//! A page of `n` reads its `n` changesets, at the same time, and graph records: those of
//! the changesets given, the parents of each changeset it gives, one step more to know
//! whether the range goes on, and what bringing the excluded side down reads, which
//! `urd-graph` bounds. Nothing that grows with the length of the history: reading a range
//! in pages costs what reading it at once costs, and per page the records of the rest.
//!
//! # Ancestry
//!
//! [`RepoApi::is_ancestor`], [`RepoApi::merge_bases`] and
//! [`RepoApi::first_parent_ancestor`] are the queries of `urd-graph` over the graph records
//! the engine derives for each changeset it knows, and read nothing else: a small multiple
//! of the logarithm of the length of the history, plus, for merge bases, a record per
//! changeset their search takes.
//!
//! The record of a changeset is written once its object and its tree are, so a question
//! takes a changeset given that has a record as known, at no cost. One that has none is
//! [`Error::Unknown`], unless the index says it is known: then it lost its record, which is
//! damage. A record missing below a known changeset, a changeset missing under its record,
//! or a record that contradicts the records it names, is damage too ([`Damage::Derived`]),
//! never an unknown changeset: every ancestor of a known changeset is known. A question
//! that names several changesets names the first unknown one: for a range, the side it
//! stops at first, then the side it starts from, each in its order.
//!
//! # What changed
//!
//! [`RepoApi::file_changes`] gives the changes a changeset lists, as it lists them, and
//! [`RepoApi::changed_files`] the files that differ between the trees of two changesets
//! (or the tree of no file), each added, removed or changed with what each side holds.
//! Both come in pages of at most [`MAX_PAGE`], in the order of paths, and a page starts
//! **after** a path: the next page starts after the last path of the page before, and a
//! caller keeps nothing else. Whether more follow is known, not guessed: a page of exactly
//! the items left says that none follow.
//!
//! A list held in its changeset costs the changeset. A sharded list costs one node per
//! level to find the place of a page, then the nodes of the page. A comparison reads the
//! known changesets' trees from their records, then only the nodes where the two trees
//! differ: in proportion to the files that differ and to the depth of the trees, never to
//! their size, and one node per level of each tree to find the place of a page. The same
//! changeset twice differs in nothing, and costs the look that it is known. A node missing
//! or wrong is damage: of the list ([`Damage::ChangeList`]), or of the comparison, with the
//! side it was found on ([`Damage::Diff`]).
//!
//! # Changesets the repository makes
//!
//! A caller with no checkout, a bot or a server's own command, sends what it wants instead
//! of a changeset, and the repository builds it on the head of the workspace:
//!
//! - [`RepoApi::commit_files`] writes, deletes and copies files ([`Edit`]): the bytes of a
//!   file are sent, at most [`MAX_INLINE_BYTES`] in all, or named by the id of contents
//!   the repository holds. A workspace not there is made, at the [`Base`] the call names.
//! - [`RepoApi::revert`] takes the changes of a changeset back: each file it changed goes
//!   back to its parent's version, against the parent a merge's caller names.
//! - [`RepoApi::graft`] applies the changes of a changeset again, on another line, as a
//!   cherry-pick does. The changeset made keeps the author, the author's time, the message
//!   and the provenance of the one grafted; the repository is its committer
//!   ([`Engine::with_committer`], the committer of its lands too), and its `extra` names
//!   the one grafted under [`GRAFT_FROM`]. Its `extra` is not copied: what the keys of an
//!   import say is true of the commit imported, not of the graft.
//!
//! Each is one changeset, created as a batch of one ([Creating
//! changesets](#creating-changesets)): every check applies, the caller must write each path
//! it changes, and the head moves only if the workspace is at the version expected. The
//! changeset's time is the clock's, and its change id is new, derived from the call and the
//! changeset, so that the same call built again gives the same changeset: a call whose
//! answer was lost, sent again, finds the workspace at the changeset it made and answers as
//! the first did.
//!
//! A call that names a ref lands the workspace onto it once the changeset is made, in the
//! same call, as [`RepoApi::land`] lands it: through the same queue and checks, committed
//! by the same identity ([`Engine::with_committer`]). A land refused answers with its
//! refusal, and leaves the changeset made on the workspace.
//!
//! A revert or a graft merges each file the changeset changed with the head's version.
//! A file the head did not change since takes the changeset's side whole. One the head
//! changed too is merged three ways (the changeset's side against the head, from the base
//! of the change), with the steps of [`urd_text`]'s resolver that run no command and need
//! no syntax, by the rules of the head's `.urdattributes`; the answer ([`Applied`]) names
//! each file merged so, with the steps that settled it. What does not settle is a
//! [`MergeConflict`]: the call is refused with the first [`MAX_CONFLICTS`] of them, having made
//! nothing. A version longer than [`MAX_MERGE_LINES`] lines is not merged.
//!
//! # Amending
//!
//! [`RepoApi::amend`] makes a new version of a changeset of a workspace's stack, the head
//! or one below, keeping its change id: the changeset with the files the call edits ([`Edit`],
//! of the changeset's own tree) or the message it gives, committed by the caller at the
//! repository's time. The changesets above it are rebased onto it, one after the other,
//! each keeping its change id: path by path, as a land rebases a stack onto what landed, the
//! new version in the place of the ref's head and the old one in that of the stack's base. A
//! path that the new version changed, and that a changeset above changes too, is merged as a
//! land merges it, by the steps of the ladder that run no command (with the engine's merger
//! for the syntax-tree step, if it has one); the merge lands in the last changeset above
//! that changes the path. A file that does not settle refuses the whole amend
//! ([`AmendRefusal::Conflicts`]), and nothing moves.
//!
//! Every changeset made is checked as a creation checks it, against the regions read once,
//! and stored with its tree before the transaction; the transaction, on the conditions of
//! the versions of the workspace and of the regions, makes them known, moves the workspace,
//! appends the entry of its log ([`Cause::Amended`](state::Cause::Amended), so that an undo
//! puts the old head back), and records each version under its change id. A lost race
//! leaves the changesets unknown.
//!
//! The versions of a change ([`RepoApi::change_versions`]) are each changeset the
//! repository made of it, in order: by an amend, by the rebase above an amend, by a land.
//! Each says the version it came from, so the first version, the changeset its author made,
//! is the one the first record names. An approval binds to the patch id of a changeset, so
//! a new version with the same file changes (an amend of the message alone, a rebase that
//! merged nothing and copies nothing) keeps the approvals of the old one; attachments of a
//! change are kept under its change id.

/// Whether the engine `$engine` has the deliberate bug `$bug`: always `false` without the
/// feature `bugs`.
#[cfg(feature = "bugs")]
macro_rules! planted {
    ($engine:expr, $bug:ident) => {
        $engine.breaks == $crate::bug::Breaks::Rule($crate::Bug::$bug)
    };
}

/// Whether the engine `$engine` has the deliberate bug `$bug`: always `false` without the
/// feature `bugs`.
#[cfg(not(feature = "bugs"))]
macro_rules! planted {
    ($engine:expr, $bug:ident) => {{
        let _ = &$engine;
        false
    }};
}

mod amend;
mod api;
mod approvals;
mod attach;
mod attest;
mod bubbles;
mod bug;
mod conflicted;
mod create;
mod engine;
mod error;
mod join;
pub mod land;
mod map;
mod merge;
mod name;
mod ops;
mod query;
mod refs;
mod region_copy;
mod region_ops;
mod regions;
mod scope;
pub mod state;
mod withdrawn;
mod workspace;

pub use api::{Amend, AmendMergedFile, Amended, ChangeVersion, VersionCause, VersionsPage};
pub use api::{
    Annotation, Approvals, ApproveBy, Approver, ChangesPage, Counting, Created, FilesPage, Found,
    FoundMapped, HistoryPage, HistoryRange, Listing, LogEntry, LogPage, MAX_APPROVAL_PATHS,
    MAX_APPROVALS, MAX_BATCH, MAX_CALL_BYTES, MAX_ENTRIES, MAX_ITEMS, MAX_LISTING, MAX_MATCHES,
    MAX_PAGE, MAX_RANGE, MAX_RULE_MODELS, MAX_RULE_USERS, Moves, MovesPage, Ref, RefRules,
    RefsPage, RepoApi, Tag, TagChangesetsPage, Tagger, TagsPage, Tested, Workspace, WorkspaceInfo,
    WorkspacesPage,
};
pub use api::{
    Applied, Base, CommitFiles, Committed, Contents, Edit, GRAFT_FROM, Graft, MAX_CONFLICTS,
    MAX_INLINE_BYTES, MAX_MERGE_LINES, MergedFile, Revert,
};
pub use api::{ConflictAt, SyncConflict, SyncOnto, SyncRequest, Synced};
pub use approvals::{MAX_UNCOUNTED, NotCounted, Uncounted};
pub use attach::{
    AttachSubject, Attachment, AttachmentAction, AttachmentHistoryPage, AttachmentKind,
    AttachmentLogEntry, AttachmentLogPage, AttachmentName, AttachmentRefusal, AttachmentVersion,
    InvalidAttachmentKind, InvalidAttachmentName, KeepAttachments, KeptBy, LoggedAttachment,
    MAX_ATTACHMENT_BYTES, MAX_ATTACHMENTS, MAX_REASON, Redacted, RedactedContent, Redaction,
    keep_attachments,
};
pub use attest::{
    About, Attestation, AttestationKind, AttestationLogEntry, AttestationLogPage,
    AttestationRefusal, Attestations, MAX_NOTE, Revoked, Subject,
};
pub use bubbles::{SWEEP_BATCH, TRASH_DAYS};
#[cfg(feature = "bugs")]
pub use bug::Bug;
pub use engine::{Engine, GIT_CACHE_BYTES, Initialised};
pub use error::{
    AmendRefusal, ChangesetRefusal, Damage, Error, Failure, OpenError, RefRulesRefusal, Refusal,
    RegionRefusal, SyncRefusal, Transport, TransportKind,
};
pub use error::{MergeConflict, MergeConflictKind};
pub use land::{
    Conflict, ConflictContext, ConflictHunk, ConflictKind, DEFAULT_MERGE_TIME, DEFAULT_ROUND_MERGE,
    DEFAULT_ROUND_MERGE_FILE, KnownLimits, LAND_ATTEMPTS, LEARN_TIME, LandAnswer, LandLimits,
    LandMember, LandMergedFile, LandMerger, LandOutcome, LandRefusal, LandRequest, Landed, Lander,
    Learnt, MAX_CONTEXT_FILES, MAX_CONTEXT_HUNKS, MAX_HUNK_TEXT, MAX_KNOWN, MAX_KNOWN_BYTES,
    MAX_KNOWN_RESOLUTION, MAX_LESSONS, MAX_MERGE_BYTES, MAX_REFUSED_FILES, MAX_STACK,
    MAX_WHY_MESSAGE, MERGE_ATTEMPTS, NoSyntax, OtherChange, SyntaxFuture, Unapproved,
};
pub use name::{
    InvalidRefName, InvalidSourceId, InvalidSourceIdPrefix, InvalidSourceName,
    InvalidWorkspaceName, RefName, SourceId, SourceIdPrefix, SourceName, WorkspaceName,
};
pub use regions::{
    CopyProgress, MAX_USER_LEN, Region, RegionAccess, RegionChange, RegionLogPage, RegionMap,
    RegionState, is_user_name,
};
/// The info of a content, as [`RepoApi::content_infos`] gives it: re-exported from
/// `urd-derive`, so that a caller names it through this crate.
pub use urd_derive::ContentInfo;
/// The cache of git's ids an engine holds ([`Engine::with_git_cache`]): re-exported from
/// `urd-derive`, so that a caller names it through this crate.
pub use urd_derive::GitIdCache;
/// Why a changeset's tree has no git id, as [`RepoApi::git_tree`] says it: re-exported from
/// `urd-derive`, so that a caller names it through this crate.
pub use urd_derive::NoGitTree;
/// The id of a git object, by which [`RepoApi::contents_of_git_blobs`] finds contents:
/// re-exported from `urd-git`, so that a caller names it through this crate.
pub use urd_git::oid::Oid;
/// The syntax-tree step of the merges of a land, which a [`LandMerger`] gives: re-exported
/// from `urd-text`, so that a caller names it through this crate.
pub use urd_text::SyntaxMerge;
/// What a step of the resolver settled in a file a revert or a graft merged, and the step:
/// re-exported from `urd-text`, so that a caller names them through this crate.
pub use urd_text::{Settled, Step};
