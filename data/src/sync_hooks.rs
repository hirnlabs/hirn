//! Synchronous change events and transport-agnostic CRDT sync hooks for [`DataBackend`].
//!
//! No networking, async runtimes, or cryptography live here. Sync boundaries pass
//! opaque [`DocId`]s and Loro-encoded `Vec<u8>` / `&[u8]` version vectors and updates.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::backend::DataBackend;
use crate::error::{Error, Result};
use crate::tier1::render::render_document;
use crate::tier2::{
    AssetKind, LoroDocument, MarkdownEntry, conflict_copy_path, is_asset_deleted,
    is_markdown_deleted,
};
use crate::types::{DocId, DocPath, is_ignored_dir};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventOrigin {
    Local,
    ExternalDisk,
    RemoteSync,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataEvent {
    DocUpdated {
        path: DocPath,
        doc_id: DocId,
        origin: EventOrigin,
    },
    DocRenamed {
        from: DocPath,
        to: DocPath,
        doc_id: DocId,
        origin: EventOrigin,
    },
    DocDeleted {
        path: DocPath,
        doc_id: DocId,
        origin: EventOrigin,
    },
    ConflictCreated {
        canonical: DocPath,
        conflict: DocPath,
        doc_id: DocId,
    },
    FileWritten {
        path: DocPath,
        blake3: String,
        origin: EventOrigin,
    },
    SchemaReloaded {
        origin: EventOrigin,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteApplyReport {
    pub updated_docs: Vec<DocPath>,
    pub renamed_docs: Vec<(DocPath, DocPath)>,
    pub deleted_docs: Vec<DocPath>,
    pub conflicts: Vec<(DocPath, DocPath)>,
    /// Live manifest docs that have no local CRDT snapshot yet.
    pub missing_docs: Vec<DocId>,
    /// Docs with `pending_updates` whose collision resolution or deletion is deferred.
    pub deferred_pending_docs: Vec<DocId>,
    /// Live manifest schema entries (`AssetKind::Schema`) missing or hash-mismatched on disk.
    pub missing_schemas: Vec<(DocPath, String)>,
    /// Tombstoned schema files removed from disk during reconciliation.
    pub deleted_schemas: Vec<DocPath>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestDocSummary {
    pub doc_id: DocId,
    pub path: DocPath,
    pub deleted: bool,
    pub has_local_state: bool,
    pub has_pending_updates: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestAssetSummary {
    pub path: DocPath,
    pub kind: AssetKind,
    pub blake3: String,
    pub size: u64,
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestSummary {
    pub docs: Vec<ManifestDocSummary>,
    pub assets: Vec<ManifestAssetSummary>,
}

/// `(manifest_version_vector, [(doc_id, doc_version_vector), ...])`.
pub type ProjectSyncVectors = (Vec<u8>, Vec<(String, Vec<u8>)>);

/// Returns `true` when `superset` includes every op in `subset` (false on decode error).
pub fn version_vector_includes(superset: &[u8], subset: &[u8]) -> bool {
    let (Ok(sup), Ok(sub)) = (decode_vv(superset), decode_vv(subset)) else {
        return false;
    };
    sup.includes_vv(&sub)
}

fn decode_vv(bytes: &[u8]) -> Result<loro::VersionVector> {
    if bytes.is_empty() {
        return Ok(loro::VersionVector::default());
    }
    Ok(loro::VersionVector::decode(bytes)?)
}

fn push_unique(target: &mut Vec<DocId>, id: DocId) {
    if !target.contains(&id) {
        target.push(id);
    }
}

fn validate_asset_target(root: &Path, rel_path: &DocPath) -> Result<std::path::PathBuf> {
    if rel_path.as_str().is_empty() {
        return Err(Error::Invalid("asset path cannot be empty".into()));
    }
    for component in rel_path.parent_dir().split('/').filter(|s| !s.is_empty()) {
        if is_ignored_dir(component) {
            return Err(Error::Invalid(format!(
                "asset path `{}` is inside an ignored directory",
                rel_path.as_str()
            )));
        }
    }
    let fs_path = rel_path.to_fs_path(root);
    let canonical_root = std::fs::canonicalize(root).map_err(|e| Error::io(root, e))?;

    // Check the deepest existing ancestor so symlinks cannot escape `root`
    // even when parent directories do not exist yet.
    let mut ancestor = fs_path.as_path();
    while !ancestor.exists() {
        let Some(parent) = ancestor.parent() else {
            break;
        };
        ancestor = parent;
    }
    if ancestor.exists() {
        let canonical_ancestor =
            std::fs::canonicalize(ancestor).map_err(|e| Error::io(ancestor, e))?;
        if !canonical_ancestor.starts_with(&canonical_root) {
            return Err(Error::Invalid(format!(
                "path `{}` escapes the project root",
                rel_path.as_str()
            )));
        }
    }
    Ok(fs_path)
}

fn next_unique_conflict_path(
    base_path: &DocPath,
    doc_id: &DocId,
    occupied_lower: &HashSet<String>,
) -> DocPath {
    let candidate = conflict_copy_path(base_path, doc_id);
    if !occupied_lower.contains(&candidate.as_str().to_ascii_lowercase()) {
        return candidate;
    }
    let id8: String = doc_id.as_str().chars().take(8).collect();
    let raw = base_path.as_str();
    let (dir, file) = match raw.rfind('/') {
        Some(idx) => (&raw[..idx], &raw[idx + 1..]),
        None => ("", raw),
    };
    let (stem, ext) = match file.rfind('.') {
        Some(dot) if dot > 0 => (&file[..dot], &file[dot..]),
        _ => (file, ""),
    };
    for suffix in 2.. {
        let name = format!("{stem} (conflict {id8}-{suffix}){ext}");
        let path = if dir.is_empty() {
            DocPath::new(name)
        } else {
            DocPath::new(format!("{dir}/{name}"))
        };
        if !occupied_lower.contains(&path.as_str().to_ascii_lowercase()) {
            return path;
        }
    }
    candidate
}

impl DataBackend {
    // ── Events ──────────────────────────────────────────────────────────

    pub fn drain_events(&mut self) -> Vec<DataEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn add_change_listener(
        &mut self,
        cb: impl Fn(&DataEvent) + Send + Sync + 'static,
    ) -> u64 {
        let id = self.next_listener_id;
        self.next_listener_id += 1;
        self.change_listeners.push((id, std::sync::Arc::new(cb)));
        id
    }

    pub fn remove_change_listener(&mut self, id: u64) -> bool {
        let before = self.change_listeners.len();
        self.change_listeners.retain(|(existing, _)| *existing != id);
        if self.legacy_callback_id == Some(id) {
            self.legacy_callback_id = None;
        }
        self.change_listeners.len() < before
    }

    pub fn set_change_callback(&mut self, cb: impl Fn(&DataEvent) + Send + Sync + 'static) {
        self.clear_change_callback();
        let id = self.add_change_listener(cb);
        self.legacy_callback_id = Some(id);
    }

    pub fn clear_change_callback(&mut self) {
        if let Some(id) = self.legacy_callback_id.take() {
            self.remove_change_listener(id);
        }
    }

    // ── Manifest sync hooks ─────────────────────────────────────────────

    pub fn manifest_version_vector(&self) -> Result<Vec<u8>> {
        Ok(self
            .store
            .version_vector(&DocId::manifest())?
            .map(|vv| vv.encode())
            .unwrap_or_default())
    }

    pub fn export_manifest_snapshot(&self) -> Result<Vec<u8>> {
        self.load_manifest()?.document().export_snapshot()
    }

    pub fn export_manifest_updates(&self, peer_vv: &[u8]) -> Result<Vec<u8>> {
        let vv = decode_vv(peer_vv)?;
        let Some(local_vv) = self.store.version_vector(&DocId::manifest())? else {
            return Ok(Vec::new());
        };
        if vv.includes_vv(&local_vv) {
            return Ok(Vec::new());
        }
        self.load_manifest()?.document().export_updates(&vv)
    }

    pub fn manifest_entries(&self) -> Result<ManifestSummary> {
        let manifest = self.load_manifest()?;
        let states = self.store.all_doc_states()?;
        let mut docs = Vec::new();
        for entry in manifest.markdown_entries() {
            let state = states.get(&entry.doc_id);
            let has_local_state = state.is_some();
            let has_pending_updates = state.is_some_and(|s| s.has_pending);
            let doc_vv = state
                .map(|s| s.version_vector.clone())
                .unwrap_or_default();
            docs.push(ManifestDocSummary {
                doc_id: entry.doc_id.clone(),
                path: entry.path.clone(),
                deleted: is_markdown_deleted(&entry, &doc_vv),
                has_local_state,
                has_pending_updates,
            });
        }
        let assets = manifest
            .asset_entries()
            .into_iter()
            .map(|entry| ManifestAssetSummary {
                deleted: is_asset_deleted(&entry),
                path: entry.path,
                kind: entry.kind,
                blake3: entry.blake3,
                size: entry.size,
            })
            .collect();
        Ok(ManifestSummary { docs, assets })
    }

    /// Snapshot the manifest version vector and all document version vectors using a single bulk query.
    pub fn project_sync_vectors(&self) -> Result<ProjectSyncVectors> {
        let manifest_vv = self.manifest_version_vector()?;
        let manifest = self.load_manifest()?;
        let states = self.store.all_doc_states()?;
        let open_by_id: HashMap<&DocId, &LoroDocument> = self
            .open_ids
            .iter()
            .filter_map(|(path, id)| self.open.get(path).map(|doc| (id, doc)))
            .collect();

        let mut doc_vectors = Vec::new();
        for entry in manifest.markdown_entries() {
            let state = states.get(&entry.doc_id);
            let open_doc = open_by_id.get(&entry.doc_id).copied();
            match (open_doc, state) {
                (Some(doc), Some(st)) => {
                    let mut vv = st.version_vector.clone();
                    vv.merge(&doc.version_vector());
                    doc_vectors.push((entry.doc_id.as_str().to_string(), vv.encode()));
                }
                (Some(doc), None) => {
                    doc_vectors.push((
                        entry.doc_id.as_str().to_string(),
                        doc.version_vector().encode(),
                    ));
                }
                (None, Some(st)) => {
                    doc_vectors.push((
                        entry.doc_id.as_str().to_string(),
                        st.version_vector.encode(),
                    ));
                }
                (None, None) => {
                    if !is_markdown_deleted(&entry, &loro::VersionVector::default()) {
                        doc_vectors.push((entry.doc_id.as_str().to_string(), Vec::new()));
                    }
                }
            }
        }
        Ok((manifest_vv, doc_vectors))
    }

    pub fn apply_remote_manifest_updates(&mut self, bytes: &[u8]) -> Result<RemoteApplyReport> {
        if !bytes.is_empty() {
            self.ensure_manifest_row()?;
            let manifest = self.load_manifest()?;
            let before_vv = manifest.version_vector();
            let before_pending = manifest.document().export_pending_updates()?;
            manifest.document().apply_updates(bytes)?;
            let after_vv = manifest.version_vector();
            let after_pending = manifest.document().export_pending_updates()?;
            if after_vv != before_vv || after_pending != before_pending {
                self.store.save(&DocId::manifest(), manifest.document())?;
            }
        }
        self.reconcile_remote_state(None)
    }

    // ── Per-doc CRDT sync hooks ─────────────────────────────────────────

    pub fn doc_id_for(&self, path: &DocPath) -> Result<Option<DocId>> {
        self.resolve_doc_id(path)
    }

    pub fn doc_version_vector(&self, doc_id: &DocId) -> Result<Option<Vec<u8>>> {
        let open_path = self.open_path_for(doc_id);
        let store_vv = self.store.version_vector(doc_id)?;
        match (open_path.as_ref().and_then(|p| self.open.get(p)), store_vv) {
            (Some(doc), Some(mut vv)) => {
                vv.merge(&doc.version_vector());
                Ok(Some(vv.encode()))
            }
            (Some(doc), None) => Ok(Some(doc.version_vector().encode())),
            (None, Some(vv)) => Ok(Some(vv.encode())),
            (None, None) => Ok(None),
        }
    }

    pub fn export_doc_snapshot(&self, doc_id: &DocId) -> Result<Option<Vec<u8>>> {
        let Some(merged) = self.merged_doc_if_present(doc_id)? else {
            return Ok(None);
        };
        Ok(Some(merged.export_snapshot()?))
    }

    pub fn export_doc_updates(&self, doc_id: &DocId, peer_vv: &[u8]) -> Result<Option<Vec<u8>>> {
        let vv = decode_vv(peer_vv)?;
        let Some(local_vv) = self.doc_version_vector_raw(doc_id)? else {
            return Ok(None);
        };
        if vv.includes_vv(&local_vv) {
            return Ok(Some(Vec::new()));
        }
        let Some(merged) = self.merged_doc_if_present(doc_id)? else {
            return Ok(None);
        };
        Ok(Some(merged.export_updates(&vv)?))
    }

    fn doc_version_vector_raw(&self, doc_id: &DocId) -> Result<Option<loro::VersionVector>> {
        let open_path = self.open_path_for(doc_id);
        let store_vv = self.store.version_vector(doc_id)?;
        match (open_path.as_ref().and_then(|p| self.open.get(p)), store_vv) {
            (Some(doc), Some(mut vv)) => {
                vv.merge(&doc.version_vector());
                Ok(Some(vv))
            }
            (Some(doc), None) => Ok(Some(doc.version_vector())),
            (None, Some(vv)) => Ok(Some(vv)),
            (None, None) => Ok(None),
        }
    }

    pub fn apply_remote_doc_updates(
        &mut self,
        doc_id: &DocId,
        bytes: &[u8],
    ) -> Result<RemoteApplyReport> {
        let open_path = self.open_path_for(doc_id);
        if let Some(ref path) = open_path
            && let Some(open_doc) = self.open.get(path)
        {
            self.store.save(doc_id, open_doc)?;
        }

        let mut applied_change = false;
        if !bytes.is_empty() {
            let existed = self.store.has_state(doc_id)?;
            let document = if existed {
                self.store.load(doc_id)?
            } else {
                LoroDocument::new_with_peer_id(self.store.peer_id())
            };
            let before_vv = document.version_vector();
            let before_pending = document.export_pending_updates()?;
            document.apply_updates(bytes)?;
            let after_vv = document.version_vector();
            let after_pending = document.export_pending_updates()?;
            if !existed || after_vv != before_vv || after_pending != before_pending {
                self.store.save(doc_id, &document)?;
                applied_change = true;
            }
        }

        if !applied_change {
            return Ok(RemoteApplyReport::default());
        }
        self.reconcile_single_doc(doc_id)
    }

    // ── Non-Markdown / asset & schema.toml bridge ───────────────────────

    pub fn write_file_under_echo_guard(
        &mut self,
        rel_path: &DocPath,
        bytes: &[u8],
        kind: AssetKind,
    ) -> Result<()> {
        let fs_path = validate_asset_target(&self.root, rel_path)?;
        self.echo.expect(rel_path, bytes);
        if let Err(err) = crate::tier2::writeback::write_atomic(&fs_path, bytes) {
            self.echo.clear(rel_path);
            return Err(err);
        }
        let blake3 = blake3::hash(bytes).to_hex().to_string();
        let size = bytes.len() as u64;
        self.update_manifest(|manifest| manifest.upsert_asset(rel_path, kind, &blake3, size))?;
        self.emit_event(DataEvent::FileWritten {
            path: rel_path.clone(),
            blake3,
            origin: EventOrigin::RemoteSync,
        });
        let file_name = rel_path
            .as_str()
            .rsplit('/')
            .next()
            .unwrap_or(rel_path.as_str());
        if kind == AssetKind::Schema || file_name.eq_ignore_ascii_case("schema.toml") {
            self.reload_schemas_with_origin(EventOrigin::RemoteSync)?;
        }
        Ok(())
    }

    // ── Internal helpers ────────────────────────────────────────────────

    fn open_path_for(&self, doc_id: &DocId) -> Option<DocPath> {
        self.open_ids
            .iter()
            .find_map(|(path, id)| (id == doc_id).then(|| path.clone()))
    }

    fn merged_doc_if_present(&self, doc_id: &DocId) -> Result<Option<LoroDocument>> {
        let open_path = self.open_path_for(doc_id);
        let open_doc = open_path.as_ref().and_then(|p| self.open.get(p));
        let has_store = self.store.has_state(doc_id)?;
        match (open_doc, has_store) {
            (None, false) => Ok(None),
            (None, true) => Ok(Some(self.store.load(doc_id)?)),
            (Some(doc), false) => {
                let snap = doc.export_snapshot()?;
                Ok(Some(LoroDocument::import_with_peer_id(
                    &snap,
                    self.store.peer_id(),
                )?))
            }
            (Some(doc), true) => {
                let merged = self.store.load(doc_id)?;
                let merged_vv = merged.version_vector();
                if !merged_vv.includes_vv(&doc.version_vector()) {
                    let updates = doc.export_updates(&merged_vv)?;
                    if !updates.is_empty() {
                        merged.apply_updates(&updates)?;
                    }
                }
                Ok(Some(merged))
            }
        }
    }

    fn reconcile_single_doc(&mut self, doc_id: &DocId) -> Result<RemoteApplyReport> {
        let manifest = self.load_manifest()?;
        let entries = manifest.markdown_entries();
        let Some(target) = entries.iter().find(|e| &e.doc_id == doc_id) else {
            return Ok(RemoteApplyReport::default());
        };
        let target_lower = target.path.as_str().to_ascii_lowercase();
        let has_collision = entries
            .iter()
            .any(|e| &e.doc_id != doc_id && e.path.as_str().to_ascii_lowercase() == target_lower);
        let has_pending = self.store.has_pending_updates(doc_id)?;
        let is_renamed = self
            .materialized_paths
            .get(doc_id)
            .is_some_and(|known| known != &target.path);

        if !target.tombstones.is_empty() || has_pending || has_collision || is_renamed {
            return self.reconcile_remote_state(Some(doc_id));
        }

        let mut report = RemoteApplyReport::default();
        let document = self.store.load(doc_id)?;
        if document.raw().len_ops() == 0 {
            return Ok(report);
        }
        let snapshot = document.snapshot()?;
        let fs_path = target.path.to_fs_path(&self.root);
        let existing_source = std::fs::read_to_string(&fs_path).ok();
        let contents = crate::tier2::writeback::prepare_document(
            existing_source.as_deref(),
            &snapshot,
            &[],
        )?;
        let should_write = existing_source.as_deref() != Some(contents.as_str());
        if should_write {
            self.echo.expect(&target.path, contents.as_bytes());
            if let Err(err) = crate::tier2::writeback::write_atomic(&fs_path, contents.as_bytes()) {
                self.echo.clear(&target.path);
                return Err(err);
            }
        }
        self.materialized_paths
            .insert(doc_id.clone(), target.path.clone());
        if let Some(open_path) = self.open_path_for(doc_id)
            && open_path == target.path
        {
            self.open.insert(target.path.clone(), document);
            if should_write {
                self.projected.insert(target.path.clone(), contents);
            }
        }
        let type_name = self.resolve_type(&target.path, &snapshot);
        self.derive(&target.path, type_name.as_ref(), &snapshot)?;
        report.updated_docs.push(target.path.clone());
        self.emit_event(DataEvent::DocUpdated {
            path: target.path.clone(),
            doc_id: doc_id.clone(),
            origin: EventOrigin::RemoteSync,
        });
        Ok(report)
    }

    fn reconcile_remote_state(&mut self, touched_doc_id: Option<&DocId>) -> Result<RemoteApplyReport> {
        let mut report = RemoteApplyReport::default();
        let manifest = self.load_manifest()?;
        let entries = manifest.markdown_entries();
        let doc_states = self.store.all_doc_states()?;

        struct EntryMeta {
            entry: MarkdownEntry,
            has_state: bool,
            has_pending: bool,
            deleted: bool,
        }

        let mut metas: Vec<EntryMeta> = Vec::with_capacity(entries.len());
        for entry in entries {
            let state = doc_states.get(&entry.doc_id);
            let has_state = state.is_some();
            let has_pending = state.is_some_and(|s| s.has_pending);
            let doc_vv = state
                .map(|s| &s.version_vector);
            let deleted = match doc_vv {
                Some(vv) => is_markdown_deleted(&entry, vv),
                None => is_markdown_deleted(&entry, &loro::VersionVector::default()),
            };
            metas.push(EntryMeta {
                entry,
                has_state,
                has_pending,
                deleted,
            });
        }

        // Track paths occupied by non-tombstoned (or pending-deferred) entries.
        let mut live_exact_paths: HashSet<DocPath> = HashSet::new();
        let mut live_lower_paths: HashSet<String> = HashSet::new();
        for meta in &metas {
            if !meta.deleted || meta.has_pending {
                live_exact_paths.insert(meta.entry.path.clone());
                live_lower_paths.insert(meta.entry.path.as_str().to_ascii_lowercase());
            }
        }

        // Case A: Tombstoned entries.
        for meta in &metas {
            if !meta.deleted {
                continue;
            }
            if meta.has_pending {
                push_unique(&mut report.deferred_pending_docs, meta.entry.doc_id.clone());
                continue;
            }
            let known_path = self
                .materialized_paths
                .get(&meta.entry.doc_id)
                .cloned()
                .or_else(|| self.open_path_for(&meta.entry.doc_id))
                .or_else(|| {
                    let lower = meta.entry.path.as_str().to_ascii_lowercase();
                    (!live_lower_paths.contains(&lower)
                        && meta.entry.path.to_fs_path(&self.root).exists())
                    .then(|| meta.entry.path.clone())
                });

            self.materialized_paths.remove(&meta.entry.doc_id);

            let Some(path) = known_path else {
                continue;
            };
            let lower = path.as_str().to_ascii_lowercase();
            let occupied_by_live = live_lower_paths.contains(&lower);
            if let Some(open_path) = self.open_path_for(&meta.entry.doc_id) {
                self.release(&open_path);
            }
            let mut deleted_something = false;
            if !occupied_by_live {
                let fs_path = path.to_fs_path(&self.root);
                if fs_path.exists() {
                    self.echo.expect_remove(&path);
                    if let Err(err) = std::fs::remove_file(&fs_path) {
                        self.echo.clear_remove(&path);
                        return Err(Error::io(&fs_path, err));
                    }
                    deleted_something = true;
                }
            }
            if !live_exact_paths.contains(&path) {
                if self.index.has_document(&path)? {
                    deleted_something = true;
                }
                self.index.delete_document(&path)?;
                self.with_graph_optional(|graph| graph.delete_document(&path))?;
            }
            if deleted_something {
                report.deleted_docs.push(path.clone());
                self.emit_event(DataEvent::DocDeleted {
                    path,
                    doc_id: meta.entry.doc_id.clone(),
                    origin: EventOrigin::RemoteSync,
                });
            }
        }

        // Case B: Live entries & case-folded path collisions.
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (idx, meta) in metas.iter().enumerate() {
            if !meta.deleted || meta.has_pending {
                groups
                    .entry(meta.entry.path.as_str().to_ascii_lowercase())
                    .or_default()
                    .push(idx);
            }
        }

        let mut deferred_groups: HashSet<String> = HashSet::new();
        let mut deduped_ids: HashSet<DocId> = HashSet::new();
        let mut manifest_changed = false;
        let mut newly_conflicted_ids: HashSet<DocId> = HashSet::new();

        for (lower_key, indices) in &groups {
            if indices.len() <= 1 {
                continue;
            }
            let mut blocked = false;
            for &idx in indices {
                let meta = &metas[idx];
                if !meta.has_state {
                    push_unique(&mut report.missing_docs, meta.entry.doc_id.clone());
                    blocked = true;
                } else if meta.has_pending {
                    push_unique(&mut report.deferred_pending_docs, meta.entry.doc_id.clone());
                    blocked = true;
                }
            }
            if blocked {
                deferred_groups.insert(lower_key.clone());
                continue;
            }

            // `metas` is already sorted ascending by `doc_id`, so index 0 is the winner.
            let winner_idx = indices[0];
            let winner_id = metas[winner_idx].entry.doc_id.clone();
            let winner_path = metas[winner_idx].entry.path.clone();
            let winner_doc = self.store.load(&winner_id)?;
            let winner_snap = winner_doc.snapshot()?;
            let winner_rendered = render_document(&winner_snap, &[])?;

            for &loser_idx in &indices[1..] {
                let loser_id = metas[loser_idx].entry.doc_id.clone();
                let loser_path = metas[loser_idx].entry.path.clone();
                let loser_doc = self.store.load(&loser_id)?;
                let loser_snap = loser_doc.snapshot()?;
                let loser_rendered = render_document(&loser_snap, &[])?;

                if loser_rendered == winner_rendered {
                    let loser_vv = loser_doc.version_vector();
                    self.update_manifest(|m| m.tombstone_markdown(&loser_id, &loser_vv))?;
                    self.materialized_paths.remove(&loser_id);
                    if let Some(open_path) = self.open_path_for(&loser_id) {
                        self.release(&open_path);
                    }
                    deduped_ids.insert(loser_id);
                    manifest_changed = true;
                } else {
                    let conflict_path =
                        next_unique_conflict_path(&loser_path, &loser_id, &live_lower_paths);
                    self.update_manifest(|m| m.rename_markdown(&loser_id, &conflict_path))?;
                    live_exact_paths.insert(conflict_path.clone());
                    live_lower_paths.insert(conflict_path.as_str().to_ascii_lowercase());
                    newly_conflicted_ids.insert(loser_id.clone());
                    manifest_changed = true;
                    report
                        .conflicts
                        .push((winner_path.clone(), conflict_path.clone()));
                    self.emit_event(DataEvent::ConflictCreated {
                        canonical: winner_path.clone(),
                        conflict: conflict_path,
                        doc_id: loser_id,
                    });
                }
            }
        }

        // Case C: Materialize live, non-deferred entries with local state.
        let final_entries = if manifest_changed {
            self.load_manifest()?.markdown_entries()
        } else {
            metas.into_iter().map(|m| m.entry).collect()
        };

        // Recompute live sets after any Case B conflict renames/deduplications.
        let mut final_live_exact: HashSet<DocPath> = HashSet::new();
        let mut final_live_lower: HashSet<String> = HashSet::new();
        struct LiveCandidate {
            entry: MarkdownEntry,
            has_state: bool,
            has_pending: bool,
        }
        let mut candidates: Vec<LiveCandidate> = Vec::new();
        for entry in final_entries {
            if deduped_ids.contains(&entry.doc_id) {
                continue;
            }
            let state = doc_states.get(&entry.doc_id);
            let has_state = state.is_some();
            let has_pending = state.is_some_and(|s| s.has_pending);
            let deleted = match state {
                Some(s) => is_markdown_deleted(&entry, &s.version_vector),
                None => is_markdown_deleted(&entry, &loro::VersionVector::default()),
            };
            if deleted && !has_pending {
                continue;
            }
            final_live_exact.insert(entry.path.clone());
            final_live_lower.insert(entry.path.as_str().to_ascii_lowercase());
            candidates.push(LiveCandidate {
                entry,
                has_state,
                has_pending,
            });
        }

        // Clean up old paths first for renamed docs so case-only winner writes succeed cleanly.
        let mut renamed_flags: HashMap<DocId, bool> = HashMap::new();
        for cand in &candidates {
            let entry = &cand.entry;
            let lower_key = entry.path.as_str().to_ascii_lowercase();
            if deferred_groups.contains(&lower_key) {
                continue;
            }
            if !cand.has_state {
                push_unique(&mut report.missing_docs, entry.doc_id.clone());
                continue;
            }
            if cand.has_pending {
                push_unique(&mut report.deferred_pending_docs, entry.doc_id.clone());
                continue;
            }
            if let Some(old_path) = self.materialized_paths.get(&entry.doc_id).cloned()
                && old_path != entry.path
            {
                let old_lower = old_path.as_str().to_ascii_lowercase();
                if !final_live_lower.contains(&old_lower) {
                    let old_fs_path = old_path.to_fs_path(&self.root);
                    if old_fs_path.exists() {
                        self.echo.expect_remove(&old_path);
                        if let Err(err) = std::fs::remove_file(&old_fs_path) {
                            self.echo.clear_remove(&old_path);
                            return Err(Error::io(&old_fs_path, err));
                        }
                    }
                }
                self.index.move_vectors(&old_path, &entry.path)?;
                if !final_live_exact.contains(&old_path) {
                    self.index.delete_document(&old_path)?;
                    self.with_graph_optional(|graph| graph.delete_document(&old_path))?;
                }
                if let Some(open_doc) = self.open.remove(&old_path) {
                    self.open_ids.remove(&old_path);
                    self.projected.remove(&old_path);
                    self.open.insert(entry.path.clone(), open_doc);
                    self.open_ids
                        .insert(entry.path.clone(), entry.doc_id.clone());
                }
                self.materialized_paths
                    .insert(entry.doc_id.clone(), entry.path.clone());
                renamed_flags.insert(entry.doc_id.clone(), true);
                report
                    .renamed_docs
                    .push((old_path.clone(), entry.path.clone()));
                self.emit_event(DataEvent::DocRenamed {
                    from: old_path,
                    to: entry.path.clone(),
                    doc_id: entry.doc_id.clone(),
                    origin: EventOrigin::RemoteSync,
                });
            }
        }

        // Write and derive all live, non-deferred entries whose disk/index state needs updating.
        let indexed_paths: HashSet<String> = self.index.document_paths()?.into_iter().collect();
        for cand in candidates {
            let entry = cand.entry;
            let lower_key = entry.path.as_str().to_ascii_lowercase();
            if deferred_groups.contains(&lower_key) || !cand.has_state || cand.has_pending {
                continue;
            }
            let renamed = renamed_flags.get(&entry.doc_id).copied().unwrap_or(false);
            let is_conflicted = newly_conflicted_ids.contains(&entry.doc_id);
            let is_touched = touched_doc_id == Some(&entry.doc_id);
            let indexed = indexed_paths.contains(entry.path.as_str());
            let fs_path = entry.path.to_fs_path(&self.root);
            if !is_touched && !renamed && !is_conflicted && indexed && fs_path.exists() {
                self.materialized_paths
                    .entry(entry.doc_id.clone())
                    .or_insert_with(|| entry.path.clone());
                continue;
            }
            let document = self.store.load(&entry.doc_id)?;
            if document.raw().len_ops() == 0 {
                continue;
            }
            let snapshot = document.snapshot()?;
            let existing_source = std::fs::read_to_string(&fs_path).ok();
            let contents = crate::tier2::writeback::prepare_document(
                existing_source.as_deref(),
                &snapshot,
                &[],
            )?;
            let disk_changed = existing_source.as_deref() != Some(contents.as_str());
            // Never overwrite an existing on-disk file for an untouched entry
            // (e.g. during `apply_remote_manifest_updates` where `touched_doc_id` is `None`);
            // doing so clobbers un-debounced local edits and breaks byte-preserving imports.
            let allow_disk_write =
                existing_source.is_none() || is_touched || renamed || is_conflicted;
            let should_write = disk_changed && allow_disk_write;

            if !should_write && !renamed && indexed && !is_conflicted && !is_touched {
                self.materialized_paths
                    .entry(entry.doc_id.clone())
                    .or_insert_with(|| entry.path.clone());
                continue;
            }

            if should_write {
                self.echo.expect(&entry.path, contents.as_bytes());
                if let Err(err) =
                    crate::tier2::writeback::write_atomic(&fs_path, contents.as_bytes())
                {
                    self.echo.clear(&entry.path);
                    return Err(err);
                }
            }
            self.materialized_paths
                .insert(entry.doc_id.clone(), entry.path.clone());
            if let Some(open_path) = self.open_path_for(&entry.doc_id)
                && open_path == entry.path
            {
                self.open.insert(entry.path.clone(), document);
                if should_write {
                    self.projected.insert(entry.path.clone(), contents);
                }
            }
            let type_name = self.resolve_type(&entry.path, &snapshot);
            self.derive(&entry.path, type_name.as_ref(), &snapshot)?;

            if !is_conflicted && (should_write || renamed || !indexed || is_touched) {
                report.updated_docs.push(entry.path.clone());
                self.emit_event(DataEvent::DocUpdated {
                    path: entry.path,
                    doc_id: entry.doc_id,
                    origin: EventOrigin::RemoteSync,
                });
            }
        }

        // Case D: Reconcile `schema.toml` entries in `LoroMap("assets")`.
        let asset_entries = self.load_manifest()?.asset_entries();
        let mut schema_deleted = false;
        for entry in asset_entries {
            if entry.kind != AssetKind::Schema {
                continue;
            }
            let fs_path = validate_asset_target(&self.root, &entry.path)?;
            let local_hash = std::fs::read(&fs_path)
                .ok()
                .map(|bytes| blake3::hash(&bytes).to_hex().to_string());
            if is_asset_deleted(&entry) {
                if fs_path.exists() && local_hash.as_deref() == Some(entry.blake3.as_str()) {
                    self.echo.expect_remove(&entry.path);
                    if let Err(err) = std::fs::remove_file(&fs_path) {
                        self.echo.clear_remove(&entry.path);
                        return Err(Error::io(&fs_path, err));
                    }
                    report.deleted_schemas.push(entry.path);
                    schema_deleted = true;
                }
            } else if local_hash.as_deref() != Some(entry.blake3.as_str()) {
                let pair = (entry.path, entry.blake3);
                if !report.missing_schemas.contains(&pair) {
                    report.missing_schemas.push(pair);
                }
            }
        }
        if schema_deleted {
            self.reload_schemas_with_origin(EventOrigin::RemoteSync)?;
        }

        Ok(report)
    }
}
