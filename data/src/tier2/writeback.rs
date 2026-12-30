//! Write-back: CRDT edits reach disk atomically (preserving the body verbatim
//! on frontmatter-only edits), and external edits merge into Loro ops.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;

use crate::diff::{BlockOp, diff_blocks, myers_kept};
use crate::error::{Error, Result};
use crate::tier1::{parse_document, render::render_document};
use crate::types::{Block, BlockId, DocumentSnapshot};

use super::doc::{LoroDocument, loro_value};

/// Write bytes to `path` via a uniquely named temporary file, fsync, and rename.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "hirn".to_string());
    let tmp = parent.join(format!(".{name}.{}.tmp", nanoid::nanoid!(8)));
    {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)
            .map_err(|e| Error::io(&tmp, e))?;
        file.write_all(bytes).map_err(|e| Error::io(&tmp, e))?;
        file.sync_all().map_err(|e| Error::io(&tmp, e))?;
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        Error::io(path, e)
    })?;
    Ok(())
}

/// Render a document to Markdown, keeping the body byte-identical on frontmatter-only edits.
pub fn prepare_document(
    previous_source: Option<&str>,
    snapshot: &DocumentSnapshot,
    linked_blocks: &[&str],
) -> Result<String> {
    let rendered = render_document(snapshot, linked_blocks)?;
    let contents = previous_source
        .and_then(|source| {
            let previous = parse_document(source).ok()?;
            let blocks_unchanged = linked_blocks.is_empty()
                && previous.blocks.len() == snapshot.blocks.len()
                && previous
                    .blocks
                    .iter()
                    .zip(&snapshot.blocks)
                    .all(|(old, new)| blocks_equal(old, new));
            if !blocks_unchanged {
                return None;
            }
            if previous.frontmatter == snapshot.frontmatter {
                Some(source.to_string())
            } else {
                Some(splice_frontmatter(source, &rendered))
            }
        })
        .unwrap_or(rendered);
    Ok(contents)
}

/// Write a document, keeping the body byte-identical on frontmatter-only edits.
#[cfg(test)]
pub fn write_document(
    path: &Path,
    previous_source: Option<&str>,
    snapshot: &DocumentSnapshot,
    linked_blocks: &[&str],
) -> Result<String> {
    let contents = prepare_document(previous_source, snapshot, linked_blocks)?;
    write_atomic(path, contents.as_bytes())?;
    Ok(contents)
}

/// Replace the leading frontmatter block of `source` (through its closing `---` line)
/// with the one from `rendered`. Falls back to `rendered` if either lacks frontmatter.
fn splice_frontmatter(source: &str, rendered: &str) -> String {
    let Some(rendered_end) = frontmatter_end(rendered) else {
        return rendered.to_string();
    };
    let Some(source_end) = frontmatter_end(source) else {
        return rendered.to_string();
    };
    let frontmatter = &rendered[..rendered_end];
    let body = &source[source_end..];
    if source.starts_with("---\r\n") {
        let frontmatter = frontmatter.replace("\r\n", "\n").replace('\n', "\r\n");
        let mut out = String::with_capacity(frontmatter.len() + body.len());
        out.push_str(&frontmatter);
        out.push_str(body);
        out
    } else {
        let mut out = String::with_capacity(frontmatter.len() + body.len());
        out.push_str(frontmatter);
        out.push_str(body);
        out
    }
}

fn frontmatter_end(source: &str) -> Option<usize> {
    let rest = source.strip_prefix("---")?;
    let mut offset = if rest.starts_with('\n') {
        4
    } else if rest.starts_with("\r\n") {
        5
    } else {
        return None;
    };
    for line in source[offset..].split_inclusive('\n') {
        offset += line.len();
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Some(offset);
        }
    }
    None
}

/// Ingest an externally edited Markdown file into `document`, optionally using
/// `base_source` for a three-way merge against unflushed Loro edits.
pub fn apply_external_edit(
    document: &LoroDocument,
    base_source: Option<&str>,
    source: &str,
) -> Result<()> {
    apply_external_edit_impl(document, base_source, source, false).map(|_| ())
}

/// Ingest an already-parsed external Markdown snapshot into `document`.
pub(crate) fn apply_external_snapshot(
    document: &LoroDocument,
    parsed: &DocumentSnapshot,
) -> Result<()> {
    let current = document.snapshot()?;
    apply_snapshot(document, &current, None, parsed)
}

/// Same as [`apply_external_edit`], also returning the block-level diff ops.
#[cfg(test)]
pub(crate) fn apply_external_edit_ops(
    document: &LoroDocument,
    base_source: Option<&str>,
    source: &str,
) -> Result<Vec<BlockOp>> {
    Ok(apply_external_edit_impl(document, base_source, source, true)?.unwrap_or_default())
}

fn apply_external_edit_impl(
    document: &LoroDocument,
    base_source: Option<&str>,
    source: &str,
    with_ops: bool,
) -> Result<Option<Vec<BlockOp>>> {
    let parsed = parse_document(source)?;
    let base = base_source.and_then(|src| parse_document(src).ok());
    let current = document.snapshot()?;
    let ops = with_ops.then(|| {
        let old: Vec<String> = current.blocks.iter().map(|b| b.text.clone()).collect();
        let new: Vec<String> = parsed.blocks.iter().map(|b| b.text.clone()).collect();
        diff_blocks(&old, &new)
    });
    apply_snapshot(document, &current, base.as_ref(), &parsed)?;
    Ok(ops)
}

fn blocks_equal(left: &Block, right: &Block) -> bool {
    left.kind == right.kind && left.text == right.text && left.meta == right.meta
}

fn block_bigrams(s: &str) -> (HashMap<(char, char), usize>, usize) {
    let mut counts: HashMap<(char, char), usize> = HashMap::new();
    let mut total = 0usize;
    let mut chars = s.chars();
    let Some(mut prev) = chars.next() else {
        return (counts, 0);
    };
    for next in chars {
        *counts.entry((prev, next)).or_insert(0) += 1;
        total += 1;
        prev = next;
    }
    (counts, total)
}

/// Sørensen–Dice similarity over character bigram multisets.
fn block_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let (counts_a, total_a) = block_bigrams(a);
    let (counts_b, total_b) = block_bigrams(b);
    if total_a == 0 || total_b == 0 {
        return 0.0;
    }
    let intersection: usize = counts_a
        .iter()
        .filter_map(|(bigram, &count_a)| counts_b.get(bigram).map(|&count_b| count_a.min(count_b)))
        .sum();
    (2.0 * intersection as f64) / ((total_a + total_b) as f64)
}

/// Match `new` blocks to `old` blocks by explicit anchor id, Myers LCS + exact-text
/// moves, and gap-bounded positional pairing.
fn match_blocks(old: &[Block], new: &[Block]) -> Vec<Option<usize>> {
    let mut used_old = vec![false; old.len()];
    let mut result: Vec<Option<usize>> = vec![None; new.len()];

    for (j, new_block) in new.iter().enumerate() {
        if let Some(i) = old
            .iter()
            .position(|o| o.id == new_block.id)
            .filter(|&i| !used_old[i])
        {
            used_old[i] = true;
            result[j] = Some(i);
        }
    }

    let unclaimed_old: Vec<usize> = (0..old.len()).filter(|&i| !used_old[i]).collect();
    let unclaimed_new: Vec<usize> = (0..new.len()).filter(|&j| result[j].is_none()).collect();
    let old_texts: Vec<&str> = unclaimed_old.iter().map(|&i| old[i].text.as_str()).collect();
    let new_texts: Vec<&str> = unclaimed_new.iter().map(|&j| new[j].text.as_str()).collect();
    for (oi, nj) in myers_kept(&old_texts, &new_texts) {
        let (i, j) = (unclaimed_old[oi], unclaimed_new[nj]);
        used_old[i] = true;
        result[j] = Some(i);
    }

    for (j, new_block) in new.iter().enumerate() {
        if result[j].is_none()
            && let Some(i) = (0..old.len()).find(|&i| !used_old[i] && old[i].text == new_block.text)
        {
            used_old[i] = true;
            result[j] = Some(i);
        }
    }

    let mut anchors: Vec<(usize, usize)> = Vec::new();
    let mut last_old = 0usize;
    for (j, matched) in result.iter().enumerate() {
        if let Some(i) = *matched
            && i >= last_old
        {
            anchors.push((i, j));
            last_old = i + 1;
        }
    }
    anchors.push((old.len(), new.len()));

    let (mut prev_old, mut prev_new) = (0usize, 0usize);
    for (next_old, next_new) in anchors {
        let gap_old: Vec<usize> = (prev_old..next_old).filter(|&i| !used_old[i]).collect();
        let gap_new: Vec<usize> = (prev_new..next_new)
            .filter(|&j| result[j].is_none())
            .collect();
        let mut candidates: Vec<(usize, usize, f64)> = Vec::new();
        for &i in &gap_old {
            for &j in &gap_new {
                let sim = block_similarity(&old[i].text, &new[j].text);
                if sim >= 0.5 {
                    candidates.push((i, j, sim));
                }
            }
        }
        candidates.sort_by(|a, b| {
            b.2.partial_cmp(&a.2)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
                .then_with(|| a.1.cmp(&b.1))
        });
        for (i, j, _) in candidates {
            if !used_old[i] && result[j].is_none() {
                used_old[i] = true;
                result[j] = Some(i);
            }
        }
        prev_old = next_old + 1;
        prev_new = next_new + 1;
    }

    result
}

fn insert_block_id(
    block: &Block,
    explicit: bool,
    used_ids: &mut HashSet<BlockId>,
) -> BlockId {
    let id = if explicit && !used_ids.contains(&block.id) {
        block.id.clone()
    } else {
        BlockId::generate()
    };
    used_ids.insert(id.clone());
    id
}

fn apply_snapshot(
    document: &LoroDocument,
    current: &DocumentSnapshot,
    base: Option<&DocumentSnapshot>,
    parsed: &DocumentSnapshot,
) -> Result<()> {
    let mut used_cur = vec![false; current.blocks.len()];
    let mut desired: Vec<(BlockId, Block, bool)> = Vec::new();
    let mut used_ids: HashSet<BlockId> = HashSet::new();
    let is_explicit: Vec<bool> = parsed.blocks.iter().map(Block::is_anchored).collect();

    let cur_for_parsed = match_blocks(&current.blocks, &parsed.blocks);
    let base_ctx = base.map(|base| {
        let base_for_parsed = match_blocks(&base.blocks, &parsed.blocks);
        let base_for_cur = match_blocks(&base.blocks, &current.blocks);
        let cur_by_base: HashMap<usize, usize> = base_for_cur
            .iter()
            .enumerate()
            .filter_map(|(ci, bi)| bi.map(|bi| (bi, ci)))
            .collect();
        for (ci, cur_block) in current.blocks.iter().enumerate() {
            if base_for_cur[ci].is_none() {
                used_ids.insert(cur_block.id.clone());
            }
        }
        (base, base_for_parsed, base_for_cur, cur_by_base)
    });

    for (j, parsed_block) in parsed.blocks.iter().enumerate() {
        if let Some((base, base_for_parsed, _, cur_by_base)) = &base_ctx
            && let Some(bi) = base_for_parsed[j]
        {
            let externally_unchanged = blocks_equal(parsed_block, &base.blocks[bi]);
            if let Some(&ci) = cur_by_base.get(&bi).filter(|&&ci| !used_cur[ci]) {
                used_cur[ci] = true;
                let cur_block = &current.blocks[ci];
                used_ids.insert(cur_block.id.clone());
                let chosen = if externally_unchanged {
                    cur_block.clone()
                } else {
                    parsed_block.clone()
                };
                desired.push((cur_block.id.clone(), chosen, !externally_unchanged));
                continue;
            }
            // Deleted locally in Loro and untouched on disk: keep it deleted.
            if externally_unchanged {
                continue;
            }
        }
        if let Some(ci) = cur_for_parsed[j].filter(|&ci| !used_cur[ci]) {
            used_cur[ci] = true;
            let cur_block = &current.blocks[ci];
            used_ids.insert(cur_block.id.clone());
            let changed = !blocks_equal(cur_block, parsed_block);
            desired.push((cur_block.id.clone(), parsed_block.clone(), changed));
        } else {
            let id = insert_block_id(parsed_block, is_explicit[j], &mut used_ids);
            desired.push((id, parsed_block.clone(), true));
        }
    }
    if let Some((_, _, base_for_cur, _)) = &base_ctx {
        for (ci, cur_block) in current.blocks.iter().enumerate() {
            if !used_cur[ci] && base_for_cur[ci].is_none() {
                used_cur[ci] = true;
                desired.push((cur_block.id.clone(), cur_block.clone(), false));
            }
        }
    }

    let mut mutated = false;
    let blocks_container = document.blocks();
    let mut live_ids: Vec<BlockId> = current.blocks.iter().map(|b| b.id.clone()).collect();
    let target_set: HashSet<&BlockId> = desired.iter().map(|(id, _, _)| id).collect();
    for idx in (0..live_ids.len()).rev() {
        if !target_set.contains(&live_ids[idx]) {
            blocks_container.delete(idx, 1)?;
            live_ids.remove(idx);
            mutated = true;
        }
    }

    for (target_pos, (id, block, needs_update)) in desired.into_iter().enumerate() {
        if let Some(cur_pos) = live_ids.iter().position(|existing| existing == &id) {
            if cur_pos != target_pos {
                blocks_container.mov(cur_pos, target_pos)?;
                let moved = live_ids.remove(cur_pos);
                live_ids.insert(target_pos, moved);
                mutated = true;
            }
            if needs_update && document.update_block_at(target_pos, &block)? {
                mutated = true;
            }
        } else {
            document.insert_block_raw(target_pos, id.clone(), block.kind, &block.text, block.meta)?;
            live_ids.insert(target_pos, id);
            mutated = true;
        }
    }

    let frontmatter = document.frontmatter();
    for (key, value) in &parsed.frontmatter {
        let externally_changed = base.is_none_or(|b| b.property(key) != Some(value));
        if externally_changed && current.property(key) != Some(value) {
            frontmatter.insert(key, loro_value(value))?;
            mutated = true;
        }
    }
    for (key, _) in &current.frontmatter {
        if parsed.property(key).is_none() && base.is_none_or(|b| b.property(key).is_some()) {
            frontmatter.delete(key)?;
            mutated = true;
        }
    }
    if mutated {
        document.commit();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{apply_external_edit, write_document};
    use crate::tier1::parse_document;
    use crate::tier2::LoroDocument;
    use crate::types::{BlockKind, PropertyValue};

    #[test]
    fn concurrent_crdt_and_external_edits_to_different_blocks_converge() {
        let base = "First paragraph.\n\nSecond paragraph.\n";
        let snapshot = parse_document(base).unwrap();
        let peer_a = LoroDocument::from_snapshot(&snapshot).unwrap();
        let peer_b = LoroDocument::import(&peer_a.export_snapshot().unwrap()).unwrap();

        peer_a.set_block_text_at(0, "First edited by A.").unwrap();
        apply_external_edit(
            &peer_b,
            None,
            "First paragraph.\n\nSecond edited externally.\n",
        )
        .unwrap();

        let from_a = peer_a.export_updates(&peer_b.version_vector()).unwrap();
        let from_b = peer_b.export_updates(&peer_a.version_vector()).unwrap();
        peer_a.apply_updates(&from_b).unwrap();
        peer_b.apply_updates(&from_a).unwrap();

        let texts_a: Vec<String> = peer_a
            .snapshot()
            .unwrap()
            .blocks
            .into_iter()
            .map(|b| b.text)
            .collect();
        let texts_b: Vec<String> = peer_b
            .snapshot()
            .unwrap()
            .blocks
            .into_iter()
            .map(|b| b.text)
            .collect();
        assert_eq!(texts_a, texts_b);
        assert_eq!(
            texts_a,
            vec!["First edited by A.", "Second edited externally."]
        );
    }

    #[test]
    fn prepending_block_preserves_shifted_block_ids() {
        let base = "Alpha.\n\nBeta.\n";
        let document = LoroDocument::from_snapshot(&parse_document(base).unwrap()).unwrap();
        let old_ids: Vec<_> = document
            .snapshot()
            .unwrap()
            .blocks
            .into_iter()
            .map(|b| b.id)
            .collect();

        apply_external_edit(&document, None, "Prepended.\n\nAlpha.\n\nBeta.\n").unwrap();

        let new_blocks = document.snapshot().unwrap().blocks;
        assert_eq!(new_blocks.len(), 3);
        assert_ne!(new_blocks[0].id, old_ids[0]);
        assert_eq!(new_blocks[1].id, old_ids[0]);
        assert_eq!(new_blocks[2].id, old_ids[1]);
    }

    #[test]
    fn three_way_merge_preserves_unflushed_loro_edits() {
        let base_src = "---\nstatus: draft\n---\n\nBlock one.\n\nBlock two.\n";
        let document = LoroDocument::from_snapshot(&parse_document(base_src).unwrap()).unwrap();

        document.set_block_text_at(0, "Block one (UI).").unwrap();
        document
            .set_property("status", &PropertyValue::String("wip".into()))
            .unwrap();
        document
            .append_block(BlockKind::Paragraph, "Block three (UI).")
            .unwrap();

        let external = "---\nstatus: draft\n---\n\nBlock one.\n\nBlock two (external).\n";
        apply_external_edit(&document, Some(base_src), external).unwrap();

        let merged = document.snapshot().unwrap();
        assert_eq!(
            merged.property("status"),
            Some(&PropertyValue::String("wip".into()))
        );
        let texts: Vec<&str> = merged.blocks.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["Block one (UI).", "Block two (external).", "Block three (UI)."]
        );
    }

    #[test]
    fn three_way_merge_keeps_local_deletions_and_explicit_anchors() {
        let base_src = "Keep one.\n\nDelete me.\n";
        let document = LoroDocument::from_snapshot(&parse_document(base_src).unwrap()).unwrap();

        let delete_id = document.snapshot().unwrap().blocks[1].id.clone();
        document.delete_block(&delete_id).unwrap();

        let external = "Keep one.\n\nDelete me.\n\nInserted anchored.\n<!-- ^keepme -->\n";
        apply_external_edit(&document, Some(base_src), external).unwrap();

        let merged = document.snapshot().unwrap();
        let texts: Vec<&str> = merged.blocks.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(texts, vec!["Keep one.", "Inserted anchored."]);
        assert_eq!(merged.blocks[1].id.as_str(), "keepme");
    }

    #[test]
    fn write_document_renders_linked_anchors_and_meta_changes() {
        let dir = tempfile::tempdir().unwrap();

        let source = "First paragraph.\n";
        let snapshot = parse_document(source).unwrap();
        let id = snapshot.blocks[0].id.clone();
        let linked_path = dir.path().join("linked.md");
        let written_linked =
            write_document(&linked_path, Some(source), &snapshot, &[id.as_str()]).unwrap();
        assert!(written_linked.contains(&format!("<!-- ^{id} -->")));

        let task_source = "- [ ] ship it\n";
        let mut task_snapshot = parse_document(task_source).unwrap();
        task_snapshot.blocks[0]
            .meta
            .insert("checked".into(), serde_json::Value::Bool(true));
        let task_path = dir.path().join("task.md");
        let written_task =
            write_document(&task_path, Some(task_source), &task_snapshot, &[]).unwrap();
        assert_eq!(written_task, "- [x] ship it\n");
    }

    #[test]
    fn unrelated_replacement_mints_new_block_id() {
        let base = "Alpha beta gamma delta epsilon.\n";
        let document = LoroDocument::from_snapshot(&parse_document(base).unwrap()).unwrap();
        let old_id = document.snapshot().unwrap().blocks[0].id.clone();

        apply_external_edit(
            &document,
            None,
            "Quantum mechanics governs subatomic particles.\n",
        )
        .unwrap();

        let new_blocks = document.snapshot().unwrap().blocks;
        assert_eq!(new_blocks.len(), 1);
        assert_ne!(new_blocks[0].id, old_id);
    }

    #[test]
    fn minor_edit_in_gap_preserves_block_id() {
        let base = "The quick brown fox jumps over the lazy dog.\n";
        let document = LoroDocument::from_snapshot(&parse_document(base).unwrap()).unwrap();
        let old_id = document.snapshot().unwrap().blocks[0].id.clone();

        apply_external_edit(
            &document,
            None,
            "The quick brown fox leaps over the lazy dog.\n",
        )
        .unwrap();

        let new_blocks = document.snapshot().unwrap().blocks;
        assert_eq!(new_blocks.len(), 1);
        assert_eq!(new_blocks[0].id, old_id);
    }

    #[test]
    fn noop_external_edit_emits_no_ops_or_version_change() {
        let base = "---\ntitle: Hello\npriority: 3\n---\n\nFirst paragraph.\n\nSecond.\n";
        let document = LoroDocument::from_snapshot(&parse_document(base).unwrap()).unwrap();
        let ops_before = document.raw().len_ops();
        let vv_before = document.version_vector();

        apply_external_edit(&document, None, base).unwrap();

        assert_eq!(document.raw().len_ops(), ops_before);
        assert_eq!(document.version_vector(), vv_before);
    }

    #[test]
    fn explicit_anchor_survives_body_edit_write_back() {
        let dir = tempfile::tempdir().unwrap();
        let source = "Original text.\n<!-- ^keepme -->\n";
        let mut snapshot = parse_document(source).unwrap();
        assert!(snapshot.blocks[0].is_anchored());
        snapshot.blocks[0].text = "Edited text.".into();

        let path = dir.path().join("anchored.md");
        let written = write_document(&path, Some(source), &snapshot, &[]).unwrap();
        assert!(written.contains("Edited text."), "{written}");
        assert!(written.contains("<!-- ^keepme -->"), "{written}");
    }
}
