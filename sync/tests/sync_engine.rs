use hirn_data::{BlockKind, DataBackend, DocPath, api};
use hirn_sync::{
    DeviceAddr, DeviceKeypair, DeviceRole, DeviceRoster, IrohTransport, IrohTransportConfig,
    MemoryKeyStore, MemoryNetwork, SyncEngine, SyncEvent,
};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::broadcast;

fn loopback_config() -> IrohTransportConfig {
    IrohTransportConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        enable_mdns: false,
        custom_relay_url: None,
        peer_addr_hints: Vec::new(),
        keep_alive_interval: Duration::from_secs(10),
        max_idle_timeout: Duration::from_secs(30),
    }
}

fn open_backend(root: &Path, peer_id: u64) -> Arc<Mutex<DataBackend>> {
    Arc::new(Mutex::new(
        DataBackend::open_with_peer_id(root, Some(peer_id)).unwrap(),
    ))
}

fn write_and_ingest(backend: &Arc<Mutex<DataBackend>>, rel: &str, content: &str) {
    let path = DocPath::new(rel);
    let mut guard = backend.lock().unwrap();
    let fs_path = path.to_fs_path(guard.root());
    if let Some(parent) = fs_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&fs_path, content).unwrap();
    guard.load(&path).unwrap();
    guard.flush(&path).unwrap();
}

fn write_and_record_schema(backend: &Arc<Mutex<DataBackend>>, rel: &str, content: &str) {
    let path = DocPath::new(rel);
    let mut guard = backend.lock().unwrap();
    let fs_path = path.to_fs_path(guard.root());
    if let Some(parent) = fs_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&fs_path, content).unwrap();
    guard.record_asset(&path).unwrap();
    guard.reload_schemas().unwrap();
}

async fn wait_until<F>(timeout: Duration, mut cond: F)
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if cond() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition did not become true within {timeout:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn read_text(root: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(DocPath::new(rel).to_fs_path(root)).ok()
}

fn list_md_files(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(base: &Path, cur: &Path, out: &mut Vec<String>) {
        if let Ok(rd) = std::fs::read_dir(cur) {
            for entry in rd.flatten() {
                let p = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                if p.is_dir() {
                    walk(base, &p, out);
                } else if name.ends_with(".md") {
                    let rel = p
                        .strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push(rel);
                }
            }
        }
    }
    walk(root, root, &mut out);
    out.sort();
    out
}

struct MemoryPair {
    kp_a: DeviceKeypair,
    kp_b: DeviceKeypair,
    net: MemoryNetwork,
    e_a: SyncEngine,
    e_b: SyncEngine,
}

fn setup_memory_pair() -> MemoryPair {
    let kp_a = DeviceKeypair::generate();
    let kp_b = DeviceKeypair::generate();
    let mut r_a = DeviceRoster::new(kp_a.device_id(), "Device A", DeviceRole::DesktopCli);
    let mut r_b = DeviceRoster::new(kp_b.device_id(), "Device B", DeviceRole::DesktopCli);
    r_a.record_direct_pairing(kp_b.device_id(), "Device B", DeviceRole::DesktopCli, 1)
        .unwrap();
    r_b.record_direct_pairing(kp_a.device_id(), "Device A", DeviceRole::DesktopCli, 1)
        .unwrap();
    let r_a = Arc::new(RwLock::new(r_a));
    let r_b = Arc::new(RwLock::new(r_b));
    let net = MemoryNetwork::new();
    let t_a = Arc::new(net.register(r_a.clone()));
    let t_b = Arc::new(net.register(r_b.clone()));
    let e_a = SyncEngine::new(&MemoryKeyStore::with_keypair(kp_a.clone()), t_a, r_a, None).unwrap();
    let e_b = SyncEngine::new(&MemoryKeyStore::with_keypair(kp_b.clone()), t_b, r_b, None).unwrap();
    MemoryPair {
        kp_a,
        kp_b,
        net,
        e_a,
        e_b,
    }
}

#[tokio::test]
async fn memory_fresh_folder_bootstrap_and_schema_lifecycle() {
    let MemoryPair {
        kp_a,
        kp_b,
        e_a,
        e_b,
        ..
    } = setup_memory_pair();
    let mut events_a = e_a.subscribe();
    let mut events_b = e_b.subscribe();
    e_a.start();
    e_b.start();

    let dir_a = tempdir().unwrap();
    let dir_b = tempdir().unwrap();
    api::init_project(dir_a.path(), Some("notes")).unwrap();
    api::init_project(dir_b.path(), None).unwrap();

    let b_a = open_backend(dir_a.path(), kp_a.device_id().loro_peer_id());
    let b_b = open_backend(dir_b.path(), kp_b.device_id().loro_peer_id());

    write_and_ingest(&b_a, "notes/welcome.md", "---\ntitle: Welcome\n---\n\nHello from A.\n");
    write_and_record_schema(
        &b_a,
        "notes/schema.toml",
        "[properties.title]\ntype = \"string\"\n",
    );

    e_a.register_project("notes-proj", b_a.clone()).await.unwrap();
    e_b.register_project("notes-proj", b_b.clone()).await.unwrap();

    e_a.connect_peer(&DeviceAddr::new(kp_b.device_id()))
        .await
        .unwrap();

    wait_until(Duration::from_secs(5), || {
        read_text(dir_b.path(), "notes/welcome.md")
            .is_some_and(|s| s.contains("Hello from A."))
            && read_text(dir_b.path(), "notes/schema.toml")
                .is_some_and(|s| s.contains("[properties.title]"))
    })
    .await;

    // Update schema.toml on A and verify B receives updated bytes.
    write_and_record_schema(
        &b_a,
        "notes/schema.toml",
        "[properties.title]\ntype = \"string\"\n\n[properties.priority]\ntype = \"number\"\n",
    );
    e_a.notify_local_change("notes-proj").unwrap();

    wait_until(Duration::from_secs(5), || {
        read_text(dir_b.path(), "notes/schema.toml")
            .is_some_and(|s| s.contains("[properties.priority]"))
    })
    .await;

    // Delete schema.toml on A (tombstone in manifest) and verify B removes it from disk.
    {
        let mut guard = b_a.lock().unwrap();
        let fs_path = DocPath::new("notes/schema.toml").to_fs_path(guard.root());
        std::fs::remove_file(&fs_path).unwrap();
        guard.remove_asset(&DocPath::new("notes/schema.toml")).unwrap();
        guard.reload_schemas().unwrap();
    }
    e_a.notify_local_change("notes-proj").unwrap();

    wait_until(Duration::from_secs(5), || {
        read_text(dir_b.path(), "notes/schema.toml").is_none()
    })
    .await;

    assert!(b_a.lock().unwrap().doctor().unwrap().healthy);
    assert!(b_b.lock().unwrap().doctor().unwrap().healthy);

    let mut saw_pushed_welcome = false;
    while let Ok(ev) = events_a.try_recv() {
        if let SyncEvent::ProjectPushed {
            doc_paths,
            total_bytes,
            ..
        } = ev
            && doc_paths.iter().any(|p| p == "notes/welcome.md")
            && total_bytes > 0
        {
            saw_pushed_welcome = true;
        }
    }
    assert!(
        saw_pushed_welcome,
        "expected ProjectPushed with notes/welcome.md and total_bytes > 0 on sender"
    );

    let mut saw_synced_welcome = false;
    let mut saw_synced_schema = false;
    while let Ok(ev) = events_b.try_recv() {
        if let SyncEvent::ProjectSynced {
            updated_paths,
            updated_schemas,
            ..
        } = ev
        {
            if updated_paths.iter().any(|p| p == "notes/welcome.md") {
                saw_synced_welcome = true;
            }
            if updated_schemas.iter().any(|p| p == "notes/schema.toml") {
                saw_synced_schema = true;
            }
        }
    }
    assert!(saw_synced_welcome, "expected ProjectSynced with updated_paths containing notes/welcome.md");
    assert!(saw_synced_schema, "expected ProjectSynced with updated_schemas containing notes/schema.toml");

    e_a.shutdown().await;
    e_b.shutdown().await;
}

#[tokio::test]
async fn memory_concurrent_offline_merges_and_conflict_copy() {
    let MemoryPair {
        kp_a,
        kp_b,
        e_a,
        e_b,
        ..
    } = setup_memory_pair();
    let mut events_a = e_a.subscribe();
    let mut events_b = e_b.subscribe();
    e_a.start();
    e_b.start();

    let dir_a = tempdir().unwrap();
    let dir_b = tempdir().unwrap();
    api::init_project(dir_a.path(), Some("notes")).unwrap();
    api::init_project(dir_b.path(), Some("notes")).unwrap();

    let b_a = open_backend(dir_a.path(), kp_a.device_id().loro_peer_id());
    let b_b = open_backend(dir_b.path(), kp_b.device_id().loro_peer_id());

    // Divergent colliding file created independently on A and B.
    write_and_ingest(&b_a, "notes/collide.md", "Version from Device A.\n");
    write_and_ingest(&b_b, "notes/collide.md", "Version from Device B.\n");
    // Identical colliding file created independently on A and B (must deduplicate).
    write_and_ingest(&b_a, "notes/same.md", "Identical content.\n");
    write_and_ingest(&b_b, "notes/same.md", "Identical content.\n");

    e_a.register_project("shared", b_a.clone()).await.unwrap();
    e_b.register_project("shared", b_b.clone()).await.unwrap();

    e_a.connect_peer(&DeviceAddr::new(kp_b.device_id()))
        .await
        .unwrap();

    wait_until(Duration::from_secs(5), || {
        let md_a = list_md_files(dir_a.path());
        let md_b = list_md_files(dir_b.path());
        md_a.len() == 3 && md_b.len() == 3 && md_a == md_b
    })
    .await;

    let files = list_md_files(dir_a.path());
    assert!(files.iter().any(|p| p.contains("(conflict ")));
    assert_eq!(files.iter().filter(|p| p.contains("same")).count(), 1);

    // At least one side emitted ConflictDetected.
    let mut saw_conflict = false;
    for rx in [&mut events_a, &mut events_b] {
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, SyncEvent::ConflictDetected { .. }) {
                saw_conflict = true;
            }
        }
    }
    assert!(saw_conflict, "expected ConflictDetected event on divergence");

    e_a.shutdown().await;
    e_b.shutdown().await;
}

#[tokio::test]
async fn memory_multi_project_isolation_and_fault_recovery() {
    let MemoryPair {
        kp_a,
        kp_b,
        net,
        e_a,
        e_b,
    } = setup_memory_pair();
    let mut events_b = e_b.subscribe();
    e_a.start();
    e_b.start();

    let dir_a_notes = tempdir().unwrap();
    let dir_a_work = tempdir().unwrap();
    let dir_b_notes = tempdir().unwrap();
    api::init_project(dir_a_notes.path(), Some("notes")).unwrap();
    api::init_project(dir_a_work.path(), Some("work")).unwrap();
    api::init_project(dir_b_notes.path(), Some("notes")).unwrap();

    let b_a_notes = open_backend(dir_a_notes.path(), kp_a.device_id().loro_peer_id());
    let b_a_work = open_backend(dir_a_work.path(), kp_a.device_id().loro_peer_id());
    let b_b_notes = open_backend(dir_b_notes.path(), kp_b.device_id().loro_peer_id());

    write_and_ingest(&b_a_notes, "notes/public.md", "Public note.\n");
    write_and_ingest(&b_a_work, "work/secret.md", "Work secret.\n");

    e_a.register_project("notes", b_a_notes.clone()).await.unwrap();
    e_a.register_project("work", b_a_work.clone()).await.unwrap();
    e_b.register_project("notes", b_b_notes.clone()).await.unwrap();

    e_a.connect_peer(&DeviceAddr::new(kp_b.device_id()))
        .await
        .unwrap();

    // Wait for RemoteProjectAvailable { slug: "work" } on B and initial sync of "notes".
    let mut saw_work_available = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !saw_work_available {
        match tokio::time::timeout(Duration::from_millis(200), events_b.recv()).await {
            Ok(Ok(SyncEvent::RemoteProjectAvailable { slug, .. })) if slug == "work" => {
                saw_work_available = true;
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => break,
            _ => {}
        }
    }
    assert!(saw_work_available, "expected RemoteProjectAvailable for 'work'");

    wait_until(Duration::from_secs(5), || {
        read_text(dir_b_notes.path(), "notes/public.md")
            .is_some_and(|s| s.contains("Public note."))
    })
    .await;

    // Inject deterministic drop + reorder faults on A -> B while writing a new doc.
    net.set_fault(
        kp_a.device_id(),
        kp_b.device_id(),
        hirn_sync::FaultConfig {
            drop_every_n: Some(2),
            reorder_window: 2,
            delay: Duration::from_millis(2),
            disconnect_after_frames: None,
        },
    );
    write_and_ingest(&b_a_notes, "notes/during-fault.md", "Must recover.\n");
    e_a.notify_local_change("notes").unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Clear faults and trigger stateless VersionVector resync on "notes".
    net.clear_fault(kp_a.device_id(), kp_b.device_id());
    e_a.sync_project_now("notes").await.unwrap();
    e_b.sync_project_now("notes").await.unwrap();

    wait_until(Duration::from_secs(5), || {
        read_text(dir_b_notes.path(), "notes/during-fault.md")
            .is_some_and(|s| s.contains("Must recover."))
    })
    .await;

    // Ensure "work" never leaked into B's "notes" project.
    assert!(read_text(dir_b_notes.path(), "work/secret.md").is_none());
    assert!(!e_b.project_slugs().contains(&"work".to_string()));

    e_a.shutdown().await;
    e_b.shutdown().await;
}

#[tokio::test]
async fn memory_hello_revocation_disconnects_peer_immediately() {
    let kp_a = DeviceKeypair::generate();
    let kp_b = DeviceKeypair::generate();
    let kp_c = DeviceKeypair::generate();

    let mut r_a = DeviceRoster::new(kp_a.device_id(), "A", DeviceRole::DesktopCli);
    let mut r_b = DeviceRoster::new(kp_b.device_id(), "B", DeviceRole::DesktopCli);
    let mut r_c = DeviceRoster::new(kp_c.device_id(), "C", DeviceRole::Mobile);

    let add_b = r_a
        .introducer_add_device(&kp_a, kp_b.device_id(), "B", DeviceRole::DesktopCli, 100)
        .unwrap();
    let add_c = r_a
        .introducer_add_device(&kp_a, kp_c.device_id(), "C", DeviceRole::Mobile, 110)
        .unwrap();
    r_b.record_direct_pairing(kp_a.device_id(), "A", DeviceRole::DesktopCli, 100)
        .unwrap();
    r_b.apply_record(add_b).unwrap();
    r_b.apply_record(add_c).unwrap();
    r_c.record_direct_pairing(kp_a.device_id(), "A", DeviceRole::DesktopCli, 100)
        .unwrap();
    r_c.record_direct_pairing(kp_b.device_id(), "B", DeviceRole::DesktopCli, 110)
        .unwrap();

    let r_a = Arc::new(RwLock::new(r_a));
    let r_b = Arc::new(RwLock::new(r_b));
    let r_c = Arc::new(RwLock::new(r_c));

    let net = MemoryNetwork::new();
    let e_a = SyncEngine::new(
        &MemoryKeyStore::with_keypair(kp_a.clone()),
        Arc::new(net.register(r_a.clone())),
        r_a.clone(),
        None,
    )
    .unwrap();
    let e_b = SyncEngine::new(
        &MemoryKeyStore::with_keypair(kp_b.clone()),
        Arc::new(net.register(r_b.clone())),
        r_b.clone(),
        None,
    )
    .unwrap();
    let e_c = SyncEngine::new(
        &MemoryKeyStore::with_keypair(kp_c.clone()),
        Arc::new(net.register(r_c.clone())),
        r_c.clone(),
        None,
    )
    .unwrap();
    e_a.start();
    e_b.start();
    e_c.start();

    e_a.connect_peer(&DeviceAddr::new(kp_b.device_id())).await.unwrap();
    e_b.connect_peer(&DeviceAddr::new(kp_c.device_id())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(e_b.connected_peers().await.contains(&kp_c.device_id()));

    // A revokes C and broadcasts Hello; B must learn the Revocation, immediately
    // drop its active connection to C, and propagate Hello transitively.
    let mut events_b = e_b.subscribe();
    r_a.write()
        .unwrap()
        .introducer_revoke_device(&kp_a, kp_c.device_id(), Some("stolen".into()), 200)
        .unwrap();
    e_a.broadcast_hello().await;

    wait_until(Duration::from_secs(5), || {
        r_b.read().unwrap().is_revoked(&kp_c.device_id())
    })
    .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while e_b.connected_peers().await.contains(&kp_c.device_id()) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "B must disconnect revoked peer C immediately upon merging RevokeDevice"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!e_b.connected_peers().await.contains(&kp_c.device_id()));

    let mut saw_disconnected_c = false;
    let mut saw_revoked_c = false;
    while let Ok(ev) = events_b.try_recv() {
        match ev {
            SyncEvent::PeerDisconnected { device_id, .. } if device_id == kp_c.device_id() => {
                saw_disconnected_c = true;
            }
            SyncEvent::PeerRevoked { device_id, .. } if device_id == kp_c.device_id() => {
                saw_revoked_c = true;
            }
            _ => {}
        }
    }
    assert!(
        saw_disconnected_c,
        "expected PeerDisconnected event for revoked peer C on B"
    );
    assert!(
        saw_revoked_c,
        "expected PeerRevoked event for revoked peer C on B"
    );

    e_a.shutdown().await;
    e_b.shutdown().await;
    e_c.shutdown().await;
}

#[tokio::test]
async fn iroh_two_device_convergence_and_reconnect_recovery() {
    let kp_a = DeviceKeypair::generate();
    let kp_b = DeviceKeypair::generate();

    let r_a = Arc::new(RwLock::new(DeviceRoster::new(
        kp_a.device_id(),
        "Desktop A",
        DeviceRole::DesktopCli,
    )));
    let r_b = Arc::new(RwLock::new(DeviceRoster::new(
        kp_b.device_id(),
        "Desktop B",
        DeviceRole::DesktopCli,
    )));

    let t_a = Arc::new(
        IrohTransport::bind(kp_a.clone(), r_a.clone(), loopback_config())
            .await
            .unwrap(),
    );
    let t_b = Arc::new(
        IrohTransport::bind(kp_b.clone(), r_b.clone(), loopback_config())
            .await
            .unwrap(),
    );

    // Pair mutually over real b"hirn/pair/1".
    let ticket = t_a.open_pairing_ticket(vec![]);
    t_b.pair_with_ticket(&ticket).await.unwrap();

    let e_a = SyncEngine::new(
        &MemoryKeyStore::with_keypair(kp_a.clone()),
        t_a.clone(),
        r_a.clone(),
        None,
    )
    .unwrap();
    let e_b = SyncEngine::new(
        &MemoryKeyStore::with_keypair(kp_b.clone()),
        t_b.clone(),
        r_b.clone(),
        None,
    )
    .unwrap();
    e_a.start();
    e_b.start();

    let dir_a = tempdir().unwrap();
    let dir_b = tempdir().unwrap();
    api::init_project(dir_a.path(), Some("notes")).unwrap();
    api::init_project(dir_b.path(), None).unwrap();

    let b_a = open_backend(dir_a.path(), kp_a.device_id().loro_peer_id());
    let b_b = open_backend(dir_b.path(), kp_b.device_id().loro_peer_id());

    write_and_ingest(&b_a, "notes/plan.md", "---\ntitle: Plan\n---\n\nStep 1.\n");
    write_and_record_schema(&b_a, "notes/schema.toml", "[properties.title]\ntype = \"string\"\n");

    e_a.register_project("my-notes", b_a.clone()).await.unwrap();
    e_b.register_project("my-notes", b_b.clone()).await.unwrap();

    let addr_b = DeviceAddr::new(kp_b.device_id()).with_addrs(t_b.bound_addrs());
    e_a.connect_peer(&addr_b).await.unwrap();

    wait_until(Duration::from_secs(10), || {
        read_text(dir_b.path(), "notes/plan.md").is_some_and(|s| s.contains("Step 1."))
            && read_text(dir_b.path(), "notes/schema.toml")
                .is_some_and(|s| s.contains("[properties.title]"))
    })
    .await;

    assert!(b_a.lock().unwrap().doctor().unwrap().healthy);
    assert!(b_b.lock().unwrap().doctor().unwrap().healthy);

    // Disconnect and make concurrent edits on both Devices while offline.
    e_a.disconnect_peer(&kp_b.device_id(), "simulated drop").await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    {
        let mut guard = b_a.lock().unwrap();
        guard.load(&DocPath::new("notes/plan.md")).unwrap();
        guard
            .document(&DocPath::new("notes/plan.md"))
            .unwrap()
            .append_block(BlockKind::Paragraph, "Added on A while offline.")
            .unwrap();
        guard.flush(&DocPath::new("notes/plan.md")).unwrap();
    }
    write_and_ingest(&b_b, "notes/offline-b.md", "Created on B while offline.\n");

    // Reconnect over real iroh QUIC and verify bidirectional convergence.
    e_a.connect_peer(&addr_b).await.unwrap();

    wait_until(Duration::from_secs(10), || {
        read_text(dir_b.path(), "notes/plan.md")
            .is_some_and(|s| s.contains("Added on A while offline."))
            && read_text(dir_a.path(), "notes/offline-b.md")
                .is_some_and(|s| s.contains("Created on B while offline."))
    })
    .await;

    assert!(b_a.lock().unwrap().doctor().unwrap().healthy);
    assert!(b_b.lock().unwrap().doctor().unwrap().healthy);

    e_a.shutdown().await;
    e_b.shutdown().await;
}

#[tokio::test]
async fn single_edit_in_multi_doc_project_sends_zero_noop_deltas() {
    let kp_a = DeviceKeypair::generate();
    let kp_b = DeviceKeypair::generate();
    let mut r_a = DeviceRoster::new(kp_a.device_id(), "A", DeviceRole::DesktopCli);
    let mut r_b = DeviceRoster::new(kp_b.device_id(), "B", DeviceRole::DesktopCli);
    r_a.record_direct_pairing(kp_b.device_id(), "B", DeviceRole::DesktopCli, 100)
        .unwrap();
    r_b.record_direct_pairing(kp_a.device_id(), "A", DeviceRole::DesktopCli, 100)
        .unwrap();
    let r_a = Arc::new(RwLock::new(r_a));
    let r_b = Arc::new(RwLock::new(r_b));

    let net = MemoryNetwork::new();
    let e_a = SyncEngine::new(
        &MemoryKeyStore::with_keypair(kp_a.clone()),
        Arc::new(net.register(r_a.clone())),
        r_a,
        None,
    )
    .unwrap();
    let e_b = SyncEngine::new(
        &MemoryKeyStore::with_keypair(kp_b.clone()),
        Arc::new(net.register(r_b.clone())),
        r_b,
        None,
    )
    .unwrap();
    e_a.start();
    e_b.start();

    let mut ev_a = e_a.subscribe();
    let mut ev_b = e_b.subscribe();

    let dir_a = tempdir().unwrap();
    let dir_b = tempdir().unwrap();
    for i in 0..30 {
        let p = dir_a.path().join(format!("notes/doc-{i:02}.md"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, format!("Initial body {i}.\n")).unwrap();
    }
    let b_a = Arc::new(Mutex::new(DataBackend::open(dir_a.path()).unwrap()));
    b_a.lock().unwrap().import_project().unwrap();
    let b_b = Arc::new(Mutex::new(DataBackend::open(dir_b.path()).unwrap()));

    e_a.register_project("notes", b_a.clone()).await.unwrap();
    e_b.register_project("notes", b_b.clone()).await.unwrap();
    e_a.connect_peer(&DeviceAddr::new(kp_b.device_id()))
        .await
        .unwrap();

    wait_until(Duration::from_secs(10), || {
        (0..30).all(|i| {
            read_text(dir_b.path(), &format!("notes/doc-{i:02}.md"))
                .is_some_and(|s| s.contains(&format!("Initial body {i}.")))
        })
    })
    .await;

    // Disconnect and reconnect while fully converged: zero ProjectPushed events expected.
    e_a.disconnect_peer(&kp_b.device_id(), "reconnect check")
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    while ev_a.try_recv().is_ok() {}
    while ev_b.try_recv().is_ok() {}

    e_a.connect_peer(&DeviceAddr::new(kp_b.device_id()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    let mut reconnect_pushes = Vec::new();
    while let Ok(ev) = ev_a.try_recv() {
        if let SyncEvent::ProjectPushed { .. } = ev {
            reconnect_pushes.push(ev);
        }
    }
    while let Ok(ev) = ev_b.try_recv() {
        if let SyncEvent::ProjectPushed { .. } = ev {
            reconnect_pushes.push(ev);
        }
    }
    assert!(
        reconnect_pushes.is_empty(),
        "expected 0 pushes on converged reconnect, got: {reconnect_pushes:?}"
    );

    // Edit 1 doc on A: A must push only that 1 doc, and B must push 0 frames back.
    {
        let mut guard = b_a.lock().unwrap();
        let target = DocPath::new("notes/doc-15.md");
        guard
            .apply_external_edit(&target, "Edited body 15.\n")
            .unwrap();
        guard.flush(&target).unwrap();
    }

    wait_until(Duration::from_secs(5), || {
        read_text(dir_b.path(), "notes/doc-15.md").is_some_and(|s| s.contains("Edited body 15."))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut pushes_a = Vec::new();
    while let Ok(ev) = ev_a.try_recv() {
        if let SyncEvent::ProjectPushed { doc_paths, manifest_bytes, .. } = ev {
            pushes_a.push((doc_paths, manifest_bytes));
        }
    }
    let mut pushes_b = Vec::new();
    while let Ok(ev) = ev_b.try_recv() {
        if let SyncEvent::ProjectPushed { doc_paths, manifest_bytes, .. } = ev {
            pushes_b.push((doc_paths, manifest_bytes));
        }
    }
    assert_eq!(
        pushes_a.len(),
        1,
        "expected exactly 1 push from A for 1 edited doc, got: {pushes_a:?}"
    );
    assert_eq!(pushes_a[0].0, vec!["notes/doc-15.md".to_string()]);
    assert!(
        pushes_b.is_empty(),
        "expected 0 echo pushes from B, got: {pushes_b:?}"
    );

    e_a.shutdown().await;
    e_b.shutdown().await;
}
