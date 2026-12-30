//! Startup reconciliation for offline disk changes made while no host was running.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::backend::{DataBackend, snapshots_agree};
use crate::error::{Error, Result};
use crate::sync_hooks::{DataEvent, EventOrigin};
use crate::tier1::schema::schema_fingerprint_from_dirs;
use crate::tier2::{LoroDocument, is_markdown_deleted};
use crate::tier3::sqlite::{FileFingerprint, metadata_mtime_size};
use crate::types::{DocId, DocPath, DocumentSnapshot, is_ignored_dir};

/// Classic "racy-git" safety window: files modified within this many nanoseconds
/// of `now` are content-hashed even when `(mtime_ns, size)` match the index.
const RACY_MTIME_WINDOW_NS: i64 = 2_000_000_000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskReconcileReport {
    pub added: Vec<DocPath>,
    pub updated: Vec<DocPath>,
    pub renamed: Vec<(DocPath, DocPath)>,
    pub deleted: Vec<DocPath>,
    pub touched_only: usize,
    pub schema_reloaded: bool,
    pub skipped: Vec<(String, String)>,
}

impl DiskReconcileReport {
    pub fn has_changes(&self) -> bool {
        !self.added.is_empty()
            || !self.updated.is_empty()
            || !self.renamed.is_empty()
            || !self.deleted.is_empty()
            || self.schema_reloaded
            || !self.skipped.is_empty()
    }
}

struct WalkResult {
    live_paths: HashSet<String>,
    candidates_to_check: Vec<(DocPath, i64, i64)>,
    new_files: Vec<(DocPath, i64, i64)>,
    schema_dirs: Vec<String>,
}

fn is_markdown_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() >= 3 && bytes[bytes.len() - 3..].eq_ignore_ascii_case(b".md")
}

fn walk_disk_state(
    root: &std::path::Path,
    marked: &HashMap<String, FileFingerprint>,
    now_ns: i64,
) -> Result<WalkResult> {
    let mut live_paths = HashSet::with_capacity(marked.len());
    let mut candidates_to_check = Vec::new();
    let mut new_files = Vec::new();
    let mut schema_dirs = Vec::new();

    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel_dir)) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|e| Error::io(&dir, e))? {
            let entry = entry.map_err(|e| Error::io(&dir, e))?;
            let os_name = entry.file_name();
            let name = os_name.to_string_lossy();
            if is_ignored_dir(&name) {
                continue;
            }
            let ft = entry.file_type().map_err(|e| Error::io(&dir, e))?;
            if ft.is_dir() {
                let child_rel = if rel_dir.is_empty() {
                    name.into_owned()
                } else {
                    format!("{rel_dir}/{name}")
                };
                stack.push((entry.path(), child_rel));
                continue;
            }

            let is_md = is_markdown_name(&name);
            let is_schema = !rel_dir.is_empty() && name == "schema.toml";
            if !is_md && !is_schema && !ft.is_symlink() {
                continue;
            }

            // On Windows, `DirEntry::metadata()` reuses `WIN32_FIND_DATA` with no extra syscall.
            let metadata = if ft.is_symlink() {
                std::fs::metadata(entry.path()).map_err(|e| Error::io(entry.path(), e))?
            } else {
                entry.metadata().map_err(|e| Error::io(&dir, e))?
            };
            if metadata.is_dir() {
                let child_rel = if rel_dir.is_empty() {
                    name.into_owned()
                } else {
                    format!("{rel_dir}/{name}")
                };
                stack.push((entry.path(), child_rel));
                continue;
            }
            if !metadata.is_file() {
                continue;
            }
            if is_schema {
                schema_dirs.push(rel_dir.clone());
                continue;
            }
            if !is_md {
                continue;
            }

            let rel = if rel_dir.is_empty() {
                name.into_owned()
            } else {
                format!("{rel_dir}/{name}")
            };
            let (mtime_ns, size) = metadata_mtime_size(&metadata);
            if let Some(expected) = marked.get(&rel) {
                if mtime_ns == expected.mtime_ns
                    && size == expected.size
                    && now_ns.saturating_sub(mtime_ns) >= RACY_MTIME_WINDOW_NS
                {
                    live_paths.insert(rel);
                    continue;
                }
                let doc = DocPath::from(rel.clone());
                live_paths.insert(rel);
                candidates_to_check.push((doc, mtime_ns, size));
            } else {
                let doc = DocPath::from(rel.clone());
                live_paths.insert(rel);
                new_files.push((doc, mtime_ns, size));
            }
        }
    }

    schema_dirs.sort();
    candidates_to_check.sort_by(|a, b| a.0.cmp(&b.0));
    new_files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(WalkResult {
        live_paths,
        candidates_to_check,
        new_files,
        schema_dirs,
    })
}

fn parse_bytes(bytes: &[u8]) -> Result<DocumentSnapshot> {
    let source = std::str::from_utf8(bytes).map_err(|e| Error::Invalid(e.to_string()))?;
    crate::tier1::parse_document(source)
}

impl DataBackend {
    /// Detect and ingest offline disk edits, creates, deletes, renames, and
    /// `schema.toml` changes into Loro and derived indices before sync connects.
    pub fn reconcile_disk_drift(&mut self) -> Result<DiskReconcileReport> {
        let mut report = DiskReconcileReport::default();

        // 1. Load stored fingerprints in one query.
        let marked = self.index.file_fingerprints()?;
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
            .unwrap_or(0);

        // 2. Single-pass walk using cached DirEntry metadata and racy-mtime window.
        let WalkResult {
            live_paths,
            candidates_to_check,
            mut new_files,
            schema_dirs,
        } = walk_disk_state(&self.root, &marked, now_ns)?;

        // Reload schemas before deriving any edited/new notes so typed views and
        // folder type resolution reflect offline `schema.toml` changes immediately.
        let schema_hash = schema_fingerprint_from_dirs(&self.root, &schema_dirs)?;
        if self.index.meta("schema_hash")?.as_deref() != Some(schema_hash.as_str()) {
            self.reload_schemas_with_origin(EventOrigin::ExternalDisk)?;
            report.schema_reloaded = true;
        }

        // 3. Missing files: tracked keys in `marked` absent from disk (never touch
        // unmaterialized remote manifest entries that aren't in `marked`).
        let mut missing_files: Vec<DocPath> = marked
            .keys()
            .filter(|tracked| !live_paths.contains(tracked.as_str()))
            .map(|tracked| DocPath::from(tracked.as_str()))
            .collect();
        missing_files.sort();

        if candidates_to_check.is_empty() && new_files.is_empty() && missing_files.is_empty() {
            return Ok(report);
        }

        let mut manifest_live_ids: Option<HashMap<DocPath, DocId>> = None;
        let mut touch_only: Vec<(DocPath, FileFingerprint)> = Vec::new();
        let mut new_registrations: Vec<(DocId, DocPath)> = Vec::new();

        // 4. Content-check tracked candidates via BLAKE3.
        for (doc, mtime_ns, size) in candidates_to_check {
            let expected = &marked[doc.as_str()];
            let fs_path = doc.to_fs_path(&self.root);
            let bytes = match std::fs::read(&fs_path) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    missing_files.push(doc);
                    continue;
                }
                Err(e) => {
                    report.skipped.push((doc.to_string(), e.to_string()));
                    continue;
                }
            };
            let hash = blake3::hash(&bytes).to_hex().to_string();
            if hash == expected.hash {
                if mtime_ns != expected.mtime_ns || size != expected.size {
                    touch_only.push((doc, FileFingerprint { mtime_ns, size, hash }));
                    report.touched_only += 1;
                }
                continue;
            }

            let parsed = match parse_bytes(&bytes) {
                Ok(p) => p,
                Err(err) => {
                    report.skipped.push((doc.to_string(), err.to_string()));
                    continue;
                }
            };

            let live_ids = match &mut manifest_live_ids {
                Some(map) => map,
                slot @ None => slot.insert(self.load_live_manifest_ids()?),
            };
            let fp = FileFingerprint { mtime_ns, size, hash };

            let doc_id = match live_ids.get(&doc).cloned() {
                Some(existing_id) => {
                    let loaded = self.store.load(&existing_id)?;
                    let snapshot = if loaded.raw().len_ops() > 0 {
                        let current = loaded.snapshot()?;
                        if snapshots_agree(&current, &parsed) {
                            touch_only.push((doc, fp));
                            report.touched_only += 1;
                            continue;
                        }
                        crate::tier2::writeback::apply_external_snapshot(&loaded, &parsed)?;
                        self.store.save(&existing_id, &loaded)?;
                        loaded.snapshot()?
                    } else {
                        let genesis = LoroDocument::from_snapshot_with_peer_id(
                            &parsed,
                            self.store.peer_id(),
                        )?;
                        if self.store.create_snapshot_if_absent(&existing_id, &genesis)? {
                            parsed
                        } else {
                            let raced = self.store.load(&existing_id)?;
                            let current = raced.snapshot()?;
                            if !snapshots_agree(&current, &parsed) {
                                crate::tier2::writeback::apply_external_snapshot(&raced, &parsed)?;
                                self.store.save(&existing_id, &raced)?;
                            }
                            raced.snapshot()?
                        }
                    };
                    let type_name = self.resolve_type(&doc, &snapshot);
                    self.derive_with_fingerprint(&doc, type_name.as_ref(), &snapshot, Some(&fp))?;
                    existing_id
                }
                None => {
                    let new_id = DocId::generate();
                    let genesis =
                        LoroDocument::from_snapshot_with_peer_id(&parsed, self.store.peer_id())?;
                    self.store.create_snapshot_if_absent(&new_id, &genesis)?;
                    let type_name = self.resolve_type(&doc, &parsed);
                    self.derive_with_fingerprint(&doc, type_name.as_ref(), &parsed, Some(&fp))?;
                    live_ids.insert(doc.clone(), new_id.clone());
                    new_registrations.push((new_id.clone(), doc.clone()));
                    new_id
                }
            };

            self.materialized_paths.insert(doc_id.clone(), doc.clone());
            self.release(&doc);
            self.emit_event(DataEvent::DocUpdated {
                path: doc.clone(),
                doc_id,
                origin: EventOrigin::ExternalDisk,
            });
            report.updated.push(doc);
        }

        missing_files.sort();
        missing_files.dedup();

        // 5. Free rename detection: pair unique BLAKE3 matches across missing & new files.
        let mut new_file_data: HashMap<DocPath, (Vec<u8>, FileFingerprint)> = HashMap::new();
        if !missing_files.is_empty() && !new_files.is_empty() {
            let mut missing_by_hash: HashMap<&str, Option<&DocPath>> = HashMap::new();
            for doc in &missing_files {
                let hash = marked[doc.as_str()].hash.as_str();
                missing_by_hash
                    .entry(hash)
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(doc));
            }

            let mut new_by_hash: HashMap<String, Option<DocPath>> = HashMap::new();
            let mut readable_new = Vec::with_capacity(new_files.len());
            for (doc, mtime_ns, size) in new_files {
                let fs_path = doc.to_fs_path(&self.root);
                let bytes = match std::fs::read(&fs_path) {
                    Ok(b) => b,
                    Err(e) => {
                        report.skipped.push((doc.to_string(), e.to_string()));
                        continue;
                    }
                };
                let hash = blake3::hash(&bytes).to_hex().to_string();
                new_by_hash
                    .entry(hash.clone())
                    .and_modify(|slot| *slot = None)
                    .or_insert_with(|| Some(doc.clone()));
                new_file_data.insert(
                    doc.clone(),
                    (
                        bytes,
                        FileFingerprint {
                            mtime_ns,
                            size,
                            hash,
                        },
                    ),
                );
                readable_new.push((doc, mtime_ns, size));
            }
            new_files = readable_new;

            let mut pairs: Vec<(DocPath, DocPath)> = Vec::new();
            for old_doc in &missing_files {
                let hash = marked[old_doc.as_str()].hash.as_str();
                if matches!(missing_by_hash.get(hash), Some(Some(_)))
                    && let Some(Some(new_doc)) = new_by_hash.get(hash)
                {
                    pairs.push((old_doc.clone(), new_doc.clone()));
                }
            }

            let mut matched_old = HashSet::new();
            let mut matched_new = HashSet::new();
            for (old_doc, new_doc) in pairs {
                match self.apply_external_rename(&old_doc, &new_doc) {
                    Ok(()) => {
                        self.release(&new_doc);
                        matched_old.insert(old_doc.clone());
                        matched_new.insert(new_doc.clone());
                        report.renamed.push((old_doc, new_doc));
                    }
                    Err(err) => {
                        report.skipped.push((new_doc.to_string(), err.to_string()));
                    }
                }
            }
            if !matched_old.is_empty() {
                missing_files.retain(|d| !matched_old.contains(d));
                new_files.retain(|(d, _, _)| !matched_new.contains(d));
                manifest_live_ids = None;
            }
        }

        // 6. Batch-import remaining new files with a single manifest write.
        if !new_files.is_empty() {
            let live_ids = match &mut manifest_live_ids {
                Some(map) => map,
                slot @ None => slot.insert(self.load_live_manifest_ids()?),
            };
            let mut newly_added_events = Vec::new();
            for (doc, mtime_ns, size) in new_files {
                if live_ids.contains_key(&doc) {
                    match self.load(&doc) {
                        Ok(_) => {
                            self.release(&doc);
                            report.added.push(doc);
                        }
                        Err(err) => report.skipped.push((doc.to_string(), err.to_string())),
                    }
                    continue;
                }

                let (bytes, fp) = match new_file_data.remove(&doc) {
                    Some(data) => data,
                    None => {
                        let fs_path = doc.to_fs_path(&self.root);
                        let bytes = match std::fs::read(&fs_path) {
                            Ok(b) => b,
                            Err(e) => {
                                report.skipped.push((doc.to_string(), e.to_string()));
                                continue;
                            }
                        };
                        let hash = blake3::hash(&bytes).to_hex().to_string();
                        (
                            bytes,
                            FileFingerprint {
                                mtime_ns,
                                size,
                                hash,
                            },
                        )
                    }
                };

                let parsed = match parse_bytes(&bytes) {
                    Ok(p) => p,
                    Err(err) => {
                        report.skipped.push((doc.to_string(), err.to_string()));
                        continue;
                    }
                };

                let new_id = DocId::generate();
                let genesis =
                    LoroDocument::from_snapshot_with_peer_id(&parsed, self.store.peer_id())?;
                self.store.create_snapshot_if_absent(&new_id, &genesis)?;
                let type_name = self.resolve_type(&doc, &parsed);
                self.derive_with_fingerprint(&doc, type_name.as_ref(), &parsed, Some(&fp))?;
                self.materialized_paths.insert(new_id.clone(), doc.clone());
                new_registrations.push((new_id.clone(), doc.clone()));
                newly_added_events.push((doc.clone(), new_id));
                report.added.push(doc);
            }

            if !new_registrations.is_empty() {
                let pending = std::mem::take(&mut new_registrations);
                self.update_manifest(|manifest| {
                    for (id, path) in &pending {
                        manifest.register_markdown(id, path)?;
                    }
                    Ok(())
                })?;
            }
            for (path, doc_id) in newly_added_events {
                self.emit_event(DataEvent::DocUpdated {
                    path,
                    doc_id,
                    origin: EventOrigin::ExternalDisk,
                });
            }
        } else if !new_registrations.is_empty() {
            self.update_manifest(|manifest| {
                for (id, path) in &new_registrations {
                    manifest.register_markdown(id, path)?;
                }
                Ok(())
            })?;
        }

        // 7. Batch-tombstone remaining missing files in a single manifest write.
        if !missing_files.is_empty() {
            let to_tombstone: Vec<(DocId, loro::VersionVector, DocPath)> = {
                self.ensure_manifest_row()?;
                let manifest = self.load_manifest()?;
                let states = self.store.all_doc_states()?;
                let mut live_by_path: HashMap<DocPath, (DocId, loro::VersionVector)> =
                    HashMap::new();
                for entry in manifest.markdown_entries() {
                    let vv = states
                        .get(&entry.doc_id)
                        .map(|s| s.version_vector.clone())
                        .unwrap_or_default();
                    if !is_markdown_deleted(&entry, &vv) {
                        live_by_path
                            .entry(entry.path)
                            .or_insert((entry.doc_id, vv));
                    }
                }
                missing_files
                    .iter()
                    .filter_map(|doc| {
                        live_by_path
                            .remove(doc)
                            .map(|(doc_id, vv)| (doc_id, vv, doc.clone()))
                    })
                    .collect()
            };

            if !to_tombstone.is_empty() {
                self.update_manifest(|manifest| {
                    for (doc_id, vv, _) in &to_tombstone {
                        manifest.tombstone_markdown(doc_id, vv)?;
                    }
                    Ok(())
                })?;
            }

            for doc in &missing_files {
                self.release(doc);
                self.index.delete_document(doc)?;
                self.with_graph_optional(|graph| graph.delete_document(doc))?;
            }
            for (doc_id, _, doc) in to_tombstone {
                self.materialized_paths.remove(&doc_id);
                self.emit_event(DataEvent::DocDeleted {
                    path: doc.clone(),
                    doc_id,
                    origin: EventOrigin::ExternalDisk,
                });
                report.deleted.push(doc);
            }
        }

        // 8. Flush touch-only fingerprint updates in one SQLite write transaction.
        if !touch_only.is_empty() {
            self.index.update_file_fingerprints(&touch_only)?;
        }

        Ok(report)
    }

    fn load_live_manifest_ids(&self) -> Result<HashMap<DocPath, DocId>> {
        self.ensure_manifest_row()?;
        let manifest = self.load_manifest()?;
        let states = self.store.all_doc_states()?;
        let mut live = HashMap::new();
        for entry in manifest.markdown_entries() {
            let vv = states.get(&entry.doc_id).map(|s| &s.version_vector);
            let deleted = match vv {
                Some(vv) => is_markdown_deleted(&entry, vv),
                None => is_markdown_deleted(&entry, &loro::VersionVector::default()),
            };
            if !deleted {
                live.entry(entry.path).or_insert(entry.doc_id);
            }
        }
        Ok(live)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::time::{Duration, Instant, SystemTime};

    use super::DiskReconcileReport;
    use crate::backend::DataBackend;
    use crate::sync_hooks::{DataEvent, EventOrigin};
    use crate::tier2::is_markdown_deleted;
    use crate::types::DocPath;

    fn backdate(path: &std::path::Path, age: Duration) {
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    fn backdate_all_md(root: &std::path::Path, age: Duration) {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().to_string();
                if crate::types::is_ignored_dir(&name) {
                    continue;
                }
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if name.ends_with(".md") {
                    backdate(&path, age);
                }
            }
        }
    }

    #[test]
    fn reconciles_edit_create_delete_rename_touch_schema_and_bad_markdown() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(
            notes.join("schema.toml"),
            "required = [\"title\"]\n[properties.title]\ntype = \"string\"\n",
        )
        .unwrap();
        std::fs::write(
            notes.join("edit.md"),
            "---\ntitle: EditMe\n---\n\nOriginal body.\n",
        )
        .unwrap();
        std::fs::write(
            notes.join("rename-src.md"),
            "---\ntitle: MoveMe\n---\n\nUnique movable content 12345.\n",
        )
        .unwrap();
        std::fs::write(
            notes.join("delete.md"),
            "---\ntitle: DeleteMe\n---\n\nGoing away.\n",
        )
        .unwrap();
        std::fs::write(
            notes.join("touch.md"),
            "---\ntitle: TouchMe\n---\n\nUntouched content.\n",
        )
        .unwrap();

        let mut backend = DataBackend::open(dir.path()).unwrap();
        backend.import_project().unwrap();

        let edit_doc = DocPath::new("notes/edit.md");
        let rename_src = DocPath::new("notes/rename-src.md");
        let rename_dst = DocPath::new("notes/rename-dst.md");
        let delete_doc = DocPath::new("notes/delete.md");
        let touch_doc = DocPath::new("notes/touch.md");
        let added_doc = DocPath::new("notes/new.md");

        let rename_id = backend.doc_id_for(&rename_src).unwrap().unwrap();
        let delete_id = backend.doc_id_for(&delete_doc).unwrap().unwrap();
        let touch_id = backend.doc_id_for(&touch_doc).unwrap().unwrap();
        let touch_vv_before = backend.doc_version_vector(&touch_id).unwrap().unwrap();
        drop(backend);

        // 1. Offline edit
        std::fs::write(
            notes.join("edit.md"),
            "---\ntitle: EditMe\nstatus: done\n---\n\nEdited offline.\n",
        )
        .unwrap();
        // 2. Offline create
        std::fs::write(
            notes.join("new.md"),
            "---\ntitle: BrandNew\n---\n\nFreshly created offline.\n",
        )
        .unwrap();
        // 3. Offline rename (identical bytes)
        std::fs::rename(notes.join("rename-src.md"), notes.join("rename-dst.md")).unwrap();
        // 4. Offline delete
        std::fs::remove_file(notes.join("delete.md")).unwrap();
        // 5. Timestamp-only touch (different mtime, identical content)
        backdate(&notes.join("touch.md"), Duration::from_secs(30));
        // 6. Schema edit
        std::fs::write(
            notes.join("schema.toml"),
            "required = [\"title\"]\n[properties.title]\ntype = \"string\"\n[properties.status]\ntype = \"string\"\n",
        )
        .unwrap();
        // 7. Malformed non-UTF-8 Markdown file (skipped cleanly, never aborts)
        std::fs::write(notes.join("bad.md"), [0xff, 0xfe, 0x80, 0x00]).unwrap();

        let mut backend = DataBackend::open(dir.path()).unwrap();
        let report = backend.reconcile_disk_drift().unwrap();

        assert_eq!(report.added, vec![added_doc.clone()]);
        assert_eq!(report.updated, vec![edit_doc.clone()]);
        assert_eq!(report.renamed, vec![(rename_src.clone(), rename_dst.clone())]);
        assert_eq!(report.deleted, vec![delete_doc.clone()]);
        assert_eq!(report.touched_only, 1);
        assert!(report.schema_reloaded);
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].0, "notes/bad.md");

        // DocId preserved across rename!
        assert_eq!(backend.doc_id_for(&rename_dst).unwrap(), Some(rename_id));
        assert_eq!(backend.doc_id_for(&rename_src).unwrap(), None);

        // Deleted doc is tombstoned in manifest.
        let delete_entry = backend
            .load_manifest()
            .unwrap()
            .markdown_entry(&delete_id)
            .unwrap();
        let delete_vv = backend.store.version_vector(&delete_id).unwrap().unwrap();
        assert!(is_markdown_deleted(&delete_entry, &delete_vv));

        // Touched doc has identical Loro VV and zero-byte export_doc_updates!
        assert_eq!(
            backend.doc_version_vector(&touch_id).unwrap().unwrap(),
            touch_vv_before
        );
        assert_eq!(
            backend
                .export_doc_updates(&touch_id, &touch_vv_before)
                .unwrap(),
            Some(Vec::new())
        );

        // Index reflects updated property via reloaded schema view.
        let rows = backend
            .query_sql("SELECT doc_path, status FROM type_notes WHERE doc_path = 'notes/edit.md'")
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["status"], "done");

        // Added doc indexed and searchable.
        let hits = backend.query_full_text("Freshly", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].handle.doc_path, added_doc);

        // All reconciled events carry EventOrigin::ExternalDisk.
        let events = backend.drain_events();
        assert!(events.iter().any(|e| matches!(
            e,
            DataEvent::DocRenamed { from, to, origin: EventOrigin::ExternalDisk, .. }
                if from == &rename_src && to == &rename_dst
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            DataEvent::DocDeleted { path, origin: EventOrigin::ExternalDisk, .. }
                if path == &delete_doc
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            DataEvent::SchemaReloaded { origin: EventOrigin::ExternalDisk }
        )));

        // Second immediate reconcile without changes sees only bad.md skipped.
        let second = backend.reconcile_disk_drift().unwrap();
        assert!(second.added.is_empty());
        assert!(second.updated.is_empty());
        assert!(second.renamed.is_empty());
        assert!(second.deleted.is_empty());
        assert!(!second.schema_reloaded);
        assert_eq!(second.touched_only, 0);
        assert_eq!(second.skipped.len(), 1);
    }

    #[test]
    fn rapid_same_tick_same_length_edit_is_caught() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let file = notes.join("same-len.md");
        std::fs::write(&file, "---\ntitle: AAAA\n---\n\nHello 1111.\n").unwrap();

        let mut backend = DataBackend::open(dir.path()).unwrap();
        backend.import_project().unwrap();
        let doc = DocPath::new("notes/same-len.md");
        let original_mtime = std::fs::metadata(&file).unwrap().modified().unwrap();

        // Rewrite with exact same byte length and preserve exact mtime (simulating coarse tick).
        std::fs::write(&file, "---\ntitle: BBBB\n---\n\nHello 2222.\n").unwrap();
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(original_mtime)
            .unwrap();

        let report = backend.reconcile_disk_drift().unwrap();
        assert_eq!(report.updated, vec![doc.clone()]);
        assert_eq!(report.touched_only, 0);
        let snap = backend.load(&doc).unwrap().snapshot;
        assert_eq!(snap.string_property("title").as_deref(), Some("BBBB"));
        assert_eq!(snap.blocks[0].text, "Hello 2222.");
    }

    #[test]
    fn ambiguous_duplicate_hashes_do_not_pair_as_rename() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let dup_content = "---\ntitle: Dup\n---\n\nIdentical body.\n";
        std::fs::write(notes.join("a.md"), dup_content).unwrap();
        std::fs::write(notes.join("b.md"), dup_content).unwrap();

        let mut backend = DataBackend::open(dir.path()).unwrap();
        backend.import_project().unwrap();

        std::fs::remove_file(notes.join("a.md")).unwrap();
        std::fs::remove_file(notes.join("b.md")).unwrap();
        std::fs::write(notes.join("c.md"), dup_content).unwrap();

        let report = backend.reconcile_disk_drift().unwrap();
        assert!(report.renamed.is_empty());
        assert_eq!(report.added, vec![DocPath::new("notes/c.md")]);
        assert_eq!(
            report.deleted,
            vec![DocPath::new("notes/a.md"), DocPath::new("notes/b.md")]
        );
    }

    #[test]
    fn unmaterialized_remote_manifest_entry_is_not_tombstoned() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("local.md"), "---\ntitle: Local\n---\n\nHere.\n").unwrap();

        let mut backend = DataBackend::open(dir.path()).unwrap();
        backend.import_project().unwrap();

        // Register a remote doc in the manifest without writing it to disk or `document_files`.
        let remote_id = crate::types::DocId::generate();
        let remote_path = DocPath::new("notes/remote-only.md");
        backend
            .update_manifest(|m| m.register_markdown(&remote_id, &remote_path))
            .unwrap();

        let report = backend.reconcile_disk_drift().unwrap();
        assert!(report.deleted.is_empty());
        let entry = backend
            .load_manifest()
            .unwrap()
            .markdown_entry(&remote_id)
            .unwrap();
        assert!(entry.tombstones.is_empty());
    }

    #[test]
    fn scale_1000_notes_fast_path_and_zero_churn_on_untouched_docs() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(
            notes.join("schema.toml"),
            "required = [\"title\"]\n[properties.title]\ntype = \"string\"\n",
        )
        .unwrap();
        for i in 0..1000 {
            std::fs::write(
                notes.join(format!("note-{i:04}.md")),
                format!("---\ntitle: Note {i}\n---\n\nBody paragraph for note {i}.\n"),
            )
            .unwrap();
        }
        // Backdate before import so `document_files` records the old mtime_ns (> 5s ago).
        backdate_all_md(&notes, Duration::from_secs(10));

        let mut backend = DataBackend::open(dir.path()).unwrap();
        backend.import_project().unwrap();

        // Record (doc_id, vv) for the 997 docs that will stay untouched.
        let mut untouched: Vec<(crate::types::DocId, Vec<u8>)> = Vec::with_capacity(997);
        for i in 0..1000 {
            if matches!(i, 0..=2) {
                continue;
            }
            let doc = DocPath::new(format!("notes/note-{i:04}.md"));
            let id = backend.doc_id_for(&doc).unwrap().unwrap();
            let vv = backend.doc_version_vector(&id).unwrap().unwrap();
            untouched.push((id, vv));
        }
        let rename_id = backend
            .doc_id_for(&DocPath::new("notes/note-0001.md"))
            .unwrap()
            .unwrap();
        drop(backend);

        // Clean restart benchmark (all 1,000 hit stat-only fast path).
        let mut backend = DataBackend::open(dir.path()).unwrap();
        let clean_start = Instant::now();
        let clean: DiskReconcileReport = backend.reconcile_disk_drift().unwrap();
        let clean_elapsed = clean_start.elapsed();
        assert!(!clean.has_changes());
        assert_eq!(clean.touched_only, 0);
        drop(backend);

        // Offline mutations: edit 0, rename 1, delete 2, create 1000.
        std::fs::write(
            notes.join("note-0000.md"),
            "---\ntitle: Note 0 Edited\n---\n\nUpdated body.\n",
        )
        .unwrap();
        std::fs::rename(notes.join("note-0001.md"), notes.join("note-0001-renamed.md")).unwrap();
        std::fs::remove_file(notes.join("note-0002.md")).unwrap();
        std::fs::write(
            notes.join("note-1000.md"),
            "---\ntitle: Note 1000\n---\n\nBrand new note.\n",
        )
        .unwrap();

        let mut backend = DataBackend::open(dir.path()).unwrap();
        let dirty_start = Instant::now();
        let report = backend.reconcile_disk_drift().unwrap();
        let dirty_elapsed = dirty_start.elapsed();

        eprintln!(
            "scale_1000_notes: clean={clean_elapsed:?}, dirty(1 edit,1 create,1 rename,1 delete)={dirty_elapsed:?}"
        );

        assert_eq!(report.added, vec![DocPath::new("notes/note-1000.md")]);
        assert_eq!(report.updated, vec![DocPath::new("notes/note-0000.md")]);
        assert_eq!(
            report.renamed,
            vec![(
                DocPath::new("notes/note-0001.md"),
                DocPath::new("notes/note-0001-renamed.md"),
            )]
        );
        assert_eq!(report.deleted, vec![DocPath::new("notes/note-0002.md")]);
        assert_eq!(report.touched_only, 0);
        assert!(!report.schema_reloaded);
        assert!(report.skipped.is_empty());

        assert_eq!(
            backend
                .doc_id_for(&DocPath::new("notes/note-0001-renamed.md"))
                .unwrap(),
            Some(rename_id)
        );

        for (id, vv_before) in untouched {
            assert_eq!(
                backend.doc_version_vector(&id).unwrap().unwrap(),
                vv_before
            );
            assert_eq!(
                backend.export_doc_updates(&id, &vv_before).unwrap(),
                Some(Vec::new())
            );
        }
    }
}
