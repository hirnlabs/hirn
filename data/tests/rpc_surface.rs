//! JSON-RPC surface: envelopes, doc methods, query, mutate, subscriptions.

mod common;

use common::{NOTE_SCHEMA, fixture, write_file};
use hirn_data::backend::DataBackend;
use hirn_data::rpc::{Request, RpcServer, codes};
use hirn_data::types::{DocPath, NodeHandle};
use serde_json::{Value, json};

const NOTE: &str = "---
title: Protocol note
status: draft
---

# RPC

The surface is transport agnostic.
";

fn server() -> (tempfile::TempDir, RpcServer) {
    let dir = fixture(&[("notes/schema.toml", NOTE_SCHEMA), ("notes/note.md", NOTE)]);
    let backend = DataBackend::open(dir.path()).unwrap();
    (dir, RpcServer::new(backend))
}

fn call(server: &RpcServer, id: i64, method: &str, params: Value) -> Value {
    let response = server.handle(&Request {
        jsonrpc: "2.0".to_string(),
        id: Some(json!(id)),
        method: method.to_string(),
        params,
    });
    serde_json::to_value(response).unwrap()
}

fn result(mut response: Value) -> Value {
    assert!(response["error"].is_null(), "unexpected error: {response}");
    response["result"].take()
}

#[test]
fn load_returns_frontmatter_blocks_and_handles() {
    let (_dir, server) = server();
    let response = call(&server, 1, "data.doc.load", json!({ "doc": "notes/note.md" }));
    assert_eq!(response["jsonrpc"], "2.0");
    assert_eq!(response["id"], 1);
    let result = result(response);
    assert_eq!(result["doc_path"], "notes/note.md");
    assert_eq!(result["type"], "notes");
    assert_eq!(result["frontmatter"]["title"], "Protocol note");

    let blocks = result["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["kind"], "heading");

    let handles = result["handles"].as_array().unwrap();
    assert_eq!(handles.len(), 2);
    assert_eq!(handles[0]["doc_path"], "notes/note.md");
    assert_eq!(handles[0]["block_id"].as_str().unwrap().len(), 10);
}

#[test]
fn move_block_reorders_and_persists() {
    let (dir, server) = server();
    call(&server, 1, "data.doc.load", json!({ "doc": "notes/note.md" }));
    result(call(
        &server,
        2,
        "data.doc.moveBlock",
        json!({ "doc": "notes/note.md", "from": 0, "to": 1 }),
    ));

    let written = std::fs::read_to_string(dir.path().join("notes/note.md")).unwrap();
    assert!(
        written.find("The surface is transport agnostic.").unwrap()
            < written.find("# RPC").unwrap()
    );
}

#[test]
fn mutate_set_and_append_round_trip_through_markdown() {
    let (dir, server) = server();
    let loaded = result(call(&server, 1, "data.doc.load", json!({ "doc": "notes/note.md" })));
    let handle = &loaded["handles"][0];

    result(call(
        &server,
        2,
        "data.mutate",
        json!({
            "op": "set",
            "handle": { "doc_path": "notes/note.md", "property_key": "status" },
            "value": "done",
        }),
    ));
    result(call(
        &server,
        3,
        "data.mutate",
        json!({ "op": "append", "handle": handle, "text": "Appended by the SDK." }),
    ));

    let written = std::fs::read_to_string(dir.path().join("notes/note.md")).unwrap();
    assert!(written.contains("status: done"));
    assert!(written.contains("Appended by the SDK."));
}

#[test]
fn query_serves_sql_graph_and_text() {
    let (_dir, server) = server();
    call(&server, 1, "data.doc.load", json!({ "doc": "notes/note.md" }));

    let rows = result(call(
        &server,
        2,
        "data.query",
        json!({ "sql": "SELECT title FROM type_notes" }),
    ));
    assert_eq!(rows["rows"][0]["title"], "Protocol note");

    let rows = result(call(
        &server,
        3,
        "data.query",
        json!({ "graph": "MATCH (d:Document) RETURN count(d) AS n" }),
    ));
    assert_eq!(rows["rows"][0]["n"], 1);

    let rows = result(call(
        &server,
        4,
        "data.query",
        json!({ "graph": "MATCH (d:Document {is_ghost: false}) RETURN d.path AS path" }),
    ));
    assert_eq!(rows["rows"][0]["path"], "notes/note.md");

    let rows = result(call(
        &server,
        5,
        "data.query",
        json!({ "text": "transport", "limit": 5 }),
    ));
    assert_eq!(rows["rows"].as_array().unwrap().len(), 1);

    let rejected = call(&server, 6, "data.query", json!({ "sql": "DELETE FROM documents" }));
    assert_eq!(rejected["error"]["code"], codes::INVALID_PARAMS);

    let rejected = call(
        &server,
        7,
        "data.query",
        json!({ "sql": "WITH x AS (SELECT 1) DELETE FROM documents" }),
    );
    assert_eq!(rejected["error"]["code"], codes::INVALID_PARAMS);

    let findings = result(call(&server, 8, "data.lint", json!({ "doc": "notes/note.md" })));
    assert!(findings["findings"].is_array());
}

#[test]
fn delete_and_rename_keep_every_tier_consistent() {
    let (dir, server) = server();
    call(&server, 1, "data.doc.load", json!({ "doc": "notes/note.md" }));

    result(call(
        &server,
        2,
        "data.doc.rename",
        json!({ "doc": "notes/note.md", "to": "notes/renamed.md" }),
    ));
    assert!(dir.path().join("notes/renamed.md").exists());
    assert!(!dir.path().join("notes/note.md").exists());
    let rows = result(call(
        &server,
        3,
        "data.query",
        json!({ "sql": "SELECT doc_path FROM documents" }),
    ));
    assert_eq!(rows["rows"][0]["doc_path"], "notes/renamed.md");

    result(call(
        &server,
        4,
        "data.doc.delete",
        json!({ "doc": "notes/renamed.md" }),
    ));
    assert!(!dir.path().join("notes/renamed.md").exists());
    let rows = result(call(
        &server,
        5,
        "data.query",
        json!({ "sql": "SELECT count(*) AS n FROM documents" }),
    ));
    assert_eq!(rows["rows"][0]["n"], 0);
}

#[test]
fn change_type_moves_the_file_into_the_type_folder() {
    let (dir, server) = server();
    write_file(dir.path(), "journal/schema.toml", "required = [\"title\"]\n");
    call(&server, 1, "data.doc.load", json!({ "doc": "notes/note.md" }));

    let response = result(call(
        &server,
        2,
        "data.doc.changeType",
        json!({ "doc": "notes/note.md", "type": "journal" }),
    ));
    assert_eq!(response["doc_path"], "journal/note.md");
    assert!(dir.path().join("journal/note.md").exists());

    let rows = result(call(
        &server,
        3,
        "data.query",
        json!({ "sql": "SELECT type_name FROM documents WHERE doc_path = 'journal/note.md'" }),
    ));
    assert_eq!(rows["rows"][0]["type_name"], "journal");
}

#[test]
fn a_mutation_re_emits_to_every_subscription() {
    let (_dir, server) = server();
    let first = result(call(&server, 1, "data.subscribe", json!({})))["subscription"]
        .as_str()
        .unwrap()
        .to_string();
    let second = result(call(&server, 2, "data.subscribe", json!({})))["subscription"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(first.starts_with("sub-"));
    assert_ne!(first, second);

    let handle = NodeHandle::property(DocPath::new("notes/note.md"), "status");
    let change = RpcServer::change_for(&handle, "set");
    let messages = server.notifications(&change);
    assert_eq!(messages.len(), 2);
    for message in &messages {
        assert_eq!(message["jsonrpc"], "2.0");
        assert_eq!(message["method"], "data.subscription.event");
        assert!(message.get("id").is_none());
        assert_eq!(message["params"]["event"]["doc_path"], "notes/note.md");
        assert_eq!(message["params"]["event"]["operation"], "set");
        assert_eq!(
            message["params"]["event"]["handles"][0]["property_key"],
            "status"
        );
    }

    let unsub = result(call(
        &server,
        3,
        "data.unsubscribe",
        json!({ "subscription": first }),
    ));
    assert_eq!(unsub["removed"], true);
    assert_eq!(server.notifications(&change).len(), 1);
}

#[test]
fn mutations_enqueue_notifications_for_drain() {
    let (_dir, server) = server();
    call(&server, 1, "data.subscribe", json!({}));

    let response = result(call(
        &server,
        2,
        "data.mutate",
        json!({
            "op": "set",
            "handle": { "doc_path": "notes/note.md", "property_key": "status" },
            "value": "review",
        }),
    ));
    assert_eq!(response["notifications"].as_array().unwrap().len(), 1);

    let drained = server.drain_notifications();
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0]["params"]["event"]["operation"], "set");
    assert!(server.drain_notifications().is_empty());
}

#[test]
fn subscriptions_filter_by_method() {
    let (_dir, server) = server();
    call(
        &server,
        1,
        "data.subscribe",
        json!({ "methods": ["data.doc.load"] }),
    );
    let response = result(call(
        &server,
        2,
        "data.mutate",
        json!({
            "op": "set",
            "handle": { "doc_path": "notes/note.md", "property_key": "status" },
            "value": "done",
        }),
    ));
    assert!(response["notifications"].as_array().unwrap().is_empty());
    assert!(server.drain_notifications().is_empty());
}

#[test]
fn unknown_methods_and_bad_envelopes_are_errors() {
    let (_dir, server) = server();
    let unknown = call(&server, 1, "data.nope", json!({}));
    assert_eq!(unknown["error"]["code"], codes::METHOD_NOT_FOUND);

    let parse = server.handle_json("{not json");
    assert_eq!(
        serde_json::from_str::<Value>(&parse).unwrap()["error"]["code"],
        codes::PARSE_ERROR
    );

    let wrong_version = server.handle_json(
        r#"{"jsonrpc":"1.0","id":2,"method":"data.doc.load","params":{"doc":"notes/note.md"}}"#,
    );
    assert_eq!(
        serde_json::from_str::<Value>(&wrong_version).unwrap()["error"]["code"],
        codes::INVALID_REQUEST
    );
}

#[test]
fn retrieve_serves_keyword_and_hybrid_and_query_rejects_string_vector() {
    let dir = fixture(&[("notes/schema.toml", NOTE_SCHEMA), ("notes/note.md", NOTE)]);
    let mut backend = DataBackend::open(dir.path()).unwrap();
    backend.rebuild_index().unwrap();

    let server = RpcServer::new(backend);

    let rejected = call(&server, 1, "data.query", json!({ "vector": "transport" }));
    assert_eq!(rejected["error"]["code"], codes::INVALID_PARAMS);
    assert!(
        rejected["error"]["message"]
            .as_str()
            .unwrap()
            .contains("float array"),
        "{rejected}"
    );

    let kw = result(call(
        &server,
        2,
        "data.retrieve",
        json!({ "text": "transport", "mode": "keyword", "limit": 5 }),
    ));
    let hits = kw["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["doc_path"], "notes/note.md");
    assert_eq!(hits[0]["fts_rank"], 1);
    assert!(hits[0].get("vector_rank").is_none());

    let fallback = result(call(
        &server,
        3,
        "data.retrieve",
        json!({
            "text": "transport",
            "vector": [1.0, 0.0, 0.0, 0.0],
            "mode": "hybrid",
            "limit": 5
        }),
    ));
    let fallback_hits = fallback["hits"].as_array().unwrap();
    assert_eq!(fallback_hits.len(), 1);
    assert_eq!(fallback_hits[0]["doc_path"], "notes/note.md");
    assert_eq!(fallback_hits[0]["fts_rank"], 1);
    assert!(fallback_hits[0].get("vector_rank").is_none());

    // Now configure embeddings and verify hybrid fusion includes both legs.
    drop(server);
    let backend = DataBackend::open(dir.path()).unwrap();
    let spec = hirn_data::EmbeddingSpec::new("test", 4).unwrap();
    let pending = backend.pending_embedding_chunks(&spec, None).unwrap();
    assert_eq!(pending.len(), 1);
    let doc_pending = &pending[0];
    let embeddings: Vec<hirn_data::BlockEmbedding> = doc_pending
        .chunks
        .iter()
        .map(|chunk| hirn_data::BlockEmbedding {
            block_id: chunk.block_id.clone(),
            vector: if chunk.text.contains("transport") {
                vec![1.0, 0.0, 0.0, 0.0]
            } else {
                vec![0.0, 1.0, 0.0, 0.0]
            },
            hash: chunk.hash.clone(),
        })
        .collect();
    backend
        .store_embeddings(&spec, &doc_pending.doc_path, &embeddings, &doc_pending.stale_block_ids)
        .unwrap();

    let server = RpcServer::new(backend);
    let hybrid = result(call(
        &server,
        4,
        "data.retrieve",
        json!({
            "text": "transport",
            "vector": [1.0, 0.0, 0.0, 0.0],
            "mode": "hybrid",
            "limit": 5
        }),
    ));
    let hybrid_hits = hybrid["hits"].as_array().unwrap();
    assert!(!hybrid_hits.is_empty());
    assert_eq!(hybrid_hits[0]["doc_path"], "notes/note.md");
    assert_eq!(hybrid_hits[0]["fts_rank"], 1);
    assert_eq!(hybrid_hits[0]["vector_rank"], 1);
}
