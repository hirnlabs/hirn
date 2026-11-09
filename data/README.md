# Data

The persistence layer for Hirn: canonical Markdown files, a Loro CRDT overlay, and fully derived, recomputable indices. The Rust crate is `hirn-data` (this directory).

## The Storage Hierarchy

- **Tier 1 — Canonical Storage**: the source of truth. Notes, tasks and documents are CommonMark + GFM files with YAML frontmatter, on disk, readable by any editor. Type folders (a directory with a `schema.toml`) declare frontmatter schemas; `hyalo-core` parses and validates them.
- **Tier 2 — Collaboration Layer (Loro)**: one Loro CRDT document per Markdown file, persisted at `<project>/.hirn/docs/<rel-path>.loro`. Loro is authoritative while a document is open; the `.md` file is authoritative at rest. Loading a document folds in any Markdown edit made while it was closed. Edits flush after 500 ms of inactivity: the backend exposes the interval (`tier2::flush_interval`) and the host runs the timer, so a flush is synchronous and testable. Writes patch only the changed lines in place and fall back to an atomic temp-file replace. External edits are diffed block-by-block against the last projection and ingested as CRDT operations, so concurrent edits merge instead of being lost. The op log compacts into a snapshot at 100 operations, keeping the version vector.
- **Tier 3 — Queryable Indices**: entirely derived and recomputable. There are no app-authored tables and no migrations; SQL is read-only. Two stores:
  - `<project>/.hirn/index.db` (SQLite): `documents` and `properties` for frontmatter, generated `type_<name>` views with a partial index on `properties` for every declared property, `blocks_fts` (FTS5, BM25) for full-text, and `vec_blocks` (`sqlite-vec`, 384 dimensions) for semantic search. All three share one connection: `IndexDb` is `Clone`, clones share that connection, and the vector tier takes `SqliteVectorIndex::open(backend.index().clone())` rather than opening a second handle.
  - `<project>/.hirn/graph.grafeo` (Grafeo): `:Document` and `:Block` nodes, `:LINKS_TO` edges from `[[wikilinks]]`, typed edges from frontmatter references, and ghost nodes for unresolved link targets.

## Write Path

There is exactly one: the Markdown/Loro mutation API (`data.doc.*`, `data.mutate`). Everything in Tier 3 is rebuilt from it. `DataBackend::rebuild_index` re-derives the whole index from the Markdown files on disk.

## Layout

```text
<project>/
  <type-folder>/schema.toml      type definition and frontmatter rules
  <type-folder>/*.md             Tier 1 canonical Markdown
  .hirn/docs/<path>.loro         Tier 2 CRDT snapshots (plus transient .delta files)
  .hirn/index.db                 Tier 3 SQLite: views, FTS5, vectors
  .hirn/graph.grafeo             Tier 3 Grafeo graph
~/.hirn/models/                  shared embedding model cache
```

## API

`DataBackend` is the single handle. `rpc::RpcServer` exposes it as JSON-RPC 2.0 over any transport (Tauri IPC, Flutter channels, WebSockets):

| Method | Purpose |
| --- | --- |
| `data.doc.load` | Frontmatter, ordered blocks, and a `NodeHandle` per block |
| `data.doc.moveBlock` | Reorder blocks through the `LoroMovableList` |
| `data.doc.rename` | Move a file, keeping block ids and Tier 3 references |
| `data.doc.delete` | Remove the file, its CRDT state, and its index rows |
| `data.doc.changeType` | Move into another type folder; violations against the target type are reported |
| `data.query` | `sql`, `graph` (openCypher), or `text` (BM25) |
| `data.lint` | Schema, mdbook-lint and HYALO rules over one document |
| `data.mutate` | `set`, `delete`, `append` against a `NodeHandle` |
| `data.subscribe` / `data.unsubscribe` | Register for re-emission after a CRDT op |

## Measured Cost

One frontmatter `set` followed by a flush takes about 11 ms on a warm cache
(release build, Windows, SSD), independent of note size from 1 to 50 blocks.
That is dominated by the file write and the Loro save, not by derivation.
`cargo test --release --test bench_mutate -- --nocapture` reports the current
numbers. The 500 ms write-back cadence (`tier2::flush_interval`) is what turns
a burst of mutations into one write; the backend exposes the interval and lets
the host run the timer, so `flush` stays synchronous and testable.

## Building

```sh
cd data
cargo build
cargo test
```

Requires Rust 1.99 (Grafeo 0.6 pins that MSRV). `fastembed` uses `ort-load-dynamic`, so embedding inference needs an `onnxruntime` shared library next to the binary at runtime; the SQLite, graph and CRDT paths do not.
