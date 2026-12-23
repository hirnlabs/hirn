//! Shared types for the Hirn data backend.
//!
//! No tier dependency is allowed here.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Project-relative, forward-slashed document path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct DocPath(String);

impl DocPath {
    /// Normalise to a project-relative, forward-slashed path that cannot escape root.
    pub fn new(path: impl AsRef<Path>) -> Self {
        let raw = path.as_ref().to_string_lossy().replace('\\', "/");
        let mut parts: Vec<&str> = Vec::new();
        for part in raw.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                _ if parts.is_empty() && is_windows_drive(part) => {}
                _ => parts.push(part),
            }
        }
        Self(parts.join("/"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Resolve against `root`, dropping any `.`/`..` components.
    pub fn to_fs_path(&self, root: &Path) -> PathBuf {
        let mut path = root.to_path_buf();
        for part in self
            .0
            .split('/')
            .filter(|part| !part.is_empty() && *part != "." && *part != "..")
        {
            path.push(part);
        }
        path
    }

    /// File stem without directories or `.md`, e.g. `note` for `folder/note.md`.
    pub fn stem(&self) -> &str {
        let file = self.0.rsplit('/').next().unwrap_or(&self.0);
        file.strip_suffix(".md").unwrap_or(file)
    }

    /// Directory part, empty at project root.
    pub fn parent_dir(&self) -> &str {
        match self.0.rfind('/') {
            Some(idx) => &self.0[..idx],
            None => "",
        }
    }
}

fn is_windows_drive(part: &str) -> bool {
    let bytes = part.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

impl<'de> Deserialize<'de> for DocPath {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(Self::new(String::deserialize(deserializer)?))
    }
}

impl fmt::Display for DocPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for DocPath {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for DocPath {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// Stable 10-character block identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BlockId(String);

impl BlockId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn generate() -> Self {
        Self(nanoid::nanoid!(10))
    }

    /// Deterministic id from block kind, text, and occurrence (path-independent).
    pub fn deterministic(kind: &str, text: &str, occurrence: usize) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(kind.as_bytes());
        hasher.update(b"\0");
        hasher.update(text.as_bytes());
        hasher.update(b"\0");
        hasher.update(&(occurrence as u64).to_le_bytes());
        let hex = hasher.finalize().to_hex();
        Self(hex[..10].to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for BlockId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl From<String> for BlockId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// Type name derived from a type folder's directory name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TypeName(String);

impl TypeName {
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Derived SQLite view name: `type_<name>`.
    pub fn view_name(&self) -> String {
        format!("type_{}", self.0)
    }
}

impl fmt::Display for TypeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    Paragraph,
    Heading,
    Task,
    Code,
    Quote,
    ListItem,
    ThematicBreak,
    Table,
    Other(String),
}

impl BlockKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Paragraph => "paragraph",
            Self::Heading => "heading",
            Self::Task => "task",
            Self::Code => "code",
            Self::Quote => "quote",
            Self::ListItem => "list_item",
            Self::ThematicBreak => "thematic_break",
            Self::Table => "table",
            Self::Other(raw) => raw,
        }
    }

    pub fn from_raw(raw: &str) -> Self {
        match raw {
            "paragraph" => Self::Paragraph,
            "heading" => Self::Heading,
            "task" => Self::Task,
            "code" => Self::Code,
            "quote" => Self::Quote,
            "list_item" => Self::ListItem,
            "thematic_break" => Self::ThematicBreak,
            "table" => Self::Table,
            other => Self::Other(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Block {
    pub id: BlockId,
    pub kind: BlockKind,
    pub text: String,
    pub meta: serde_json::Map<String, serde_json::Value>,
}

impl Block {
    pub const TEXT_KEY: &'static str = "text";

    pub fn new(id: BlockId, kind: BlockKind, text: impl Into<String>) -> Self {
        Self {
            id,
            kind,
            text: text.into(),
            meta: serde_json::Map::new(),
        }
    }

    pub fn heading_level(&self) -> Option<u8> {
        self.meta
            .get("level")
            .and_then(serde_json::Value::as_u64)
            .and_then(|level| u8::try_from(level).ok())
    }

    pub fn task_checked(&self) -> Option<bool> {
        self.meta
            .get("checked")
            .and_then(serde_json::Value::as_bool)
    }

    /// `<!-- ^id -->` anchor comment for this block.
    pub fn anchor(&self) -> String {
        format!("<!-- ^{} -->", self.id)
    }
}

/// Frontmatter property value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PropertyValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    List(Vec<PropertyValue>),
    Map(serde_json::Map<String, serde_json::Value>),
}

impl PropertyValue {
    pub fn type_name(&self) -> PropertyType {
        match self {
            Self::Null => PropertyType::Null,
            Self::Bool(_) => PropertyType::Boolean,
            Self::Number(_) => PropertyType::Number,
            Self::String(_) => PropertyType::String,
            Self::List(_) => PropertyType::List,
            Self::Map(_) => PropertyType::Map,
        }
    }

    pub fn to_sql(&self) -> serde_json::Value {
        match self {
            Self::Null => serde_json::Value::Null,
            Self::Bool(v) => serde_json::Value::Bool(*v),
            Self::Number(v) => serde_json::Number::from_f64(*v)
                .map_or(serde_json::Value::Null, serde_json::Value::Number),
            Self::String(v) => serde_json::Value::String(v.clone()),
            Self::List(_) | Self::Map(_) => {
                serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
            }
        }
    }

    pub fn from_json(value: &serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(v) => Self::Bool(*v),
            serde_json::Value::Number(v) => Self::Number(v.as_f64().unwrap_or_default()),
            serde_json::Value::String(v) => Self::String(v.clone()),
            serde_json::Value::Array(items) => {
                Self::List(items.iter().map(Self::from_json).collect())
            }
            serde_json::Value::Object(map) => Self::Map(map.clone()),
        }
    }

    pub fn display_value(&self) -> String {
        match self {
            Self::Null => String::new(),
            Self::String(value) => value.clone(),
            other => serde_json::to_string(&other.to_sql()).unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropertyType {
    Null,
    Boolean,
    Number,
    String,
    List,
    Map,
}

impl PropertyType {
    pub fn from_schema_kind(kind: &str) -> Option<Self> {
        match kind.trim().to_ascii_lowercase().as_str() {
            "null" => Some(Self::Null),
            "boolean" | "bool" => Some(Self::Boolean),
            "number" | "integer" | "float" => Some(Self::Number),
            "string" | "text" => Some(Self::String),
            "list" | "array" | "object-list" => Some(Self::List),
            "map" | "object" => Some(Self::Map),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Boolean => "boolean",
            Self::Number => "number",
            Self::String => "string",
            Self::List => "list",
            Self::Map => "map",
        }
    }

    pub fn sql_type(&self) -> &'static str {
        match self {
            Self::Null => "NULL",
            Self::Boolean => "INTEGER",
            Self::Number => "REAL",
            Self::String | Self::List | Self::Map => "TEXT",
        }
    }
}

/// In-memory document representation shared across tiers.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DocumentSnapshot {
    pub frontmatter: Vec<(String, PropertyValue)>,
    pub blocks: Vec<Block>,
}

impl DocumentSnapshot {
    pub fn property(&self, key: &str) -> Option<&PropertyValue> {
        self.frontmatter
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    pub fn string_property(&self, key: &str) -> Option<String> {
        match self.property(key)? {
            PropertyValue::String(value) => Some(value.clone()),
            _ => None,
        }
    }

    pub fn block(&self, id: &BlockId) -> Option<&Block> {
        self.blocks.iter().find(|block| &block.id == id)
    }
}

/// Stable handle referencing a document, block, or frontmatter property.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NodeHandle {
    pub doc_path: DocPath,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<BlockId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub property_key: Option<String>,
}

impl NodeHandle {
    pub fn document(doc_path: impl Into<DocPath>) -> Self {
        Self {
            doc_path: doc_path.into(),
            block_id: None,
            property_key: None,
        }
    }

    pub fn block(doc_path: impl Into<DocPath>, block_id: impl Into<BlockId>) -> Self {
        Self {
            doc_path: doc_path.into(),
            block_id: Some(block_id.into()),
            property_key: None,
        }
    }

    pub fn property(doc_path: impl Into<DocPath>, key: impl Into<String>) -> Self {
        Self {
            doc_path: doc_path.into(),
            block_id: None,
            property_key: Some(key.into()),
        }
    }
}

/// On-disk paths inside `<project>/.hirn/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectLayout {
    root: PathBuf,
}

impl ProjectLayout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn hirn_dir(&self) -> PathBuf {
        self.root.join(".hirn")
    }

    pub fn index_db(&self) -> PathBuf {
        self.hirn_dir().join("index.db")
    }

    pub fn graph_db(&self) -> PathBuf {
        self.hirn_dir().join("graph.grafeo")
    }

    pub fn crdt_db(&self) -> PathBuf {
        self.hirn_dir().join("crdt.db")
    }

    pub fn models_dir() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".hirn")
            .join("models")
    }
}

pub(crate) fn is_ignored_dir(name: &str) -> bool {
    name.starts_with('.') || name == "target" || name == "node_modules"
}
