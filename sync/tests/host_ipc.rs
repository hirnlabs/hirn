#![cfg(feature = "host")]

use hirn_data::api::init_project;
use hirn_sync::host::ipc::{ConnectionSubscription, IpcRequestHandler};
use hirn_sync::host::{
    HostConfig, HostError, HostKind, HostRuntime, HostSession, HostSessionMode, IpcClient,
    IpcMetadata, IpcServer, acquire_host_lock, derive_endpoint, project_endpoint_id,
    read_ipc_metadata, try_lock_status, write_ipc_metadata,
};
use hirn_sync::{DeviceKeypair, DeviceRole, DeviceRoster};
use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

struct EchoHandler;

impl IpcRequestHandler for EchoHandler {
    fn handle_request<'a>(
        &'a self,
        method: &'a str,
        params: Value,
        _sub: &'a mut ConnectionSubscription,
    ) -> Pin<Box<dyn Future<Output = Result<Value, (i64, String)>> + Send + 'a>> {
        Box::pin(async move {
            Ok(json!({ "method": method, "params": params }))
        })
    }
}

fn test_host_config(home: &TempDir) -> HostConfig {
    HostConfig {
        host_kind: HostKind::Cli,
        device_label: Some("test-host".into()),
        hirn_home: Some(home.path().to_path_buf()),
        project_slug: Some("test-slug".into()),
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        enable_mdns: false,
        custom_relay_url: None,
        peer_addr_hints: Vec::new(),
        watch_debounce: Duration::from_millis(50),
        flush_interval: Duration::from_millis(100),
        enable_watcher: true,
    }
}

fn make_project(name: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let notes_dir = dir.path().join("notes");
    std::fs::create_dir_all(&notes_dir).unwrap();
    std::fs::write(
        notes_dir.join("schema.toml"),
        "required = [\"title\"]\n[properties.title]\ntype = \"string\"\n",
    )
    .unwrap();
    std::fs::write(
        notes_dir.join("01-hello.md"),
        format!("---\ntitle: {name}\n---\n\n# {name}\n\nBody text.\n"),
    )
    .unwrap();
    init_project(dir.path(), None).unwrap();
    dir
}

#[test]
fn deterministic_endpoint_and_ipc_metadata_round_trip() {
    let project = make_project("Endpoint");
    let canonical = std::fs::canonicalize(project.path()).unwrap();
    let ep1 = derive_endpoint(project.path()).unwrap();
    let ep2 = derive_endpoint(&canonical).unwrap();
    assert_eq!(ep1, ep2);
    assert_eq!(project_endpoint_id(&canonical).len(), 32);

    #[cfg(windows)]
    {
        assert!(ep1.starts_with(r"\\.\pipe\hirn-v1-"), "unexpected pipe: {ep1}");
        assert!(ep1.len() < 256);
    }
    #[cfg(unix)]
    {
        assert!(!ep1.starts_with('\0'), "must never use Linux abstract namespace");
        assert!(!ep1.contains("/.hirn/"), "must never place socket inside .hirn/");
        assert!(ep1.ends_with(".sock"));
        assert!(ep1.len() <= 104);
    }

    let hirn_dir = canonical.join(".hirn");
    let meta = IpcMetadata::new(ep1.clone(), HostKind::Desktop, &canonical);
    write_ipc_metadata(&hirn_dir, &meta).unwrap();
    let loaded = read_ipc_metadata(&hirn_dir).unwrap();
    assert_eq!(loaded, meta);
}

#[tokio::test]
async fn major_protocol_version_mismatch_rejected() {
    let project = make_project("Mismatch");
    let canonical = std::fs::canonicalize(project.path()).unwrap();
    let hirn_dir = canonical.join(".hirn");
    let _lock = acquire_host_lock(&hirn_dir).unwrap().unwrap();
    let endpoint = derive_endpoint(&canonical).unwrap();

    // Bind a server speaking protocol version 99 (major mismatch vs v1 client).
    let mut server = IpcServer::bind_with_protocol_version(
        endpoint.clone(),
        canonical.clone(),
        HostKind::Desktop,
        99,
        Arc::new(EchoHandler),
    )
    .unwrap();
    write_ipc_metadata(
        &hirn_dir,
        &IpcMetadata {
            protocol_version: 99,
            endpoint: endpoint.clone(),
            pid: 42424,
            host_kind: HostKind::Desktop,
            project_root: canonical.display().to_string(),
            hirn_version: "9.9.9".into(),
        },
    )
    .unwrap();

    let err = match IpcClient::connect(&endpoint, &canonical).await {
        Ok(_) => panic!("expected VersionMismatch error"),
        Err(err) => err,
    };
    let msg = err.to_string();
    assert!(
        matches!(err, HostError::VersionMismatch { .. }),
        "expected VersionMismatch, got: {msg}"
    );
    assert!(msg.contains("desktop"), "expected host kind in error: {msg}");
    assert!(msg.contains("42424"), "expected PID in error: {msg}");

    server.shutdown().await;
}

#[tokio::test]
async fn hung_host_handshake_times_out_naming_pid() {
    let project = make_project("Hung");
    let canonical = std::fs::canonicalize(project.path()).unwrap();
    let hirn_dir = canonical.join(".hirn");
    let _lock = acquire_host_lock(&hirn_dir).unwrap().unwrap();
    let endpoint = derive_endpoint(&canonical).unwrap();

    write_ipc_metadata(
        &hirn_dir,
        &IpcMetadata {
            protocol_version: 1,
            endpoint: endpoint.clone(),
            pid: 55123,
            host_kind: HostKind::Cli,
            project_root: canonical.display().to_string(),
            hirn_version: "0.1.0".into(),
        },
    )
    .unwrap();

    // Start a raw listener that accepts a connection and never replies to ipc.hello.
    #[cfg(windows)]
    let hold_task = {
        use hirn_sync::host::security_win::UserOnlySecurityAttributes;
        use tokio::net::windows::named_pipe::{PipeMode, ServerOptions};
        let ep = endpoint.clone();
        let sa = UserOnlySecurityAttributes::current_user_only().unwrap();
        let server = unsafe {
            ServerOptions::new()
                .pipe_mode(PipeMode::Byte)
                .first_pipe_instance(true)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(&ep, sa.as_raw_ptr())
                .unwrap()
        };
        tokio::spawn(async move {
            let _keep_sa = sa;
            let _ = server.connect().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        })
    };

    #[cfg(unix)]
    let hold_task = {
        let ep = endpoint.clone();
        let path = std::path::PathBuf::from(&ep);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let _keep = listener.accept().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        })
    };

    let start = Instant::now();
    let err = match IpcClient::connect(&endpoint, &canonical).await {
        Ok(_) => panic!("expected HostTimeout error"),
        Err(err) => err,
    };
    let elapsed = start.elapsed();
    let msg = err.to_string();
    assert!(
        matches!(err, HostError::HostTimeout { pid: 55123, .. }),
        "expected HostTimeout naming PID 55123, got: {msg}"
    );
    assert!(msg.contains("55123"), "error must name PID: {msg}");
    assert!(
        elapsed >= Duration::from_millis(400) && elapsed < Duration::from_secs(2),
        "handshake timeout should be ~500 ms, took {elapsed:?}"
    );

    hold_task.abort();
    #[cfg(unix)]
    let _ = std::fs::remove_file(&endpoint);
}

#[tokio::test]
async fn host_session_in_process_vs_attached_ipc_client_and_async_responsiveness() {
    let project = make_project("Session");
    let home = tempfile::tempdir().unwrap();

    // First HostSession wins .hirn/host.lock -> InProcess.
    let host_session = HostSession::open(project.path(), test_host_config(&home))
        .await
        .unwrap();
    assert_eq!(host_session.mode(), HostSessionMode::InProcess);

    // Second HostSession sees lock held -> transparently attaches as IpcClient.
    let client_session = HostSession::open(project.path(), test_host_config(&home))
        .await
        .unwrap();
    assert_eq!(client_session.mode(), HostSessionMode::IpcClient);

    // Verify lock status reports held.
    assert!(try_lock_status(&project.path().join(".hirn")).unwrap());

    // Subscribe to data change notifications and sync events on the attached IPC client.
    let mut change_rx = client_session.subscribe_changes().await.unwrap();
    let mut _sync_rx = client_session.subscribe_sync_events().await.unwrap();

    // Call data.find over IPC.
    let found = client_session
        .rpc_call("data.find", json!({ "type_name": "notes" }))
        .await
        .unwrap();
    assert_eq!(found["hits"].as_array().unwrap().len(), 1);

    // Async responsiveness: fire data.rebuild and sync.status concurrently over IPC.
    let (rebuild_res, status_res) = tokio::join!(
        client_session.rpc_call("data.rebuild", json!({})),
        client_session.sync_command("sync.status", json!({}))
    );
    assert!(rebuild_res.is_ok(), "rebuild failed: {rebuild_res:?}");
    let status = status_res.unwrap();
    assert_eq!(status["project_slug"], "test-slug");
    assert_eq!(status["host_kind"], "cli");

    // Mutate over IPC and verify client receives pushed notification.
    let set_res = client_session
        .rpc_call(
            "data.set",
            json!({
                "doc": "notes/01-hello.md",
                "updates": { "title": "UpdatedOverIPC" },
                "apply": true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(set_res["applied"], true);

    let notif = tokio::time::timeout(Duration::from_secs(2), change_rx.recv())
        .await
        .expect("timed out waiting for pushed ChangeNotification")
        .unwrap();
    assert_eq!(notif["method"], "data.subscription.event");

    // Closing the attached IPC client does NOT stop the host runtime.
    client_session.shutdown().await;
    assert!(try_lock_status(&project.path().join(".hirn")).unwrap());
    let still_alive = host_session.sync_command("sync.status", json!({})).await;
    assert!(still_alive.is_ok());

    // Shutting down the owner releases host.lock (never unlinking host.lock!).
    host_session.shutdown().await;
    assert!(project.path().join(".hirn").join("host.lock").exists());
    assert!(!try_lock_status(&project.path().join(".hirn")).unwrap());
}

#[tokio::test]
async fn hard_kill_recovery_reclaims_lock_and_endpoint() {
    let project = make_project("Crash");
    let home = tempfile::tempdir().unwrap();
    let canonical = std::fs::canonicalize(project.path()).unwrap();
    let hirn_dir = canonical.join(".hirn");

    // Simulate a previous host that crashed: lock file exists & is released by OS,
    // and (on Unix) a stale socket file may remain on disk.
    let lock = acquire_host_lock(&hirn_dir).unwrap().unwrap();
    drop(lock);

    #[cfg(unix)]
    {
        let endpoint = derive_endpoint(&canonical).unwrap();
        let sock_path = std::path::PathBuf::from(&endpoint);
        if let Some(parent) = sock_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Create a corpse socket (bind then drop listener without removing file).
        {
            let _dead = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
        }
        assert!(sock_path.exists());
    }

    // Restarting HostRuntime cleanly reclaims host.lock and binds the endpoint.
    let rt = HostRuntime::start(project.path(), test_host_config(&home))
        .await
        .unwrap();
    let client = IpcClient::connect_project(project.path()).await.unwrap();
    let status = client.call("sync.status", json!({})).await.unwrap();
    assert_eq!(status["pid"], std::process::id());
    rt.shutdown().await;
}

#[cfg(windows)]
#[tokio::test]
async fn windows_named_pipe_dacl_grants_current_user_and_denies_everyone_and_anonymous() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
        SE_KERNEL_OBJECT,
    };
    use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};

    let project = make_project("WinAcl");
    let home = tempfile::tempdir().unwrap();
    let rt = HostRuntime::start(project.path(), test_host_config(&home))
        .await
        .unwrap();
    let user_sid = hirn_sync::host::security_win::current_user_sid_string().unwrap();

    // Open a client handle to the live Named Pipe and inspect its kernel DACL.
    let pipe_file = std::fs::OpenOptions::new()
        .read(true)
        .open(rt.endpoint())
        .expect("current user must be able to open pipe");

    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let status = unsafe {
        GetSecurityInfo(
            pipe_file.as_raw_handle().cast(),
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    assert_eq!(status, 0, "GetSecurityInfo failed with code {status}");
    assert!(!sd.is_null());
    drop(pipe_file);

    let mut sddl_ptr: *mut u16 = std::ptr::null_mut();
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut sddl_ptr,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(ok, 0, "ConvertSecurityDescriptorToStringSecurityDescriptorW failed");

    let sddl = unsafe {
        let mut len = 0usize;
        while *sddl_ptr.add(len) != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(sddl_ptr, len));
        LocalFree(sddl_ptr.cast());
        LocalFree(sd);
        s
    };

    // Protected DACL granting GA/FA strictly to current user SID — NO Everyone (WD) or Anonymous (AN).
    assert!(sddl.starts_with("D:P"), "expected protected DACL, got: {sddl}");
    assert!(sddl.contains(&user_sid), "DACL must grant current user SID {user_sid}: {sddl}");
    assert!(!sddl.contains(";;;WD)"), "DACL must NOT grant Everyone (WD): {sddl}");
    assert!(!sddl.contains(";;;AN)"), "DACL must NOT grant Anonymous (AN): {sddl}");
    assert!(!sddl.contains(";;;S-1-1-0)"), "DACL must NOT grant S-1-1-0: {sddl}");
    assert!(!sddl.contains(";;;S-1-5-7)"), "DACL must NOT grant S-1-5-7: {sddl}");

    // Ensure a local client running as current user connects cleanly.
    let client = IpcClient::connect_project(project.path()).await.unwrap();
    assert_eq!(client.server_hello().host_kind, HostKind::Cli);
    rt.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_and_parent_dir_have_strict_0700_0600_modes() {
    use std::os::unix::fs::PermissionsExt;

    let project = make_project("UnixMode");
    let home = tempfile::tempdir().unwrap();
    let rt = HostRuntime::start(project.path(), test_host_config(&home))
        .await
        .unwrap();
    let sock_path = std::path::PathBuf::from(rt.endpoint());
    let parent = sock_path.parent().unwrap();

    let dir_mode = std::fs::symlink_metadata(parent).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700, "parent dir mode must be 0700, got {dir_mode:o}");
    let sock_mode = std::fs::symlink_metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(sock_mode, 0o600, "socket mode must be 0600, got {sock_mode:o}");

    rt.shutdown().await;
    assert!(!sock_path.exists(), "socket should be removed on clean shutdown");
}

#[test]
fn roster_smoke_check_helper_compiles() {
    let kp = DeviceKeypair::generate();
    let roster = DeviceRoster::new(kp.device_id(), "cli", DeviceRole::DesktopCli);
    assert!(roster.is_trusted_introducer(&kp.device_id()));
}

#[tokio::test]
async fn host_runtime_emits_data_events_pairing_lifecycle_and_revocation() {
    use hirn_data::{DataEvent, EventOrigin};
    use hirn_sync::SyncEvent;

    let project = make_project("Events");
    let home = tempfile::tempdir().unwrap();
    let rt = HostRuntime::start(project.path(), test_host_config(&home))
        .await
        .unwrap();

    let mut data_rx = rt.subscribe_data_events();
    let mut sync_rx = rt.subscribe_sync_events();

    // Local RPC mutation emits DataEvent::DocUpdated { origin: Local }.
    let res = rt
        .rpc_call(
            "data.set",
            json!({
                "doc": "notes/01-hello.md",
                "updates": { "title": "UpdatedTitle" },
                "apply": true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(res["applied"], true);

    let data_ev = tokio::time::timeout(Duration::from_secs(2), data_rx.recv())
        .await
        .expect("timed out waiting for local DataEvent")
        .unwrap();
    assert!(
        matches!(
            data_ev,
            DataEvent::DocUpdated {
                origin: EventOrigin::Local,
                ..
            }
        ),
        "expected local DocUpdated event, got {data_ev:?}"
    );

    // Opening and cancelling a Pairing Ticket emits opened/closed events.
    let pair = rt.sync_command("sync.pair", json!({})).await.unwrap();
    assert!(pair["ticket"].as_str().unwrap().starts_with("hirn://pair?"));
    let cancel = rt
        .sync_command("sync.pair", json!({ "cancel": true }))
        .await
        .unwrap();
    assert_eq!(cancel["cancelled"], true);

    // Revoking a peer emits PeerRevoked.
    let target = DeviceKeypair::generate().device_id();
    let rev = rt
        .sync_command(
            "sync.revoke",
            json!({ "device_id": target.to_hex(), "reason": "retired" }),
        )
        .await
        .unwrap();
    assert_eq!(rev["revoked"], true);

    let mut saw_opened = false;
    let mut saw_cancelled = false;
    let mut saw_revoked = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && !(saw_opened && saw_cancelled && saw_revoked) {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(100), sync_rx.recv()).await {
            match ev {
                SyncEvent::PairingTicketOpened { .. } => saw_opened = true,
                SyncEvent::PairingTicketClosed { reason } if reason == "cancelled" => {
                    saw_cancelled = true;
                }
                SyncEvent::PeerRevoked { device_id, reason }
                    if device_id == target && reason.as_deref() == Some("retired") =>
                {
                    saw_revoked = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_opened, "expected PairingTicketOpened");
    assert!(saw_cancelled, "expected PairingTicketClosed(cancelled)");
    assert!(saw_revoked, "expected PeerRevoked");

    rt.shutdown().await;
}
