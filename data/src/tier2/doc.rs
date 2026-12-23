//! The Loro document schema: `frontmatter` map plus `blocks` movable list.

use std::sync::Mutex;

use loro::{
    ExportMode, LoroDoc, LoroMap, LoroMovableList, LoroResult, LoroText, LoroValue,
    ValueOrContainer,
};

use crate::error::{Error, Result};
use crate::types::{Block, BlockId, BlockKind, DocumentSnapshot, PropertyValue};

/// Root container holding frontmatter key-values.
pub const FRONTMATTER: &str = "frontmatter";
/// Root container holding the block list.
pub const BLOCKS: &str = "blocks";

#[derive(Default)]
struct JournalState {
    max_delta_id: i64,
    saved_version: loro::VersionVector,
}

/// A document's Loro state.
pub struct LoroDocument {
    doc: LoroDoc,
    journal: Mutex<JournalState>,
}

impl LoroDocument {
    pub fn new() -> Self {
        Self {
            doc: LoroDoc::new(),
            journal: Mutex::new(JournalState::default()),
        }
    }

    pub(crate) fn journal_snapshot(&self) -> (i64, loro::VersionVector) {
        self.journal
            .lock()
            .map(|j| (j.max_delta_id, j.saved_version.clone()))
            .unwrap_or_default()
    }

    pub(crate) fn set_journal(&self, max_delta_id: i64, mark_saved: bool) {
        if let Ok(mut j) = self.journal.lock() {
            j.max_delta_id = max_delta_id;
            if mark_saved {
                j.saved_version = self.doc.oplog_vv();
            }
        }
    }

    pub fn from_snapshot(snapshot: &DocumentSnapshot) -> Result<Self> {
        let document = Self::new();
        let frontmatter = document.frontmatter();
        for (key, value) in &snapshot.frontmatter {
            frontmatter.insert(key, loro_value(value))?;
        }
        let blocks = document.blocks();
        for block in &snapshot.blocks {
            blocks.push_container(block_map(block)?)?;
        }
        document.doc.commit();
        Ok(document)
    }

    pub fn import(bytes: &[u8]) -> Result<Self> {
        let doc = LoroDoc::new();
        doc.import(bytes)?;
        let saved_version = doc.oplog_vv();
        Ok(Self {
            doc,
            journal: Mutex::new(JournalState {
                max_delta_id: 0,
                saved_version,
            }),
        })
    }

    pub fn raw(&self) -> &LoroDoc {
        &self.doc
    }

    pub fn frontmatter(&self) -> LoroMap {
        self.doc.get_map(FRONTMATTER)
    }

    pub fn blocks(&self) -> LoroMovableList {
        self.doc.get_movable_list(BLOCKS)
    }

    pub fn snapshot(&self) -> Result<DocumentSnapshot> {
        Ok(snapshot_from_json(self.doc.get_deep_value()))
    }

    pub fn append_block(&self, kind: BlockKind, text: &str) -> Result<BlockId> {
        self.insert_block_with_id_at(
            self.blocks().len(),
            BlockId::generate(),
            kind,
            text,
            serde_json::Map::new(),
        )
    }

    pub fn insert_block_with_id_at(
        &self,
        index: usize,
        id: BlockId,
        kind: BlockKind,
        text: &str,
        meta: serde_json::Map<String, serde_json::Value>,
    ) -> Result<BlockId> {
        let id = self.insert_block_raw(index, id, kind, text, meta)?;
        self.doc.commit();
        Ok(id)
    }

    pub(crate) fn insert_block_raw(
        &self,
        index: usize,
        id: BlockId,
        kind: BlockKind,
        text: &str,
        meta: serde_json::Map<String, serde_json::Value>,
    ) -> Result<BlockId> {
        let block = Block {
            id,
            kind,
            text: text.to_string(),
            meta,
        };
        let blocks = self.blocks();
        let insert_pos = index.min(blocks.len());
        blocks.insert_container(insert_pos, block_map(&block)?)?;
        Ok(block.id)
    }

    /// Update an existing block's kind, text, and metadata without committing.
    pub(crate) fn update_block_at(&self, index: usize, block: &Block) -> Result<()> {
        let map = block_map_at(&self.blocks(), index)?;
        let current_kind = match map.get("kind") {
            Some(ValueOrContainer::Value(LoroValue::String(s))) => Some(s.as_str().to_string()),
            _ => None,
        };
        if current_kind.as_deref() != Some(block.kind.as_str()) {
            map.insert("kind", block.kind.as_str())?;
        }
        let text_container = text_container_in(&map, index)?;
        replace_text(&text_container, &block.text)?;

        match (map.get("meta"), block.meta.is_empty()) {
            (Some(_), true) => {
                map.delete("meta")?;
            }
            (Some(ValueOrContainer::Container(container)), false) => {
                let meta = container
                    .into_map()
                    .map_err(|_| Error::Loro(format!("block at {index} meta is not a map")))?;
                write_meta_map(&meta, &block.meta)?;
            }
            (_, false) => {
                let meta = LoroMap::new();
                write_meta_map(&meta, &block.meta)?;
                map.insert_container("meta", meta)?;
            }
            (None, true) => {}
        }
        Ok(())
    }

    pub fn move_block(&self, from: usize, to: usize) -> Result<()> {
        self.blocks().mov(from, to)?;
        self.doc.commit();
        Ok(())
    }

    pub fn delete_block(&self, id: &BlockId) -> Result<()> {
        let blocks = self.blocks();
        let index = index_of(&blocks, id)?.ok_or_else(|| Error::NotFound(format!("block {id}")))?;
        blocks.delete(index, 1)?;
        self.doc.commit();
        Ok(())
    }

    pub fn set_block_text_at(&self, index: usize, text: &str) -> Result<()> {
        let map = block_map_at(&self.blocks(), index)?;
        let text_container = text_container_in(&map, index)?;
        replace_text(&text_container, text)?;
        self.doc.commit();
        Ok(())
    }

    pub fn set_block_text(&self, id: &BlockId, text: &str) -> Result<()> {
        let index =
            index_of(&self.blocks(), id)?.ok_or_else(|| Error::NotFound(format!("block {id}")))?;
        self.set_block_text_at(index, text)
    }

    pub fn set_property(&self, key: &str, value: &PropertyValue) -> Result<()> {
        self.frontmatter().insert(key, loro_value(value))?;
        self.doc.commit();
        Ok(())
    }

    pub fn delete_property(&self, key: &str) -> Result<()> {
        self.frontmatter().delete(key)?;
        self.doc.commit();
        Ok(())
    }

    pub fn export_snapshot(&self) -> Result<Vec<u8>> {
        self.doc.commit();
        Ok(self.doc.export(ExportMode::Snapshot)?)
    }

    pub fn export_updates(&self, their: &loro::VersionVector) -> Result<Vec<u8>> {
        Ok(self.doc.export(ExportMode::updates(their))?)
    }

    pub fn export_pending_updates(&self) -> Result<Option<Vec<u8>>> {
        Ok(self.doc.export_pending_updates()?)
    }

    pub fn apply_updates(&self, bytes: &[u8]) -> Result<()> {
        self.doc.import(bytes)?;
        Ok(())
    }

    pub fn version_vector(&self) -> loro::VersionVector {
        self.doc.oplog_vv()
    }

    pub fn commit(&self) {
        self.doc.commit();
    }
}

impl Default for LoroDocument {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) fn loro_value(value: &PropertyValue) -> LoroValue {
    match value {
        PropertyValue::Null => LoroValue::Null,
        PropertyValue::Bool(v) => LoroValue::Bool(*v),
        PropertyValue::Number(v) if v.fract() == 0.0 && v.is_finite() => LoroValue::I64(*v as i64),
        PropertyValue::Number(v) => LoroValue::Double(*v),
        PropertyValue::String(v) => LoroValue::String(v.as_str().into()),
        PropertyValue::List(items) => LoroValue::List(items.iter().map(loro_value).collect()),
        PropertyValue::Map(map) => LoroValue::Map(
            map.iter()
                .map(|(k, v)| (k.as_str().into(), loro_value(&PropertyValue::from_json(v))))
                .collect(),
        ),
    }
}

fn write_meta_map(
    meta: &LoroMap,
    values: &serde_json::Map<String, serde_json::Value>,
) -> LoroResult<()> {
    let existing_keys: Vec<String> = meta.keys().map(|k| k.to_string()).collect();
    for key in existing_keys {
        if !values.contains_key(&key) {
            meta.delete(&key)?;
        }
    }
    for (key, value) in values {
        let target = loro_value(&PropertyValue::from_json(value));
        let same = matches!(meta.get(key), Some(ValueOrContainer::Value(v)) if v == target);
        if !same {
            meta.insert(key, target)?;
        }
    }
    Ok(())
}

/// Skip empty `meta` maps so the container tree stays free of maps that vanish on export.
fn block_map(block: &Block) -> LoroResult<LoroMap> {
    let map = LoroMap::new();
    map.insert("id", block.id.as_str())?;
    map.insert("kind", block.kind.as_str())?;
    let text = LoroText::new();
    text.insert(0, &block.text)?;
    map.insert_container(Block::TEXT_KEY, text)?;
    if !block.meta.is_empty() {
        let meta = LoroMap::new();
        write_meta_map(&meta, &block.meta)?;
        map.insert_container("meta", meta)?;
    }
    Ok(map)
}

fn block_map_at(blocks: &LoroMovableList, index: usize) -> Result<LoroMap> {
    let Some(ValueOrContainer::Container(container)) = blocks.get(index) else {
        return Err(Error::NotFound(format!("block at {index}")));
    };
    container
        .into_map()
        .map_err(|_| Error::Loro(format!("block at {index} is not a map")))
}

fn text_container_in(map: &LoroMap, index: usize) -> Result<LoroText> {
    map.get(Block::TEXT_KEY)
        .and_then(|value| match value {
            ValueOrContainer::Container(container) => container.into_text().ok(),
            ValueOrContainer::Value(_) => None,
        })
        .ok_or_else(|| Error::Loro(format!("block at {index} has no text container")))
}

fn replace_text(text: &LoroText, replacement: &str) -> Result<()> {
    let current = text.to_string();
    if current == replacement {
        return Ok(());
    }
    let old_chars: Vec<char> = current.chars().collect();
    let new_chars: Vec<char> = replacement.chars().collect();
    let prefix = old_chars
        .iter()
        .zip(&new_chars)
        .take_while(|(a, b)| a == b)
        .count();
    let max_suffix = (old_chars.len() - prefix).min(new_chars.len() - prefix);
    let suffix = old_chars[prefix..]
        .iter()
        .rev()
        .zip(new_chars[prefix..].iter().rev())
        .take(max_suffix)
        .take_while(|(a, b)| a == b)
        .count();
    let del_len = old_chars.len() - prefix - suffix;
    if del_len > 0 {
        text.delete(prefix, del_len)?;
    }
    let ins: String = new_chars[prefix..new_chars.len() - suffix].iter().collect();
    if !ins.is_empty() {
        text.insert(prefix, &ins)?;
    }
    Ok(())
}

fn index_of(blocks: &LoroMovableList, id: &BlockId) -> Result<Option<usize>> {
    for index in 0..blocks.len() {
        if let Some(ValueOrContainer::Container(container)) = blocks.get(index) {
            let Ok(map) = container.into_map() else {
                continue;
            };
            if let Some(ValueOrContainer::Value(LoroValue::String(found))) = map.get("id")
                && found.as_str() == id.as_str()
            {
                return Ok(Some(index));
            }
        }
    }
    Ok(None)
}

/// Convert a Loro document's deep value into a snapshot.
///
/// Loro stores integral numbers as `I64`, which `serde_json` preserves;
/// `PropertyValue::Number` stores all numbers as `f64`.
fn snapshot_from_json(value: LoroValue) -> DocumentSnapshot {
    let json = serde_json::to_value(&value).unwrap_or(serde_json::Value::Null);
    let frontmatter = json
        .get(FRONTMATTER)
        .and_then(serde_json::Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(key, value)| (key.clone(), PropertyValue::from_json(value)))
                .collect()
        })
        .unwrap_or_default();

    let blocks = json
        .get(BLOCKS)
        .and_then(serde_json::Value::as_array)
        .map(|items| items.iter().filter_map(block_from_json).collect())
        .unwrap_or_default();

    DocumentSnapshot {
        frontmatter,
        blocks,
    }
}

fn block_from_json(value: &serde_json::Value) -> Option<Block> {
    let object = value.as_object()?;
    let id = object
        .get("id")
        .and_then(serde_json::Value::as_str)
        .map_or_else(BlockId::generate, BlockId::new);
    let kind = object
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .map_or(BlockKind::Paragraph, BlockKind::from_raw);
    let text = object
        .get(Block::TEXT_KEY)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let meta = object
        .get("meta")
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
    Some(Block {
        id,
        kind,
        text,
        meta,
    })
}
