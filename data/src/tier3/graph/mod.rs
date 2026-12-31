//! Grafeo graph tier: `<project>/.hirn/graph.grafeo`.

use std::collections::HashMap;
use std::path::Path;

use grafeo::{GrafeoDB, Value};

use crate::error::{Error, Result};
use crate::tier1::links::{ExtractedLink, normalize_doc_path};
use crate::types::{Block, DocPath, TypeName};

pub struct GraphIndex {
    db: GrafeoDB,
}

impl GraphIndex {
    /// Open or create `<project>/.hirn/graph.grafeo` once (fails with `GraphLocked` if busy).
    pub fn try_open(project_root: impl AsRef<Path>) -> Result<Self> {
        let hirn_dir = project_root.as_ref().join(".hirn");
        std::fs::create_dir_all(&hirn_dir).map_err(|e| Error::io(&hirn_dir, e))?;
        let db = GrafeoDB::open(hirn_dir.join("graph.grafeo")).map_err(|error| {
            let message = error.to_string();
            if message.contains("GRAFEO-S004")
                || message.contains("Database locked")
                || message.contains("locked by another process")
                || message.contains("held by another process")
            {
                Error::GraphLocked(message)
            } else {
                Error::Graph(message)
            }
        })?;
        Ok(Self { db })
    }

    #[cfg(test)]
    pub(crate) fn in_memory() -> Self {
        Self {
            db: GrafeoDB::new_in_memory(),
        }
    }

    pub fn ensure_indexes(&self) -> Result<()> {
        if !self.db.has_property_index("path") {
            self.db.create_property_index("path")?;
        }
        if !self.db.has_property_index("doc_path") {
            self.db.create_property_index("doc_path")?;
        }
        Ok(())
    }

    /// Replace a document's properties, owned blocks, and outgoing edges while
    /// keeping inbound backlinks intact.
    pub fn reindex_document(
        &mut self,
        doc: &DocPath,
        type_name: Option<&TypeName>,
        title: Option<&str>,
        blocks: &[Block],
        links: &[ExtractedLink],
    ) -> Result<()> {
        let source = self.upsert_document_node(doc, type_name, title, false)?;
        self.delete_outgoing_edges(source)?;
        self.delete_owned_blocks(doc)?;

        for block in blocks {
            let block_node = self.db.create_node_with_props(
                &["Block"],
                [
                    ("id", Value::from(block.id.as_str())),
                    ("kind", Value::from(block.kind.as_str())),
                    ("doc_path", Value::from(doc.as_str())),
                ],
            )?;
            self.db.create_edge(source, block_node, "CONTAINS")?;
        }
        for link in links {
            let target_doc = DocPath::from(normalize_doc_path(&link.target));
            let target = self.upsert_document_node(&target_doc, None, None, true)?;
            self.db.create_edge_with_props(
                source,
                target,
                &link.relation,
                [
                    (
                        "anchor",
                        Value::from(link.anchor.as_deref().unwrap_or_default()),
                    ),
                    (
                        "alias",
                        Value::from(link.alias.as_deref().unwrap_or_default()),
                    ),
                ],
            )?;
        }
        self.clean_orphan_ghosts()
    }

    pub fn delete_document(&mut self, doc: &DocPath) -> Result<()> {
        self.delete_owned_blocks(doc)?;
        if let Some(id) = self.find_document(doc)? {
            self.db.detach_delete_node(id)?;
        }
        self.clean_orphan_ghosts()
    }

    pub fn clear(&mut self) -> Result<()> {
        for id in self.query_ids("MATCH (n) RETURN id(n) AS id", HashMap::new())? {
            self.db.detach_delete_node(grafeo::NodeId::new(id))?;
        }
        Ok(())
    }

    /// Run a read-only openCypher query and return rows as JSON objects.
    pub fn query(&self, cypher: &str) -> Result<Vec<serde_json::Value>> {
        reject_cypher_writes(cypher)?;
        let result = self.db.execute_language(cypher, "cypher", None)?;
        let columns = result.columns.clone();
        let mut out = Vec::new();
        for row in result.rows() {
            let mut object = serde_json::Map::new();
            for (idx, name) in columns.iter().enumerate() {
                object.insert(name.clone(), value_to_json(row.get(idx)));
            }
            out.push(serde_json::Value::Object(object));
        }
        Ok(out)
    }

    /// Return distinct non-ghost 1-hop linked document paths, excluding `doc`.
    pub fn neighbor_paths(&self, doc: &DocPath) -> Result<Vec<String>> {
        let params = HashMap::from([("path".to_string(), Value::from(doc.as_str()))]);
        let result = self.db.execute_with_params(
            "MATCH (a:Document {path: $path})-[:LINKS_TO]-(b:Document) WHERE b.is_ghost = false RETURN DISTINCT b.path AS path",
            params,
        )?;
        let self_path = doc.as_str();
        let mut paths = Vec::new();
        for row in result.rows() {
            if let Some(Value::String(p)) = row.first()
                && p.as_str() != self_path
            {
                paths.push(p.as_str().to_string());
            }
        }
        Ok(paths)
    }

    fn query_ids(&self, cypher: &str, params: HashMap<String, Value>) -> Result<Vec<u64>> {
        let result = if params.is_empty() {
            self.db.execute_language(cypher, "cypher", None)?
        } else {
            self.db.execute_with_params(cypher, params)?
        };
        Ok(result
            .rows()
            .iter()
            .filter_map(|row| match row.first() {
                Some(Value::Int64(id)) => u64::try_from(*id).ok(),
                _ => None,
            })
            .collect())
    }

    fn find_document(&self, doc: &DocPath) -> Result<Option<grafeo::NodeId>> {
        let params = HashMap::from([("path".to_string(), Value::from(doc.as_str()))]);
        let ids = self.query_ids(
            "MATCH (d:Document {path: $path}) RETURN id(d) AS id LIMIT 1",
            params,
        )?;
        Ok(ids.into_iter().next().map(grafeo::NodeId::new))
    }

    fn delete_outgoing_edges(&mut self, node: grafeo::NodeId) -> Result<()> {
        let params = HashMap::from([("id".to_string(), Value::from(node.0 as i64))]);
        for id in self.query_ids(
            "MATCH (d) WHERE id(d) = $id MATCH (d)-[r]->() RETURN id(r) AS id",
            params,
        )? {
            self.db.delete_edge(grafeo::EdgeId::new(id))?;
        }
        Ok(())
    }

    fn delete_owned_blocks(&mut self, doc: &DocPath) -> Result<()> {
        let params = HashMap::from([("path".to_string(), Value::from(doc.as_str()))]);
        for id in self.query_ids("MATCH (b:Block {doc_path: $path}) RETURN id(b) AS id", params)? {
            self.db.detach_delete_node(grafeo::NodeId::new(id))?;
        }
        Ok(())
    }

    fn clean_orphan_ghosts(&mut self) -> Result<()> {
        let orphan_ids = match self.query_ids(
            "MATCH (d:Document {is_ghost: true}) WHERE NOT (d)--() RETURN id(d) AS id",
            HashMap::new(),
        ) {
            Ok(ids) => ids,
            Err(_) => {
                // Fallback if Grafeo rejects pattern negation in WHERE.
                let mut orphans = Vec::new();
                for id in self.query_ids(
                    "MATCH (d:Document {is_ghost: true}) RETURN id(d) AS id",
                    HashMap::new(),
                )? {
                    let params = HashMap::from([("id".to_string(), Value::from(id as i64))]);
                    let degree = self.db.execute_with_params(
                        "MATCH (d)-[r]-() WHERE id(d) = $id RETURN count(r) AS n",
                        params,
                    )?;
                    let connected = degree
                        .rows()
                        .first()
                        .and_then(|row| row.first())
                        .and_then(|value| match value {
                            Value::Int64(n) => Some(*n),
                            _ => None,
                        })
                        .unwrap_or(0);
                    if connected == 0 {
                        orphans.push(id);
                    }
                }
                orphans
            }
        };
        for id in orphan_ids {
            self.db.detach_delete_node(grafeo::NodeId::new(id))?;
        }
        Ok(())
    }

    fn upsert_document_node(
        &mut self,
        doc: &DocPath,
        type_name: Option<&TypeName>,
        title: Option<&str>,
        ghost: bool,
    ) -> Result<grafeo::NodeId> {
        let title_val = Value::from(title.unwrap_or_else(|| doc.stem()));
        let type_val = Value::from(type_name.map(TypeName::as_str).unwrap_or_default());
        if let Some(existing) = self.find_document(doc)? {
            if !ghost {
                self.db
                    .set_node_property(existing, "is_ghost", Value::from(false))?;
                self.db.set_node_property(existing, "type", type_val)?;
                self.db.set_node_property(existing, "title", title_val)?;
            }
            return Ok(existing);
        }
        Ok(self.db.create_node_with_props(
            &["Document"],
            [
                ("path", Value::from(doc.as_str())),
                ("title", title_val),
                ("type", type_val),
                ("is_ghost", Value::from(ghost)),
            ],
        )?)
    }
}

/// Reject openCypher write clauses, ignoring string literals.
fn reject_cypher_writes(cypher: &str) -> Result<()> {
    const WRITE_CLAUSES: &[&str] = &[
        "CREATE", "MERGE", "DELETE", "DETACH", "SET", "REMOVE", "DROP", "LOAD", "FOREACH",
    ];
    let mut cleaned = String::with_capacity(cypher.len());
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in cypher.chars() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == active {
                quote = None;
            }
            cleaned.push(' ');
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
            cleaned.push(' ');
        } else {
            cleaned.push(ch.to_ascii_uppercase());
        }
    }
    if cleaned
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
        .any(|token| !token.is_empty() && WRITE_CLAUSES.contains(&token))
    {
        return Err(Error::Invalid(
            "Tier 3 graph queries are read-only: write clauses are not permitted".into(),
        ));
    }
    Ok(())
}

fn value_to_json(value: Option<&Value>) -> serde_json::Value {
    match value {
        None | Some(Value::Null) => serde_json::Value::Null,
        Some(Value::Bool(v)) => serde_json::Value::from(*v),
        Some(Value::Int64(v)) => serde_json::Value::from(*v),
        Some(Value::Float64(v)) => serde_json::Value::from(*v),
        Some(Value::String(v)) => serde_json::Value::from(v.as_str().to_string()),
        Some(other) => serde_json::Value::from(format!("{other:?}")),
    }
}
