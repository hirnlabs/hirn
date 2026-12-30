#![cfg(feature = "host")]

use hirn_data::DocPath;
use hirn_data::api::init_project;
use hirn_sync::host::{HostConfig, HostKind, HostRuntime};
use serde_json::json;
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn test_host_config(home: &TempDir, label: &str, slug: &str) -> HostConfig {
    HostConfig {
        host_kind: HostKind::Cli,
        device_label: Some(label.into()),
        hirn_home: Some(home.path().to_path_buf()),
        project_slug: Some(slug.into()),
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        enable_mdns: false,
        custom_relay_url: None,
        peer_addr_hints: Vec::new(),
        watch_debounce: Duration::from_millis(50),
        flush_interval: Duration::from_millis(100),
        enable_watcher: true,
    }
}

fn seed_project(dir: &Path) {
    let notes = dir.join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(
        notes.join("schema.toml"),
        "required = [\"title\"]\n\
         [properties.title]\ntype = \"string\"\n\
         [properties.status]\ntype = \"string\"\n",
    )
    .unwrap();
    std::fs::write(
        notes.join("shared.md"),
        "---\ntitle: Shared\nstatus: todo\n---\n\nInitial shared body.\n",
    )
    .unwrap();
    std::fs::write(
        notes.join("to-rename.md"),
        "---\ntitle: RenameMe\n---\n\nUnique movable body for sync test 98765.\n",
    )
    .unwrap();
    std::fs::write(
        notes.join("to-delete.md"),
        "---\ntitle: DeleteMe\n---\n\nWill be deleted offline.\n",
    )
    .unwrap();
    init_project(dir, None).unwrap();
}

async fn wait_until(timeout: Duration, desc: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(cond(), "timed out waiting for: {desc}");
}

#[tokio::test]
async fn offline_edits_create_rename_delete_and_concurrent_merge_converge_on_restart() {
    let slug = "offline-drift-sync";
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let home_a = tempfile::tempdir().unwrap();
    let home_b = tempfile::tempdir().unwrap();

    seed_project(dir_a.path());
    std::fs::create_dir_all(dir_b.path()).unwrap();

    let rt_a = HostRuntime::start(dir_a.path(), test_host_config(&home_a, "peer-a", slug))
        .await
        .unwrap();
    let rt_b = HostRuntime::start(dir_b.path(), test_host_config(&home_b, "peer-b", slug))
        .await
        .unwrap();

    // Pair A and B and wait for initial sync to materialize all three notes on B.
    let ticket = rt_a.sync_command("sync.pair", json!({})).await.unwrap()["ticket"]
        .as_str()
        .unwrap()
        .to_string();
    let joined = rt_b
        .sync_command("sync.join", json!({ "ticket": ticket }))
        .await
        .unwrap();
    assert_eq!(joined["paired"], true);

    wait_until(Duration::from_secs(10), "initial notes on peer B", || {
        dir_b.path().join("notes/shared.md").exists()
            && dir_b.path().join("notes/to-rename.md").exists()
            && dir_b.path().join("notes/to-delete.md").exists()
    })
    .await;

    let rename_id_initial = rt_b
        .backend()
        .lock()
        .unwrap()
        .doc_id_for(&DocPath::new("notes/to-rename.md"))
        .unwrap()
        .unwrap();

    // Shut down Peer A so all subsequent edits on Peer A happen offline.
    rt_a.shutdown().await;
    drop(rt_a);

    // Concurrent edit on Peer B (property `status` -> `in-progress`) while A is down.
    let b_set = rt_b
        .rpc_call(
            "data.set",
            json!({
                "doc": "notes/shared.md",
                "updates": { "status": "in-progress" },
                "apply": true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(b_set["applied"], true);

    // Offline disk changes on Peer A:
    // 1. Edit body of shared.md (different section from Peer B's frontmatter edit)
    std::fs::write(
        dir_a.path().join("notes/shared.md"),
        "---\ntitle: Shared\nstatus: todo\n---\n\nEdited offline on peer A.\n",
    )
    .unwrap();
    // 2. Create a new note offline
    std::fs::write(
        dir_a.path().join("notes/created-offline.md"),
        "---\ntitle: CreatedOffline\n---\n\nBorn while peer A was stopped.\n",
    )
    .unwrap();
    // 3. Rename to-rename.md -> renamed-offline.md
    std::fs::rename(
        dir_a.path().join("notes/to-rename.md"),
        dir_a.path().join("notes/renamed-offline.md"),
    )
    .unwrap();
    // 4. Delete to-delete.md
    std::fs::remove_file(dir_a.path().join("notes/to-delete.md")).unwrap();

    // Restart Peer A — startup must reconcile offline drift BEFORE SyncEngine connects.
    let rt_a = HostRuntime::start(dir_a.path(), test_host_config(&home_a, "peer-a", slug))
        .await
        .unwrap();

    // Verify Peer A immediately ingested offline rename preserving DocId.
    assert_eq!(
        rt_a.backend()
            .lock()
            .unwrap()
            .doc_id_for(&DocPath::new("notes/renamed-offline.md"))
            .unwrap(),
        Some(rename_id_initial.clone())
    );

    // Reconnect Peer A -> Peer B directly (mDNS is disabled in this test).
    let b_status = rt_b.sync_command("sync.status", json!({})).await.unwrap();
    let b_device_id = b_status["device_id"].as_str().unwrap();
    let b_addrs: Vec<String> = b_status["bound_addrs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    rt_a.sync_command(
        "sync.connect",
        json!({ "device_id": b_device_id, "addrs": b_addrs }),
    )
    .await
    .unwrap();

    // Wait for both peers to converge on all 4 changes + concurrent CRDT merge!
    wait_until(Duration::from_secs(10), "convergence on both peers", || {
        let a_shared = std::fs::read_to_string(dir_a.path().join("notes/shared.md")).unwrap_or_default();
        let b_shared = std::fs::read_to_string(dir_b.path().join("notes/shared.md")).unwrap_or_default();

        let shared_merged = a_shared.contains("status: in-progress")
            && a_shared.contains("Edited offline on peer A.")
            && b_shared.contains("status: in-progress")
            && b_shared.contains("Edited offline on peer A.");

        let created_synced = dir_b.path().join("notes/created-offline.md").exists();
        let renamed_synced = !dir_b.path().join("notes/to-rename.md").exists()
            && dir_b.path().join("notes/renamed-offline.md").exists();
        let deleted_synced = !dir_b.path().join("notes/to-delete.md").exists();

        shared_merged && created_synced && renamed_synced && deleted_synced
    })
    .await;

    // Verify DocId preserved on Peer B as well!
    assert_eq!(
        rt_b.backend()
            .lock()
            .unwrap()
            .doc_id_for(&DocPath::new("notes/renamed-offline.md"))
            .unwrap(),
        Some(rename_id_initial)
    );

    let a_created = std::fs::read_to_string(dir_a.path().join("notes/created-offline.md")).unwrap();
    let b_created = std::fs::read_to_string(dir_b.path().join("notes/created-offline.md")).unwrap();
    assert_eq!(a_created, b_created);

    rt_a.shutdown().await;
    rt_b.shutdown().await;
}
