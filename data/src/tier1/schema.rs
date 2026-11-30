//! Type folder discovery and `schema.toml` loading.
//!
//! A type folder is a project directory holding a `schema.toml`. Its directory
//! name is the type name, and every declared property gets a generated
//! `type_<name>` SQLite view plus a partial index on `properties` (HIR-79).
//!
//! These types live in Tier 1 because a type folder is a Markdown convention
//! first; Tier 3 consumes them when it builds its views.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use hyalo_core::schema::{PropertyConstraint, SchemaBind, SchemaConfig, TypeSchema};
use indexmap::IndexMap;
use serde::Deserialize;

use crate::error::{Error, Result};
use crate::types::{PropertyType, PropertyValue, TypeName};

/// The raw `schema.toml` shape.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawTypeSchema {
    /// Property keys that must be present in every document of this type.
    #[serde(default)]
    pub required: Vec<String>,
    /// Filename template for new documents of this type.
    #[serde(default)]
    pub filename: Option<String>,
    /// Required body sections in order, each `"## Heading"`.
    #[serde(default, alias = "required-sections")]
    pub required_sections: Vec<String>,
    /// Default values applied to new documents.
    #[serde(default)]
    pub defaults: std::collections::BTreeMap<String, String>,
    /// Per-property declarations.
    #[serde(default)]
    pub properties: std::collections::BTreeMap<String, RawProperty>,
}

/// One declared property, including its optional validation constraints.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawProperty {
    /// One of `string`, `number`, `boolean`, `date`, `datetime`, `datetime-tz`,
    /// `list`, `enum`, `object-list`.
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    /// Allowed values for an `enum` property.
    #[serde(default)]
    pub values: Vec<String>,
    /// Regex a `string` value must match.
    #[serde(default)]
    pub pattern: Option<String>,
    /// Inclusive minimum length of a `string` value.
    #[serde(default)]
    pub min_length: Option<usize>,
    /// Inclusive maximum length of a `string` value.
    #[serde(default)]
    pub max_length: Option<usize>,
    /// Inclusive minimum of a `number` value.
    #[serde(default)]
    pub minimum: Option<f64>,
    /// Inclusive maximum of a `number` value.
    #[serde(default)]
    pub maximum: Option<f64>,
    /// Keys every `object-list` item must carry.
    #[serde(default)]
    pub required_keys: Vec<String>,
    /// When set, the only keys an `object-list` item may carry.
    #[serde(default)]
    pub allowed_keys: Option<Vec<String>>,
    /// Per-key regexes applied to `object-list` item values.
    #[serde(default)]
    pub key_patterns: IndexMap<String, String>,
}

impl RawProperty {
    /// Normalised property value type, if declared.
    pub fn property_type(&self) -> Option<PropertyType> {
        self.kind
            .as_deref()
            .and_then(PropertyType::from_schema_kind)
    }
}

/// A loaded type folder.
#[derive(Debug, Clone)]
pub struct TypeFolder {
    /// Type name, derived from the folder's directory name.
    pub name: TypeName,
    /// Directory, relative to the project root, forward-slashed.
    pub dir: String,
    /// Parsed `schema.toml`.
    pub schema: RawTypeSchema,
}

impl TypeFolder {
    /// Parse `<dir>/schema.toml`.
    pub fn load(project_root: &Path, dir: &str) -> Result<Self> {
        let path = project_root.join(dir).join("schema.toml");
        let raw = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        let schema: RawTypeSchema =
            toml::from_str(&raw).map_err(|e| Error::Schema(format!("{}: {e}", path.display())))?;
        let name = PathBuf::from(dir)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| Error::Schema(format!("type folder has no name: {dir}")))?;
        Ok(Self {
            name: TypeName::new(name),
            dir: dir.to_string(),
            schema,
        })
    }

    /// Declared property names, sorted.
    pub fn property_names(&self) -> Vec<String> {
        self.schema.properties.keys().cloned().collect()
    }

    /// Normalised property value type for a declared property key.
    pub fn property_type(&self, property: &str) -> Option<PropertyType> {
        self.schema
            .properties
            .get(property)
            .and_then(RawProperty::property_type)
    }

    /// The SQLite storage class for one declared property.
    pub fn property_sql_type(&self, property: &str) -> &'static str {
        match self.property_type(property) {
            Some(PropertyType::Number) => "REAL",
            Some(PropertyType::Boolean) => "INTEGER",
            _ => "TEXT",
        }
    }
}

/// Every type folder below `project_root`, ignoring `.hirn/` and `.git/`.
pub fn discover(project_root: &Path) -> Result<Vec<TypeFolder>> {
    let mut found = Vec::new();
    let mut stack = vec![project_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|e| Error::io(&dir, e))?;
        for entry in entries {
            let entry = entry.map_err(|e| Error::io(&dir, e))?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if crate::types::is_ignored_dir(&name) {
                continue;
            }
            if path.join("schema.toml").is_file() {
                let rel = path
                    .strip_prefix(project_root)
                    .map_err(|e| Error::Schema(e.to_string()))?
                    .to_string_lossy()
                    .replace('\\', "/");
                found.push(TypeFolder::load(project_root, &rel)?);
            }
            stack.push(path);
        }
    }
    found.sort_by(|a, b| a.dir.cmp(&b.dir));
    Ok(found)
}

/// Build the `hyalo-core` schema config from the discovered type folders.
///
/// Each type folder's directory is bound by glob, so a document without an
/// explicit `type:` still resolves to its folder's type.
pub fn schema_config(folders: &[TypeFolder]) -> SchemaConfig {
    let mut types = std::collections::HashMap::new();
    let mut bind = Vec::new();
    for folder in folders {
        let mut type_schema = TypeSchema {
            required: folder.schema.required.clone(),
            filename_template: folder.schema.filename.clone(),
            defaults: folder
                .schema
                .defaults
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            properties: std::collections::HashMap::new(),
            required_sections: folder.schema.required_sections.clone(),
        };
        for (key, prop) in &folder.schema.properties {
            if let Some(constraint) = constraint_for(prop) {
                type_schema.properties.insert(key.clone(), constraint);
            }
        }
        types.insert(folder.name.as_str().to_string(), type_schema);
        bind.push((
            format!("{}/**/*.md", folder.dir),
            folder.name.as_str().to_string(),
        ));
    }
    SchemaConfig {
        default: TypeSchema::default(),
        types,
        exempt: Default::default(),
        bind: SchemaBind::new(bind),
    }
}

fn constraint_for(prop: &RawProperty) -> Option<PropertyConstraint> {
    Some(match prop.kind.as_deref()? {
        "string" => PropertyConstraint::String {
            pattern: prop.pattern.clone(),
            min_length: prop.min_length,
            max_length: prop.max_length,
        },
        "number" => PropertyConstraint::Number {
            minimum: prop.minimum,
            maximum: prop.maximum,
        },
        "boolean" => PropertyConstraint::Boolean,
        "date" => PropertyConstraint::Date,
        "datetime" => PropertyConstraint::DateTime,
        "datetime-tz" => PropertyConstraint::DateTimeTz,
        "list" => PropertyConstraint::List,
        "enum" => PropertyConstraint::Enum {
            values: prop.values.clone(),
        },
        "object-list" => PropertyConstraint::ObjectList {
            required_keys: prop.required_keys.clone(),
            allowed_keys: prop.allowed_keys.clone(),
            key_patterns: prop.key_patterns.clone(),
        },
        _ => return None,
    })
}

/// Discover every type folder and build one merged `hyalo-core` schema.
pub fn load_project_schema(project_root: &Path) -> Result<SchemaConfig> {
    let folders = discover(project_root)?;
    Ok(schema_config(&folders))
}

pub(crate) type PropertyFilter = hyalo_core::filter::PropertyFilter;

pub(crate) fn expand_default(raw: &str) -> String {
    hyalo_core::schema::expand_default(raw)
}

pub(crate) fn parse_required_section(section: &str) -> Result<(u8, String)> {
    hyalo_core::schema::parse_required_section_entry(section).map_err(Error::Schema)
}

pub(crate) fn render_filename(
    root: &Path,
    folder: &TypeFolder,
    values: &BTreeMap<String, PropertyValue>,
) -> Result<String> {
    let template = folder
        .schema
        .filename
        .clone()
        .unwrap_or_else(|| "{slug}.md".to_string());
    hyalo_core::filename_template::FilenameTemplate::parse(&template)
        .map_err(|error| Error::Invalid(format!("invalid filename template: {error}")))?;
    let title = values.get("title").map(PropertyValue::display_value);
    let slug = values
        .get("slug")
        .map(PropertyValue::display_value)
        .filter(|slug| !slug.is_empty())
        .or_else(|| title.as_deref().map(slugify))
        .filter(|slug| !slug.is_empty())
        .unwrap_or_else(|| "untitled".to_string());
    let date = expand_default("$today");
    let n = next_sequence(root, &folder.dir, &template)?;
    let mut rendered = template.replace("{slug}", &slug).replace("{date}", &date);
    while let Some(start) = rendered.find("{n") {
        let Some(end) = rendered[start..].find('}') else {
            break;
        };
        let spec = &rendered[start + 2..start + end];
        let width = spec
            .strip_prefix(":0")
            .and_then(|width| width.parse::<usize>().ok())
            .unwrap_or(0);
        let number = if width == 0 {
            n.to_string()
        } else {
            format!("{n:0width$}")
        };
        rendered.replace_range(start..start + end + 1, &number);
    }
    if rendered.contains('{') || rendered.contains('}') {
        return Err(Error::Invalid(format!(
            "unresolved filename placeholder in `{template}`"
        )));
    }
    Ok(rendered)
}

fn next_sequence(root: &Path, folder: &str, template: &str) -> Result<usize> {
    if !template.contains("{n") {
        return Ok(1);
    }
    let mut parts: Vec<&str> = template.split('/').collect();
    let file_template = parts.pop().unwrap_or(template);
    let scan = if parts.is_empty() {
        root.join(folder)
    } else {
        root.join(folder).join(parts.join("/"))
    };
    if !scan.exists() {
        return Ok(1);
    }
    let mut max = 0usize;
    for entry in std::fs::read_dir(&scan).map_err(|e| Error::io(&scan, e))? {
        let entry = entry.map_err(|e| Error::io(&scan, e))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(number) = sequence_in_filename(&name, file_template) {
            max = max.max(number);
        }
    }
    Ok(max + 1)
}

fn sequence_in_filename(name: &str, template: &str) -> Option<usize> {
    fn matches(pattern: &[u8], text: &[u8], number: &mut Option<usize>) -> bool {
        if pattern.is_empty() {
            return text.is_empty();
        }
        if pattern[0] != b'{' {
            return !text.is_empty()
                && pattern[0] == text[0]
                && matches(&pattern[1..], &text[1..], number);
        }
        let Some(close) = pattern.iter().position(|byte| *byte == b'}') else {
            return false;
        };
        let Ok(token) = std::str::from_utf8(&pattern[1..close]) else {
            return false;
        };
        let rest = &pattern[close + 1..];
        if token == "n" || token.starts_with("n:0") {
            let digits = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
            if digits == 0 {
                return false;
            }
            let Ok(parsed) = std::str::from_utf8(&text[..digits]).unwrap_or("").parse() else {
                return false;
            };
            let previous = number.replace(parsed);
            if matches(rest, &text[digits..], number) {
                return true;
            }
            *number = previous;
            return false;
        }
        let (allowed, minimum): (fn(u8) -> bool, usize) = match token {
            "slug" => (
                |byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_',
                1,
            ),
            "date" => (|byte| byte.is_ascii_digit() || byte == b'-', 4),
            _ => return false,
        };
        let length = text.iter().take_while(|byte| allowed(**byte)).count();
        length >= minimum && matches(rest, &text[length..], number)
    }
    let mut number = None;
    if matches(template.as_bytes(), name.as_bytes(), &mut number) {
        number
    } else {
        None
    }
}

fn slugify(value: &str) -> String {
    let mut slug = String::new();
    let mut dash = false;
    for character in value.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            slug.push(character);
            dash = false;
        } else if !dash && !slug.is_empty() {
            slug.push('-');
            dash = true;
        }
    }
    slug.trim_matches('-').to_string()
}

pub(crate) fn parse_property_filters(raws: &[String]) -> Result<Vec<PropertyFilter>> {
    raws.iter()
        .map(|raw| {
            hyalo_core::filter::parse_property_filter(raw)
                .map_err(|error| Error::Invalid(format!("invalid property filter `{raw}`: {error}")))
        })
        .collect()
}

pub(crate) fn matches_property_filters(
    props: &IndexMap<String, serde_json::Value>,
    filters: &[PropertyFilter],
    tags: &[String],
) -> bool {
    hyalo_core::filter::matches_frontmatter_filters(props, filters, tags)
}
