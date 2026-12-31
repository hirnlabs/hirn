//! End-to-end backend tests over fixture projects.

mod common;

use common::{NOTE_SCHEMA, fixture, write_file};
use hirn_data::api::{RetrieveMode, RetrieveQuery};
use hirn_data::backend::DataBackend;
use hirn_data::types::{BlockId, DocPath, PropertyValue, TypeName};
use hirn_data::{BlockEmbedding, DocumentSnapshot, Embedder, EmbeddingSpec, Error, Result};

const FIRST_NOTE: &str = "---
title: First note
status: draft
related:
  - '[[Second Note]]'
---

# Embedded storage

The index lives beside the project in a single SQLite database.

It also holds a vector table.
";

const SECOND_NOTE: &str = "---
title: Second note
status: done
---

A plain note with no heading.
";

fn note_fixture() -> tempfile::TempDir {
    fixture(&[
        ("notes/schema.toml", NOTE_SCHEMA),
        ("notes/first.md", FIRST_NOTE),
        ("notes/second.md", SECOND_NOTE),
    ])
}

#[derive(Default)]
struct StubEmbedder {
    embeds: std::sync::atomic::AtomicUsize,
}

impl Embedder for StubEmbedder {
    fn spec(&self) -> EmbeddingSpec {
        EmbeddingSpec::new("stub", 4).unwrap()
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        self.embeds
            .fetch_add(texts.len(), std::sync::atomic::Ordering::Relaxed);
        Ok(texts
            .iter()
            .enumerate()
            .map(|(idx, _)| {
                let mut v = vec![0.0f32; 4];
                v[idx % 4] = 1.0;
                v
            })
            .collect())
    }
}

#[test]
fn concurrent_backends_merge_distinct_property_sets() {
    let dir = note_fixture();
    let doc = DocPath::new("notes/first.md");
    let mut left = DataBackend::open(dir.path()).unwrap();
    let mut right = DataBackend::open(dir.path()).unwrap();
    left.load(&doc).unwrap();
    right.load(&doc).unwrap();

    left.document(&doc)
        .unwrap()
        .set_property("left", &PropertyValue::String("one".into()))
        .unwrap();
    left.flush(&doc).unwrap();

    right
        .document(&doc)
        .unwrap()
        .set_property("right", &PropertyValue::String("two".into()))
        .unwrap();
    right.flush(&doc).unwrap();

    let mut reloaded = DataBackend::open(dir.path()).unwrap();
    let loaded = reloaded.load(&doc).unwrap();
    assert_eq!(
        loaded.snapshot.property("left"),
        Some(&PropertyValue::String("one".into()))
    );
    assert_eq!(
        loaded.snapshot.property("right"),
        Some(&PropertyValue::String("two".into()))
    );
}

#[test]
fn freshness_reports_new_changed_and_missing_files() {
    let dir = note_fixture();
    let mut backend = DataBackend::open(dir.path()).unwrap();
    backend.rebuild_index().unwrap();
    assert!(backend.check_freshness().unwrap().fresh);

    write_file(dir.path(), "notes/third.md", "---\ntitle: Third\n---\n");
    let report = backend.check_freshness().unwrap();
    assert_eq!(report.new_files, vec!["notes/third.md".to_string()]);

    backend.rebuild_index().unwrap();
    let first = dir.path().join("notes/first.md");
    std::fs::write(
        &first,
        format!("{}\nchanged\n", std::fs::read_to_string(&first).unwrap()),
    )
    .unwrap();
    let report = backend.check_freshness().unwrap();
    assert_eq!(report.changed_files, vec!["notes/first.md".to_string()]);

    std::fs::remove_file(dir.path().join("notes/second.md")).unwrap();
    let report = backend.check_freshness().unwrap();
    assert!(report.missing_files.contains(&"notes/second.md".to_string()));
    assert!(
        report
            .orphaned_documents
            .contains(&"notes/second.md".to_string())
    );
}

#[test]
fn backend_loads_a_document_and_derives_every_index() {
    let dir = note_fixture();
    let mut backend = DataBackend::open(dir.path()).unwrap();
    let doc = DocPath::new("notes/first.md");

    let loaded = backend.load(&doc).unwrap();
    assert_eq!(loaded.type_name.unwrap().as_str(), "notes");
    assert_eq!(title_of(&loaded.snapshot).as_str(), "First note");
    assert_eq!(loaded.snapshot.blocks[0].kind.as_str(), "heading");

    let rows = backend
        .query_sql("SELECT title, status FROM type_notes ORDER BY doc_path")
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["title"], "First note");

    let hits = backend.query_full_text("vector", 5).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].handle.doc_path, doc);

    let rows = backend
        .query("MATCH (d:Document)-[:RELATED_TO]->(t) RETURN t.path AS target")
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["target"], "Second Note.md");

    let vectors = StubEmbedder::default();
    let count = backend.embed_with(&vectors, Some(&doc)).unwrap();
    assert_eq!(count, 3);
    assert_eq!(
        vectors.embeds.load(std::sync::atomic::Ordering::Relaxed),
        3
    );
}

fn title_of(snapshot: &DocumentSnapshot) -> String {
    match snapshot.property("title") {
        Some(PropertyValue::String(title)) => title.clone(),
        other => panic!("unexpected title {other:?}"),
    }
}

#[test]
fn a_frontmatter_set_leaves_blocks_and_fts_and_body_bytes_alone() {
    let dir = note_fixture();
    let first = dir.path().join("notes/first.md");
    let mut backend = DataBackend::open(dir.path()).unwrap();
    let doc = DocPath::new("notes/first.md");
    backend.load(&doc).unwrap();

    let body_before = std::fs::read_to_string(&first)
        .unwrap()
        .split_once("\n---\n")
        .map(|(_, body)| body.to_string())
        .expect("fixture has frontmatter");
    let before: i64 = backend
        .query_sql("SELECT count(*) AS n FROM blocks_fts")
        .unwrap()[0]["n"]
        .as_i64()
        .unwrap();

    backend
        .document(&doc)
        .unwrap()
        .set_property("status", &PropertyValue::String("review".into()))
        .unwrap();
    backend.flush_frontmatter(&doc).unwrap();

    let rows = backend.query_sql("SELECT status FROM type_notes").unwrap();
    assert_eq!(rows[0]["status"], "review");

    let after: i64 = backend
        .query_sql("SELECT count(*) AS n FROM blocks_fts")
        .unwrap()[0]["n"]
        .as_i64()
        .unwrap();
    assert_eq!(before, after);
    assert_eq!(backend.query_full_text("vector", 5).unwrap().len(), 1);

    backend.load(&doc).unwrap();
    let written = std::fs::read_to_string(&first).unwrap();
    assert!(written.contains("status: review"));
    let body_after = written
        .split_once("\n---\n")
        .map(|(_, body)| body.to_string())
        .expect("written file has frontmatter");
    assert_eq!(body_after, body_before);
}

#[test]
fn backend_rebuilds_every_document_from_markdown() {
    let dir = note_fixture();
    let mut backend = DataBackend::open(dir.path()).unwrap();
    assert_eq!(backend.rebuild_index().unwrap(), 2);

    let rows = backend
        .query_sql("SELECT doc_path, title FROM documents ORDER BY doc_path")
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["title"], "Second note");

    let rows = backend
        .query_sql("SELECT count(*) AS n FROM type_notes")
        .unwrap();
    assert_eq!(rows[0]["n"], 2);
}

#[test]
fn open_document_writes_back_and_absorbs_external_edits() {
    let dir = note_fixture();
    let first = dir.path().join("notes/first.md");
    let mut backend = DataBackend::open(dir.path()).unwrap();
    let doc = DocPath::new("notes/first.md");

    backend.load(&doc).unwrap();
    let id: BlockId = backend
        .document(&doc)
        .unwrap()
        .append_block(hirn_data::BlockKind::Paragraph, "Added in the CRDT.")
        .unwrap();
    assert_eq!(id.as_str().len(), 10);
    backend.flush(&doc).unwrap();

    let written = std::fs::read_to_string(&first).unwrap();
    assert!(written.contains("Added in the CRDT."));
    assert!(written.starts_with("---\n") && written.contains("title: First note"));

    let external = format!("{written}\nA line from an external editor.\n");
    backend.apply_external_edit(&doc, &external).unwrap();
    let loaded = backend.load_existing(&doc).unwrap();
    assert!(
        loaded
            .snapshot
            .blocks
            .iter()
            .any(|b| b.text == "A line from an external editor.")
    );
    assert!(
        loaded
            .snapshot
            .blocks
            .iter()
            .any(|b| b.text == "Added in the CRDT.")
    );
}

#[test]
fn external_edit_persists_merges_and_releases_in_crdt_db() {
    let dir = note_fixture();
    let doc = DocPath::new("notes/first.md");
    let mut backend = DataBackend::open(dir.path()).unwrap();
    let source = FIRST_NOTE.replace("vector table.", "vector table with an external marker.");

    backend.apply_external_edit(&doc, &source).unwrap();
    assert!(dir.path().join(".hirn/crdt.db").exists());
    assert!(!dir.path().join(".hirn/docs").exists());
    assert!(backend.has_crdt_state(&doc).unwrap());
    backend.flush(&doc).unwrap();
    backend.release(&doc);
    assert!(backend.document(&doc).is_none());
    assert_eq!(backend.query_full_text("marker", 10).unwrap().len(), 1);

    let second_source = format!("{source}\nA line from another process.\n");
    backend.apply_external_edit(&doc, &second_source).unwrap();
    assert!(backend.document(&doc).is_some());
    backend.flush(&doc).unwrap();
    let written = std::fs::read_to_string(dir.path().join("notes/first.md")).unwrap();
    assert!(written.contains("A line from another process."));
    backend.release(&doc);
    assert!(backend.document(&doc).is_none());

    let loaded = backend.load_existing(&doc).unwrap();
    assert!(
        loaded
            .snapshot
            .blocks
            .iter()
            .any(|b| b.text == "A line from another process.")
    );
}

#[test]
fn rebuild_stores_loro_for_all_files_and_folds_disk_edits() {
    let dir = note_fixture();
    let first = DocPath::new("notes/first.md");
    let second = DocPath::new("notes/second.md");
    let mut backend = DataBackend::open(dir.path()).unwrap();

    backend.rebuild_index().unwrap();
    assert!(dir.path().join(".hirn/crdt.db").exists());
    assert!(!dir.path().join(".hirn/docs").exists());
    assert!(backend.has_crdt_state(&first).unwrap());
    assert!(backend.has_crdt_state(&second).unwrap());
    assert!(backend.document(&first).is_none());
    assert!(backend.document(&second).is_none());

    let heading_id = backend.load_existing(&first).unwrap().snapshot.blocks[0]
        .id
        .clone();
    let edited = FIRST_NOTE.replace(
        "It also holds a vector table.",
        "It also holds a vector table rebuilt from disk.",
    );
    std::fs::write(dir.path().join("notes/first.md"), edited).unwrap();

    backend.rebuild_index().unwrap();
    let after = backend.load_existing(&first).unwrap();
    assert_eq!(after.snapshot.blocks[0].id, heading_id);
    assert!(
        after
            .snapshot
            .blocks
            .iter()
            .any(|b| b.text.contains("rebuilt from disk"))
    );
}

#[test]
fn load_folds_in_edits_made_while_the_document_was_closed() {
    let dir = note_fixture();
    let doc = DocPath::new("notes/second.md");
    {
        let mut backend = DataBackend::open(dir.path()).unwrap();
        let loaded = backend.load(&doc).unwrap();
        assert!(
            loaded
                .snapshot
                .blocks
                .iter()
                .any(|b| b.text == "A plain note with no heading.")
        );
    }

    let edited = SECOND_NOTE.replace("A plain note with no heading.", "Edited while closed.");
    std::fs::write(dir.path().join("notes/second.md"), edited).unwrap();

    let mut backend = DataBackend::open(dir.path()).unwrap();
    let loaded = backend.load(&doc).unwrap();
    assert!(
        loaded
            .snapshot
            .blocks
            .iter()
            .any(|b| b.text == "Edited while closed.")
    );
}

#[test]
fn loading_missing_document_reports_not_found() {
    let dir = note_fixture();
    let mut backend = DataBackend::open(dir.path()).unwrap();
    match backend.load(&DocPath::new("notes/absent.md")) {
        Err(Error::NotFound(name)) => assert!(name.contains("absent.md")),
        other => panic!("expected NotFound, got {other:?}"),
    }
}

#[test]
fn change_type_validates_against_the_target_type() {
    let dir = note_fixture();
    write_file(
        dir.path(),
        "journal/schema.toml",
        "required = [\"summary\"]\n",
    );
    let mut backend = DataBackend::open(dir.path()).unwrap();
    let doc = DocPath::new("notes/first.md");

    let violations = backend
        .change_type(&doc, &TypeName::new("journal"))
        .unwrap();
    assert!(violations.iter().any(|v| v.contains("summary")));
    assert!(!violations.iter().any(|v| v.contains("title")));
    assert!(dir.path().join("journal/first.md").exists());
}

#[test]
fn rebuild_index_drops_rows_for_deleted_files() {
    let dir = note_fixture();
    let mut backend = DataBackend::open(dir.path()).unwrap();
    assert_eq!(backend.rebuild_index().unwrap(), 2);
    std::fs::remove_file(dir.path().join("notes/second.md")).unwrap();

    assert_eq!(backend.rebuild_index().unwrap(), 1);
    assert_eq!(
        backend
            .query_sql("SELECT count(*) AS n FROM documents")
            .unwrap()[0]["n"],
        1
    );
    assert_eq!(
        backend
            .query_sql("SELECT count(*) AS n FROM type_notes")
            .unwrap()[0]["n"],
        1
    );
    assert_eq!(
        backend
            .query("MATCH (d:Document {is_ghost: false}) RETURN count(d) AS n")
            .unwrap()[0]["n"],
        1
    );
}

#[test]
fn clearing_the_last_link_removes_the_graph_edge() {
    let dir = note_fixture();
    let mut backend = DataBackend::open(dir.path()).unwrap();
    let doc = DocPath::new("notes/first.md");
    backend.load(&doc).unwrap();

    assert_eq!(
        backend
            .query("MATCH ()-[r:RELATED_TO]->() RETURN count(r) AS n")
            .unwrap()[0]["n"],
        1
    );

    backend
        .document(&doc)
        .unwrap()
        .delete_property("related")
        .unwrap();
    backend.flush_frontmatter(&doc).unwrap();

    assert_eq!(
        backend
            .query("MATCH ()-[r:RELATED_TO]->() RETURN count(r) AS n")
            .unwrap()[0]["n"],
        0
    );
}

#[test]
fn deleting_a_document_clears_every_tier() {
    let dir = note_fixture();
    let mut backend = DataBackend::open(dir.path()).unwrap();
    backend.rebuild_index().unwrap();
    let doc = DocPath::new("notes/second.md");

    backend.delete(&doc).unwrap();
    assert!(!dir.path().join("notes/second.md").exists());
    assert_eq!(
        backend
            .query_sql("SELECT count(*) AS n FROM documents WHERE doc_path = 'notes/second.md'")
            .unwrap()[0]["n"],
        0
    );
    assert_eq!(
        backend
            .query("MATCH (d:Document {path: 'notes/second.md'}) RETURN count(d) AS n")
            .unwrap()[0]["n"],
        0
    );
}

#[test]
fn move_with_links_rejects_collision_before_rewriting_inbound_links() {
    let dir = note_fixture();
    let second_content = "---\ntitle: Second note\nstatus: done\n---\n\nSee [[notes/first]].\n";
    write_file(dir.path(), "notes/second.md", second_content);
    let mut backend = DataBackend::open(dir.path()).unwrap();
    backend.rebuild_index().unwrap();

    let before_first = std::fs::read(dir.path().join("notes/first.md")).unwrap();
    let before_second = std::fs::read(dir.path().join("notes/second.md")).unwrap();

    let err = backend
        .move_with_links(
            &DocPath::new("notes/first.md"),
            &DocPath::new("notes/second.md"),
            true,
        )
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "unexpected error: {err:?}");
    assert_eq!(
        std::fs::read(dir.path().join("notes/first.md")).unwrap(),
        before_first
    );
    assert_eq!(
        std::fs::read(dir.path().join("notes/second.md")).unwrap(),
        before_second
    );
}

#[test]
fn load_and_load_existing_return_not_found_after_external_delete() {
    let dir = note_fixture();
    let mut backend = DataBackend::open(dir.path()).unwrap();
    backend.rebuild_index().unwrap();
    let second = DocPath::new("notes/second.md");
    std::fs::remove_file(dir.path().join("notes/second.md")).unwrap();

    assert!(matches!(backend.load(&second), Err(Error::NotFound(_))));
    assert!(matches!(
        backend.load_existing(&second),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn load_existing_and_lint_type_filter_respect_frontmatter_type() {
    let dir = fixture(&[(
        "jobs/01-task.md",
        "---\ntitle: Task\ntype: job\n---\n# Task\n\n- [] bad\n",
    )]);
    let mut backend = DataBackend::open(dir.path()).unwrap();
    backend.rebuild_index().unwrap();
    let doc = DocPath::new("jobs/01-task.md");

    let loaded = backend.load_existing(&doc).unwrap();
    assert_eq!(loaded.type_name, Some(TypeName::new("job")));

    let report = backend.lint_project(&[], Some("job"), None).unwrap();
    assert!(
        report
            .findings
            .iter()
            .any(|finding| finding.doc_path == "jobs/01-task.md"),
        "expected findings for jobs/01-task.md, got {:?}",
        report.findings
    );
}

#[test]
fn decoupled_embedding_flow_skips_unchanged_switches_dim_and_clears() {
    let dir = note_fixture();
    let mut backend = DataBackend::open(dir.path()).unwrap();
    backend.rebuild_index().unwrap();
    assert_eq!(backend.embedding_spec().unwrap(), None);

    let spec4 = EmbeddingSpec::new("stub", 4).unwrap();
    let pending = backend.pending_embedding_chunks(&spec4, None).unwrap();
    assert_eq!(pending.len(), 2);
    assert_eq!(backend.embedding_spec().unwrap(), Some(spec4.clone()));

    let mut total = 0usize;
    for doc_pending in &pending {
        let upserts: Vec<BlockEmbedding> = doc_pending
            .chunks
            .iter()
            .enumerate()
            .map(|(i, chunk)| {
                let mut vector = vec![0.0f32; 4];
                vector[if i == 0 { 0 } else { 1 }] = 1.0;
                BlockEmbedding {
                    block_id: chunk.block_id.clone(),
                    vector,
                    hash: chunk.hash.clone(),
                }
            })
            .collect();
        total += backend
            .store_embeddings(&spec4, &doc_pending.doc_path, &upserts, &doc_pending.stale_block_ids)
            .unwrap();
    }
    assert!(total >= 4);

    let hits = backend.query_vectors(&[1.0, 0.0, 0.0, 0.0], 5).unwrap();
    assert!(!hits.is_empty());

    // Unchanged chunks are skipped on the next pending scan.
    let again = backend.pending_embedding_chunks(&spec4, None).unwrap();
    assert!(again.is_empty(), "expected no pending chunks, got {again:?}");

    // Switching model/dim resets stored vectors and re-queues all chunks.
    let spec8 = EmbeddingSpec::new("stub-v2", 8).unwrap();
    let reset_pending = backend.pending_embedding_chunks(&spec8, None).unwrap();
    assert_eq!(reset_pending.len(), 2);
    assert_eq!(backend.embedding_spec().unwrap(), Some(spec8.clone()));
    assert!(
        backend
            .query_vectors(&[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], 5)
            .unwrap()
            .is_empty()
    );

    let first_doc = &reset_pending[0];
    let upserts8: Vec<BlockEmbedding> = first_doc
        .chunks
        .iter()
        .map(|chunk| BlockEmbedding {
            block_id: chunk.block_id.clone(),
            vector: vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            hash: chunk.hash.clone(),
        })
        .collect();
    backend
        .store_embeddings(&spec8, &first_doc.doc_path, &upserts8, &first_doc.stale_block_ids)
        .unwrap();
    assert!(
        !backend
            .query_vectors(&[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], 5)
            .unwrap()
            .is_empty()
    );

    backend.clear_embeddings().unwrap();
    assert_eq!(backend.embedding_spec().unwrap(), None);
    assert!(
        backend
            .query_vectors(&[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], 5)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn retrieve_supports_keyword_fallback_hybrid_rrf_filters_context_and_graph() {
    let dir = fixture(&[
        ("notes/schema.toml", NOTE_SCHEMA),
        (
            "notes/both.md",
            "---\ntitle: Both Match\nstatus: draft\ntags:\n  - alpha\n---\n\nContext before sentence.\n\nA note discussing quartz minerals and [[notes/linked]].\n\nContext after sentence.\n",
        ),
        (
            "notes/lex_only.md",
            "---\ntitle: Lexical Only\nstatus: draft\ntags:\n  - alpha\n---\n\nQuartz quartz quartz everywhere in text.\n",
        ),
        (
            "notes/sem_only.md",
            "---\ntitle: Semantic Only\nstatus: draft\ntags:\n  - beta\n---\n\nVolcanic basalt formations.\n",
        ),
        (
            "notes/linked.md",
            "---\ntitle: Linked Neighbor\nstatus: done\ntags:\n  - alpha\n---\n\nDark obsidian glass.\n",
        ),
    ]);
    let mut backend = DataBackend::open(dir.path()).unwrap();
    backend.rebuild_index().unwrap();

    // Keyword mode works without embeddings.
    let kw_hits = backend
        .retrieve(&RetrieveQuery {
            text: Some("quartz".into()),
            mode: RetrieveMode::Keyword,
            limit: Some(10),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(kw_hits.len(), 2);
    assert!(kw_hits.iter().all(|h| h.fts_rank.is_some() && h.vector_rank.is_none()));

    // Hybrid gracefully falls back to FTS5 when embeddings are not configured.
    let fallback_hits = backend
        .retrieve(&RetrieveQuery {
            text: Some("quartz".into()),
            vector: Some(vec![1.0, 0.0, 0.0, 0.0]),
            mode: RetrieveMode::Hybrid,
            limit: Some(10),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(fallback_hits.len(), 2);
    assert!(
        fallback_hits
            .iter()
            .all(|h| h.fts_rank.is_some() && h.vector_rank.is_none())
    );

    // Configure 4d vectors:
    // - sem_only ("basalt") is vector rank 1 ([1.0, 0.0, 0.0, 0.0])
    // - both ("quartz") is vector rank 2 ([0.9, 0.4358899, 0.0, 0.0]) AND FTS rank 2
    // - lex_only ("quartz quartz quartz") is FTS rank 1, orthogonal vector ([0.0, 0.0, 1.0, 0.0])
    // - linked ("obsidian") is left unembedded so expand_graph surfaces it via 1-hop link
    let spec = EmbeddingSpec::new("stub", 4).unwrap();
    for doc_pending in backend.pending_embedding_chunks(&spec, None).unwrap() {
        if doc_pending.doc_path.as_str() == "notes/linked.md" {
            continue;
        }
        let upserts: Vec<BlockEmbedding> = doc_pending
            .chunks
            .iter()
            .map(|chunk| {
                let vector = if chunk.text.contains("basalt") {
                    vec![1.0, 0.0, 0.0, 0.0]
                } else if chunk.text.contains("quartz minerals") {
                    vec![0.9, 0.4358899, 0.0, 0.0]
                } else if chunk.text.contains("Quartz quartz") {
                    vec![0.0, 0.0, 1.0, 0.0]
                } else {
                    vec![0.0, 0.0, 0.0, 1.0]
                };
                BlockEmbedding {
                    block_id: chunk.block_id.clone(),
                    vector,
                    hash: chunk.hash.clone(),
                }
            })
            .collect();
        backend
            .store_embeddings(&spec, &doc_pending.doc_path, &upserts, &doc_pending.stale_block_ids)
            .unwrap();
    }

    // Hybrid RRF boosts notes/both.md above either single-leg #1, hydrates context, and expands graph.
    let hybrid_hits = backend
        .retrieve(&RetrieveQuery {
            text: Some("quartz".into()),
            vector: Some(vec![1.0, 0.0, 0.0, 0.0]),
            mode: RetrieveMode::Hybrid,
            limit: Some(10),
            context_window: 1,
            expand_graph: true,
            ..Default::default()
        })
        .unwrap();
    assert!(!hybrid_hits.is_empty());
    let top = &hybrid_hits[0];
    assert_eq!(top.doc_path, "notes/both.md", "{hybrid_hits:?}");
    assert!(top.fts_rank.is_some() && top.vector_rank.is_some(), "{top:?}");
    let ctx = top.context.as_deref().unwrap_or("");
    assert!(ctx.contains("Context before sentence."), "{ctx}");
    assert!(ctx.contains("Context after sentence."), "{ctx}");
    assert!(
        hybrid_hits
            .iter()
            .any(|h| h.doc_path == "notes/linked.md" && h.via_graph),
        "expected 1-hop graph neighbor notes/linked.md in {hybrid_hits:?}"
    );

    // Metadata pre-filter restricts results by type_name and tags.
    let filtered = backend
        .retrieve(&RetrieveQuery {
            text: Some("quartz".into()),
            vector: Some(vec![1.0, 0.0, 0.0, 0.0]),
            mode: RetrieveMode::Hybrid,
            type_name: Some("notes".into()),
            tags: vec!["alpha".into()],
            limit: Some(10),
            ..Default::default()
        })
        .unwrap();
    assert!(!filtered.is_empty());
    assert!(
        filtered.iter().all(|h| h.doc_path != "notes/sem_only.md"),
        "expected sem_only.md filtered out: {filtered:?}"
    );

    // Semantic mode hydrates text and reports vector rank/distance only.
    let sem_hits = backend
        .retrieve(&RetrieveQuery {
            vector: Some(vec![1.0, 0.0, 0.0, 0.0]),
            mode: RetrieveMode::Semantic,
            limit: Some(2),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(sem_hits[0].doc_path, "notes/sem_only.md");
    assert_eq!(sem_hits[0].vector_rank, Some(1));
    assert!(sem_hits[0].fts_rank.is_none());
    assert!(
        sem_hits[0]
            .text
            .as_deref()
            .unwrap_or("")
            .contains("basalt"),
        "{:?}",
        sem_hits[0]
    );
}

fn load_loro_doc(root: &std::path::Path, doc_uuid: &str) -> loro::LoroDoc {
    let conn =
        rusqlite::Connection::open(hirn_data::types::ProjectLayout::new(root).crdt_db()).unwrap();
    let row: Option<(Vec<u8>, Option<Vec<u8>>)> = conn
        .query_row(
            "SELECT snapshot, pending_updates FROM crdt_docs WHERE doc_uuid = ?1",
            [doc_uuid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    let doc = loro::LoroDoc::new();
    if let Some((snapshot, pending)) = row {
        doc.import(&snapshot).unwrap();
        if let Some(bytes) = pending {
            doc.import(&bytes).unwrap();
        }
    }
    let mut stmt = conn
        .prepare("SELECT payload FROM crdt_deltas WHERE doc_uuid = ?1 ORDER BY id ASC")
        .unwrap();
    let deltas = stmt
        .query_map([doc_uuid], |row| row.get::<_, Vec<u8>>(0))
        .unwrap();
    for delta in deltas {
        doc.import(&delta.unwrap()).unwrap();
    }
    doc
}

fn manifest_docs(
    root: &std::path::Path,
) -> std::collections::BTreeMap<String, (String, std::collections::BTreeMap<String, Vec<u8>>)> {
    let doc = load_loro_doc(root, hirn_data::types::DocId::MANIFEST);
    let docs_map = doc.get_map("docs");
    let mut out = std::collections::BTreeMap::new();
    for key in docs_map.keys() {
        let doc_id = key.to_string();
        let Some(loro::ValueOrContainer::Container(c)) = docs_map.get(&doc_id) else {
            continue;
        };
        let entry_map = c.into_map().unwrap();
        let Some(loro::ValueOrContainer::Value(loro::LoroValue::String(path))) =
            entry_map.get("path")
        else {
            continue;
        };
        let mut tombstones = std::collections::BTreeMap::new();
        if let Some(loro::ValueOrContainer::Container(tc)) = entry_map.get("tombstones") {
            let tomb_map = tc.into_map().unwrap();
            for peer in tomb_map.keys() {
                let peer_key = peer.to_string();
                if let Some(loro::ValueOrContainer::Value(loro::LoroValue::Binary(bytes))) =
                    tomb_map.get(&peer_key)
                {
                    tombstones.insert(peer_key, bytes.as_slice().to_vec());
                }
            }
        }
        out.insert(doc_id, (path.as_str().to_string(), tombstones));
    }
    out
}

fn is_tombstoned(
    tombstones: &std::collections::BTreeMap<String, Vec<u8>>,
    vv: &loro::VersionVector,
) -> bool {
    if tombstones.is_empty() {
        return false;
    }
    let mut merged = loro::VersionVector::default();
    for bytes in tombstones.values() {
        merged.merge(&loro::VersionVector::decode(bytes).unwrap());
    }
    merged.includes_vv(vv)
}

fn live_doc_id_for_path(root: &std::path::Path, path: &DocPath) -> String {
    manifest_docs(root)
        .into_iter()
        .find(|(doc_id, (entry_path, tombstones))| {
            entry_path == path.as_str()
                && !is_tombstoned(tombstones, &load_loro_doc(root, doc_id).oplog_vv())
        })
        .map(|(doc_id, _)| doc_id)
        .unwrap()
}

fn crdt_doc_uuids(root: &std::path::Path) -> Vec<String> {
    let conn =
        rusqlite::Connection::open(hirn_data::types::ProjectLayout::new(root).crdt_db()).unwrap();
    let mut stmt = conn
        .prepare("SELECT doc_uuid FROM crdt_docs WHERE doc_uuid != ?1 ORDER BY doc_uuid")
        .unwrap();
    stmt.query_map([hirn_data::types::DocId::MANIFEST], |row| row.get(0))
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap()
}

#[test]
fn renaming_document_preserves_doc_id_in_crdt_db() {
    let dir = note_fixture();
    let mut backend = DataBackend::open(dir.path()).unwrap();
    backend.rebuild_index().unwrap();

    let first = DocPath::new("notes/first.md");
    let renamed = DocPath::new("notes/renamed.md");
    let ext_renamed = DocPath::new("notes/moved-externally.md");

    let before_ids = crdt_doc_uuids(dir.path());
    let doc_id = live_doc_id_for_path(dir.path(), &first);

    // Backend rename preserves doc_uuid and updates path in __manifest__.
    backend.rename(&first, &renamed).unwrap();
    assert_eq!(crdt_doc_uuids(dir.path()), before_ids);
    assert_eq!(manifest_docs(dir.path())[&doc_id].0, renamed.as_str());

    // External rename (file already moved on disk) also preserves doc_uuid.
    std::fs::rename(
        renamed.to_fs_path(dir.path()),
        ext_renamed.to_fs_path(dir.path()),
    )
    .unwrap();
    backend.apply_external_rename(&renamed, &ext_renamed).unwrap();
    assert_eq!(crdt_doc_uuids(dir.path()), before_ids);
    assert_eq!(manifest_docs(dir.path())[&doc_id].0, ext_renamed.as_str());
}

#[test]
fn deleting_document_tombstones_in_manifest_and_doctor_stays_healthy() {
    let dir = note_fixture();
    let mut backend = DataBackend::open(dir.path()).unwrap();
    backend.rebuild_index().unwrap();

    let doc = DocPath::new("notes/second.md");
    let doc_id = live_doc_id_for_path(dir.path(), &doc);
    let ids_before = crdt_doc_uuids(dir.path());

    backend.delete(&doc).unwrap();

    // Row in crdt_docs is retained (tombstoned in __manifest__), not dropped.
    assert_eq!(crdt_doc_uuids(dir.path()), ids_before);
    let vv = load_loro_doc(dir.path(), &doc_id).oplog_vv();
    assert!(is_tombstoned(&manifest_docs(dir.path())[&doc_id].1, &vv));

    let doctor = backend.doctor().unwrap();
    assert!(doctor.healthy, "expected healthy doctor, got {doctor:?}");
    assert!(doctor.orphaned_crdt_docs.is_empty(), "{doctor:?}");
}

#[test]
fn rebuild_tombstones_externally_deleted_file_and_doctor_stays_healthy() {
    let dir = note_fixture();
    let mut backend = DataBackend::open(dir.path()).unwrap();
    backend.rebuild_index().unwrap();

    let doc = DocPath::new("notes/second.md");
    let doc_id = live_doc_id_for_path(dir.path(), &doc);
    let ids_before = crdt_doc_uuids(dir.path());

    std::fs::remove_file(doc.to_fs_path(dir.path())).unwrap();
    backend.rebuild_index().unwrap();

    assert_eq!(crdt_doc_uuids(dir.path()), ids_before);
    let vv = load_loro_doc(dir.path(), &doc_id).oplog_vv();
    assert!(is_tombstoned(&manifest_docs(dir.path())[&doc_id].1, &vv));

    let doctor = backend.doctor().unwrap();
    assert!(doctor.healthy, "expected healthy doctor, got {doctor:?}");
    assert!(doctor.orphaned_crdt_docs.is_empty(), "{doctor:?}");
}

#[test]
fn doctor_flags_unreferenced_crdt_docs_row() {
    let dir = note_fixture();
    let mut backend = DataBackend::open(dir.path()).unwrap();
    backend.rebuild_index().unwrap();

    let bogus_id = "bogus_orphan_id1";
    let conn =
        rusqlite::Connection::open(hirn_data::types::ProjectLayout::new(dir.path()).crdt_db())
            .unwrap();
    let snap = loro::LoroDoc::new()
        .export(loro::ExportMode::Snapshot)
        .unwrap();
    conn.execute(
        "INSERT INTO crdt_docs (doc_uuid, snapshot, pending_updates, updated_at)
         VALUES (?1, ?2, NULL, unixepoch())",
        rusqlite::params![bogus_id, snap],
    )
    .unwrap();
    drop(conn);

    let doctor = backend.doctor().unwrap();
    assert!(!doctor.healthy, "expected unhealthy doctor, got {doctor:?}");
    assert!(
        doctor.orphaned_crdt_docs.iter().any(|id| id == bogus_id),
        "expected {bogus_id} in {:?}",
        doctor.orphaned_crdt_docs
    );
}
