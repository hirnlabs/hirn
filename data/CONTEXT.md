# Data Context

The persistence management subsystem managing the local-first storage hierarchy (canonical Markdown files, a Loro CRDT overlay, and derived SQLite and Grafeo indices).

## Language

**Canonical Storage (Tier 1)**:
The primary source of truth stored as human-readable files (Markdown, JSON) directly on the file system.

**Collaboration Layer (Tier 2)**:
Binary CRDT overlay (Loro) that tracks live collaborative state and coordinates sync. Persisted in `.hirn/` within the project root.

**Queryable Indices (Tier 3)**:
A multi-modal index layer derived from Tier 1 and Tier 2, containing SQLite (`.hirn/index.db` with typed views, FTS5 full-text, and `sqlite-vec` embeddings) and Grafeo (`.hirn/graph.grafeo` for openCypher/GQL graph traversal).

**Grafeo**:
The local-first embedded pure-Rust graph database engine for modeling entity relationships, wikilinks, and multi-hop graph queries. Persisted at `.hirn/graph.grafeo`.

**Type Folder**:
A directory within the project root defining an entity type, containing a `schema.toml` configuration governing its frontmatter schema and validation. Generates an automatic derived read-only SQLite view (`type_<name>`) with a partial index on `properties` for every declared property.

**Block**:
An element within the document's `blocks` `LoroMovableList` containing `{ id, kind, text, meta }` with a unique `nanoid`.

**Node Handle**:
The stable 3-tuple `(doc_path, block_id, property_key)` referencing a specific document, block, or frontmatter property across tiers and queries.

**Tier Sync Cycle**:
The runtime loop coordinating Tier 1 (Markdown), Tier 2 (Loro CRDT), and Tier 3 (Indices): 300 ms watcher debounce, a host-run 500 ms write-back flush, immediate in-memory SQLite sync, and version-vector-preserving snapshot compaction.

**Pluggable Sync Transport**:
The network abstraction exchanging encrypted Loro delta updates (`doc.export(updates(&vv))` / `doc.import(&bytes)`) across peers via WebSockets, encrypted relay server, or P2P WebRTC data channels, with Tauri and Flutter channels handling webview sync.
