# ADR 0002: Lazy Loro state and one copy of block text

- Status: Accepted
- Date: 2026-11-11
- Context: storage footprint of `.hirn` on a local vault

## Context

The v1 layout wrote a Loro snapshot for every Markdown file during `init`, and
duplicated block text in three places: `blocks`, the normal FTS5 content table,
and the `blocks_fts_map` rowid map. A small vault still spent most of its
`.hirn` budget on state that nothing had edited. The immediate concern is disk,
not RAM: `index.db` was the largest file, and `.loro` snapshots grew with edit
history even when a note was never opened.

At the same time, open and subscribed documents will eventually sync over the
network, including offline edits that can conflict. Removing Loro from that hot
path would trade disk for a correctness problem.

## Decision

### Cold documents are indexed directly

- Tier 1 Markdown is authoritative at rest. `init`, `rebuild`, `watch` and
  embedding derive a cold file through the Tier 1 parser and write Tier 3
  directly.
- Loro is opened only for a document that is loaded, subscribed, moved or
  mutated. Its snapshot and deltas still persist, so a later open or offline
  merge has history.
- `watch` releases a merged document immediately after the event. It does not
  accumulate open documents.
- `rebuild` still loads a document that already has Loro state, folds a closed
  file edit into it and saves the result. It does not create state for the rest.

### The first open is a shared base

Two processes can open the same cold document at the same time. The first
writer publishes a fully written snapshot with an atomic hard link. The loser
reloads that snapshot and folds its file in if needed, so both processes mutate
one CRDT history instead of writing independent snapshots.

### Cold block ids are deterministic

- A cold parse derives a 10-character id from `blake3(kind, text, occurrence)`.
  An explicit `<!-- ^id -->` anchor still wins, because it is a link target that
  must survive edits.
- The same unchanged block keeps its id across rebuilds. Editing a cold block
  changes its id, which is correct: there is no CRDT identity to preserve.
- Open documents keep the ids minted by Loro while they are open.

### SQLite stores text once

- `blocks.id INTEGER PRIMARY KEY` is a surrogate row key; `block_id` remains a
  unique attribute for handles, vectors and the graph.
- `blocks_fts` is contentless (`content = ''`, `contentless_delete = 1`) and
  keyed by `blocks.id`. Search joins back to `blocks` for text and the handle.
- `blocks_fts_map` is removed. Deletes and per-document replacement are indexed
  through `blocks.id` instead of scanning the FTS table.
- The index remains derived. An old `blocks` schema is detected on open, the
  derived tables and vector rows are dropped, and a rebuild recreates them.

## Alternatives considered

### Keep one Loro snapshot per file

This preserves stable ids everywhere and needs no cold parser changes, but it
is exactly the disk cost this ADR removes. Loro cannot garbage-collect history
that may still be needed for a future merge, so deleting snapshots later would
also discard that history.

### Remove block ids from the cold index entirely

This is the smallest index, but it changes `NodeHandle`, search results, vector
keys and the graph, and makes a cold block locator session-scoped. Deterministic
ids keep the public shape while storing the id once.

### Keep the normal FTS5 content table

It is simpler and supports `snippet()` without a join, but it stores the text a
second time. Contentless FTS plus a join is enough for BM25 and result text.

## Consequences

- A vault that is imported but not edited has no `.loro` directory entries.
- `index.db` no longer holds block text twice, and the map table and its index
  are gone.
- A one-time upgrade from the old schema drops vectors and the freshness
  manifest. `doctor` reports a stale index and `rebuild` re-embeds.
- Cold handles are stable while the block text is unchanged. A cold block edit
  changes its id; open/subscribed documents retain CRDT ids and conflict
  handling.
- The first-open race is resolved without a lock; the common case is one
  snapshot write and one atomic link.
