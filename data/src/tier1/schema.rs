//! Type folder discovery and `schema.toml` loading.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use hyalo_core::schema::{PropertyConstraint, SchemaBind, SchemaConfig, TypeSchema};
use indexmap::IndexMap;
use serde::Deserialize;

use crate::error::{Error, Result};
use crate::types::{PropertyType, PropertyValue, TypeName};

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawTypeSchema {
    #[serde(default)]
    pub required: Vec<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default, alias = "required-sections")]
    pub required_sections: Vec<String>,
    #[serde(default)]
    pub defaults: BTreeMap<String, String>,
    #[serde(default)]
    pub properties: BTreeMap<String, RawProperty>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawProperty {
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub values: Vec<String>,
    #[serde(default)]
    pub pattern: Option<String>,
    #[serde(default)]
    pub min_length: Option<usize>,
    #[serde(default)]
    pub max_length: Option<usize>,
    #[serde(default)]
    pub minimum: Option<f64>,
    #[serde(default)]
    pub maximum: Option<f64>,
    #[serde(default)]
    pub required_keys: Vec<String>,
    #[serde(default)]
    pub allowed_keys: Option<Vec<String>>,
    #[serde(default)]
    pub key_patterns: IndexMap<String, String>,
}

impl RawProperty {
    pub fn property_type(&self) -> Option<PropertyType> {
        self.kind
            .as_deref()
            .and_then(PropertyType::from_schema_kind)
    }
}

#[derive(Debug, Clone)]
pub struct TypeFolder {
    pub name: TypeName,
    pub dir: String,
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

    pub fn property_names(&self) -> Vec<String> {
        self.schema.properties.keys().cloned().collect()
    }

    pub fn property_type(&self, property: &str) -> Option<PropertyType> {
        self.schema
            .properties
            .get(property)
            .and_then(RawProperty::property_type)
    }

    pub fn property_sql_type(&self, property: &str) -> &'static str {
        self.property_type(property)
            .filter(|t| *t != PropertyType::Null)
            .map_or("TEXT", |t| t.sql_type())
    }
}

/// Walk non-ignored entries below `root`.
pub(crate) fn walk_project(
    root: &Path,
    mut visit: impl FnMut(&Path, &str) -> Result<()>,
) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|e| Error::io(&dir, e))? {
            let entry = entry.map_err(|e| Error::io(&dir, e))?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if crate::types::is_ignored_dir(&name) {
                continue;
            }
            visit(&path, &name)?;
            if path.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

/// Discover every type folder below `project_root`.
pub fn discover(project_root: &Path) -> Result<Vec<TypeFolder>> {
    let mut found = Vec::new();
    walk_project(project_root, |path, _| {
        if path.is_dir() && path.join("schema.toml").is_file() {
            let rel = path
                .strip_prefix(project_root)
                .map_err(|e| Error::Schema(e.to_string()))?
                .to_string_lossy()
                .replace('\\', "/");
            found.push(TypeFolder::load(project_root, &rel)?);
        }
        Ok(())
    })?;
    found.sort_by(|a, b| a.dir.cmp(&b.dir));
    Ok(found)
}

pub(crate) fn schema_fingerprint(root: &Path) -> Result<String> {
    let dirs: Vec<String> = discover(root)?.into_iter().map(|f| f.dir).collect();
    schema_fingerprint_from_dirs(root, &dirs)
}

pub(crate) fn schema_fingerprint_from_dirs(root: &Path, dirs: &[String]) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    for dir in dirs {
        hasher.update(dir.as_bytes());
        let path = root.join(dir).join("schema.toml");
        let bytes = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
        hasher.update(&bytes);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Build the `hyalo-core` schema config from discovered type folders.
pub fn schema_config(folders: &[TypeFolder]) -> SchemaConfig {
    let mut types = std::collections::HashMap::new();
    let mut bind = Vec::new();
    for folder in folders {
        let mut type_schema = TypeSchema {
            required: folder.schema.required.clone(),
            filename_template: folder.schema.filename.clone(),
            defaults: folder.schema.defaults.clone().into_iter().collect(),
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
    let template = folder.schema.filename.as_deref().unwrap_or("{slug}.md");
    hyalo_core::filename_template::FilenameTemplate::parse(template)
        .map_err(|error| Error::Invalid(format!("invalid filename template: {error}")))?;
    let slug = values
        .get("slug")
        .map(PropertyValue::display_value)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            values
                .get("title")
                .map(|v| slugify(&v.display_value()))
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "untitled".to_string());
    let n = next_sequence(root, &folder.dir, template)?;
    let mut rendered = template
        .replace("{slug}", &slug)
        .replace("{date}", &expand_default("$today"));
    while let Some(start) = rendered.find("{n") {
        let Some(end) = rendered[start..].find('}') else {
            break;
        };
        let width = rendered[start + 2..start + end]
            .strip_prefix(":0")
            .and_then(|w| w.parse::<usize>().ok())
            .unwrap_or(0);
        rendered.replace_range(start..start + end + 1, &format!("{n:0width$}"));
    }
    if rendered.contains(['{', '}']) {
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
    let scan = parts
        .iter()
        .fold(root.join(folder), |path, part| path.join(part));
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
        let Some((&first, tail)) = pattern.split_first() else {
            return text.is_empty();
        };
        if first != b'{' {
            return text.first() == Some(&first) && matches(tail, &text[1..], number);
        }
        let Some(close) = tail.iter().position(|byte| *byte == b'}') else {
            return false;
        };
        let Ok(token) = std::str::from_utf8(&tail[..close]) else {
            return false;
        };
        let rest = &tail[close + 1..];
        if token == "n" || token.starts_with("n:0") {
            let digits = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
            if digits == 0 {
                return false;
            }
            let Ok(parsed) = std::str::from_utf8(&text[..digits])
                .unwrap_or("")
                .parse()
            else {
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
            "slug" => (|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_', 1),
            "date" => (|b| b.is_ascii_digit() || b == b'-', 4),
            _ => return false,
        };
        let length = text.iter().take_while(|b| allowed(**b)).count();
        length >= minimum && matches(rest, &text[length..], number)
    }

    let mut number = None;
    matches(template.as_bytes(), name.as_bytes(), &mut number)
        .then_some(number)
        .flatten()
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
