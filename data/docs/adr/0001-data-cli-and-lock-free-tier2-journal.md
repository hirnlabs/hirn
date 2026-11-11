# ADR 0001: Lock-free Tier 2 journal and the thin CLI boundary

- Status: Accepted
- Date: 2026-11-10
- Context: HIR-84, HIR-92, HIR-94, HIR-100

## Context

`hirn-data` v1 needs one binary that agents and humans can use to query and
edit a project while another process may be editing the same file. Every
mutation must keep Tier 1 (Markdown), Tier 2 (Loro) and Tier 3 (SQLite,
Grafeo, vectors) consistent. The binary must also be a thin adapter: desktop,
agents and the SDK should call the same crate APIs rather than reimplementing
CLI behaviour.

Two problems made the old design unsafe:

1. A document snapshot was written under a fixed temporary name and compacted
   by the writer implicitly. Two processes could overwrite each other's
   snapshot and lose CRDT operations.
2. Each process re-exported its whole op log as an update. When two processes
   merged, list elements could be inserted twice.

## Decision

### Tier 2 journal

- A document is a snapshot at `.hirn/docs/<path>.loro` plus uniquely named
  `.loro.<n>.delta` files.
- `load` replays the snapshot and every visible delta. Loro import is
  idempotent, so replay is safe.
- `save` appends only the operations created since the version this process
  last loaded or saved. A document tracks that version in memory.
- A snapshot is written only when the document has no snapshot yet, or during
  an explicit maintenance compaction.
- Compaction loads the journal, folds the deltas that process actually read
  into a fresh snapshot, and deletes exactly those deltas. A delta appended by
  another process after the load is not in that set and survives.
- Snapshot writes use unique temporary names and an atomic rename.
- SQLite uses WAL, a 5-second `busy_timeout` and `BEGIN IMMEDIATE` for write
  transactions so concurrent writers block instead of failing.
- Cross-process mutation is lock-free. Selector-based writes briefly retry a
  stale-index result so a concurrent writer can finish committing its index.

### CLI boundary

- `hirn-data` is a clap adapter. Command handlers parse input, enforce the
  preview gate, render output and map errors to exit codes.
- All behavior lives in `hirn_data::api`. A mutation still enters
  `DataBackend`, then Loro, then the one flush path.
- `read` and `cat` read Tier 1 only and work before `.hirn/` exists.
- `find`, `query` and `summary` check the `document_files` manifest and the
  schema hash against the index. A stale index fails with a rebuild hint; it is
  never served silently.
- `rebuild` imports Markdown byte-preservingly. It keeps vector rows whose
  `blake3` chunk hash still matches, and only clears text-derived rows.
- Multi-file mutations preview and require a TTY confirmation or `--apply`.
  Non-interactive runs without it exit 1.
- `watch` is maintenance only. It indexes external edits: a document with
  existing CRDT state is merged, flushed and released; a cold document is parsed
  directly. It updates indices, compacts deltas, checkpoints WAL and embeds
  pending chunks. It is not a network host.

## Alternatives considered

### A local lock file

A lock file around load/mutate/save is simple and would also prevent
compaction races. It was rejected because it serialises all writers, adds a
stale-lock failure mode, and is exactly the bottleneck the local-first design
avoids. The unique-delta journal gives merge semantics without a lock.

### Compare-and-swap on the snapshot

A writer could read the snapshot generation, compute a new snapshot, and swap
only if the generation is unchanged. This avoids lost updates but turns every
contention into a retry loop, and it still serialises the expensive snapshot
path. Deltas are cheaper and merge through Loro.

### Re-export the whole op log on every save

This was the original behavior. It is simple, but two fresh processes export
overlapping history; merging can duplicate movable-list elements. Exporting
only the delta since the loaded version is the smallest correct unit.

### A daemon or RPC host in v1

A single long-lived writer would centralise serialisation, but it adds a
lifecycle, a socket and a failure mode that the desktop and agent surfaces do
not need yet. v1 stays process-per-command. Network sync and a host mode are
deferred.

## Consequences

- Concurrent CLI edits merge without a lock and without losing operations.
- Deltas accumulate until `watch` or an explicit maintenance pass compacts
  them. That is a bounded, visible cost and keeps short-lived commands simple.
- A crashed writer may leave an unreferenced delta or temporary file.
  `doctor` reports them; `watch` startup can rebuild recoverable drift.
- The public API is the product surface. The CLI can change independently, and
  other clients get the same consistency and preview semantics.
