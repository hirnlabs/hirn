---
name: hirn-schema
description: Create, update, and validate `schema.toml` type folders in a Hirn project. Use when adding a note type, changing frontmatter properties, defaults, filename templates, or required sections, or fixing schema lint findings.
---

# Hirn Schema Types (`schema.toml`)

Define and evolve note types using per-folder `schema.toml` files.

## Type Folders

- Any non-ignored subdirectory containing `<dir>/schema.toml` is a **type folder** (ignored: `.*`, `target`, `node_modules`).
- There is **no `hirn data types` command** — create or edit `<dir>/schema.toml` directly on disk (or run `hirn data init --type <name>` to create a new top-level folder with an empty `schema.toml`). Comments and formatting are preserved byte-exact.
- The **type name** is the folder's basename (`tasks/schema.toml` → `tasks`). Each type generates a read-only SQLite view `type_<name>` and binds `<dir>/**/*.md` for linting.
- Keep folder names lowercase `snake_case`, unique across the project (duplicate basenames collide), and place typed notes directly inside the folder (avoid nested subdirectories).

## `schema.toml` Format

```toml
required = ["title", "status"]
filename = "{n:02}-{slug}.md"                  # relative to folder; default "{slug}.md"
required_sections = ["## Summary", "## Tasks"] # alias: required-sections

[defaults]                                     # values must be TOML strings; only $today expands
status = "draft"
date = "$today"
priority = "3"                                 # coerced to property type on `new` and `lint --fix`

[properties.title]
type = "string"
min_length = 1
max_length = 120
# pattern = "^[A-Z]"

[properties.status]
type = "enum"
values = ["draft", "active", "done"]

[properties.priority]
type = "number"
minimum = 1
maximum = 5

[properties.sources]
type = "object-list"
required_keys = ["ref"]
allowed_keys = ["ref", "note"]

[properties.sources.key_patterns]
ref = "^https?://"
```

## Supported Property Types

Only these **9 exact `type` values** register a schema lint constraint:

| `type` | Extra keys (`snake_case` only) | Coercion (`new` / `set`) | SQLite view cast |
| :--- | :--- | :--- | :--- |
| `string` | `pattern` (Rust regex), `min_length`, `max_length` (chars) | text | `TEXT` |
| `number` | `minimum`, `maximum` (inclusive floats) | number | `REAL` |
| `boolean` | — | `true`/`yes`/`1`/`on` → `true` | `INTEGER` |
| `date` | — (`YYYY-MM-DD`; `lint --fix` pads `YYYY-M-D`) | text | `TEXT` |
| `datetime` | — (naive `YYYY-MM-DDThh:mm:ss`, no offset) | text | `TEXT` |
| `datetime-tz` | — (RFC 3339 `Z` or `±hh:mm`; naive rejected) | text | `TEXT` |
| `list` | — (YAML sequence) | JSON `[...]` or `a,b` | `TEXT` (JSON) |
| `enum` | `values = [...]` (non-empty; `lint --fix` fixes typos ≤ 2 edits) | text | `TEXT` |
| `object-list` | `required_keys`, `allowed_keys`, `[properties.<k>.key_patterns]` | JSON `[...]` | `TEXT` (JSON) |

## Key Differences from Upstream Hyalo (Gotchas)

- **Silent-ignore parser:** Hirn does **not** reject unknown TOML keys. Hyalo's kebab-case names (`filename-template`, `min-length`, `max-length`, `required-keys`, `allowed-keys`, `key-patterns`) are silently ignored — always use Hirn's `filename` and `snake_case` keys (`required-sections` is the only accepted kebab alias).
- **Unsupported Hyalo features:** `string-list` / `item_pattern`, `[schema.default]`, `[schema] exempt`, and `validate_on_write` are not implemented. Use `list` instead of `string-list`; unrecognized `type` strings are dropped from lint and trigger `undeclared-property` warnings.
- **`filename` is folder-relative:** Never include the folder prefix (`"{n:02}-{slug}.md"`, not `"tasks/{n:02}-{slug}.md"`). Tokens: `{slug}` (from `--var slug=...`, else slugified `title`, else `untitled`), `{date}` (UTC `YYYY-MM-DD`), `{n}` or `{n:0W}` (next sequence `max + 1`, `W >= 1`, leading `0` required). Avoid subdir paths unless they already exist.
- **`required_sections`:** Entries must be `"<1-6 #s> <Heading>"`, checked in exact level/text document order and scaffolded by `hirn data new`.
- **Undeclared properties warn once `[properties]` is non-empty:** Except `type`, `tags`, and keys in `required`.
- **No `nullable` knob:** Omit unknown optional properties instead of writing `key:` (null is a lint error on declared properties).
- **Required emptiness:** Absent, `null`, and `[]` fail `required`, while `""` and `0` pass unless bounded (`min_length = 1` / `pattern` / `minimum`).
- **`new --placeholders` defaults:** `enum` prefills its **first** value, `boolean` gets `false`, and `number` gets `0` (all pass lint silently); `string`/`date` gets `"TBD"`.
- **Built-in HYALO rules:** `date`/`created`/`modified`/`updated` warn unless `YYYY-MM-DD` (`HYALO003`); `title` must be scalar (`HYALO007`); if any type declares `status`, docs with `status: completed` fail if any `- [ ]` task is unchecked (`HYALO002`).
- **No write-time validation:** `hirn data set` coerces types but does not validate constraints — always run `lint` afterward.

## Workflow: Create or Update a Schema

1. Create or edit `<dir>/schema.toml` (for a new top-level type, `hirn data init --type <name>` creates the folder and empty schema).
2. Refresh indices and SQLite `type_<name>` views:
   ```bash
   hirn data rebuild --json
   ```
3. Check existing notes (and optionally auto-fix missing defaults, enum typos, loose dates, or comma-joined tags):
   ```bash
   hirn data lint --type <name> --json
   hirn data lint --type <name> --fix --dry-run --json
   hirn data lint --type <name> --fix --apply --json
   ```
4. Verify schema parsing, index health, and the generated SQLite view:
   ```bash
   hirn data doctor --json
   hirn data query "SELECT * FROM type_<name> LIMIT 5" --json
   ```
   (`doctor` reports TOML syntax errors as `"schema error: ..."`; quote `"type_<name>"` in SQL if the folder name contains hyphens.)
