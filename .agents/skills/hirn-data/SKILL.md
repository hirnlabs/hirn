---
name: hirn-data
description: Query, create, edit frontmatter, move, lint, and verify Markdown notes in a Hirn project using the `hirn data` CLI. Use when managing or querying notes and schemas in a Hirn project.
---

# `hirn data`

CLI for querying and editing Markdown notes and `schema.toml` type folders in a Hirn project.

## Core Rules

- Pass `--json` for structured output (logs go to stderr).
- Pass `--project <PATH>` when running outside the project directory (otherwise `hirn` walks up to the nearest `.hirn/`).
- **Preview Gate:** Multi-file `set`, `mv` (when rewriting inbound links in other files), and multi-file `lint --fix` exit `1` in non-interactive shells without `--apply`. Run `--dry-run --json` first, then `--apply --json`.
- **Body edits:** `hirn data` has no body-edit command — edit Markdown body text directly on disk while preserving YAML frontmatter and any `<!-- ^id -->` block anchors. Use `hirn data` for creating typed notes, editing frontmatter, moving files, and linting.
- Never edit files inside `.hirn/` directly.

## Commands

Global flags: `--project <PATH>` · `--json` · `--log-level error|warn|info|debug`

| Command | Purpose |
| :--- | :--- |
| `hirn data init [--dir PATH] [--type NAME]` | Initialize `.hirn/`, import Markdown, and build indices. |
| `hirn data summary` | Project counts, types, properties, tags, tasks, links, orphans, status, and freshness. |
| `hirn data read <doc> [--lines A:B] [--limit N]` | Read 1-based inclusive line range (default 50 lines); works without `.hirn/`. |
| `hirn data cat <doc>` | Print full raw file; works without `.hirn/`. |
| `hirn data new --type T [--file PATH] [--var k=v]... [--title T] [--placeholders] [--dry-run]` | Create a schema-backed note (`{slug}`, `{date}`, `{n}`, `{n:0W}` filename templates; strict on required fields unless `--placeholders`). |
| `hirn data find [QUERY] [--property F]... [--tag T]... [--type T] [--glob G] [--limit N] [--all] [--filenames-only]` | Full-text + property/tag/type/glob search. |
| `hirn data query <SQL-or-Cypher> [--sql\|--graph] [--param k=v]... [--csv] [--all]` | Read-only SQL or Cypher query. |
| `hirn data set --property k=v... [QUERY] [--where F]... [--tag T]... [--type T] [--glob G] [--limit N] [--all] [--string] [--apply\|--dry-run] [--continue-on-error]` | Schema-aware frontmatter update (`--property` sets values; `--where` filters docs). |
| `hirn data mv <from> <to> [--apply\|--dry-run]` | Move a note and rewrite inbound wikilinks, Markdown links, and frontmatter link properties. |
| `hirn data lint [paths...] [--type T] [--rule R] [--fix] [--apply\|--dry-run]` | Validate schemas, mdbook-lint, and HYALO rules; `--fix` auto-fixes fixable findings. |
| `hirn data rebuild` | Re-derive indices from Markdown on disk (run if a command reports a stale index). |
| `hirn data doctor` | Verify index freshness, CRDT consistency, and schemas (exits `1` when unhealthy). |

## Query & Filter Syntax

- **`find` text:** Boolean `AND`, `OR`, `-term`, `"exact phrase"`, `prefix*`.
- **`find --property` / `set --where`:** `k=v`, `k!=v`, `k>=n`, `k<=n`, `k>n`, `k<n`, `k~=regex`, `k` (present), `!k` (absent). List properties match any element.
- **`set` values:** Coerced from `schema.toml` (`--string` forces text; booleans accept `true`/`yes`/`1`/`on`; lists accept JSON `[...]` or `a,b`).
- **`query` SQL tables/views:** `documents`, `properties`, `blocks`, `blocks_fts`, and generated `type_<name>` views. `--param k=v` parses JSON or falls back to string (SQL only).
- **`query` Cypher graph:** Auto-inferred for `MATCH`/`OPTIONAL`/`CALL`/`RETURN`/`UNWIND` without `SELECT` (`:Document`, `:Block`, `:LINKS_TO`). Warns above 1000 rows unless `--all`.

## Verification & Exit Codes

Finish edits with `hirn data lint --json` and `hirn data doctor --json` (`"healthy": true`).

- `0` — success
- `1` — user error, lint findings, unhealthy doctor, stale index, or unapplied multi-file preview
- `2` — I/O or internal error
