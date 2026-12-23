//! Transport-agnostic JSON-RPC 2.0 surface.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::backend::DataBackend;
use crate::error::{Error, Result};
use crate::types::{BlockKind, DocPath, NodeHandle, PropertyValue, TypeName};

pub const JSONRPC_VERSION: &str = "2.0";

const METHOD_TABLE: &[(&str, &str, bool)] = &[
    ("load", "data.doc.load", false),
    ("moveBlock", "data.doc.moveBlock", true),
    ("swap", "data.doc.swapBlocks", true),
    ("rename", "data.doc.rename", true),
    ("deleteDoc", "data.doc.delete", true),
    ("changeType", "data.doc.changeType", true),
    ("query", "data.query", false),
    ("retrieve", "data.retrieve", false),
    ("mutate", "data.mutate", true),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

pub mod codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeNotification {
    pub doc_path: DocPath,
    pub handles: Vec<NodeHandle>,
    pub operation: String,
}

struct Subscription {
    methods: Vec<String>,
    doc: Option<DocPath>,
}

pub struct RpcServer {
    backend: Arc<Mutex<DataBackend>>,
    subscriptions: Arc<Mutex<HashMap<String, Subscription>>>,
    pending: Arc<Mutex<Vec<Value>>>,
    next_subscription: AtomicU64,
}

impl RpcServer {
    pub fn new(backend: DataBackend) -> Self {
        Self {
            backend: Arc::new(Mutex::new(backend)),
            subscriptions: Arc::new(Mutex::new(HashMap::new())),
            pending: Arc::new(Mutex::new(Vec::new())),
            next_subscription: AtomicU64::new(1),
        }
    }

    pub fn drain_notifications(&self) -> Vec<Value> {
        self.pending
            .lock()
            .map(|mut pending| std::mem::take(&mut *pending))
            .unwrap_or_default()
    }

    pub fn handle(&self, request: &Request) -> Response {
        if request.jsonrpc != JSONRPC_VERSION {
            return Response::error(
                request.id.clone(),
                codes::INVALID_REQUEST,
                "jsonrpc must be \"2.0\"",
            );
        }
        match self.dispatch(&request.method, &request.params) {
            Ok(result) => Response {
                jsonrpc: JSONRPC_VERSION.to_string(),
                id: request.id.clone(),
                result: Some(result),
                error: None,
            },
            Err(error) => {
                let (code, message) = match &error {
                    Error::NotFound(msg) => (codes::INVALID_PARAMS, format!("not found: {msg}")),
                    Error::Invalid(msg) | Error::StaleIndex(msg) => {
                        (codes::INVALID_PARAMS, msg.clone())
                    }
                    Error::Rpc(msg) => (codes::METHOD_NOT_FOUND, msg.clone()),
                    other => (codes::INTERNAL_ERROR, other.to_string()),
                };
                Response::error(request.id.clone(), code, &message)
            }
        }
    }

    pub fn handle_json(&self, raw: &str) -> String {
        let request: Request = match serde_json::from_str(raw) {
            Ok(request) => request,
            Err(error) => {
                return serde_json::to_string(&Response::error(
                    None,
                    codes::PARSE_ERROR,
                    &error.to_string(),
                ))
                .unwrap_or_default();
            }
        };
        serde_json::to_string(&self.handle(&request)).unwrap_or_default()
    }

    fn dispatch(&self, method: &str, params: &Value) -> Result<Value> {
        match method {
            "data.doc.load" => self.doc_load(params),
            "data.doc.moveBlock" => self.doc_move_block(params),
            "data.doc.swapBlocks" => self.doc_swap_blocks(params),
            "data.doc.rename" => self.doc_rename(params),
            "data.doc.delete" => self.doc_delete(params),
            "data.doc.changeType" => self.doc_change_type(params),
            "data.query" => self.query(params),
            "data.retrieve" => self.retrieve(params),
            "data.lint" => self.lint(params),
            "data.mutate" => self.mutate(params),
            "data.subscribe" => self.subscribe(params),
            "data.unsubscribe" => self.unsubscribe(params),
            other => Err(Error::Rpc(format!("unknown method `{other}`"))),
        }
    }

    fn doc_load(&self, params: &Value) -> Result<Value> {
        let doc = doc_param(params)?;
        let mut backend = self.lock()?;
        let loaded = backend.load(&doc)?;
        Ok(json!({
            "doc_path": loaded.path.as_str(),
            "type": loaded.type_name.as_ref().map(TypeName::as_str),
            "frontmatter": loaded.snapshot.frontmatter.iter()
                .map(|(key, value)| (key.clone(), value.to_sql()))
                .collect::<serde_json::Map<_, _>>(),
            "blocks": loaded.snapshot.blocks,
            "handles": loaded.snapshot.blocks.iter()
                .map(|block| NodeHandle::block(loaded.path.clone(), block.id.clone()))
                .collect::<Vec<_>>(),
        }))
    }

    fn with_mutation<T>(
        &self,
        doc: &DocPath,
        op: &str,
        method: &str,
        f: impl FnOnce(&mut DataBackend) -> Result<T>,
    ) -> Result<(T, Vec<Value>)> {
        let out = {
            let mut backend = self.lock()?;
            f(&mut backend)?
        };
        let notifications = self.emit_change(&NodeHandle::document(doc.clone()), op, method);
        Ok((out, notifications))
    }

    fn doc_move_block(&self, params: &Value) -> Result<Value> {
        let doc = doc_param(params)?;
        let from = usize_param(params, "from")?;
        let to = usize_param(params, "to")?;
        self.with_mutation(&doc, "moveBlock", "data.doc.moveBlock", |backend| {
            backend.load(&doc)?;
            backend.open_doc(&doc)?.move_block(from, to)?;
            backend.flush(&doc)
        })?;
        Ok(json!({ "doc_path": doc.as_str(), "from": from, "to": to }))
    }

    fn doc_swap_blocks(&self, params: &Value) -> Result<Value> {
        let doc = doc_param(params)?;
        let a = usize_param(params, "a")?;
        let b = usize_param(params, "b")?;
        self.with_mutation(&doc, "swap", "data.doc.swapBlocks", |backend| {
            backend.load(&doc)?;
            let document = backend.open_doc(&doc)?;
            let len = document.blocks().len();
            if a >= len || b >= len {
                return Err(Error::Invalid(format!(
                    "block index out of range ({a}, {b} for {len} blocks)"
                )));
            }
            let (lo, hi) = (a.min(b), a.max(b));
            if lo != hi {
                document.move_block(hi, lo)?;
                if hi > lo + 1 {
                    document.move_block(lo + 1, hi)?;
                }
            }
            backend.flush(&doc)
        })?;
        Ok(json!({ "doc_path": doc.as_str(), "a": a, "b": b }))
    }

    fn doc_rename(&self, params: &Value) -> Result<Value> {
        let doc = doc_param(params)?;
        let new_path = DocPath::new(str_param(params, "to")?);
        self.lock()?.rename(&doc, &new_path)?;
        self.emit_move_change(&doc, &new_path, "rename", "data.doc.rename");
        Ok(json!({
            "doc_path": new_path.as_str(),
            "previous": doc.as_str(),
        }))
    }

    fn doc_delete(&self, params: &Value) -> Result<Value> {
        let doc = doc_param(params)?;
        self.with_mutation(&doc, "deleteDoc", "data.doc.delete", |backend| {
            backend.delete(&doc)
        })?;
        Ok(json!({ "deleted": doc.as_str() }))
    }

    fn doc_change_type(&self, params: &Value) -> Result<Value> {
        let doc = doc_param(params)?;
        let target = TypeName::new(str_param(params, "type")?);
        let (moved, violations) = {
            let mut backend = self.lock()?;
            let moved = backend.path_in_type(&doc, &target)?;
            let violations = backend.change_type(&doc, &target)?;
            (moved, violations)
        };
        self.emit_move_change(&doc, &moved, "changeType", "data.doc.changeType");
        Ok(json!({
            "doc_path": moved.as_str(),
            "previous": doc.as_str(),
            "type": target.as_str(),
            "violations": violations,
        }))
    }

    fn query(&self, params: &Value) -> Result<Value> {
        let backend = self.lock()?;
        let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
        if let Some(sql) = params.get("sql").and_then(Value::as_str) {
            return Ok(json!({ "rows": attach_handles(backend.query_sql(sql)?) }));
        }
        if let Some(cypher) = params.get("graph").and_then(Value::as_str) {
            return Ok(json!({ "rows": attach_handles(backend.query_graph(cypher)?) }));
        }
        if let Some(text) = params.get("text").and_then(Value::as_str) {
            return Ok(json!({ "rows": backend.query_full_text(text, limit)? }));
        }
        if let Some(vector) = params.get("vector") {
            let arr = vector.as_array().ok_or_else(|| {
                Error::Invalid(
                    "`vector` must be a float array; embed query text in the host/client".into(),
                )
            })?;
            let query: Vec<f32> = arr
                .iter()
                .map(|v| {
                    v.as_f64().map(|n| n as f32).ok_or_else(|| {
                        Error::Invalid("`vector` array must contain numbers".into())
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let hits = backend.query_vectors(&query, limit)?;
            return Ok(json!({ "rows": hits }));
        }
        Err(Error::Invalid(
            "data.query needs one of `sql`, `graph`, `text`, `vector`".into(),
        ))
    }

    fn retrieve(&self, params: &Value) -> Result<Value> {
        let query: crate::api::RetrieveQuery = serde_json::from_value(params.clone())
            .map_err(|e| Error::Invalid(format!("invalid data.retrieve params: {e}")))?;
        let backend = self.lock()?;
        let hits = backend.retrieve(&query)?;
        Ok(json!({ "hits": hits }))
    }

    fn lint(&self, params: &Value) -> Result<Value> {
        let doc = doc_param(params)?;
        let backend = self.lock()?;
        Ok(json!({ "findings": backend.lint(&doc)? }))
    }

    fn mutate(&self, params: &Value) -> Result<Value> {
        let handle: NodeHandle = serde_json::from_value(
            params
                .get("handle")
                .cloned()
                .ok_or_else(|| Error::Invalid("data.mutate needs `handle`".into()))?,
        )
        .map_err(|e| Error::Invalid(format!("bad handle: {e}")))?;
        let operation = str_param(params, "op")?;
        {
            let mut backend = self.lock()?;
            backend.load(&handle.doc_path)?;
            let document = backend.open_doc(&handle.doc_path)?;
            let frontmatter_only = apply_handle_mutation(document, &handle, operation, params)?;
            if frontmatter_only {
                backend.flush_frontmatter(&handle.doc_path)?;
            } else {
                backend.flush(&handle.doc_path)?;
            }
        }
        let notifications = self.emit_change(&handle, operation, "data.mutate");
        Ok(json!({
            "handle": handle,
            "op": operation,
            "notifications": notifications,
        }))
    }

    fn subscribe(&self, params: &Value) -> Result<Value> {
        let methods: Vec<String> = params
            .get("methods")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_else(|| {
                METHOD_TABLE
                    .iter()
                    .map(|(_, method, _)| (*method).to_string())
                    .collect()
            });
        let doc = params.get("doc").and_then(Value::as_str).map(DocPath::new);
        let id = format!(
            "sub-{}",
            self.next_subscription.fetch_add(1, Ordering::Relaxed)
        );
        if let Ok(mut subscriptions) = self.subscriptions.lock() {
            subscriptions.insert(id.clone(), Subscription { methods, doc });
        }
        Ok(json!({ "subscription": id }))
    }

    fn unsubscribe(&self, params: &Value) -> Result<Value> {
        let id = str_param(params, "subscription")?;
        let removed = self
            .subscriptions
            .lock()
            .map(|mut subscriptions| subscriptions.remove(id).is_some())
            .unwrap_or(false);
        Ok(json!({ "subscription": id, "removed": removed }))
    }

    fn lock(&self) -> Result<MutexGuard<'_, DataBackend>> {
        self.backend
            .lock()
            .map_err(|_| Error::Internal("backend lock poisoned".into()))
    }

    fn emit_change(&self, handle: &NodeHandle, op: &str, method: &str) -> Vec<Value> {
        self.emit_notification(Self::change_for(handle, op), method)
    }

    fn emit_move_change(&self, old: &DocPath, new: &DocPath, op: &str, method: &str) -> Vec<Value> {
        let change = ChangeNotification {
            doc_path: new.clone(),
            handles: vec![
                NodeHandle::document(old.clone()),
                NodeHandle::document(new.clone()),
            ],
            operation: op.to_string(),
        };
        self.emit_notification(change, method)
    }

    fn emit_notification(&self, change: ChangeNotification, method: &str) -> Vec<Value> {
        let notifications = self.notifications_for_method(&change, method);
        if let Ok(mut pending) = self.pending.lock() {
            pending.extend(notifications.iter().cloned());
        }
        notifications
    }

    pub fn notifications(&self, change: &ChangeNotification) -> Vec<Value> {
        self.notifications_for_method(change, operation_method(&change.operation))
    }

    fn notifications_for_method(&self, change: &ChangeNotification, method: &str) -> Vec<Value> {
        let Ok(subscriptions) = self.subscriptions.lock() else {
            return Vec::new();
        };
        subscriptions
            .iter()
            .filter(|(_, sub)| {
                sub.methods.iter().any(|wanted| {
                    wanted == method || (wanted == "data.query" && is_mutation_method(method))
                }) && sub.doc.as_ref().is_none_or(|d| {
                    d == &change.doc_path || change.handles.iter().any(|h| &h.doc_path == d)
                })
            })
            .map(|(id, _)| {
                json!({
                    "jsonrpc": JSONRPC_VERSION,
                    "method": "data.subscription.event",
                    "params": {
                        "subscription": id.as_str(),
                        "event": change,
                    },
                })
            })
            .collect()
    }

    pub fn change_for(handle: &NodeHandle, operation: &str) -> ChangeNotification {
        ChangeNotification {
            doc_path: handle.doc_path.clone(),
            handles: vec![handle.clone()],
            operation: operation.to_string(),
        }
    }
}

fn apply_handle_mutation(
    document: &crate::tier2::LoroDocument,
    handle: &NodeHandle,
    operation: &str,
    params: &Value,
) -> Result<bool> {
    match operation {
        "set" => {
            let value = PropertyValue::from_json(params.get("value").unwrap_or(&Value::Null));
            if let Some(key) = &handle.property_key {
                document.set_property(key, &value)?;
                Ok(true)
            } else if let Some(block_id) = &handle.block_id {
                let text = match &value {
                    PropertyValue::String(text) => text.clone(),
                    other => other.to_sql().to_string(),
                };
                document.set_block_text(block_id, &text)?;
                Ok(false)
            } else {
                Err(Error::Invalid(
                    "`set` needs a property_key or a block_id on the handle".into(),
                ))
            }
        }
        "delete" => {
            if let Some(key) = &handle.property_key {
                document.delete_property(key)?;
                Ok(true)
            } else if let Some(block_id) = &handle.block_id {
                document.delete_block(block_id)?;
                Ok(false)
            } else {
                Err(Error::Invalid(
                    "`delete` needs a property_key or a block_id on the handle".into(),
                ))
            }
        }
        "append" => {
            document.append_block(BlockKind::Paragraph, str_param(params, "text")?)?;
            Ok(false)
        }
        other => Err(Error::Invalid(format!(
            "unknown mutation `{other}`: use set, delete or append"
        ))),
    }
}

fn attach_handles(rows: Vec<Value>) -> Vec<Value> {
    rows.into_iter()
        .map(|mut row| {
            if let Some(obj) = row.as_object_mut()
                && !obj.contains_key("handle")
                && let Some(doc_path) = obj
                    .get("doc_path")
                    .or_else(|| obj.get("path"))
                    .and_then(Value::as_str)
                    .map(DocPath::new)
            {
                let handle = if let Some(block_id) = obj.get("block_id").and_then(Value::as_str) {
                    NodeHandle::block(doc_path, block_id)
                } else if let Some(key) = obj.get("key").and_then(Value::as_str) {
                    NodeHandle::property(doc_path, key)
                } else {
                    NodeHandle::document(doc_path)
                };
                if let Ok(value) = serde_json::to_value(handle) {
                    obj.insert("handle".to_string(), value);
                }
            }
            row
        })
        .collect()
}

impl Response {
    fn error(id: Option<Value>, code: i64, message: &str) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.to_string(),
            }),
        }
    }
}

fn operation_method(operation: &str) -> &'static str {
    METHOD_TABLE
        .iter()
        .find(|(op, _, _)| *op == operation)
        .map_or("data.mutate", |(_, method, _)| *method)
}

fn is_mutation_method(method: &str) -> bool {
    METHOD_TABLE
        .iter()
        .any(|(_, name, is_mut)| *name == method && *is_mut)
}

fn doc_param(params: &Value) -> Result<DocPath> {
    Ok(DocPath::new(str_param(params, "doc")?))
}

fn str_param<'a>(params: &'a Value, key: &str) -> Result<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Invalid(format!("missing string parameter `{key}`")))
}

fn usize_param(params: &Value, key: &str) -> Result<usize> {
    params
        .get(key)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .ok_or_else(|| Error::Invalid(format!("missing integer parameter `{key}`")))
}

#[cfg(test)]
mod tests {
    use super::{Request, RpcServer};
    use crate::backend::DataBackend;
    use crate::tier3::sqlite;
    use crate::types::{DocPath, NodeHandle};
    use crate::vector::EmbeddingSpec;
    use serde_json::{Value, json};

    fn setup() -> (tempfile::TempDir, RpcServer) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes/a.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "---\ntitle: A\n---\n\nFirst.\n\nSecond.\n\nThird.\n").unwrap();
        let mut backend = DataBackend::open(dir.path()).unwrap();
        backend.rebuild_index().unwrap();
        (dir, RpcServer::new(backend))
    }

    fn call(server: &RpcServer, method: &str, params: Value) -> Value {
        let resp = server.handle(&Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(1)),
            method: method.into(),
            params,
        });
        serde_json::to_value(resp).unwrap()
    }

    #[test]
    fn swap_blocks_vector_query_row_handles_and_doc_subscriptions() {
        let (_dir, server) = setup();

        call(
            &server,
            "data.subscribe",
            json!({ "methods": ["data.doc.swapBlocks"], "doc": "notes/a.md" }),
        );
        call(
            &server,
            "data.subscribe",
            json!({ "methods": ["data.doc.swapBlocks"], "doc": "notes/other.md" }),
        );
        let swapped = call(
            &server,
            "data.doc.swapBlocks",
            json!({ "doc": "notes/a.md", "a": 0, "b": 2 }),
        );
        assert!(swapped["error"].is_null(), "{swapped}");
        assert_eq!(server.drain_notifications().len(), 1);

        let loaded = call(&server, "data.doc.load", json!({ "doc": "notes/a.md" }));
        let blocks = loaded["result"]["blocks"].as_array().unwrap();
        assert_eq!(blocks[0]["text"], "Third.");
        assert_eq!(blocks[2]["text"], "First.");

        let sql_rows = call(
            &server,
            "data.query",
            json!({ "sql": "SELECT doc_path, block_id FROM blocks LIMIT 1" }),
        );
        assert_eq!(
            sql_rows["result"]["rows"][0]["handle"]["doc_path"],
            "notes/a.md"
        );
        assert!(sql_rows["result"]["rows"][0]["handle"]["block_id"].is_string());

        let prop_rows = call(
            &server,
            "data.query",
            json!({ "sql": "SELECT doc_path, key FROM properties LIMIT 1" }),
        );
        assert_eq!(
            prop_rows["result"]["rows"][0]["handle"]["property_key"],
            "title"
        );

        call(
            &server,
            "data.subscribe",
            json!({ "methods": ["data.doc.rename"], "doc": "notes/a.md" }),
        );
        call(
            &server,
            "data.doc.rename",
            json!({ "doc": "notes/a.md", "to": "notes/b.md" }),
        );
        assert_eq!(server.drain_notifications().len(), 1);
        call(
            &server,
            "data.doc.rename",
            json!({ "doc": "notes/b.md", "to": "notes/a.md" }),
        );
        server.drain_notifications();

        {
            let backend = server.backend.lock().unwrap();
            let spec = EmbeddingSpec::new("test", 4).unwrap();
            let vec = [1.0f32, 0.0, 0.0, 0.0];
            sqlite::replace_document_vectors(
                backend.index(),
                &spec,
                &DocPath::new("notes/a.md"),
                &[(blocks[0]["id"].as_str().unwrap(), vec.as_slice(), "test")],
                &[],
            )
            .unwrap();
        }
        let query = vec![1.0f32, 0.0, 0.0, 0.0];
        let vec_rows = call(&server, "data.query", json!({ "vector": query, "limit": 1 }));
        assert_eq!(
            vec_rows["result"]["rows"][0]["handle"]["doc_path"],
            "notes/a.md"
        );

        call(&server, "data.subscribe", json!({ "methods": ["data.query"] }));
        let mut_resp = call(
            &server,
            "data.mutate",
            json!({
                "op": "set",
                "handle": { "doc_path": "notes/a.md", "property_key": "title" },
                "value": "A2",
            }),
        );
        assert!(mut_resp["error"].is_null());
        assert_eq!(server.drain_notifications().len(), 1);

        call(
            &server,
            "data.subscribe",
            json!({ "methods": ["data.doc.delete"], "doc": "notes/a.md" }),
        );
        let del_notes = server.notifications(&RpcServer::change_for(
            &NodeHandle::document(DocPath::new("notes/a.md")),
            "deleteDoc",
        ));
        assert_eq!(del_notes.len(), 2);
    }
}
