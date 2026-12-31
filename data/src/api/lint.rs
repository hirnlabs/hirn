//! Project-wide linting and autofix through the CRDT write path.

use serde::{Deserialize, Serialize};

use super::mutate::coerce_property;
use crate::backend::{DataBackend, project_documents};
use crate::error::{Error, Result};
use crate::tier1::lint::{
    apply_body_fixes_detailed, body_diagnostics_with_engine, create_engine, lint_file_with_engine,
    schema_fix_actions,
};
pub use crate::tier1::lint::{LintFinding, LintSeverity};
use crate::types::DocPath;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectLintFinding {
    pub doc_path: String,
    #[serde(flatten)]
    pub finding: LintFinding,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintReport {
    pub findings: Vec<ProjectLintFinding>,
}

impl LintReport {
    /// Returns `(errors, warnings)`.
    pub fn counts(&self) -> (usize, usize) {
        let errors = self
            .findings
            .iter()
            .filter(|f| f.finding.severity == LintSeverity::Error)
            .count();
        (errors, self.findings.len() - errors)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintFixAction {
    pub doc_path: String,
    pub kind: String,
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintFixReport {
    pub actions: Vec<LintFixAction>,
    pub changed_files: Vec<String>,
    pub conflicts: Vec<String>,
    pub applied: bool,
}

impl DataBackend {
    pub fn lint_project(
        &self,
        paths: &[DocPath],
        type_filter: Option<&str>,
        rule_filter: Option<&str>,
    ) -> Result<LintReport> {
        let docs = self.resolve_lint_docs(paths, type_filter)?;
        let engine = create_engine()?;
        let schema = self.schema.as_ref();
        let mut findings = Vec::new();
        for doc in docs {
            for finding in lint_file_with_engine(&engine, &self.root, &doc, schema)? {
                if let Some(rule_filter) = rule_filter
                    && finding.rule != rule_filter
                {
                    continue;
                }
                findings.push(ProjectLintFinding {
                    doc_path: doc.to_string(),
                    finding,
                });
            }
        }
        findings.sort_by(|left, right| {
            left.doc_path
                .cmp(&right.doc_path)
                .then_with(|| left.finding.line.cmp(&right.finding.line))
                .then_with(|| left.finding.rule.cmp(&right.finding.rule))
        });
        Ok(LintReport { findings })
    }

    pub fn lint_fix(
        &mut self,
        paths: &[DocPath],
        type_filter: Option<&str>,
        rule_filter: Option<&str>,
        apply: bool,
    ) -> Result<LintFixReport> {
        let docs = self.resolve_lint_docs(paths, type_filter)?;
        let schema = self
            .schema
            .clone()
            .ok_or_else(|| Error::Schema("no project schema loaded".into()))?;
        let engine = create_engine()?;
        let mut report = LintFixReport {
            applied: apply,
            ..LintFixReport::default()
        };
        for doc in docs {
            let was_open = self.open.contains_key(&doc);
            let path = doc.to_fs_path(&self.root);
            let source = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
            let diagnostics: Vec<_> =
                body_diagnostics_with_engine(&engine, &doc, &source, Some(&schema))?
                    .into_iter()
                    .filter(|d| rule_filter.is_none_or(|rule| d.rule_id == rule))
                    .collect();
            let (body_fixed, applied_rules, conflicts) =
                apply_body_fixes_detailed(&source, &diagnostics)?;
            report
                .conflicts
                .extend(conflicts.into_iter().map(|c| format!("{doc}: {c}")));
            let mut changed = false;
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
                changed = true;
                if apply {
                    self.apply_external_edit(&doc, &body_fixed)?;
                    self.flush(&doc)?;
                }
            }

            let doc_type = self.type_for(&doc);
            let folder = doc_type
                .as_ref()
                .and_then(|name| self.folder_for_type(name.as_str()));
            let mut pending_props = Vec::new();
            for action in schema_fix_actions(&path, &doc, &schema, &self.root)? {
                // Skip infer-type when the folder already determines the type.
                if action.kind == "infer-type" && doc_type.is_some() {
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
                changed = true;
                if apply {
                    let value = coerce_property(folder, &action.property, &action.new, false)?;
                    pending_props.push((action.property, value));
                }
            }
            if apply && !pending_props.is_empty() {
                self.load(&doc)?;
                {
                    let document = self.open_doc(&doc)?;
                    for (key, value) in &pending_props {
                        document.set_property(key, value)?;
                    }
                }
                self.flush_frontmatter(&doc)?;
            }
            if changed {
                report.changed_files.push(doc.to_string());
            }
            if apply && !was_open {
                self.release(&doc);
            }
        }
        report.changed_files.sort();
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
        let Some(wanted) = type_filter else {
            return Ok(docs);
        };
        Ok(docs
            .into_iter()
            .filter(|doc| {
                self.load_existing(doc)
                    .map(|loaded| loaded.type_name)
                    .unwrap_or_else(|_| self.type_for(doc))
                    .is_some_and(|name| name.as_str() == wanted)
            })
            .collect())
    }
}
