//! `set` and `new` document mutations.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::backend::DataBackend;
use crate::error::{Error, Result};
use crate::projection::{DocumentSnapshot, MarkdownProjection};
use crate::tier1::schema::{
    RawProperty, TypeFolder, expand_default, parse_required_section, render_filename,
};
use crate::types::{Block, BlockId, BlockKind, DocPath, PropertyType, PropertyValue};

/// A request to create a document from a type schema.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewDocumentRequest {
    /// Type folder name.
    pub type_name: String,
    /// Explicit project-relative path.
    pub path: Option<String>,
    /// Frontmatter values supplied on the command line.
    pub vars: BTreeMap<String, String>,
    /// Optional title.
    pub title: Option<String>,
    /// Fill missing required values and sections with placeholders.
    pub placeholders: bool,
    /// Render but do not write.
    pub dry_run: bool,
}

/// Result of creating or previewing a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewDocumentResult {
    /// Project-relative path that was or would be written.
    pub path: String,
    /// Rendered Markdown.
    pub content: String,
    /// True when the file was written.
    pub created: bool,
}

/// One frontmatter change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetOutcome {
    /// Document changed.
    pub doc_path: String,
    /// Property key.
    pub property: String,
    /// Previous display value.
    pub old: Option<String>,
    /// New display value.
    pub new: String,
}

impl DataBackend {
    /// Apply frontmatter property updates to a set of documents.
    pub fn set_properties(
        &mut self,
        docs: &[DocPath],
        updates: &[(String, String)],
        string_mode: bool,
        write: bool,
    ) -> Result<Vec<SetOutcome>> {
        let mut outcomes = Vec::new();
        for doc in docs {
            let snapshot = if write {
                self.load(doc)?;
                self.snapshot_of(doc)?
            } else {
                self.snapshot_readonly(doc)?
            };
            let type_name = self.type_for(doc);
            let folder = type_name
                .as_ref()
                .and_then(|name| self.folder_for_type(name.as_str()));
            let mut parsed_updates = Vec::with_capacity(updates.len());
            for (key, raw) in updates {
                let old = snapshot.property(key).map(PropertyValue::display_value);
                let value = coerce_property(folder, key, raw, string_mode)?;
                outcomes.push(SetOutcome {
                    doc_path: doc.to_string(),
                    property: key.clone(),
                    old,
                    new: raw.clone(),
                });
                parsed_updates.push((key.as_str(), value));
            }
            if write {
                let document = self.open_doc(doc)?;
                for (key, value) in &parsed_updates {
                    document.set_property(key, value)?;
                }
                self.flush_frontmatter(doc)?;
            }
        }
        Ok(outcomes)
    }

    /// Create a document from a type schema.
    pub fn new_document(&mut self, request: &NewDocumentRequest) -> Result<NewDocumentResult> {
        let folder = self.resolve_folder_for_type(&request.type_name)?;
        let mut values: BTreeMap<String, PropertyValue> = BTreeMap::new();
        for (key, raw) in &request.vars {
            values.insert(key.clone(), coerce_property(Some(&folder), key, raw, false)?);
        }
        if let Some(title) = &request.title {
            values.insert("title".into(), PropertyValue::String(title.clone()));
        }
        for (key, raw) in &folder.schema.defaults {
            if !values.contains_key(key) {
                let expanded = expand_default(raw);
                values.insert(
                    key.clone(),
                    coerce_property(Some(&folder), key, &expanded, false)?,
                );
            }
        }
        let mut missing = Vec::new();
        for required in &folder.schema.required {
            if values
                .get(required)
                .is_none_or(|value| matches!(value, PropertyValue::Null))
            {
                missing.push(required.clone());
            }
        }
        if !missing.is_empty() && !request.placeholders {
            return Err(Error::Invalid(format!(
                "missing required propert{} for type `{}`: {}",
                if missing.len() == 1 { "y" } else { "ies" },
                request.type_name,
                missing.join(", ")
            )));
        }
        for required in missing {
            let placeholder = folder.schema.properties.get(&required).map_or(
                PropertyValue::String("TBD".into()),
                placeholder_for_property,
            );
            values.insert(required, placeholder);
        }
        if request.placeholders {
            for (key, property) in &folder.schema.properties {
                values
                    .entry(key.clone())
                    .or_insert_with(|| placeholder_for_property(property));
            }
        }

        let path = match request.path.as_deref() {
            Some(path) => {
                let raw = path.trim();
                if raw.contains("..")
                    || Path::new(raw).is_absolute()
                    || raw.starts_with('/')
                    || raw.starts_with('\\')
                {
                    return Err(Error::Invalid(format!(
                        "path `{raw}` escapes the type folder"
                    )));
                }
                let path = DocPath::new(raw);
                let folder_prefix = format!("{}/", folder.dir);
                if folder.dir.is_empty() || path.as_str().starts_with(&folder_prefix) {
                    path
                } else if raw.contains('/') || raw.contains('\\') {
                    return Err(Error::Invalid(format!(
                        "path `{raw}` is outside type folder `{}`",
                        folder.dir
                    )));
                } else {
                    DocPath::new(format!("{}/{}", folder.dir, path.as_str()))
                }
            }
            None => {
                let file_name = render_filename(&self.root, &folder, &values)?;
                DocPath::new(format!("{}/{}", folder.dir, file_name))
            }
        };
        let destination = path.to_fs_path(&self.root);
        if destination.exists() {
            return Err(Error::Invalid(format!(
                "destination already exists: {}",
                path.as_str()
            )));
        }

        let mut blocks = Vec::new();
        for section in &folder.schema.required_sections {
            let (level, text) = parse_required_section(section)?;
            let mut block = Block::new(
                BlockId::generate(),
                BlockKind::Heading,
                format!("{} {}", "#".repeat(level as usize), text),
            );
            block
                .meta
                .insert("level".into(), serde_json::Value::from(level));
            blocks.push(block);
            if request.placeholders {
                blocks.push(Block::new(BlockId::generate(), BlockKind::Paragraph, "TBD"));
            }
        }
        let snapshot = DocumentSnapshot {
            frontmatter: values.into_iter().collect(),
            blocks,
        };
        let content = self.projection.render(&path, &snapshot, &[])?;
        if request.dry_run {
            return Ok(NewDocumentResult {
                path: path.to_string(),
                content,
                created: false,
            });
        }

        if let Some(parent) = destination.parent()
            && !parent.exists()
        {
            return Err(Error::Invalid(format!(
                "destination directory `{}` does not exist",
                parent.display()
            )));
        }
        self.create_document(&path, &snapshot)?;
        Ok(NewDocumentResult {
            path: path.to_string(),
            content,
            created: true,
        })
    }
}

pub(crate) fn coerce_property(
    folder: Option<&TypeFolder>,
    key: &str,
    raw: &str,
    force_string: bool,
) -> Result<PropertyValue> {
    if force_string {
        return Ok(PropertyValue::String(raw.to_string()));
    }
    let kind = folder.and_then(|folder| folder.property_type(key));
    Ok(match kind {
        Some(PropertyType::Boolean) => PropertyValue::Bool(matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "true" | "yes" | "1" | "on"
        )),
        Some(PropertyType::Number) => PropertyValue::Number(
            raw.trim()
                .parse()
                .map_err(|_| Error::Invalid(format!("`{raw}` is not a number for `{key}`")))?,
        ),
        Some(PropertyType::List) => {
            let json: serde_json::Value = if raw.trim_start().starts_with('[') {
                serde_json::from_str(raw)
                    .map_err(|e| Error::Invalid(format!("invalid list for `{key}`: {e}")))?
            } else {
                serde_json::Value::Array(
                    raw.split(',')
                        .map(|item| serde_json::Value::String(item.trim().to_string()))
                        .collect(),
                )
            };
            PropertyValue::from_json(&json)
        }
        Some(PropertyType::Map) => {
            let json: serde_json::Value = serde_json::from_str(raw)
                .map_err(|e| Error::Invalid(format!("invalid map for `{key}`: {e}")))?;
            if !json.is_object() {
                return Err(Error::Invalid(format!(
                    "invalid map for `{key}`: expected JSON object"
                )));
            }
            PropertyValue::from_json(&json)
        }
        _ => PropertyValue::String(raw.to_string()),
    })
}

fn placeholder_for_property(property: &RawProperty) -> PropertyValue {
    match property.property_type() {
        Some(PropertyType::List) => PropertyValue::List(Vec::new()),
        Some(PropertyType::Map) => PropertyValue::Map(serde_json::Map::new()),
        Some(PropertyType::Boolean) => PropertyValue::Bool(false),
        Some(PropertyType::Number) => PropertyValue::Number(0.0),
        _ if property.kind.as_deref() == Some("enum") => property
            .values
            .first()
            .map_or(PropertyValue::String("TBD".into()), |value| {
                PropertyValue::String(value.clone())
            }),
        _ => PropertyValue::String("TBD".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::{NewDocumentRequest, coerce_property};
    use crate::backend::DataBackend;
    use crate::tier1::schema::TypeFolder;
    use crate::types::PropertyValue;

    #[test]
    fn coerces_schema_defaults_and_json_maps() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("tasks")).unwrap();
        std::fs::write(
            dir.path().join("tasks/schema.toml"),
            "required = [\"title\"]\n\
             [defaults]\npriority = \"3\"\ndone = \"false\"\n\
             [properties.title]\ntype = \"string\"\n\
             [properties.priority]\ntype = \"number\"\n\
             [properties.done]\ntype = \"boolean\"\n\
             [properties.meta]\ntype = \"object\"\n",
        )
        .unwrap();
        let mut backend = DataBackend::open(dir.path()).unwrap();
        let res = backend
            .new_document(&NewDocumentRequest {
                type_name: "tasks".into(),
                title: Some("Check".into()),
                dry_run: true,
                ..NewDocumentRequest::default()
            })
            .unwrap();
        assert!(res.content.contains("priority: 3"), "{}", res.content);
        assert!(res.content.contains("done: false"), "{}", res.content);

        let folder = TypeFolder::load(dir.path(), "tasks").unwrap();
        let map = coerce_property(Some(&folder), "meta", r#"{"a":1,"b":"two"}"#, false).unwrap();
        assert!(matches!(map, PropertyValue::Map(m) if m.get("a") == Some(&serde_json::json!(1))));
    }
}
