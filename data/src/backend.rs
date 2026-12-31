//! Unified backend handle coordinating Tier 1, Tier 2, and Tier 3.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use hyalo_core::schema::SchemaConfig;

use crate::error::{Error, Result};
use crate::sync_hooks::{DataEvent, EventOrigin};
use crate::tier1::schema::{TypeFolder, discover, schema_config, schema_fingerprint, walk_project};
use crate::tier2::watch::{EchoGuard, Watcher};
use crate::tier2::{
    AssetEntry, AssetKind, FileEvent, FileEventKind, LoroDocument, LoroStore, ProjectManifest,
    is_asset_deleted, is_markdown_deleted,
};
use crate::tier3::IndexDb;
use crate::tier3::graph::GraphIndex;
use crate::types::{BlockId, DocId, DocPath, DocumentSnapshot, NodeHandle, TypeName};
use crate::vector::{
    BlockEmbedding, Embedder, EmbeddingSpec, PendingChunk, PendingDocChunks, VectorHit, chunk_hash,
};

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedDocument {
    pub path: DocPath,
    pub type_name: Option<TypeName>,
    pub snapshot: DocumentSnapshot,
}

pub(crate) type ChangeCallback = std::sync::Arc<dyn Fn(&DataEvent) + Send + Sync>;

pub struct DataBackend {
    pub(crate) root: PathBuf,
    pub(crate) schema: Option<SchemaConfig>,
    pub(crate) store: LoroStore,
    pub(crate) index: IndexDb,
    pub(crate) graph: std::sync::Mutex<Option<GraphIndex>>,
    pub(crate) folders: Vec<TypeFolder>,
    pub(crate) open: HashMap<DocPath, LoroDocument>,
    pub(crate) open_ids: HashMap<DocPath, DocId>,
    pub(crate) watcher: Option<Watcher>,
    pub(crate) echo: EchoGuard,
    /// Last read/written Markdown source per open document (three-way merge base).
    pub(crate) projected: HashMap<DocPath, String>,
    /// Last known materialized filesystem path per `DocId` (for remote rename/delete cleanup).
    pub(crate) materialized_paths: HashMap<DocId, DocPath>,
    pub(crate) events: Vec<DataEvent>,
    pub(crate) change_listeners: Vec<(u64, ChangeCallback)>,
    pub(crate) next_listener_id: u64,
    pub(crate) legacy_callback_id: Option<u64>,
}

impl DataBackend {
    pub fn open(project_root: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_peer_id(project_root, None)
    }

    pub fn open_with_peer_id(
        project_root: impl AsRef<Path>,
        peer_id: Option<u64>,
    ) -> Result<Self> {
        let root = project_root.as_ref().to_path_buf();
        let folders = discover(&root)?;
        let schema = schema_config(&folders);
        let mut index = IndexDb::open(&root)?;
        let schema_hash = schema_fingerprint(&root)?;
        index.ensure_views(&folders, &schema_hash)?;
        let graph = match open_graph(&root) {
            Ok(graph) => Some(graph),
            // Another process may hold Grafeo's exclusive file lock; retry lazily.
            Err(Error::GraphLocked(_)) => None,
            Err(error) => return Err(error),
        };
        let store = LoroStore::open_with_peer_id(&root, peer_id)?;
        let mut materialized_paths = HashMap::new();
        if let Ok(doc) = store.load(&DocId::manifest()) {
            let manifest = ProjectManifest::from_document(doc);
            for entry in manifest.markdown_entries() {
                let vv = store
                    .version_vector(&entry.doc_id)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                if !is_markdown_deleted(&entry, &vv) && entry.path.to_fs_path(&root).exists() {
                    materialized_paths.insert(entry.doc_id, entry.path);
                }
            }
        }
        Ok(Self {
            store,
            schema: Some(schema),
            index,
            graph: std::sync::Mutex::new(graph),
            folders,
            open: HashMap::new(),
            open_ids: HashMap::new(),
            watcher: None,
            echo: EchoGuard::default(),
            projected: HashMap::new(),
            materialized_paths,
            events: Vec::new(),
            change_listeners: Vec::new(),
            next_listener_id: 1,
            legacy_callback_id: None,
            root,
        })
    }

    pub fn peer_id(&self) -> Option<u64> {
        self.store.peer_id()
    }

    pub fn project_slug(&self) -> Result<Option<String>> {
        crate::types::ProjectLayout::new(&self.root).project_slug()
    }

    pub fn ensure_project_slug(&self) -> Result<String> {
        crate::types::ProjectLayout::new(&self.root).ensure_project_slug()
    }

    pub(crate) fn emit_event(&mut self, event: DataEvent) {
        for (_, cb) in &self.change_listeners {
            cb(&event);
        }
        self.events.push(event);
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    #[cfg(test)]
    pub(crate) fn index(&self) -> &IndexDb {
        &self.index
    }

    pub(crate) fn with_graph_optional<T>(
        &self,
        f: impl FnOnce(&mut GraphIndex) -> Result<T>,
    ) -> Result<Option<T>> {
        let mut guard = self
            .graph
            .lock()
            .map_err(|_| Error::Internal("graph lock poisoned".into()))?;
        if guard.is_none() {
            match open_graph(&self.root) {
                Ok(g) => *guard = Some(g),
                Err(Error::GraphLocked(_)) => {}
                Err(err) => return Err(err),
            }
        }
        if let Some(g) = guard.as_mut() {
            f(g).map(Some)
        } else {
            Ok(None)
        }
    }

    pub(crate) fn folder_for_type(&self, name: &str) -> Option<&TypeFolder> {
        self.folders
            .iter()
            .find(|folder| folder.name.as_str() == name)
    }

    pub(crate) fn folder_for_dir(&self, dir: &str) -> Option<&TypeFolder> {
        self.folders.iter().find(|folder| folder.dir == dir)
    }

    pub(crate) fn resolve_folder_for_type(&self, name: &str) -> Result<TypeFolder> {
        if let Some(folder) = self.folder_for_type(name) {
            return Ok(folder.clone());
        }
        discover(&self.root)?
            .into_iter()
            .find(|folder| folder.name.as_str() == name)
            .ok_or_else(|| Error::NotFound(format!("type folder `{name}`")))
    }

    pub(crate) fn resolve_folder_for_dir(&self, dir: &str) -> Option<TypeFolder> {
        self.folder_for_dir(dir).cloned().or_else(|| {
            (!dir.is_empty() && self.root.join(dir).join("schema.toml").is_file())
                .then(|| TypeFolder::load(&self.root, dir).ok())
                .flatten()
        })
    }

    pub(crate) fn load_manifest(&self) -> Result<ProjectManifest> {
        let doc = self.store.load(&DocId::manifest())?;
        Ok(ProjectManifest::from_document(doc))
    }

    pub(crate) fn ensure_manifest_row(&self) -> Result<()> {
        let empty = ProjectManifest::new_with_peer_id(self.store.peer_id()).into_document();
        self.store
            .create_snapshot_if_absent(&DocId::manifest(), &empty)?;
        Ok(())
    }

    pub(crate) fn update_manifest<T>(
        &self,
        f: impl FnOnce(&ProjectManifest) -> Result<T>,
    ) -> Result<T> {
        self.ensure_manifest_row()?;
        let manifest = self.load_manifest()?;
        let before = manifest.version_vector();
        let out = f(&manifest)?;
        if manifest.version_vector() != before {
            self.store.save(&DocId::manifest(), manifest.document())?;
        }
        Ok(out)
    }

    pub(crate) fn resolve_doc_id(&self, doc: &DocPath) -> Result<Option<DocId>> {
        if let Some(id) = self.open_ids.get(doc) {
            return Ok(Some(id.clone()));
        }
        let manifest = self.load_manifest()?;
        let entry = manifest.live_markdown_for_path(doc, |id| {
            self.store
                .version_vector(id)
                .ok()
                .flatten()
                .unwrap_or_default()
        });
        Ok(entry.map(|e| e.doc_id))
    }

    pub(crate) fn sync_schema_assets(&self, folders: &[TypeFolder]) -> Result<()> {
        let mut live_schemas: HashMap<DocPath, (String, u64)> = HashMap::new();
        for folder in folders {
            let rel = if folder.dir.is_empty() {
                DocPath::new("schema.toml")
            } else {
                DocPath::new(format!("{}/schema.toml", folder.dir))
            };
            let path = rel.to_fs_path(&self.root);
            if let Ok(bytes) = std::fs::read(&path) {
                let hash = blake3::hash(&bytes).to_hex().to_string();
                let size = bytes.len() as u64;
                live_schemas.insert(rel, (hash, size));
            }
        }
        self.update_manifest(|manifest| {
            for (rel, (hash, size)) in &live_schemas {
                manifest.upsert_asset(rel, AssetKind::Schema, hash, *size)?;
            }
            for entry in manifest.asset_entries() {
                if entry.kind == AssetKind::Schema
                    && !is_asset_deleted(&entry)
                    && !live_schemas.contains_key(&entry.path)
                {
                    manifest.tombstone_asset(&entry.path)?;
                }
            }
            Ok(())
        })
    }

    pub fn record_asset(&mut self, path: &DocPath) -> Result<AssetEntry> {
        if path.as_str().is_empty() {
            return Err(Error::Invalid("asset path cannot be empty".into()));
        }
        for component in path.parent_dir().split('/').filter(|s| !s.is_empty()) {
            if crate::types::is_ignored_dir(component) {
                return Err(Error::Invalid(format!(
                    "asset path `{}` is inside an ignored directory",
                    path.as_str()
                )));
            }
        }
        let fs_path = path.to_fs_path(&self.root);
        if !fs_path.is_file() {
            return Err(Error::NotFound(path.to_string()));
        }
        let canonical_root =
            std::fs::canonicalize(&self.root).map_err(|e| Error::io(&self.root, e))?;
        let canonical_path =
            std::fs::canonicalize(&fs_path).map_err(|e| Error::io(&fs_path, e))?;
        if !canonical_path.starts_with(&canonical_root) {
            return Err(Error::Invalid(format!(
                "path `{}` escapes the project root",
                path.as_str()
            )));
        }
        let bytes = std::fs::read(&canonical_path).map_err(|e| Error::io(&canonical_path, e))?;
        let hash = blake3::hash(&bytes).to_hex().to_string();
        let size = bytes.len() as u64;
        let file_name = path.as_str().rsplit('/').next().unwrap_or(path.as_str());
        let kind = if file_name == "schema.toml" {
            AssetKind::Schema
        } else {
            AssetKind::Asset
        };
        let entry = self.update_manifest(|manifest| {
            manifest.upsert_asset(path, kind, &hash, size)?;
            manifest
                .asset_entry(path)
                .ok_or_else(|| Error::Internal(format!("asset missing after upsert: {path}")))
        })?;
        self.emit_event(DataEvent::FileWritten {
            path: path.clone(),
            blake3: hash,
            origin: EventOrigin::Local,
        });
        Ok(entry)
    }

    pub fn remove_asset(&mut self, path: &DocPath) -> Result<()> {
        self.update_manifest(|manifest| manifest.tombstone_asset(path))
    }

    pub(crate) fn create_document(
        &mut self,
        path: &DocPath,
        snapshot: &DocumentSnapshot,
    ) -> Result<()> {
        let doc_id = DocId::generate();
        let document = LoroDocument::from_snapshot_with_peer_id(snapshot, self.store.peer_id())?;
        self.store.create_snapshot_if_absent(&doc_id, &document)?;
        self.update_manifest(|manifest| manifest.register_markdown(&doc_id, path))?;
        self.open.insert(path.clone(), document);
        self.open_ids.insert(path.clone(), doc_id.clone());
        self.materialized_paths.insert(doc_id, path.clone());
        self.persist(path)?;
        self.release(path);
        Ok(())
    }

    pub fn type_for(&self, doc: &DocPath) -> Option<TypeName> {
        self.folder_for_dir(doc.parent_dir())
            .map(|folder| folder.name.clone())
    }

    pub fn start_watching_with_debounce(
        &mut self,
        debounce: Duration,
        on_change: impl Fn(FileEvent) + Send + Sync + 'static,
    ) -> Result<()> {
        let root = self.root.clone();
        let echo = self.echo.clone();
        let event_root = root.clone();
        let watcher = Watcher::start_with_debounce(&root, debounce, move |event: FileEvent| {
            let path = event.path.to_fs_path(&event_root);
            match event.kind {
                FileEventKind::Removed => {
                    if echo.consume_removal(&event.path) {
                        return;
                    }
                }
                FileEventKind::Renamed => {
                    let bytes = std::fs::read(&path).ok();
                    if let Some(ref from) = event.from
                        && echo.consume_rename(from, &event.path, bytes.as_deref())
                    {
                        return;
                    }
                }
                FileEventKind::Created | FileEventKind::Modified => {
                    if let Ok(bytes) = std::fs::read(&path)
                        && echo.consume_echo(&event.path, &bytes)
                    {
                        return;
                    }
                }
            }
            on_change(event);
        })?;
        self.watcher = Some(watcher);
        Ok(())
    }

    pub fn stop_watching(&mut self) {
        if let Some(mut watcher) = self.watcher.take() {
            watcher.stop();
        }
    }

    /// Re-discover `schema.toml` files, rebuild `SchemaConfig`, and refresh SQLite typed views.
    pub fn reload_schemas(&mut self) -> Result<()> {
        self.reload_schemas_with_origin(EventOrigin::ExternalDisk)
    }

    pub(crate) fn reload_schemas_with_origin(&mut self, origin: EventOrigin) -> Result<()> {
        let folders = discover(&self.root)?;
        let schema_hash = schema_fingerprint(&self.root)?;
        self.index.ensure_views(&folders, &schema_hash)?;
        self.index.set_meta("schema_hash", &schema_hash)?;
        self.sync_schema_assets(&folders)?;
        self.schema = Some(schema_config(&folders));
        self.folders = folders;
        self.emit_event(DataEvent::SchemaReloaded { origin });
        Ok(())
    }

    /// Load a document, reconciling disk Markdown with its Loro state.
    /// Already-open documents are returned without re-deriving Tier 3.
    pub fn load(&mut self, doc: &DocPath) -> Result<LoadedDocument> {
        let was_open = self.open.contains_key(doc);
        if !was_open {
            let path = doc.to_fs_path(&self.root);
            let source = if path.exists() {
                Some(std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?)
            } else {
                None
            };
            let Some(source) = source else {
                return Err(Error::NotFound(doc.to_string()));
            };

            let (doc_id, document, needs_save) = match self.resolve_doc_id(doc)? {
                Some(existing_id) => {
                    let loaded = self.store.load(&existing_id)?;
                    let parsed = crate::tier1::parse_document(&source)?;
                    if loaded.raw().len_ops() > 0 {
                        let (reconciled, changed) = reconcile_disk(loaded, &parsed, &source)?;
                        (existing_id, reconciled, changed)
                    } else {
                        let genesis = LoroDocument::from_snapshot_with_peer_id(
                            &parsed,
                            self.store.peer_id(),
                        )?;
                        if self.store.create_snapshot_if_absent(&existing_id, &genesis)? {
                            (existing_id, genesis, false)
                        } else {
                            let (reconciled, changed) =
                                reconcile_disk(self.store.load(&existing_id)?, &parsed, &source)?;
                            (existing_id, reconciled, changed)
                        }
                    }
                }
                None => {
                    let parsed = crate::tier1::parse_document(&source)?;
                    let new_id = DocId::generate();
                    let genesis =
                        LoroDocument::from_snapshot_with_peer_id(&parsed, self.store.peer_id())?;
                    self.store.create_snapshot_if_absent(&new_id, &genesis)?;
                    self.update_manifest(|manifest| manifest.register_markdown(&new_id, doc))?;

                    // Concurrent first-open race check: if another process simultaneously
                    // registered a lexicographically smaller live DocId with identical
                    // rendered content, adopt it and tombstone our duplicate.
                    let manifest = self.load_manifest()?;
                    let winner = manifest.live_markdown_for_path(doc, |id| {
                        self.store
                            .version_vector(id)
                            .ok()
                            .flatten()
                            .unwrap_or_default()
                    });
                    if let Some(winner_entry) = winner
                        && winner_entry.doc_id != new_id
                    {
                        let winner_doc = self.store.load(&winner_entry.doc_id)?;
                        if let Ok(winner_snap) = winner_doc.snapshot()
                            && snapshots_agree(&winner_snap, &parsed)
                        {
                            let dup_vv = genesis.version_vector();
                            self.update_manifest(|m| m.tombstone_markdown(&new_id, &dup_vv))?;
                            let (reconciled, changed) =
                                reconcile_disk(winner_doc, &parsed, &source)?;
                            (winner_entry.doc_id, reconciled, changed)
                        } else {
                            (new_id, genesis, false)
                        }
                    } else {
                        (new_id, genesis, false)
                    }
                }
            };
            if needs_save {
                self.store.save(&doc_id, &document)?;
            }
            self.projected.insert(doc.clone(), source);
            self.open_ids.insert(doc.clone(), doc_id.clone());
            self.materialized_paths.insert(doc_id, doc.clone());
            self.open.insert(doc.clone(), document);
        }

        let snapshot = self.snapshot_of(doc)?;
        let type_name = self.resolve_type(doc, &snapshot);
        if !was_open {
            self.derive(doc, type_name.as_ref(), &snapshot)?;
        }
        Ok(LoadedDocument {
            path: doc.clone(),
            type_name,
            snapshot,
        })
    }

    pub fn is_indexed(&self, doc: &DocPath) -> Result<bool> {
        self.index.has_document(doc)
    }

    pub fn release(&mut self, doc: &DocPath) {
        self.open.remove(doc);
        self.open_ids.remove(doc);
        self.projected.remove(doc);
    }

    pub fn flush(&mut self, doc: &DocPath) -> Result<()> {
        self.persist(doc)
    }

    pub fn flush_frontmatter(&mut self, doc: &DocPath) -> Result<()> {
        self.persist_with(doc, true)
    }

    pub(crate) fn persist(&mut self, doc: &DocPath) -> Result<()> {
        self.persist_with(doc, false)
    }

    fn persist_with(&mut self, doc: &DocPath, mut frontmatter_only: bool) -> Result<()> {
        let mut snapshot = self.snapshot_of(doc)?;
        // Retry if another process saves deltas while we write/derive.
        for _ in 0..4 {
            self.write_file(doc, &snapshot)?;
            if self.merge_remote(doc)? {
                snapshot = self.snapshot_of(doc)?;
                frontmatter_only = false;
                continue;
            }
            if self.derive_and_merge(doc, &snapshot, frontmatter_only)? {
                snapshot = self.snapshot_of(doc)?;
                frontmatter_only = false;
                continue;
            }
            return Ok(());
        }
        Err(Error::Loro(
            "concurrent writes kept changing the document; retry".into(),
        ))
    }

    fn derive_and_merge(
        &mut self,
        doc: &DocPath,
        snapshot: &DocumentSnapshot,
        frontmatter_only: bool,
    ) -> Result<bool> {
        let type_name = self.resolve_type(doc, snapshot);
        if frontmatter_only {
            let path = doc.to_fs_path(&self.root);
            self.index.upsert_document(
                doc,
                type_name.as_ref(),
                &snapshot.frontmatter,
                path.exists().then_some(path.as_path()),
            )?;
            self.reindex_graph(doc, type_name.as_ref(), snapshot)?;
        } else {
            self.derive(doc, type_name.as_ref(), snapshot)?;
        }
        self.merge_remote(doc)
    }

    fn open_doc_id(&self, doc: &DocPath) -> Result<DocId> {
        self.open_ids
            .get(doc)
            .cloned()
            .ok_or_else(|| Error::NotFound(doc.to_string()))
    }

    fn merge_remote(&mut self, doc: &DocPath) -> Result<bool> {
        let doc_id = self.open_doc_id(doc)?;
        let merged = self.store.load(&doc_id)?;
        let current = self.open_doc(doc)?;
        if current.version_vector() == merged.version_vector() {
            return Ok(false);
        }
        self.open.insert(doc.clone(), merged);
        Ok(true)
    }

    pub(crate) fn write_file(&mut self, doc: &DocPath, snapshot: &DocumentSnapshot) -> Result<()> {
        let previous_source = self.projected.get(doc).cloned();
        let path = doc.to_fs_path(&self.root);
        let contents = crate::tier2::writeback::prepare_document(
            previous_source.as_deref(),
            snapshot,
            &[],
        )?;
        let doc_id = self.open_doc_id(doc)?;
        {
            let document = self.open_doc(doc)?;
            self.store.save(&doc_id, document)?;
        }
        self.echo.expect(doc, contents.as_bytes());
        if let Err(err) = crate::tier2::writeback::write_atomic(&path, contents.as_bytes()) {
            self.echo.clear(doc);
            return Err(err);
        }
        self.projected.insert(doc.clone(), contents);
        self.materialized_paths.insert(doc_id.clone(), doc.clone());
        self.emit_event(DataEvent::DocUpdated {
            path: doc.clone(),
            doc_id,
            origin: EventOrigin::Local,
        });
        Ok(())
    }

    pub fn close(&mut self, doc: &DocPath) -> Result<()> {
        if self.open.contains_key(doc) {
            self.flush(doc)?;
            if let Some(doc_id) = self.open_ids.get(doc).cloned() {
                self.store.compact(&doc_id)?;
            } else if let Some(doc_id) = self.resolve_doc_id(doc)? {
                self.store.compact(&doc_id)?;
            }
            self.release(doc);
        }
        Ok(())
    }

    pub fn flush_all(&mut self) -> Result<()> {
        let open: Vec<DocPath> = self.open.keys().cloned().collect();
        for doc in open {
            self.close(&doc)?;
        }
        Ok(())
    }

    pub fn apply_external_edit(&mut self, doc: &DocPath, source: &str) -> Result<()> {
        let was_open = self.open.contains_key(doc);
        if !was_open {
            self.load(doc)?;
        }
        let previous = self.projected.get(doc).cloned();
        let doc_id = self.open_doc_id(doc)?;
        let parsed = crate::tier1::parse_document(source)?;
        let db_doc = self.store.load(&doc_id)?;
        let has_db_state = db_doc.raw().len_ops() > 0;
        let db_snap = has_db_state.then(|| db_doc.snapshot()).transpose()?;

        if was_open && has_db_state {
            self.open_doc(doc)?.merge_from_persisted(&db_doc)?;
        }

        let disk_matches_db = db_snap
            .as_ref()
            .is_some_and(|snap| snapshots_agree(snap, &parsed));

        if !disk_matches_db {
            let snapshot = {
                let document = self.open_doc(doc)?;
                crate::tier2::writeback::apply_external_edit(document, previous.as_deref(), source)?;
                document.snapshot()?
            };
            // Keep `projected` equal to disk so repeated external edits share the right base.
            self.projected.insert(doc.clone(), source.to_string());
            let document = self.open_doc(doc)?;
            self.store.save(&doc_id, document)?;
            if self.derive_and_merge(doc, &snapshot, false)? {
                let snapshot = self.snapshot_of(doc)?;
                let type_name = self.resolve_type(doc, &snapshot);
                self.derive(doc, type_name.as_ref(), &snapshot)?;
            }
        } else {
            self.projected.insert(doc.clone(), source.to_string());
            if was_open {
                let snapshot = self.snapshot_of(doc)?;
                let type_name = self.resolve_type(doc, &snapshot);
                self.derive(doc, type_name.as_ref(), &snapshot)?;
            }
        }
        self.emit_event(DataEvent::DocUpdated {
            path: doc.clone(),
            doc_id,
            origin: EventOrigin::ExternalDisk,
        });
        Ok(())
    }

    pub fn rename(&mut self, doc: &DocPath, to: &DocPath) -> Result<()> {
        self.move_document(doc, to, None)
    }

    /// Apply an OS-observed rename where the file has already moved from `from` to `to` on disk.
    /// Preserves CRDT history and vector rows without rewriting inbound wikilinks.
    pub fn apply_external_rename(&mut self, from: &DocPath, to: &DocPath) -> Result<()> {
        if from == to {
            return Ok(());
        }
        if let Some(document) = self.open.remove(from) {
            let open_id = self.open_ids.remove(from);
            let prev_projected = self.projected.remove(from);
            let id = match open_id {
                Some(id) => id,
                None => match self.resolve_doc_id(from)? {
                    Some(id) => id,
                    None => {
                        let new_id = DocId::generate();
                        self.store.create_snapshot_if_absent(&new_id, &document)?;
                        self.update_manifest(|m| m.register_markdown(&new_id, from))?;
                        new_id
                    }
                },
            };
            self.update_manifest(|m| m.rename_markdown(&id, to))?;
            let db_doc = self.store.load(&id)?;
            let has_db_state = db_doc.raw().len_ops() > 0;
            let db_snap = has_db_state.then(|| db_doc.snapshot()).transpose()?;
            if has_db_state {
                document.merge_from_persisted(&db_doc)?;
            }
            self.index.move_vectors(from, to)?;
            self.index.delete_document(from)?;
            self.with_graph_optional(|graph| graph.delete_document(from))?;
            let to_path = to.to_fs_path(&self.root);
            if to_path.exists() {
                let disk_source =
                    std::fs::read_to_string(&to_path).map_err(|e| Error::io(&to_path, e))?;
                let parsed = crate::tier1::parse_document(&disk_source)?;
                let disk_matches_db = db_snap
                    .as_ref()
                    .is_some_and(|s| snapshots_agree(s, &parsed));
                if !disk_matches_db {
                    crate::tier2::writeback::apply_external_edit(
                        &document,
                        prev_projected.as_deref(),
                        &disk_source,
                    )?;
                    self.store.save(&id, &document)?;
                }
                self.projected.insert(to.clone(), disk_source);
            } else if let Some(prev) = prev_projected {
                self.projected.insert(to.clone(), prev);
            }
            self.open.insert(to.clone(), document);
            self.open_ids.insert(to.clone(), id.clone());
            let snapshot = self.snapshot_of(to)?;
            let type_name = self.resolve_type(to, &snapshot);
            self.derive(to, type_name.as_ref(), &snapshot)?;
            self.materialized_paths.insert(id.clone(), to.clone());
            self.emit_event(DataEvent::DocRenamed {
                from: from.clone(),
                to: to.clone(),
                doc_id: id,
                origin: EventOrigin::ExternalDisk,
            });
            return Ok(());
        }

        let mut resolved_id = self.resolve_doc_id(from)?;
        if let Some(ref id) = resolved_id {
            self.update_manifest(|m| m.rename_markdown(id, to))?;
        }
        self.index.move_vectors(from, to)?;
        self.index.delete_document(from)?;
        self.with_graph_optional(|graph| graph.delete_document(from))?;
        if to.to_fs_path(&self.root).exists() {
            self.load(to)?;
            if resolved_id.is_none() {
                resolved_id = self.open_ids.get(to).cloned();
            }
            self.release(to);
        }
        if let Some(doc_id) = resolved_id {
            self.materialized_paths.insert(doc_id.clone(), to.clone());
            self.emit_event(DataEvent::DocRenamed {
                from: from.clone(),
                to: to.clone(),
                doc_id,
                origin: EventOrigin::ExternalDisk,
            });
        }
        Ok(())
    }

    /// Move a document into another type folder, stamp `type`, and return target schema violations.
    pub fn change_type(&mut self, doc: &DocPath, target: &TypeName) -> Result<Vec<String>> {
        let folder = self.resolve_folder_for_type(target.as_str())?;
        let to = self.path_in_type(doc, target)?;
        self.move_document(doc, &to, Some(target.clone()))?;
        let target_schema = schema_config(&[folder]);
        crate::tier1::lint::schema_violations(&to.to_fs_path(&self.root), &to, &target_schema)
    }

    pub fn path_in_type(&self, doc: &DocPath, target: &TypeName) -> Result<DocPath> {
        let folder = self.resolve_folder_for_type(target.as_str())?;
        let file_name = doc.as_str().rsplit('/').next().unwrap_or(doc.as_str());
        Ok(DocPath::new(format!("{}/{file_name}", folder.dir)))
    }

    pub fn delete(&mut self, doc: &DocPath) -> Result<()> {
        let path = doc.to_fs_path(&self.root);
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| Error::io(&path, e))?;
        }
        let doc_id = self.resolve_doc_id(doc)?;
        if let Some(ref doc_id) = doc_id {
            let mut vv = self
                .store
                .version_vector(doc_id)?
                .unwrap_or_default();
            if let Some(open_doc) = self.open.get(doc) {
                vv.merge(&open_doc.version_vector());
            }
            self.update_manifest(|manifest| manifest.tombstone_markdown(doc_id, &vv))?;
            self.materialized_paths.remove(doc_id);
        }
        self.release(doc);
        self.index.delete_document(doc)?;
        self.with_graph_optional(|graph| graph.delete_document(doc))?;
        if let Some(doc_id) = doc_id {
            self.emit_event(DataEvent::DocDeleted {
                path: doc.clone(),
                doc_id,
                origin: EventOrigin::Local,
            });
        }
        Ok(())
    }

    /// Apply an OS-observed deletion without clobbering unsaved local edits or adding duplicate tombstones.
    pub fn apply_external_delete(&mut self, doc: &DocPath) -> Result<()> {
        let doc_id = if let Some(id) = self.open_ids.get(doc).cloned() {
            Some(id)
        } else if let Some(id) = self
            .materialized_paths
            .iter()
            .find_map(|(id, p)| (p == doc).then(|| id.clone()))
        {
            Some(id)
        } else if let Some(id) = self.resolve_doc_id(doc)? {
            Some(id)
        } else {
            self.load_manifest()?
                .markdown_entries()
                .into_iter()
                .find(|e| e.path == *doc)
                .map(|e| e.doc_id)
        };

        let Some(doc_id) = doc_id else {
            self.release(doc);
            self.index.delete_document(doc)?;
            self.with_graph_optional(|graph| graph.delete_document(doc))?;
            return Ok(());
        };

        let db_vv = self.store.version_vector(&doc_id)?.unwrap_or_default();
        let entry = self
            .load_manifest()?
            .markdown_entries()
            .into_iter()
            .find(|e| e.doc_id == doc_id);
        let already_tombstoned = entry
            .as_ref()
            .is_some_and(|e| is_markdown_deleted(e, &db_vv));
        let has_unsaved_local_edits = self
            .open
            .get(doc)
            .is_some_and(|open_doc| !db_vv.includes_vv(&open_doc.version_vector()));

        if entry.is_some() && !already_tombstoned {
            self.update_manifest(|manifest| manifest.tombstone_markdown(&doc_id, &db_vv))?;
        }
        if has_unsaved_local_edits {
            // Edit wins over delete: persist unsaved edits (beating the tombstone VV) and re-materialize.
            self.flush(doc)?;
            return Ok(());
        }
        self.materialized_paths.remove(&doc_id);
        self.release(doc);
        self.index.delete_document(doc)?;
        self.with_graph_optional(|graph| graph.delete_document(doc))?;
        self.emit_event(DataEvent::DocDeleted {
            path: doc.clone(),
            doc_id,
            origin: EventOrigin::ExternalDisk,
        });
        Ok(())
    }

    /// Rebuild derived indices from Markdown on disk, preserving content-hashed vector rows.
    pub fn rebuild_index(&mut self) -> Result<usize> {
        let open: Vec<DocPath> = self.open.keys().cloned().collect();
        for doc in open {
            self.flush(&doc)?;
        }
        self.open.clear();
        self.open_ids.clear();
        self.projected.clear();
        self.materialized_paths.clear();

        let folders = discover(&self.root)?;
        self.schema = Some(schema_config(&folders));
        self.index.clear_derived()?;
        self.with_graph_optional(|graph| graph.clear())?;
        self.index.regenerate_views(&folders)?;
        self.folders = folders;

        let mut count = 0;
        let mut live = HashSet::new();
        for doc in project_documents(&self.root)? {
            live.insert(doc.as_str().to_string());
            self.load(&doc)?;
            self.release(&doc);
            count += 1;
        }

        // Tombstone any live manifest Markdown entries whose file no longer exists on disk.
        let manifest = self.load_manifest()?;
        let mut to_tombstone = Vec::new();
        for entry in manifest.markdown_entries() {
            if !live.contains(entry.path.as_str()) && !entry.path.to_fs_path(&self.root).exists() {
                let vv = self
                    .store
                    .version_vector(&entry.doc_id)?
                    .unwrap_or_default();
                if !is_markdown_deleted(&entry, &vv) {
                    to_tombstone.push((entry.doc_id, vv));
                }
            }
        }
        if !to_tombstone.is_empty() {
            self.update_manifest(|m| {
                for (doc_id, vv) in &to_tombstone {
                    m.tombstone_markdown(doc_id, vv)?;
                }
                Ok(())
            })?;
        }

        for stale in self.index.vector_doc_paths()? {
            if !live.contains(&stale) {
                self.index.delete_document(&DocPath::new(stale))?;
            }
        }
        self.sync_schema_assets(&self.folders)?;
        let schema_hash = schema_fingerprint(&self.root)?;
        self.index.set_meta("schema_hash", &schema_hash)?;
        self.index.set_meta("views_schema_hash", &schema_hash)?;
        Ok(count)
    }

    pub fn compact_storage(&self) -> Result<usize> {
        self.store.compact_all()
    }

    pub fn checkpoint_crdt(&self) -> Result<()> {
        self.store.checkpoint()
    }

    pub fn checkpoint_index(&self) -> Result<()> {
        self.index.checkpoint()
    }

    pub fn has_crdt_state(&self, doc: &DocPath) -> Result<bool> {
        match self.resolve_doc_id(doc)? {
            Some(id) => self.store.has_state(&id),
            None => Ok(false),
        }
    }

    pub fn query_sql(&self, sql: &str) -> Result<Vec<serde_json::Value>> {
        self.index.query_sql(sql, &[])
    }

    pub fn query_sql_params(
        &self,
        sql: &str,
        params: &[serde_json::Value],
    ) -> Result<Vec<serde_json::Value>> {
        self.index.query_sql(sql, params)
    }

    pub fn query_sql_named(
        &self,
        sql: &str,
        params: &[(String, serde_json::Value)],
    ) -> Result<Vec<serde_json::Value>> {
        self.index.query_sql_named(sql, params)
    }

    pub fn lint(&self, doc: &DocPath) -> Result<Vec<crate::tier1::lint::LintFinding>> {
        crate::tier1::lint::lint_file(&self.root, doc, self.schema.as_ref())
    }

    pub fn query_graph(&self, cypher: &str) -> Result<Vec<serde_json::Value>> {
        let mut guard = self
            .graph
            .lock()
            .map_err(|_| Error::Internal("graph lock poisoned".into()))?;
        if guard.is_none() {
            match open_graph(&self.root) {
                Ok(g) => *guard = Some(g),
                Err(Error::GraphLocked(_)) => {
                    return Err(Error::GraphLocked(
                        "another process holds the graph lock; retry after it exits".into(),
                    ));
                }
                Err(err) => return Err(err),
            }
        }
        guard
            .as_ref()
            .ok_or_else(|| Error::Internal("graph missing after open".into()))?
            .query(cypher)
    }

    pub fn query_full_text(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<crate::tier3::FullTextHit>> {
        self.index.search_full_text(query, limit)
    }

    pub fn embedding_spec(&self) -> Result<Option<EmbeddingSpec>> {
        self.index.embedding_spec()
    }

    pub fn configure_embeddings(&self, spec: &EmbeddingSpec) -> Result<bool> {
        self.index.configure_embeddings(spec)
    }

    pub fn clear_embeddings(&self) -> Result<()> {
        self.index.clear_embeddings()
    }

    /// Return blocks needing embeddings (and stale block ids) for `doc` or all indexed docs.
    pub fn pending_embedding_chunks(
        &self,
        spec: &EmbeddingSpec,
        doc: Option<&DocPath>,
    ) -> Result<Vec<PendingDocChunks>> {
        self.configure_embeddings(spec)?;
        let docs: Vec<DocPath> = match doc {
            Some(d) => vec![d.clone()],
            None => self
                .index
                .list_documents()?
                .into_iter()
                .map(|(path, _, _)| DocPath::new(path))
                .collect(),
        };
        let mut pending = Vec::new();
        for d in docs {
            let blocks = self.index.document_blocks(&d)?;
            let known = crate::tier3::sqlite::read_chunk_hashes(&self.index, &d)?;
            let mut live = HashSet::new();
            let mut chunks = Vec::new();
            for (block_id, text) in blocks {
                if text.trim().is_empty() {
                    continue;
                }
                let hash = chunk_hash(&text);
                live.insert(block_id.clone());
                if known.get(&block_id).map(String::as_str) != Some(hash.as_str()) {
                    chunks.push(PendingChunk {
                        block_id: BlockId::from(block_id),
                        text,
                        hash,
                    });
                }
            }
            let mut stale_block_ids: Vec<BlockId> = known
                .keys()
                .filter(|id| !live.contains(*id))
                .map(|id| BlockId::from(id.as_str()))
                .collect();
            stale_block_ids.sort();
            if !chunks.is_empty() || !stale_block_ids.is_empty() {
                pending.push(PendingDocChunks {
                    doc_path: d,
                    chunks,
                    stale_block_ids,
                });
            }
        }
        Ok(pending)
    }

    /// Persist externally computed embeddings and remove stale block vectors for `doc`.
    pub fn store_embeddings(
        &self,
        spec: &EmbeddingSpec,
        doc: &DocPath,
        upserts: &[BlockEmbedding],
        stale_block_ids: &[BlockId],
    ) -> Result<usize> {
        let upsert_refs: Vec<(&str, &[f32], &str)> = upserts
            .iter()
            .map(|e| (e.block_id.as_str(), e.vector.as_slice(), e.hash.as_str()))
            .collect();
        let delete_refs: Vec<&str> = stale_block_ids.iter().map(BlockId::as_str).collect();
        crate::tier3::sqlite::replace_document_vectors(
            &self.index,
            spec,
            doc,
            &upsert_refs,
            &delete_refs,
        )?;
        Ok(upserts.len())
    }

    /// Embed all pending chunks for `doc` (or the whole index) using `embedder`.
    pub fn embed_with(&self, embedder: &dyn Embedder, doc: Option<&DocPath>) -> Result<usize> {
        let spec = embedder.spec();
        let pending = self.pending_embedding_chunks(&spec, doc)?;
        let mut embedded = 0usize;
        for entry in pending {
            if entry.chunks.is_empty() {
                self.store_embeddings(&spec, &entry.doc_path, &[], &entry.stale_block_ids)?;
                continue;
            }
            let texts: Vec<&str> = entry.chunks.iter().map(|c| c.text.as_str()).collect();
            let vectors = embedder.embed_batch(&texts)?;
            if vectors.len() != entry.chunks.len() {
                return Err(Error::Embedding(format!(
                    "embedder returned {} vectors for {} chunks in `{}`",
                    vectors.len(),
                    entry.chunks.len(),
                    entry.doc_path
                )));
            }
            let upserts: Vec<BlockEmbedding> = entry
                .chunks
                .into_iter()
                .zip(vectors)
                .map(|(chunk, vector)| BlockEmbedding {
                    block_id: chunk.block_id,
                    vector,
                    hash: chunk.hash,
                })
                .collect();
            embedded +=
                self.store_embeddings(&spec, &entry.doc_path, &upserts, &entry.stale_block_ids)?;
        }
        Ok(embedded)
    }

    pub fn query_vectors(&self, query: &[f32], limit: usize) -> Result<Vec<VectorHit>> {
        Ok(
            crate::tier3::sqlite::search_vectors(&self.index, query, limit, None)?
                .into_iter()
                .map(|(doc, block, distance)| VectorHit {
                    handle: NodeHandle::block(doc, block),
                    distance,
                })
                .collect(),
        )
    }

    pub(crate) fn graph_neighbor_paths(&self, doc: &DocPath) -> Vec<String> {
        self.with_graph_optional(|graph| graph.neighbor_paths(doc))
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    pub fn query(&self, request: &str) -> Result<Vec<serde_json::Value>> {
        if infer_graph_query(request) {
            return self.query_graph(request);
        }
        self.query_sql(request)
    }

    pub fn document(&self, doc: &DocPath) -> Option<&LoroDocument> {
        self.open.get(doc)
    }

    pub(crate) fn open_doc(&self, doc: &DocPath) -> Result<&LoroDocument> {
        self.open
            .get(doc)
            .ok_or_else(|| Error::NotFound(doc.to_string()))
    }

    pub fn snapshot_of(&self, doc: &DocPath) -> Result<DocumentSnapshot> {
        self.open_doc(doc)?.snapshot()
    }

    pub fn snapshot_readonly(&self, doc: &DocPath) -> Result<DocumentSnapshot> {
        self.load_existing(doc).map(|loaded| loaded.snapshot)
    }

    pub fn load_existing(&self, doc: &DocPath) -> Result<LoadedDocument> {
        let snapshot = if self.open.contains_key(doc) {
            self.snapshot_of(doc)?
        } else {
            let path = doc.to_fs_path(&self.root);
            if !path.exists() {
                return Err(Error::NotFound(doc.to_string()));
            }
            let loaded = match self.resolve_doc_id(doc)? {
                Some(id) => Some(self.store.load(&id)?),
                None => None,
            };
            if let Some(loaded) = loaded
                && loaded.raw().len_ops() > 0
            {
                loaded.snapshot()?
            } else {
                let source = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
                crate::tier1::parse_document(&source)?
            }
        };
        let type_name = self.resolve_type(doc, &snapshot);
        Ok(LoadedDocument {
            path: doc.clone(),
            type_name,
            snapshot,
        })
    }

    pub fn debug_crdt_info(&self, doc: &DocPath) -> Option<(Vec<String>, String)> {
        let extract = |document: &LoroDocument| -> Option<(Vec<String>, String)> {
            let snapshot = document.snapshot().ok()?;
            let ids = snapshot
                .blocks
                .into_iter()
                .map(|b| b.id.as_str().to_string())
                .collect();
            Some((ids, format!("{:?}", document.version_vector())))
        };
        if let Some(document) = self.open.get(doc) {
            extract(document)
        } else if let Ok(Some(id)) = self.resolve_doc_id(doc)
            && let Ok(loaded) = self.store.load(&id)
            && loaded.raw().len_ops() > 0
        {
            extract(&loaded)
        } else {
            None
        }
    }

    pub(crate) fn resolve_type(
        &self,
        doc: &DocPath,
        snapshot: &DocumentSnapshot,
    ) -> Option<TypeName> {
        snapshot
            .string_property("type")
            .map(TypeName::new)
            .or_else(|| self.type_for(doc))
    }

    pub(crate) fn check_move_paths(&self, from: &DocPath, to: &DocPath) -> Result<()> {
        let from_path = from.to_fs_path(&self.root);
        let to_path = to.to_fs_path(&self.root);
        if !from_path.exists() {
            return Err(Error::NotFound(from.to_string()));
        }
        if to_path.exists() {
            return Err(Error::Invalid(format!(
                "destination already exists: {}",
                to.as_str()
            )));
        }
        Ok(())
    }

    pub(crate) fn move_document(
        &mut self,
        doc: &DocPath,
        to: &DocPath,
        new_type: Option<TypeName>,
    ) -> Result<()> {
        let was_open = self.open.contains_key(doc);
        self.check_move_paths(doc, to)?;
        let from_path = doc.to_fs_path(&self.root);
        let to_path = to.to_fs_path(&self.root);

        if let Some(new_type) = &new_type {
            self.load(doc)?;
            self.open_doc(doc)?.set_property(
                "type",
                &crate::types::PropertyValue::String(new_type.as_str().into()),
            )?;
        }
        let mut doc_id = self.resolve_doc_id(doc)?;
        if self.open.contains_key(doc) {
            self.flush(doc)?;
            self.release(doc);
        }

        if let Some(parent) = to_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        if let Some(ref id) = doc_id {
            self.update_manifest(|manifest| manifest.rename_markdown(id, to))?;
        }
        if let Err(e) = std::fs::rename(&from_path, &to_path) {
            if let Some(ref id) = doc_id {
                let _ = self.update_manifest(|manifest| manifest.rename_markdown(id, doc));
            }
            return Err(Error::io(&from_path, e));
        }
        self.index.move_vectors(doc, to)?;
        self.index.delete_document(doc)?;
        self.with_graph_optional(|graph| graph.delete_document(doc))?;
        self.load(to)?;
        if doc_id.is_none() {
            doc_id = self.open_ids.get(to).cloned();
        }
        if !was_open {
            self.release(to);
        }
        if let Some(id) = doc_id {
            self.materialized_paths.insert(id.clone(), to.clone());
            self.emit_event(DataEvent::DocRenamed {
                from: doc.clone(),
                to: to.clone(),
                doc_id: id,
                origin: EventOrigin::Local,
            });
        }
        Ok(())
    }

    pub(crate) fn derive(
        &mut self,
        doc: &DocPath,
        type_name: Option<&TypeName>,
        snapshot: &DocumentSnapshot,
    ) -> Result<()> {
        let path = doc.to_fs_path(&self.root);
        self.index.derive_document(
            doc,
            type_name,
            snapshot,
            path.exists().then_some(path.as_path()),
        )?;
        self.reindex_graph(doc, type_name, snapshot)
    }

    pub(crate) fn derive_with_fingerprint(
        &mut self,
        doc: &DocPath,
        type_name: Option<&TypeName>,
        snapshot: &DocumentSnapshot,
        fingerprint: Option<&crate::tier3::sqlite::FileFingerprint>,
    ) -> Result<()> {
        self.index
            .derive_document_with_fingerprint(doc, type_name, snapshot, fingerprint)?;
        self.reindex_graph(doc, type_name, snapshot)
    }

    fn reindex_graph(
        &mut self,
        doc: &DocPath,
        type_name: Option<&TypeName>,
        snapshot: &DocumentSnapshot,
    ) -> Result<()> {
        let links = crate::tier1::links::extract_links(&snapshot.frontmatter, &snapshot.blocks);
        let title = snapshot.string_property("title");
        self.with_graph_optional(|graph| {
            graph.reindex_document(doc, type_name, title.as_deref(), &snapshot.blocks, &links)
        })?;
        Ok(())
    }
}

fn open_graph(root: &Path) -> Result<GraphIndex> {
    let graph = GraphIndex::try_open(root)?;
    graph.ensure_indexes()?;
    Ok(graph)
}

fn reconcile_disk(
    document: LoroDocument,
    parsed: &DocumentSnapshot,
    _source: &str,
) -> Result<(LoroDocument, bool)> {
    let current = document.snapshot()?;
    if !snapshots_agree(&current, parsed) {
        crate::tier2::writeback::apply_external_snapshot(&document, parsed)?;
        Ok((document, true))
    } else {
        Ok((document, false))
    }
}

pub fn infer_graph_query(request: &str) -> bool {
    let trimmed = request.trim_start().to_ascii_lowercase();
    let first = trimmed
        .split(|character: char| !character.is_ascii_alphabetic())
        .find(|token| !token.is_empty())
        .unwrap_or("");
    if first == "select" || first == "with" {
        return false;
    }
    matches!(first, "match" | "optional" | "call" | "return" | "unwind")
}

pub(crate) fn snapshots_agree(left: &DocumentSnapshot, right: &DocumentSnapshot) -> bool {
    left.frontmatter == right.frontmatter
        && left.blocks.len() == right.blocks.len()
        && left.blocks.iter().zip(&right.blocks).all(|(left, right)| {
            left.kind == right.kind && left.text == right.text && left.meta == right.meta
        })
}

pub(crate) fn markdown_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    walk_project(root, |path, name| {
        if !path.is_dir() && name.to_ascii_lowercase().ends_with(".md") {
            found.push(path.to_path_buf());
        }
        Ok(())
    })?;
    found.sort();
    Ok(found)
}

pub(crate) fn project_documents(root: &Path) -> Result<Vec<DocPath>> {
    markdown_files(root)?
        .into_iter()
        .map(|path| {
            path.strip_prefix(root)
                .map(DocPath::new)
                .map_err(|e| Error::Invalid(e.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::DataBackend;
    use crate::types::DocPath;

    #[test]
    fn repeated_external_edits_before_flush_preserve_unflushed_loro_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes/doc.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "Block one.\n\nBlock two.\n").unwrap();

        let mut backend = DataBackend::open(dir.path()).unwrap();
        let doc = DocPath::new("notes/doc.md");
        backend.load(&doc).unwrap();
        backend
            .open_doc(&doc)
            .unwrap()
            .set_block_text_at(0, "Block one (CRDT).")
            .unwrap();

        backend
            .apply_external_edit(&doc, "Block one.\n\nBlock two (ext 1).\n")
            .unwrap();
        backend
            .apply_external_edit(&doc, "Block one.\n\nBlock two (ext 2).\n")
            .unwrap();

        let texts: Vec<String> = backend
            .snapshot_of(&doc)
            .unwrap()
            .blocks
            .into_iter()
            .map(|b| b.text)
            .collect();
        assert_eq!(texts, vec!["Block one (CRDT).", "Block two (ext 2)."]);
    }

    #[test]
    fn query_graph_recovers_when_graph_was_deferred() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes/doc.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "Hello graph.\n").unwrap();

        let mut backend = DataBackend::open(dir.path()).unwrap();
        backend.rebuild_index().unwrap();
        backend.graph = std::sync::Mutex::new(None);

        let rows = backend
            .query_graph("MATCH (d:Document) RETURN count(d) AS n")
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["n"].as_i64(), Some(1));
    }

    #[test]
    fn flush_frontmatter_reindexes_blocks_after_concurrent_remote_body_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes/doc.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "---\ntitle: Initial\n---\n\nInitial paragraph.\n").unwrap();

        let mut left = DataBackend::open(dir.path()).unwrap();
        left.rebuild_index().unwrap();
        let mut right = DataBackend::open(dir.path()).unwrap();
        let doc = DocPath::new("notes/doc.md");

        left.load(&doc).unwrap();
        right.load(&doc).unwrap();

        left.open_doc(&doc)
            .unwrap()
            .set_block_text_at(0, "Concurrent xylophone body edit.")
            .unwrap();
        left.flush(&doc).unwrap();

        right
            .open_doc(&doc)
            .unwrap()
            .set_property("title", &crate::types::PropertyValue::String("Updated".into()))
            .unwrap();
        right.flush_frontmatter(&doc).unwrap();

        let hits = right.query_full_text("xylophone", 5).unwrap();
        assert!(
            !hits.is_empty(),
            "expected full-text search to find concurrent remote body edit"
        );
        assert!(right.check_freshness().unwrap().fresh);
    }

    #[test]
    fn cli_edit_while_desktop_has_doc_open_merges_without_duplicate_ops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes/doc.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "---\ntitle: Initial\nstatus: todo\n---\n\nBody text.\n").unwrap();

        let doc = DocPath::new("notes/doc.md");
        let mut desktop = DataBackend::open(dir.path()).unwrap();
        desktop.rebuild_index().unwrap();
        desktop.load(&doc).unwrap();
        let doc_id = desktop.open_ids.get(&doc).unwrap().clone();

        let mut cli = DataBackend::open(dir.path()).unwrap();
        cli.load(&doc).unwrap();
        cli.open_doc(&doc)
            .unwrap()
            .set_property("status", &crate::types::PropertyValue::String("done".into()))
            .unwrap();
        cli.flush(&doc).unwrap();
        let cli_vv = cli.store.version_vector(&doc_id).unwrap().unwrap();

        let disk = std::fs::read_to_string(&path).unwrap();
        desktop.drain_events();
        desktop.apply_external_edit(&doc, &disk).unwrap();

        assert_eq!(desktop.open_doc(&doc).unwrap().version_vector(), cli_vv);
        assert_eq!(desktop.store.version_vector(&doc_id).unwrap().unwrap(), cli_vv);
        let rows = desktop
            .query_sql("SELECT value FROM properties WHERE doc_path = 'notes/doc.md' AND key = 'status'")
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["value"].as_str(), Some("done"));
        assert_eq!(
            desktop.drain_events(),
            vec![crate::sync_hooks::DataEvent::DocUpdated {
                path: doc,
                doc_id,
                origin: crate::sync_hooks::EventOrigin::ExternalDisk,
            }]
        );
    }

    #[test]
    fn cli_edit_while_desktop_has_unsaved_edits_merges_both() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes/doc.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "---\ntitle: Initial\nstatus: todo\n---\n\nOriginal body.\n").unwrap();

        let doc = DocPath::new("notes/doc.md");
        let mut desktop = DataBackend::open(dir.path()).unwrap();
        desktop.rebuild_index().unwrap();
        desktop.load(&doc).unwrap();
        let doc_id = desktop.open_ids.get(&doc).unwrap().clone();
        desktop
            .open_doc(&doc)
            .unwrap()
            .set_block_text_at(0, "Unsaved desktop body edit.")
            .unwrap();
        let desktop_vv = desktop.open_doc(&doc).unwrap().version_vector();

        let mut cli = DataBackend::open(dir.path()).unwrap();
        cli.load(&doc).unwrap();
        cli.open_doc(&doc)
            .unwrap()
            .set_property("status", &crate::types::PropertyValue::String("done".into()))
            .unwrap();
        cli.flush(&doc).unwrap();
        let cli_vv = cli.store.version_vector(&doc_id).unwrap().unwrap();

        let disk = std::fs::read_to_string(&path).unwrap();
        desktop.apply_external_edit(&doc, &disk).unwrap();

        let snap = desktop.snapshot_of(&doc).unwrap();
        assert_eq!(snap.string_property("status").as_deref(), Some("done"));
        assert_eq!(snap.blocks[0].text, "Unsaved desktop body edit.");

        desktop.flush(&doc).unwrap();
        let final_disk = std::fs::read_to_string(&path).unwrap();
        assert!(final_disk.contains("status: done"));
        assert!(final_disk.contains("Unsaved desktop body edit."));
        let final_vv = desktop.store.version_vector(&doc_id).unwrap().unwrap();
        let mut expected_vv = desktop_vv;
        expected_vv.merge(&cli_vv);
        assert_eq!(final_vv, expected_vv);
    }

    #[test]
    fn cli_rename_while_desktop_has_unsaved_edits_preserves_edits_and_doc_id() {
        let dir = tempfile::tempdir().unwrap();
        let from_path = dir.path().join("notes/a.md");
        let to_path = dir.path().join("notes/b.md");
        std::fs::create_dir_all(from_path.parent().unwrap()).unwrap();
        std::fs::write(&from_path, "---\ntitle: A\n---\n\nInitial body.\n").unwrap();

        let from = DocPath::new("notes/a.md");
        let to = DocPath::new("notes/b.md");
        let mut desktop = DataBackend::open(dir.path()).unwrap();
        desktop.rebuild_index().unwrap();
        desktop.load(&from).unwrap();
        let doc_id = desktop.open_ids.get(&from).unwrap().clone();
        desktop
            .open_doc(&from)
            .unwrap()
            .set_block_text_at(0, "Unsaved rename edit.")
            .unwrap();

        let mut cli = DataBackend::open(dir.path()).unwrap();
        cli.rename(&from, &to).unwrap();

        desktop.drain_events();
        desktop.apply_external_rename(&from, &to).unwrap();

        assert!(!desktop.open.contains_key(&from));
        assert!(desktop.open.contains_key(&to));
        assert!(!desktop.open_ids.contains_key(&from));
        assert_eq!(desktop.open_ids.get(&to), Some(&doc_id));
        assert!(!desktop.projected.contains_key(&from));
        assert_eq!(
            desktop.snapshot_of(&to).unwrap().blocks[0].text,
            "Unsaved rename edit."
        );
        assert_eq!(
            desktop.drain_events(),
            vec![crate::sync_hooks::DataEvent::DocRenamed {
                from,
                to: to.clone(),
                doc_id: doc_id.clone(),
                origin: crate::sync_hooks::EventOrigin::ExternalDisk,
            }]
        );

        desktop.flush(&to).unwrap();
        let disk_to = std::fs::read_to_string(&to_path).unwrap();
        assert!(disk_to.contains("Unsaved rename edit."));
        let manifest = desktop.load_manifest().unwrap();
        assert_eq!(manifest.markdown_entry(&doc_id).unwrap().path, to);
    }

    #[test]
    fn cli_delete_cascades_doc_deleted_without_duplicate_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes/doc.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "---\ntitle: DeleteMe\n---\n\nGoodbye.\n").unwrap();

        let doc = DocPath::new("notes/doc.md");
        let mut desktop = DataBackend::open(dir.path()).unwrap();
        desktop.rebuild_index().unwrap();
        let doc_id = desktop.resolve_doc_id(&doc).unwrap().unwrap();
        desktop.drain_events();

        let mut cli = DataBackend::open(dir.path()).unwrap();
        cli.delete(&doc).unwrap();
        let tombstone_count_before = cli
            .load_manifest()
            .unwrap()
            .markdown_entry(&doc_id)
            .unwrap()
            .tombstones
            .len();
        assert_eq!(tombstone_count_before, 1);

        desktop.apply_external_delete(&doc).unwrap();

        assert!(!desktop.is_indexed(&doc).unwrap());
        assert_eq!(
            desktop
                .load_manifest()
                .unwrap()
                .markdown_entry(&doc_id)
                .unwrap()
                .tombstones
                .len(),
            1
        );
        assert_eq!(
            desktop.events,
            vec![crate::sync_hooks::DataEvent::DocDeleted {
                path: doc.clone(),
                doc_id,
                origin: crate::sync_hooks::EventOrigin::ExternalDisk,
            }]
        );

        let rpc = crate::rpc::RpcServer::new(desktop);
        let sub = rpc.handle(&crate::rpc::Request {
            jsonrpc: crate::rpc::JSONRPC_VERSION.into(),
            id: Some(serde_json::json!(1)),
            method: "data.subscribe".into(),
            params: serde_json::json!({ "methods": ["data.doc.delete"] }),
        });
        assert!(sub.error.is_none());
        let notes = rpc.drain_notifications();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0]["method"], "data.subscription.event");
        assert_eq!(notes[0]["params"]["event"]["operation"], "deleteDoc");
        assert_eq!(notes[0]["params"]["event"]["doc_path"], "notes/doc.md");
    }

    #[test]
    fn external_delete_while_desktop_has_unsaved_edits_preserves_edit_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes/doc.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "---\ntitle: KeepMe\n---\n\nInitial.\n").unwrap();

        let doc = DocPath::new("notes/doc.md");
        let mut desktop = DataBackend::open(dir.path()).unwrap();
        desktop.rebuild_index().unwrap();
        desktop.load(&doc).unwrap();
        let doc_id = desktop.open_ids.get(&doc).unwrap().clone();
        desktop
            .open_doc(&doc)
            .unwrap()
            .set_block_text_at(0, "Unsaved desktop edit.")
            .unwrap();

        let mut cli = DataBackend::open(dir.path()).unwrap();
        cli.delete(&doc).unwrap();
        assert!(!path.exists());

        desktop.apply_external_delete(&doc).unwrap();

        assert!(path.exists());
        let disk = std::fs::read_to_string(&path).unwrap();
        assert!(disk.contains("Unsaved desktop edit."));
        let current_vv = desktop.store.version_vector(&doc_id).unwrap().unwrap();
        let entry = desktop
            .load_manifest()
            .unwrap()
            .markdown_entry(&doc_id)
            .unwrap();
        assert!(!crate::tier2::is_markdown_deleted(&entry, &current_vv));
    }
}
