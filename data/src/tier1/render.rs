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
        if linked_blocks.contains(&block.id.as_str()) {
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
            if let Some(marker) = trimmed.get(..2)
                && matches!(marker, "- " | "* " | "+ ")
                && matches!(
                    trimmed.get(2..6),
                    Some("[ ] ") | Some("[x] ") | Some("[X] ")
                )
            {
                let after = trimmed.get(6..).unwrap_or_default();
                return format!("{marker}{wanted} {after}");
            }
            format!("- {wanted} {}", block.text)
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
