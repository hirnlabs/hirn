# Data

The persistence layer for Hirn: canonical Markdown files, a Loro CRDT overlay, and fully derived, recomputable indices. The Rust crate is `hirn-data` (this directory).

## The Storage Hierarchy

- **Tier 1 — Canonical Storage**: the source of truth. Notes, tasks and documents are CommonMark + GFM files with YAML frontmatter, on disk, readable by any editor. Type folders (a directory with a `schema.toml`) declare frontmatter schemas; `hyalo-core` parses and validates them.
- **Tier 2 — Collaboration Layer (Loro)**: one Loro CRDT document per *open, subscribed or previously changed* Markdown file, persisted at `<project>/.hirn/docs/<rel-path>.loro`. Untouched files have no Loro state at rest: `init`, `rebuild` and `watch` parse cold Markdown directly into Tier 3. Loro is authoritative while a document is open; the `.md` file is authoritative at rest. Loading a document replays the snapshot plus any `.loro.<n>.delta` files, folding in Markdown edits made while it was closed. Every save appends a uniquely named delta; `watch` periodically folds deltas into a fresh snapshot. Compaction is maintenance, never an implicit side effect of a mutation, so concurrent writers cannot overwrite each other's snapshot. Writes patch only the changed lines in place and fall back to an atomic temp-file replace. External edits are diffed block-by-block against the last projection and ingested as CRDT operations, so concurrent edits merge instead of being lost. A cold file that two processes open at once publishes one fully written snapshot with an atomic hard link, so the second process merges against that base rather than creating an independent history.
- **Tier 3 — Queryable Indices**: entirely derived and recomputable. There are no app-authored tables and no migrations; SQL is read-only. Two stores:
  - `<project>/.hirn/index.db` (SQLite): `documents` and `properties` for frontmatter, generated `type_<name>` views with a partial index on `properties` for every declared property, `blocks` as the single copy of block text, contentless `blocks_fts` (FTS5, BM25) joined back by `blocks.id`, and `vec_blocks` (`sqlite-vec`, 384 dimensions) for semantic search. Cold parses derive a stable 10-character block id from kind, text and occurrence; anchored blocks keep their `<!-- ^id -->`. `document_files` records each file's `mtime_ns`, size and `blake3` hash so stale indices are detected; `index_meta` records the schema hash. All stores share one connection: `IndexDb` is `Clone`, clones share that connection, and the vector tier takes `SqliteVectorIndex::open(backend.index().clone())` rather than opening a second handle.
  - `<project>/.hirn/graph.grafeo` (Grafeo): `:Document` and `:Block` nodes, `:LINKS_TO` edges from `[[wikilinks]]`, typed edges from frontmatter references, and ghost nodes for unresolved link targets.

## Write Path

There is exactly one: the Markdown/Loro mutation API (`data.doc.*`, `data.mutate`). Everything in Tier 3 is rebuilt from it. `DataBackend::rebuild_index` re-derives the whole index from the Markdown files on disk.

The `hirn-data` CLI is a thin clap adapter over public crate APIs (`hirn_data::api`). It never writes Markdown, Loro or SQLite directly. Desktop, agents and the SDK can call the same functions without spawning the binary.

## Layout

```text
<project>/
  <type-folder>/schema.toml      type definition and frontmatter rules
  <type-folder>/*.md             Tier 1 canonical Markdown
  .hirn/docs/<path>.loro         Tier 2 CRDT state for changed/open docs (optional)
  .hirn/index.db                 Tier 3 SQLite: views, FTS5, vectors
  .hirn/graph.grafeo             Tier 3 Grafeo graph
~/.hirn/models/                  shared embedding model cache
```

## CLI

`hirn-data` is the v1 offline CLI for agents and humans. Global flags are
`--project PATH`, `--json`, `--log-level error|warn|info|debug`, and
`--log-format text`.

```sh
hirn-data init
hirn-data read notes/01-first.md --lines 1:40
hirn-data find 'embedded OR storage' --type notes --tag alpha --json
hirn-data query 'SELECT * FROM type_notes' --json
hirn-data set --property status=done --where 'priority>=2'
hirn-data mv notes/01-first.md notes/01-renamed.md
hirn-data lint --fix
hirn-data rebuild
hirn-data doctor
hirn-data watch
```

| Command | Behaviour |
| --- | --- |
| `init [--dir PATH] [--type NAME]` | Create `.hirn/`, byte-preservingly import all Markdown, discover schemas and build indices. Idempotent. |
| `read <doc> [--lines A:B] [--limit N]` | Tier 1 only; 1-based inclusive lines, frontmatter included. Works without `.hirn/`. |
| `cat <doc>` | Raw whole file. Works without `.hirn/`. |
| `new --type T [--file PATH] [--var k=v] [--title T] [--placeholders]` | Render a type's filename and frontmatter template. Strict about required values. |
| `find [QUERY] [--property F]... [--tag T]... [--type T] [--glob G] [--filenames-only]` | Hyalo boolean text (`AND`, `OR`, `-term`, phrases, prefixes) plus hyalo property filters (`status=todo`, `priority>=3`, `!archived`). |
| `query <SQL-or-Cypher> [--sql\|--graph] [--param k=v]... [--csv]` | Read-only. Graph is inferred for `MATCH`/`OPTIONAL`/`CALL`/`RETURN`/`UNWIND` without `SELECT`. Warns above 1000 rows unless `--all`. |
| `set --property k=v ... [QUERY] [--where F]... [selectors]` | Schema-aware frontmatter update. `--string` forces text; `--apply` confirms multi-file writes; `--continue-on-error` keeps going. |
| `mv <from> <to>` | Move one file and rewrite inbound wikilinks, Markdown links and frontmatter link properties. |
| `lint [paths...] [--type T] [--rule R] [--fix]` | Schema, mdbook-lint and HYALO rules. Findings exit 1; fixes go through the CRDT. |
| `summary` | Counts, types, properties, tags, tasks, links, orphans, dead-ends, status distribution, recent files and freshness. |
| `rebuild [--no-vectors]` | Re-derive all indices from Markdown. Cold files are parsed without Loro. Existing embeddings are kept by `blake3` chunk hash; a one-time migration from the old block schema drops them and the next rebuild re-embeds. |
| `doctor` | Freshness, orphaned `.loro`/deltas, stale temp files, vector coverage and schema errors. Exit 1 when unhealthy. |
| `watch [--once] [--rebuild\|--no-rebuild] [--debounce MS] [--flush-interval MS] [--maintenance-interval SECS] [--live]` | Maintenance only: index external edits, flush changed docs, compact deltas, checkpoint WAL and embed pending chunks. Cold files are indexed without Loro; a doc with existing CRDT state is merged and then released. `--live` is a debug mode that opens changed docs through Loro and keeps them open. |

`watch` is not the live collaboration path. Desktop and mobile should keep a
subscription set of documents that are open or may be edited offline: load
those through Loro, apply filesystem edits with `apply_external_edit`, import
network updates with `apply_updates`, and release them only on unsubscribe.
Files outside that set stay cold: index them and emit a lightweight change,
with no `.loro`. The CLI `--live` flag is a debugging shortcut that treats every
changed file as subscribed; it is not the production policy.

`find`, `query` and `summary` refuse a missing or stale index and print the
`rebuild` hint. `read` and `cat` do not need an index.

Mutations that affect one file apply immediately. Multi-file `set`, `mv` and
`lint --fix` print a preview and require a TTY confirmation or `--apply`; a
non-interactive run without it exits 1. Exit codes are `0` success, `1` user
error / findings / unapplied preview, and `2` internal or consistency failure.

Logs go to stderr. `DEBUG` records one line per Loro change with doc path,
operation, block ids, version vector and delta sequence; cold maintenance edits
log `indexed <path> without Loro` instead. `INFO` records file adds/moves,
count changes, rebuilds and flushes. Output is text or `--json`;
JSON logs are deferred to a later version. Network sync is explicitly out of
scope for v1: there is no sync log or outbox. `rpc::RpcServer` exposes it as JSON-RPC 2.0 over any transport (Tauri IPC, Flutter channels, WebSockets):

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

Higher-level v1 APIs live in `hirn_data::api` and back the CLI directly:
`init_project`, `read_document`, `cat_document`, `find`, `find_for_write`,
`query_sql_named`, `query_graph`, `summary`, `doctor_at`, `set_properties`,
`new_document`, `move_with_links`, `lint_project`, `lint_fix`, `rebuild`,
`check_freshness`, `compact_storage` and `embed_pending`.

## Measured Cost

One frontmatter `set` followed by a flush takes about 11 ms on a warm cache
(release build, Windows, SSD), independent of note size from 1 to 50 blocks.
That is dominated by the file write and the Loro save, not by derivation.
`cargo test --release --test bench_mutate -- --nocapture` reports the current
numbers. The 500 ms write-back cadence (`tier2::flush_interval`) is what turns
a burst of mutations into one write; the backend exposes the interval and lets
the host run the timer, so `flush` stays synchronous and testable.

On a fresh synthetic 100-note vault (36 KB Markdown), `hirn-data init` produces
400 KB under `.hirn`: 280 KB `index.db`, 120 KB `graph.grafeo`, and zero
`.loro` files. The same bulk import previously created one snapshot per note.
Text is stored once in `blocks`; contentless FTS keeps only tokens, and the old
`blocks_fts_map` rowid table is gone.

## Building

```sh
cd data
cargo build
cargo test
```

Requires Rust 1.99 (Grafeo 0.6 pins that MSRV). `fastembed` uses `ort-load-dynamic`, so embedding inference needs an `onnxruntime` shared library next to the binary at runtime; the SQLite, graph and CRDT paths do not.
