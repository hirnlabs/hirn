//! Link extraction from Markdown, for the graph tier.
//!
//! Delegates the syntax to `hyalo-core` (which already handles code fences,
//! inline code, and inert zones) and normalises the targets into graph edges.
//! The extracted shape lives here, in Tier 1, so the graph tier consumes it
//! instead of defining a second copy.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::projection::DocumentSnapshot;
use crate::types::{Block, DocPath, PropertyValue};

/// One extracted link, from the body or from a frontmatter property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedLink {
    /// Wikilink target, or the frontmatter reference value.
    pub target: String,
    /// `#anchor` or `^block-id` fragment, without the leading `#`.
    pub anchor: Option<String>,
    /// `[[target|alias]]` display text.
    pub alias: Option<String>,
    /// Edge type: `LINKS_TO` for wikilinks, `AUTHORED_BY` etc. for frontmatter.
    pub relation: String,
}

/// Extract wikilinks and frontmatter references from a document.
pub fn extract_links(
    frontmatter: &[(String, PropertyValue)],
    blocks: &[Block],
) -> Vec<ExtractedLink> {
    let mut links = Vec::new();
    for block in blocks {
        let mut found = Vec::new();
        hyalo_core::links::extract_links_from_text(&block.text, &mut found);
        for link in found {
            if hyalo_core::links::is_external_target(&link.target) {
                continue;
            }
            links.push(ExtractedLink {
                target: link.target,
                anchor: link.fragment,
                alias: link.label,
                relation: "LINKS_TO".to_string(),
            });
        }
    }
    for (key, value) in frontmatter {
        let relation = key_to_relation(key);
        collect_property_links(value, &relation, &mut links);
    }
    links
}

fn key_to_relation(key: &str) -> String {
    match key {
        "author" => "AUTHORED_BY".to_string(),
        "related" => "RELATED_TO".to_string(),
        "implements" => "IMPLEMENTS".to_string(),
        "parent" => "PARENT_OF".to_string(),
        "tags" => "TAGGED".to_string(),
        other => other.to_uppercase().replace('-', "_"),
    }
}

fn collect_property_links(value: &PropertyValue, relation: &str, out: &mut Vec<ExtractedLink>) {
    match value {
        PropertyValue::String(raw) => {
            if let Some(target) = wikilink_target(raw) {
                out.push(ExtractedLink {
                    target,
                    anchor: None,
                    alias: None,
                    relation: relation.to_string(),
                });
            }
        }
        PropertyValue::List(items) => {
            for item in items {
                collect_property_links(item, relation, out);
            }
        }
        _ => {}
    }
}

/// `[[Target]]` or `[[Target|alias]]` -> `Target`.
///
/// Only explicit `[[wikilinks]]` are extracted as links. Plain strings in
/// frontmatter are properties, not link edges (prevents plain text like
/// `title: Foo` from generating unintended ghost nodes).
fn wikilink_target(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(inner) = trimmed
        .strip_prefix("[[")
        .and_then(|s| s.strip_suffix("]]"))
    {
        let target = inner.split('|').next().unwrap_or(inner);
        let target = target.split('#').next().unwrap_or(target);
        return Some(target.trim().to_string());
    }
    None
}

/// `[[folder/note]]` and `[[note]]` both resolve to a project-relative `.md`.
pub(crate) fn normalize_doc_path(target: &str) -> String {
    let trimmed = target.trim().trim_matches('"');
    if trimmed.ends_with(".md") {
        trimmed.to_string()
    } else {
        format!("{trimmed}.md")
    }
}

/// Every `[[wikilink]]` written in a document's body or frontmatter.
pub fn document_links(snapshot: &DocumentSnapshot) -> Vec<ExtractedLink> {
    extract_links(&snapshot.frontmatter, &snapshot.blocks)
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

/// Rewrite links pointing to `from` in `snapshot` to target `to`.
pub(crate) fn rewrite_snapshot(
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
            let before = value.display_value();
            let after_value = context.value(value);
            let after = after_value.display_value();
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
        rewrite_outside_code(text, |segment| {
            let wikilinks = self.wikilinks(segment);
            self.markdown_links(&wikilinks)
        })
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
                let new_target = rewrite_link_target(target, self.to, self.linker, true);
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
            let (target, fragment) = url
                .split_once('#')
                .map_or((url, None), |(target, fragment)| (target, Some(fragment)));
            if !target.is_empty() && self.target_matches(target) {
                out.push_str(&rewrite_link_target(target, self.to, self.linker, false));
                if let Some(fragment) = fragment {
                    out.push('#');
                    out.push_str(fragment);
                }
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
        let trimmed = target.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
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

fn rewrite_outside_code(text: &str, mut f: impl FnMut(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<&str> = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some(marker) = fence {
            out.push_str(line);
            if trimmed.starts_with(marker) {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fence = Some(if trimmed.starts_with("```") {
                "```"
            } else {
                "~~~"
            });
            out.push_str(line);
            continue;
        }
        let mut rest = line;
        while let Some(tick) = rest.find('`') {
            out.push_str(&f(&rest[..tick]));
            let after_start = &rest[tick..];
            let ticks = after_start.bytes().take_while(|b| *b == b'`').count();
            let delim = &after_start[..ticks];
            if let Some(close) = find_closing_ticks(&after_start[ticks..], ticks) {
                let span_end = ticks + close + ticks;
                out.push_str(&after_start[..span_end]);
                rest = &after_start[span_end..];
            } else {
                out.push_str(delim);
                rest = &after_start[ticks..];
            }
        }
        out.push_str(&f(rest));
    }
    out
}

fn find_closing_ticks(haystack: &str, count: usize) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'`' {
            let run = bytes[idx..].iter().take_while(|b| **b == b'`').count();
            if run == count {
                return Some(idx);
            }
            idx += run;
        } else {
            idx += 1;
        }
    }
    None
}

fn normalize_link_target(target: &str, linker: &DocPath) -> String {
    let target = target.trim().trim_matches(['<', '>']);
    let raw = if target.starts_with('.') {
        format!("{}/{}", linker.parent_dir(), target)
    } else {
        target.to_string()
    };
    DocPath::new(normalize_doc_path(DocPath::new(raw).as_str())).to_string()
}

fn rewrite_link_target(original: &str, to: &DocPath, linker: &DocPath, strip_md: bool) -> String {
    if original.starts_with('/') {
        return format!("/{}", to.as_str());
    }
    if original.starts_with('.') {
        return relative_target(to, linker);
    }
    if strip_md {
        to.as_str().trim_end_matches(".md").to_string()
    } else {
        to.to_string()
    }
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

#[cfg(test)]
mod tests {
    use super::rewrite_snapshot;
    use crate::projection::DocumentSnapshot;
    use crate::types::{Block, BlockId, BlockKind, DocPath};
    use std::collections::HashMap;

    #[test]
    fn link_rewrite_skips_inline_code_and_fenced_blocks() {
        let snapshot = DocumentSnapshot {
            frontmatter: Vec::new(),
            blocks: vec![
                Block::new(
                    BlockId::new("aaaa"),
                    BlockKind::Paragraph,
                    "See [[notes/old]] and `[[notes/old]]` and [x](notes/old.md) and [j](#old) and [[#old]] and [s](notes/old.md#sec) and [b](old.md#sec).",
                ),
                Block::new(
                    BlockId::new("bbbb"),
                    BlockKind::Code,
                    "```md\n[[notes/old]] and [x](notes/old.md)\n```",
                ),
            ],
        };
        let stems = HashMap::from([("old".into(), 1usize)]);
        let (rewritten, changes, _) = rewrite_snapshot(
            &snapshot,
            &DocPath::new("notes/old.md"),
            &DocPath::new("notes/new.md"),
            &DocPath::new("notes/other.md"),
            &stems,
        );
        assert_eq!(changes.len(), 1);
        assert_eq!(
            rewritten.blocks[0].text,
            "See [[notes/new]] and `[[notes/old]]` and [x](notes/new.md) and [j](#old) and [[#old]] and [s](notes/new.md#sec) and [b](notes/new.md#sec)."
        );
        assert_eq!(rewritten.blocks[1].text, snapshot.blocks[1].text);
    }
}
