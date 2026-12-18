//! Sharded maps: how a large directory, or a long list of file changes, is cut into objects
//! of a few KiB.
//!
//! A directory is a map from names to entries, and the file changes of a changeset are a map
//! from paths to changes. Stored as one object, a map of a million entries takes tens of MiB,
//! and changing one entry writes all of it again. So a large map is cut into **nodes**, each
//! one object, that form a B-tree whose shape the entries themselves decide (a *prolly
//! tree*). One edit then rewrites a few nodes, and no object passes 64 KiB.
//!
//! The shape has one hard requirement: **it is a function of the entries alone**. The same
//! entries give the same nodes and the same identifiers, whatever edits led to them. Equal
//! subtrees then have equal ids, which is what makes diffs and caches cheap, and what makes a
//! tree id mean "these contents". So the rule below is part of the format, as fixed as the
//! encodings: changing any number in it changes the identifier of every large map.
//!
//! A map small enough for one object stays one object, encoded as it always was.
//!
//! # Terms
//!
//! - An **item** is one element of a node's list: an **entry** at level 0, a **pointer** to
//!   a node of the level below at level 1 and up.
//! - The **size** of an item is the length of its canonical CBOR encoding.
//! - The **key** of an item is a byte string: a tree entry's name or a file change's path, as
//!   their UTF-8 text. The key of a pointer is the key of the first entry below it.
//! - A pointer carries **totals** of the entries below it: their number, the **size of the
//!   entries** (the sum of their sizes), and for a tree the totals of
//!   [`Rollup`](crate::tree::Rollup). Every sum saturates at `u64::MAX`.
//! - Items are sorted as maps are: names bytewise, paths in the order of
//!   [`RepoPath`](crate::path::RepoPath), component by component (not always the order of
//!   their text).
//!
//! # Constants
//!
//! | Name | Value | Meaning |
//! |---|---|---|
//! | [`LIMIT`] | 65,472 | the most bytes of items in one object |
//! | [`MINIMUM`] | 2,048 | no natural cut before a node holds this much |
//! | [`TARGET`] | 8,192 | natural cuts come about this far apart |
//! | [largest item](MapKind::largest_item) | 340 for trees, 8,320 for file changes | an upper bound on the size of one item |
//! | [`THRESHOLD_UNIT`] | ⌊(2⁶⁴ − 1) / 8,192⌋ = 2,251,799,813,685,247 | |
//! | [`ENTRY_ESTIMATE`] | 40 | |
//!
//! # Flat or sharded
//!
//! If the sizes of all the entries of a map sum to at most [`LIMIT`], the map is **flat**:
//! one list, in one object, exactly as small maps have always been encoded. Otherwise it is
//! **sharded**, by the rule below.
//!
//! **A flat limit apart from the limit** (a variant for measuring, which the environment
//! variable `URD_CUT` chooses, with other targets and minimums; trees only): a map is
//! flat when its entries sum to at most the flat limit, or when the cut rule makes one node
//! of them at level 0 (no cut before the last entry). Otherwise it is sharded: its level 0
//! holds two nodes or more, and its root carries more than the flat limit. With the flat
//! limit at [`LIMIT`], as the format has it, the second case never arises, since entries past
//! the limit always hold a forced cut. A flat map past the flat limit is checked for an early
//! cut as a shard is, and a sharded root against the flat limit.
//!
//! # The cut rule
//!
//! The items of a level are scanned in order, from the first. Let `s` be the sum of the sizes
//! of the items of the current node and `n` their number, both counted **after** adding the
//! item `x`. The node ends at `x` if either holds:
//!
//! - **forced:** `s > LIMIT − largest item`;
//! - **natural:** all of
//!   - `s ≥ MINIMUM`,
//!   - `level = 0` or `n ≥ 2`,
//!   - `H(level, key(x)) < THRESHOLD_UNIT × (len(key(x)) + ENTRY_ESTIMATE)`.
//!
//! The next node starts at the next item, and the last node of a level ends where the level
//! ends. Keys are at most [`MAX_KEY_LEN`] bytes, so the product fits in a `u64`
//! ([`threshold`]). [`Cutter`] applies the rule.
//!
//! **The boundary hash** `H(level, key)` is the first 8 bytes, read as a little-endian `u64`,
//! of `blake3::derive_key("urd v1 shard boundary", level ‖ key)`, where `level` is one byte:
//! the construction of every identifier (see [`hash`](crate::hash)), with its own context
//! string ([`boundary_hash`]).
//!
//! Why this rule:
//!
//! - A cut is decided by the key of one item and the size of its node, never by what is
//!   further on: a node can be checked alone, and an edit moves the cuts only from its node
//!   on, until a cut falls on an old one again.
//! - The hash covers the key, not the value: changing a file's contents never moves a cut.
//!   Only a change of an entry's encoded length can, and only through `s`.
//! - `len(key) + 40` estimates the size of an entry from its key, so natural cuts come about
//!   every [`TARGET`] bytes past the minimum, whatever the lengths of the names.
//! - The forced cut bounds every node; the minimum keeps nodes from being tiny; and the
//!   level in the hash makes each level cut differently, though a pointer's key is also a key
//!   of the level below.
//!
//! # Levels
//!
//! Level 0 is the entries. The nodes of level `l` become, in order, the pointers of level
//! `l + 1`, which are cut by the same rule with `level = l + 1`. This stops at the first level
//! above 0 that the rule leaves as a single node: that node is the **root** of a directory,
//! or the **top node** of a list of file changes. Every other node is a **shard**. A level is
//! at most 255.
//!
//! What follows from the rule:
//!
//! - no object holds more than [`LIMIT`] bytes of items: before its last item a node held at
//!   most `LIMIT − largest item` bytes. With its envelope and the heads of its map and list,
//!   no object passes 65,536 bytes;
//! - a sharded map has at least two nodes at level 0, since its entries pass the limit that
//!   bounds one node, and so its root has at least two pointers, which carry more than
//!   [`LIMIT`] bytes of entries;
//! - every node but the last of its level ends at a cut (it is **closed**), and no node
//!   contains a cut before its last item;
//! - above level 0, a closed node holds at least two pointers (a forced cut needs more bytes
//!   than one pointer has), so each level has fewer nodes than the one below, and the depth
//!   grows with the logarithm of the number of entries;
//! - the layout depends only on the entries.
//!
//! # Objects
//!
//! Every node is an object with the envelope of [`object`] (a tag byte, the
//! format version, then canonical CBOR) and the map `{0: [items], 1: level}`. As everywhere,
//! fields are omitted when empty: the level at 0, the list when it has no item.
//!
//! | Object | Tag | Map | Type |
//! |---|---|---|---|
//! | flat tree (as always) | `0x20` | `{0: [entries]}` | [`TreeRoot::Flat`] |
//! | root of a sharded tree | `0x20` | `{0: [pointers], 1: level}`, level ≥ 1 | [`TreeRoot::Sharded`] |
//! | tree shard, level 0 | `0x21` | `{0: [entries]}` | [`TreeShard::Entries`] |
//! | tree shard, level ≥ 1 | `0x21` | `{0: [pointers], 1: level}` | [`TreeShard::Pointers`] |
//! | inline file changes (as always) | `0x10` | field 6 of a changeset | [`FileChanges::Inline`] |
//! | sharded file changes | `0x10` | field 12 of a changeset: the top node's id | [`FileChanges::Sharded`] |
//! | file-change node, level 0 | `0x11` | `{0: [changes]}` | [`FileChangeList::Changes`] |
//! | file-change node, level ≥ 1 | `0x11` | `{0: [pointers], 1: level}` | [`FileChangeList::Pointers`] |
//!
//! A tree id always names a `0x20` object, so it always names a whole directory. Entries are
//! encoded as in a flat tree; a pointer is `[first name, 4, shard id, files, dirs, bytes,
//! count, size]`: its key, a type no entry has, the shard, then its totals, `size` being the
//! size of the entries below it (see [`tree`](crate::tree)). Shards hash in their own domain
//! ([`TreeShardId`](crate::id::TreeShardId)).
//!
//! A sharded list of file changes is named by its top node, of the same type as the nodes
//! below it. Changes are encoded as in field 6, `[path, change]`; a pointer is `[first path,
//! node id, count, size]` (see [`changeset`](crate::changeset)). Nodes hash in their own
//! domain ([`FileChangeListId`](crate::id::FileChangeListId)).
//!
//! The size of the entries that pointers carry tells how large a map is without reading
//! below them: from its root alone, an update knows whether the map became small enough to
//! be flat.
//!
//! # What one object proves
//!
//! An object is decoded alone, without its neighbours. Decoding refuses everything that can be
//! seen to be wrong from the object itself:
//!
//! - what every object checks: canonical CBOR, known fields, sorted and distinct keys, valid
//!   names and paths;
//! - the level: absent means 0; written, it is 1 to 255 ([`ShardError::Level`]);
//! - at level 0 every item is an entry, above it every item is a pointer
//!   ([`ShardError::PointerAtLevelZero`], [`ShardError::EntryAboveLevelZero`]), and a pointer
//!   counts at least one entry ([`ShardError::ZeroCount`]);
//! - a shard or a file-change node is never empty ([`ShardError::Empty`]), and the root of a
//!   sharded tree has at least two pointers ([`ShardError::TooFewPointers`]), which carry more
//!   than [`LIMIT`] bytes of entries ([`ShardError::TooSmall`]): a smaller map must be flat;
//! - the sizes of the items sum to at most [`LIMIT`], in a flat map too
//!   ([`ShardError::TooLarge`], and for inline file changes
//!   [`ChangesetError::InlineTooLarge`]): a
//!   larger map must be sharded;
//! - **no early cut**: in every object but a flat map, scanning the items with the cut rule
//!   from the first, no item before the last ends the node ([`ShardError::EarlyCut`]).
//!
//! **Decoding.** A node is decoded straight from its bytes, in one reading, into the entries
//! or pointers it holds, with every check above made from what that reading sees:
//!
//! - canonical form while reading: a head not the shortest, map keys out of order or unknown,
//!   a list written empty, an item with an element too many or of the wrong type, keys not
//!   strictly increasing are each refused where they are met. What is left has one encoding,
//!   so nothing is encoded again to be compared;
//! - the size of an item is the length of the bytes it was read from, which for a canonical
//!   item is the length of its encoding: the limit, the cut rule and the size of the entries
//!   below a pointer are checked from those lengths, never by encoding the item;
//! - a node is the map `{0: [items], 1: level}`, its level after its items: each item is read
//!   by its own shape, an entry or a pointer, and the level, once read, refuses the wrong
//!   kind. The cut rule, which needs the level, runs over the keys and sizes once the items
//!   are read. That run also tells whether the node ends at a cut, which a reader asks of
//!   every node but the last of its level.
//!
//! It accepts exactly the bytes a reading to a generic CBOR value, then to the node, then
//! encoded again, accepts; the tests hold the two to it.
//!
//! What one object can't show, a reader that walks down from a root checks, with the errors of
//! [`LayoutError`]:
//!
//! - that the bytes it was given hash to the id it asked for;
//! - each pointer against the node it names: the node's level is one below the pointer's, its
//!   first key is the pointer's, and its totals are the pointer's. A node of level 0 sums
//!   them over its entries, measuring the size of each; a node above sums its pointers'
//!   totals;
//! - that every node but the last of its level is **closed**: the cut rule ends it at its last
//!   item. The last node of each level is the one the root reaches through last pointers only;
//! - that a node's keys all come before the first key of the next pointer;
//! - for file changes, what the root of a tree shows alone: that the top node is a node of
//!   pointers, at least two, which carry more than [`LIMIT`] bytes of changes. Its type can't
//!   say it, since a node below the top may hold one pointer and few changes.
//!
//! The root alone shows that a sharded map is too large to be flat, so a lookup, which reads
//! one node per level, refuses a map that should be flat as a whole read does. A whole read
//! has checked, besides, that the root's pointers carry the size of the entries: each
//! pointer carries the size of its node.
//!
//! So reading a whole map checks its whole layout. But the definition is simpler: **a layout
//! is right exactly when building it again from its entries gives the same root**.
//! [`tree::check_layout`](crate::tree::check_layout) and
//! [`changeset::check_file_changes`](crate::changeset::check_file_changes) do exactly that.
//! It is the check a server runs on a sharded map it receives, since two layouts of the same
//! entries would give the same directory, or the same patch, two ids.
//!
//! # Building and reading
//!
//! A builder ([`TreeBuilder`], [`FileChangesBuilder`]) takes the entries in order and gives
//! each finished object to a sink, as a [`NewObject`]; it keeps at most two nodes per level in
//! memory.
//!
//! **Writing.** A node is written straight to its bytes, as decoding reads it: each item is
//! written once, as it comes to its level, into the buffer of its node, and the object is
//! written around those bytes when the node ends. The size of an item, which the cut rule
//! and the limit need, is computed from the lengths of its parts (a head's length follows
//! from its argument), never by encoding the item. The bytes are those of the canonical
//! encoding of the node, so the ids are the encoding's.
//!
//! A reader takes a root and a store. A store does not answer at once: it reads a disk, or a
//! network. So each reader is `async`, and takes a [`Fetch`], which returns the bytes of an
//! object from its hash when it has them; an error of the store passes through untouched, apart
//! from what the reader finds wrong with the objects ([`FetchError`]).
//! [`tree::entries_async`](crate::tree::entries_async) and
//! [`changeset::file_changes_async`](crate::changeset::file_changes_async) walk over the
//! entries, one node at a time; [`tree::lookup_async`](crate::tree::lookup_async) and
//! [`changeset::lookup_file_change_async`](crate::changeset::lookup_file_change_async) find
//! one, reading one node per level; [`Tree::read_async`](crate::tree::Tree::read_async),
//! [`FileChanges::read_async`](crate::changeset::FileChanges::read_async),
//! [`tree::check_layout_async`](crate::tree::check_layout_async) and
//! [`changeset::check_file_changes_async`](crate::changeset::check_file_changes_async) read
//! the whole map. A reader asks for one object at a time, never ahead.
//!
//! [`tree::entries_after_async`](crate::tree::entries_after_async) and
//! [`changeset::file_changes_after_async`](crate::changeset::file_changes_after_async) walk
//! over the entries after a given key, which need not be in the map: what a caller that lists
//! a map a page at a time needs, each page starting after the last key of the page before.
//! Such a walk finds its place as a lookup does, reading one node per level: the root, then
//! in each node the one its pointers name that holds the place, the last whose key is not
//! after the given key. The nodes of the pointers before it end before that key: they hold
//! only keys before the place, and are not read. From there it goes on as a walk from the
//! first key does, and reads what that walk reads for the same entries. So a map read in
//! pages costs what reading it whole costs, and at most one node per level more for each
//! page: in a directory of 100,000 entries, three levels deep, the first entry after a name
//! reads 3 objects, and the whole directory in 100 pages of 1,000 reads 740, 440 read
//! whole. Each node read is checked as a walk checks it, with its place in the layout: whether
//! it is the last of its level, and the first key of the next node of its level, which may be
//! below another parent. What is before its place, such a walk does not read, so it can't see
//! what is wrong there, as a lookup can't.
//!
//! Each has a form without `_async` that takes a function returning the bytes at once, for a
//! caller that has them at hand ([`tree::entries`](crate::tree::entries) is an iterator). It
//! runs the same code: the futures of a store that is always ready are ready at their first
//! poll, so it needs no executor.
//!
//! [`Cutter`] is the rule alone.
//!
//! # Updating
//!
//! [`tree::update`](crate::tree::update) applies edits to a stored tree: it puts or removes
//! entries, and returns the id of the result. It follows one law: **for any stored tree and
//! any edits, the update gives the id that a build of the new entries gives, gives the sink
//! only objects of that build, and does not read the nodes of the old layout that the new
//! one keeps whole**, unless an edit falls in their range. The **range** of a node runs from
//! its first key to the first key of the next node of its level; the last node's has no end.
//!
//! The update walks the old layout from its root, in order, and gives a builder what a build
//! of the new entries would take. A node whose range holds no edit is offered whole, by its
//! pointer, unread. A node an edit falls in is read, checked as a reader checks it, and gone
//! down into; at level 0 its entries go to the builder one at a time, with the edits among
//! them.
//!
//! **The reuse rule.** The builder keeps a node `N` of level `l` whole when, once the nodes
//! it holds back below have gone up, it is at the start of a node on every level from 0 to
//! `l`: no level holds an item of a node not yet ended. Else the update reads `N` and goes
//! down into it. Why a build of the new entries makes `N` there: the cut rule decides each
//! cut from one item's key and the size and count of its node so far, which start at zero at
//! a node's start. At level 0 the build starts a node at the first entry of `N`, and the
//! entries that follow, up to the end of `N`'s range, are `N`'s own: so it cuts where the old
//! build cut, and makes the nodes of level 0 below `N`. Their pointers come to level 1 at the
//! start of a node too, and so on, up to `N` itself. If `N` is closed, the build is at the
//! start of a node on every level up to `l` after it, as it was before; if it is the last of
//! its level, its range has no end, and nothing follows it.
//!
//! The update gives the sink no object it read, and a node made again with the bytes of an
//! old node is always one it read: its first item was reached through it. The root's
//! pointers carry the size of the old entries, and the update measures the entries it
//! replaces, removes and puts, so it knows at the end whether the new map is flat: if it is,
//! the update builds it from all the entries of the old map, which holds at most [`LIMIT`]
//! bytes more than the entries the edits remove. Else the root is a node made, or a node of
//! the old layout kept whole that ends alone on its level: if it holds one pointer, the root
//! is the first node below it with more.
//!
//! **Cost.** With no edits, an update reads the root and nothing else. An edit reads the nodes
//! on its path, one per level, and makes as many again. After an edited node, the cuts of the
//! new layout fall on the old ones again at the first old cut that the new build makes too,
//! by chance the next natural cut: the nodes up to it are read and made again as well. So for
//! a tree of depth `d` and `k` edits, an update reads and makes about `d × k` objects, and
//! fewer when edits share nodes. On a tree of 100,000 entries, of depth 3, one edit reads 3
//! objects and makes 3, and one more of either when it moves a cut; ten edits far apart read
//! and make 15, ten side by side 3. The tests hold every such update to at most `2 × d`
//! objects read, and as many made, per edit.
//!
//! Whatever the edits, an update reads each node of the old layout at most once (twice when
//! the new map is flat, which bounds the old one), and makes each node of the new one at most
//! once: no more than reading the old tree and building the new one. A directory whose cuts
//! never fall on the old ones again costs that much for one edit near its start: one whose
//! names make no natural cut, so that its forced cuts all move, or one whose names all pass
//! the hash test and whose entries all have one size.
//!
//! # Comparing
//!
//! [`tree::diff`](crate::tree::diff) compares two stored directories, and
//! [`tree::diff_files`](crate::tree::diff_files) two stored trees to any depth. They follow two
//! laws:
//!
//! - **the entries**: the items of a comparison of two directories are exactly what comparing
//!   their two lists of entries gives, one per name whose entry differs, in the order of
//!   names. An entry that is a directory on both sides, with two trees, is one item: this
//!   comparison does not go into it;
//! - **the files**: seeing each tree as its set of files, from path to contents, size and
//!   kind, the items of a comparison of two trees are exactly the paths whose file differs or
//!   is on one side only, in the order of paths, component by component. Directories are
//!   never items.
//!
//! A comparison of two trees is the first, applied from the top down. It goes into a
//! directory only where the comparison of the directory above gives its entry, and never into
//! two entries with the same tree, whatever their totals say. A directory on one side only is
//! walked on that side; a file on one side and a directory on the other, at one name, give the
//! file, then the directory's files, as their paths sort. It holds one comparison of
//! directories per level of the path it is at, so its memory grows with the depth of the
//! trees, not their size.
//!
//! **The skipping rule.** A comparison walks both layouts at once, each as a reader walks it,
//! and merges what comes next on each side by key, as two sorted lists of entries are merged.
//! What comes next on a side is an entry, or a pointer to a node not read yet, which stands for
//! the entries below it: they start at its key. A pointer is read when its key is not after
//! what comes next on the other side, the higher node first when two pointers have one key.
//! And when what comes next on both sides is a pointer, at one key, to a node of the same level
//! with the same id, **both are passed over, unread, with all below them**.
//!
//! Why it is right: the same id is the same bytes, so the entries below the two pointers are
//! the same. Both sides are at the start of that node, so these entries come next on both
//! sides, before all the others still to come, which are after them in order. Comparing them
//! gives nothing, and leaves both sides where comparing the rest gives the rest of the items.
//!
//! What follows: in two valid layouts, a node both hold comes next on both sides at once,
//! before either side has gone into it, and is passed over; a node only one of them holds is
//! never below a node passed over, so it is read, once. So **a comparison reads exactly the
//! nodes of each layout that the other does not hold**: nothing when the roots are equal, the
//! two roots otherwise, and below them only where the layouts differ. Each layout is checked
//! as it is read, as a reader checks it; what is passed over is not checked. A comparison of
//! two trees reads, for each directory it goes into, what comparing its two trees reads, and
//! the whole directory on the side that has it alone.
//!
//! **Cost.** Two versions of a directory hold the same nodes but near their differences. The
//! cut rule decides each cut from one item's key and the size and count of its node so far,
//! which start at zero at every node's start. So before a difference both versions cut in the
//! same places. After it, the first cut both make, by chance the next natural cut, puts both
//! at the start of a node at the same entry, and from there they cut alike up to the next
//! difference: they fall into step again a node or two after it. Pointers to the same nodes
//! are the same items, so each level above falls into step the same way. A difference then
//! costs the nodes on its path, one per level on each side, and one more where it moved a cut:
//! for two versions of a directory of depth `d` that differ by `k` entries far apart, about
//! `2 × d × k` objects, fewer when differences share nodes. On a directory of 100,000 entries,
//! of depth 3, one change reads 6 objects, 3 on each side, and 7 when it moves a cut; ten
//! changes far apart read 30, and ten side by side 6. The tests hold one difference to at most
//! `2 × d + 2` objects, and `k` of them to `2 × d × k`.
//!
//! Two directories that share no node are read whole, as are two versions whose cuts never
//! fall in step again (see "Updating"): a directory of 4,000 names that make no natural cut,
//! or of 1,500 names that all pass the hash test with entries of one size, is read whole on
//! both sides for one entry put or removed near its start.
//!
//! A comparison of two trees costs the comparisons of the directories it goes into, which are
//! those on the paths to the files that differ: on a tree of 100,000 files in 1,000
//! directories of 100, one file changed reads 4 objects, the two roots and the two trees of its
//! directory, all flat, and 8 when its directory holds 20,000 files, three levels deep.
//!
//! **Starting after a key.** [`tree::diff_after`](crate::tree::diff_after) gives the items of
//! a comparison after a name. Each side finds its place as a lookup does: in each node it
//! reads on the way down it moves to the pointer whose node holds the place, and the nodes of
//! the pointers before that one, which hold only keys before it, are not read. The heads are
//! then merged by the same rules. Two pointers to the same node at one key, on the way to the
//! place or after it, are passed over unread, as they are from the start: the entries below
//! them from the place on are the same on both sides, and come next on both. A node both
//! layouts hold is read only where one side goes through it to the place and the other side
//! never comes to it, having it before its place. So finding the place reads at most one node
//! per level on each side, and from there the comparison reads what the whole comparison reads
//! for the same items: the first difference after a name of two versions of a directory of
//! 100,000 entries, three levels deep, reads 6 objects, 3 on each side. Read in pages, each starting after the last name of the page before, a
//! comparison reads what it reads whole, and at most one node per level on each side per page.
//! A page that comes back short has looked to the end for more: that is the last one. A page
//! asked for after it would give nothing, and read again what it read past its last item.
//!
//! [`tree::diff_files_after`](crate::tree::diff_files_after) gives the items of a comparison
//! of two trees after a path. In the two directories of each name of the path, from the top
//! down, it starts at that name: the file there, at the path or above it, comes before it and
//! is not given, and the two directories there, if they differ, are compared from the next
//! name of the path, or whole below its last, since every path below it comes after it. What
//! comes after that name in each directory on the way is compared as from the start. So
//! finding the place reads at most one node per level of the two directories of each name of
//! the path, and a page costs that more than its share of the whole. Two trees of 100,000
//! files in 1,000 directories of 100, with one file changed in each directory, compared in 10
//! pages of 100 differences, read 2,042 objects, and 2,002 compared whole: each page after the
//! first reads again the two roots and the two directories of its place, all flat.
//!
//! [`TreeRoot::Flat`]: crate::tree::TreeRoot::Flat
//! [`TreeRoot::Sharded`]: crate::tree::TreeRoot::Sharded
//! [`TreeShard::Entries`]: crate::tree::TreeShard::Entries
//! [`TreeShard::Pointers`]: crate::tree::TreeShard::Pointers
//! [`TreeBuilder`]: crate::tree::TreeBuilder
//! [`FileChanges::Inline`]: crate::changeset::FileChanges::Inline
//! [`FileChanges::Sharded`]: crate::changeset::FileChanges::Sharded
//! [`FileChangeList::Changes`]: crate::changeset::FileChangeList::Changes
//! [`FileChangeList::Pointers`]: crate::changeset::FileChangeList::Pointers
//! [`FileChangesBuilder`]: crate::changeset::FileChangesBuilder

mod build;
mod decode;
mod diff;
mod read;
#[cfg(test)]
mod reference;
#[cfg(test)]
mod tests;
mod update;

use std::cmp::Ordering;
use std::convert::Infallible;
use std::fmt;
use std::future::{self, Future};
use std::num::NonZeroU8;
use std::pin::pin;
use std::sync::LazyLock;
use std::task::{Context, Poll, Waker};

use crate::Hash;
#[cfg(test)]
use crate::cbor::Value;
use crate::cbor::{self, Reader};
use crate::changeset::ChangesetError;
use crate::object::{self, ObjectError, ObjectType};
use crate::path::{MAX_PATH_LEN, PathError};
#[cfg(test)]
use crate::schema::MapBuilder;

pub(crate) use build::{Builder, Built, Kept, Top};
#[cfg(test)]
pub(crate) use decode::first_cut;
pub(crate) use decode::{Decoded, Item, decode};
pub(crate) use diff::Compare;
pub(crate) use read::{AsyncWalk, Start, Walk, lookup, lookup_async, read_object};
pub(crate) use update::update;

/// The most bytes of items in one object: the sum of the sizes of a node's items, and of the
/// entries of a flat map.
///
/// With the envelope and the heads of the map and of the list, an object of this many bytes
/// of items stays under 64 KiB.
pub const LIMIT: usize = 65_472;

/// No natural cut falls before a node holds this many bytes of items.
pub const MINIMUM: usize = 2_048;

/// Natural cuts come about this many bytes of items apart, past the [`MINIMUM`].
pub const TARGET: usize = 8_192;

/// `⌊(2⁶⁴ − 1) / TARGET⌋`: the threshold of the hash test is this times the estimated size of
/// an entry (see [`threshold`]).
pub const THRESHOLD_UNIT: u64 = u64::MAX / TARGET as u64;

/// What the hash test adds to the length of a key to estimate the size of its entry.
pub const ENTRY_ESTIMATE: usize = 40;

/// The context string of the [boundary hash](boundary_hash).
pub const BOUNDARY_CONTEXT: &str = "urd v1 shard boundary";

/// The longest key: a path's longest text. Names are shorter.
pub const MAX_KEY_LEN: usize = MAX_PATH_LEN;

// The product in the hash test fits in a `u64` for every key.
const _: () = assert!(
    THRESHOLD_UNIT
        .checked_mul((MAX_KEY_LEN + ENTRY_ESTIMATE) as u64)
        .is_some()
);

/// The two kinds of sharded map. They follow the same rule, with their own bound on the size
/// of an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MapKind {
    /// The entries of a directory, keyed by name.
    Tree,
    /// The file changes of a changeset, keyed by path.
    FileChanges,
}

impl MapKind {
    /// An upper bound on the size of one item of this map, entry or pointer.
    ///
    /// The largest tree entry is a directory with a 255-byte name and three rollup totals of
    /// 9 bytes each: 320 bytes; the largest pointer, with five totals, 338. The largest file
    /// change is a copy between two paths of 4,096 bytes: 8,283 bytes; the largest pointer,
    /// 4,152. The bounds leave a margin over these.
    pub const fn largest_item(self) -> usize {
        match self {
            Self::Tree => 340,
            Self::FileChanges => 8_320,
        }
    }
}

/// The boundary hash `H(level, key)`: the first 8 bytes, read as a little-endian `u64`, of
/// `blake3::derive_key("urd v1 shard boundary", level ‖ key)`.
pub fn boundary_hash(level: u8, key: &[u8]) -> u64 {
    // The key derived from the context is the same for every hash: it is derived once, and
    // the hasher that holds it is copied for each key, which spares a compression of the
    // context each time. The hash is the one a new hasher gives.
    static BOUNDARY: LazyLock<blake3::Hasher> =
        LazyLock::new(|| blake3::Hasher::new_derive_key(BOUNDARY_CONTEXT));
    let mut hasher = BOUNDARY.clone();
    hasher.update(&[level]);
    hasher.update(key);
    let [b0, b1, b2, b3, b4, b5, b6, b7, ..] = *hasher.finalize().as_bytes();
    u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7])
}

/// The threshold of the hash test for a key of `key_len` bytes:
/// `THRESHOLD_UNIT × (key_len + ENTRY_ESTIMATE)`, or `None` if the key is longer than
/// [`MAX_KEY_LEN`].
///
/// An item whose key `k` has `boundary_hash(level, k) < threshold(k.len())` passes the hash
/// test of a natural cut at `level`: the chance is about `(len + 40) / 8,192`.
pub const fn threshold(key_len: usize) -> Option<u64> {
    if key_len > MAX_KEY_LEN {
        return None;
    }
    THRESHOLD_UNIT.checked_mul((key_len + ENTRY_ESTIMATE) as u64)
}

/// The cut rule, applied to one level of one map, item by item. See the
/// [module documentation](self).
///
/// It needs only the key and the size of each item, never the item itself, and keeps only
/// the size and count of the current node: so it can start at any node start, as an update
/// of a stored map does.
///
/// ```
/// use urd_types::shard::{Cutter, MapKind};
///
/// let mut cutter = Cutter::new(MapKind::Tree, 0);
/// // A node never ends before it holds the minimum.
/// assert_eq!(cutter.push(b"a", 100), Ok(false));
/// assert_eq!((cutter.size(), cutter.count()), (100, 1));
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cutter {
    params: Params,
    level: u8,
    size: usize,
    count: usize,
}

impl Cutter {
    /// A cutter for the items of `level` of a map of `kind`, at the start of a node.
    pub fn new(kind: MapKind, level: u8) -> Self {
        Self::with_params(Params::of(kind), level)
    }

    /// A cutter that applies the rule with other constants (in tests).
    pub(crate) const fn with_params(params: Params, level: u8) -> Self {
        Self {
            params,
            level,
            size: 0,
            count: 0,
        }
    }

    /// Adds the next item of the level, with key `key` and size `size`, to the current node,
    /// and says whether the node ends at it. When it does, the cutter is at the start of the
    /// next node.
    ///
    /// # Errors
    ///
    /// An item the rule does not bound, which no map has: [`ShardError::ItemTooLarge`] if
    /// `size` is over the [largest item](MapKind::largest_item), [`ShardError::KeyTooLong`]
    /// if the key is longer than [`MAX_KEY_LEN`]. The item is then not counted.
    pub fn push(&mut self, key: &[u8], size: usize) -> Result<bool, ShardError> {
        self.push_known(key, size, None).map(|(ends, _)| ends)
    }

    /// [`push`](Self::push), given what the hash test says of `key` at this level if it is
    /// known: an earlier run of the rule over the same key at the same level, with the same
    /// constants, ran it. Gives also what the test said, if the rule needed it here, so that a
    /// later run need not run it again.
    pub(crate) fn push_known(
        &mut self,
        key: &[u8],
        size: usize,
        known: Option<bool>,
    ) -> Result<(bool, Option<bool>), ShardError> {
        let threshold = self.params.check_item(key, size)?;
        self.size += size;
        self.count += 1;
        let forced = self.size > self.params.limit - self.params.largest_item;
        let mut tested = None;
        let ends = forced
            || (self.size >= self.params.minimum && (self.level == 0 || self.count >= 2) && {
                let passes = known.unwrap_or_else(|| boundary_hash(self.level, key) < threshold);
                tested = Some(passes);
                passes
            });
        if ends {
            self.restart();
        }
        Ok((ends, tested))
    }

    /// Starts again at the start of a node.
    pub fn restart(&mut self) {
        self.size = 0;
        self.count = 0;
    }

    /// The level whose items this cutter cuts.
    pub const fn level(&self) -> u8 {
        self.level
    }

    /// The sum of the sizes of the items of the current node.
    pub const fn size(&self) -> usize {
        self.size
    }

    /// The number of items of the current node.
    pub const fn count(&self) -> usize {
        self.count
    }
}

/// The constants of the rule. Always the real ones, except in this crate's tests, which use
/// small ones to make maps of a few dozen entries several levels deep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Params {
    /// [`LIMIT`].
    pub(crate) limit: usize,
    /// The flat limit: a map whose entries fit in it is flat. At most `limit`.
    pub(crate) flat: usize,
    /// [`MINIMUM`].
    pub(crate) minimum: usize,
    /// [`THRESHOLD_UNIT`].
    pub(crate) unit: u64,
    /// [`MapKind::largest_item`].
    pub(crate) largest_item: usize,
}

impl Params {
    /// The real constants for maps of `kind`: for trees, those of the variant `URD_CUT`
    /// names (see [`Cut`]); lists of file changes keep the format's.
    pub(crate) fn of(kind: MapKind) -> Self {
        match kind {
            MapKind::Tree => Cut::chosen().params(kind),
            MapKind::FileChanges => Cut::FORMAT.params(kind),
        }
    }

    /// Checks that the rule bounds an item, and gives the threshold of its hash test.
    pub(crate) fn check_item(self, key: &[u8], size: usize) -> Result<u64, ShardError> {
        if size > self.largest_item {
            return Err(ShardError::ItemTooLarge { size });
        }
        let len = key.len();
        if len > MAX_KEY_LEN {
            return Err(ShardError::KeyTooLong { len });
        }
        // The real constants can't overflow (see `threshold`); the small ones of tests could,
        // with keys longer than any they use.
        self.unit
            .checked_mul((len + ENTRY_ESTIMATE) as u64)
            .ok_or(ShardError::KeyTooLong { len })
    }
}

/// A variant of the constants of the cut rule, for measuring what other constants would
/// give: a flat limit apart from [`LIMIT`], and another [`TARGET`] and [`MINIMUM`].
///
/// The variant is read once, from the environment variable `URD_CUT`: words
/// `flat=<bytes>`, `target=<bytes>` and `minimum=<bytes>`, separated by commas, each
/// optional. Without it, or for what it leaves out, the constants are the format's. It
/// changes the cut of trees only: lists of file changes are written once per changeset, and
/// share no node with another.
///
/// A variant other than the format's changes the id of every tree it shards differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Cut {
    /// The flat limit: a map is flat when its entries fit in it, or when the cut rule makes
    /// one node of them at level 0.
    pub(crate) flat: usize,
    /// [`TARGET`].
    pub(crate) target: usize,
    /// [`MINIMUM`].
    pub(crate) minimum: usize,
}

impl Cut {
    /// The constants of the format.
    pub(crate) const FORMAT: Self = Self {
        flat: LIMIT,
        target: TARGET,
        minimum: MINIMUM,
    };

    /// The smallest target a variant may have: below it, the hash test of a long name could
    /// pass the range of a `u64`.
    const SMALLEST_TARGET: usize = 512;

    /// The variant `URD_CUT` names, read once; the format's without it.
    ///
    /// A variant that does not parse is not one: the format's constants are used, and the
    /// reason is printed once to standard error, so that a measurement can't run with
    /// constants it did not ask for unnoticed.
    pub(crate) fn chosen() -> Self {
        static CHOSEN: LazyLock<Cut> = LazyLock::new(|| {
            let Some(text) = std::env::var_os("URD_CUT") else {
                return Cut::FORMAT;
            };
            match text.to_str().map(Cut::parse) {
                Some(Ok(cut)) => cut,
                Some(Err(error)) => {
                    eprintln!("URD_CUT: {error}; the format's constants are used");
                    Cut::FORMAT
                }
                None => {
                    eprintln!("URD_CUT is not UTF-8; the format's constants are used");
                    Cut::FORMAT
                }
            }
        });
        *CHOSEN
    }

    /// Parses a variant: see [`Cut`].
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let mut cut = Self::FORMAT;
        for word in text.split(',').filter(|word| !word.is_empty()) {
            let (name, value) = word
                .split_once('=')
                .ok_or_else(|| format!("`{word}` is not `name=bytes`"))?;
            let value: usize = value
                .parse()
                .map_err(|_| format!("`{value}` is not a number of bytes"))?;
            match name {
                "flat" => cut.flat = value,
                "target" => cut.target = value,
                "minimum" => cut.minimum = value,
                _ => return Err(format!("`{name}` is not flat, target or minimum")),
            }
        }
        if cut.flat > LIMIT {
            return Err(format!("a flat limit of {} is past the limit", cut.flat));
        }
        if cut.target < Self::SMALLEST_TARGET {
            return Err(format!(
                "a target of {} is below {}",
                cut.target,
                Self::SMALLEST_TARGET
            ));
        }
        if cut.minimum == 0 || cut.minimum > LIMIT {
            return Err(format!(
                "a minimum of {} is not 1 to the limit",
                cut.minimum
            ));
        }
        Ok(cut)
    }

    /// The constants of the rule for maps of `kind` with this variant.
    pub(crate) fn params(self, kind: MapKind) -> Params {
        Params {
            limit: LIMIT,
            flat: self.flat,
            minimum: self.minimum,
            unit: u64::MAX / self.target as u64,
            largest_item: kind.largest_item(),
        }
    }
}

/// An object a builder made, for its caller to store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewObject {
    /// Its type.
    pub ty: ObjectType,
    /// Its identifier, as a plain hash: `ty.hash(&bytes)`.
    pub hash: Hash,
    /// Its bytes.
    pub bytes: Vec<u8>,
}

/// Where a reader gets objects from: a store, which may have to wait for a disk or a network
/// before it answers.
///
/// A reader checks what it is given against the hash it asked for, so a store may give
/// whatever it holds. Each reader of a stored map has a form that takes a `Fetch` and is
/// `async`, and a form that takes a function returning the bytes at once; both run the same
/// code. A reader asks for one object at a time, and only for the ones it needs.
///
/// ```
/// use std::collections::BTreeMap;
/// use std::convert::Infallible;
/// use std::future::{self, Future};
///
/// use urd_types::Hash;
/// use urd_types::shard::Fetch;
///
/// /// Objects in memory, by hash.
/// struct Memory(BTreeMap<Hash, Vec<u8>>);
///
/// impl Fetch for Memory {
///     type Error = Infallible;
///
///     fn fetch(
///         &mut self,
///         hash: Hash,
///     ) -> impl Future<Output = Result<Option<Vec<u8>>, Infallible>> + Send {
///         future::ready(Ok(self.0.get(&hash).cloned()))
///     }
/// }
/// ```
pub trait Fetch {
    /// Why the store failed. Readers pass it through untouched, apart from what they find
    /// wrong with the objects themselves ([`FetchError`]).
    type Error;

    /// The bytes of the object `hash`, or `None` if the store does not have it.
    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Self::Error>> + Send;
}

impl<F: Fetch + ?Sized> Fetch for &mut F {
    type Error = F::Error;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Self::Error>> + Send {
        (**self).fetch(hash)
    }
}

/// Why a reader that takes a [`Fetch`] failed: the store failed, or the objects are missing
/// or wrong. A caller can tell one from the other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchError<E> {
    /// The store failed, with this error, passed through untouched.
    Fetch(E),
    /// The store answered, and what it gave is missing or not a valid layout.
    Read(ReadError),
}

impl<E> From<ReadError> for FetchError<E> {
    fn from(error: ReadError) -> Self {
        Self::Read(error)
    }
}

impl<E: fmt::Display> fmt::Display for FetchError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fetch(error) => write!(f, "fetching an object: {error}"),
            Self::Read(error) => error.fmt(f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for FetchError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Fetch(error) => Some(error),
            Self::Read(error) => Some(error),
        }
    }
}

/// A store that answers at once: a function that has the bytes at hand. The readers that take
/// such a function run the `async` readers with it.
pub(crate) struct Ready<R>(pub(crate) R);

impl<R: FnMut(Hash) -> Option<Vec<u8>>> Fetch for Ready<R> {
    type Error = Infallible;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Infallible>> + Send {
        future::ready(Ok((self.0)(hash)))
    }
}

/// The output of a future whose every wait is on a [`Ready`] store: it is ready at its first
/// poll, so it needs no executor.
pub(crate) fn now<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(output) => output,
        // An `async` function returns `Pending` only when a future it awaits does, and a ready
        // store's never does.
        Poll::Pending => unreachable!("a reader waited on a store that is always ready"),
    }
}

/// The error of a reader whose store can't fail.
pub(crate) fn infallible(error: FetchError<Infallible>) -> ReadError {
    match error {
        FetchError::Fetch(never) => match never {},
        FetchError::Read(error) => error,
    }
}

/// A rule of sharded maps that an item or an object breaks. See the
/// [module documentation](self).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShardError {
    /// A written level that is not 1 to 255: level 0 is written by omitting it.
    Level(u64),
    /// A pointer in a node of level 0, where every item is an entry.
    PointerAtLevelZero,
    /// An entry in a node above level 0, where every item is a pointer.
    EntryAboveLevelZero,
    /// A pointer that counts no entry.
    ZeroCount,
    /// A shard, or a node of a list of file changes, with no item.
    Empty,
    /// The root of a sharded tree with fewer than two pointers.
    TooFewPointers,
    /// Items whose sizes sum to more than [`LIMIT`]: a map this large is sharded.
    TooLarge {
        /// The sum of the sizes of the items.
        size: usize,
    },
    /// The root of a sharded tree whose pointers carry at most [`LIMIT`] bytes of entries: a
    /// map this small is flat.
    TooSmall {
        /// The sum of the sizes of the entries the pointers carry, saturating.
        size: u64,
    },
    /// The cut rule ends the node before its last item.
    EarlyCut {
        /// The position of the item that ends the node, from 0.
        index: usize,
    },
    /// An item larger than the [largest item](MapKind::largest_item) of its map.
    ItemTooLarge {
        /// Its size in bytes.
        size: usize,
    },
    /// A key longer than [`MAX_KEY_LEN`].
    KeyTooLong {
        /// Its length in bytes.
        len: usize,
    },
}

impl fmt::Display for ShardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Level(level) => write!(f, "level {level} is written, but must be 1 to 255"),
            Self::PointerAtLevelZero => {
                f.write_str("a pointer at level 0, where items are entries")
            }
            Self::EntryAboveLevelZero => {
                f.write_str("an entry above level 0, where items are pointers")
            }
            Self::ZeroCount => f.write_str("a pointer that counts no entry"),
            Self::Empty => f.write_str("a node with no item"),
            Self::TooFewPointers => {
                f.write_str("the root of a sharded tree has one pointer or none")
            }
            Self::TooLarge { size } => write!(
                f,
                "items of {size} bytes in all, more than {LIMIT}: a map this large is sharded"
            ),
            Self::TooSmall { size } => write!(
                f,
                "a sharded root over entries of {size} bytes in all, at most {LIMIT}: a map \
                 this small is flat"
            ),
            Self::EarlyCut { index } => {
                write!(
                    f,
                    "the cut rule ends the node at item {index}, before its last"
                )
            }
            Self::ItemTooLarge { size } => {
                write!(
                    f,
                    "an item of {size} bytes, larger than any item of its map"
                )
            }
            Self::KeyTooLong { len } => {
                write!(f, "a key of {len} bytes, more than {MAX_KEY_LEN}")
            }
        }
    }
}

impl std::error::Error for ShardError {}

/// Why a builder refused an entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildError {
    /// An entry whose key does not come after the previous one: entries go in in order, each
    /// key once.
    OutOfOrder {
        /// The previous key, as text.
        previous: String,
        /// The key refused, as text.
        key: String,
    },
    /// An entry the rule does not bound. No valid entry is.
    Item(ShardError),
    /// More than 255 levels. No map that fits in memory has as many.
    TooDeep,
    /// A file change that breaks a rule of changesets.
    Changeset(ChangesetError),
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfOrder { previous, key } => {
                write!(f, "`{key}` comes after `{previous}`, not before")
            }
            Self::Item(error) => write!(f, "invalid entry: {error}"),
            Self::TooDeep => f.write_str("more than 255 levels"),
            Self::Changeset(error) => write!(f, "invalid file change: {error}"),
        }
    }
}

impl std::error::Error for BuildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Item(error) => Some(error),
            Self::Changeset(error) => Some(error),
            Self::OutOfOrder { .. } | Self::TooDeep => None,
        }
    }
}

/// Why a sharded map can't be read back, or is not laid out as the rule says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// The read function has no object with this hash.
    Missing(Hash),
    /// The bytes the read function gave for this hash don't hash to it.
    WrongHash(Hash),
    /// The object with this hash doesn't decode.
    Object {
        /// The object's hash.
        hash: Hash,
        /// Why it doesn't decode.
        error: ObjectError,
    },
    /// The object with this hash decodes, but has no place there in a layout.
    Layout {
        /// The object's hash.
        hash: Hash,
        /// What is wrong.
        error: LayoutError,
    },
    /// Building the map again from its entries failed.
    Rebuild(BuildError),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(hash) => write!(f, "object {hash} is missing"),
            Self::WrongHash(hash) => {
                write!(f, "the bytes given for object {hash} don't hash to it")
            }
            Self::Object { hash, error } => write!(f, "object {hash}: {error}"),
            Self::Layout { hash, error } => write!(f, "object {hash}: {error}"),
            Self::Rebuild(error) => write!(f, "building the map again: {error}"),
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Object { error, .. } => Some(error),
            Self::Layout { error, .. } => Some(error),
            Self::Rebuild(error) => Some(error),
            Self::Missing(_) | Self::WrongHash(_) => None,
        }
    }
}

/// Why an update of a stored map failed. Nothing reached the sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateError<E> {
    /// The store failed, with this error, passed through untouched.
    Fetch(E),
    /// An object of the old layout that the update read is missing, or not where the layout
    /// puts it.
    Read(ReadError),
    /// An edit removes a key that the map does not have.
    Absent {
        /// The key, as text.
        key: String,
    },
    /// An edit whose key does not come after the previous edit's: edits come in order, each
    /// key once.
    OutOfOrder {
        /// The previous key, as text.
        previous: String,
        /// The key refused, as text.
        key: String,
    },
    /// An edit puts an entry the rule does not bound. No valid entry is.
    Item {
        /// The key, as text.
        key: String,
        /// What the rule refuses.
        error: ShardError,
    },
}

impl<E> From<FetchError<E>> for UpdateError<E> {
    fn from(error: FetchError<E>) -> Self {
        match error {
            FetchError::Fetch(error) => Self::Fetch(error),
            FetchError::Read(error) => Self::Read(error),
        }
    }
}

impl<E> From<ReadError> for UpdateError<E> {
    fn from(error: ReadError) -> Self {
        Self::Read(error)
    }
}

impl<E: fmt::Display> fmt::Display for UpdateError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fetch(error) => write!(f, "fetching an object: {error}"),
            Self::Read(error) => error.fmt(f),
            Self::Absent { key } => write!(f, "`{key}` is removed, but is not there"),
            Self::OutOfOrder { previous, key } => write!(
                f,
                "the edit of `{key}` comes after the edit of `{previous}`, not before"
            ),
            Self::Item { key, error } => write!(f, "invalid entry `{key}`: {error}"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for UpdateError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Fetch(error) => Some(error),
            Self::Read(error) => Some(error),
            Self::Item { error, .. } => Some(error),
            Self::Absent { .. } | Self::OutOfOrder { .. } => None,
        }
    }
}

/// One of the two maps a comparison reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    /// The first: what was there before.
    Before,
    /// The second: what is there after.
    After,
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Before => "before",
            Self::After => "after",
        })
    }
}

/// What differs at one key between two maps: what each holds there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change<T> {
    /// Only the second map holds it.
    Added(T),
    /// Only the first map holds it.
    Removed(T),
    /// Both hold it, and they differ.
    Changed {
        /// What the first map holds.
        before: T,
        /// What the second map holds.
        after: T,
    },
}

impl<T> Change<T> {
    /// What the first map holds, if anything.
    pub fn before(&self) -> Option<&T> {
        match self {
            Self::Removed(before) | Self::Changed { before, .. } => Some(before),
            Self::Added(_) => None,
        }
    }

    /// What the second map holds, if anything.
    pub fn after(&self) -> Option<&T> {
        match self {
            Self::Added(after) | Self::Changed { after, .. } => Some(after),
            Self::Removed(_) => None,
        }
    }
}

/// Why a comparison of two stored maps failed. A comparison gives nothing after its first
/// error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffError<E> {
    /// The store failed, with this error, passed through untouched.
    Fetch(E),
    /// An object of one side is missing, or not where the layout of that side puts it.
    Read {
        /// The side of the object.
        side: Side,
        /// What is wrong.
        error: ReadError,
    },
    /// A file of the trees compared has a path longer than [`MAX_PATH_LEN`]: no tree built
    /// from changesets has one. Only comparisons of whole trees give it.
    Path(PathError),
}

impl<E> DiffError<E> {
    /// The error of a reader of `side`.
    pub(crate) fn of(side: Side, error: FetchError<E>) -> Self {
        match error {
            FetchError::Fetch(error) => Self::Fetch(error),
            FetchError::Read(error) => Self::Read { side, error },
        }
    }
}

impl<E: fmt::Display> fmt::Display for DiffError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fetch(error) => write!(f, "fetching an object: {error}"),
            Self::Read { side, error } => write!(f, "{side}: {error}"),
            Self::Path(error) => write!(f, "a file of the trees has no valid path: {error}"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for DiffError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Fetch(error) => Some(error),
            Self::Read { error, .. } => Some(error),
            Self::Path(error) => Some(error),
        }
    }
}

/// How a node that decodes alone breaks the layout around it. See the
/// [module documentation](self).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutError {
    /// The node's level is not one below the level of the pointer to it.
    Level {
        /// The level the pointer implies.
        expected: u8,
        /// The node's level.
        found: u8,
    },
    /// The node's first key is not the pointer's.
    FirstKey,
    /// The node's totals (count, size of the entries, and for a tree the rollup) are not the
    /// pointer's.
    Totals,
    /// The node is not the last of its level, but the cut rule does not end it at its last
    /// item.
    NotClosed,
    /// A key of the node comes at or after the first key of the next pointer.
    OutOfOrder,
    /// The top node of a list of file changes that holds changes (level 0), or pointers that
    /// carry at most [`LIMIT`] bytes of changes: a list this small must be inline. A tree's
    /// root shows it alone ([`ShardError::TooSmall`]).
    Flat,
    /// The top node of a list of file changes with one pointer: the node it names is the
    /// top.
    TooFewPointers,
    /// Building the map again from its entries gives another root.
    Rebuilt,
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Level { expected, found } => {
                write!(
                    f,
                    "a node of level {found} where level {expected} is expected"
                )
            }
            Self::FirstKey => {
                f.write_str("the first key is not the one of the pointer to the node")
            }
            Self::Totals => f.write_str("the totals are not the ones of the pointer to the node"),
            Self::NotClosed => {
                f.write_str("a node that is not the last of its level, but does not end at a cut")
            }
            Self::OutOfOrder => f.write_str("a key at or past the first key of the next node"),
            Self::Flat => f.write_str("a sharded map whose entries fit in one object"),
            Self::TooFewPointers => {
                f.write_str("a top node with one pointer, below which the top node should be")
            }
            Self::Rebuilt => f.write_str("building the map from its entries gives another root"),
        }
    }
}

impl std::error::Error for LayoutError {}

// What the two maps share: the encoding of nodes, the checks of one node, building and
// reading.

/// The field of a node's items.
const ITEMS: u64 = 0;
/// The field of a node's level.
const LEVEL: u64 = 1;

/// The bytes of a node of type `ty`: `{0: [items], 1: level}`, the level omitted at 0, the
/// list when it has no item. Its `count` items take `size` bytes, which `items` writes after
/// the head of the list.
///
/// The object is written once, into a buffer of its exact length: the lengths of its heads
/// are known from `count` and `level`.
pub(crate) fn write_node(
    ty: ObjectType,
    level: u8,
    count: usize,
    size: usize,
    items: impl FnOnce(&mut Vec<u8>),
) -> Vec<u8> {
    let count = count as u64;
    let fields = u64::from(count > 0) + u64::from(level > 0);
    let list = if count > 0 {
        cbor::unsigned_len(ITEMS) + cbor::head_len(count) + size
    } else {
        0
    };
    let level_len = if level > 0 {
        cbor::unsigned_len(LEVEL) + cbor::unsigned_len(level.into())
    } else {
        0
    };
    let len = 2 + cbor::head_len(fields) + list + level_len;
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(&[ty.tag(), object::FORMAT_VERSION]);
    cbor::write_map(&mut out, fields);
    if count > 0 {
        cbor::write_unsigned(&mut out, ITEMS);
        cbor::write_array(&mut out, count);
        items(&mut out);
    }
    if level > 0 {
        cbor::write_unsigned(&mut out, LEVEL);
        cbor::write_unsigned(&mut out, level.into());
    }
    debug_assert_eq!(out.len(), len, "the items are not of the size given");
    out
}

/// The bytes of a node of level 0 of type `ty`, whose entries are `entries`, in order.
pub(crate) fn entries_node<'a, M: Map>(
    ty: ObjectType,
    entries: impl ExactSizeIterator<Item = (&'a M::Key, &'a M::Value)> + Clone,
) -> Vec<u8> {
    let size = entries
        .clone()
        .map(|(key, value)| M::entry_size(key, value))
        .sum();
    write_node(ty, 0, entries.len(), size, |out| {
        for (key, value) in entries {
            M::write_entry(out, key, value);
        }
    })
}

/// The bytes of a node of type `ty` and level `level` above 0, whose pointers are
/// `pointers`, in order.
pub(crate) fn pointers_node<M: Map>(ty: ObjectType, level: u8, pointers: &[M::Pointer]) -> Vec<u8> {
    let size = pointers.iter().map(M::pointer_size).sum();
    write_node(ty, level, pointers.len(), size, |out| {
        for pointer in pointers {
            M::write_pointer(out, pointer);
        }
    })
}

/// The bytes of a node of type `ty`, through a generic value: `{0: items, 1: level}`, the
/// level omitted at 0, the list when it is empty. The reference [`write_node`] is held to.
#[cfg(test)]
pub(crate) fn encode_node(ty: ObjectType, level: u8, items: Vec<Value>) -> Vec<u8> {
    let level = (level > 0).then(|| Value::Unsigned(level.into()));
    let value = MapBuilder::new()
        .list(ITEMS, items)
        .optional(LEVEL, level)
        .build();
    object::encode(ty, &value)
}

/// The size of an item, measured by encoding it: the reference the sizes computed are held
/// to.
#[cfg(test)]
pub(crate) fn encoded_len(value: &Value) -> usize {
    object::encode_value(value).len()
}

/// What a node is, for the rules that depend on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// A whole map in one list: a flat tree, or the inline file changes of a changeset.
    Flat,
    /// The root of a sharded tree: it has a level, and at least two pointers, which carry
    /// more than [`LIMIT`] bytes of entries.
    Root {
        /// The sum of the sizes of the entries the pointers carry.
        entries_size: u64,
    },
    /// Any other node: a tree shard, or a node of a list of file changes.
    Node,
}

/// The sum of the sizes of the entries below `pointers`, as they carry it: saturating, as all
/// totals are, since pointers come from untrusted objects.
pub(crate) fn entries_size<M: Map>(pointers: &[M::Pointer]) -> u64 {
    pointers.iter().fold(0, |sum: u64, pointer| {
        sum.saturating_add(M::entries_size(pointer))
    })
}

/// One of the two sharded maps, as the code they share sees it.
pub(crate) trait Map: Sized {
    /// The type of the object a root id names.
    const ROOT_TYPE: ObjectType;
    /// The type of the other nodes.
    const SHARD_TYPE: ObjectType;
    /// Whether the object a root id names may be a flat map. If not, the map is always
    /// sharded, and its root has a level and at least two pointers.
    const FLAT_ROOT: bool;
    /// The fewest bytes an item takes: what bounds the number of items the rest of an input
    /// can hold, before any is read.
    const SMALLEST_ITEM: usize;

    /// The key of an entry.
    type Key: Ord + Clone + fmt::Display + 'static;
    /// The value of an entry.
    type Value: Clone + 'static;
    /// What a pointer counts of the entries below it.
    type Totals: Copy + Default + PartialEq;
    /// A pointer to a node of the level below.
    type Pointer: Clone + 'static;

    /// The key as bytes, for the hash test.
    fn key_bytes(key: &Self::Key) -> &[u8];
    /// How the keys whose bytes are `a` and `b` compare, in the order of keys.
    fn compare_key_bytes(a: &[u8], b: &[u8]) -> Ordering {
        a.cmp(b)
    }
    /// Writes the encoding of an entry after what `out` holds.
    fn write_entry(out: &mut Vec<u8>, key: &Self::Key, value: &Self::Value);
    /// The size of an entry: the length of its encoding, computed from its parts.
    fn entry_size(key: &Self::Key, value: &Self::Value) -> usize;
    /// The encoding of an entry, as a generic value: the reference.
    #[cfg(test)]
    fn entry_value(key: &Self::Key, value: &Self::Value) -> Value;
    /// The totals of one entry.
    fn entry_totals(value: &Self::Value) -> Self::Totals;
    /// The sum of two totals, saturating.
    fn add(a: Self::Totals, b: Self::Totals) -> Self::Totals;
    /// The number of entries counted.
    fn count(totals: Self::Totals) -> u64;
    /// A pointer to the node `id`, whose first key is `first`, with the totals of the entries
    /// below it and the sum of their sizes.
    fn pointer(first: Self::Key, id: Hash, totals: Self::Totals, size: u64) -> Self::Pointer;
    /// The first key of the node a pointer names.
    fn first(pointer: &Self::Pointer) -> &Self::Key;
    /// The node a pointer names.
    fn id(pointer: &Self::Pointer) -> Hash;
    /// The totals of the entries below a pointer.
    fn totals(pointer: &Self::Pointer) -> Self::Totals;
    /// The sum of the sizes of the entries below a pointer.
    fn entries_size(pointer: &Self::Pointer) -> u64;
    /// Writes the encoding of a pointer after what `out` holds.
    fn write_pointer(out: &mut Vec<u8>, pointer: &Self::Pointer);
    /// The size of a pointer: the length of its encoding, computed from its parts.
    fn pointer_size(pointer: &Self::Pointer) -> usize;
    /// The encoding of a pointer, as a generic value: the reference.
    #[cfg(test)]
    fn pointer_value(pointer: &Self::Pointer) -> Value;
    /// Reads the next item straight from its bytes: an entry or a pointer, as its shape
    /// says, each element checked.
    fn read_item(reader: &mut Reader<'_>) -> Result<Item<Self>, ObjectError>;
    /// Checks what the entries of one node must obey besides the rules of sharded maps.
    fn check_entries(entries: &[EntryOf<Self>]) -> Result<(), ObjectError> {
        let _ = entries;
        Ok(())
    }
    /// Decodes the object a root id names, alone (see [`decode`]).
    fn decode_root(bytes: &[u8], params: Params) -> Result<Decoded<Self>, ObjectError>;
    /// Decodes a node below the root, alone (see [`decode`]).
    fn decode_shard(bytes: &[u8], params: Params) -> Result<Decoded<Self>, ObjectError>;
}

/// An entry of a map: its key and its value.
pub(crate) type EntryOf<M> = (<M as Map>::Key, <M as Map>::Value);

/// A decoded node of a map: entries at level 0, pointers above.
pub(crate) enum Node<M: Map> {
    /// The entries of a node of level 0, or of a flat map.
    Entries(Vec<(M::Key, M::Value)>),
    /// The pointers of a node above level 0.
    Pointers(NonZeroU8, Vec<M::Pointer>),
}

impl<M: Map> Node<M> {
    /// The node's level.
    pub(crate) fn level(&self) -> u8 {
        match self {
            Self::Entries(_) => 0,
            Self::Pointers(level, _) => level.get(),
        }
    }

    /// The key of the first item.
    fn first_key(&self) -> Option<&M::Key> {
        match self {
            Self::Entries(entries) => entries.first().map(|(key, _)| key),
            Self::Pointers(_, pointers) => pointers.first().map(M::first),
        }
    }

    /// The key of the last item.
    fn last_key(&self) -> Option<&M::Key> {
        match self {
            Self::Entries(entries) => entries.last().map(|(key, _)| key),
            Self::Pointers(_, pointers) => pointers.last().map(M::first),
        }
    }

    /// The totals of the entries in and below the node.
    fn totals(&self) -> M::Totals {
        match self {
            Self::Entries(entries) => entries
                .iter()
                .fold(M::Totals::default(), |sum, (_, value)| {
                    M::add(sum, M::entry_totals(value))
                }),
            Self::Pointers(_, pointers) => {
                pointers.iter().fold(M::Totals::default(), |sum, pointer| {
                    M::add(sum, M::totals(pointer))
                })
            }
        }
    }
}
