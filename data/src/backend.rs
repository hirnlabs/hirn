//! Unified backend handle coordinating Tier 1, Tier 2, and Tier 3.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use hyalo_core::schema::SchemaConfig;

use crate::error::{Error, Result};
use crate::tier1::schema::{TypeFolder, discover, schema_config, schema_fingerprint, walk_project};
use crate::tier2::watch::{EchoGuard, Watcher};
use crate::tier2::{FileEvent, FileEventKind, LoroDocument, LoroStore};
use crate::tier3::IndexDb;
use crate::tier3::graph::GraphIndex;
use crate::types::{BlockId, DocPath, DocumentSnapshot, NodeHandle, TypeName};
use crate::vector::{
    BlockEmbedding, Embedder, EmbeddingSpec, PendingChunk, PendingDocChunks, VectorHit, chunk_hash,
};

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedDocument {
    pub path: DocPath,
    pub type_name: Option<TypeName>,
    pub snapshot: DocumentSnapshot,
}

pub struct DataBackend {
    pub(crate) root: PathBuf,
    pub(crate) schema: Option<SchemaConfig>,
    pub(crate) store: LoroStore,
    pub(crate) index: IndexDb,
    pub(crate) graph: std::sync::Mutex<Option<GraphIndex>>,
    pub(crate) folders: Vec<TypeFolder>,
    pub(crate) open: HashMap<DocPath, LoroDocument>,
    pub(crate) watcher: Option<Watcher>,
    pub(crate) echo: EchoGuard,
    /// Last read/written Markdown source per open document (three-way merge base).
    pub(crate) projected: HashMap<DocPath, String>,
}

impl DataBackend {
    pub fn open(project_root: impl AsRef<Path>) -> Result<Self> {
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
        Ok(Self {
            store: LoroStore::open(&root)?,
            schema: Some(schema),
            index,
            graph: std::sync::Mutex::new(graph),
            folders,
            open: HashMap::new(),
            watcher: None,
            echo: EchoGuard::default(),
            projected: HashMap::new(),
            root,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    #[cfg(test)]
    pub(crate) fn index(&self) -> &IndexDb {
        &self.index
    }

    fn with_graph_optional<T>(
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

    pub(crate) fn create_document(
        &mut self,
        path: &DocPath,
        snapshot: &DocumentSnapshot,
    ) -> Result<()> {
        let document = LoroDocument::from_snapshot(snapshot)?;
        self.open.insert(path.clone(), document);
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
            if event.kind != FileEventKind::Removed
                && let Ok(contents) = std::fs::read_to_string(&path)
                && echo.consume_echo(&path, &contents)
            {
                return;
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
            let loaded = self.store.load(doc)?;
            let has_state = loaded.raw().len_ops() > 0;
            let (document, needs_save) = match (has_state, source.as_deref()) {
                (false, Some(source)) => {
                    let parsed = crate::tier1::parse_document(source)?;
                    let genesis = LoroDocument::from_snapshot(&parsed)?;
                    if self.store.create_snapshot_if_absent(doc, &genesis)? {
                        (genesis, false)
                    } else {
                        // Another process won the first-open race; adopt its base.
                        reconcile_disk(self.store.load(doc)?, &parsed, source)?
                    }
                }
                (true, Some(source)) => {
                    let parsed = crate::tier1::parse_document(source)?;
                    reconcile_disk(loaded, &parsed, source)?
                }
                (_, None) => return Err(Error::NotFound(doc.to_string())),
            };
            if needs_save {
                self.store.save(doc, &document)?;
            }
            if let Some(source) = source {
                self.projected.insert(doc.clone(), source);
            }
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

    fn merge_remote(&mut self, doc: &DocPath) -> Result<bool> {
        let merged = self.store.load(doc)?;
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
        let contents = crate::tier2::writeback::write_document(
            &path,
            previous_source.as_deref(),
            snapshot,
            &[],
        )?;
        self.echo.expect(&path, &contents);
        self.projected.insert(doc.clone(), contents);
        let document = self.open_doc(doc)?;
        self.store.save(doc, document)?;
        Ok(())
    }

    pub fn close(&mut self, doc: &DocPath) -> Result<()> {
        if self.open.contains_key(doc) {
            self.flush(doc)?;
            self.store.compact(doc)?;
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
        self.load(doc)?;
        let previous = self.projected.get(doc).cloned();
        let snapshot = {
            let document = self.open_doc(doc)?;
            crate::tier2::writeback::apply_external_edit(document, previous.as_deref(), source)?;
            document.snapshot()?
        };
        // Keep `projected` equal to disk so repeated external edits share the right base.
        self.projected.insert(doc.clone(), source.to_string());
        let document = self.open_doc(doc)?;
        self.store.save(doc, document)?;
        if self.derive_and_merge(doc, &snapshot, false)? {
            let snapshot = self.snapshot_of(doc)?;
            let type_name = self.resolve_type(doc, &snapshot);
            self.derive(doc, type_name.as_ref(), &snapshot)?;
        }
        Ok(())
    }

    pub fn rename(&mut self, doc: &DocPath, to: &DocPath) -> Result<()> {
        self.move_document(doc, to, None)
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
        self.release(doc);
        self.store.remove(doc)?;
        self.index.delete_document(doc)?;
        self.with_graph_optional(|graph| graph.delete_document(doc))?;
        Ok(())
    }

    /// Rebuild derived indices from Markdown on disk, preserving content-hashed vector rows.
    pub fn rebuild_index(&mut self) -> Result<usize> {
        let open: Vec<DocPath> = self.open.keys().cloned().collect();
        for doc in open {
            self.flush(&doc)?;
        }
        self.open.clear();
        self.projected.clear();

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

        for stale in self.index.vector_doc_paths()? {
            if !live.contains(&stale) {
                self.index.delete_document(&DocPath::new(stale))?;
            }
        }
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
        self.store.has_state(doc)
    }

    pub fn query_sql(&self, sql: &str) -> Result<Vec<serde_json::Value>> {
        self.index.query_sql(sql, &[])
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
            let loaded = self.store.load(doc)?;
            if loaded.raw().len_ops() > 0 {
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
        } else if let Ok(loaded) = self.store.load(doc)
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
        if self.open.contains_key(doc) {
            self.flush(doc)?;
            self.release(doc);
        }

        if let Some(parent) = to_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        std::fs::rename(&from_path, &to_path).map_err(|e| Error::io(&from_path, e))?;
        self.store.move_document(doc, to)?;
        self.index.move_vectors(doc, to)?;
        self.index.delete_document(doc)?;
        self.with_graph_optional(|graph| graph.delete_document(doc))?;
        self.load(to)?;
        if !was_open {
            self.release(to);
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
    source: &str,
) -> Result<(LoroDocument, bool)> {
    let current = document.snapshot()?;
    if !snapshots_agree(&current, parsed) {
        crate::tier2::writeback::apply_external_edit(&document, None, source)?;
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

fn snapshots_agree(left: &DocumentSnapshot, right: &DocumentSnapshot) -> bool {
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
}
