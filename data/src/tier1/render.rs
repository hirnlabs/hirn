//! Markdown rendering of a [`DocumentSnapshot`] to CommonMark + GFM with YAML frontmatter.

use hyalo_core::frontmatter::emit_yaml_map;
use indexmap::IndexMap;

use crate::error::{Error, Result};
use crate::types::{Block, BlockKind, DocumentSnapshot};

/// Render `snapshot` to Markdown. Emits `<!-- ^id -->` anchors only for ids in `linked_blocks`.
pub fn render_document(snapshot: &DocumentSnapshot, linked_blocks: &[&str]) -> Result<String> {
    let mut out = String::new();

    if !snapshot.frontmatter.is_empty() {
        let map: IndexMap<String, serde_json::Value> = snapshot
            .frontmatter
            .iter()
            .map(|(key, value)| (key.clone(), value.to_sql()))
            .collect();
        let yaml = emit_yaml_map(&map).map_err(|e| Error::Parse(e.to_string()))?;
        let yaml = compact_sequences(&yaml);
        out.push_str("---\n");
        out.push_str(yaml.trim_end());
        out.push_str("\n---\n\n");
    }

    for (index, block) in snapshot.blocks.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&render_block(block));
        out.push('\n');
        if linked_blocks.contains(&block.id.as_str()) || block.is_anchored() {
            out.push_str(&format!("\n{}\n", block.anchor()));
        }
    }
    Ok(out)
}

fn render_block(block: &Block) -> String {
    match &block.kind {
        BlockKind::Task => {
            let checked = block.task_checked().unwrap_or(false);
            let wanted = if checked { "[x]" } else { "[ ]" };
            let trimmed = block.text.trim_start();
            let indent = &block.text[..block.text.len() - trimmed.len()];
            if let Some(marker) = trimmed.get(..2)
                && matches!(marker, "- " | "* " | "+ ")
                && matches!(
                    trimmed.get(2..6),
                    Some("[ ] ") | Some("[x] ") | Some("[X] ")
                )
            {
                let after = trimmed.get(6..).unwrap_or_default();
                return format!("{indent}{marker}{wanted} {after}");
            }
            format!("{indent}- {wanted} {trimmed}")
        }
        _ => block.text.clone(),
    }
}

/// Pull indented YAML sequences flush under their key (`key:\n- item`).
fn compact_sequences(yaml: &str) -> String {
    let lines: Vec<&str> = yaml.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        out.push(line.to_string());
        let is_key_line = !line.starts_with([' ', '\t', '-']) && line.trim_end().ends_with(':');
        index += 1;
        if is_key_line {
            while index < lines.len() {
                let candidate = lines[index];
                if candidate.starts_with("  ") && candidate.trim_start().starts_with("- ") {
                    out.push(candidate[2..].to_string());
                    index += 1;
                } else {
                    break;
                }
            }
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::render_document;
    use crate::tier1::parse_document;
    use crate::types::{Block, BlockId, BlockKind, DocumentSnapshot, PropertyValue};

    #[test]
    fn renders_anchored_blocks_without_linked_blocks() {
        let md = "Keep this anchor.\n<!-- ^keep1 -->\n\nPlain block.\n";
        let snapshot = parse_document(md).unwrap();
        let rendered = render_document(&snapshot, &[]).unwrap();
        assert!(rendered.contains("<!-- ^keep1 -->"), "{rendered}");
        assert_eq!(rendered.matches("<!-- ^").count(), 1, "{rendered}");
    }

    #[test]
    fn indented_tasks_preserve_leading_indentation() {
        let mut block = Block::new(BlockId::new("t1"), BlockKind::Task, "  - [ ] nested");
        block
            .meta
            .insert("checked".into(), serde_json::Value::Bool(false));
        let unchecked = DocumentSnapshot {
            frontmatter: vec![],
            blocks: vec![block.clone()],
        };
        assert_eq!(render_document(&unchecked, &[]).unwrap(), "  - [ ] nested\n");

        block
            .meta
            .insert("checked".into(), serde_json::Value::Bool(true));
        let checked = DocumentSnapshot {
            frontmatter: vec![],
            blocks: vec![block],
        };
        assert_eq!(render_document(&checked, &[]).unwrap(), "  - [x] nested\n");
    }

    #[test]
    fn renders_integral_numbers_without_decimal_and_preserves_floats() {
        let snapshot = DocumentSnapshot {
            frontmatter: vec![
                ("priority".into(), PropertyValue::Number(3.0)),
                ("score".into(), PropertyValue::Number(3.5)),
            ],
            blocks: vec![],
        };
        let rendered = render_document(&snapshot, &[]).unwrap();
        assert!(rendered.contains("priority: 3\n"), "{rendered}");
        assert!(!rendered.contains("priority: 3.0"), "{rendered}");
        assert!(rendered.contains("score: 3.5\n"), "{rendered}");
    }
}
