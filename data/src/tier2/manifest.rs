//! Project Manifest (`__manifest__`) stored in `.hirn/crdt.db`.
//!
//! Two root `LoroMap`s separate identity spaces:
//! - `"docs"`: Markdown documents keyed by immutable [`DocId`], with
//!   join-semilattice `VersionVector` tombstones (edit wins over delete).
//! - `"assets"`: `schema.toml` and binary assets keyed by [`DocPath`], with
//!   `blake3` hash tombstones (new content hash wins over old hash delete).

use std::collections::BTreeMap;

use loro::{LoroMap, LoroValue, ValueOrContainer};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::types::{DocId, DocPath};

use super::doc::LoroDocument;

/// Root `LoroMap` key holding Markdown document entries keyed by [`DocId`].
pub const DOCS_KEY: &str = "docs";
/// Root `LoroMap` key holding `schema.toml` and binary assets keyed by [`DocPath`].
pub const ASSETS_KEY: &str = "assets";

const PATH_KEY: &str = "path";
const KIND_KEY: &str = "kind";
const TOMBSTONES_KEY: &str = "tombstones";
const BLAKE3_KEY: &str = "blake3";
const SIZE_KEY: &str = "size";
const MARKDOWN_KIND: &str = "markdown";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetKind {
    Schema,
    Asset,
}

impl AssetKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Schema => "schema",
            Self::Asset => "asset",
        }
    }

    fn from_raw(raw: &str) -> Option<Self> {
        match raw {
            "schema" => Some(Self::Schema),
            "asset" => Some(Self::Asset),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkdownEntry {
    pub doc_id: DocId,
    pub path: DocPath,
    pub tombstones: BTreeMap<String, Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetEntry {
    pub path: DocPath,
    pub kind: AssetKind,
    pub blake3: String,
    pub size: u64,
    pub tombstones: BTreeMap<String, String>,
}

/// CRDT-backed Project Manifest (`__manifest__`).
pub struct ProjectManifest(LoroDocument);

impl Default for ProjectManifest {
    fn default() -> Self {
        Self::new()
    }
}

impl ProjectManifest {
    pub fn new() -> Self {
        Self::new_with_peer_id(None)
    }

    pub fn new_with_peer_id(peer_id: Option<u64>) -> Self {
        Self(LoroDocument::new_with_peer_id(peer_id))
    }

    pub fn from_document(doc: LoroDocument) -> Self {
        Self(doc)
    }

    pub fn into_document(self) -> LoroDocument {
        self.0
    }

    pub fn document(&self) -> &LoroDocument {
        &self.0
    }

    pub fn version_vector(&self) -> loro::VersionVector {
        self.0.version_vector()
    }

    fn docs_map(&self) -> LoroMap {
        self.0.raw().get_map(DOCS_KEY)
    }

    fn assets_map(&self) -> LoroMap {
        self.0.raw().get_map(ASSETS_KEY)
    }

    /// Create or update a Markdown entry in `LoroMap("docs")`.
    /// Commits only if a field actually changed.
    pub fn register_markdown(&self, doc_id: &DocId, path: &DocPath) -> Result<()> {
        let docs = self.docs_map();
        let (entry_map, mut changed) = get_or_create_map(&docs, doc_id.as_str())?;
        if set_string_if_changed(&entry_map, PATH_KEY, path.as_str())? {
            changed = true;
        }
        if set_string_if_changed(&entry_map, KIND_KEY, MARKDOWN_KIND)? {
            changed = true;
        }
        if changed {
            self.0.commit();
        }
        Ok(())
    }

    /// Update `"path"` for an existing Markdown entry in `LoroMap("docs")`.
    /// Returns [`Error::NotFound`] if `doc_id` is not registered.
    pub fn rename_markdown(&self, doc_id: &DocId, new_path: &DocPath) -> Result<()> {
        let docs = self.docs_map();
        let Some(entry_map) = get_map(&docs, doc_id.as_str()) else {
            return Err(Error::NotFound(format!("manifest doc `{doc_id}`")));
        };
        if set_string_if_changed(&entry_map, PATH_KEY, new_path.as_str())? {
            self.0.commit();
        }
        Ok(())
    }

    /// Record a delete tombstone for `doc_id` at `doc_vv` under this manifest peer's ID.
    /// Merges monotonically with any prior tombstone written by the same peer.
    pub fn tombstone_markdown(&self, doc_id: &DocId, doc_vv: &loro::VersionVector) -> Result<()> {
        let docs = self.docs_map();
        let Some(entry_map) = get_map(&docs, doc_id.as_str()) else {
            return Err(Error::NotFound(format!("manifest doc `{doc_id}`")));
        };
        let (tombstones, _) = get_or_create_map(&entry_map, TOMBSTONES_KEY)?;
        let peer_key = self.0.raw().peer_id().to_string();
        let mut merged = match tombstones.get(&peer_key) {
            Some(ValueOrContainer::Value(LoroValue::Binary(bytes))) => {
                loro::VersionVector::decode(bytes.as_slice()).unwrap_or_default()
            }
            _ => loro::VersionVector::default(),
        };
        merged.merge(doc_vv);
        let encoded = merged.encode();
        tombstones.insert(&peer_key, LoroValue::Binary(encoded.into()))?;
        self.0.commit();
        Ok(())
    }

    #[cfg(test)]
    pub fn markdown_entry(&self, doc_id: &DocId) -> Option<MarkdownEntry> {
        let docs = self.docs_map();
        let entry_map = get_map(&docs, doc_id.as_str())?;
        read_markdown_entry(doc_id.clone(), &entry_map)
    }

    /// All Markdown entries in `LoroMap("docs")`, sorted ascending by `doc_id`.
    pub fn markdown_entries(&self) -> Vec<MarkdownEntry> {
        let docs = self.docs_map();
        let mut entries = Vec::new();
        for key in docs.keys() {
            let key_str = key.to_string();
            if let Some(entry_map) = get_map(&docs, &key_str)
                && let Some(entry) = read_markdown_entry(DocId::new(key_str), &entry_map)
            {
                entries.push(entry);
            }
        }
        entries.sort_by(|a, b| a.doc_id.cmp(&b.doc_id));
        entries
    }

    /// Return the live Markdown entry matching `path` exactly.
    /// If multiple live entries share `path`, picks the lexicographically smallest `doc_id`.
    pub fn live_markdown_for_path<F>(&self, path: &DocPath, mut vv_for: F) -> Option<MarkdownEntry>
    where
        F: FnMut(&DocId) -> loro::VersionVector,
    {
        self.markdown_entries().into_iter().find(|entry| {
            entry.path == *path && !is_markdown_deleted(entry, &vv_for(&entry.doc_id))
        })
    }

    /// Group live Markdown entries by ASCII-lowercased path where `len() > 1`.
    /// Groups are sorted by lowercased path; entries within each group are sorted by `doc_id`.
    #[cfg(test)]
    pub fn case_folded_collisions<F>(&self, mut vv_for: F) -> Vec<(String, Vec<MarkdownEntry>)>
    where
        F: FnMut(&DocId) -> loro::VersionVector,
    {
        let mut groups: BTreeMap<String, Vec<MarkdownEntry>> = BTreeMap::new();
        for entry in self.markdown_entries() {
            if !is_markdown_deleted(&entry, &vv_for(&entry.doc_id)) {
                groups
                    .entry(entry.path.as_str().to_ascii_lowercase())
                    .or_default()
                    .push(entry);
            }
        }
        groups.into_iter().filter(|(_, v)| v.len() > 1).collect()
    }

    /// Insert or update an asset entry in `LoroMap("assets")`.
    /// Removes any existing tombstone matching `blake3` so identical bytes recreate cleanly,
    /// while leaving tombstones for older hashes intact.
    pub fn upsert_asset(
        &self,
        path: &DocPath,
        kind: AssetKind,
        blake3: &str,
        size: u64,
    ) -> Result<()> {
        let assets = self.assets_map();
        let (entry_map, mut changed) = get_or_create_map(&assets, path.as_str())?;
        if set_string_if_changed(&entry_map, KIND_KEY, kind.as_str())? {
            changed = true;
        }
        if set_string_if_changed(&entry_map, BLAKE3_KEY, blake3)? {
            changed = true;
        }
        let target_size = LoroValue::I64(size as i64);
        let size_same = matches!(
            entry_map.get(SIZE_KEY),
            Some(ValueOrContainer::Value(v)) if v == target_size
        );
        if !size_same {
            entry_map.insert(SIZE_KEY, target_size)?;
            changed = true;
        }
        if let Some(tombstones) = get_map(&entry_map, TOMBSTONES_KEY) {
            let matching_keys: Vec<String> = tombstones
                .keys()
                .filter_map(|k| {
                    let ks = k.to_string();
                    matches!(
                        tombstones.get(&ks),
                        Some(ValueOrContainer::Value(LoroValue::String(s))) if s.as_str() == blake3
                    )
                    .then_some(ks)
                })
                .collect();
            for key in matching_keys {
                tombstones.delete(&key)?;
                changed = true;
            }
        }
        if changed {
            self.0.commit();
        }
        Ok(())
    }

    /// Record a hash tombstone for `path` using its current `blake3` digest.
    /// No-op if `path` is not present in `LoroMap("assets")`.
    pub fn tombstone_asset(&self, path: &DocPath) -> Result<()> {
        let assets = self.assets_map();
        let Some(entry_map) = get_map(&assets, path.as_str()) else {
            return Ok(());
        };
        let Some(blake3) = get_string(&entry_map, BLAKE3_KEY) else {
            return Ok(());
        };
        let (tombstones, _) = get_or_create_map(&entry_map, TOMBSTONES_KEY)?;
        let peer_key = self.0.raw().peer_id().to_string();
        if set_string_if_changed(&tombstones, &peer_key, &blake3)? {
            self.0.commit();
        }
        Ok(())
    }

    pub fn asset_entry(&self, path: &DocPath) -> Option<AssetEntry> {
        let assets = self.assets_map();
        let entry_map = get_map(&assets, path.as_str())?;
        read_asset_entry(path.clone(), &entry_map)
    }

    /// All asset entries in `LoroMap("assets")`, sorted ascending by `path`.
    pub fn asset_entries(&self) -> Vec<AssetEntry> {
        let assets = self.assets_map();
        let mut entries = Vec::new();
        for key in assets.keys() {
            let key_str = key.to_string();
            if let Some(entry_map) = get_map(&assets, &key_str)
                && let Some(entry) = read_asset_entry(DocPath::new(key_str), &entry_map)
            {
                entries.push(entry);
            }
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        entries
    }
}

/// Returns `true` if the join of all valid tombstone version vectors includes `doc_vv`.
///
/// An empty `doc_vv` with any valid tombstone returns `true` (tombstoned doc with no local
/// snapshot is still deleted). Concurrent or later edits produce counters outside the merged
/// tombstone VV, so edit wins over delete.
pub fn is_markdown_deleted(entry: &MarkdownEntry, doc_vv: &loro::VersionVector) -> bool {
    if entry.tombstones.is_empty() {
        return false;
    }
    let mut merged = loro::VersionVector::default();
    let mut decoded_any = false;
    for bytes in entry.tombstones.values() {
        if let Ok(vv) = loro::VersionVector::decode(bytes) {
            merged.merge(&vv);
            decoded_any = true;
        }
    }
    decoded_any && merged.includes_vv(doc_vv)
}

/// Returns `true` if any recorded tombstone hash matches the entry's current `blake3` digest.
pub fn is_asset_deleted(entry: &AssetEntry) -> bool {
    !entry.tombstones.is_empty() && entry.tombstones.values().any(|h| h == &entry.blake3)
}

/// Build a deterministic conflict-copy path using the first 8 characters of `doc_id`.
///
/// Preserves nested directories, file extensions, and leading-dot filenames:
/// - `notes/todo.md` + `abcdefgh12345678` -> `notes/todo (conflict abcdefgh).md`
/// - `notes/schema.toml` + `abcdefgh12345678` -> `notes/schema (conflict abcdefgh).toml`
/// - `README` + `abcdefgh12345678` -> `README (conflict abcdefgh)`
/// - `.gitignore` + `abcdefgh12345678` -> `.gitignore (conflict abcdefgh)`
pub fn conflict_copy_path(path: &DocPath, doc_id: &DocId) -> DocPath {
    let id8: String = doc_id.as_str().chars().take(8).collect();
    let raw = path.as_str();
    let (dir, file) = match raw.rfind('/') {
        Some(idx) => (&raw[..idx], &raw[idx + 1..]),
        None => ("", raw),
    };
    let conflict_file = match file.rfind('.') {
        Some(dot) if dot > 0 => {
            format!("{} (conflict {id8}){}", &file[..dot], &file[dot..])
        }
        _ => format!("{file} (conflict {id8})"),
    };
    if dir.is_empty() {
        DocPath::new(conflict_file)
    } else {
        DocPath::new(format!("{dir}/{conflict_file}"))
    }
}

fn get_map(parent: &LoroMap, key: &str) -> Option<LoroMap> {
    match parent.get(key) {
        Some(ValueOrContainer::Container(container)) => container.into_map().ok(),
        _ => None,
    }
}

fn get_or_create_map(parent: &LoroMap, key: &str) -> Result<(LoroMap, bool)> {
    if let Some(existing) = get_map(parent, key) {
        return Ok((existing, false));
    }
    let map = parent.insert_container(key, LoroMap::new())?;
    Ok((map, true))
}

fn get_string(map: &LoroMap, key: &str) -> Option<String> {
    match map.get(key) {
        Some(ValueOrContainer::Value(LoroValue::String(s))) => Some(s.as_str().to_string()),
        _ => None,
    }
}

fn set_string_if_changed(map: &LoroMap, key: &str, value: &str) -> Result<bool> {
    let same = matches!(
        map.get(key),
        Some(ValueOrContainer::Value(LoroValue::String(s))) if s.as_str() == value
    );
    if same {
        return Ok(false);
    }
    map.insert(key, value)?;
    Ok(true)
}

fn read_markdown_entry(doc_id: DocId, entry_map: &LoroMap) -> Option<MarkdownEntry> {
    let path = DocPath::new(get_string(entry_map, PATH_KEY)?);
    let mut tombstones = BTreeMap::new();
    if let Some(tomb_map) = get_map(entry_map, TOMBSTONES_KEY) {
        for key in tomb_map.keys() {
            let key_str = key.to_string();
            if let Some(ValueOrContainer::Value(LoroValue::Binary(bytes))) = tomb_map.get(&key_str)
            {
                tombstones.insert(key_str, bytes.as_slice().to_vec());
            }
        }
    }
    Some(MarkdownEntry {
        doc_id,
        path,
        tombstones,
    })
}

fn read_asset_entry(path: DocPath, entry_map: &LoroMap) -> Option<AssetEntry> {
    let kind = AssetKind::from_raw(&get_string(entry_map, KIND_KEY)?)?;
    let blake3 = get_string(entry_map, BLAKE3_KEY)?;
    let size = match entry_map.get(SIZE_KEY) {
        Some(ValueOrContainer::Value(LoroValue::I64(n))) if n >= 0 => n as u64,
        Some(ValueOrContainer::Value(LoroValue::Double(n))) if n >= 0.0 => n as u64,
        _ => 0,
    };
    let mut tombstones = BTreeMap::new();
    if let Some(tomb_map) = get_map(entry_map, TOMBSTONES_KEY) {
        for key in tomb_map.keys() {
            let key_str = key.to_string();
            if let Some(ValueOrContainer::Value(LoroValue::String(hash))) = tomb_map.get(&key_str) {
                tombstones.insert(key_str, hash.as_str().to_string());
            }
        }
    }
    Some(AssetEntry {
        path,
        kind,
        blake3,
        size,
        tombstones,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        AssetKind, ProjectManifest, conflict_copy_path, is_asset_deleted, is_markdown_deleted,
    };
    use crate::tier2::LoroDocument;
    use crate::types::{BlockKind, DocId, DocPath};

    fn sync_manifests(a: &ProjectManifest, b: &ProjectManifest) {
        let from_a = a.document().export_updates(&b.version_vector()).unwrap();
        let from_b = b.document().export_updates(&a.version_vector()).unwrap();
        a.document().apply_updates(&from_b).unwrap();
        b.document().apply_updates(&from_a).unwrap();
    }

    #[test]
    fn markdown_register_rename_tombstone_edit_wins_and_delete_vs_delete() {
        let manifest_a = ProjectManifest::new();
        let id = DocId::new("doc1234567890abc");
        let p1 = DocPath::new("notes/a.md");
        let p2 = DocPath::new("notes/renamed.md");

        manifest_a.register_markdown(&id, &p1).unwrap();
        assert_eq!(
            manifest_a.markdown_entry(&id).unwrap().path,
            p1
        );

        manifest_a.rename_markdown(&id, &p2).unwrap();
        assert_eq!(
            manifest_a.markdown_entry(&id).unwrap().path,
            p2
        );

        let missing = DocId::new("missing_doc_id00");
        assert!(manifest_a.rename_markdown(&missing, &p2).is_err());
        assert!(
            manifest_a
                .tombstone_markdown(&missing, &loro::VersionVector::default())
                .is_err()
        );

        // Create two replicas of the underlying Markdown document.
        let doc_a = LoroDocument::new();
        doc_a.append_block(BlockKind::Paragraph, "initial").unwrap();
        let base_snap = doc_a.export_snapshot().unwrap();
        let doc_b = LoroDocument::import(&base_snap).unwrap();

        let manifest_b =
            ProjectManifest::from_document(LoroDocument::import(&manifest_a.document().export_snapshot().unwrap()).unwrap());

        // Peer A deletes at base VV; Peer B concurrently edits.
        manifest_a
            .tombstone_markdown(&id, &doc_a.version_vector())
            .unwrap();
        doc_b
            .append_block(BlockKind::Paragraph, "concurrent edit")
            .unwrap();

        sync_manifests(&manifest_a, &manifest_b);
        let merged_entry = manifest_a.markdown_entry(&id).unwrap();
        // Against base VV, it is deleted.
        assert!(is_markdown_deleted(&merged_entry, &doc_a.version_vector()));
        // Against empty VV (no local state yet), it is also deleted.
        assert!(is_markdown_deleted(&merged_entry, &loro::VersionVector::default()));
        // Against Peer B's concurrent edit VV, edit wins!
        assert!(!is_markdown_deleted(&merged_entry, &doc_b.version_vector()));

        // Delete vs delete: when Peer B also tombstones at its latest VV, no resurrection.
        manifest_b
            .tombstone_markdown(&id, &doc_b.version_vector())
            .unwrap();
        sync_manifests(&manifest_a, &manifest_b);
        let final_entry = manifest_a.markdown_entry(&id).unwrap();
        assert!(is_markdown_deleted(&final_entry, &doc_a.version_vector()));
        assert!(is_markdown_deleted(&final_entry, &doc_b.version_vector()));
    }

    #[test]
    fn assets_upsert_tombstone_edit_wins_and_recreate_clears_matching_hash() {
        let manifest_a = ProjectManifest::new();
        let path = DocPath::new("notes/schema.toml");
        manifest_a
            .upsert_asset(&path, AssetKind::Schema, "hash1", 42)
            .unwrap();

        let manifest_b = ProjectManifest::from_document(
            LoroDocument::import(&manifest_a.document().export_snapshot().unwrap()).unwrap(),
        );

        let entry = manifest_a.asset_entry(&path).unwrap();
        assert_eq!(entry.kind, AssetKind::Schema);
        assert_eq!(entry.blake3, "hash1");
        assert_eq!(entry.size, 42);
        assert!(!is_asset_deleted(&entry));

        // Peer A deletes hash1; Peer B updates to hash2 concurrently.
        manifest_a.tombstone_asset(&path).unwrap();
        assert!(is_asset_deleted(&manifest_a.asset_entry(&path).unwrap()));

        manifest_b
            .upsert_asset(&path, AssetKind::Schema, "hash2", 99)
            .unwrap();
        sync_manifests(&manifest_a, &manifest_b);

        let merged = manifest_a.asset_entry(&path).unwrap();
        // Peer B's new hash beats Peer A's tombstone of hash1.
        assert!(!is_asset_deleted(&merged));
        assert!(merged.tombstones.values().any(|h| h == "hash1"));

        // Recreating identical bytes (hash1) clears the matching hash1 tombstone.
        manifest_a
            .upsert_asset(&path, AssetKind::Schema, "hash1", 42)
            .unwrap();
        let recreated = manifest_a.asset_entry(&path).unwrap();
        assert!(!is_asset_deleted(&recreated));
        assert!(recreated.tombstones.is_empty());
    }

    #[test]
    fn case_folded_collisions_groups_and_sorts_by_doc_id() {
        let manifest = ProjectManifest::new();
        let id_b = DocId::new("bbbbbbbb12345678");
        let id_a = DocId::new("aaaaaaaa12345678");
        let id_c = DocId::new("cccccccc12345678");

        manifest
            .register_markdown(&id_b, &DocPath::new("notes/Note.md"))
            .unwrap();
        manifest
            .register_markdown(&id_a, &DocPath::new("notes/note.md"))
            .unwrap();
        manifest
            .register_markdown(&id_c, &DocPath::new("notes/unique.md"))
            .unwrap();

        let collisions = manifest.case_folded_collisions(|_| loro::VersionVector::default());
        assert_eq!(collisions.len(), 1);
        assert_eq!(collisions[0].0, "notes/note.md");
        let ids: Vec<&str> = collisions[0]
            .1
            .iter()
            .map(|e| e.doc_id.as_str())
            .collect();
        assert_eq!(ids, vec!["aaaaaaaa12345678", "bbbbbbbb12345678"]);
    }

    #[test]
    fn conflict_copy_path_formats_extensions_and_dotfiles() {
        let id = DocId::new("abcdefgh12345678");
        assert_eq!(
            conflict_copy_path(&DocPath::new("notes/todo.md"), &id),
            DocPath::new("notes/todo (conflict abcdefgh).md")
        );
        assert_eq!(
            conflict_copy_path(&DocPath::new("notes/schema.toml"), &id),
            DocPath::new("notes/schema (conflict abcdefgh).toml")
        );
        assert_eq!(
            conflict_copy_path(&DocPath::new("README"), &id),
            DocPath::new("README (conflict abcdefgh)")
        );
        assert_eq!(
            conflict_copy_path(&DocPath::new(".gitignore"), &id),
            DocPath::new(".gitignore (conflict abcdefgh)")
        );
        assert_eq!(
            conflict_copy_path(&DocPath::new("notes/.env.local"), &id),
            DocPath::new("notes/.env (conflict abcdefgh).local")
        );
    }
}
