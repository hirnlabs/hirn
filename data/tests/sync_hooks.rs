use std::sync::{Arc, Mutex};
use std::time::Duration;

use hirn_data::{
    AssetKind, BlockKind, DataBackend, DataEvent, DocPath, EventOrigin, PropertyValue,
    RemoteApplyReport,
};
use tempfile::TempDir;

fn write_file(dir: &TempDir, rel: &str, contents: &str) {
    let path = dir.path().join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

fn read_file(dir: &TempDir, rel: &str) -> String {
    std::fs::read_to_string(dir.path().join(rel)).unwrap()
}

fn sync_one_way(src: &mut DataBackend, dst: &mut DataBackend) -> (bool, RemoteApplyReport) {
    let mut progress = false;
    let mut combined = RemoteApplyReport::default();

    let dst_manifest_vv = dst.manifest_version_vector().unwrap();
    let manifest_delta = src.export_manifest_updates(&dst_manifest_vv).unwrap();
    if !manifest_delta.is_empty() {
        let before = dst.manifest_version_vector().unwrap();
        let report = dst.apply_remote_manifest_updates(&manifest_delta).unwrap();
        if dst.manifest_version_vector().unwrap() != before {
            progress = true;
        }
        merge_report(&mut combined, report);
    }

    let doc_ids: Vec<_> = src
        .manifest_entries()
        .unwrap()
        .docs
        .into_iter()
        .filter(|d| d.has_local_state)
        .map(|d| d.doc_id)
        .collect();

    for doc_id in doc_ids {
        let dst_vv = dst.doc_version_vector(&doc_id).unwrap().unwrap_or_default();
        if let Some(delta) = src.export_doc_updates(&doc_id, &dst_vv).unwrap()
            && !delta.is_empty()
        {
            let before = dst.doc_version_vector(&doc_id).unwrap();
            let report = dst.apply_remote_doc_updates(&doc_id, &delta).unwrap();
            if dst.doc_version_vector(&doc_id).unwrap() != before {
                progress = true;
            }
            merge_report(&mut combined, report);
        }
    }

    (progress, combined)
}

fn merge_report(dst: &mut RemoteApplyReport, src: RemoteApplyReport) {
    dst.updated_docs.extend(src.updated_docs);
    dst.renamed_docs.extend(src.renamed_docs);
    dst.deleted_docs.extend(src.deleted_docs);
    dst.conflicts.extend(src.conflicts);
    for id in src.missing_docs {
        if !dst.missing_docs.contains(&id) {
            dst.missing_docs.push(id);
        }
    }
    for id in src.deferred_pending_docs {
        if !dst.deferred_pending_docs.contains(&id) {
            dst.deferred_pending_docs.push(id);
        }
    }
    for pair in src.missing_schemas {
        if !dst.missing_schemas.contains(&pair) {
            dst.missing_schemas.push(pair);
        }
    }
    for path in src.deleted_schemas {
        if !dst.deleted_schemas.contains(&path) {
            dst.deleted_schemas.push(path);
        }
    }
}

fn sync_pair(a: &mut DataBackend, b: &mut DataBackend) {
    for _ in 0..8 {
        let (p1, _) = sync_one_way(a, b);
        let (p2, _) = sync_one_way(b, a);
        if !p1 && !p2 {
            break;
        }
    }
}

fn seed_pair(rel: &str, contents: &str) -> (TempDir, DataBackend, TempDir, DataBackend) {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    write_file(&dir_a, rel, contents);
    let mut a = DataBackend::open(dir_a.path()).unwrap();
    a.import_project().unwrap();
    let mut b = DataBackend::open(dir_b.path()).unwrap();
    b.import_project().unwrap();
    sync_pair(&mut a, &mut b);
    (dir_a, a, dir_b, b)
}

#[test]
fn concurrent_edits_to_different_and_same_blocks_converge() {
    let (dir_a, mut a, dir_b, mut b) = seed_pair(
        "notes/doc.md",
        "The quick brown fox jumps over the lazy dog.\n\nSecond paragraph stays here.\n",
    );
    let doc = DocPath::new("notes/doc.md");

    a.load(&doc).unwrap();
    b.load(&doc).unwrap();

    // Concurrent edits to different spans of block 0 AND different blocks.
    a.document(&doc)
        .unwrap()
        .set_block_text_at(0, "The swift brown fox jumps over the lazy dog.")
        .unwrap();
    a.document(&doc)
        .unwrap()
        .append_block(BlockKind::Paragraph, "Added by alpha.")
        .unwrap();
    a.flush(&doc).unwrap();

    b.document(&doc)
        .unwrap()
        .set_block_text_at(0, "The quick brown fox jumps over the sleepy hound.")
        .unwrap();
    b.document(&doc)
        .unwrap()
        .set_block_text_at(1, "Second paragraph edited by beta.")
        .unwrap();
    b.flush(&doc).unwrap();

    sync_pair(&mut a, &mut b);

    // Tier 1 (disk)
    let disk_a = read_file(&dir_a, "notes/doc.md");
    let disk_b = read_file(&dir_b, "notes/doc.md");
    assert_eq!(disk_a, disk_b);
    assert!(disk_a.contains("The swift brown fox jumps over the sleepy hound."));
    assert!(disk_a.contains("Second paragraph edited by beta."));
    assert!(disk_a.contains("Added by alpha."));

    // Tier 2 (snapshot)
    assert_eq!(a.snapshot_of(&doc).unwrap(), b.snapshot_of(&doc).unwrap());

    // Tier 3 (FTS & SQL)
    assert!(!a.query_full_text("sleepy", 5).unwrap().is_empty());
    assert!(!b.query_full_text("sleepy", 5).unwrap().is_empty());
    assert!(!a.query_full_text("alpha", 5).unwrap().is_empty());
    assert!(!b.query_full_text("alpha", 5).unwrap().is_empty());
    let sql_a = a
        .query_sql("SELECT doc_path FROM documents ORDER BY doc_path")
        .unwrap();
    let sql_b = b
        .query_sql("SELECT doc_path FROM documents ORDER BY doc_path")
        .unwrap();
    assert_eq!(sql_a, sql_b);
    assert!(a.doctor().unwrap().healthy);
    assert!(b.doctor().unwrap().healthy);
}

#[test]
fn offline_rename_and_concurrent_edit_land_in_renamed_path() {
    let (dir_a, mut a, dir_b, mut b) = seed_pair("notes/a.md", "Original content.\n");
    write_file(&dir_a, "notes/ref.md", "See [[notes/a]] for details.\n");
    a.import_project().unwrap();
    sync_pair(&mut a, &mut b);

    let old_path = DocPath::new("notes/a.md");
    let new_path = DocPath::new("notes/b.md");

    // Peer A renames notes/a.md -> notes/b.md while Peer B edits notes/a.md offline.
    a.rename(&old_path, &new_path).unwrap();

    b.load(&old_path).unwrap();
    b.document(&old_path)
        .unwrap()
        .set_block_text_at(0, "Edited offline by peer B.")
        .unwrap();
    b.flush(&old_path).unwrap();

    sync_pair(&mut a, &mut b);

    assert!(!dir_a.path().join("notes/a.md").exists());
    assert!(!dir_b.path().join("notes/a.md").exists());
    assert_eq!(
        read_file(&dir_a, "notes/b.md"),
        "Edited offline by peer B.\n"
    );
    assert_eq!(
        read_file(&dir_b, "notes/b.md"),
        "Edited offline by peer B.\n"
    );

    // Inbound wikilink must remain untouched.
    assert_eq!(
        read_file(&dir_a, "notes/ref.md"),
        "See [[notes/a]] for details.\n"
    );
    assert_eq!(
        read_file(&dir_b, "notes/ref.md"),
        "See [[notes/a]] for details.\n"
    );

    assert!(a.doctor().unwrap().healthy);
    assert!(b.doctor().unwrap().healthy);
}

#[test]
fn edit_wins_over_delete_and_delete_vs_delete_converges() {
    // Subcase A: delete vs concurrent edit -> edit wins.
    let (dir_a, mut a, dir_b, mut b) = seed_pair("notes/shared.md", "Shared body.\n");
    let shared = DocPath::new("notes/shared.md");
    a.delete(&shared).unwrap();
    assert!(!dir_a.path().join("notes/shared.md").exists());

    b.load(&shared).unwrap();
    b.document(&shared)
        .unwrap()
        .set_block_text_at(0, "Survived delete with edit.")
        .unwrap();
    b.flush(&shared).unwrap();

    sync_pair(&mut a, &mut b);
    assert!(dir_a.path().join("notes/shared.md").exists());
    assert!(dir_b.path().join("notes/shared.md").exists());
    assert_eq!(
        read_file(&dir_a, "notes/shared.md"),
        "Survived delete with edit.\n"
    );
    assert_eq!(
        read_file(&dir_b, "notes/shared.md"),
        "Survived delete with edit.\n"
    );
    assert!(a.doctor().unwrap().healthy);
    assert!(b.doctor().unwrap().healthy);

    // Subcase B: delete vs delete -> stays deleted (no resurrection).
    write_file(&dir_a, "notes/gone.md", "Will be deleted.\n");
    a.import_project().unwrap();
    sync_pair(&mut a, &mut b);

    let gone = DocPath::new("notes/gone.md");
    a.delete(&gone).unwrap();
    b.delete(&gone).unwrap();

    sync_pair(&mut a, &mut b);
    assert!(!dir_a.path().join("notes/gone.md").exists());
    assert!(!dir_b.path().join("notes/gone.md").exists());
    assert!(a.doctor().unwrap().healthy);
    assert!(b.doctor().unwrap().healthy);
}

#[test]
fn out_of_order_delta_holds_pending_updates_and_defers_collision() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    let dup = DocPath::new("notes/dup.md");

    write_file(&dir_a, "notes/dup.md", "Alpha base.\n");
    write_file(&dir_b, "notes/dup.md", "Beta divergent.\n");

    let mut a = DataBackend::open(dir_a.path()).unwrap();
    a.import_project().unwrap();
    let mut b = DataBackend::open(dir_b.path()).unwrap();
    b.import_project().unwrap();

    let id_a = a.doc_id_for(&dup).unwrap().unwrap();
    let id_b = b.doc_id_for(&dup).unwrap().unwrap();
    assert_ne!(id_a, id_b);

    // Commit 1 (delta_1 from empty VV includes base + commit 1).
    a.load(&dup).unwrap();
    a.document(&dup)
        .unwrap()
        .set_block_text_at(0, "Alpha commit 1.")
        .unwrap();
    a.flush(&dup).unwrap();
    let vv1 = a.doc_version_vector(&id_a).unwrap().unwrap();
    let delta_1 = a.export_doc_updates(&id_a, &[]).unwrap().unwrap();

    // Commit 2 (delta_2 depends on vv1).
    a.document(&dup)
        .unwrap()
        .set_block_text_at(0, "Alpha commit 2.")
        .unwrap();
    a.flush(&dup).unwrap();
    let delta_2 = a.export_doc_updates(&id_a, &vv1).unwrap().unwrap();

    // Sync manifest only to B so B knows about id_a colliding on notes/dup.md.
    let manifest_bytes = a
        .export_manifest_updates(&b.manifest_version_vector().unwrap())
        .unwrap();
    let manifest_report = b.apply_remote_manifest_updates(&manifest_bytes).unwrap();
    assert!(manifest_report.missing_docs.contains(&id_a));
    assert!(manifest_report.conflicts.is_empty());

    // Deliver delta_2 out of order (without delta_1).
    let ooo_report = b.apply_remote_doc_updates(&id_a, &delta_2).unwrap();
    assert!(ooo_report.deferred_pending_docs.contains(&id_a));
    assert!(ooo_report.conflicts.is_empty());

    let summary_before = b.manifest_entries().unwrap();
    let entry_a = summary_before
        .docs
        .iter()
        .find(|d| d.doc_id == id_a)
        .unwrap();
    assert!(entry_a.has_pending_updates);

    // No conflict file should exist on disk yet.
    let notes_files_before: Vec<_> = std::fs::read_dir(dir_b.path().join("notes"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(notes_files_before, vec!["dup.md"]);

    // Now deliver missing delta_1: pending clears and collision resolves cleanly.
    let resolved_report = b.apply_remote_doc_updates(&id_a, &delta_1).unwrap();
    assert!(resolved_report.deferred_pending_docs.is_empty());
    assert_eq!(resolved_report.conflicts.len(), 1);

    let summary_after = b.manifest_entries().unwrap();
    let entry_a_after = summary_after
        .docs
        .iter()
        .find(|d| d.doc_id == id_a)
        .unwrap();
    assert!(!entry_a_after.has_pending_updates);

    let loser_id = id_a.clone().max(id_b.clone());
    let id8: String = loser_id.as_str().chars().take(8).collect();
    let expected_conflict = format!("notes/dup (conflict {id8}).md");
    assert!(dir_b.path().join(&expected_conflict).exists());

    let contents = [
        read_file(&dir_b, "notes/dup.md"),
        read_file(&dir_b, &expected_conflict),
    ];
    assert!(contents.iter().any(|c| c == "Alpha commit 2.\n"));
    assert!(contents.iter().any(|c| c == "Beta divergent.\n"));
}

#[test]
fn path_collisions_deduplicate_identical_and_fork_divergent_including_case_folded() {
    // Subcase A: exact-path byte-identical creates deduplicate with no conflict copy.
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    write_file(&dir_a, "notes/same.md", "---\ntitle: Same\n---\n\nBody.\n");
    write_file(&dir_b, "notes/same.md", "---\ntitle: Same\n---\n\nBody.\n");

    let mut a = DataBackend::open(dir_a.path()).unwrap();
    a.import_project().unwrap();
    let mut b = DataBackend::open(dir_b.path()).unwrap();
    b.import_project().unwrap();

    let id_a = a.doc_id_for(&DocPath::new("notes/same.md")).unwrap().unwrap();
    let id_b = b.doc_id_for(&DocPath::new("notes/same.md")).unwrap().unwrap();
    let winner_id = id_a.clone().min(id_b.clone());
    let loser_id = id_a.max(id_b);

    sync_pair(&mut a, &mut b);

    let files_a: Vec<_> = std::fs::read_dir(dir_a.path().join("notes"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    let files_b: Vec<_> = std::fs::read_dir(dir_b.path().join("notes"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files_a, vec!["same.md"]);
    assert_eq!(files_b, vec!["same.md"]);

    let summary_a = a.manifest_entries().unwrap();
    assert!(!summary_a.docs.iter().find(|d| d.doc_id == winner_id).unwrap().deleted);
    assert!(summary_a.docs.iter().find(|d| d.doc_id == loser_id).unwrap().deleted);
    assert!(a.doctor().unwrap().healthy);
    assert!(b.doctor().unwrap().healthy);

    // Subcase B: case-folded divergent creates fork the larger DocId.
    let dir_c = TempDir::new().unwrap();
    let dir_d = TempDir::new().unwrap();
    write_file(&dir_c, "notes/Note.md", "Upper case version.\n");
    write_file(&dir_d, "notes/note.md", "Lower case version.\n");

    let mut c = DataBackend::open(dir_c.path()).unwrap();
    c.import_project().unwrap();
    let mut d = DataBackend::open(dir_d.path()).unwrap();
    d.import_project().unwrap();

    let id_c = c.doc_id_for(&DocPath::new("notes/Note.md")).unwrap().unwrap();
    let id_d = d.doc_id_for(&DocPath::new("notes/note.md")).unwrap().unwrap();
    let (winner_rel, loser_rel, loser_doc_id, winner_text, loser_text) = if id_c < id_d {
        (
            "notes/Note.md",
            "notes/note.md",
            id_d,
            "Upper case version.\n",
            "Lower case version.\n",
        )
    } else {
        (
            "notes/note.md",
            "notes/Note.md",
            id_c,
            "Lower case version.\n",
            "Upper case version.\n",
        )
    };
    let id8: String = loser_doc_id.as_str().chars().take(8).collect();
    let loser_stem = loser_rel
        .strip_prefix("notes/")
        .unwrap()
        .strip_suffix(".md")
        .unwrap();
    let conflict_rel = format!("notes/{loser_stem} (conflict {id8}).md");

    sync_pair(&mut c, &mut d);

    assert_eq!(read_file(&dir_c, winner_rel), winner_text);
    assert_eq!(read_file(&dir_d, winner_rel), winner_text);
    assert_eq!(read_file(&dir_c, &conflict_rel), loser_text);
    assert_eq!(read_file(&dir_d, &conflict_rel), loser_text);
    assert!(c.doctor().unwrap().healthy);
    assert!(d.doctor().unwrap().healthy);
}

#[test]
fn write_file_under_echo_guard_handles_schema_comments_and_binary_assets() {
    let dir = TempDir::new().unwrap();
    write_file(
        &dir,
        "notes/schema.toml",
        "[properties.title]\ntype = \"string\"\n",
    );
    write_file(&dir, "notes/one.md", "---\ntitle: One\n---\n\nHello.\n");

    let mut backend = DataBackend::open(dir.path()).unwrap();
    backend.import_project().unwrap();

    let observed = Arc::new(Mutex::new(Vec::new()));
    let observed_cb = Arc::clone(&observed);
    backend
        .start_watching_with_debounce(Duration::from_millis(50), move |ev| {
            observed_cb.lock().unwrap().push(ev);
        })
        .unwrap();

    let schema_path = DocPath::new("notes/schema.toml");
    let schema_text = "# Keep this comment\n[properties.title]\ntype = \"string\"\n\n[properties.priority]\ntype = \"number\"\n";
    backend
        .write_file_under_echo_guard(&schema_path, schema_text.as_bytes(), AssetKind::Schema)
        .unwrap();

    // Comment preserved verbatim on disk.
    assert_eq!(read_file(&dir, "notes/schema.toml"), schema_text);

    // Schema reload immediately exposes `priority` in SQLite typed view `type_notes`.
    let cols = backend
        .query_sql("PRAGMA table_info(type_notes)")
        .unwrap();
    assert!(
        cols.iter()
            .any(|row| row["name"].as_str() == Some("priority")),
        "expected `priority` column in type_notes, got {cols:?}"
    );

    // Write a 64 KiB binary PNG asset under echo guard.
    let mut png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png_bytes.resize(64 * 1024, 0x42);
    let expected_hash = blake3::hash(&png_bytes).to_hex().to_string();
    let asset_path = DocPath::new("assets/banner.png");
    backend
        .write_file_under_echo_guard(&asset_path, &png_bytes, AssetKind::Asset)
        .unwrap();

    // Give watcher debounce window time to flush and confirm schema echo was suppressed.
    std::thread::sleep(Duration::from_millis(250));
    backend.stop_watching();
    let watcher_events = observed.lock().unwrap();
    assert!(
        !watcher_events.iter().any(|ev| ev.path == schema_path),
        "expected schema echo to be suppressed, got {watcher_events:?}"
    );

    // Manifest records exact hashes/sizes without embedding binary payloads.
    let summary = backend.manifest_entries().unwrap();
    let schema_asset = summary
        .assets
        .iter()
        .find(|a| a.path == schema_path)
        .unwrap();
    assert_eq!(schema_asset.kind, AssetKind::Schema);
    let png_asset = summary
        .assets
        .iter()
        .find(|a| a.path == asset_path)
        .unwrap();
    assert_eq!(png_asset.kind, AssetKind::Asset);
    assert_eq!(png_asset.blake3, expected_hash);
    assert_eq!(png_asset.size, png_bytes.len() as u64);

    let manifest_snapshot = backend.export_manifest_snapshot().unwrap();
    assert!(
        manifest_snapshot.len() < 4096,
        "manifest snapshot unexpectedly large: {} bytes",
        manifest_snapshot.len()
    );
}

#[test]
fn events_drain_and_callback_report_accurate_origins() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    write_file(&dir_a, "notes/ev.md", "Initial.\n");

    let mut a = DataBackend::open(dir_a.path()).unwrap();
    a.import_project().unwrap();
    let mut b = DataBackend::open(dir_b.path()).unwrap();
    b.import_project().unwrap();
    sync_pair(&mut a, &mut b);
    a.drain_events();
    b.drain_events();

    let cb_events = Arc::new(Mutex::new(Vec::new()));
    let cb_clone = Arc::clone(&cb_events);
    a.set_change_callback(move |ev| {
        cb_clone.lock().unwrap().push(ev.clone());
    });

    let ev_path = DocPath::new("notes/ev.md");
    let renamed_path = DocPath::new("notes/ev2.md");
    let ext_renamed_path = DocPath::new("notes/ev3.md");

    // Local flush
    a.load(&ev_path).unwrap();
    a.document(&ev_path)
        .unwrap()
        .set_property("title", &PropertyValue::String("Ev".into()))
        .unwrap();
    a.flush(&ev_path).unwrap();

    // Local rename
    a.rename(&ev_path, &renamed_path).unwrap();

    // ExternalDisk edit
    a.apply_external_edit(&renamed_path, "---\ntitle: Ev\n---\n\nExternal edit.\n")
        .unwrap();

    // ExternalDisk rename (simulate OS rename on disk first)
    std::fs::rename(
        dir_a.path().join("notes/ev2.md"),
        dir_a.path().join("notes/ev3.md"),
    )
    .unwrap();
    a.apply_external_rename(&renamed_path, &ext_renamed_path)
        .unwrap();

    // RemoteSync doc update from B -> A
    sync_pair(&mut a, &mut b);
    b.load(&ext_renamed_path).unwrap();
    b.document(&ext_renamed_path)
        .unwrap()
        .set_block_text_at(0, "Remote update from B.")
        .unwrap();
    b.flush(&ext_renamed_path).unwrap();
    let (_, _) = sync_one_way(&mut b, &mut a);

    // RemoteSync file write under echo guard
    a.write_file_under_echo_guard(
        &DocPath::new("assets/note.bin"),
        b"bin",
        AssetKind::Asset,
    )
    .unwrap();

    // Local delete
    a.delete(&ext_renamed_path).unwrap();

    let drained = a.drain_events();
    let recorded = cb_events.lock().unwrap().clone();
    assert_eq!(drained, recorded);
    assert!(a.drain_events().is_empty());

    assert!(drained.iter().any(|e| matches!(
        e,
        DataEvent::DocUpdated { path, origin: EventOrigin::Local, .. } if path == &ev_path
    )));
    assert!(drained.iter().any(|e| matches!(
        e,
        DataEvent::DocRenamed { from, to, origin: EventOrigin::Local, .. }
            if from == &ev_path && to == &renamed_path
    )));
    assert!(drained.iter().any(|e| matches!(
        e,
        DataEvent::DocUpdated { path, origin: EventOrigin::ExternalDisk, .. } if path == &renamed_path
    )));
    assert!(drained.iter().any(|e| matches!(
        e,
        DataEvent::DocRenamed { from, to, origin: EventOrigin::ExternalDisk, .. }
            if from == &renamed_path && to == &ext_renamed_path
    )));
    assert!(drained.iter().any(|e| matches!(
        e,
        DataEvent::DocUpdated { path, origin: EventOrigin::RemoteSync, .. } if path == &ext_renamed_path
    )));
    assert!(drained.iter().any(|e| matches!(
        e,
        DataEvent::FileWritten { path, origin: EventOrigin::RemoteSync, .. }
            if path == &DocPath::new("assets/note.bin")
    )));
    assert!(drained.iter().any(|e| matches!(
        e,
        DataEvent::DocDeleted { path, origin: EventOrigin::Local, .. } if path == &ext_renamed_path
    )));

    a.clear_change_callback();
    a.write_file_under_echo_guard(
        &DocPath::new("assets/after.bin"),
        b"after",
        AssetKind::Asset,
    )
    .unwrap();
    assert_eq!(cb_events.lock().unwrap().len(), recorded.len());
}

#[test]
fn remote_schema_reconciliation_reports_missing_and_removes_tombstoned() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    let schema_path = DocPath::new("tasks/schema.toml");
    let schema_v1 = "[properties.title]\ntype = \"string\"\n[properties.priority]\ntype = \"number\"\n";
    let schema_v1_hash = blake3::hash(schema_v1.as_bytes()).to_hex().to_string();

    write_file(&dir_a, "tasks/schema.toml", schema_v1);
    write_file(&dir_a, "tasks/one.md", "---\ntitle: One\npriority: 1\n---\n\nTask.\n");

    let mut a = DataBackend::open(dir_a.path()).unwrap();
    a.import_project().unwrap();
    let mut b = DataBackend::open(dir_b.path()).unwrap();
    b.import_project().unwrap();
    b.drain_events();

    // Sync manifest only from A -> B: B should report missing_schemas with exact hash.
    let manifest_delta = a
        .export_manifest_updates(&b.manifest_version_vector().unwrap())
        .unwrap();
    let report = b.apply_remote_manifest_updates(&manifest_delta).unwrap();
    assert_eq!(
        report.missing_schemas,
        vec![(schema_path.clone(), schema_v1_hash.clone())]
    );
    assert!(report.deleted_schemas.is_empty());

    // Writing the schema bytes under echo guard clears missing_schemas and creates type_tasks view.
    b.write_file_under_echo_guard(&schema_path, schema_v1.as_bytes(), AssetKind::Schema)
        .unwrap();
    let cols = b.query_sql("PRAGMA table_info(type_tasks)").unwrap();
    assert!(cols.iter().any(|r| r["name"].as_str() == Some("priority")));
    let noop_report = b.apply_remote_manifest_updates(&[]).unwrap();
    assert!(noop_report.missing_schemas.is_empty());

    // A deletes tasks/schema.toml and reloads -> tombstones schema in manifest.
    std::fs::remove_file(dir_a.path().join("tasks/schema.toml")).unwrap();
    a.reload_schemas().unwrap();

    // Watch B to verify remote schema delete does not bounce back as an ExternalDisk watcher event.
    let watched = Arc::new(Mutex::new(Vec::new()));
    let watched_cb = Arc::clone(&watched);
    b.start_watching_with_debounce(Duration::from_millis(50), move |ev| {
        watched_cb.lock().unwrap().push(ev);
    })
    .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    b.drain_events();

    let delete_delta = a
        .export_manifest_updates(&b.manifest_version_vector().unwrap())
        .unwrap();
    let delete_report = b.apply_remote_manifest_updates(&delete_delta).unwrap();
    assert_eq!(delete_report.deleted_schemas, vec![schema_path.clone()]);
    assert!(!dir_b.path().join("tasks/schema.toml").exists());

    // View type_tasks must be dropped after schema reload.
    let views = b
        .query_sql("SELECT name FROM sqlite_master WHERE type = 'view' AND name = 'type_tasks'")
        .unwrap();
    assert!(views.is_empty(), "expected type_tasks view to be dropped, got {views:?}");

    // Event emitted with EventOrigin::RemoteSync.
    let events = b.drain_events();
    assert!(events.contains(&DataEvent::SchemaReloaded {
        origin: EventOrigin::RemoteSync,
    }));

    std::thread::sleep(Duration::from_millis(250));
    b.stop_watching();
    let watcher_events = watched.lock().unwrap();
    assert!(
        !watcher_events.iter().any(|ev| ev.path == schema_path),
        "expected remote schema deletion echo to be suppressed, got {watcher_events:?}"
    );
}

#[test]
fn remote_schema_tombstone_preserves_unrecorded_local_schema_edit() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    let schema_v1 = "[properties.title]\ntype = \"string\"\n";
    let schema_local = "[properties.title]\ntype = \"string\"\n# local edit\n";

    write_file(&dir_a, "notes/schema.toml", schema_v1);
    let mut a = DataBackend::open(dir_a.path()).unwrap();
    a.import_project().unwrap();
    let mut b = DataBackend::open(dir_b.path()).unwrap();
    b.import_project().unwrap();

    let m1 = a
        .export_manifest_updates(&b.manifest_version_vector().unwrap())
        .unwrap();
    b.apply_remote_manifest_updates(&m1).unwrap();
    b.write_file_under_echo_guard(
        &DocPath::new("notes/schema.toml"),
        schema_v1.as_bytes(),
        AssetKind::Schema,
    )
    .unwrap();

    // Local disk edit on B (not yet recorded in manifest) has a different blake3 hash.
    write_file(&dir_b, "notes/schema.toml", schema_local);

    // A tombstones v1.
    std::fs::remove_file(dir_a.path().join("notes/schema.toml")).unwrap();
    a.reload_schemas().unwrap();
    let m2 = a
        .export_manifest_updates(&b.manifest_version_vector().unwrap())
        .unwrap();
    let report = b.apply_remote_manifest_updates(&m2).unwrap();
    assert!(report.deleted_schemas.is_empty());
    assert_eq!(read_file(&dir_b, "notes/schema.toml"), schema_local);
}

#[test]
fn remote_delete_and_rename_suppress_watcher_echoes() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    write_file(&dir_a, "notes/move_me.md", "Stable body for rename echo test.\n");
    write_file(&dir_a, "notes/delete_me.md", "Body for delete echo test.\n");

    let mut a = DataBackend::open(dir_a.path()).unwrap();
    a.import_project().unwrap();
    let mut b = DataBackend::open(dir_b.path()).unwrap();
    b.import_project().unwrap();
    sync_pair(&mut a, &mut b);

    let watched = Arc::new(Mutex::new(Vec::new()));
    let watched_cb = Arc::clone(&watched);
    b.start_watching_with_debounce(Duration::from_millis(50), move |ev| {
        watched_cb.lock().unwrap().push(ev);
    })
    .unwrap();
    std::thread::sleep(Duration::from_millis(250));

    let move_from = DocPath::new("notes/move_me.md");
    let move_to = DocPath::new("notes/moved_here.md");
    let del_path = DocPath::new("notes/delete_me.md");

    a.rename(&move_from, &move_to).unwrap();
    a.delete(&del_path).unwrap();

    sync_pair(&mut a, &mut b);
    assert!(!dir_b.path().join("notes/move_me.md").exists());
    assert!(dir_b.path().join("notes/moved_here.md").exists());
    assert!(!dir_b.path().join("notes/delete_me.md").exists());

    std::thread::sleep(Duration::from_millis(300));
    b.stop_watching();

    let events = watched.lock().unwrap();
    assert!(
        events.is_empty(),
        "expected remote rename/delete watcher echoes to be suppressed, got {events:?}"
    );
}

#[test]
fn project_slug_persists_in_project_toml_across_folder_rename() {
    let sandbox = TempDir::new().unwrap();
    let original = sandbox.path().join("My Notes Vault");
    let renamed = sandbox.path().join("renamed-vault");
    std::fs::create_dir_all(&original).unwrap();

    let layout = hirn_data::ProjectLayout::new(&original);
    assert_eq!(layout.project_slug().unwrap(), None);
    assert_eq!(layout.project_toml(), original.join(".hirn/project.toml"));

    hirn_data::api::init_project(&original, Some("notes")).unwrap();
    assert!(layout.project_toml().exists());
    assert_eq!(layout.project_slug().unwrap().as_deref(), Some("my-notes-vault"));

    // Rename folder on disk; stored slug must remain unchanged.
    std::fs::rename(&original, &renamed).unwrap();
    let renamed_layout = hirn_data::ProjectLayout::new(&renamed);
    assert_eq!(
        renamed_layout.project_slug().unwrap().as_deref(),
        Some("my-notes-vault")
    );
    assert_eq!(
        renamed_layout.ensure_project_slug().unwrap(),
        "my-notes-vault"
    );
    hirn_data::api::init_project(&renamed, None).unwrap();
    let backend = DataBackend::open(&renamed).unwrap();
    assert_eq!(backend.project_slug().unwrap().as_deref(), Some("my-notes-vault"));
    assert_eq!(backend.ensure_project_slug().unwrap(), "my-notes-vault");
}

#[test]
fn stable_peer_id_keeps_single_peer_entry_across_reopens_and_tombstones() {
    let dir = TempDir::new().unwrap();
    let doc = DocPath::new("notes/peer.md");
    write_file(&dir, "notes/peer.md", "Revision 0.\n");

    let fixed_peer = 0x1234_5678_9abc_def0u64;
    let doc_id;
    {
        let mut backend = DataBackend::open_with_peer_id(dir.path(), Some(fixed_peer)).unwrap();
        assert_eq!(backend.peer_id(), Some(fixed_peer));
        backend.load(&doc).unwrap();
        doc_id = backend.doc_id_for(&doc).unwrap().unwrap();
        backend
            .document(&doc)
            .unwrap()
            .set_block_text_at(0, "Revision 1.")
            .unwrap();
        backend.close(&doc).unwrap();
    }
    {
        let mut backend = DataBackend::open_with_peer_id(dir.path(), Some(fixed_peer)).unwrap();
        backend.load(&doc).unwrap();
        backend
            .document(&doc)
            .unwrap()
            .set_block_text_at(0, "Revision 2.")
            .unwrap();
        backend.close(&doc).unwrap();
    }
    {
        let mut backend = DataBackend::open_with_peer_id(dir.path(), Some(fixed_peer)).unwrap();
        backend.load(&doc).unwrap();
        backend
            .document(&doc)
            .unwrap()
            .set_property("status", &PropertyValue::String("done".into()))
            .unwrap();
        backend.close(&doc).unwrap();
        backend.delete(&doc).unwrap();

        let doc_vv_bytes = backend.doc_version_vector(&doc_id).unwrap().unwrap();
        let doc_vv = loro::VersionVector::decode(&doc_vv_bytes).unwrap();
        assert_eq!(doc_vv.len(), 1, "expected 1 peer in doc VV, got {doc_vv:?}");
        assert!(doc_vv.contains_key(&fixed_peer));

        let manifest_vv_bytes = backend.manifest_version_vector().unwrap();
        let manifest_vv = loro::VersionVector::decode(&manifest_vv_bytes).unwrap();
        assert_eq!(
            manifest_vv.len(),
            1,
            "expected 1 peer in manifest VV, got {manifest_vv:?}"
        );
        assert!(manifest_vv.contains_key(&fixed_peer));

        // Ensure tombstone map has exactly one key equal to fixed_peer.
        let snap = backend.export_manifest_snapshot().unwrap();
        let ldoc = loro::LoroDoc::new();
        ldoc.import(&snap).unwrap();
        let deep = serde_json::to_value(ldoc.get_deep_value()).unwrap();
        let tombstones = deep["docs"][doc_id.as_str()]["tombstones"]
            .as_object()
            .unwrap();
        assert_eq!(tombstones.len(), 1);
        assert!(tombstones.contains_key(&fixed_peer.to_string()));
    }
}

#[test]
fn multi_listener_fan_out_and_legacy_callback_coexist() {
    let dir = TempDir::new().unwrap();
    write_file(&dir, "notes/fan.md", "Hello.\n");
    let mut backend = DataBackend::open(dir.path()).unwrap();
    let doc = DocPath::new("notes/fan.md");
    backend.load(&doc).unwrap();

    let l1 = Arc::new(Mutex::new(Vec::new()));
    let l1_cb = Arc::clone(&l1);
    let id1 = backend.add_change_listener(move |ev| {
        l1_cb.lock().unwrap().push(ev.clone());
    });

    let l2 = Arc::new(Mutex::new(Vec::new()));
    let l2_cb = Arc::clone(&l2);
    let _id2 = backend.add_change_listener(move |ev| {
        l2_cb.lock().unwrap().push(ev.clone());
    });

    let legacy = Arc::new(Mutex::new(Vec::new()));
    let legacy_cb = Arc::clone(&legacy);
    backend.set_change_callback(move |ev| {
        legacy_cb.lock().unwrap().push(ev.clone());
    });

    backend.apply_external_edit(&doc, "Edit 1.\n").unwrap();
    assert_eq!(l1.lock().unwrap().len(), 1);
    assert_eq!(l2.lock().unwrap().len(), 1);
    assert_eq!(legacy.lock().unwrap().len(), 1);

    // Clearing legacy callback must not remove l1 or l2.
    backend.clear_change_callback();
    backend.apply_external_edit(&doc, "Edit 2.\n").unwrap();
    assert_eq!(l1.lock().unwrap().len(), 2);
    assert_eq!(l2.lock().unwrap().len(), 2);
    assert_eq!(legacy.lock().unwrap().len(), 1);

    // Removing l1 leaves only l2 active.
    assert!(backend.remove_change_listener(id1));
    assert!(!backend.remove_change_listener(id1));
    backend.apply_external_edit(&doc, "Edit 3.\n").unwrap();
    assert_eq!(l1.lock().unwrap().len(), 2);
    assert_eq!(l2.lock().unwrap().len(), 3);
}

#[test]
fn manifest_reconcile_does_not_overwrite_undebounced_local_edit_or_frontmatter_order() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    // Unsorted frontmatter (`title` before `status`) imported byte-preservingly.
    let initial = "---\ntitle: Alpha\nstatus: open\n---\n\nInitial body.\n";
    let local_edit = "---\ntitle: Alpha\nstatus: open\n---\n\nEdited live on Device A.\n";
    write_file(&dir_a, "notes/alpha.md", initial);

    let mut a = DataBackend::open(dir_a.path()).unwrap();
    a.import_project().unwrap();
    let mut b = DataBackend::open(dir_b.path()).unwrap();
    b.import_project().unwrap();
    sync_pair(&mut a, &mut b);
    a.drain_events();

    // Un-debounced external disk edit on A before watcher invokes apply_external_edit.
    write_file(&dir_a, "notes/alpha.md", local_edit);

    // Meanwhile B adds a completely unrelated document and sends its manifest delta to A.
    write_file(&dir_b, "notes/beta.md", "From B.\n");
    b.import_project().unwrap();
    let manifest_delta = b
        .export_manifest_updates(&a.manifest_version_vector().unwrap())
        .unwrap();
    let report = a.apply_remote_manifest_updates(&manifest_delta).unwrap();

    // A's untouched alpha.md must remain byte-for-byte intact (no revert, no key reordering).
    assert_eq!(read_file(&dir_a, "notes/alpha.md"), local_edit);
    let alpha = DocPath::new("notes/alpha.md");
    assert!(
        !report.updated_docs.contains(&alpha),
        "untouched alpha.md should not appear in updated_docs: {report:?}"
    );
    let events = a.drain_events();
    assert!(
        !events.iter().any(|e| matches!(
            e,
            DataEvent::DocUpdated { path, .. } if path == &alpha
        )),
        "untouched alpha.md should not emit DocUpdated: {events:?}"
    );
}

#[test]
fn empty_exports_return_zero_bytes_not_loro_header() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    write_file(&dir_a, "notes/one.md", "Hello world.\n");

    let mut a = DataBackend::open(dir_a.path()).unwrap();
    a.import_project().unwrap();
    let mut b = DataBackend::open(dir_b.path()).unwrap();
    b.import_project().unwrap();
    sync_pair(&mut a, &mut b);

    let b_mvv = b.manifest_version_vector().unwrap();
    assert!(
        a.export_manifest_updates(&b_mvv).unwrap().is_empty(),
        "already-synced manifest export must be 0 bytes"
    );
    let doc_id = a.doc_id_for(&DocPath::new("notes/one.md")).unwrap().unwrap();
    let b_vv = b.doc_version_vector(&doc_id).unwrap().unwrap();
    assert_eq!(
        a.export_doc_updates(&doc_id, &b_vv).unwrap(),
        Some(Vec::new()),
        "already-synced doc export must be 0 bytes"
    );
    assert!(hirn_data::version_vector_includes(&b_mvv, &a.manifest_version_vector().unwrap()));
    assert!(hirn_data::version_vector_includes(&b_vv, &a.doc_version_vector(&doc_id).unwrap().unwrap()));
}

#[test]
fn sync_scale_1000_docs_single_edit_is_o1() {
    use std::time::Instant;

    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    for i in 0..1000 {
        write_file(
            &dir_a,
            &format!("notes/note-{i:04}.md"),
            &format!("---\ntitle: Note {i}\n---\n\nBody for note {i}.\n"),
        );
    }

    let t0 = Instant::now();
    {
        let mut a = DataBackend::open(dir_a.path()).unwrap();
        a.import_project().unwrap();
        a.checkpoint_crdt().unwrap();
        a.checkpoint_index().unwrap();
    }
    eprintln!("import_project(1000) took {:?}", t0.elapsed());

    // Clone the 1,000-doc project directory to B while A is closed (avoids Grafeo lock on Windows).
    fn copy_dir_all(src: &std::path::Path, dst: &std::path::Path) {
        std::fs::create_dir_all(dst).unwrap();
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let ty = entry.file_type().unwrap();
            let dest = dst.join(entry.file_name());
            if ty.is_dir() {
                copy_dir_all(&entry.path(), &dest);
            } else {
                std::fs::copy(entry.path(), dest).unwrap();
            }
        }
    }
    let t1 = Instant::now();
    copy_dir_all(dir_a.path(), dir_b.path());
    let mut a = DataBackend::open(dir_a.path()).unwrap();
    let mut b = DataBackend::open(dir_b.path()).unwrap();
    eprintln!("copy+open(1000) took {:?}", t1.elapsed());

    let vec_start = Instant::now();
    let (_, vectors) = b.project_sync_vectors().unwrap();
    let vec_elapsed = vec_start.elapsed();
    eprintln!("project_sync_vectors(1000) took {:?}", vec_elapsed);
    assert_eq!(vectors.len(), 1000);
    assert!(
        vec_elapsed < Duration::from_millis(500),
        "project_sync_vectors() for 1000 docs took {vec_elapsed:?} (expected < 500ms)"
    );

    let target = DocPath::new("notes/note-0500.md");
    let doc_id = a.doc_id_for(&target).unwrap().unwrap();
    let before_vv = b.doc_version_vector(&doc_id).unwrap().unwrap();
    a.apply_external_edit(
        &target,
        "---\ntitle: Note 500\n---\n\nUpdated body for note 500.\n",
    )
    .unwrap();
    let delta = a.export_doc_updates(&doc_id, &before_vv).unwrap().unwrap();
    assert!(!delta.is_empty());

    let apply_start = Instant::now();
    let report = b.apply_remote_doc_updates(&doc_id, &delta).unwrap();
    let apply_elapsed = apply_start.elapsed();
    eprintln!("apply_remote_doc_updates(1 in 1000) took {:?}", apply_elapsed);
    assert_eq!(report.updated_docs, vec![target]);
    assert!(read_file(&dir_b, "notes/note-0500.md").contains("Updated body for note 500."));
    assert!(
        apply_elapsed < Duration::from_millis(500),
        "single-doc apply_remote_doc_updates() in 1000-doc project took {apply_elapsed:?} (expected < 500ms)"
    );
}
