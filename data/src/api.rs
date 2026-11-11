//! Public command-level APIs behind the `hirn-data` CLI.
//!
//! The binary is deliberately thin: every command here is a library operation
//! that a desktop app, an agent or the SDK can call directly. Mutations still
//! go through [`DataBackend`] and the single CRDT write path.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use hyalo_core::filter::{PropertyFilter, matches_frontmatter_filters, parse_property_filter};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::backend::{DataBackend, markdown_files};
use crate::error::{Error, Result};
use crate::projection::{DocumentSnapshot, MarkdownProjection};
use crate::search::{SearchNode, parse as parse_search};
use crate::tier1::lint::{LintFinding, LintSeverity};
use crate::tier1::schema::{TypeFolder, discover as discover_types};
use crate::tier3::sqlite::FileFingerprint;
use crate::types::{Block, BlockId, BlockKind, DocPath, PropertyType, PropertyValue};
use crate::vector::VectorIndex;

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

/// Selectors for `find`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindQuery {
    /// Boolean full-text query, in the hyalo/FTS5 grammar.
    pub text: Option<String>,
    /// Hyalo property filters (`status=todo`, `priority>=3`, `!archived`).
    pub properties: Vec<String>,
    /// Tags that must be present.
    pub tags: Vec<String>,
    /// Type folder name.
    pub type_name: Option<String>,
    /// Glob against the project-relative path.
    pub glob: Option<String>,
    /// Maximum hits. `None` uses the caller's default.
    pub limit: Option<usize>,
    /// Return every hit.
    pub all: bool,
    /// Return document paths only.
    pub filenames_only: bool,
}

/// One `find` hit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FindHit {
    /// Project-relative path.
    pub doc_path: String,
    /// Document title, when present.
    pub title: Option<String>,
    /// Type folder, when the document has one.
    pub type_name: Option<String>,
    /// Matching block, for text hits.
    pub block_id: Option<String>,
    /// Matching text or snippet.
    pub text: Option<String>,
    /// BM25 score for text hits.
    pub score: Option<f64>,
}

/// Best block hit for a document after evaluating a boolean search tree.
#[derive(Debug, Clone)]
struct TextHit {
    block_id: Option<String>,
    text: String,
    score: f64,
}

/// A request to create a document from a type schema.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewDocumentRequest {
    /// Type folder name.
    pub type_name: String,
    /// Explicit project-relative path.
    pub path: Option<String>,
    /// Frontmatter values supplied on the command line.
    pub vars: BTreeMap<String, String>,
    /// Optional title.
    pub title: Option<String>,
    /// Fill missing required values and sections with placeholders.
    pub placeholders: bool,
    /// Render but do not write.
    pub dry_run: bool,
}

/// Result of creating or previewing a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewDocumentResult {
    /// Project-relative path that was or would be written.
    pub path: String,
    /// Rendered Markdown.
    pub content: String,
    /// True when the file was written.
    pub created: bool,
}

/// One frontmatter change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetOutcome {
    /// Document changed.
    pub doc_path: String,
    /// Property key.
    pub property: String,
    /// Previous display value.
    pub old: Option<String>,
    /// New display value.
    pub new: String,
}

/// One inbound link rewrite planned by `mv`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkRewrite {
    /// Document containing the link.
    pub doc_path: String,
    /// Block containing the link, when it is in the body.
    pub block_id: Option<String>,
    /// Frontmatter property, when the link is there.
    pub property: Option<String>,
    /// Text before replacement.
    pub before: String,
    /// Text after replacement.
    pub after: String,
}

/// Plan or result of moving one document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveReport {
    /// Source path.
    pub from: String,
    /// Destination path.
    pub to: String,
    /// Inbound link rewrites.
    pub rewrites: Vec<LinkRewrite>,
    /// Ambiguous or skipped link targets.
    pub warnings: Vec<String>,
    /// New type, when the destination changes type folders.
    pub new_type: Option<String>,
    /// True when the move was written.
    pub applied: bool,
}

/// One lint finding with its file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectLintFinding {
    /// Project-relative path.
    pub doc_path: String,
    /// Rule identifier.
    pub rule: String,
    /// `error` or `warn`.
    pub severity: String,
    /// 1-based line.
    pub line: usize,
    /// 1-based column.
    pub column: usize,
    /// Whether a safe autofix is available.
    pub fixable: bool,
    /// Short description of the available fix, when known.
    pub fix: Option<String>,
    /// Human-readable message.
    pub message: String,
}

/// Result of linting a project or a set of paths.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintReport {
    /// Findings, sorted by path then line.
    pub findings: Vec<ProjectLintFinding>,
}

impl LintReport {
    /// Errors and warnings.
    pub fn counts(&self) -> (usize, usize) {
        let errors = self
            .findings
            .iter()
            .filter(|finding| finding.severity == "error")
            .count();
        (errors, self.findings.len() - errors)
    }
}

/// One auto-fix action performed by `lint --fix`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintFixAction {
    /// Project-relative path.
    pub doc_path: String,
    /// Fix kind or rule id.
    pub kind: String,
    /// Human-readable description.
    pub description: String,
}

/// Result of `lint --fix`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintFixReport {
    /// Applied or previewed fixes.
    pub actions: Vec<LintFixAction>,
    /// Documents whose content changed.
    pub changed_files: Vec<String>,
    /// Fixes that were skipped because they overlapped another fix.
    pub conflicts: Vec<String>,
    /// True when changes were written.
    pub applied: bool,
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
        let marked = self.index.file_fingerprints()?;
        let mut report = FreshnessReport::default();
        let mut live = HashSet::new();
        for doc in project_documents(&self.root)? {
            live.insert(doc.as_str().to_string());
            match marked.get(doc.as_str()) {
                None => report.new_files.push(doc.to_string()),
                Some(expected) => {
                    let path = doc.to_fs_path(&self.root);
                    if FileFingerprint::of(&path)? != *expected {
                        report.changed_files.push(doc.to_string());
                    }
                }
            }
        }
        for tracked in marked.keys() {
            if !live.contains(tracked) {
                report.missing_files.push(tracked.clone());
            }
        }
        let indexed = self.index.query_sql("SELECT doc_path FROM documents")?;
        for row in indexed {
            if let Some(doc) = row.get("doc_path").and_then(serde_json::Value::as_str)
                && !live.contains(doc)
            {
                report.orphaned_documents.push(doc.to_string());
            }
        }
        report.new_files.sort();
        report.changed_files.sort();
        report.missing_files.sort();
        report.orphaned_documents.sort();
        let schema_hash = schema_fingerprint(&self.root)?;
        report.schema_changed = self.index.meta("schema_hash")?.as_deref() != Some(&schema_hash);
        report.fresh = report.new_files.is_empty()
            && report.changed_files.is_empty()
            && report.missing_files.is_empty()
            && report.orphaned_documents.is_empty()
            && !report.schema_changed;
        Ok(report)
    }

    /// Fail when the index does not match Tier 1.
    pub fn ensure_fresh(&self) -> Result<()> {
        let freshness = self.check_freshness()?;
        if freshness.fresh {
            Ok(())
        } else {
            Err(Error::Invalid(freshness.hint()))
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

    /// Resolve selectors for a write.
    ///
    /// A concurrent writer can have rewritten a file but not yet committed its
    /// index. Wait briefly for that writer instead of failing the whole
    /// multi-process edit, then fall back to the normal stale-index error.
    pub fn find_for_write(&self, query: &FindQuery) -> Result<Vec<FindHit>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.find(query) {
                Ok(hits) => return Ok(hits),
                Err(error) => {
                    let retry = matches!(&error, Error::Invalid(message) if message.contains("index is stale"));
                    if !retry || Instant::now() >= deadline {
                        return Err(error);
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }

    /// Full-text, property, tag, type and glob search over Tier 3.
    pub fn find(&self, query: &FindQuery) -> Result<Vec<FindHit>> {
        self.ensure_fresh()?;
        let limit = if query.all {
            usize::MAX
        } else {
            query.limit.unwrap_or(20)
        };
        let filters = query
            .properties
            .iter()
            .map(|raw| {
                parse_property_filter(raw).map_err(|error| {
                    Error::Invalid(format!("invalid property filter `{raw}`: {error}"))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let documents = self
            .index
            .query_sql("SELECT doc_path, title, type_name FROM documents ORDER BY doc_path")?;
        let mut candidates: Vec<(String, Option<String>, Option<String>)> = documents
            .into_iter()
            .filter_map(|row| {
                Some((
                    row.get("doc_path")?.as_str()?.to_string(),
                    row.get("title")
                        .and_then(|value| value.as_str().map(str::to_string)),
                    row.get("type_name")
                        .and_then(|value| value.as_str().map(str::to_string)),
                ))
            })
            .collect();

        if let Some(type_name) = &query.type_name {
            candidates.retain(|(_, _, candidate)| candidate.as_deref() == Some(type_name));
        }
        if let Some(glob) = &query.glob {
            candidates.retain(|(path, _, _)| glob_match(glob, path));
        }

        let universe: HashSet<String> =
            candidates.iter().map(|(path, _, _)| path.clone()).collect();
        let (text_matches, mut text_hits) =
            if let Some(text) = query.text.as_deref().filter(|text| !text.trim().is_empty()) {
                let node = parse_search(text).map_err(Error::Invalid)?;
                self.evaluate_text_query(&node, &universe)?
            } else {
                (universe.clone(), HashMap::new())
            };
        if query.text.is_some() {
            candidates.retain(|(path, _, _)| text_matches.contains(path));
        }

        let mut out = Vec::new();
        for (path, title, type_name) in candidates {
            let doc = DocPath::new(&path);
            if !self.matches_properties(&doc, &filters, &query.tags)? {
                continue;
            }
            if query.filenames_only {
                out.push(FindHit {
                    doc_path: path,
                    title,
                    type_name,
                    block_id: None,
                    text: None,
                    score: None,
                });
                if out.len() >= limit {
                    break;
                }
                continue;
            }
            if let Some(hit) = text_hits.remove(&path) {
                out.push(FindHit {
                    doc_path: path,
                    title,
                    type_name,
                    block_id: hit.block_id,
                    text: Some(hit.text),
                    score: Some(hit.score),
                });
            } else {
                out.push(FindHit {
                    doc_path: path,
                    title,
                    type_name,
                    block_id: None,
                    text: None,
                    score: None,
                });
            }
            if out.len() >= limit {
                break;
            }
        }
        out.sort_by(|left, right| {
            left.score
                .unwrap_or(0.0)
                .partial_cmp(&right.score.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.doc_path.cmp(&right.doc_path))
        });
        Ok(out)
    }

    fn evaluate_text_query(
        &self,
        node: &SearchNode,
        universe: &HashSet<String>,
    ) -> Result<(HashSet<String>, HashMap<String, TextHit>)> {
        let mut hits = HashMap::new();
        let matched = self.evaluate_text_node(node, universe, true, &mut hits)?;
        Ok((matched, hits))
    }

    /// Evaluate the hyalo boolean tree over document sets.
    ///
    /// FTS5 has no unary `NOT`, so each leaf is queried separately and the
    /// tree is combined with set algebra. Negated leaves never contribute a
    /// snippet or score.
    fn evaluate_text_node(
        &self,
        node: &SearchNode,
        universe: &HashSet<String>,
        positive: bool,
        hits: &mut HashMap<String, TextHit>,
    ) -> Result<HashSet<String>> {
        match node {
            SearchNode::Term(_) | SearchNode::Prefix(_) | SearchNode::Phrase(_) => {
                let rows = self.query_full_text(&node.fts_leaf(), 100_000)?;
                let mut matched = HashSet::new();
                for hit in rows {
                    let doc = hit.handle.doc_path.to_string();
                    matched.insert(doc.clone());
                    if positive {
                        let candidate = TextHit {
                            block_id: hit.handle.block_id.as_ref().map(ToString::to_string),
                            text: hit.text,
                            score: hit.score,
                        };
                        match hits.get(&doc) {
                            Some(existing) if existing.score <= candidate.score => {}
                            _ => {
                                hits.insert(doc, candidate);
                            }
                        }
                    }
                }
                Ok(matched)
            }
            SearchNode::And(children) => {
                let mut iter = children.iter();
                let Some(first) = iter.next() else {
                    return Ok(universe.clone());
                };
                let mut matched = self.evaluate_text_node(first, universe, positive, hits)?;
                for child in iter {
                    let child_matches = self.evaluate_text_node(child, universe, positive, hits)?;
                    matched.retain(|path| child_matches.contains(path));
                }
                Ok(matched)
            }
            SearchNode::Or(children) => {
                let mut matched = HashSet::new();
                for child in children {
                    matched.extend(self.evaluate_text_node(child, universe, positive, hits)?);
                }
                Ok(matched)
            }
            SearchNode::Not(child) => {
                let excluded = self.evaluate_text_node(child, universe, !positive, hits)?;
                Ok(universe.difference(&excluded).cloned().collect())
            }
        }
    }

    fn matches_properties(
        &self,
        doc: &DocPath,
        filters: &[PropertyFilter],
        tags: &[String],
    ) -> Result<bool> {
        if filters.is_empty() && tags.is_empty() {
            return Ok(true);
        }
        let properties = self.property_values(doc)?;
        Ok(matches_frontmatter_filters(&properties, filters, tags))
    }

    fn property_values(&self, doc: &DocPath) -> Result<IndexMap<String, serde_json::Value>> {
        let rows = self.index.query_sql_params(
            "SELECT key, value, type FROM properties WHERE doc_path = ?1",
            &[serde_json::Value::String(doc.to_string())],
        )?;
        let mut out = IndexMap::new();
        for row in rows {
            let Some(key) = row.get("key").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let kind = row
                .get("type")
                .and_then(serde_json::Value::as_str)
                .and_then(PropertyType::from_schema_kind);
            let raw = row.get("value").cloned().unwrap_or(serde_json::Value::Null);
            let value = match kind {
                Some(PropertyType::List | PropertyType::Map) => raw
                    .as_str()
                    .and_then(|text| serde_json::from_str(text).ok())
                    .unwrap_or(raw),
                Some(PropertyType::Boolean) => match raw.as_str() {
                    Some("1" | "true") => serde_json::Value::Bool(true),
                    Some("0" | "false") => serde_json::Value::Bool(false),
                    _ => raw,
                },
                Some(PropertyType::Number) => raw
                    .as_str()
                    .and_then(|text| text.parse::<f64>().ok())
                    .and_then(serde_json::Number::from_f64)
                    .map(serde_json::Value::Number)
                    .unwrap_or(raw),
                _ => raw,
            };
            out.insert(key.to_string(), value);
        }
        Ok(out)
    }

    /// Operational summary of the project.
    pub fn summary(&self) -> Result<SummaryReport> {
        let freshness = self.check_freshness()?;
        if !freshness.fresh {
            return Err(Error::Invalid(freshness.hint()));
        }
        let files = markdown_files(&self.root)?;
        let mut directories = HashSet::new();
        for path in &files {
            if let Some(parent) = path.parent() {
                directories.insert(parent.to_path_buf());
            }
        }
        let documents = self.query_scalar("SELECT count(*) AS n FROM documents")?;
        let types = self
            .index
            .query_sql(
                "SELECT type_name AS name, count(*) AS n FROM documents
                 WHERE type_name IS NOT NULL GROUP BY type_name ORDER BY type_name",
            )?
            .into_iter()
            .filter_map(|row| {
                Some(TypeCount {
                    name: row.get("name")?.as_str()?.to_string(),
                    documents: usize::try_from(row.get("n")?.as_i64()?).ok()?,
                })
            })
            .collect();
        let properties = self
            .index
            .query_sql("SELECT key, count(*) AS n FROM properties GROUP BY key ORDER BY key")?
            .into_iter()
            .filter_map(|row| {
                Some(PropertyCount {
                    key: row.get("key")?.as_str()?.to_string(),
                    documents: usize::try_from(row.get("n")?.as_i64()?).ok()?,
                })
            })
            .collect();
        let tags = self.tag_counts()?;
        let tasks = self.query_scalar("SELECT count(*) AS n FROM blocks WHERE kind = 'task'")?;
        let status = self
            .index
            .query_sql(
                "SELECT value AS status, count(*) AS n FROM properties
                 WHERE key = 'status' AND value IS NOT NULL
                 GROUP BY value ORDER BY n DESC, value",
            )?
            .into_iter()
            .filter_map(|row| {
                Some(StatusCount {
                    status: row.get("status")?.as_str()?.to_string(),
                    documents: usize::try_from(row.get("n")?.as_i64()?).ok()?,
                })
            })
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
        let mut outgoing: HashSet<String> = HashSet::new();
        let mut incoming: HashSet<String> = HashSet::new();
        for (source, target) in &links {
            outgoing.insert(source.clone());
            incoming.insert(target.clone());
        }
        let document_paths = self
            .index
            .query_sql("SELECT doc_path FROM documents")?
            .into_iter()
            .filter_map(|row| row.get("doc_path")?.as_str().map(str::to_string))
            .collect::<Vec<_>>();
        let orphans = document_paths
            .iter()
            .filter(|path| !outgoing.contains(*path) && !incoming.contains(*path))
            .count();
        let dead_ends = document_paths
            .iter()
            .filter(|path| !outgoing.contains(*path))
            .count();
        Ok(SummaryReport {
            root: self.root.display().to_string(),
            files: files.len(),
            directories: directories.len(),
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
        let mut orphaned_loro = Vec::new();
        let mut orphaned_deltas = Vec::new();
        let mut stale_temp_files = Vec::new();
        let docs_dir = crate::types::ProjectLayout::new(self.root.clone()).docs_dir();
        if docs_dir.exists() {
            let mut stack = vec![docs_dir.clone()];
            while let Some(dir) = stack.pop() {
                for entry in std::fs::read_dir(&dir).map_err(|e| Error::io(&dir, e))? {
                    let entry = entry.map_err(|e| Error::io(&dir, e))?;
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.ends_with(".tmp") {
                        stale_temp_files.push(path.display().to_string());
                    } else if name.ends_with(".delta") {
                        let base = name.split(".loro.").next().unwrap_or(&name).to_string();
                        let parent = path.parent().unwrap_or(Path::new(""));
                        let snapshot = parent.join(format!("{base}.loro"));
                        if !snapshot.exists() {
                            orphaned_deltas.push(path.display().to_string());
                        }
                    } else if let Some(stem) = name.strip_suffix(".loro") {
                        // `.loro` files mirror the Markdown path below
                        // `.hirn/docs`; resolve the corresponding Tier 1 file
                        // against the project root, not the docs directory.
                        let parent = path.parent().unwrap_or(Path::new(""));
                        let relative = parent
                            .strip_prefix(&docs_dir)
                            .map(|relative| relative.join(stem))
                            .unwrap_or_else(|_| Path::new(stem).to_path_buf());
                        let markdown = self.root.join(relative);
                        if !markdown.exists() {
                            orphaned_loro.push(path.display().to_string());
                        }
                    }
                }
            }
        }
        let mut issues = Vec::new();
        if !freshness.fresh {
            issues.push(freshness.hint());
        }
        if !orphaned_loro.is_empty() {
            issues.push(format!("{} orphaned .loro file(s)", orphaned_loro.len()));
        }
        if !orphaned_deltas.is_empty() {
            issues.push(format!("{} orphaned delta file(s)", orphaned_deltas.len()));
        }
        if !stale_temp_files.is_empty() {
            issues.push(format!(
                "{} stale temporary file(s)",
                stale_temp_files.len()
            ));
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

    /// Apply frontmatter property updates to a set of documents.
    pub fn set_properties(
        &mut self,
        docs: &[DocPath],
        updates: &[(String, String)],
        string_mode: bool,
        write: bool,
    ) -> Result<Vec<SetOutcome>> {
        let folders = discover_types(&self.root)?;
        let mut outcomes = Vec::new();
        for doc in docs {
            self.load(doc)?;
            let type_name = self.type_for(doc);
            let folder = type_name.as_ref().and_then(|name| {
                folders
                    .iter()
                    .find(|folder| folder.name.as_str() == name.as_str())
            });
            let snapshot = self.snapshot_of(doc)?;
            for (key, raw) in updates {
                let old = snapshot.property(key).map(value_to_display);
                let value = coerce_property(folder, key, raw, string_mode)?;
                outcomes.push(SetOutcome {
                    doc_path: doc.to_string(),
                    property: key.clone(),
                    old,
                    new: value_to_display(&serde_json::Value::String(raw.clone())),
                });
                self.document(doc)
                    .ok_or_else(|| Error::NotFound(doc.to_string()))?
                    .set_property(key, &value)?;
            }
            if write {
                self.flush_frontmatter(doc)?;
            }
        }
        Ok(outcomes)
    }

    /// Create a document from a type schema.
    pub fn new_document(&mut self, request: &NewDocumentRequest) -> Result<NewDocumentResult> {
        let folders = discover_types(&self.root)?;
        let folder = folders
            .iter()
            .find(|folder| folder.name.as_str() == request.type_name)
            .ok_or_else(|| Error::NotFound(format!("type folder `{}`", request.type_name)))?;
        let mut values: BTreeMap<String, PropertyValue> = BTreeMap::new();
        for (key, raw) in &request.vars {
            values.insert(key.clone(), coerce_property(Some(folder), key, raw, false)?);
        }
        if let Some(title) = &request.title {
            values.insert("title".into(), PropertyValue::String(title.clone()));
        }
        for (key, raw) in &folder.schema.defaults {
            values
                .entry(key.clone())
                .or_insert_with(|| PropertyValue::String(hyalo_core::schema::expand_default(raw)));
        }
        let mut missing = Vec::new();
        for required in &folder.schema.required {
            if values
                .get(required)
                .is_none_or(|value| matches!(value, PropertyValue::Null))
            {
                missing.push(required.clone());
            }
        }
        if !missing.is_empty() && !request.placeholders {
            return Err(Error::Invalid(format!(
                "missing required propert{} for type `{}`: {}",
                if missing.len() == 1 { "y" } else { "ies" },
                request.type_name,
                missing.join(", ")
            )));
        }
        for required in missing {
            let placeholder = folder.schema.properties.get(&required).map_or(
                PropertyValue::String("TBD".into()),
                placeholder_for_property,
            );
            values.insert(required, placeholder);
        }
        if request.placeholders {
            for (key, property) in &folder.schema.properties {
                values
                    .entry(key.clone())
                    .or_insert_with(|| placeholder_for_property(property));
            }
        }

        let path = match request.path.as_deref() {
            Some(path) => {
                let raw = path.trim();
                if raw.contains("..")
                    || Path::new(raw).is_absolute()
                    || raw.starts_with('/')
                    || raw.starts_with('\\')
                {
                    return Err(Error::Invalid(format!(
                        "path `{raw}` escapes the type folder"
                    )));
                }
                let path = DocPath::new(raw);
                let folder_prefix = format!("{}/", folder.dir);
                if folder.dir.is_empty() || path.as_str().starts_with(&folder_prefix) {
                    path
                } else if raw.contains('/') || raw.contains('\\') {
                    return Err(Error::Invalid(format!(
                        "path `{raw}` is outside type folder `{}`",
                        folder.dir
                    )));
                } else {
                    DocPath::new(format!("{}/{}", folder.dir, path.as_str()))
                }
            }
            None => {
                let file_name = render_filename(&self.root, folder, &values)?;
                DocPath::new(format!("{}/{}", folder.dir, file_name))
            }
        };
        if !folder.dir.is_empty()
            && path.as_str() != folder.dir
            && !path.as_str().starts_with(&format!("{}/", folder.dir))
        {
            return Err(Error::Invalid(format!(
                "path `{}` is outside type folder `{}`",
                path, folder.dir
            )));
        }
        let destination = path.to_fs_path(&self.root);
        if destination.exists() {
            return Err(Error::Invalid(format!(
                "destination already exists: {}",
                path.as_str()
            )));
        }

        let mut blocks = Vec::new();
        for section in &folder.schema.required_sections {
            let (level, text) =
                hyalo_core::schema::parse_required_section_entry(section).map_err(Error::Schema)?;
            let mut block = Block::new(
                BlockId::generate(),
                BlockKind::Heading,
                format!("{} {}", "#".repeat(level as usize), text),
            );
            block
                .meta
                .insert("level".into(), serde_json::Value::from(level));
            blocks.push(block);
            if request.placeholders {
                blocks.push(Block::new(BlockId::generate(), BlockKind::Paragraph, "TBD"));
            }
        }
        let snapshot = DocumentSnapshot {
            frontmatter: values.into_iter().collect(),
            blocks,
        };
        let content = self.projection.render(&path, &snapshot, &[])?;
        if request.dry_run {
            return Ok(NewDocumentResult {
                path: path.to_string(),
                content,
                created: false,
            });
        }

        if let Some(parent) = destination.parent()
            && !parent.exists()
        {
            return Err(Error::Invalid(format!(
                "destination directory `{}` does not exist",
                parent.display()
            )));
        }
        let document = crate::tier2::LoroDocument::from_snapshot(&snapshot)?;
        self.open.insert(path.clone(), document);
        // Render, persist the CRDT snapshot and derive the indices through the
        // same path as every other mutation.
        self.persist(&path)?;
        self.open.remove(&path);
        self.projected.remove(&path);
        Ok(NewDocumentResult {
            path: path.to_string(),
            content,
            created: true,
        })
    }

    /// Move one document and rewrite every inbound link.
    ///
    /// `apply == false` returns the plan without touching any file. Ambiguous
    /// bare-stem links are reported in `warnings` and left untouched.
    pub fn move_with_links(
        &mut self,
        from: &DocPath,
        to: &DocPath,
        apply: bool,
    ) -> Result<MoveReport> {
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
        let folders = discover_types(&self.root)?;
        let source_type = self.type_for(from);
        let target_type = folders
            .iter()
            .find(|folder| folder.dir == to.parent_dir())
            .map(|folder| folder.name.clone());
        let new_type = target_type.filter(|target| source_type.as_ref() != Some(target));

        let mut stem_counts: HashMap<String, usize> = HashMap::new();
        let mut files = Vec::new();
        for doc in project_documents(&self.root)? {
            *stem_counts
                .entry(doc.stem().to_ascii_lowercase())
                .or_default() += 1;
            if doc != *from {
                files.push(doc);
            }
        }

        let mut rewrites = Vec::new();
        let mut warnings = Vec::new();
        let mut rewritten_docs = Vec::new();
        for doc in files {
            let path = doc.to_fs_path(&self.root);
            let source = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
            // Prefer the persisted CRDT snapshot: parsing Markdown directly
            // mints fresh block ids, and applying those to the live document
            // would not find the blocks being rewritten.
            let snapshot = self
                .snapshot_readonly(&doc)
                .or_else(|_| self.projection.parse(&doc, &source))?;
            let (rewritten, mut changes, mut doc_warnings) =
                rewrite_snapshot(&snapshot, from, to, &doc, &stem_counts);
            rewrites.append(&mut changes);
            warnings.append(&mut doc_warnings);
            if rewritten != snapshot {
                rewritten_docs.push((doc, rewritten));
            }
        }

        if apply {
            for (doc, rewritten) in rewritten_docs {
                self.load(&doc)?;
                for block in &rewritten.blocks {
                    self.document(&doc)
                        .ok_or_else(|| Error::NotFound(doc.to_string()))?
                        .set_block_text(&block.id, &block.text)?;
                }
                for (key, value) in &rewritten.frontmatter {
                    self.document(&doc)
                        .ok_or_else(|| Error::NotFound(doc.to_string()))?
                        .set_property(key, value)?;
                }
                self.flush(&doc)?;
            }
            self.move_document(from, to, new_type.clone())?;
        }

        Ok(MoveReport {
            from: from.to_string(),
            to: to.to_string(),
            rewrites,
            warnings,
            new_type: new_type.map(|name| name.to_string()),
            applied: apply,
        })
    }

    /// Lint the whole project, selected paths, or one type.
    pub fn lint_project(
        &self,
        paths: &[DocPath],
        type_filter: Option<&str>,
        rule_filter: Option<&str>,
    ) -> Result<LintReport> {
        let docs = if paths.is_empty() {
            markdown_files(&self.root)?
                .into_iter()
                .map(|path| {
                    let relative = path
                        .strip_prefix(&self.root)
                        .map_err(|e| Error::Invalid(e.to_string()))?;
                    Ok(DocPath::new(relative))
                })
                .collect::<Result<Vec<_>>>()?
        } else {
            paths.to_vec()
        };
        let mut findings = Vec::new();
        for doc in docs {
            if let Some(type_filter) = type_filter
                && self
                    .type_for(&doc)
                    .is_none_or(|name| name.as_str() != type_filter)
            {
                continue;
            }
            for finding in self.lint(&doc)? {
                if let Some(rule_filter) = rule_filter
                    && finding.rule != rule_filter
                {
                    continue;
                }
                findings.push(project_finding(&doc, finding));
            }
        }
        findings.sort_by(|left, right| {
            left.doc_path
                .cmp(&right.doc_path)
                .then_with(|| left.line.cmp(&right.line))
                .then_with(|| left.rule.cmp(&right.rule))
        });
        Ok(LintReport { findings })
    }

    /// Apply safe lint fixes through the CRDT write path.
    pub fn lint_fix(
        &mut self,
        paths: &[DocPath],
        type_filter: Option<&str>,
        rule_filter: Option<&str>,
        apply: bool,
    ) -> Result<LintFixReport> {
        let docs = if paths.is_empty() {
            markdown_files(&self.root)?
                .into_iter()
                .map(|path| {
                    let relative = path
                        .strip_prefix(&self.root)
                        .map_err(|e| Error::Invalid(e.to_string()))?;
                    Ok(DocPath::new(relative))
                })
                .collect::<Result<Vec<_>>>()?
        } else {
            paths.to_vec()
        };
        let schema = self
            .projection
            .schema
            .clone()
            .ok_or_else(|| Error::Schema("no project schema loaded".into()))?;
        let folders = discover_types(&self.root)?;
        let mut report = LintFixReport {
            applied: apply,
            ..LintFixReport::default()
        };
        for doc in docs {
            if let Some(type_filter) = type_filter
                && self
                    .type_for(&doc)
                    .is_none_or(|name| name.as_str() != type_filter)
            {
                continue;
            }
            let path = doc.to_fs_path(&self.root);
            let source = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
            let diagnostics: Vec<_> =
                crate::tier1::lint::body_diagnostics(&doc, &source, Some(&schema))?
                    .into_iter()
                    .filter(|diagnostic| rule_filter.is_none_or(|rule| diagnostic.rule_id == rule))
                    .collect();
            let (body_fixed, body_count, conflicts) =
                crate::tier1::lint::apply_body_fixes(&source, &diagnostics)?;
            report.conflicts.extend(
                conflicts
                    .into_iter()
                    .map(|conflict| format!("{}: {conflict}", doc)),
            );
            if body_count > 0 {
                let rules: Vec<String> = diagnostics
                    .iter()
                    .filter(|diagnostic| diagnostic.fix.is_some())
                    .map(|diagnostic| diagnostic.rule_id.clone())
                    .collect();
                report.actions.push(LintFixAction {
                    doc_path: doc.to_string(),
                    kind: "body".into(),
                    description: format!("applied {body_count} body fix(es): {}", rules.join(", ")),
                });
                if apply {
                    self.apply_external_edit(&doc, &body_fixed)?;
                    // `apply_external_edit` mutates the CRDT; write the fixed
                    // Markdown back through the normal flush path.
                    self.flush(&doc)?;
                    report_changed(&mut report, &doc);
                }
            }

            let (_, fix_result) = hyalo_mdlint::schema::lint_file_with_fix(
                &path,
                doc.as_str(),
                &schema,
                hyalo_mdlint::schema::FixMode::DryRun,
                false,
                Some(&self.root),
            )
            .map_err(|e| Error::Parse(format!("schema fix failed: {e}")))?;
            for action in fix_result.actions {
                // The folder already determines the type. Hyalo's infer-type
                // action would add a redundant `type:` property to every
                // document, which also makes a one-file fix look multi-file.
                if action.kind == "infer-type" && self.type_for(&doc).is_some() {
                    continue;
                }
                if let Some(rule_filter) = rule_filter
                    && action.kind != rule_filter
                    && action.property != rule_filter
                {
                    continue;
                }
                report.actions.push(LintFixAction {
                    doc_path: doc.to_string(),
                    kind: action.kind.clone(),
                    description: format!(
                        "{}: {} -> {}",
                        action.property,
                        action.old.unwrap_or_else(|| "<missing>".into()),
                        action.new
                    ),
                });
                if apply {
                    let folder = self.type_for(&doc).and_then(|name| {
                        folders
                            .iter()
                            .find(|folder| folder.name.as_str() == name.as_str())
                    });
                    let value = coerce_property(folder, &action.property, &action.new, false)?;
                    self.load(&doc)?;
                    self.document(&doc)
                        .ok_or_else(|| Error::NotFound(doc.to_string()))?
                        .set_property(&action.property, &value)?;
                    self.flush_frontmatter(&doc)?;
                    report_changed(&mut report, &doc);
                }
            }
        }
        report.changed_files.sort();
        report.changed_files.dedup();
        Ok(report)
    }

    /// Embed blocks whose text has no current content hash.
    ///
    /// Returns the number of chunks whose text changed or was new. Unchanged
    /// chunks are skipped without invoking the embedder.
    pub fn embed_pending<V: VectorIndex>(&mut self, vectors: &V) -> Result<usize> {
        let mut changed = 0usize;
        for doc in project_documents(&self.root)? {
            let loaded = self.load_existing(&doc)?;
            let known = crate::tier3::sqlite::read_chunk_hashes(&self.index, &doc)?;
            for block in loaded
                .snapshot
                .blocks
                .iter()
                .filter(|block| !block.text.trim().is_empty())
            {
                let hash = crate::tier3::vector::chunk_hash(&block.text);
                if known.get(block.id.as_str()) != Some(&hash) {
                    changed += 1;
                }
            }
            self.derive_vectors(vectors, &doc, &loaded.snapshot)?;
        }
        Ok(changed)
    }
}

fn report_changed(report: &mut LintFixReport, doc: &DocPath) {
    if !report.changed_files.iter().any(|path| path == doc.as_str()) {
        report.changed_files.push(doc.to_string());
    }
}

fn project_finding(doc: &DocPath, finding: LintFinding) -> ProjectLintFinding {
    ProjectLintFinding {
        doc_path: doc.to_string(),
        rule: finding.rule,
        severity: match finding.severity {
            LintSeverity::Error => "error".into(),
            LintSeverity::Warn => "warn".into(),
        },
        line: finding.line,
        column: finding.column,
        fixable: finding.fixable,
        fix: finding.fix,
        message: finding.message,
    }
}

fn rewrite_snapshot(
    snapshot: &DocumentSnapshot,
    from: &DocPath,
    to: &DocPath,
    linker: &DocPath,
    stem_counts: &HashMap<String, usize>,
) -> (DocumentSnapshot, Vec<LinkRewrite>, Vec<String>) {
    let mut rewritten = snapshot.clone();
    let mut changes = Vec::new();
    let mut warnings = Vec::new();
    {
        let mut context = LinkRewriteContext {
            from,
            to,
            linker,
            stem_counts,
            warnings: &mut warnings,
        };
        for block in &mut rewritten.blocks {
            let before = block.text.clone();
            let after = context.text(&before);
            if before != after {
                changes.push(LinkRewrite {
                    doc_path: linker.to_string(),
                    block_id: Some(block.id.to_string()),
                    property: None,
                    before,
                    after: after.clone(),
                });
                block.text = after;
            }
        }
        for (key, value) in &mut rewritten.frontmatter {
            let before = value_to_display(value);
            let after_value = context.value(value);
            let after = value_to_display(&after_value);
            if before != after {
                changes.push(LinkRewrite {
                    doc_path: linker.to_string(),
                    block_id: None,
                    property: Some(key.clone()),
                    before,
                    after,
                });
                *value = after_value;
            }
        }
    }
    (rewritten, changes, warnings)
}

struct LinkRewriteContext<'a> {
    from: &'a DocPath,
    to: &'a DocPath,
    linker: &'a DocPath,
    stem_counts: &'a HashMap<String, usize>,
    warnings: &'a mut Vec<String>,
}

impl LinkRewriteContext<'_> {
    fn value(&mut self, value: &PropertyValue) -> PropertyValue {
        match value {
            PropertyValue::String(raw) => PropertyValue::String(self.text(raw)),
            PropertyValue::List(items) => {
                PropertyValue::List(items.iter().map(|item| self.value(item)).collect())
            }
            other => other.clone(),
        }
    }

    fn text(&mut self, text: &str) -> String {
        let wikilinks = self.wikilinks(text);
        self.markdown_links(&wikilinks)
    }

    fn wikilinks(&mut self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("[[") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let Some(end) = after.find("]]") else {
                out.push_str(&rest[start..]);
                return out;
            };
            let inner = &after[..end];
            let (target_part, alias) = inner
                .split_once('|')
                .map_or((inner, None), |(target, alias)| (target, Some(alias)));
            let (target, fragment) = target_part
                .split_once('#')
                .map_or((target_part, None), |(target, fragment)| {
                    (target, Some(fragment))
                });
            if self.target_matches(target) {
                let new_target = new_wikilink_target(target, self.to, self.linker);
                out.push_str("[[");
                out.push_str(&new_target);
                if let Some(fragment) = fragment {
                    out.push('#');
                    out.push_str(fragment);
                }
                if let Some(alias) = alias {
                    out.push('|');
                    out.push_str(alias);
                }
                out.push_str("]]");
            } else {
                out.push_str("[[");
                out.push_str(inner);
                out.push_str("]]");
            }
            rest = &after[end + 2..];
        }
        out.push_str(rest);
        out
    }

    fn markdown_links(&mut self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("](") {
            out.push_str(&rest[..start + 2]);
            let after = &rest[start + 2..];
            let Some(end) = after.find(')') else {
                out.push_str(after);
                return out;
            };
            let inner = &after[..end];
            let (url, title) = match inner.find(char::is_whitespace) {
                Some(index) => (&inner[..index], Some(&inner[index..])),
                None => (inner, None),
            };
            let url = url.trim_matches(['<', '>']);
            if self.target_matches(url) {
                out.push_str(&new_markdown_target(url, self.to, self.linker));
                if let Some(title) = title {
                    out.push_str(title);
                }
            } else {
                out.push_str(inner);
            }
            out.push(')');
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        out
    }

    fn target_matches(&mut self, target: &str) -> bool {
        let trimmed = target.trim().trim_start_matches('#');
        if trimmed.is_empty() {
            return false;
        }
        let normalized = normalize_link_target(trimmed, self.linker);
        if normalized.eq_ignore_ascii_case(self.from.as_str()) {
            return true;
        }
        let bare = trimmed
            .split('#')
            .next()
            .unwrap_or(trimmed)
            .trim_end_matches(".md");
        if !bare.contains('/') && bare.eq_ignore_ascii_case(self.from.stem()) {
            let count = self
                .stem_counts
                .get(&bare.to_ascii_lowercase())
                .copied()
                .unwrap_or(0);
            if count > 1 {
                self.warnings.push(format!(
                    "ambiguous link target `{target}` in `{}`; left unchanged",
                    self.linker
                ));
                return false;
            }
            return true;
        }
        false
    }
}

fn normalize_link_target(target: &str, linker: &DocPath) -> String {
    let target = target.trim().trim_matches(['<', '>']);
    let raw = if target.starts_with('.') {
        format!("{}/{}", linker.parent_dir(), target)
    } else {
        target.to_string()
    };
    let mut doc = DocPath::new(raw);
    if !doc.as_str().to_ascii_lowercase().ends_with(".md") {
        doc = DocPath::new(format!("{}.md", doc.as_str()));
    }
    doc.to_string()
}

fn new_wikilink_target(original: &str, to: &DocPath, linker: &DocPath) -> String {
    if original.starts_with('/') {
        return format!("/{}", to.as_str());
    }
    if original.starts_with('.') {
        return relative_target(to, linker);
    }
    to.as_str().trim_end_matches(".md").to_string()
}

fn new_markdown_target(original: &str, to: &DocPath, linker: &DocPath) -> String {
    if original.starts_with('/') {
        return format!("/{}", to.as_str());
    }
    if original.starts_with('.') {
        return relative_target(to, linker);
    }
    to.to_string()
}

fn relative_target(to: &DocPath, linker: &DocPath) -> String {
    let from_parts: Vec<&str> = linker
        .parent_dir()
        .split('/')
        .filter(|p| !p.is_empty())
        .collect();
    let to_parts: Vec<&str> = to.as_str().split('/').collect();
    let mut shared = 0;
    while shared < from_parts.len()
        && shared + 1 < to_parts.len()
        && from_parts[shared] == to_parts[shared]
    {
        shared += 1;
    }
    let mut parts = Vec::new();
    parts.extend(std::iter::repeat_n("..", from_parts.len() - shared));
    parts.extend(to_parts[shared..].iter().copied());
    let joined = parts.join("/");
    if joined.starts_with('.') {
        joined
    } else {
        format!("./{joined}")
    }
}

/// Fingerprint the discovered schema files, not just their parsed values, so a
fn project_documents(root: &Path) -> Result<Vec<DocPath>> {
    markdown_files(root)?
        .into_iter()
        .map(|path| {
            path.strip_prefix(root)
                .map(DocPath::new)
                .map_err(|e| Error::Invalid(e.to_string()))
        })
        .collect()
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

fn value_to_display(value: &impl DisplayableValue) -> String {
    value.display_value()
}

trait DisplayableValue {
    fn display_value(&self) -> String;
}

impl DisplayableValue for serde_json::Value {
    fn display_value(&self) -> String {
        match self {
            serde_json::Value::String(value) => value.clone(),
            serde_json::Value::Null => String::new(),
            other => other.to_string(),
        }
    }
}

impl DisplayableValue for PropertyValue {
    fn display_value(&self) -> String {
        match self {
            PropertyValue::Null => String::new(),
            PropertyValue::String(value) => value.clone(),
            other => serde_json::to_string(&other.to_sql()).unwrap_or_default(),
        }
    }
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

fn glob_match(pattern: &str, text: &str) -> bool {
    fn inner(pattern: &[u8], text: &[u8]) -> bool {
        if pattern.is_empty() {
            return text.is_empty();
        }
        match pattern[0] {
            b'*' => inner(&pattern[1..], text) || (!text.is_empty() && inner(pattern, &text[1..])),
            b'?' => !text.is_empty() && inner(&pattern[1..], &text[1..]),
            byte => !text.is_empty() && text[0] == byte && inner(&pattern[1..], &text[1..]),
        }
    }
    inner(pattern.as_bytes(), text.as_bytes())
}

fn placeholder_for_property(property: &crate::tier1::schema::RawProperty) -> PropertyValue {
    match property
        .kind
        .as_deref()
        .and_then(PropertyType::from_schema_kind)
    {
        Some(PropertyType::List) => PropertyValue::List(Vec::new()),
        Some(PropertyType::Map) => PropertyValue::Map(serde_json::Map::new()),
        Some(PropertyType::Boolean) => PropertyValue::Bool(false),
        Some(PropertyType::Number) => PropertyValue::Number(0.0),
        _ if property.kind.as_deref() == Some("enum") => property
            .values
            .first()
            .map_or(PropertyValue::String("TBD".into()), |value| {
                PropertyValue::String(value.clone())
            }),
        _ => PropertyValue::String("TBD".into()),
    }
}

fn coerce_property(
    folder: Option<&TypeFolder>,
    key: &str,
    raw: &str,
    force_string: bool,
) -> Result<PropertyValue> {
    if force_string {
        return Ok(PropertyValue::String(raw.to_string()));
    }
    let kind = folder
        .and_then(|folder| folder.schema.properties.get(key))
        .and_then(|property| property.kind.as_deref())
        .and_then(PropertyType::from_schema_kind);
    Ok(match kind {
        Some(PropertyType::Boolean) => PropertyValue::Bool(matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "true" | "yes" | "1" | "on"
        )),
        Some(PropertyType::Number) => PropertyValue::Number(
            raw.trim()
                .parse()
                .map_err(|_| Error::Invalid(format!("`{raw}` is not a number for `{key}`")))?,
        ),
        Some(PropertyType::List) | Some(PropertyType::Map) => {
            let json: serde_json::Value = if raw.trim_start().starts_with('[') {
                serde_json::from_str(raw)
                    .map_err(|e| Error::Invalid(format!("invalid list for `{key}`: {e}")))?
            } else {
                serde_json::Value::Array(
                    raw.split(',')
                        .map(|item| serde_json::Value::String(item.trim().to_string()))
                        .collect(),
                )
            };
            PropertyValue::from_json(&json)
        }
        _ => PropertyValue::String(raw.to_string()),
    })
}

fn render_filename(
    root: &Path,
    folder: &TypeFolder,
    values: &BTreeMap<String, PropertyValue>,
) -> Result<String> {
    let template = folder
        .schema
        .filename
        .clone()
        .unwrap_or_else(|| "{slug}.md".to_string());
    // hyalo-core owns placeholder syntax and validation. It does not expose a
    // renderer, so render the validated tokens here with the same vocabulary.
    hyalo_core::filename_template::FilenameTemplate::parse(&template)
        .map_err(|error| Error::Invalid(format!("invalid filename template: {error}")))?;
    let title = values.get("title").map(value_to_display);
    let slug = values
        .get("slug")
        .map(value_to_display)
        .filter(|slug| !slug.is_empty())
        .or_else(|| title.as_deref().map(slugify))
        .filter(|slug| !slug.is_empty())
        .unwrap_or_else(|| "untitled".to_string());
    let date = hyalo_core::schema::expand_default("$today");
    let n = next_sequence(root, &folder.dir, &template)?;
    let mut rendered = template.replace("{slug}", &slug).replace("{date}", &date);
    while let Some(start) = rendered.find("{n") {
        let Some(end) = rendered[start..].find('}') else {
            break;
        };
        let spec = &rendered[start + 2..start + end];
        let width = spec
            .strip_prefix(":0")
            .and_then(|width| width.parse::<usize>().ok())
            .unwrap_or(0);
        let number = if width == 0 {
            n.to_string()
        } else {
            format!("{n:0width$}")
        };
        rendered.replace_range(start..start + end + 1, &number);
    }
    if rendered.contains('{') || rendered.contains('}') {
        return Err(Error::Invalid(format!(
            "unresolved filename placeholder in `{template}`"
        )));
    }
    Ok(rendered)
}

fn next_sequence(root: &Path, folder: &str, template: &str) -> Result<usize> {
    if !template.contains("{n") {
        return Ok(1);
    }
    // Templates are filenames. If one contains a directory, scan that parent
    // relative to the project root.
    let mut parts: Vec<&str> = template.split('/').collect();
    let file_template = parts.pop().unwrap_or(template);
    let scan = if parts.is_empty() {
        root.join(folder)
    } else {
        root.join(folder).join(parts.join("/"))
    };
    if !scan.exists() {
        return Ok(1);
    }
    let mut max = 0usize;
    for entry in std::fs::read_dir(&scan).map_err(|e| Error::io(&scan, e))? {
        let entry = entry.map_err(|e| Error::io(&scan, e))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(number) = sequence_in_filename(&name, file_template) {
            max = max.max(number);
        }
    }
    Ok(max + 1)
}

/// Match a rendered filename against a template and extract `{n}`.
///
/// Supports `{n}`, `{n:0W}`, `{slug}` and `{date}`. The matcher is deliberately
/// small: it only needs to answer "does this file belong to the sequence and
/// what number did it use", not to validate every hyalo template rule.
fn sequence_in_filename(name: &str, template: &str) -> Option<usize> {
    fn matches(pattern: &[u8], text: &[u8], number: &mut Option<usize>) -> bool {
        if pattern.is_empty() {
            return text.is_empty();
        }
        if pattern[0] != b'{' {
            return !text.is_empty()
                && pattern[0] == text[0]
                && matches(&pattern[1..], &text[1..], number);
        }
        let Some(close) = pattern.iter().position(|byte| *byte == b'}') else {
            return false;
        };
        let Ok(token) = std::str::from_utf8(&pattern[1..close]) else {
            return false;
        };
        let rest = &pattern[close + 1..];
        if token == "n" || token.starts_with("n:0") {
            let digits = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
            if digits == 0 {
                return false;
            }
            let Ok(parsed) = std::str::from_utf8(&text[..digits]).unwrap_or("").parse() else {
                return false;
            };
            let previous = number.replace(parsed);
            if matches(rest, &text[digits..], number) {
                return true;
            }
            *number = previous;
            return false;
        }
        let (allowed, minimum): (fn(u8) -> bool, usize) = match token {
            "slug" => (
                |byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_',
                1,
            ),
            "date" => (|byte| byte.is_ascii_digit() || byte == b'-', 4),
            _ => return false,
        };
        let length = text.iter().take_while(|byte| allowed(**byte)).count();
        length >= minimum && matches(rest, &text[length..], number)
    }
    let mut number = None;
    if matches(template.as_bytes(), name.as_bytes(), &mut number) {
        number
    } else {
        None
    }
}

fn slugify(value: &str) -> String {
    let mut slug = String::new();
    let mut dash = false;
    for character in value.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            slug.push(character);
            dash = false;
        } else if !dash && !slug.is_empty() {
            slug.push('-');
            dash = true;
        }
    }
    slug.trim_matches('-').to_string()
}
