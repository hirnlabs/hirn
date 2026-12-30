# Data Context

Local-first persistence subsystem: canonical Markdown files, a Loro CRDT overlay, and derived SQLite and Grafeo indices.

## Language

**Canonical Storage (Tier 1)**:
Source of truth stored as human-readable files (Markdown, `schema.toml`) directly on the filesystem.

**Collaboration Layer (Tier 2)**:
Loro CRDT overlay persisted in a dedicated SQLite WAL database (`.hirn/crdt.db`), separate from disposable Tier 3 indices. Stores per-document CRDT state keyed by immutable **Document ID** (`doc_uuid` / `DocId`) for every Markdown file initialized, rebuilt, or watched, alongside the reserved `__manifest__` **Project Manifest** row.

**Queryable Indices (Tier 3)**:
Derived, recomputable indices built from Tier 1 at rest and Tier 2 for open/changed documents: SQLite (`.hirn/index.db`: typed views, contentless FTS5, optional host-provided `sqlite-vec` embeddings local per device) and Grafeo (`.hirn/graph.grafeo`: openCypher/GQL graph traversal).

**Grafeo**:
Embedded pure-Rust graph database engine modeling relationships, wikilinks, and multi-hop queries. Persisted at `.hirn/graph.grafeo`.

**Type Folder**:
Directory defining an entity type via `schema.toml` frontmatter rules. Generates a read-only SQLite view (`type_<name>`) with a partial index on `properties` per declared property.

**Block**:
Element of a document's `blocks` `LoroMovableList` (`{ id, kind, text, meta }`) with a 10-character id. Open documents mint ids via Loro; cold parses derive deterministic ids from kind, text and occurrence (explicit `<!-- ^id -->` wins).

**Node Handle**:
Stable 3-tuple `(doc_path, block_id, property_key)` referencing a document, block, or frontmatter property across tiers and queries.

**Tier Sync Cycle**:
Runtime loop coordinating Tier 1, Tier 2, and Tier 3: 300 ms watcher debounce, host-run 500 ms write-back flush, pre-write `DocPath`-keyed `EchoGuard` suppression, `schema.toml` reload on schema changes, immediate in-memory SQLite sync, `DataEvent` emission, and atomic snapshot compaction.

**Document Delta**:
Incremental Loro update appended to `.hirn/crdt.db`. Deltas replay idempotently and fold atomically into a snapshot (with any out-of-order pending updates) past compaction thresholds, on close, or during maintenance.

**Data CLI**:
`hirn data` subcommand (hosted by the `agent` / `hirn` CLI crate) — a thin adapter over `hirn_data::api` and `DataBackend` for agents and humans.

**Index Freshness**:
Invariant that Tier 3 reflects Tier 1 at rest. A manifest (`mtime_ns`, size, `blake3`) plus schema hash detects drift; missing or stale indices fail with a rebuild hint instead of serving silently.

**Byte-Preserving Import**:
Importing canonical Markdown into Tier 2 and Tier 3 without rewriting source files. Only explicit mutations rewrite Tier 1.

**Preview Gate**:
Multi-document mutations display planned changes and require confirmation or `--apply` before writing.

**Rebuild**:
Re-deriving Tier 3 from Tier 1 while keeping Tier 2 CRDT state. Ensures every Markdown file exists in `.hirn/crdt.db`, folds disk edits into CRDT history, releases docs from memory, and preserves embeddings by chunk hash.

**Watch**:
Maintenance process that converges Tier 1, Tier 2 and Tier 3 by folding external edits through `.hirn/crdt.db`, updating indices, checkpointing WALs, and releasing documents from memory. Not a network host.

**Project Manifest**:
CRDT document (`__manifest__`) stored in `.hirn/crdt.db` with separate `LoroMap("docs")` (Markdown documents keyed by `DocId` with `VersionVector` tombstones) and `LoroMap("assets")` (`schema.toml` and binary assets keyed by `DocPath` with `blake3` hash tombstones).

**Document ID**:
Immutable 16-character nanoid (`DocId`, `doc_uuid`) strictly internal to Tier 2 (`.hirn/crdt.db`, `__manifest__`, and sync hooks). Public APIs, CLI, JSON-RPC, `NodeHandle`, and Tier 3 remain keyed by `DocPath`.

**Tombstone**:
Monotonic delete marker inside the Project Manifest. Markdown tombstones store per-peer encoded `VersionVector`s (edit wins when the merged tombstone VV does not include `doc_vv`). Asset/schema tombstones store per-peer `blake3` digests (a new content hash wins over an old hash delete).

**Conflict Copy**:
Materialized copy `<stem> (conflict <id8>).<ext>` created when two divergent Markdown documents collide on the same case-folded path after both have complete snapshots (`pending_updates` empty). Byte-identical duplicates tombstone the larger `DocId` instead.
