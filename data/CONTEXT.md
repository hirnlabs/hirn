# Data Context

The persistence management subsystem managing the local-first storage hierarchy (canonical Markdown files, a Loro CRDT overlay, and derived SQLite and Grafeo indices).

## Language

**Canonical Storage (Tier 1)**:
The primary source of truth stored as human-readable files (Markdown, JSON) directly on the file system.

**Collaboration Layer (Tier 2)**:
Binary CRDT overlay (Loro) that tracks live collaborative state and coordinates sync. Persisted in `.hirn/` only for documents that are open, subscribed or changed; untouched Markdown has no Loro state at rest.

**Queryable Indices (Tier 3)**:
A multi-modal index layer derived from Tier 1 at rest and Tier 2 for open or changed documents, containing SQLite (`.hirn/index.db` with typed views, contentless FTS5 full-text, and `sqlite-vec` embeddings) and Grafeo (`.hirn/graph.grafeo` for openCypher/GQL graph traversal).

**Grafeo**:
The local-first embedded pure-Rust graph database engine for modeling entity relationships, wikilinks, and multi-hop graph queries. Persisted at `.hirn/graph.grafeo`.

**Type Folder**:
A directory within the project root defining an entity type, containing a `schema.toml` configuration governing its frontmatter schema and validation. Generates an automatic derived read-only SQLite view (`type_<name>`) with a partial index on `properties` for every declared property.

**Block**:
An element within the document's `blocks` `LoroMovableList` containing `{ id, kind, text, meta }` with a unique 10-character id. Open documents mint ids through Loro; a cold parse derives a deterministic id from kind, text and occurrence.

**Node Handle**:
The stable 3-tuple `(doc_path, block_id, property_key)` referencing a specific document, block, or frontmatter property across tiers and queries.

**Tier Sync Cycle**:
The runtime loop coordinating Tier 1 (Markdown), Tier 2 (Loro CRDT), and Tier 3 (Indices): 300 ms watcher debounce, a host-run 500 ms write-back flush, immediate in-memory SQLite sync, and version-vector-preserving snapshot compaction.

**Document Delta**:
An incremental Loro update appended after the last saved version. Deltas have unique names, replay idempotently, and are folded into a snapshot only by explicit maintenance. Concurrent local writers merge without a lock.

**Data CLI**:
The `hirn-data` binary and the shared command layer it calls. A thin adapter over the data crate APIs, usable by agents and humans.

**Index Freshness**:
The invariant that Tier 3 reflects Tier 1 at rest. A manifest of file mtime, size and `blake3` hash plus the schema hash detects drift. A missing or stale index is reported with an actionable rebuild path, never served silently.

**Byte-Preserving Import**:
Importing canonical Markdown into Tier 2 and Tier 3 without rewriting the source files. Only explicit mutations rewrite Tier 1.

**Preview Gate**:
A mutation affecting more than one document displays its planned changes and requires confirmation or an explicit apply before writing.

**Rebuild**:
Re-deriving Tier 3 from Tier 1. Cold files are parsed without creating Loro state. Embeddings for unchanged chunks are preserved by content hash.

**Watch**:
The maintenance process that keeps Tier 1, Tier 2 and Tier 3 converged and the index current. It indexes cold files without Loro, merges documents that already have CRDT state, then releases them. It is not a network host.

**Pluggable Sync Transport**:
The network abstraction exchanging encrypted Loro delta updates (`doc.export(updates(&vv))` / `doc.import(&bytes)`) across peers via WebSockets, encrypted relay server, or P2P WebRTC data channels, with Tauri and Flutter channels handling webview sync.
