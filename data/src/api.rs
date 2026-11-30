//! Public command-level APIs behind the `hirn-data` CLI.
//!
//! The binary is deliberately thin: every command here is a library operation
//! that a desktop app, an agent or the SDK can call directly. Mutations still
//! go through [`DataBackend`] and the single CRDT write path.

mod find;
mod links;
mod lint;
mod mutate;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::backend::{DataBackend, markdown_files, project_documents};
use crate::error::{Error, Result};
use crate::tier1::schema::discover as discover_types;
use crate::types::DocPath;
use crate::vector::{VectorIndex, chunk_hash};

pub use find::{FindHit, FindQuery};
pub use links::{LinkRewrite, MoveReport};
pub use lint::{LintFixAction, LintFixReport, LintReport, ProjectLintFinding};
pub use mutate::{NewDocumentRequest, NewDocumentResult, SetOutcome};

/// One line returned by `read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadLine {
    /// 1-based line number.
    pub n: usize,
    /// Line text, without its newline.
    pub text: String,
}

/// Result of `read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResult {
    /// Project-relative path.
    pub path: String,
    /// First line returned, 1-based.
    pub start: usize,
    /// Last line returned, inclusive.
    pub end: usize,
    /// Total lines in the file.
    pub total: usize,
    /// The requested slice.
    pub lines: Vec<ReadLine>,
}

/// Result of `cat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatResult {
    /// Project-relative path.
    pub path: String,
    /// Entire file content.
    pub content: String,
}

/// Drift between the Markdown files and the derived index.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreshnessReport {
    /// True when every file is tracked and every tracked file exists.
    pub fresh: bool,
    /// Files on disk with no index fingerprint.
    pub new_files: Vec<String>,
    /// Files whose bytes changed since derivation.
    pub changed_files: Vec<String>,
    /// Fingerprints whose Markdown file is gone.
    pub missing_files: Vec<String>,
    /// Indexed documents whose Markdown file is gone.
    pub orphaned_documents: Vec<String>,
    /// `schema.toml` changed since the index was derived.
    pub schema_changed: bool,
}

impl FreshnessReport {
    /// A short, actionable description of the first drift.
    pub fn hint(&self) -> String {
        let first = self
            .new_files
            .first()
            .or_else(|| self.changed_files.first())
            .or_else(|| self.missing_files.first())
            .or_else(|| self.orphaned_documents.first());
        match first {
            Some(path) => format!("index is stale ({path}); run `hirn-data rebuild` to refresh it"),
            None if self.schema_changed => {
                "schema changed since the index was built; run `hirn-data rebuild`".to_string()
            }
            None => "index is stale; run `hirn-data rebuild` to refresh it".to_string(),
        }
    }
}

/// Result of importing Markdown into Tier 2 and Tier 3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    /// Number of files imported.
    pub documents: usize,
    /// Files that could not be parsed, with the reason.
    pub skipped: Vec<(String, String)>,
}

/// Result of initialising a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitReport {
    /// Import summary.
    pub import: ImportReport,
    /// True when a new type folder and empty `schema.toml` were created.
    pub created_type: bool,
}

/// Initialise a project, optionally creating one type folder first.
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
    Ok(InitReport {
        import: backend.import_project()?,
        created_type,
    })
}

/// Result of a rebuild.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RebuildReport {
    /// Number of Markdown documents re-derived.
    pub documents: usize,
    /// Stored chunk embeddings before the rebuild.
    pub vectors_before: usize,
    /// Stored chunk embeddings after the rebuild.
    pub vectors_after: usize,
    /// Indexed non-empty blocks.
    pub embeddable_blocks: usize,
    /// Fraction of embeddable blocks with a stored vector.
    pub vector_coverage: f64,
}

/// One document and its type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeCount {
    /// Type name.
    pub name: String,
    /// Number of documents.
    pub documents: usize,
}

/// One property and its document count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropertyCount {
    /// Property key.
    pub key: String,
    /// Number of documents carrying it.
    pub documents: usize,
}

/// One tag and its document count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagCount {
    /// Tag value.
    pub tag: String,
    /// Number of documents carrying it.
    pub documents: usize,
}

/// One status value and its document count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusCount {
    /// Status value.
    pub status: String,
    /// Number of documents.
    pub documents: usize,
}

/// One recent document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentDocument {
    /// Project-relative path.
    pub path: String,
    /// Title, when present.
    pub title: Option<String>,
    /// Unix timestamp of the last derivation.
    pub updated_at: i64,
}

/// Operational summary of a project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SummaryReport {
    /// Project root.
    pub root: String,
    /// Markdown files on disk.
    pub files: usize,
    /// Directories containing Markdown.
    pub directories: usize,
    /// Indexed documents.
    pub documents: usize,
    /// Documents per type.
    pub types: Vec<TypeCount>,
    /// Declared properties and their counts.
    pub properties: Vec<PropertyCount>,
    /// Tags and their counts.
    pub tags: Vec<TagCount>,
    /// Task blocks.
    pub tasks: usize,
    /// Graph edges.
    pub links: usize,
    /// Documents with no graph edge.
    pub orphans: usize,
    /// Documents with no outgoing edge.
    pub dead_ends: usize,
    /// Status distribution.
    pub status: Vec<StatusCount>,
    /// Most recently derived documents.
    pub recent: Vec<RecentDocument>,
    /// Index freshness.
    pub freshness: FreshnessReport,
}

/// A doctor finding that is not a freshness drift.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    /// True when there is nothing to report.
    pub healthy: bool,
    /// Index freshness.
    pub freshness: FreshnessReport,
    /// Stored chunk embeddings.
    pub vectors: usize,
    /// Indexed non-empty blocks.
    pub embeddable_blocks: usize,
    /// `.loro` state without a Markdown file.
    pub orphaned_loro: Vec<String>,
    /// Delta files that cannot be replayed because no snapshot exists.
    pub orphaned_deltas: Vec<String>,
    /// Temporary files left behind by an interrupted write.
    pub stale_temp_files: Vec<String>,
    /// Human-readable issues.
    pub issues: Vec<String>,
    /// Non-fatal notes, such as an entirely unbuilt vector index.
    pub warnings: Vec<String>,
}

/// Read a slice of canonical Markdown from a project without opening a
/// backend. `read` and `cat` must work before `.hirn/` exists.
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
    let end = if total == 0 {
        0
    } else {
        start.saturating_add(limit.saturating_sub(1)).min(total)
    };
    let selected = if total == 0 || start > total {
        Vec::new()
    } else {
        lines[start - 1..end]
            .iter()
            .enumerate()
            .map(|(offset, text)| ReadLine {
                n: start + offset,
                text: text.to_string(),
            })
            .collect()
    };
    Ok(ReadResult {
        path: doc.to_string(),
        start,
        end: if selected.is_empty() {
            start.saturating_sub(1)
        } else {
            end
        },
        total,
        lines: selected,
    })
}

/// Read a whole canonical Markdown file without opening a backend.
pub fn cat_file_at(root: &Path, doc: &DocPath) -> Result<CatResult> {
    let path = checked_document_path(root, doc)?;
    let content = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
    Ok(CatResult {
        path: doc.to_string(),
        content,
    })
}

/// Resolve a project-relative document and reject a symlink that escapes the
/// project root.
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

impl DataBackend {
    /// Number of canonical Markdown files in the project.
    pub fn document_count(&self) -> Result<usize> {
        Ok(markdown_files(&self.root)?.len())
    }

    /// Read a slice of canonical Markdown.
    pub fn read_file_range(&self, doc: &DocPath, start: usize, limit: usize) -> Result<ReadResult> {
        read_file_range_at(&self.root, doc, start, limit)
    }

    /// Read a whole canonical Markdown file without line numbering.
    pub fn cat_file(&self, doc: &DocPath) -> Result<CatResult> {
        cat_file_at(&self.root, doc)
    }

    /// Compare Markdown fingerprints with the derived index.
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

    /// Fail when the index does not match Tier 1.
    pub fn ensure_fresh(&self) -> Result<()> {
        let freshness = self.check_freshness()?;
        if freshness.fresh {
            Ok(())
        } else {
            Err(Error::StaleIndex(freshness.hint()))
        }
    }

    /// Import one Markdown file into Tier 3 without rewriting it.
    ///
    /// A file with existing CRDT state is loaded so the state and any closed
    /// file edits are preserved. A cold file is parsed and indexed directly.
    pub fn import_document(&mut self, doc: &DocPath) -> Result<()> {
        if self.store.has_state(doc)? {
            self.load(doc)?;
            self.release(doc);
        } else {
            self.index_from_disk(doc)?;
        }
        Ok(())
    }

    /// Import every Markdown file in the project without rewriting it.
    ///
    /// Parse failures are reported and skipped; one malformed file does not
    /// abort a project import.
    pub fn import_project(&mut self) -> Result<ImportReport> {
        let mut report = ImportReport {
            documents: 0,
            skipped: Vec::new(),
        };
        for doc in project_documents(&self.root)? {
            match self.import_document(&doc) {
                Ok(()) => report.documents += 1,
                Err(error) => report.skipped.push((doc.to_string(), error.to_string())),
            }
        }
        let schema_hash = schema_fingerprint(&self.root)?;
        self.index.set_meta("schema_hash", &schema_hash)?;
        Ok(report)
    }

    /// Rebuild text indices while preserving stored embeddings.
    pub fn rebuild_index_preserving_vectors(&mut self) -> Result<RebuildReport> {
        let vectors_before = self.index.vector_count()?;
        let documents = self.rebuild_index()?;
        let vectors_after = self.index.vector_count()?;
        let embeddable_blocks = self.index.embeddable_block_count()?;
        let vector_coverage = if embeddable_blocks == 0 {
            0.0
        } else {
            vectors_after as f64 / embeddable_blocks as f64
        };
        Ok(RebuildReport {
            documents,
            vectors_before,
            vectors_after,
            embeddable_blocks,
            vector_coverage,
        })
    }

    /// Rebuild text indices and re-embed changed chunks through `vectors`.
    ///
    /// Unchanged chunks are skipped by the vector index's content-hash check.
    pub fn rebuild_index_with_vectors<V: VectorIndex>(
        &mut self,
        vectors: &V,
    ) -> Result<RebuildReport> {
        let report = self.rebuild_index_preserving_vectors()?;
        for doc in project_documents(&self.root)? {
            let loaded = self.load_existing(&doc)?;
            self.derive_vectors(vectors, &doc, &loaded.snapshot)?;
        }
        let vectors_after = vectors.len()?;
        let embeddable_blocks = self.index.embeddable_block_count()?;
        Ok(RebuildReport {
            vectors_before: report.vectors_before,
            vectors_after,
            embeddable_blocks,
            vector_coverage: if embeddable_blocks == 0 {
                0.0
            } else {
                vectors_after as f64 / embeddable_blocks as f64
            },
            ..report
        })
    }

    /// Operational summary of the project.
    pub fn summary(&self) -> Result<SummaryReport> {
        let freshness = self.check_freshness()?;
        if !freshness.fresh {
            return Err(Error::StaleIndex(freshness.hint()));
        }
        let files = markdown_files(&self.root)?;
        let directories = files
            .iter()
            .filter_map(|path| path.parent())
            .collect::<HashSet<_>>()
            .len();
        let documents = self.query_scalar("SELECT count(*) AS n FROM documents")?;
        let types = self
            .query_counts(
                "SELECT type_name AS name, count(*) AS n FROM documents
                 WHERE type_name IS NOT NULL GROUP BY type_name ORDER BY type_name",
                "name",
            )?
            .into_iter()
            .map(|(name, documents)| TypeCount { name, documents })
            .collect();
        let properties = self
            .query_counts(
                "SELECT key, count(*) AS n FROM properties GROUP BY key ORDER BY key",
                "key",
            )?
            .into_iter()
            .map(|(key, documents)| PropertyCount { key, documents })
            .collect();
        let tags = self.tag_counts()?;
        let tasks = self.query_scalar("SELECT count(*) AS n FROM blocks WHERE kind = 'task'")?;
        let status = self
            .query_counts(
                "SELECT value AS status, count(*) AS n FROM properties
                 WHERE key = 'status' AND value IS NOT NULL
                 GROUP BY value ORDER BY n DESC, value",
                "status",
            )?
            .into_iter()
            .map(|(status, documents)| StatusCount { status, documents })
            .collect();
        let recent = self
            .index
            .query_sql(
                "SELECT doc_path, title, updated_at FROM documents
                 ORDER BY updated_at DESC, doc_path LIMIT 10",
            )?
            .into_iter()
            .filter_map(|row| {
                Some(RecentDocument {
                    path: row.get("doc_path")?.as_str()?.to_string(),
                    title: row
                        .get("title")
                        .and_then(|value| value.as_str().map(str::to_string)),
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
            .filter(|path| !outgoing.contains(path.as_str()) && !incoming.contains(path.as_str()))
            .count();
        let dead_ends = document_paths
            .iter()
            .filter(|path| !outgoing.contains(path.as_str()))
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

    fn query_counts(&self, sql: &str, key_col: &str) -> Result<Vec<(String, usize)>> {
        Ok(self
            .index
            .query_sql(sql)?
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
        let rows = self.query_sql(sql)?;
        let value = rows
            .first()
            .and_then(|row| row.as_object().and_then(|object| object.values().next()))
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        Ok(usize::try_from(value).unwrap_or(0))
    }

    fn tag_counts(&self) -> Result<Vec<TagCount>> {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let rows = self
            .index
            .query_sql("SELECT doc_path, value, type FROM properties WHERE key = 'tags'")?;
        for row in rows {
            let Some(raw) = row.get("value").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let value = if row.get("type").and_then(serde_json::Value::as_str) == Some("list") {
                serde_json::from_str(raw).unwrap_or(serde_json::Value::String(raw.to_string()))
            } else {
                serde_json::Value::String(raw.to_string())
            };
            let mut tags = HashSet::new();
            collect_strings(&value, &mut tags);
            for tag in tags {
                *counts.entry(tag).or_default() += 1;
            }
        }
        Ok(counts
            .into_iter()
            .map(|(tag, documents)| TagCount { tag, documents })
            .collect())
    }

    /// Diagnose index drift and orphaned state.
    pub fn doctor(&self) -> Result<DoctorReport> {
        let freshness = self.check_freshness()?;
        let vectors = self.index.vector_count()?;
        let embeddable_blocks = self.index.embeddable_block_count()?;
        let audit = self.store.audit(&self.root)?;
        let orphaned_loro = audit.orphaned_loro;
        let orphaned_deltas = audit.orphaned_deltas;
        let stale_temp_files = audit.stale_temp_files;
        let mut issues = Vec::new();
        if !freshness.fresh {
            issues.push(freshness.hint());
        }
        for (items, label) in [
            (&orphaned_loro, "orphaned .loro file(s)"),
            (&orphaned_deltas, "orphaned delta file(s)"),
            (&stale_temp_files, "stale temporary file(s)"),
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
        if vectors == 0 && embeddable_blocks > 0 {
            warnings.push(format!(
                "vector index is empty; run `rebuild` to embed {embeddable_blocks} block(s)"
            ));
        }
        Ok(DoctorReport {
            healthy: issues.is_empty(),
            freshness,
            vectors,
            embeddable_blocks,
            orphaned_loro,
            orphaned_deltas,
            stale_temp_files,
            issues,
            warnings,
        })
    }

    /// Embed blocks whose text has no current content hash.
    ///
    /// Returns the number of chunks whose text changed or was new. Unchanged
    /// chunks are skipped without invoking the embedder.
    pub fn embed_pending<V: VectorIndex>(&mut self, vectors: &V) -> Result<usize> {
        let mut changed = 0usize;
        for doc in project_documents(&self.root)? {
            let loaded = self.load_existing(&doc)?;
            let known = self.index.chunk_hashes(&doc)?;
            for block in loaded
                .snapshot
                .blocks
                .iter()
                .filter(|block| !block.text.trim().is_empty())
            {
                let hash = chunk_hash(&block.text);
                if known.get(block.id.as_str()) != Some(&hash) {
                    changed += 1;
                }
            }
            self.derive_vectors(vectors, &doc, &loaded.snapshot)?;
        }
        Ok(changed)
    }
}

/// Diagnose a project even when loading its schema fails.
///
/// A schema error is itself a doctor finding: report it instead of aborting, so
/// the CLI can still explain what is wrong.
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

/// Hash every type folder's `schema.toml` so the index can notice schema drift,
/// including a comment-only edit.
pub(crate) fn schema_fingerprint(root: &Path) -> Result<String> {
    let folders = discover_types(root)?;
    let mut hasher = blake3::Hasher::new();
    for folder in folders {
        hasher.update(folder.dir.as_bytes());
        let path = root.join(&folder.dir).join("schema.toml");
        let bytes = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
        hasher.update(&bytes);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn collect_strings(value: &serde_json::Value, out: &mut HashSet<String>) {
    match value {
        serde_json::Value::String(value) => {
            out.insert(value.trim_start_matches('#').to_string());
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_strings(item, out);
            }
        }
        _ => {}
    }
}
