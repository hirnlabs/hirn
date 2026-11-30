//! Project-wide linting and autofix through the CRDT write path.

use serde::{Deserialize, Serialize};

use super::mutate::coerce_property;
use crate::backend::{DataBackend, project_documents};
use crate::error::{Error, Result};
use crate::tier1::lint::{
    LintFinding, LintSeverity, apply_body_fixes_detailed, body_diagnostics_with_engine,
    create_engine, lint_file_with_engine, schema_fix_actions,
};
use crate::types::DocPath;

/// One lint finding with its file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectLintFinding {
    /// Project-relative path.
    pub doc_path: String,
    /// Rule identifier.
    pub rule: String,
    /// Finding severity.
    pub severity: LintSeverity,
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
            .filter(|finding| finding.severity == LintSeverity::Error)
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

impl DataBackend {
    /// Lint the whole project, selected paths, or one type.
    pub fn lint_project(
        &self,
        paths: &[DocPath],
        type_filter: Option<&str>,
        rule_filter: Option<&str>,
    ) -> Result<LintReport> {
        let docs = self.resolve_lint_docs(paths, type_filter)?;
        let engine = create_engine()?;
        let schema = self.projection.schema.as_ref();
        let mut findings = Vec::new();
        for doc in docs {
            for finding in lint_file_with_engine(&engine, &self.root, &doc, schema)? {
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
        let docs = self.resolve_lint_docs(paths, type_filter)?;
        let schema = self
            .projection
            .schema
            .clone()
            .ok_or_else(|| Error::Schema("no project schema loaded".into()))?;
        let engine = create_engine()?;
        let mut report = LintFixReport {
            applied: apply,
            ..LintFixReport::default()
        };
        for doc in docs {
            let path = doc.to_fs_path(&self.root);
            let source = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
            let diagnostics: Vec<_> =
                body_diagnostics_with_engine(&engine, &doc, &source, Some(&schema))?
                    .into_iter()
                    .filter(|diagnostic| rule_filter.is_none_or(|rule| diagnostic.rule_id == rule))
                    .collect();
            let (body_fixed, applied_rules, conflicts) =
                apply_body_fixes_detailed(&source, &diagnostics)?;
            report.conflicts.extend(
                conflicts
                    .into_iter()
                    .map(|conflict| format!("{doc}: {conflict}")),
            );
            if !applied_rules.is_empty() {
                report.actions.push(LintFixAction {
                    doc_path: doc.to_string(),
                    kind: "body".into(),
                    description: format!(
                        "applied {} body fix(es): {}",
                        applied_rules.len(),
                        applied_rules.join(", ")
                    ),
                });
                report_changed(&mut report, &doc);
                if apply {
                    self.apply_external_edit(&doc, &body_fixed)?;
                    // `apply_external_edit` mutates the CRDT; write the fixed
                    // Markdown back through the normal flush path.
                    self.flush(&doc)?;
                }
            }

            for action in schema_fix_actions(&path, &doc, &schema, &self.root)? {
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
                    kind: action.kind,
                    description: format!(
                        "{}: {} -> {}",
                        action.property,
                        action.old.unwrap_or_else(|| "<missing>".into()),
                        action.new
                    ),
                });
                report_changed(&mut report, &doc);
                if apply {
                    let folder = self
                        .type_for(&doc)
                        .and_then(|name| self.folder_for_type(name.as_str()));
                    let value = coerce_property(folder, &action.property, &action.new, false)?;
                    self.load(&doc)?;
                    self.open_doc(&doc)?.set_property(&action.property, &value)?;
                    self.flush_frontmatter(&doc)?;
                }
            }
        }
        report.changed_files.sort();
        report.changed_files.dedup();
        Ok(report)
    }

    fn resolve_lint_docs(
        &self,
        paths: &[DocPath],
        type_filter: Option<&str>,
    ) -> Result<Vec<DocPath>> {
        let docs = if paths.is_empty() {
            project_documents(&self.root)?
        } else {
            paths.to_vec()
        };
        Ok(docs
            .into_iter()
            .filter(|doc| {
                type_filter.is_none_or(|wanted| {
                    self.type_for(doc)
                        .is_some_and(|name| name.as_str() == wanted)
                })
            })
            .collect())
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
        severity: finding.severity,
        line: finding.line,
        column: finding.column,
        fixable: finding.fixable,
        fix: finding.fix,
        message: finding.message,
    }
}
