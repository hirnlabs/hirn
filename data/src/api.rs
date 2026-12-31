//! Public command-level APIs behind the `hirn data` CLI and SDK.

mod find;
mod links;
mod lint;
mod mutate;
pub mod retrieve;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::backend::{DataBackend, markdown_files, project_documents};
use crate::error::{Error, Result};
use crate::tier1::schema::schema_fingerprint;
use crate::types::DocPath;
use crate::vector::Embedder;

pub use find::{FindHit, FindQuery};
pub use links::{LinkRewrite, MoveReport};
pub use lint::{
    LintFinding, LintFixAction, LintFixReport, LintReport, LintSeverity, ProjectLintFinding,
};
pub use mutate::{NewDocumentRequest, NewDocumentResult, SetOutcome};
pub use retrieve::{RetrieveHit, RetrieveMode, RetrieveQuery};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadLine {
    pub n: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResult {
    pub path: String,
    pub start: usize,
    pub end: usize,
    pub total: usize,
    pub lines: Vec<ReadLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatResult {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreshnessReport {
    pub fresh: bool,
    pub new_files: Vec<String>,
    pub changed_files: Vec<String>,
    pub missing_files: Vec<String>,
    pub orphaned_documents: Vec<String>,
    pub schema_changed: bool,
}

impl FreshnessReport {
    pub fn hint(&self) -> String {
        let first = self
            .new_files
            .first()
            .or_else(|| self.changed_files.first())
            .or_else(|| self.missing_files.first())
            .or_else(|| self.orphaned_documents.first());
        match first {
            Some(path) => format!("index is stale ({path}); run `hirn data rebuild` to refresh it"),
            None if self.schema_changed => {
                "schema changed since the index was built; run `hirn data rebuild`".to_string()
            }
            None => "index is stale; run `hirn data rebuild` to refresh it".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    pub documents: usize,
    pub skipped: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitReport {
    pub import: ImportReport,
    pub created_type: bool,
}

pub fn init_project(root: &Path, type_name: Option<&str>) -> Result<InitReport> {
    let mut created_type = false;
    if let Some(type_name) = type_name {
        if type_name.is_empty()
            || type_name == "."
            || type_name == ".."
            || type_name.contains(['/', '\\'])
        {
            return Err(Error::Invalid(format!(
                "type folder must be a single directory name, got `{type_name}`"
            )));
        }
        let folder = root.join(type_name);
        std::fs::create_dir_all(&folder).map_err(|e| Error::io(&folder, e))?;
        let schema = folder.join("schema.toml");
        if !schema.exists() {
            std::fs::write(&schema, "").map_err(|e| Error::io(&schema, e))?;
            created_type = true;
        }
    }
    let mut backend = DataBackend::open(root)?;
    backend.ensure_project_slug()?;
    Ok(InitReport {
        import: backend.import_project()?,
        created_type,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RebuildReport {
    pub documents: usize,
    pub vectors_before: usize,
    pub vectors_after: usize,
    pub embeddable_blocks: usize,
    pub vector_coverage: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentDocument {
    pub path: String,
    pub title: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SummaryReport {
    pub root: String,
    pub files: usize,
    pub directories: usize,
    pub documents: usize,
    pub types: BTreeMap<String, usize>,
    pub properties: BTreeMap<String, usize>,
    pub tags: BTreeMap<String, usize>,
    pub tasks: usize,
    pub links: usize,
    pub orphans: usize,
    pub dead_ends: usize,
    pub status: BTreeMap<String, usize>,
    pub recent: Vec<RecentDocument>,
    pub freshness: FreshnessReport,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub healthy: bool,
    pub freshness: FreshnessReport,
    pub embedding_model: Option<String>,
    pub embedding_dim: Option<usize>,
    pub vectors: usize,
    pub embeddable_blocks: usize,
    pub orphaned_crdt_docs: Vec<String>,
    pub orphaned_deltas: Vec<String>,
    pub issues: Vec<String>,
    pub warnings: Vec<String>,
}

/// Read a line slice from Markdown on disk without opening a backend.
pub fn read_file_range_at(
    root: &Path,
    doc: &DocPath,
    start: usize,
    limit: usize,
) -> Result<ReadResult> {
    let path = checked_document_path(root, doc)?;
    let source = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
    let lines: Vec<&str> = source.lines().collect();
    let total = lines.len();
    let start = start.max(1);
    let selected: Vec<ReadLine> = if start > total {
        Vec::new()
    } else {
        let end = start.saturating_add(limit.saturating_sub(1)).min(total);
        lines[start - 1..end]
            .iter()
            .enumerate()
            .map(|(offset, text)| ReadLine {
                n: start + offset,
                text: (*text).to_string(),
            })
            .collect()
    };
    let end = selected
        .last()
        .map_or(start.saturating_sub(1), |line| line.n);
    Ok(ReadResult {
        path: doc.to_string(),
        start,
        end,
        total,
        lines: selected,
    })
}

/// Read a whole Markdown file from disk without opening a backend.
pub fn cat_file_at(root: &Path, doc: &DocPath) -> Result<CatResult> {
    let path = checked_document_path(root, doc)?;
    let content = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
    Ok(CatResult {
        path: doc.to_string(),
        content,
    })
}

/// Resolve a project-relative document and reject symlinks escaping `root`.
fn checked_document_path(root: &Path, doc: &DocPath) -> Result<std::path::PathBuf> {
    let path = doc.to_fs_path(root);
    if !path.exists() {
        return Err(Error::NotFound(doc.to_string()));
    }
    let canonical_root = std::fs::canonicalize(root).map_err(|e| Error::io(root, e))?;
    let canonical_path = std::fs::canonicalize(&path).map_err(|e| Error::io(&path, e))?;
    if !canonical_path.starts_with(&canonical_root) {
        return Err(Error::Invalid(format!(
            "path `{}` escapes the project root",
            doc.as_str()
        )));
    }
    Ok(canonical_path)
}

fn coverage(vectors: usize, embeddable: usize) -> f64 {
    if embeddable == 0 {
        0.0
    } else {
        vectors as f64 / embeddable as f64
    }
}

impl DataBackend {
    pub fn document_count(&self) -> Result<usize> {
        Ok(markdown_files(&self.root)?.len())
    }

    pub fn check_freshness(&self) -> Result<FreshnessReport> {
        let live_docs = project_documents(&self.root)?;
        let (new_files, changed_files, missing_files, orphaned_documents) =
            self.index.file_drift(&self.root, &live_docs)?;
        let schema_hash = schema_fingerprint(&self.root)?;
        let schema_changed = self.index.meta("schema_hash")?.as_deref() != Some(&schema_hash);
        let fresh = new_files.is_empty()
            && changed_files.is_empty()
            && missing_files.is_empty()
            && orphaned_documents.is_empty()
            && !schema_changed;
        Ok(FreshnessReport {
            fresh,
            new_files,
            changed_files,
            missing_files,
            orphaned_documents,
            schema_changed,
        })
    }

    pub fn ensure_fresh(&self) -> Result<()> {
        let freshness = self.check_freshness()?;
        if freshness.fresh {
            Ok(())
        } else {
            Err(Error::StaleIndex(freshness.hint()))
        }
    }

    /// Import every Markdown file into Tier 2/3 without rewriting it on disk;
    /// per-file parse failures are collected in `skipped`.
    pub fn import_project(&mut self) -> Result<ImportReport> {
        let mut report = ImportReport {
            documents: 0,
            skipped: Vec::new(),
        };
        self.ensure_manifest_row()?;
        let live_paths: HashSet<DocPath> = {
            let manifest = self.load_manifest()?;
            let states = self.store.all_doc_states()?;
            manifest
                .markdown_entries()
                .into_iter()
                .filter(|entry| {
                    let vv = states.get(&entry.doc_id).map(|s| &s.version_vector);
                    let deleted = match vv {
                        Some(vv) => crate::tier2::is_markdown_deleted(entry, vv),
                        None => crate::tier2::is_markdown_deleted(entry, &loro::VersionVector::default()),
                    };
                    !deleted
                })
                .map(|entry| entry.path)
                .collect()
        };

        let mut new_registrations: Vec<(crate::types::DocId, DocPath)> = Vec::new();
        for doc in project_documents(&self.root)? {
            if live_paths.contains(&doc) {
                match self.load(&doc) {
                    Ok(_) => {
                        self.release(&doc);
                        report.documents += 1;
                    }
                    Err(error) => report.skipped.push((doc.to_string(), error.to_string())),
                }
                continue;
            }
            let res: Result<(crate::types::DocId, DocPath)> = (|| {
                let fs_path = doc.to_fs_path(&self.root);
                let source = std::fs::read_to_string(&fs_path).map_err(|e| Error::io(&fs_path, e))?;
                let parsed = crate::tier1::parse_document(&source)?;
                let new_id = crate::types::DocId::generate();
                let genesis = crate::tier2::LoroDocument::from_snapshot_with_peer_id(
                    &parsed,
                    self.store.peer_id(),
                )?;
                self.store.create_snapshot_if_absent(&new_id, &genesis)?;
                let type_name = self.resolve_type(&doc, &parsed);
                self.derive(&doc, type_name.as_ref(), &parsed)?;
                self.materialized_paths.insert(new_id.clone(), doc.clone());
                Ok((new_id, doc.clone()))
            })();
            match res {
                Ok(pair) => {
                    new_registrations.push(pair);
                    report.documents += 1;
                }
                Err(error) => report.skipped.push((doc.to_string(), error.to_string())),
            }
        }
        if !new_registrations.is_empty() {
            self.update_manifest(|manifest| {
                for (id, path) in &new_registrations {
                    manifest.register_markdown(id, path)?;
                }
                Ok(())
            })?;
        }
        self.sync_schema_assets(&self.folders)?;
        let schema_hash = schema_fingerprint(&self.root)?;
        self.index.set_meta("schema_hash", &schema_hash)?;
        Ok(report)
    }

    pub fn rebuild_index_preserving_vectors(&mut self) -> Result<RebuildReport> {
        let vectors_before = self.index.vector_count()?;
        let documents = self.rebuild_index()?;
        let vectors_after = self.index.vector_count()?;
        let embeddable_blocks = self.index.embeddable_block_count()?;
        Ok(RebuildReport {
            documents,
            vectors_before,
            vectors_after,
            embeddable_blocks,
            vector_coverage: coverage(vectors_after, embeddable_blocks),
        })
    }

    pub fn rebuild_index_with_embedder(
        &mut self,
        embedder: &dyn Embedder,
    ) -> Result<RebuildReport> {
        let vectors_before = self.index.vector_count()?;
        let documents = self.rebuild_index()?;
        self.embed_with(embedder, None)?;
        let vectors_after = self.index.vector_count()?;
        let embeddable_blocks = self.index.embeddable_block_count()?;
        Ok(RebuildReport {
            documents,
            vectors_before,
            vectors_after,
            embeddable_blocks,
            vector_coverage: coverage(vectors_after, embeddable_blocks),
        })
    }

    pub fn summary(&self) -> Result<SummaryReport> {
        self.ensure_fresh()?;
        let freshness = FreshnessReport {
            fresh: true,
            ..FreshnessReport::default()
        };
        let files = markdown_files(&self.root)?;
        let directories = files
            .iter()
            .filter_map(|path| path.parent())
            .collect::<HashSet<_>>()
            .len();
        let documents = self.query_scalar("SELECT count(*) AS n FROM documents")?;
        let types = self.query_counts(
            "SELECT type_name AS name, count(*) AS n FROM documents
             WHERE type_name IS NOT NULL GROUP BY type_name ORDER BY type_name",
            "name",
        )?;
        let properties = self.query_counts(
            "SELECT key, count(*) AS n FROM properties GROUP BY key ORDER BY key",
            "key",
        )?;
        let tags = self.tag_counts()?;
        let tasks = self.query_scalar("SELECT count(*) AS n FROM blocks WHERE kind = 'task'")?;
        let status = self.query_counts(
            "SELECT value AS status, count(*) AS n FROM properties
             WHERE key = 'status' AND value IS NOT NULL
             GROUP BY value ORDER BY value",
            "status",
        )?;
        let recent = self
            .index
            .query_sql(
                "SELECT doc_path, title, updated_at FROM documents
                 ORDER BY updated_at DESC, doc_path LIMIT 10",
                &[],
            )?
            .into_iter()
            .filter_map(|row| {
                Some(RecentDocument {
                    path: row.get("doc_path")?.as_str()?.to_string(),
                    title: row
                        .get("title")
                        .and_then(|v| v.as_str().map(str::to_string)),
                    updated_at: row.get("updated_at")?.as_i64()?,
                })
            })
            .collect();
        let links = self
            .query_graph(
                "MATCH (a:Document)-[r]->(b:Document) WHERE type(r) <> 'CONTAINS'\n                 RETURN a.path AS source, b.path AS target",
            )?
            .into_iter()
            .filter_map(|row| {
                Some((
                    row.get("source")?.as_str()?.to_string(),
                    row.get("target")?.as_str()?.to_string(),
                ))
            })
            .collect::<HashSet<_>>();
        let mut outgoing: HashSet<&str> = HashSet::new();
        let mut incoming: HashSet<&str> = HashSet::new();
        for (source, target) in &links {
            outgoing.insert(source.as_str());
            incoming.insert(target.as_str());
        }
        let document_paths = self.index.document_paths()?;
        let orphans = document_paths
            .iter()
            .filter(|p| !outgoing.contains(p.as_str()) && !incoming.contains(p.as_str()))
            .count();
        let dead_ends = document_paths
            .iter()
            .filter(|p| !outgoing.contains(p.as_str()))
            .count();
        Ok(SummaryReport {
            root: self.root.display().to_string(),
            files: files.len(),
            directories,
            documents,
            types,
            properties,
            tags,
            tasks,
            links: links.len(),
            orphans,
            dead_ends,
            status,
            recent,
            freshness,
        })
    }

    fn query_counts(&self, sql: &str, key_col: &str) -> Result<BTreeMap<String, usize>> {
        Ok(self
            .index
            .query_sql(sql, &[])?
            .into_iter()
            .filter_map(|row| {
                Some((
                    row.get(key_col)?.as_str()?.to_string(),
                    usize::try_from(row.get("n")?.as_i64()?).ok()?,
                ))
            })
            .collect())
    }

    fn query_scalar(&self, sql: &str) -> Result<usize> {
        let rows = self.index.query_sql(sql, &[])?;
        let value = rows
            .first()
            .and_then(|row| row.as_object()?.values().next())
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        Ok(usize::try_from(value).unwrap_or(0))
    }

    fn tag_counts(&self) -> Result<BTreeMap<String, usize>> {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let rows = self
            .index
            .query_sql("SELECT value, type FROM properties WHERE key = 'tags'", &[])?;
        for row in rows {
            let Some(raw) = row.get("value").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let parsed = (row.get("type").and_then(serde_json::Value::as_str) == Some("list"))
                .then(|| serde_json::from_str::<serde_json::Value>(raw).ok())
                .flatten();
            let mut tags = HashSet::new();
            match &parsed {
                Some(value) => collect_strings(value, &mut tags),
                None => {
                    tags.insert(raw.trim_start_matches('#').to_string());
                }
            }
            for tag in tags {
                *counts.entry(tag).or_default() += 1;
            }
        }
        Ok(counts)
    }

    pub fn doctor(&self) -> Result<DoctorReport> {
        let freshness = self.check_freshness()?;
        let spec = self.embedding_spec()?;
        let (embedding_model, embedding_dim) = match &spec {
            Some(s) => (Some(s.model.clone()), Some(s.dim)),
            None => (None, None),
        };
        let vectors = self.index.vector_count()?;
        let embeddable_blocks = self.index.embeddable_block_count()?;
        let manifest = self.load_manifest()?;
        let audit = self.store.audit(&manifest, &self.root)?;
        let mut issues = Vec::new();
        if !freshness.fresh {
            issues.push(freshness.hint());
        }
        for (items, label) in [
            (&audit.orphaned_crdt_docs, "orphaned CRDT document(s)"),
            (&audit.orphaned_deltas, "orphaned CRDT delta(s)"),
        ] {
            if !items.is_empty() {
                issues.push(format!("{} {label}", items.len()));
            }
        }
        if vectors > 0 && vectors < embeddable_blocks {
            issues.push(format!(
                "vector coverage is {vectors}/{embeddable_blocks} blocks"
            ));
        }
        let mut warnings = Vec::new();
        if spec.is_none() && embeddable_blocks > 0 {
            warnings.push("embeddings not configured (FTS5, SQL, and graph are active)".into());
        }
        Ok(DoctorReport {
            healthy: issues.is_empty(),
            freshness,
            embedding_model,
            embedding_dim,
            vectors,
            embeddable_blocks,
            orphaned_crdt_docs: audit.orphaned_crdt_docs,
            orphaned_deltas: audit.orphaned_deltas,
            issues,
            warnings,
        })
    }
}

/// Diagnose a project, surfacing schema load errors as findings.
pub fn doctor_at(root: &Path) -> Result<DoctorReport> {
    match DataBackend::open(root) {
        Ok(backend) => backend.doctor(),
        Err(Error::Schema(message)) => Ok(DoctorReport {
            healthy: false,
            issues: vec![format!("schema error: {message}")],
            ..DoctorReport::default()
        }),
        Err(error) => Err(error),
    }
}

fn collect_strings(value: &serde_json::Value, out: &mut HashSet<String>) {
    match value {
        serde_json::Value::String(s) => {
            out.insert(s.trim_start_matches('#').to_string());
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_strings(item, out);
            }
        }
        _ => {}
    }
}
