//! Document linting through `hyalo-mdlint`.
//!
//! Three passes matching `hyalo lint`:
//! 1. Schema: frontmatter against `schema.toml` (`hyalo_mdlint::schema::lint_file_with_fix`).
//! 2. Body: mdbook-lint plus `HYALO001`/`HYALO002` (`HyaloLintEngine::lint_body`).
//! 3. Frontmatter HYALO rules: `HYALO003`, `HYALO004`, `HYALO007`.

use std::path::Path;

use hyalo_core::schema::{PropertyConstraint, SchemaConfig};
use hyalo_mdlint::config::LintConfig;
use hyalo_mdlint::engine::HyaloLintEngine;
use hyalo_mdlint::schema::{FixAction, FixMode, Severity};
use hyalo_mdlint::{DiagSeverity, Diagnostic};
use indexmap::IndexMap;

use crate::error::{Error, Result};
use crate::tier1::parse_frame_and_props;
use crate::types::DocPath;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LintFinding {
    pub rule: String,
    pub severity: LintSeverity,
    pub line: usize,
    pub column: usize,
    pub fixable: bool,
    pub fix: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LintSeverity {
    Error,
    Warn,
}

impl std::fmt::Display for LintSeverity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Error => f.write_str("error"),
            Self::Warn => f.write_str("warn"),
        }
    }
}

pub(crate) fn create_engine() -> Result<HyaloLintEngine> {
    HyaloLintEngine::create().map_err(|e| Error::Parse(format!("lint engine unavailable: {e}")))
}

pub(crate) fn schema_fix_actions(
    path: &Path,
    doc: &DocPath,
    schema: &SchemaConfig,
    root: &Path,
) -> Result<Vec<FixAction>> {
    let (_, fix_result) = hyalo_mdlint::schema::lint_file_with_fix(
        path,
        doc.as_str(),
        schema,
        FixMode::DryRun,
        false,
        Some(root),
    )
    .map_err(|e| Error::Parse(format!("schema fix failed: {e}")))?;
    Ok(fix_result.actions)
}

pub(crate) fn schema_violations(
    path: &Path,
    doc: &DocPath,
    schema: &SchemaConfig,
) -> Result<Vec<String>> {
    let result = hyalo_mdlint::schema::lint_file(path, doc.as_str(), schema, false)
        .map_err(|e| Error::Parse(format!("schema lint failed: {e}")))?;
    Ok(result
        .violations
        .into_iter()
        .map(|violation| format!("{}: {}", doc.as_str(), violation.message))
        .collect())
}

/// Lint a Markdown file on disk; returns empty findings when the file is missing.
pub fn lint_file(
    root: &Path,
    doc: &DocPath,
    schema: Option<&SchemaConfig>,
) -> Result<Vec<LintFinding>> {
    lint_file_with_engine(&create_engine()?, root, doc, schema)
}

pub(crate) fn lint_file_with_engine(
    engine: &HyaloLintEngine,
    root: &Path,
    doc: &DocPath,
    schema: Option<&SchemaConfig>,
) -> Result<Vec<LintFinding>> {
    let path = doc.to_fs_path(root);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let source = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
    lint_source_with_engine(engine, doc, &path, &source, schema)
}

#[cfg(test)]
pub fn lint_source(
    doc: &DocPath,
    path: &Path,
    source: &str,
    schema: Option<&SchemaConfig>,
) -> Result<Vec<LintFinding>> {
    lint_source_with_engine(&create_engine()?, doc, path, source, schema)
}

pub(crate) fn lint_source_with_engine(
    engine: &HyaloLintEngine,
    doc: &DocPath,
    path: &Path,
    source: &str,
    schema: Option<&SchemaConfig>,
) -> Result<Vec<LintFinding>> {
    let mut findings = Vec::new();

    if let Some(schema) = schema {
        let (result, fix_result) = hyalo_mdlint::schema::lint_file_with_fix(
            path,
            doc.as_str(),
            schema,
            FixMode::DryRun,
            false,
            None,
        )
        .map_err(|e| Error::Parse(format!("schema lint failed: {e}")))?;
        let folder_typed = schema.bind.type_for(doc.as_str()).is_some();
        findings.extend(result.violations.into_iter().map(|violation| {
            let rule = violation
                .kind
                .unwrap_or("schema")
                .trim_start_matches("schema/")
                .to_string();
            let matched = fix_result.actions.iter().find(|action| {
                !(action.kind == "infer-type" && folder_typed)
                    && (action.kind == rule
                        || (!action.property.is_empty()
                            && violation.message.contains(&action.property)))
            });
            LintFinding {
                rule,
                severity: match violation.severity {
                    Severity::Error => LintSeverity::Error,
                    Severity::Warn => LintSeverity::Warn,
                },
                line: 1,
                column: 1,
                fixable: matched.is_some(),
                fix: matched.map(|action| {
                    format!(
                        "{}: {} -> {}",
                        action.property,
                        action.old.as_deref().unwrap_or("<missing>"),
                        action.new
                    )
                }),
                message: violation.message,
            }
        }));
    }

    let config = LintConfig::default();
    let filter: Vec<String> = Vec::new();
    let (body, properties) = parse_frame_and_props(source, false)?;

    let diagnostics = lint_body_with_engine(engine, doc, &body, &properties, schema)?;
    push_diagnostics(&mut findings, diagnostics);

    push_diagnostics(
        &mut findings,
        engine.lint_frontmatter_hyalo003(doc.as_str(), &properties, &config, &filter, false),
    );
    push_diagnostics(
        &mut findings,
        engine.lint_frontmatter_hyalo007(doc.as_str(), &properties, &config, &filter, false),
    );

    let datetime_pairs = datetime_pairs(schema, &properties);
    push_diagnostics(
        &mut findings,
        engine.lint_frontmatter_hyalo004(doc.as_str(), &datetime_pairs, &config, &filter, false),
    );

    Ok(findings)
}

pub(crate) fn body_diagnostics_with_engine(
    engine: &HyaloLintEngine,
    doc: &DocPath,
    source: &str,
    schema: Option<&SchemaConfig>,
) -> Result<Vec<Diagnostic>> {
    let (body, properties) = parse_frame_and_props(source, false)?;
    lint_body_with_engine(engine, doc, &body, &properties, schema)
}

fn lint_body_with_engine(
    engine: &HyaloLintEngine,
    doc: &DocPath,
    body: &str,
    properties: &IndexMap<String, serde_json::Value>,
    schema: Option<&SchemaConfig>,
) -> Result<Vec<Diagnostic>> {
    let config = LintConfig::default();
    let filter: Vec<String> = Vec::new();
    let status = properties.get("status").and_then(serde_json::Value::as_str);
    engine
        .lint_body(
            body,
            doc.as_str(),
            status,
            schema.is_some_and(|schema| {
                schema
                    .types
                    .values()
                    .any(|t| t.properties.contains_key("status"))
            }),
            &config,
            &filter,
        )
        .map_err(|e| Error::Parse(format!("body lint failed: {e}")))
}

/// Apply non-overlapping body fixes (Error wins over Warn on overlap).
/// Returns `(fixed_source, applied_rule_ids, conflicts)`.
pub(crate) fn apply_body_fixes_detailed(
    source: &str,
    diagnostics: &[Diagnostic],
) -> Result<(String, Vec<String>, Vec<String>)> {
    let frame = hyalo_core::frontmatter::DocumentFrame::parse(source)
        .map_err(|e| Error::Parse(e.to_string()))?;
    let body_offset = frame.body_offset();
    let mut candidates: Vec<(u8, usize, usize, &str, &str)> = diagnostics
        .iter()
        .filter_map(|diagnostic| {
            let fix = diagnostic.fix.as_ref()?;
            let rank = match diagnostic.severity {
                DiagSeverity::Error => 0,
                DiagSeverity::Warn => 1,
            };
            Some((
                rank,
                fix.start,
                fix.end,
                fix.replacement.as_str(),
                diagnostic.rule_id.as_str(),
            ))
        })
        .collect();
    candidates.sort_by_key(|(rank, start, end, _, _)| (*rank, *start, *end));

    let mut accepted: Vec<(usize, usize, &str, &str)> = Vec::new();
    let mut conflicts = Vec::new();
    for (_, start, end, replacement, rule) in candidates {
        let abs_start = body_offset.saturating_add(start);
        let abs_end = body_offset.saturating_add(end);
        let valid = start <= end
            && abs_end <= source.len()
            && source.is_char_boundary(abs_start)
            && source.is_char_boundary(abs_end);
        let overlaps = accepted
            .iter()
            .any(|(acc_start, acc_end, _, _)| spans_overlap(abs_start, abs_end, *acc_start, *acc_end));
        if !valid || overlaps {
            conflicts.push(format!(
                "{rule} fix at bytes {start}..{end} overlaps another fix"
            ));
            continue;
        }
        accepted.push((abs_start, abs_end, replacement, rule));
    }

    let applied_rules: Vec<String> = accepted
        .iter()
        .map(|(_, _, _, rule)| (*rule).to_string())
        .collect();
    accepted.sort_by_key(|(start, end, _, _)| (std::cmp::Reverse(*start), std::cmp::Reverse(*end)));
    let mut out = source.to_string();
    for (start, end, replacement, _) in &accepted {
        out.replace_range(*start..*end, replacement);
    }
    Ok((out, applied_rules, conflicts))
}

fn spans_overlap(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    (a_start < b_end && b_start < a_end)
        || (a_start == a_end && b_start == b_end && a_start == b_start)
        || (a_start == a_end && b_start <= a_start && a_start < b_end)
        || (b_start == b_end && a_start <= b_start && b_start < a_end)
}

fn push_diagnostics(findings: &mut Vec<LintFinding>, diagnostics: Vec<Diagnostic>) {
    findings.extend(diagnostics.into_iter().map(|diagnostic| LintFinding {
        fix: diagnostic.fix.as_ref().map(|fix| {
            format!(
                "replace bytes {}..{} with `{}`",
                fix.start, fix.end, fix.replacement
            )
        }),
        rule: diagnostic.rule_id,
        severity: match diagnostic.severity {
            DiagSeverity::Error => LintSeverity::Error,
            DiagSeverity::Warn => LintSeverity::Warn,
        },
        line: diagnostic.line,
        column: diagnostic.column,
        fixable: diagnostic.fix.is_some(),
        message: diagnostic.message,
    }));
}

fn datetime_pairs<'a>(
    schema: Option<&SchemaConfig>,
    properties: &'a IndexMap<String, serde_json::Value>,
) -> Vec<(&'a str, &'a str, bool)> {
    let Some(schema) = schema else {
        return Vec::new();
    };
    let mut keys: Vec<(&str, bool)> = Vec::new();
    for type_schema in schema.types.values() {
        for (key, constraint) in &type_schema.properties {
            match constraint {
                PropertyConstraint::DateTime => keys.push((key.as_str(), false)),
                PropertyConstraint::DateTimeTz => keys.push((key.as_str(), true)),
                _ => {}
            }
        }
    }
    keys.sort_unstable();
    keys.dedup();
    keys.into_iter()
        .filter_map(|(key, is_tz)| {
            properties
                .get_key_value(key)
                .and_then(|(stored_key, value)| {
                    value
                        .as_str()
                        .map(|value| (stored_key.as_str(), value, is_tz))
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::apply_body_fixes_detailed;
    use hyalo_mdlint::{DiagFix, DiagSeverity, Diagnostic};

    #[test]
    fn error_fix_wins_over_overlapping_warn_fix() {
        let source = "hello world\n";
        let diagnostics = vec![
            Diagnostic {
                rule_id: "WARN01".into(),
                rule_name: "warn-rule".into(),
                severity: DiagSeverity::Warn,
                line: 1,
                column: 1,
                message: "warn".into(),
                fix: Some(DiagFix {
                    description: "replace all".into(),
                    start: 0,
                    end: 11,
                    replacement: "warn-replace".into(),
                }),
            },
            Diagnostic {
                rule_id: "ERR01".into(),
                rule_name: "err-rule".into(),
                severity: DiagSeverity::Error,
                line: 1,
                column: 7,
                message: "error".into(),
                fix: Some(DiagFix {
                    description: "replace word".into(),
                    start: 6,
                    end: 11,
                    replacement: "hirn".into(),
                }),
            },
        ];
        let (fixed, applied, conflicts) = apply_body_fixes_detailed(source, &diagnostics).unwrap();
        assert_eq!(fixed, "hello hirn\n");
        assert_eq!(applied.len(), 1);
        assert_eq!(conflicts.len(), 1);
        assert!(conflicts[0].contains("WARN01"));
    }

    #[test]
    fn zero_length_inserts_and_bad_char_boundaries_are_caught() {
        let source = "héllo\n";
        let diagnostics = vec![
            Diagnostic {
                rule_id: "INS1".into(),
                rule_name: "ins1".into(),
                severity: DiagSeverity::Error,
                line: 1,
                column: 1,
                message: "ins1".into(),
                fix: Some(DiagFix {
                    description: "ins1".into(),
                    start: 0,
                    end: 0,
                    replacement: "a".into(),
                }),
            },
            Diagnostic {
                rule_id: "INS2".into(),
                rule_name: "ins2".into(),
                severity: DiagSeverity::Warn,
                line: 1,
                column: 1,
                message: "ins2".into(),
                fix: Some(DiagFix {
                    description: "ins2".into(),
                    start: 0,
                    end: 0,
                    replacement: "b".into(),
                }),
            },
            Diagnostic {
                rule_id: "BADUTF8".into(),
                rule_name: "bad".into(),
                severity: DiagSeverity::Warn,
                line: 1,
                column: 2,
                message: "bad".into(),
                fix: Some(DiagFix {
                    description: "bad".into(),
                    start: 2,
                    end: 3,
                    replacement: "x".into(),
                }),
            },
        ];
        let (fixed, applied, conflicts) = apply_body_fixes_detailed(source, &diagnostics).unwrap();
        assert_eq!(fixed, "ahéllo\n");
        assert_eq!(applied.len(), 1);
        assert_eq!(conflicts.len(), 2);
    }
}
