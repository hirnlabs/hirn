//! Write-back: CRDT edits reach disk through an atomic replace (preserving the
//! body verbatim on frontmatter-only edits), and foreign edits are diffed into
//! CRDT operations.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::error::Result;
use crate::projection::{DocumentSnapshot, MarkdownProjection};
use crate::diff::{BlockOp, diff_blocks, myers_kept};
use crate::types::{Block, BlockId, DocPath};

use super::doc::LoroDocument;

/// Write a document, keeping the body byte-identical on frontmatter-only edits.
///
/// Returns the full text now on disk.
pub fn write_document<P: MarkdownProjection>(
    path: &Path,
    projection: &P,
    doc: &DocPath,
    previous_source: Option<&str>,
    snapshot: &crate::projection::DocumentSnapshot,
    linked_blocks: &[String],
) -> Result<String> {
    let rendered = projection.render(doc, snapshot, linked_blocks)?;
    let contents = previous_source
        .and_then(|source| {
            let previous = projection.parse(doc, source).ok()?;
            let blocks_unchanged = previous.blocks.len() == snapshot.blocks.len()
                && previous
                    .blocks
                    .iter()
                    .zip(&snapshot.blocks)
                    .all(|(old, new)| old.text == new.text);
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
    super::store::write_atomic(path, contents.as_bytes())?;
    Ok(contents)
}

/// Replace the frontmatter block of `source` with the one in `rendered`.
///
/// `rendered` is the projection of a document whose body equals `source`'s, so
/// the first blank line after its closing `---` ends its frontmatter. A source
/// with no frontmatter is left alone: adding one changes more than the range.
fn splice_frontmatter(source: &str, rendered: &str) -> String {
    let Some(rendered_end) = frontmatter_end(rendered) else {
        return rendered.to_string();
    };
    let Some(source_end) = frontmatter_end(source) else {
        return rendered.to_string();
    };
    let mut out = String::with_capacity(source.len() + rendered_end);
    out.push_str(&rendered[..rendered_end]);
    out.push_str(&source[source_end..]);
    out
}

/// The byte offset just past a leading frontmatter block, delimiters included.
fn frontmatter_end(source: &str) -> Option<usize> {
    let rest = source.strip_prefix("---")?;
    if !rest.starts_with('\n') {
        return None;
    }
    let mut offset = 4;
    for line in source[offset..].split_inclusive('\n') {
        offset += line.len();
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Some(offset);
        }
    }
    None
}

/// Ingest an externally edited Markdown file into an open document.
///
/// Parses the file with the projection, diffs it against the document's last
/// projection (`base_source`, when available) and current Loro state, and applies
/// fine-grained CRDT operations so concurrent edits converge instead of
/// overwriting each other (HIR-78 resolution).
pub fn apply_external_edit<P: MarkdownProjection>(
    document: &LoroDocument,
    projection: &P,
    doc: &DocPath,
    source: &str,
) -> Result<Vec<BlockOp>> {
    apply_external_edit_with_base(document, projection, doc, None, source)
}

/// Ingest an externally edited Markdown file using `base_source` for three-way
/// merge when the document already has an in-memory projection.
pub fn apply_external_edit_with_base<P: MarkdownProjection>(
    document: &LoroDocument,
    projection: &P,
    doc: &DocPath,
    base_source: Option<&str>,
    source: &str,
) -> Result<Vec<BlockOp>> {
    let parsed = projection.parse(doc, source)?;
    let base = base_source.and_then(|src| projection.parse(doc, src).ok());
    let current = document.snapshot()?;

    // What the block-level diff says changed, for the caller and for tests.
    let old: Vec<String> = current.blocks.iter().map(|b| b.text.clone()).collect();
    let new: Vec<String> = parsed.blocks.iter().map(|b| b.text.clone()).collect();
    let ops = diff_blocks(&old, &new);

    apply_snapshot(document, &current, base.as_ref(), &parsed)?;
    Ok(ops)
}

fn blocks_equal(left: &Block, right: &Block) -> bool {
    left.kind == right.kind && left.text == right.text && left.meta == right.meta
}

/// Match `new` blocks to `old` blocks using:
/// 1. Explicit anchor IDs,
/// 2. Myers LCS + exact-text moves,
/// 3. Gap-bounded positional pairing for in-place edits.
fn match_blocks(old: &[Block], new: &[Block]) -> Vec<Option<usize>> {
    let mut used_old = vec![false; old.len()];
    let mut result: Vec<Option<usize>> = vec![None; new.len()];

    // Pass 1: exact block IDs (explicit `<!-- ^id -->` anchors or stable IDs).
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

    // Pass 2a: Myers LCS on remaining unclaimed blocks.
    let unclaimed_old: Vec<usize> = (0..old.len()).filter(|&i| !used_old[i]).collect();
    let unclaimed_new: Vec<usize> = (0..new.len()).filter(|&j| result[j].is_none()).collect();
    let old_texts: Vec<&str> = unclaimed_old.iter().map(|&i| old[i].text.as_str()).collect();
    let new_texts: Vec<&str> = unclaimed_new.iter().map(|&j| new[j].text.as_str()).collect();
    for (oi, nj) in myers_kept(&old_texts, &new_texts) {
        let i = unclaimed_old[oi];
        let j = unclaimed_new[nj];
        used_old[i] = true;
        result[j] = Some(i);
    }

    // Pass 2b: exact-text moves among remaining unclaimed blocks.
    for (j, new_block) in new.iter().enumerate() {
        if result[j].is_none()
            && let Some(i) = (0..old.len()).find(|&i| !used_old[i] && old[i].text == new_block.text)
        {
            used_old[i] = true;
            result[j] = Some(i);
        }
    }

    // Pass 3: pair remaining unclaimed blocks inside monotonic anchor gaps so
    // an in-place edit keeps its ID without stealing IDs across insertions.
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
        for (i, j) in gap_old.into_iter().zip(gap_new) {
            used_old[i] = true;
            result[j] = Some(i);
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

/// Fold `parsed` into `document` as fine-grained CRDT operations, keeping ids
/// and performing a 3-way merge when `base` is available.
fn apply_snapshot(
    document: &LoroDocument,
    current: &DocumentSnapshot,
    base: Option<&DocumentSnapshot>,
    parsed: &DocumentSnapshot,
) -> Result<()> {
    let mut used_cur = vec![false; current.blocks.len()];
    let mut desired: Vec<(BlockId, Block, bool)> = Vec::new();
    let mut used_ids: HashSet<BlockId> = HashSet::new();
    let mut occurrences: HashMap<(&str, &str), usize> = HashMap::new();
    let is_explicit: Vec<bool> = parsed
        .blocks
        .iter()
        .map(|block| {
            let occ = *occurrences
                .entry((block.kind.as_str(), block.text.as_str()))
                .and_modify(|n| *n += 1)
                .or_insert(0);
            block.id != BlockId::deterministic(block.kind.as_str(), &block.text, occ)
        })
        .collect();

    if let Some(base) = base {
        let base_for_parsed = match_blocks(&base.blocks, &parsed.blocks);
        let base_for_cur = match_blocks(&base.blocks, &current.blocks);
        let cur_by_base: HashMap<usize, usize> = base_for_cur
            .iter()
            .enumerate()
            .filter_map(|(ci, bi)| bi.map(|bi| (bi, ci)))
            .collect();
        let fallback_cur = match_blocks(&current.blocks, &parsed.blocks);

        // Reserve IDs of blocks added locally in Loro so an external anchor
        // cannot accidentally collide with them.
        for (ci, cur_block) in current.blocks.iter().enumerate() {
            if base_for_cur[ci].is_none() {
                used_ids.insert(cur_block.id.clone());
            }
        }

        for (j, parsed_block) in parsed.blocks.iter().enumerate() {
            let externally_unchanged = base_for_parsed[j]
                .is_some_and(|bi| blocks_equal(parsed_block, &base.blocks[bi]));
            if let Some(bi) = base_for_parsed[j] {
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
                // Existed in `base`, untouched on disk, and removed locally in
                // Loro: keep it deleted rather than resurrecting it.
                if externally_unchanged {
                    continue;
                }
            }
            if let Some(ci) = fallback_cur[j].filter(|&ci| !used_cur[ci]) {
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
        // Preserve any block added locally in Loro after `base` that the
        // external file did not know about yet.
        for (ci, cur_block) in current.blocks.iter().enumerate() {
            if !used_cur[ci] && base_for_cur[ci].is_none() {
                used_cur[ci] = true;
                desired.push((cur_block.id.clone(), cur_block.clone(), false));
            }
        }
    } else {
        let cur_for_parsed = match_blocks(&current.blocks, &parsed.blocks);
        for (j, parsed_block) in parsed.blocks.iter().enumerate() {
            if let Some(ci) = cur_for_parsed[j] {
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
    }

    // Apply deletions, moves, in-place updates, and insertions directly on the
    // LoroMovableList so untouched blocks keep their CRDT identity across merges.
    let blocks_container = document.blocks();
    let mut live_ids: Vec<BlockId> = current.blocks.iter().map(|b| b.id.clone()).collect();
    let target_set: HashSet<&BlockId> = desired.iter().map(|(id, _, _)| id).collect();
    for idx in (0..live_ids.len()).rev() {
        if !target_set.contains(&live_ids[idx]) {
            blocks_container.delete(idx, 1)?;
            live_ids.remove(idx);
        }
    }

    for (target_pos, (id, block, needs_update)) in desired.into_iter().enumerate() {
        if let Some(cur_pos) = live_ids.iter().position(|existing| existing == &id) {
            if cur_pos != target_pos {
                blocks_container.mov(cur_pos, target_pos)?;
                let moved = live_ids.remove(cur_pos);
                live_ids.insert(target_pos, moved);
            }
            if needs_update {
                document.update_block_at(target_pos, &block)?;
            }
        } else {
            document.insert_block_with_id_at(
                target_pos,
                id.clone(),
                block.kind,
                &block.text,
                block.meta,
            )?;
            live_ids.insert(target_pos, id);
        }
    }

    // Frontmatter: apply the file's changes, preserving local unflushed edits
    // on keys the external editor left untouched since `base`.
    for (key, value) in &parsed.frontmatter {
        let externally_changed = base.is_none_or(|b| b.property(key) != Some(value));
        if externally_changed && current.property(key) != Some(value) {
            document.set_property(key, value)?;
        }
    }
    for (key, _) in &current.frontmatter {
        if parsed.property(key).is_none() && base.is_none_or(|b| b.property(key).is_some()) {
            document.delete_property(key)?;
        }
    }
    document.commit();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{apply_external_edit, apply_external_edit_with_base};
    use crate::projection::MarkdownProjection;
    use crate::tier1::HyaloProjection;
    use crate::tier2::LoroDocument;
    use crate::types::{BlockKind, DocPath, PropertyValue};

    #[test]
    fn concurrent_crdt_and_external_edits_to_different_blocks_converge() {
        let projection = HyaloProjection::new();
        let doc = DocPath::new("note.md");
        let base = "First paragraph.\n\nSecond paragraph.\n";
        let snapshot = projection.parse(&doc, base).unwrap();
        let peer_a = LoroDocument::from_snapshot(&snapshot).unwrap();
        let peer_b = LoroDocument::import(&peer_a.export_snapshot().unwrap()).unwrap();

        // Peer A edits block 0 via Loro; Peer B receives an external edit to block 1.
        peer_a.set_block_text_at(0, "First edited by A.").unwrap();
        apply_external_edit(
            &peer_b,
            &projection,
            &doc,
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
        let projection = HyaloProjection::new();
        let doc = DocPath::new("note.md");
        let base = "Alpha.\n\nBeta.\n";
        let document = LoroDocument::from_snapshot(&projection.parse(&doc, base).unwrap()).unwrap();
        let old_ids: Vec<_> = document
            .snapshot()
            .unwrap()
            .blocks
            .into_iter()
            .map(|b| b.id)
            .collect();

        apply_external_edit(&document, &projection, &doc, "Prepended.\n\nAlpha.\n\nBeta.\n")
            .unwrap();

        let new_blocks = document.snapshot().unwrap().blocks;
        assert_eq!(new_blocks.len(), 3);
        assert_ne!(new_blocks[0].id, old_ids[0]);
        assert_eq!(new_blocks[1].id, old_ids[0]);
        assert_eq!(new_blocks[2].id, old_ids[1]);
    }

    #[test]
    fn three_way_merge_preserves_unflushed_loro_edits() {
        let projection = HyaloProjection::new();
        let doc = DocPath::new("note.md");
        let base_src = "---\nstatus: draft\n---\n\nBlock one.\n\nBlock two.\n";
        let document =
            LoroDocument::from_snapshot(&projection.parse(&doc, base_src).unwrap()).unwrap();

        // Unflushed CRDT edits on block 0, frontmatter, and an appended block.
        document.set_block_text_at(0, "Block one (UI).").unwrap();
        document
            .set_property("status", &PropertyValue::String("wip".into()))
            .unwrap();
        document
            .append_block(BlockKind::Paragraph, "Block three (UI).")
            .unwrap();

        let external = "---\nstatus: draft\n---\n\nBlock one.\n\nBlock two (external).\n";
        apply_external_edit_with_base(&document, &projection, &doc, Some(base_src), external)
            .unwrap();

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
        let projection = HyaloProjection::new();
        let doc = DocPath::new("note.md");
        let base_src = "Keep one.\n\nDelete me.\n";
        let document =
            LoroDocument::from_snapshot(&projection.parse(&doc, base_src).unwrap()).unwrap();

        // Delete block 1 locally in Loro.
        let delete_id = document.snapshot().unwrap().blocks[1].id.clone();
        document.delete_block(&delete_id).unwrap();

        // External edit leaves "Delete me." untouched and appends an anchored block.
        let external = "Keep one.\n\nDelete me.\n\nInserted anchored.\n<!-- ^keepme -->\n";
        apply_external_edit_with_base(&document, &projection, &doc, Some(base_src), external)
            .unwrap();

        let merged = document.snapshot().unwrap();
        let texts: Vec<&str> = merged.blocks.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(texts, vec!["Keep one.", "Inserted anchored."]);
        assert_eq!(merged.blocks[1].id.as_str(), "keepme");
    }
}
