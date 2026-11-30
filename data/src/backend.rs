//! The whole backend behind one handle: tiers, sync cycle and rebuild.
//!
//! This is the only module that imports every tier. Tiers do not import each
//! other, with one documented exception: Tier 3 consumes the shared link and
//! schema-folder types owned by Tier 1. They meet otherwise here and through
//! the crate-root trait seams.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{Error, Result};
use crate::projection::{DocumentSnapshot, MarkdownProjection};
use crate::tier1::HyaloProjection;
use crate::tier2::watch::{DEBOUNCE, EchoGuard, Watcher};
use crate::tier2::{FileEvent, FileEventKind, LoroDocument, LoroStore};
use crate::tier3::IndexDb;
use crate::tier3::graph::GraphIndex;
use crate::tier3::schema::TypeFolder;
use crate::types::{DocPath, NodeHandle, TypeName};

/// A document as the API hands it out.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedDocument {
    /// Project-relative path of the document.
    pub path: DocPath,
    /// Type folder the document belongs to, when it has one.
    pub type_name: Option<TypeName>,
    /// Frontmatter and body blocks as of this load.
    pub snapshot: DocumentSnapshot,
}

impl LoadedDocument {
    /// The handle for a whole document.
    pub fn handle(&self) -> NodeHandle {
        NodeHandle::document(self.path.clone())
    }

    /// A handle per block, in document order.
    pub fn handles(&self) -> Vec<NodeHandle> {
        self.snapshot
            .blocks
            .iter()
            .map(|block| NodeHandle::block(self.path.clone(), block.id.clone()))
            .collect()
    }
}

/// The hirn data backend for one project directory.
///
/// Owns the three tiers and the sync cycle between them: the Loro documents
/// that are open, the filesystem watcher that turns external edits into CRDT
/// operations, and the debounced write-back that turns CRDT edits into files.
pub struct DataBackend {
    pub(crate) root: PathBuf,
    pub(crate) projection: HyaloProjection,
    pub(crate) store: LoroStore,
    pub(crate) index: IndexDb,
    pub(crate) graph: Option<GraphIndex>,
    pub(crate) folders: Vec<TypeFolder>,
    pub(crate) open: HashMap<DocPath, LoroDocument>,
    pub(crate) watcher: Option<Watcher>,
    pub(crate) echo: EchoGuard,
    /// The file text last read or written, per open document: the base of the
    /// three-way merge and of the streaming write.
    pub(crate) projected: HashMap<DocPath, String>,
}

impl DataBackend {
    /// Open (or initialise) the backend for a project root.
    ///
    /// Creates `<project>/.hirn/`, its SQLite index and its Grafeo graph, then
    /// discovers type folders and regenerates the typed views.
    pub fn open(project_root: impl AsRef<Path>) -> Result<Self> {
        let root = project_root.as_ref().to_path_buf();
        let folders = crate::tier1::schema::discover(&root)?;
        let schema = crate::tier1::schema::schema_config(&folders);
        let mut index = IndexDb::open(&root)?;
        index.regenerate_views(&folders)?;
        let graph = match GraphIndex::try_open(&root) {
            Ok(graph) => {
                graph.ensure_indexes()?;
                Some(graph)
            }
            // Another process may hold Grafeo's exclusive file lock. CRDT and
            // SQLite writes can proceed; graph work retries lazily on the next
            // derivation and can be rebuilt later.
            Err(Error::GraphLocked(_)) => None,
            Err(error) => return Err(error),
        };
        Ok(Self {
            store: LoroStore::new(&root),
            projection: HyaloProjection::with_schema(schema),
            index,
            graph,
            folders,
            open: HashMap::new(),
            watcher: None,
            echo: EchoGuard::default(),
            projected: HashMap::new(),
            root,
        })
    }

    /// The project root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The projection in use.
    pub fn projection(&self) -> &HyaloProjection {
        &self.projection
    }

    /// The derived SQLite index.
    pub fn index(&self) -> &IndexDb {
        &self.index
    }

    /// The derived graph.
    pub fn graph(&self) -> Option<&GraphIndex> {
        self.graph.as_ref()
    }

    /// Open the graph if this backend started while another process held its
    /// lock.
    fn ensure_graph(&mut self) -> Result<&mut GraphIndex> {
        if self.graph.is_none() {
            let graph = GraphIndex::try_open(&self.root)?;
            graph.ensure_indexes()?;
            self.graph = Some(graph);
        }
        Ok(self.graph.as_mut().expect("graph was just opened"))
    }

    /// Open the graph opportunistically. Derivation is allowed to proceed
    /// without it when another process holds Grafeo's lock; the next rebuild
    /// will bring the graph up to date.
    fn graph_mut_optional(&mut self) -> Option<&mut GraphIndex> {
        if self.graph.is_none()
            && let Ok(graph) = GraphIndex::try_open(&self.root)
        {
            let _ = graph.ensure_indexes();
            self.graph = Some(graph);
        }
        self.graph.as_mut()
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
        crate::tier1::schema::discover(&self.root)?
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
        // Render, persist the CRDT snapshot and derive the indices through the
        // same path as every other mutation.
        self.persist(path)?;
        self.release(path);
        Ok(())
    }

    /// The type name for a document, from its folder's `schema.toml`.
    pub fn type_for(&self, doc: &DocPath) -> Option<TypeName> {
        self.folder_for_dir(doc.parent_dir())
            .map(|folder| folder.name.clone())
    }

    /// The watcher's debounce, so a host can align its own timers with it.
    pub fn debounce(&self) -> Duration {
        DEBOUNCE
    }

    /// Start watching the project for external Markdown edits.
    ///
    /// The callback runs on the watcher thread for every debounced change to a
    /// `.md` file. It must not block. The change is *not* applied here: the
    /// host calls [`DataBackend::apply_external_edit`] with the file's new
    /// text, which keeps the one write path through the CRDT. Writes this
    /// backend performs are suppressed by the echo guard, so the write-back
    /// never re-enters as an external edit.
    pub fn start_watching(
        &mut self,
        on_change: impl Fn(FileEvent) + Send + Sync + 'static,
    ) -> Result<()> {
        self.start_watching_with_debounce(DEBOUNCE, on_change)
    }

    /// Start watching with an explicit debounce interval.
    pub fn start_watching_with_debounce(
        &mut self,
        debounce: Duration,
        on_change: impl Fn(FileEvent) + Send + Sync + 'static,
    ) -> Result<()> {
        let root = self.root.clone();
        let echo = self.echo.clone();
        let callback = std::sync::Arc::new(on_change);
        let event_root = root.clone();
        let watcher = Watcher::start_with_debounce(&root, debounce, move |event: FileEvent| {
            let path = event.path.to_fs_path(&event_root);
            if event.kind != FileEventKind::Removed
                && let Ok(contents) = std::fs::read_to_string(&path)
                && echo.consume_echo(&path, &contents)
            {
                return;
            }
            callback(event);
        })?;
        self.watcher = Some(watcher);
        Ok(())
    }

    /// Stop watching.
    pub fn stop_watching(&mut self) {
        if let Some(mut watcher) = self.watcher.take() {
            watcher.stop();
        }
    }

    /// Load a document, reconciling the Markdown file with its Loro state.
    ///
    /// With no Loro state the file is parsed into a fresh document. With Loro
    /// state the file is folded in when it differs, so edits made while the
    /// document was closed are not lost. A document that exists in neither
    /// place is [`Error::NotFound`].
    ///
    /// A document that is already open is returned without touching Tier 3: the
    /// indices are kept current by [`DataBackend::flush`], which every mutation
    /// path calls, so re-deriving here would double the cost of each `set`.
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
                    let snapshot = self.projection.parse(doc, source)?;
                    let parsed = LoroDocument::from_snapshot(&snapshot)?;
                    if self.store.create_snapshot_if_absent(doc, &parsed)? {
                        (parsed, false)
                    } else {
                        // Another process won the first-open race. Adopt the
                        // shared base instead of writing an independent
                        // history, then fold this file in if it differs.
                        let existing = self.store.load(doc)?;
                        let current = existing.snapshot()?;
                        if !snapshots_agree(&current, &snapshot) {
                            crate::tier2::writeback::apply_external_edit(
                                &existing,
                                &self.projection,
                                doc,
                                source,
                            )?;
                        }
                        (existing, true)
                    }
                }
                (false, None) => return Err(Error::NotFound(doc.to_string())),
                (true, Some(source)) => {
                    // Loro is authoritative while open, but a file edited while
                    // the document was closed is the newer state. Fold it in
                    // before the document is served.
                    let current = loaded.snapshot()?;
                    let parsed = self.projection.parse(doc, source)?;
                    if !snapshots_agree(&current, &parsed) {
                        crate::tier2::writeback::apply_external_edit(
                            &loaded,
                            &self.projection,
                            doc,
                            source,
                        )?;
                    }
                    (loaded, true)
                }
                // The Loro state survives a lost file; the next flush restores
                // the Markdown.
                (true, None) => (loaded, true),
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

    /// Derive one cold Markdown file without opening or creating Loro state.
    ///
    /// This is the bulk path for `init`, `rebuild` and `watch`: Tier 1 is
    /// authoritative at rest, so an untouched document does not need a CRDT
    /// snapshot just to be indexed.
    pub(crate) fn index_from_disk(&mut self, doc: &DocPath) -> Result<()> {
        let path = doc.to_fs_path(&self.root);
        if !path.exists() {
            return Err(Error::NotFound(doc.to_string()));
        }
        let source = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        self.index_source(doc, &source)
    }

    fn index_source(&mut self, doc: &DocPath, source: &str) -> Result<()> {
        let snapshot = self.projection.parse(doc, source)?;
        let type_name = self.resolve_type(doc, &snapshot);
        self.derive(doc, type_name.as_ref(), &snapshot)
    }

    /// Whether `doc` is already present in the derived index.
    pub fn is_indexed(&self, doc: &DocPath) -> Result<bool> {
        self.index.has_document(doc)
    }

    /// Apply an external Markdown edit for maintenance.
    ///
    /// A document that already has CRDT state is merged through Loro so an
    /// offline/open session keeps its operations. A cold document is just
    /// re-parsed and indexed; no `.loro` is minted by maintenance.
    ///
    /// Returns `true` when Loro was used. The caller owns the result and should
    /// call [`Self::release`] after logging or inspecting the doc.
    pub fn index_external_edit(&mut self, doc: &DocPath, source: &str) -> Result<bool> {
        Ok(self.index_external_edit_ops(doc, source)?.is_some())
    }

    /// Apply an external Markdown edit for maintenance, returning the block-level
    /// CRDT diff ops when Loro was used (`None` for cold documents).
    pub fn index_external_edit_ops(
        &mut self,
        doc: &DocPath,
        source: &str,
    ) -> Result<Option<Vec<crate::tier1::diff::BlockOp>>> {
        if self.open.contains_key(doc) || self.store.has_state(doc)? {
            Ok(Some(self.apply_external_edit_ops(doc, source)?))
        } else {
            self.index_source(doc, source)?;
            Ok(None)
        }
    }

    /// Drop an in-memory document without writing it back.
    ///
    /// Callers use this after a path that already persisted its state, such as
    /// [`Self::apply_external_edit`], or when discarding a read-only load.
    pub fn release(&mut self, doc: &DocPath) {
        self.open.remove(doc);
        self.projected.remove(doc);
    }

    /// Write the Markdown file for an open document and re-derive its indices.
    pub fn flush(&mut self, doc: &DocPath) -> Result<()> {
        self.persist(doc)
    }

    /// Write a document whose only change is frontmatter.
    ///
    /// Skips the block half of the derivation: `blocks` and `blocks_fts` are
    /// untouched, and the graph is only re-extracted when the property could
    /// carry a link. This is the hot path for `data.mutate { op: "set" }`.
    pub fn flush_frontmatter(&mut self, doc: &DocPath) -> Result<()> {
        self.persist_with(doc, true)
    }

    /// Write the file, the Loro state and the derived indices for one document.
    pub(crate) fn persist(&mut self, doc: &DocPath) -> Result<()> {
        self.persist_with(doc, false)
    }

    fn persist_with(&mut self, doc: &DocPath, frontmatter_only: bool) -> Result<()> {
        // Two processes can save deltas while this one is deriving. Re-check
        // after the index write and re-apply the merged state instead of
        // letting the last writer drop the other process's properties.
        for _ in 0..4 {
            let snapshot = self.snapshot_of(doc)?;
            self.write_file(doc, &snapshot)?;
            if self.merge_remote(doc)? {
                continue;
            }
            let snapshot = self.snapshot_of(doc)?;
            let type_name = self.resolve_type(doc, &snapshot);
            if frontmatter_only {
                let path = doc.to_fs_path(&self.root);
                if path.exists() {
                    self.index.update_frontmatter_with_file(
                        doc,
                        type_name.as_ref(),
                        &snapshot.frontmatter,
                        &path,
                    )?;
                } else {
                    self.index
                        .upsert_document(doc, type_name.as_ref(), &snapshot.frontmatter)?;
                }
                // Re-extract even when the new frontmatter has no links: that is how
                // removed links, a cleared title, or a changed type reach the graph.
                self.reindex_graph(doc, type_name.as_ref(), &snapshot)?;
            } else {
                self.derive(doc, type_name.as_ref(), &snapshot)?;
            }
            if self.merge_remote(doc)? {
                continue;
            }
            return Ok(());
        }
        Err(Error::Loro(
            "concurrent writes kept changing the document; retry".into(),
        ))
    }

    /// Reload snapshot + deltas and replace the open document when another
    /// process wrote in the meantime. Deltas this process appended are already
    /// on disk, so this only adds remote operations.
    fn merge_remote(&mut self, doc: &DocPath) -> Result<bool> {
        let merged = self.store.load(doc)?;
        let current = self.open_doc(doc)?;
        if current.version_vector() == merged.version_vector() {
            return Ok(false);
        }
        self.open.insert(doc.clone(), merged);
        Ok(true)
    }

    /// Render and write one document's Markdown, then save its Loro state.
    pub(crate) fn write_file(&mut self, doc: &DocPath, snapshot: &DocumentSnapshot) -> Result<()> {
        let previous_source = self.projected.get(doc).cloned();
        let path = doc.to_fs_path(&self.root);
        let contents = crate::tier2::writeback::write_document(
            &path,
            &self.projection,
            doc,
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

    /// Flush and forget an open document.
    pub fn close(&mut self, doc: &DocPath) -> Result<()> {
        if self.open.contains_key(doc) {
            self.flush(doc)?;
            self.open.remove(doc);
            self.projected.remove(doc);
        }
        Ok(())
    }

    /// Flush every open document and close it. Used on shutdown.
    pub fn flush_all(&mut self) -> Result<()> {
        let open: Vec<DocPath> = self.open.keys().cloned().collect();
        for doc in open {
            self.close(&doc)?;
        }
        Ok(())
    }

    /// Apply an external Markdown edit to an open or persisted document.
    pub fn apply_external_edit(&mut self, doc: &DocPath, source: &str) -> Result<()> {
        self.apply_external_edit_ops(doc, source).map(|_| ())
    }

    /// Apply an external Markdown edit to an open or persisted document and
    /// return the block-level diff ops detected against the previous state.
    pub fn apply_external_edit_ops(
        &mut self,
        doc: &DocPath,
        source: &str,
    ) -> Result<Vec<crate::tier1::diff::BlockOp>> {
        self.load(doc)?;
        let previous = self.projected.get(doc).cloned();
        let (ops, snapshot) = {
            let document = self.open_doc(doc)?;
            let ops = crate::tier2::writeback::apply_external_edit_with_base(
                document,
                &self.projection,
                doc,
                previous.as_deref(),
                source,
            )?;
            (ops, document.snapshot()?)
        };
        // Keep `projected` equal to what is currently on disk so another
        // external edit before `flush` still has the right three-way base.
        self.projected.insert(doc.clone(), source.to_string());
        let type_name = self.resolve_type(doc, &snapshot);
        self.derive(doc, type_name.as_ref(), &snapshot)?;
        let document = self.open_doc(doc)?;
        self.store.save(doc, document)?;
        if self.merge_remote(doc)? {
            let snapshot = self.snapshot_of(doc)?;
            let type_name = self.resolve_type(doc, &snapshot);
            self.derive(doc, type_name.as_ref(), &snapshot)?;
        }
        Ok(ops)
    }

    /// Move a document to a new path, keeping its block ids and updating every
    /// tier in one go.
    pub fn rename(&mut self, doc: &DocPath, to: &DocPath) -> Result<()> {
        self.move_document(doc, to, None)
    }

    /// Move a document into another type folder and stamp its `type`.
    ///
    /// Returns the violations the document still has against the target
    /// folder's schema; they are reported, not enforced.
    pub fn change_type(&mut self, doc: &DocPath, target: &TypeName) -> Result<Vec<String>> {
        let folder = self.resolve_folder_for_type(target.as_str())?;
        let to = self.path_in_type(doc, target)?;
        self.move_document(doc, &to, Some(target.clone()))?;
        let target_schema = crate::tier1::schema::schema_config(&[folder]);
        crate::tier1::lint::schema_violations(&to.to_fs_path(&self.root), &to, &target_schema)
    }

    /// Where a document would live inside a type folder.
    pub fn path_in_type(&self, doc: &DocPath, target: &TypeName) -> Result<DocPath> {
        let folder = self.resolve_folder_for_type(target.as_str())?;
        let file_name = doc.as_str().rsplit('/').next().unwrap_or(doc.as_str());
        Ok(DocPath::new(format!("{}/{file_name}", folder.dir)))
    }

    /// Delete a document from every tier and from disk.
    pub fn delete(&mut self, doc: &DocPath) -> Result<()> {
        let path = doc.to_fs_path(&self.root);
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| Error::io(&path, e))?;
        }
        self.open.remove(doc);
        self.projected.remove(doc);
        self.store.remove(doc)?;
        self.index.delete_document(doc)?;
        if let Some(graph) = self.graph_mut_optional() {
            graph.delete_document(doc)?;
        }
        Ok(())
    }

    /// Rebuild every derived index from the Markdown files on disk.
    ///
    /// Tier 3 is derived and recomputable: this is the recovery path after a
    /// schema change or a damaged index. Existing rows are cleared first, so a
    /// deleted or moved file cannot leave a stale row behind.
    pub fn rebuild_index(&mut self) -> Result<usize> {
        let open: Vec<DocPath> = self.open.keys().cloned().collect();
        for doc in open {
            self.flush(&doc)?;
        }
        self.open.clear();
        self.projected.clear();

        let folders = crate::tier1::schema::discover(&self.root)?;
        let schema = crate::tier1::schema::schema_config(&folders);
        self.projection = HyaloProjection::with_schema(schema);
        // Text rows are recomputable. Vector rows are keyed by content hash and
        // stay valid for unchanged chunks, so a rebuild must not wipe them.
        self.index.clear_derived()?;
        if let Some(graph) = self.graph_mut_optional() {
            graph.clear()?;
        }
        self.index.regenerate_views(&folders)?;
        self.folders = folders;

        let mut count = 0;
        let mut live = std::collections::HashSet::new();
        for doc in project_documents(&self.root)? {
            live.insert(doc.as_str().to_string());
            // Only documents that already have CRDT state are opened. A cold
            // file is parsed straight into Tier 3, so `init`/`rebuild` no
            // longer create a `.loro` for every note.
            if self.store.has_state(&doc)? {
                self.load(&doc)?;
                self.release(&doc);
            } else {
                self.index_from_disk(&doc)?;
            }
            count += 1;
        }

        // Embeddings for documents that no longer exist would otherwise keep
        // surfacing in vector search forever.
        for stale in self.index.vector_doc_paths()? {
            if !live.contains(&stale) {
                self.index.delete_document(&DocPath::new(stale))?;
            }
        }
        let schema_hash = crate::api::schema_fingerprint(&self.root)?;
        self.index.set_meta("schema_hash", &schema_hash)?;
        Ok(count)
    }

    /// Fold pending CRDT deltas for every Markdown document into snapshots.
    ///
    /// `watch` calls this periodically so a long-running process does not leave
    /// an ever-growing delta journal. It does not open or derive documents.
    pub fn compact_storage(&self) -> Result<usize> {
        let mut compacted = 0;
        for doc in project_documents(&self.root)? {
            if self.store.needs_compaction(&doc)? && self.store.compact(&doc)? {
                compacted += 1;
            }
        }
        Ok(compacted)
    }

    /// Run a read-only SQL query against Tier 3.
    pub fn query_sql(&self, sql: &str) -> Result<Vec<serde_json::Value>> {
        self.index.query_sql(sql)
    }

    /// Run a read-only SQL query with JSON bind parameters.
    pub fn query_sql_params(
        &self,
        sql: &str,
        params: &[serde_json::Value],
    ) -> Result<Vec<serde_json::Value>> {
        self.index.query_sql_params(sql, params)
    }

    /// Run a read-only SQL query with named bind parameters.
    pub fn query_sql_named(
        &self,
        sql: &str,
        params: &[(String, serde_json::Value)],
    ) -> Result<Vec<serde_json::Value>> {
        self.index.query_sql_named(sql, params)
    }

    /// Lint a document on disk and return its findings.
    ///
    /// Findings are reported, not enforced: a document that violates its
    /// schema is still written and still indexed.
    pub fn lint(&self, doc: &DocPath) -> Result<Vec<crate::tier1::lint::LintFinding>> {
        crate::tier1::lint::lint_file(&self.root, doc, self.projection.schema.as_ref())
    }

    /// Run an openCypher query against the graph.
    pub fn query_graph(&self, cypher: &str) -> Result<Vec<serde_json::Value>> {
        self.graph
            .as_ref()
            .ok_or_else(|| {
                Error::GraphLocked(
                    "another process holds the graph lock; retry after it exits".into(),
                )
            })?
            .query(cypher)
    }

    /// BM25 full-text search.
    pub fn query_full_text(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<crate::tier3::FullTextHit>> {
        self.index.search_full_text(query, limit)
    }

    /// Vector similarity search against pre-computed embedding coordinates.
    pub fn query_vectors(&self, query: &[f32], limit: usize) -> Result<Vec<crate::vector::VectorHit>> {
        if query.len() != crate::vector::EMBEDDING_DIM {
            return Err(Error::Invalid(format!(
                "`vector` must have {} dimensions, got {}",
                crate::vector::EMBEDDING_DIM,
                query.len()
            )));
        }
        Ok(crate::tier3::sqlite::search_vectors(&self.index, query, limit)?
            .into_iter()
            .map(|(doc, block, distance)| crate::vector::VectorHit {
                handle: NodeHandle::block(doc, block),
                distance,
            })
            .collect())
    }

    /// Vector similarity search by embedding a text query on demand.
    pub fn query_vectors_text(
        &self,
        text: &str,
        limit: usize,
    ) -> Result<Vec<crate::vector::VectorHit>> {
        use crate::vector::VectorIndex;
        let index = crate::tier3::vector::SqliteVectorIndex::open(self.index.clone())?;
        let query = index.embed(text)?;
        index.search(&query, limit)
    }

    /// Default write-back flush cadence between Loro edits and disk writes.
    pub fn flush_interval(&self) -> Duration {
        crate::tier2::flush_interval()
    }

    /// Run a query against Tier 3: `sql` when it starts with `SELECT`/`WITH`,
    /// `graph` when it starts with `MATCH`.
    pub fn query(&self, request: &str) -> Result<Vec<serde_json::Value>> {
        if infer_graph_query(request) {
            return self.query_graph(request);
        }
        self.query_sql(request)
    }

    /// Mutable access to the graph, for per-document re-extraction.
    pub fn graph_mut(&mut self) -> Result<&mut GraphIndex> {
        self.ensure_graph()
    }

    /// Mutable access to the SQLite index (vector tier writes).
    pub fn index_mut(&mut self) -> &mut IndexDb {
        &mut self.index
    }

    /// An open document, for the RPC mutation surface.
    pub fn document(&self, doc: &DocPath) -> Option<&LoroDocument> {
        self.open.get(doc)
    }

    pub(crate) fn open_doc(&self, doc: &DocPath) -> Result<&LoroDocument> {
        self.open
            .get(doc)
            .ok_or_else(|| Error::NotFound(doc.to_string()))
    }

    /// The current snapshot of an open document.
    pub fn snapshot_of(&self, doc: &DocPath) -> Result<DocumentSnapshot> {
        self.open_doc(doc)?.snapshot()
    }

    /// The file text the document was last written from.
    pub fn projected_source(&self, doc: &DocPath) -> Option<&str> {
        self.projected.get(doc).map(String::as_str)
    }

    /// Replace the vector tier's view of a document. Callers own the embedder.
    pub fn derive_vectors<V: crate::vector::VectorIndex>(
        &mut self,
        vectors: &V,
        doc: &DocPath,
        snapshot: &DocumentSnapshot,
    ) -> Result<()> {
        let chunks: Vec<crate::vector::VectorChunk> = snapshot
            .blocks
            .iter()
            .filter(|block| !block.text.trim().is_empty())
            .map(|block| crate::vector::VectorChunk {
                doc_path: doc.clone(),
                block_id: block.id.clone(),
                text: block.text.clone(),
            })
            .collect();
        vectors.upsert_document(doc, &chunks)
    }

    /// Resolve a handle to the document it names, erroring when it is gone.
    pub fn resolve(&self, handle: &NodeHandle) -> Result<LoadedDocument> {
        self.load_existing(&handle.doc_path)
    }

    /// The current snapshot of a document, open or on disk, without deriving.
    ///
    /// This is the read path for mutations: it never touches Tier 3, so a
    /// `set` costs one CRDT write rather than a full re-derivation.
    pub fn snapshot_readonly(&self, doc: &DocPath) -> Result<DocumentSnapshot> {
        self.load_existing(doc).map(|loaded| loaded.snapshot)
    }

    /// Load a document without deriving indices, for read paths.
    pub fn load_existing(&self, doc: &DocPath) -> Result<LoadedDocument> {
        let snapshot = if self.open.contains_key(doc) {
            self.snapshot_of(doc)?
        } else {
            let loaded = self.store.load(doc)?;
            if loaded.raw().len_ops() > 0 {
                loaded.snapshot()?
            } else {
                // Cold documents have no CRDT state by default. Read paths
                // still need their snapshot; use the deterministic parser and
                // do not create a `.loro` as a side effect.
                let path = doc.to_fs_path(&self.root);
                if !path.exists() {
                    return Err(Error::NotFound(doc.to_string()));
                }
                let source = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
                self.projection.parse(doc, &source)?
            }
        };
        Ok(LoadedDocument {
            path: doc.clone(),
            type_name: self.type_for(doc),
            snapshot,
        })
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

    /// Move a document and keep every tier consistent.
    pub(crate) fn move_document(
        &mut self,
        doc: &DocPath,
        to: &DocPath,
        new_type: Option<TypeName>,
    ) -> Result<()> {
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
            self.open.remove(doc);
            self.projected.remove(doc);
        }

        if let Some(parent) = to_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        std::fs::rename(&from_path, &to_path).map_err(|e| Error::io(&from_path, e))?;
        self.store.move_document(doc, to)?;
        self.index.move_vectors(doc, to)?;
        self.index.delete_document(doc)?;
        if let Some(graph) = self.graph_mut_optional() {
            graph.delete_document(doc)?;
        }
        // Re-derive just the moved document from the moved file and CRDT state.
        // A vault-wide rebuild here made every mv O(vault) and used to destroy
        // vector rows.
        self.load(to)?;
        Ok(())
    }

    /// Write every tier for one document.
    ///
    /// SQLite holds `documents`, `properties`, `blocks` and `blocks_fts` in a
    /// single transaction, so a failure leaves no half-derived state. The graph
    /// is a separate engine and re-extracts per document.
    pub(crate) fn derive(
        &mut self,
        doc: &DocPath,
        type_name: Option<&TypeName>,
        snapshot: &DocumentSnapshot,
    ) -> Result<()> {
        let path = doc.to_fs_path(&self.root);
        if path.exists() {
            self.index
                .derive_document_with_file(doc, type_name, snapshot, &path)?;
        } else {
            self.index.derive_document(doc, type_name, snapshot)?;
        }
        self.reindex_graph(doc, type_name, snapshot)
    }

    fn reindex_graph(
        &mut self,
        doc: &DocPath,
        type_name: Option<&TypeName>,
        snapshot: &DocumentSnapshot,
    ) -> Result<()> {
        let links = crate::tier1::links::document_links(snapshot);
        let title = snapshot.string_property("title");
        if let Some(graph) = self.graph_mut_optional() {
            graph.reindex_document(doc, type_name, title.as_deref(), &snapshot.blocks, &links)?;
        }
        Ok(())
    }
}

/// Whether a query should go to the graph engine rather than SQLite.
///
/// Explicit `SELECT`/`WITH` always means SQL. Otherwise a query that starts
/// with a read-style Cypher clause is treated as graph.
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

/// Whether two snapshots carry the same content, ignoring freshly minted ids.
fn snapshots_agree(left: &DocumentSnapshot, right: &DocumentSnapshot) -> bool {
    left.frontmatter == right.frontmatter
        && left.blocks.len() == right.blocks.len()
        && left.blocks.iter().zip(&right.blocks).all(|(left, right)| {
            left.kind == right.kind && left.text == right.text && left.meta == right.meta
        })
}

/// Every Markdown file under `root`, skipping hidden and generated directories.
pub(crate) fn markdown_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|e| Error::io(&dir, e))? {
            let entry = entry.map_err(|e| Error::io(&dir, e))?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if crate::types::is_ignored_dir(&name) {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else if name.to_ascii_lowercase().ends_with(".md") {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Every project-relative Markdown [`DocPath`] under `root`.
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
}
