# Data

Persistence layer for Hirn (`hirn-data`): canonical Markdown files, a Loro CRDT overlay, and fully derived, recomputable indices.

## Storage Hierarchy

- **Tier 1 — Canonical Storage**: source of truth. CommonMark + GFM files with YAML frontmatter on disk. Type folders containing `schema.toml` declare frontmatter schemas; `hyalo-core` parses and validates them.
- **Tier 2 — Collaboration Layer (Loro)**: Loro CRDT state persisted in `<project>/.hirn/crdt.db` (SQLite WAL, separate from disposable Tier 3 `index.db`), keyed by immutable `doc_uuid` (`DocId`, 16-character nanoid) plus the reserved `__manifest__` Project Manifest row.
  - **Project Manifest (`__manifest__`)**: two separate root maps — `LoroMap("docs")` for Markdown entries keyed by `DocId` (with per-peer encoded `VersionVector` tombstones, edit-wins-over-delete) and `LoroMap("assets")` for `schema.toml` and binary asset metadata keyed by `DocPath` (with `blake3` hash and per-peer hash tombstones — zero binary payloads in Loro).
  - **Eager creation & compaction**: `init`, `rebuild` and `watch` eagerly ensure every Markdown file has CRDT state (folding disk edits into existing history) and release unsubscribed documents immediately. Saves append incremental deltas and compact atomically using full `ExportMode::Snapshot` plus `pending_updates` past 32 deltas / 64 KiB, on `close`, or during `watch`. First-open races coordinate atomically via `INSERT OR IGNORE` in `.hirn/crdt.db`.
  - **Write-back & external edits**: writes patch frontmatter in place when the body is unchanged, replace otherwise via an atomic temp file, and register a pre-write `DocPath`-keyed `EchoGuard` so watcher events from self-writes are suppressed. External edits diff into CRDT ops using `LoroText::update` / `update_by_line` intra-block merge with `>= 0.5` gap similarity so concurrent edits merge while preserving explicit `"anchored": true` blocks. The watcher also monitors `schema.toml` changes (triggering reload) and detects hash-paired renames.
- **Tier 3 — Queryable Indices**: fully derived and recomputable; SQL is read-only, no app-authored tables, no migrations.
  - `<project>/.hirn/index.db` (SQLite): `documents`, `properties`, generated `type_<name>` views with partial indexes per declared property, single-copy `blocks`, contentless `blocks_fts` (FTS5, BM25) joined on `blocks.id`, and optional `vec_blocks` (`sqlite-vec`, created lazily with host-configured dimensions). Cold parses derive a deterministic 10-character block id from kind, text and occurrence; anchored blocks keep `<!-- ^id -->`. `document_files` tracks `mtime_ns`, size and `blake3` hash; `index_meta` tracks the schema hash and optional embedding spec. `IndexDb` is `Clone` over one shared connection.
  - `<project>/.hirn/graph.grafeo` (Grafeo): `:Document` and `:Block` nodes, `:LINKS_TO` edges from `[[wikilinks]]`, typed frontmatter reference edges, and ghost nodes for unresolved targets.

## Write Path

All writes go through the Markdown/Loro mutation API (`data.doc.*`, `data.mutate`); Tier 3 is derived from it. `DataBackend::rebuild_index` re-derives the index from Markdown on disk.

`hirn-data` is a pure library crate. Its thin clap CLI adapter lives in `agent/` as `hirn data`, calling `hirn_data::api` and `DataBackend` without writing Markdown, Loro or SQLite directly. Desktop, agents and the SDK call the same crate APIs without spawning the binary.

## Layout

```text
<project>/
  <type-folder>/schema.toml      type definition and frontmatter rules (hash-tracked in __manifest__)
  <type-folder>/*.md             Tier 1 canonical Markdown
  <assets>                       binary assets (metadata & blake3 hash only in __manifest__)
  .hirn/crdt.db                  Tier 2 Loro CRDT docs (keyed by doc_uuid) & __manifest__ (WAL)
  .hirn/index.db                 Tier 3 SQLite: views, FTS5, optional vectors
  .hirn/graph.grafeo             Tier 3 Grafeo graph
```

## CLI

The CLI is hosted by `agent/` as the `hirn data` subcommand (`hirn-data` itself is a pure library crate).

Global flags: `--project PATH`, `--json`, `--log-level error|warn|info|debug`.

```sh
hirn data init
hirn data read notes/01-first.md --lines 1:40
hirn data find 'embedded OR storage' --type notes --tag alpha --json
hirn data query 'SELECT * FROM type_notes' --json
hirn data set --property status=done --where 'priority>=2'
hirn data mv notes/01-first.md notes/01-renamed.md
hirn data lint --fix
hirn data rebuild
hirn data doctor
hirn data watch
```

| Command | Behaviour |
| --- | --- |
| `init [--dir PATH] [--type NAME]` | Create `.hirn/`, byte-preservingly import Markdown, discover schemas and build indices. Idempotent. |
| `read <doc> [--lines A:B] [--limit N]` | Tier 1 only; 1-based inclusive lines, frontmatter included. Works without `.hirn/`. |
| `cat <doc>` | Raw whole file. Works without `.hirn/`. |
| `new --type T [--file PATH] [--var k=v] [--title T] [--placeholders]` | Render a type's filename and frontmatter template. Strict on required values. |
| `find [QUERY] [--property F]... [--tag T]... [--type T] [--glob G] [--filenames-only]` | Hyalo boolean text (`AND`, `OR`, `-term`, phrases, prefixes) plus property filters (`status=todo`, `priority>=3`, `!archived`). |
| `query <SQL-or-Cypher> [--sql\|--graph] [--param k=v]... [--csv]` | Read-only. Infers graph for `MATCH`/`OPTIONAL`/`CALL`/`RETURN`/`UNWIND` without `SELECT`. Warns above 1000 rows unless `--all`. |
| `set --property k=v ... [QUERY] [--where F]... [selectors]` | Schema-aware frontmatter update. `--string` forces text; `--apply` confirms multi-file writes; `--continue-on-error` keeps going. |
| `mv <from> <to>` | Move one file and rewrite inbound wikilinks, Markdown links and frontmatter link properties. |
| `lint [paths...] [--type T] [--rule R] [--fix]` | Schema, mdbook-lint and HYALO rules. Findings exit 1; fixes go through CRDT. |
| `summary` | Counts, types, properties, tags, tasks, links, orphans, dead-ends, status distribution, recent files and freshness. |
| `rebuild` | Re-derive indices from Markdown, ensuring Loro state in `.hirn/crdt.db` and folding disk edits into CRDT history. Keeps existing embeddings whose `blake3` chunk hash matches. |
| `doctor` | Check freshness, orphaned `.hirn/crdt.db` entries/deltas, vector coverage and schema errors. Exit 1 when unhealthy. |
| `watch [--once] [--rebuild\|--no-rebuild] [--debounce MS] [--flush-interval MS] [--maintenance-interval SECS] [--live]` | Maintenance only: fold external edits through `.hirn/crdt.db`, flush, compact deltas and checkpoint WALs. Releases docs unless `--live`. |

`watch` is not the live collaboration path. Hosts should track subscribed open documents, apply disk edits with `apply_external_edit`, import remote CRDT updates with `apply_remote_doc_updates` / `apply_remote_manifest_updates`, and release only on unsubscribe. `--live` is a debug shortcut.

`find`, `query` and `summary` refuse a missing or stale index and print the `rebuild` hint. `read` and `cat` need no index.

Single-file mutations apply immediately. Multi-file `set`, `mv` and `lint --fix` preview and require TTY confirmation or `--apply` (otherwise exit 1). Exit codes: `0` success, `1` user error / findings / unapplied preview, `2` internal or consistency failure.

Logs go to stderr as text. `DEBUG` logs Loro changes (doc path, op, block ids, version vector). `INFO` logs file adds/moves, count changes, rebuilds and flushes. Network transport, framing and E2EE live outside `hirn-data` (see **Boundary with `hirn-sync`** below).

## RPC & Library Surface

`rpc::RpcServer` exposes JSON-RPC 2.0 over any transport (Tauri IPC, Flutter channels, WebSockets):

| Method | Purpose |
| --- | --- |
| `data.doc.load` | Frontmatter, ordered blocks, and a `NodeHandle` per block |
| `data.doc.moveBlock` | Reorder blocks through `LoroMovableList` |
| `data.doc.swapBlocks` | Swap two blocks by index through `LoroMovableList` |
| `data.doc.rename` | Move a file, keeping block ids and Tier 3 references |
| `data.doc.delete` | Remove the file, its CRDT state, and its index rows |
| `data.doc.changeType` | Move into another type folder; reports violations against the target type |
| `data.query` | `sql`, `graph` (openCypher), `text` (BM25), or `vector` (float array only) |
| `data.retrieve` | Optional hybrid retrieval (`Keyword`, `Semantic`, or `Hybrid` with RRF fusion, metadata pre-filters, optional `context_window`, optional 1-hop `expand_graph`) |
| `data.lint` | Schema, mdbook-lint and HYALO rules over one document |
| `data.mutate` | `set`, `delete`, `append` against a `NodeHandle` |
| `data.subscribe` / `data.unsubscribe` | Register for re-emission after a CRDT op |

`RpcServer::drain_notifications` emits subscription notifications for local RPC mutations and also forwards `ExternalDisk` / `RemoteSync` `DataEvent`s (including `ConflictCreated`) without duplicating RPC-initiated `Local` mutations.

Rust library entry points:

- `hirn_data::api` free functions (no open backend required): `init_project`, `read_file_range_at`, `cat_file_at`, `doctor_at`.
- `DataBackend` core, index & embedding methods (including `api/*` impl blocks): `find`, `find_for_write`, `query_sql`, `query_sql_named`, `query_graph`, `summary`, `doctor`, `set_properties`, `new_document`, `move_with_links`, `lint_project`, `lint_fix`, `import_project`, `rebuild_index`, `check_freshness`, `ensure_fresh`, `compact_storage`, `embedding_spec`, `configure_embeddings`, `clear_embeddings`, `pending_embedding_chunks`, `store_embeddings`, `embed_with`, `query_vectors`, `retrieve`.
- `DataBackend` sync & event hooks (synchronous, byte-level, `DocId` stays internal to Tier 2): `drain_events`, `set_change_callback`, `clear_change_callback`, `manifest_version_vector`, `export_manifest_snapshot`, `export_manifest_updates`, `apply_remote_manifest_updates`, `manifest_entries`, `doc_id_for`, `doc_version_vector`, `export_doc_snapshot`, `export_doc_updates`, `apply_remote_doc_updates`, `write_file_under_echo_guard`, `record_asset`, `remove_asset`, `reload_schemas`, `apply_external_rename`.

### Boundary with `hirn-sync`

`hirn-data` remains strictly zero-network, zero-crypto, and zero-async (no `tokio`, no sockets, no E2EE). A separate future `hirn-sync` crate will sit above `hirn-data`'s synchronous byte-level hooks and own the wire protocol/`Envelope` framing, E2EE, CAS binary chunk transfer, peer cursors, and pluggable transports (WebSocket relay, WebRTC, Tailscale/LAN, Tauri/Flutter channels).

## Embeddings & Hybrid Retrieval

`hirn-data` has **no built-in ML/embedding runtime** and bundles no model. Embeddings are opt-in per device, stored locally in `.hirn/index.db`, and driven by the host (`llama.cpp`/OpenAI on Desktop, LiteRT on Mobile):

- **Storage & host sync (`DataBackend`)**:
  - `embedding_spec` — read the active model/dimension spec (if configured).
  - `configure_embeddings` — configure or switch the active model/dimension (`vec_blocks` is created lazily; changing spec resets stored vectors and chunk hashes).
  - `clear_embeddings` — drop `vec_blocks`, chunk hashes, and stored spec.
  - `pending_embedding_chunks` — list unembedded or stale chunks (by `blake3` hash) and obsolete block ids.
  - `store_embeddings` — persist host-computed block vectors and hashes.
  - `embed_with(&dyn Embedder, doc)` — convenience helper to embed a document via a host-provided `Embedder`.
  - `query_vectors(&[f32], limit)` — vector similarity search against stored embeddings.
- **Optional hybrid retrieval**: `DataBackend::retrieve(&RetrieveQuery) -> Result<Vec<RetrieveHit>>` (exposed over RPC as `data.retrieve`) supports `RetrieveMode::{Keyword, Semantic, Hybrid}` with RRF fusion, metadata pre-filters, optional `context_window` hydration, and optional 1-hop `expand_graph`. When embeddings are off, it gracefully degrades to FTS5 BM25.

## Storage & Cost Notes

- `.hirn/` holds three stores: `crdt.db` (Tier 2 `doc_uuid`-keyed Loro snapshots, `pending_updates`, deltas, and `__manifest__`), `index.db` (Tier 3 SQLite views, single-copy `blocks`, contentless `blocks_fts` with no `blocks_fts_map`, and `vec_blocks`), and `graph.grafeo`.
- The 500 ms write-back cadence (`hirn_data::FLUSH_INTERVAL_MS`) batches mutation bursts into one write; the host runs the timer so `flush` stays synchronous and testable.

## Building

```sh
cd data
cargo build
cargo test
```

Requires Rust 1.99 (Grafeo 0.6 MSRV).
