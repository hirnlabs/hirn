//! Tier 1 — canonical Markdown parsing, rendering, links, schema, and linting.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;

use crate::error::{Error, Result};
use crate::types::{Block, BlockId, BlockKind, DocumentSnapshot, PropertyValue};

pub mod links;
pub mod lint;
pub mod render;
pub mod schema;

/// Parse a Markdown document into frontmatter and blocks using `hyalo-core` framing.
pub fn parse_document(source: &str) -> Result<DocumentSnapshot> {
    let (body, properties) = parse_frame_and_props(source, true)?;
    let frontmatter = properties
        .into_iter()
        .map(|(key, value)| (key, PropertyValue::from_json(&value)))
        .collect();

    let (mut blocks, anchor_map) = parse_blocks_with_anchors(&body);
    let ids: Vec<(BlockId, bool)> = {
        let mut occurrences = HashMap::new();
        let mut seen = HashSet::new();
        blocks
            .iter()
            .enumerate()
            .map(|(idx, block)| {
                let det = next_deterministic_id(&mut occurrences, block);
                if let Some(explicit) = anchor_map.get(&idx)
                    && seen.insert(explicit.clone())
                {
                    (explicit.clone(), true)
                } else {
                    (det, false)
                }
            })
            .collect()
    };
    for (block, (id, anchored)) in blocks.iter_mut().zip(ids) {
        block.id = id;
        if anchored {
            block
                .meta
                .insert("anchored".into(), serde_json::Value::Bool(true));
        }
    }
    Ok(DocumentSnapshot {
        frontmatter,
        blocks,
    })
}

pub(crate) fn parse_frame_and_props(
    source: &str,
    strict_yaml: bool,
) -> Result<(String, IndexMap<String, serde_json::Value>)> {
    let frame = hyalo_core::frontmatter::DocumentFrame::parse(source)
        .map_err(|e| Error::Parse(e.to_string()))?;
    let properties = match frame.yaml(source.as_bytes()) {
        Some(yaml) => match std::str::from_utf8(yaml) {
            Ok(text) => match hyalo_core::frontmatter::parse_yaml_map(text) {
                Ok(map) => map,
                Err(e) if strict_yaml => return Err(Error::Parse(e.to_string())),
                Err(_) => IndexMap::new(),
            },
            Err(e) if strict_yaml => {
                return Err(Error::Parse(format!("frontmatter is not UTF-8: {e}")));
            }
            Err(_) => IndexMap::new(),
        },
        None => IndexMap::new(),
    };
    let body = frame.body(source.as_bytes()).unwrap_or_default();
    Ok((String::from_utf8_lossy(body).into_owned(), properties))
}

pub(crate) fn fence_marker(line: &str) -> Option<&'static str> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("```") {
        Some("```")
    } else if trimmed.starts_with("~~~") {
        Some("~~~")
    } else {
        None
    }
}

pub(crate) fn next_deterministic_id<'a>(
    occurrences: &mut HashMap<(&'a str, &'a str), usize>,
    block: &'a Block,
) -> BlockId {
    let key = (block.kind.as_str(), block.text.as_str());
    let occ = *occurrences.entry(key).and_modify(|n| *n += 1).or_insert(0);
    BlockId::deterministic(key.0, key.1, occ)
}

/// Split a Markdown body into blocks at blank-line boundaries, keeping fences and headings discrete.
fn parse_blocks_with_anchors(body: &str) -> (Vec<Block>, HashMap<usize, BlockId>) {
    let mut blocks = Vec::new();
    let mut anchors = HashMap::new();
    let mut current: Vec<&str> = Vec::new();
    let mut fence: Option<&str> = None;

    let flush = |current: &mut Vec<&str>, blocks: &mut Vec<Block>| {
        if current.is_empty() {
            return;
        }
        let text = current.join("\n");
        blocks.push(classify_block(&text));
        current.clear();
    };

    for line in body.lines() {
        let trimmed = line.trim_start();
        if let Some(marker) = fence {
            current.push(line);
            if trimmed.starts_with(marker) {
                fence = None;
                flush(&mut current, &mut blocks);
            }
            continue;
        }
        if let Some(id_str) = line
            .trim()
            .strip_prefix("<!-- ^")
            .and_then(|s| s.strip_suffix("-->"))
            .map(str::trim)
        {
            flush(&mut current, &mut blocks);
            if !id_str.is_empty() && !blocks.is_empty() {
                anchors.insert(blocks.len() - 1, BlockId::new(id_str));
            }
            continue;
        }
        if let Some(marker) = fence_marker(trimmed) {
            flush(&mut current, &mut blocks);
            fence = Some(marker);
            current.push(line);
            continue;
        }
        if trimmed.is_empty() {
            flush(&mut current, &mut blocks);
            continue;
        }
        if is_atx_heading(trimmed) {
            flush(&mut current, &mut blocks);
            current.push(line);
            flush(&mut current, &mut blocks);
            continue;
        }
        current.push(line);
    }
    flush(&mut current, &mut blocks);
    (blocks, anchors)
}

fn is_atx_heading(line: &str) -> bool {
    let level = line.chars().take_while(|c| *c == '#').count();
    (1..=6).contains(&level) && line[level..].starts_with(' ')
}

fn classify_block(text: &str) -> Block {
    let mut block = Block::new(BlockId::generate(), BlockKind::Paragraph, text.to_string());
    let first = text.lines().next().unwrap_or("");

    if is_atx_heading(first) {
        let level = first.chars().take_while(|c| *c == '#').count();
        block.kind = BlockKind::Heading;
        block
            .meta
            .insert("level".into(), serde_json::Value::from(level));
    } else if fence_marker(first).is_some() {
        block.kind = BlockKind::Code;
        let info = first.trim_matches(|c| c == '`' || c == '~').trim();
        if !info.is_empty() {
            block
                .meta
                .insert("language".into(), serde_json::Value::from(info));
        }
    } else if first.starts_with('>') {
        block.kind = BlockKind::Quote;
    } else if let Some(checked) = task_state(first) {
        block.kind = BlockKind::Task;
        block
            .meta
            .insert("checked".into(), serde_json::Value::from(checked));
    } else if is_list_item(first) {
        block.kind = BlockKind::ListItem;
    } else if first.trim().chars().all(|c| matches!(c, '-' | '*' | '_')) && first.trim().len() >= 3
    {
        block.kind = BlockKind::ThematicBreak;
    } else if first.trim_start().starts_with('|') {
        block.kind = BlockKind::Table;
    }
    block
}

fn task_state(line: &str) -> Option<bool> {
    let rest = line.trim_start().strip_prefix(['-', '*', '+'])?.trim_start();
    if rest.starts_with("[ ]") {
        Some(false)
    } else if rest.starts_with("[x]") || rest.starts_with("[X]") {
        Some(true)
    } else {
        None
    }
}

fn is_list_item(line: &str) -> bool {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix(['-', '*', '+']) {
        return rest.starts_with(' ');
    }
    let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && trimmed[digits..].starts_with(['.', ')'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_after_fenced_code_with_blank_line_attaches_to_paragraph() {
        let md = "```rust\nlet a = 1;\n\nlet b = 2;\n```\n\nAfter fence.\n<!-- ^p1 -->\n";
        let doc = parse_document(md).unwrap();
        assert_eq!(doc.blocks.len(), 2);
        assert_eq!(doc.blocks[0].kind, BlockKind::Code);
        assert_eq!(doc.blocks[1].text, "After fence.");
        assert_eq!(doc.blocks[1].id, BlockId::new("p1"));
    }

    #[test]
    fn anchor_comment_inside_fenced_code_stays_literal() {
        let md = "```markdown\n<!-- ^fake -->\n```\n";
        let doc = parse_document(md).unwrap();
        assert_eq!(doc.blocks.len(), 1);
        assert_eq!(doc.blocks[0].kind, BlockKind::Code);
        assert!(doc.blocks[0].text.contains("<!-- ^fake -->"));
        assert_ne!(doc.blocks[0].id, BlockId::new("fake"));
    }

    #[test]
    fn anchor_after_unspaced_atx_heading_and_paragraph() {
        let md = "# H1\nPara\n<!-- ^p2 -->\n";
        let doc = parse_document(md).unwrap();
        assert_eq!(doc.blocks.len(), 2);
        assert_eq!(doc.blocks[0].kind, BlockKind::Heading);
        assert_eq!(doc.blocks[1].kind, BlockKind::Paragraph);
        assert_eq!(doc.blocks[1].text, "Para");
        assert_eq!(doc.blocks[1].id, BlockId::new("p2"));
    }

    #[test]
    fn duplicate_explicit_anchor_falls_back_to_deterministic_id() {
        let md = "First.\n<!-- ^dup -->\n\nSecond.\n<!-- ^dup -->\n";
        let doc = parse_document(md).unwrap();
        assert_eq!(doc.blocks.len(), 2);
        assert_eq!(doc.blocks[0].id, BlockId::new("dup"));
        assert_eq!(
            doc.blocks[1].id,
            BlockId::deterministic("paragraph", "Second.", 0)
        );
    }

    #[test]
    fn is_anchored_set_only_for_accepted_explicit_anchors() {
        let md = "Anchored.\n<!-- ^a1 -->\n\nPlain.\n\nDuplicate.\n<!-- ^a1 -->\n";
        let doc = parse_document(md).unwrap();
        assert_eq!(doc.blocks.len(), 3);
        assert!(doc.blocks[0].is_anchored());
        assert_eq!(doc.blocks[0].id, BlockId::new("a1"));
        assert!(!doc.blocks[1].is_anchored());
        assert!(!doc.blocks[2].is_anchored());
        assert_eq!(
            doc.blocks[2].id,
            BlockId::deterministic("paragraph", "Duplicate.", 0)
        );
    }
}
