//! Internal unit/regression tests covering `pub(crate)` tiers and shared contracts.

use std::path::{Path, PathBuf};

use hyalo_core::schema::{PropertyConstraint, SchemaConfig, TypeSchema};

use crate::diff::{BlockOp, diff_blocks};
use crate::tier1::links::extract_links;
use crate::tier1::lint::{lint_file, lint_source};
use crate::tier1::render::render_document;
use crate::tier1::schema::{TypeFolder, discover, schema_config};
use crate::tier1::parse_document;
use crate::tier2::store::AUTO_COMPACT_DELTA_COUNT;
use crate::tier2::watch::EchoGuard;
use crate::tier2::writeback::apply_external_edit_ops;
use crate::tier2::{LoroDocument, LoroStore};
use crate::tier3::IndexDb;
use crate::tier3::graph::GraphIndex;
use crate::tier3::sqlite::{
    delete_vectors, read_chunk_hashes, replace_document_vectors, search_vectors,
};
use crate::types::{
    Block, BlockId, BlockKind, DocPath, DocumentSnapshot, ProjectLayout, PropertyValue, TypeName,
};

const NOTE_SCHEMA: &str = r#"
required = ["title"]

[properties.title]
type = "string"

[properties.status]
type = "string"

[properties.priority]
type = "number"
"#;

const PROJ_SAMPLE: &str = "---
title: Meeting notes
tags:
  - work
  - planning
status: draft
---

# Agenda

Intro paragraph with a [[wiki link]] and a [normal link](https://example.com).

- [x] write the plan

- [ ] review it

```rust
fn main() {}
```
";

const LORO_SAMPLE: &str = "---
title: Schema
status: draft
---

# Heading

First paragraph.

Second paragraph.
";

fn write_file(root: &Path, relative: &str, contents: &str) -> PathBuf {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, contents).unwrap();
    path
}

fn title_required_schema() -> SchemaConfig {
    SchemaConfig {
        default: TypeSchema {
            required: vec!["title".to_string()],
            ..Default::default()
        },
        ..Default::default()
    }
}

fn sample_snapshot() -> DocumentSnapshot {
    parse_document(LORO_SAMPLE).unwrap()
}

fn delta_count(root: &Path, doc: &DocPath) -> i64 {
    let conn = rusqlite::Connection::open(ProjectLayout::new(root).crdt_db()).unwrap();
    conn.query_row(
        "SELECT count(*) FROM crdt_deltas WHERE doc_key = ?1",
        [doc.as_str()],
        |row| row.get(0),
    )
    .unwrap()
}

fn note() -> DocPath {
    DocPath::new("notes/first.md")
}

fn notes_type() -> TypeName {
    TypeName::new("notes")
}

fn frontmatter() -> Vec<(String, PropertyValue)> {
    vec![
        ("title".into(), PropertyValue::String("First note".into())),
        ("status".into(), PropertyValue::String("draft".into())),
        ("priority".into(), PropertyValue::Number(2.0)),
    ]
}

// --- Tier 1 projection & diff ---

#[test]
fn parses_frontmatter_and_blocks() {
    let snapshot = parse_document(PROJ_SAMPLE).unwrap();
    let keys: Vec<&str> = snapshot.frontmatter.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, vec!["title", "tags", "status"]);

    let kinds: Vec<&str> = snapshot.blocks.iter().map(|b| b.kind.as_str()).collect();
    assert_eq!(kinds, vec!["heading", "paragraph", "task", "task", "code"]);
    assert_eq!(snapshot.blocks[0].heading_level(), Some(1));
    assert_eq!(snapshot.blocks[2].task_checked(), Some(true));
    assert_eq!(snapshot.blocks[3].task_checked(), Some(false));
    assert!(snapshot.blocks[4].text.contains("fn main"));
}

#[test]
fn render_round_trips_through_parse() {
    let parsed = parse_document(PROJ_SAMPLE).unwrap();
    let rendered = render_document(&parsed, &[]).unwrap();
    assert!(!rendered.contains('^'));
    let reparsed = parse_document(&rendered).unwrap();
    let original_texts: Vec<&str> = parsed.blocks.iter().map(|b| b.text.as_str()).collect();
    let reparsed_texts: Vec<&str> = reparsed.blocks.iter().map(|b| b.text.as_str()).collect();
    assert_eq!(original_texts, reparsed_texts);
    assert_eq!(parsed.frontmatter.len(), reparsed.frontmatter.len());
}

#[test]
fn cold_parse_ids_are_deterministic_and_unique() {
    let first = parse_document("repeat\n\nrepeat\n\nother\n").unwrap();
    let second = parse_document("repeat\n\nrepeat\n\nother\n").unwrap();
    let first_ids: Vec<&str> = first.blocks.iter().map(|b| b.id.as_str()).collect();
    let second_ids: Vec<&str> = second.blocks.iter().map(|b| b.id.as_str()).collect();
    assert_eq!(first_ids, second_ids);
    assert_eq!(first_ids.len(), 3);
    assert_eq!(first_ids[0].len(), 10);
    assert_ne!(first_ids[0], first_ids[1]);

    let anchored = parse_document("one\n<!-- ^keepme -->\n\ntwo\n").unwrap();
    assert_eq!(anchored.blocks[0].id.as_str(), "keepme");
    assert_ne!(anchored.blocks[0].id.as_str(), anchored.blocks[1].id.as_str());
}

#[test]
fn linked_blocks_get_html_comment_anchors() {
    let snapshot = parse_document("one\n\ntwo\n").unwrap();
    let first = snapshot.blocks[0].id.as_str();
    let rendered = render_document(&snapshot, &[first]).unwrap();
    assert!(rendered.contains(&format!("<!-- ^{first} -->")));
    let reparsed = parse_document(&rendered).unwrap();
    assert_eq!(reparsed.blocks[0].text, "one");
    assert!(!reparsed.blocks.iter().any(|b| b.text.contains("<!--")));
}

#[test]
fn diff_reports_update_move_delete_insert_and_noop() {
    let s = |items: &[&str]| items.iter().map(|i| (*i).to_string()).collect::<Vec<_>>();
    assert_eq!(
        diff_blocks(&s(&["alpha", "beta"]), &s(&["alpha", "gamma"])),
        vec![BlockOp::Update {
            index: 1,
            text: "gamma".into(),
        }]
    );
    let move_ops = diff_blocks(
        &s(&["alpha", "beta", "gamma"]),
        &s(&["gamma", "alpha", "beta"]),
    );
    assert!(move_ops.contains(&BlockOp::Move { from: 2, to: 0 }));
    assert!(!move_ops.iter().any(|op| matches!(op, BlockOp::Update { .. })));
    assert_eq!(
        diff_blocks(&s(&["alpha", "beta"]), &s(&["alpha"])),
        vec![BlockOp::Delete { index: 1 }]
    );
    assert_eq!(
        diff_blocks(&s(&["alpha"]), &s(&["alpha", "gamma"])),
        vec![BlockOp::Insert {
            index: 1,
            text: "gamma".into(),
        }]
    );
    assert!(diff_blocks(&s(&["alpha"]), &s(&["alpha"])).is_empty());
}

// --- Tier 1 lint ---

#[test]
fn clean_document_has_no_findings() {
    let dir = tempfile::tempdir().unwrap();
    let doc = DocPath::new("notes/clean.md");
    let source = "---\ntitle: Clean\nstatus: draft\n---\n\n# Heading\n\nA tidy paragraph.\n";
    let path = write_file(dir.path(), "notes/clean.md", source);
    let findings = lint_source(&doc, &path, source, Some(&title_required_schema())).unwrap();
    assert!(!findings.iter().any(|f| f.rule == "title"), "{findings:?}");
}

#[test]
fn missing_required_property_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let doc = DocPath::new("notes/untitled.md");
    let source = "---\nstatus: draft\n---\n\nBody.\n";
    let path = write_file(dir.path(), "notes/untitled.md", source);
    let findings = lint_source(&doc, &path, source, Some(&title_required_schema())).unwrap();
    assert!(
        findings.iter().any(|f| f.message.contains("title")),
        "{findings:?}"
    );
}

#[test]
fn bare_checkbox_is_reported_by_the_hyalo_rule() {
    let dir = tempfile::tempdir().unwrap();
    let doc = DocPath::new("notes/tasks.md");
    let source = "---\ntitle: Tasks\n---\n\n- [] not a checkbox\n";
    let path = write_file(dir.path(), "notes/tasks.md", source);
    let findings = lint_source(&doc, &path, source, None).unwrap();
    assert!(findings.iter().any(|f| f.rule == "HYALO001"), "{findings:?}");
    assert!(findings.iter().any(|f| f.line >= 2), "{findings:?}");
}

#[test]
fn linting_a_missing_file_is_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let doc = DocPath::new("notes/absent.md");
    assert!(
        lint_file(dir.path(), &doc, Some(&title_required_schema()))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn frontmatter_hyalo_rules_are_wired() {
    let dir = tempfile::tempdir().unwrap();
    let doc = DocPath::new("notes/dates.md");
    let source =
        "---\ntitle:\n  - not\n  - scalar\ndate: not-a-date\npublished: not-a-datetime\n---\n\nBody.\n";
    let path = write_file(dir.path(), "notes/dates.md", source);

    let mut config = SchemaConfig::default();
    config.types.insert(
        "notes".into(),
        TypeSchema {
            properties: [("published".into(), PropertyConstraint::DateTime)].into(),
            ..Default::default()
        },
    );
    let findings = lint_source(&doc, &path, source, Some(&config)).unwrap();
    let rules: Vec<&str> = findings.iter().map(|f| f.rule.as_str()).collect();
    for expected in ["HYALO007", "HYALO003", "HYALO004"] {
        assert!(rules.contains(&expected), "missing {expected}: {findings:?}");
    }
}

#[test]
fn projection_round_trips_a_linted_document() {
    let source = "---\nstatus: draft\n---\n\n- [] not a checkbox\n";
    let parsed = parse_document(source).unwrap();
    let rendered = render_document(&parsed, &[]).unwrap();
    let reparsed = parse_document(&rendered).unwrap();
    assert_eq!(parsed.blocks.len(), reparsed.blocks.len());
}

// --- Tier 2 Loro & store ---

#[test]
fn document_holds_frontmatter_and_blocks() {
    let snapshot = sample_snapshot();
    let document = LoroDocument::from_snapshot(&snapshot).unwrap();
    let round_tripped = document.snapshot().unwrap();
    assert_eq!(round_tripped.frontmatter.len(), snapshot.frontmatter.len());
    assert_eq!(round_tripped.blocks.len(), snapshot.blocks.len());
    let kinds: Vec<&str> = round_tripped.blocks.iter().map(|b| b.kind.as_str()).collect();
    assert_eq!(kinds, vec!["heading", "paragraph", "paragraph"]);
    assert_eq!(round_tripped.blocks[0].heading_level(), Some(1));
    assert_eq!(round_tripped.blocks[2].text, "Second paragraph.");
}

#[test]
fn moving_and_deleting_blocks_keeps_ids_stable() {
    let snapshot = sample_snapshot();
    let document = LoroDocument::from_snapshot(&snapshot).unwrap();
    let second_id = snapshot.blocks[1].id.clone();

    document.move_block(1, 0).unwrap();
    assert_eq!(document.snapshot().unwrap().blocks[0].id, second_id);

    document.delete_block(&second_id).unwrap();
    let after_delete = document.snapshot().unwrap();
    assert_eq!(after_delete.blocks.len(), 2);
    assert!(!after_delete.blocks.iter().any(|b| b.id == second_id));
}

#[test]
fn property_updates_replace_previous_value() {
    let document = LoroDocument::from_snapshot(&sample_snapshot()).unwrap();
    document
        .set_property("status", &PropertyValue::String("done".into()))
        .unwrap();
    document
        .set_property("priority", &PropertyValue::Number(2.0))
        .unwrap();
    let snapshot = document.snapshot().unwrap();
    assert_eq!(snapshot.property("status"), Some(&PropertyValue::String("done".into())));
    assert_eq!(snapshot.property("priority"), Some(&PropertyValue::Number(2.0)));

    document.delete_property("status").unwrap();
    assert_eq!(document.snapshot().unwrap().property("status"), None);
}

#[test]
fn two_peers_converge_through_updates() {
    let a = LoroDocument::from_snapshot(&sample_snapshot()).unwrap();
    let b = LoroDocument::import(&a.export_snapshot().unwrap()).unwrap();
    a.append_block(BlockKind::Paragraph, "from a").unwrap();
    b.append_block(BlockKind::Paragraph, "from b").unwrap();

    let from_a = a.export_updates(&b.version_vector()).unwrap();
    b.apply_updates(&from_a).unwrap();
    let from_b = b.export_updates(&a.version_vector()).unwrap();
    a.apply_updates(&from_b).unwrap();

    let ma = a.snapshot().unwrap();
    assert_eq!(ma.blocks.len(), b.snapshot().unwrap().blocks.len());
    assert!(
        ma.blocks.iter().any(|block| block.text == "from a")
            && ma.blocks.iter().any(|block| block.text == "from b")
    );
}

#[test]
fn external_edit_becomes_crdt_ops() {
    let document = LoroDocument::from_snapshot(&sample_snapshot()).unwrap();
    let edited = LORO_SAMPLE.replace("Second paragraph.", "Rewritten paragraph.");
    let ops = apply_external_edit_ops(&document, None, &edited).unwrap();
    assert!(!ops.is_empty());
    let snapshot = document.snapshot().unwrap();
    assert!(snapshot.blocks.iter().any(|b| b.text == "Rewritten paragraph."));
    assert!(!snapshot.blocks.iter().any(|b| b.text == "Second paragraph."));
}

#[test]
fn append_then_edit_keeps_other_blocks() {
    let document = LoroDocument::from_snapshot(&sample_snapshot()).unwrap();
    let rendered = render_document(&document.snapshot().unwrap(), &[]).unwrap();
    let edited = format!("{rendered}\nAppended externally.\n");
    apply_external_edit_ops(&document, None, &edited).unwrap();
    let snapshot = document.snapshot().unwrap();
    assert_eq!(snapshot.blocks.len(), 4);
    assert_eq!(snapshot.blocks[3].text, "Appended externally.");
}

#[test]
fn store_appends_deltas_and_compacts_on_request() {
    let dir = tempfile::tempdir().unwrap();
    let store = LoroStore::open(dir.path()).unwrap();
    let doc = DocPath::new("folder/note.md");
    let document = LoroDocument::from_snapshot(&sample_snapshot()).unwrap();

    store.save(&doc, &document).unwrap();
    assert!(ProjectLayout::new(dir.path()).crdt_db().exists());
    assert!(!dir.path().join(".hirn/docs").exists());
    assert_eq!(store.load(&doc).unwrap().snapshot().unwrap().blocks.len(), 3);

    document.append_block(BlockKind::Paragraph, "new block").unwrap();
    store.save(&doc, &document).unwrap();
    assert_eq!(delta_count(dir.path(), &doc), 1);

    assert!(store.compact(&doc).unwrap());
    assert_eq!(delta_count(dir.path(), &doc), 0);
    assert_eq!(store.load(&doc).unwrap().snapshot().unwrap().blocks.len(), 4);
}

#[test]
fn store_auto_compacts_after_delta_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let store = LoroStore::open(dir.path()).unwrap();
    let doc = DocPath::new("notes/auto-compact.md");
    let document = LoroDocument::from_snapshot(&sample_snapshot()).unwrap();
    store.save(&doc, &document).unwrap();

    for step in 0..AUTO_COMPACT_DELTA_COUNT {
        document
            .set_block_text_at(1, &format!("Revision {step}"))
            .unwrap();
        store.save(&doc, &document).unwrap();
    }

    assert_eq!(delta_count(dir.path(), &doc), 0);
    assert_eq!(
        store.load(&doc).unwrap().snapshot().unwrap().blocks[1].text,
        format!("Revision {}", AUTO_COMPACT_DELTA_COUNT - 1)
    );
}

#[test]
fn store_compaction_preserves_pending_updates() {
    let dir = tempfile::tempdir().unwrap();
    let store = LoroStore::open(dir.path()).unwrap();
    let doc = DocPath::new("notes/out-of-order.md");

    let peer_a = LoroDocument::from_snapshot(&sample_snapshot()).unwrap();
    let base = peer_a.export_snapshot().unwrap();
    let v0 = peer_a.version_vector();
    peer_a.append_block(BlockKind::Paragraph, "Commit one").unwrap();
    let delta_1 = peer_a.export_updates(&v0).unwrap();
    let v1 = peer_a.version_vector();
    peer_a.append_block(BlockKind::Paragraph, "Commit two").unwrap();
    let delta_2 = peer_a.export_updates(&v1).unwrap();

    let peer_b = LoroDocument::import(&base).unwrap();
    store.save(&doc, &peer_b).unwrap();
    peer_b.apply_updates(&delta_2).unwrap();
    assert!(peer_b.export_pending_updates().unwrap().is_some());
    peer_b
        .append_block(BlockKind::Paragraph, "Local commit on B")
        .unwrap();
    store.save(&doc, &peer_b).unwrap();
    assert_eq!(delta_count(dir.path(), &doc), 1);
    assert!(store.compact(&doc).unwrap());
    assert_eq!(delta_count(dir.path(), &doc), 0);

    let restored = store.load(&doc).unwrap();
    assert!(restored.export_pending_updates().unwrap().is_some());
    restored.apply_updates(&delta_1).unwrap();
    assert!(restored.export_pending_updates().unwrap().is_none());
    let texts: Vec<String> = restored
        .snapshot()
        .unwrap()
        .blocks
        .into_iter()
        .map(|b| b.text)
        .collect();
    for expected in ["Local commit on B", "Commit one", "Commit two"] {
        assert!(texts.iter().any(|t| t == expected), "missing {expected}");
    }
}

#[test]
fn concurrent_stores_merge_distinct_writes_in_crdt_db() {
    let dir = tempfile::tempdir().unwrap();
    let left_store = LoroStore::open(dir.path()).unwrap();
    let right_store = LoroStore::open(dir.path()).unwrap();
    let doc = DocPath::new("notes/shared.md");

    let base = LoroDocument::from_snapshot(&sample_snapshot()).unwrap();
    assert!(left_store.create_snapshot_if_absent(&doc, &base).unwrap());
    assert!(!right_store.create_snapshot_if_absent(&doc, &base).unwrap());

    let left = left_store.load(&doc).unwrap();
    let right = right_store.load(&doc).unwrap();
    left.set_property("left", &PropertyValue::String("one".into()))
        .unwrap();
    right
        .set_property("right", &PropertyValue::String("two".into()))
        .unwrap();
    left_store.save(&doc, &left).unwrap();
    right_store.save(&doc, &right).unwrap();

    let snapshot = left_store.load(&doc).unwrap().snapshot().unwrap();
    assert_eq!(snapshot.property("left"), Some(&PropertyValue::String("one".into())));
    assert_eq!(snapshot.property("right"), Some(&PropertyValue::String("two".into())));
}

// --- Tier 2 watcher EchoGuard ---

#[test]
fn echo_guard_recognises_our_own_write_once() {
    let guard = EchoGuard::default();
    let path = Path::new("notes/note.md");
    guard.expect(path, "written by us");
    assert!(guard.consume_echo(path, "written by us"));
    assert!(!guard.consume_echo(path, "written by us"));
    assert!(!guard.consume_echo(path, "edited elsewhere"));
}

// --- Tier 3 SQLite, vectors & graph ---

#[test]
fn type_folders_are_discovered_with_their_schema() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "notes/schema.toml", NOTE_SCHEMA);
    write_file(dir.path(), "notes/a.md", "---\ntitle: a\n---\n");
    write_file(dir.path(), ".hirn/schema.toml", "ignored = true\n");

    let folders = discover(dir.path()).unwrap();
    assert_eq!(folders.len(), 1);
    let folder: &TypeFolder = &folders[0];
    assert_eq!(folder.name.as_str(), "notes");
    assert_eq!(folder.property_names(), vec!["priority", "status", "title"]);
    assert_eq!(schema_config(&folders).bind.type_for("notes/a.md"), Some("notes"));
}

#[test]
fn frontmatter_round_trips_through_documents_and_properties() {
    let mut db = IndexDb::open_in_memory().unwrap();
    db.upsert_document(&note(), Some(&notes_type()), &frontmatter(), None)
        .unwrap();

    let rows = db
        .query_sql("SELECT doc_path, type_name, title FROM documents", &[])
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["doc_path"], "notes/first.md");
    assert_eq!(rows[0]["type_name"], "notes");
    assert_eq!(rows[0]["title"], "First note");

    let properties = db
        .query_sql("SELECT key, value, type FROM properties ORDER BY key", &[])
        .unwrap();
    assert_eq!(properties.len(), 3);
    assert_eq!(properties[0]["key"], "priority");
    assert_eq!(properties[0]["value"], "2");

    let updated = vec![("title".into(), PropertyValue::String("Renamed".into()))];
    db.upsert_document(&note(), Some(&notes_type()), &updated, None)
        .unwrap();
    assert_eq!(
        db.query_sql("SELECT title FROM documents", &[]).unwrap()[0]["title"],
        "Renamed"
    );
    assert_eq!(
        db.query_sql("SELECT count(*) AS n FROM properties", &[]).unwrap()[0]["n"],
        1
    );
}

#[test]
fn generated_view_exposes_declared_properties() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "notes/schema.toml", NOTE_SCHEMA);
    let folders = discover(dir.path()).unwrap();

    let mut db = IndexDb::open_in_memory().unwrap();
    db.regenerate_views(&folders).unwrap();
    db.upsert_document(&note(), Some(&notes_type()), &frontmatter(), None)
        .unwrap();

    let rows = db
        .query_sql("SELECT doc_path, title, status, priority FROM type_notes", &[])
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["status"], "draft");
    assert_eq!(rows[0]["priority"], 2.0);

    db.upsert_document(
        &DocPath::new("notes/second.md"),
        Some(&TypeName::new("other")),
        &frontmatter(),
        None,
    )
    .unwrap();
    assert_eq!(
        db.query_sql("SELECT count(*) AS n FROM type_notes", &[]).unwrap()[0]["n"],
        1
    );
    let indexes = db
        .query_sql(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name LIKE 'idx_type_notes%'",
            &[],
        )
        .unwrap();
    assert_eq!(indexes.len(), 3);
}

#[test]
fn blocks_and_fts_stay_in_sync_across_replace_and_delete() {
    let mut db = IndexDb::open_in_memory().unwrap();
    let initial = DocumentSnapshot {
        frontmatter: frontmatter(),
        blocks: vec![
            Block::new(BlockId::new("aaaa"), BlockKind::Heading, "# Embeddings"),
            Block::new(
                BlockId::new("bbbb"),
                BlockKind::Paragraph,
                "local first storage with vectors",
            ),
        ],
    };
    db.derive_document(&note(), Some(&notes_type()), &initial, None)
        .unwrap();

    let hits = db.search_full_text("vectors", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].handle.block_id, Some(BlockId::new("bbbb")));
    assert_eq!(hits[0].handle.doc_path, note());
    assert_eq!(
        db.query_sql("SELECT count(*) AS n FROM blocks_fts", &[]).unwrap()[0]["n"],
        2
    );

    let narrowed = DocumentSnapshot {
        frontmatter: frontmatter(),
        blocks: initial.blocks[..1].to_vec(),
    };
    db.derive_document(&note(), Some(&notes_type()), &narrowed, None)
        .unwrap();
    assert_eq!(
        db.query_sql("SELECT count(*) AS n FROM blocks", &[]).unwrap()[0]["n"],
        1
    );
    assert_eq!(
        db.query_sql("SELECT count(*) AS n FROM blocks_fts", &[]).unwrap()[0]["n"],
        1
    );
    assert!(db.search_full_text("vectors", 10).unwrap().is_empty());
    assert_eq!(db.search_full_text("Embeddings", 10).unwrap().len(), 1);

    db.delete_document(&note()).unwrap();
    for table in ["blocks_fts", "blocks"] {
        assert_eq!(
            db.query_sql(&format!("SELECT count(*) AS n FROM {table}"), &[])
                .unwrap()[0]["n"],
            0
        );
    }
}

#[test]
fn sql_is_read_only() {
    let db = IndexDb::open_in_memory().unwrap();
    for statement in [
        "DELETE FROM documents",
        "INSERT INTO documents (doc_path) VALUES ('x')",
        "SELECT 1; DROP TABLE documents",
    ] {
        assert!(db.query_sql(statement, &[]).is_err(), "`{statement}` allowed");
    }
    assert!(db.query_sql("SELECT 1 AS one", &[]).is_ok());
}

#[test]
fn vectors_round_trip_through_sqlite_vec() {
    let mut db = IndexDb::open_in_memory().unwrap();
    let snapshot = DocumentSnapshot {
        frontmatter: frontmatter(),
        blocks: vec![
            Block::new(BlockId::new("aaaa"), BlockKind::Paragraph, "about rust"),
            Block::new(BlockId::new("bbbb"), BlockKind::Paragraph, "about cooking"),
        ],
    };
    db.derive_document(&note(), Some(&notes_type()), &snapshot, None)
        .unwrap();

    let spec = crate::vector::EmbeddingSpec::new("test-model", 4).unwrap();
    let v1 = [1.0f32, 0.0, 0.0, 0.0];
    let v2 = [0.0f32, 1.0, 0.0, 0.0];
    replace_document_vectors(
        &db,
        &spec,
        &note(),
        &[
            ("aaaa", v1.as_slice(), "h1"),
            ("bbbb", v2.as_slice(), "h2"),
        ],
        &[],
    )
    .unwrap();

    let query = [1.0f32, 0.0, 0.0, 0.0];
    let hits = search_vectors(&db, &query, 2, None).unwrap();
    assert_eq!(hits.len(), 2);
    let ids: Vec<&str> = hits.iter().map(|(_, id, _)| id.as_str()).collect();
    assert!(ids.contains(&"aaaa") && ids.contains(&"bbbb"));
    assert_eq!(search_vectors(&db, &query, 1, None).unwrap().len(), 1);

    delete_vectors(&db, &note()).unwrap();
    assert!(search_vectors(&db, &query, 2, None).unwrap().is_empty());
}

#[test]
fn links_come_from_body_and_frontmatter() {
    let blocks = vec![Block::new(
        BlockId::new("aaaa"),
        BlockKind::Paragraph,
        "See [[Other Note]] and [[folder/third|alias]] but not [web](https://example.com).",
    )];
    let frontmatter = vec![(
        "related".into(),
        PropertyValue::List(vec![PropertyValue::String("[[Fourth]]".into())]),
    )];
    let links = extract_links(&frontmatter, &blocks);
    let targets: Vec<&str> = links.iter().map(|l| l.target.as_str()).collect();
    assert_eq!(targets, vec!["Other Note", "folder/third", "Fourth"]);
    assert_eq!(links[1].alias.as_deref(), Some("alias"));
    assert_eq!(links[2].relation, "RELATED_TO");
}

#[test]
fn reindexing_keeps_inbound_edges_and_drops_orphan_ghosts() {
    let mut graph = GraphIndex::in_memory();
    let first = DocPath::new("first.md");
    let second = DocPath::new("second.md");
    let blocks = vec![Block::new(
        BlockId::new("aaaa"),
        BlockKind::Paragraph,
        "See [[second]] and [[missing]].",
    )];
    let links = extract_links(&[], &blocks);
    graph
        .reindex_document(&first, None, Some("First"), &blocks, &links)
        .unwrap();
    assert_eq!(graph.query("MATCH (b:Block) RETURN count(b) AS n").unwrap()[0]["n"], 1);
    assert_eq!(
        graph.query("MATCH ()-[r:CONTAINS]->() RETURN count(r) AS n").unwrap()[0]["n"],
        1
    );

    graph
        .reindex_document(&second, None, Some("Second"), &[], &[])
        .unwrap();
    let rows = graph
        .query("MATCH (s:Document {path: 'first.md'})-[:LINKS_TO]->(t:Document {path: 'second.md'}) RETURN t.is_ghost AS ghost")
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["ghost"], false);
    assert_eq!(
        graph
            .query("MATCH (d:Document {path: 'second.md'}) RETURN count(d) AS n")
            .unwrap()[0]["n"],
        1
    );

    graph
        .reindex_document(&first, None, Some("First"), &[], &[])
        .unwrap();
    assert_eq!(
        graph
            .query("MATCH (s:Document {path: 'first.md'})-[r]->() RETURN count(r) AS n")
            .unwrap()[0]["n"],
        0
    );
    assert_eq!(
        graph
            .query("MATCH (d:Document {is_ghost: true}) RETURN count(d) AS n")
            .unwrap()[0]["n"],
        0
    );
    assert_eq!(graph.query("MATCH (b:Block) RETURN count(b) AS n").unwrap()[0]["n"], 0);
    assert_eq!(
        graph.query("MATCH ()-[r:CONTAINS]->() RETURN count(r) AS n").unwrap()[0]["n"],
        0
    );
}

#[test]
fn graph_indexes_edges_ghosts_and_ignores_plain_titles() {
    let mut graph = GraphIndex::in_memory();
    let plain_fm = vec![("title".into(), PropertyValue::String("Foo".into()))];
    let plain_blocks = vec![Block::new(
        BlockId::new("aaaa"),
        BlockKind::Paragraph,
        "No links here.",
    )];
    let links = extract_links(&plain_fm, &plain_blocks);
    graph
        .reindex_document(&note(), Some(&notes_type()), Some("First"), &plain_blocks, &links)
        .unwrap();
    assert_eq!(
        graph
            .query("MATCH (d:Document {is_ghost: true}) RETURN count(d) AS n")
            .unwrap()[0]["n"],
        0
    );
    assert_eq!(
        graph.query("MATCH (d:Document) RETURN count(d) AS n").unwrap()[0]["n"],
        1
    );

    let blocks = vec![Block::new(
        BlockId::new("bbbb"),
        BlockKind::Paragraph,
        "Links to [[second]].",
    )];
    let links = extract_links(&[], &blocks);
    graph
        .reindex_document(&note(), Some(&notes_type()), Some("First"), &blocks, &links)
        .unwrap();
    let rows = graph
        .query("MATCH (d:Document)-[:LINKS_TO]->(t) RETURN d.path AS source, t.path AS target, t.is_ghost AS ghost")
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["source"], "notes/first.md");
    assert_eq!(rows[0]["target"], "second.md");
    assert_eq!(rows[0]["ghost"], true);

    graph
        .reindex_document(&note(), Some(&notes_type()), Some("First"), &blocks, &[])
        .unwrap();
    assert!(
        graph
            .query("MATCH (d:Document)-[:LINKS_TO]->(t) RETURN d.path AS source, t.path AS target")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn cloned_index_handles_share_one_connection() {
    let mut db = IndexDb::open_in_memory().unwrap();
    let mut clone = db.clone();
    db.upsert_document(&note(), Some(&notes_type()), &frontmatter(), None)
        .unwrap();
    assert_eq!(
        clone.query_sql("SELECT title FROM documents", &[]).unwrap().len(),
        1
    );
    clone
        .upsert_document(
            &DocPath::new("notes/second.md"),
            Some(&notes_type()),
            &frontmatter(),
            None,
        )
        .unwrap();
    assert_eq!(
        db.query_sql("SELECT count(*) AS n FROM documents", &[]).unwrap()[0]["n"],
        2
    );
}

// --- Shared contracts ---

#[test]
fn doc_path_drops_escaping_and_absolute_components() {
    assert_eq!(DocPath::new("../../etc/passwd").as_str(), "etc/passwd");
    assert_eq!(DocPath::new("notes/../../outside.md").as_str(), "outside.md");
    assert_eq!(DocPath::new("/absolute/note.md").as_str(), "absolute/note.md");
    assert_eq!(DocPath::new("C:\\Users\\marten\\note.md").as_str(), "Users/marten/note.md");
    assert_eq!(DocPath::new(".\\notes\\.\\a.md").as_str(), "notes/a.md");

    for raw in [
        "../escape.md",
        "a/../../b.md",
        "..\\..\\escape.md",
        "/root.md",
        "../../../",
    ] {
        let path = DocPath::new(raw);
        assert!(!path.as_str().contains(".."), "{raw} -> {path}");
        assert!(!path.as_str().contains('\\'), "{raw} -> {path}");
        assert!(!path.as_str().starts_with('/'), "{raw} -> {path}");
    }
}

#[test]
fn doc_path_deserialization_is_normalized() {
    let path: DocPath = serde_json::from_str("\"../../escape.md\"").unwrap();
    assert_eq!(path.as_str(), "escape.md");
    assert_eq!(serde_json::to_string(&path).unwrap(), "\"escape.md\"");

    let nested: Vec<DocPath> =
        serde_json::from_str("[\"notes/./a.md\", \"C:\\\\x\\\\b.md\"]").unwrap();
    assert_eq!(nested[0].as_str(), "notes/a.md");
    assert_eq!(nested[1].as_str(), "x/b.md");
}

#[test]
fn resolved_paths_stay_below_their_root() {
    let root = PathBuf::from("C:/project");
    assert_eq!(DocPath::new("../../escape.md").to_fs_path(&root), root.join("escape.md"));
    let layout = ProjectLayout::new(root);
    assert_eq!(layout.crdt_db(), layout.hirn_dir().join("crdt.db"));
    assert_eq!(layout.index_db(), layout.hirn_dir().join("index.db"));
    assert_eq!(layout.graph_db(), layout.hirn_dir().join("graph.grafeo"));
}

#[test]
fn schema_toml_constraints_reach_hyalo_core() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "books/schema.toml",
        r#"
required = ["title"]
filename = "{title}.md"

[properties.title]
type = "string"
pattern = "^[A-Z]"
min_length = 3
max_length = 80

[properties.pages]
type = "number"
minimum = 1
maximum = 2000

[properties.genre]
type = "enum"
values = ["fiction", "nonfiction"]

[properties.contributors]
type = "object-list"
required_keys = ["name"]
allowed_keys = ["name", "role"]
"#,
    );

    let folders = discover(dir.path()).unwrap();
    assert_eq!(folders.len(), 1);
    let config = schema_config(&folders);
    let books = config.types.get("books").unwrap();
    assert_eq!(books.required, vec!["title".to_string()]);
    assert_eq!(books.filename_template.as_deref(), Some("{title}.md"));
    assert!(matches!(
        books.properties.get("title"),
        Some(PropertyConstraint::String {
            pattern: Some(p),
            min_length: Some(3),
            max_length: Some(80),
        }) if p == "^[A-Z]"
    ));
    assert!(matches!(
        books.properties.get("pages"),
        Some(PropertyConstraint::Number {
            minimum: Some(1.0),
            maximum: Some(2000.0),
        })
    ));
    assert!(matches!(
        books.properties.get("genre"),
        Some(PropertyConstraint::Enum { values }) if values == &["fiction", "nonfiction"]
    ));
    assert!(matches!(
        books.properties.get("contributors"),
        Some(PropertyConstraint::ObjectList {
            required_keys,
            allowed_keys: Some(allowed),
            ..
        }) if required_keys == &["name"] && allowed == &["name", "role"]
    ));
}

#[test]
fn rebuild_and_move_preserve_existing_vectors() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "notes/schema.toml", NOTE_SCHEMA);
    write_file(
        dir.path(),
        "notes/first.md",
        "---\ntitle: First\n---\n\nBody paragraph.\n",
    );
    let mut backend = crate::DataBackend::open(dir.path()).unwrap();
    backend.rebuild_index().unwrap();

    let from = DocPath::new("notes/first.md");
    let to = DocPath::new("notes/moved.md");
    let loaded = backend.load_existing(&from).unwrap();
    let block = loaded
        .snapshot
        .blocks
        .iter()
        .find(|b| !b.text.trim().is_empty())
        .unwrap();
    let hash = crate::vector::chunk_hash(&block.text);
    let spec = crate::vector::EmbeddingSpec::new("test-model", 4).unwrap();
    let emb = vec![0.25f32; 4];
    replace_document_vectors(
        backend.index(),
        &spec,
        &from,
        &[(block.id.as_str(), emb.as_slice(), hash.as_str())],
        &[],
    )
    .unwrap();

    backend.rebuild_index_preserving_vectors().unwrap();
    let hashes = read_chunk_hashes(backend.index(), &from).unwrap();
    assert_eq!(hashes.get(block.id.as_str()), Some(&hash));
    assert_eq!(search_vectors(backend.index(), &emb, 5, None).unwrap().len(), 1);

    backend.move_with_links(&from, &to, true).unwrap();
    assert!(read_chunk_hashes(backend.index(), &from).unwrap().is_empty());
    let moved_hashes = read_chunk_hashes(backend.index(), &to).unwrap();
    assert_eq!(moved_hashes.get(block.id.as_str()), Some(&hash));
    let hits = search_vectors(backend.index(), &emb, 5, None).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, to.as_str());
    assert_eq!(hits[0].1, block.id.as_str());
}

#[test]
fn embedding_spec_switch_resets_vectors_and_clear_removes_them() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "notes/schema.toml", NOTE_SCHEMA);
    write_file(
        dir.path(),
        "notes/first.md",
        "---\ntitle: First\n---\n\nBody paragraph.\n",
    );
    let mut backend = crate::DataBackend::open(dir.path()).unwrap();
    backend.rebuild_index().unwrap();

    let doc = DocPath::new("notes/first.md");
    let loaded = backend.load_existing(&doc).unwrap();
    let block = loaded
        .snapshot
        .blocks
        .iter()
        .find(|b| !b.text.trim().is_empty())
        .unwrap();
    let hash = crate::vector::chunk_hash(&block.text);

    let spec4 = crate::vector::EmbeddingSpec::new("model-a", 4).unwrap();
    let emb4 = [1.0f32, 0.0, 0.0, 0.0];
    replace_document_vectors(
        backend.index(),
        &spec4,
        &doc,
        &[(block.id.as_str(), emb4.as_slice(), hash.as_str())],
        &[],
    )
    .unwrap();
    assert_eq!(backend.embedding_spec().unwrap(), Some(spec4));
    assert_eq!(read_chunk_hashes(backend.index(), &doc).unwrap().len(), 1);
    assert_eq!(search_vectors(backend.index(), &emb4, 5, None).unwrap().len(), 1);

    let spec8 = crate::vector::EmbeddingSpec::new("model-b", 8).unwrap();
    let reset = backend.configure_embeddings(&spec8).unwrap();
    assert!(reset);
    assert_eq!(backend.embedding_spec().unwrap(), Some(spec8.clone()));
    assert!(read_chunk_hashes(backend.index(), &doc).unwrap().is_empty());
    let emb8 = [1.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    assert!(search_vectors(backend.index(), &emb8, 5, None).unwrap().is_empty());

    replace_document_vectors(
        backend.index(),
        &spec8,
        &doc,
        &[(block.id.as_str(), emb8.as_slice(), hash.as_str())],
        &[],
    )
    .unwrap();
    assert_eq!(search_vectors(backend.index(), &emb8, 5, None).unwrap().len(), 1);

    backend.clear_embeddings().unwrap();
    assert_eq!(backend.embedding_spec().unwrap(), None);
    assert!(read_chunk_hashes(backend.index(), &doc).unwrap().is_empty());
    assert!(search_vectors(backend.index(), &emb8, 5, None).unwrap().is_empty());
}

#[test]
fn frontmatter_only_write_preserves_crlf_and_body_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let body = "\r\n#  Heading\r\n\r\nCustom   spacing *kept*.\r\n\r\n- [ ] item\r\n";
    let source = format!("---\r\ntitle: Original\r\nstatus: draft\r\n---{body}");
    let path = write_file(dir.path(), "notes/crlf.md", &source);

    let mut snapshot = parse_document(&source).unwrap();
    snapshot.frontmatter[1].1 = PropertyValue::String("done".into());

    let written =
        crate::tier2::writeback::write_document(&path, Some(&source), &snapshot, &[]).unwrap();
    let closing = written
        .find("\r\n---\r\n")
        .expect("closing CRLF frontmatter delimiter");
    let frontmatter = &written[..closing + "\r\n---".len()];
    let written_body = &written[closing + "\r\n---".len()..];

    assert!(frontmatter.starts_with("---\r\n"), "{frontmatter:?}");
    assert!(frontmatter.contains("status: done"), "{frontmatter:?}");
    assert!(
        !frontmatter.replace("\r\n", "").contains('\n'),
        "bare LF leaked into CRLF frontmatter: {frontmatter:?}"
    );
    assert_eq!(written_body, body);
    assert_eq!(std::fs::read(&path).unwrap(), written.as_bytes());
}
