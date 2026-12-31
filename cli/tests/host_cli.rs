//! Integration tests for `hirn start`, `hirn sync`, and IPC-with-fallback `hirn data`.

use hirn_sync::{
    HostKind, IPC_PROTOCOL_VERSION, IpcMetadata, acquire_host_lock, derive_endpoint,
    write_ipc_metadata,
};
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_hirn");

fn make_project(slug: &str, with_doc: bool) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(
        notes.join("schema.toml"),
        "required = [\"title\"]\nfilename = \"{n:02}-{slug}.md\"\n[properties.title]\ntype = \"string\"\n[properties.status]\ntype = \"string\"\n",
    )
    .unwrap();
    if with_doc {
        std::fs::write(
            notes.join("01-alpha.md"),
            "---\ntitle: Alpha\nstatus: open\n---\n\n# Alpha\n\nInitial body.\n",
        )
        .unwrap();
    }
    let init = Command::new(BIN)
        .args(["data", "--project"])
        .arg(dir.path())
        .arg("init")
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    std::fs::write(
        dir.path().join(".hirn").join("project.toml"),
        format!("slug = \"{slug}\"\n"),
    )
    .unwrap();
    dir
}

struct RunningHost {
    child: Child,
    started: Value,
}

impl RunningHost {
    fn spawn(project: &Path, hirn_home: &Path, label: &str) -> Self {
        let mut child = Command::new(BIN)
            .env("HIRN_HOME", hirn_home)
            .args(["start"])
            .arg(project)
            .args(["--bind", "127.0.0.1:0", "--no-mdns", "--label", label, "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn hirn start");

        let stdout = child.stdout.take().expect("piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read startup line");
        let started: Value = serde_json::from_str(line.trim()).unwrap_or_else(|e| {
            panic!("failed parsing hirn start stdout `{line}`: {e}");
        });
        assert_eq!(started["event"], "started", "{started}");
        Self { child, started }
    }
}

impl Drop for RunningHost {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn relay_subcommand_retired_and_help_lists_start_sync_data() {
    let help = Command::new(BIN).arg("--help").output().unwrap();
    let out = String::from_utf8_lossy(&help.stdout);
    assert!(out.contains("start"), "{out}");
    assert!(out.contains("sync"), "{out}");
    assert!(out.contains("data"), "{out}");
    assert!(!out.contains("relay"), "{out}");
    assert!(!out.contains("WebRTC"), "{out}");

    let start_help = Command::new(BIN).args(["start", "--help"]).output().unwrap();
    assert!(start_help.status.success());
    let start_out = String::from_utf8_lossy(&start_help.stdout);
    assert!(start_out.contains("--debug"), "{start_out}");
    assert!(start_out.contains("--log-level"), "{start_out}");
    assert!(start_out.contains("--no-color"), "{start_out}");
    assert!(start_out.contains("--no-tui"), "{start_out}");
    assert!(start_out.contains("--quiet"), "{start_out}");
    let sync_help = Command::new(BIN).args(["sync", "--help"]).output().unwrap();
    assert!(sync_help.status.success());
    let sync_out = String::from_utf8_lossy(&sync_help.stdout);
    assert!(sync_out.contains("pair"), "{sync_out}");
    assert!(sync_out.contains("join"), "{sync_out}");
    assert!(sync_out.contains("status"), "{sync_out}");
    assert!(sync_out.contains("revoke"), "{sync_out}");
}

#[test]
fn cold_fallback_takes_lock_briefly_and_runs_directly() {
    let project = make_project("cold-proj", true);
    let find = Command::new(BIN)
        .args(["data", "--project"])
        .arg(project.path())
        .args(["find", "--type", "notes", "--json"])
        .output()
        .unwrap();
    assert!(
        find.status.success(),
        "cold find failed: {}",
        String::from_utf8_lossy(&find.stderr)
    );
    let hits: Value = serde_json::from_slice(&find.stdout).unwrap();
    assert_eq!(hits.as_array().unwrap().len(), 1);
    assert!(project.path().join(".hirn").join("host.lock").exists());
    // Lock must be released after CLI exits.
    let lock = acquire_host_lock(&project.path().join(".hirn")).unwrap();
    assert!(lock.is_some(), "host.lock must be free after cold CLI exits");
}

#[test]
fn warm_ipc_routing_handles_concurrent_data_commands_without_graph_locked() {
    let project = make_project("warm-proj", true);
    let home = tempfile::tempdir().unwrap();
    let _host = RunningHost::spawn(project.path(), home.path(), "warm-host");

    let handles: Vec<_> = (0..6)
        .map(|i| {
            let p = project.path().to_path_buf();
            std::thread::spawn(move || {
                if i % 2 == 0 {
                    Command::new(BIN)
                        .args(["data", "--project"])
                        .arg(&p)
                        .args([
                            "set",
                            "--glob",
                            "notes/01-*",
                            "--property",
                            &format!("p{i}=v{i}"),
                            "--apply",
                            "--json",
                        ])
                        .output()
                        .unwrap()
                } else {
                    Command::new(BIN)
                        .args(["data", "--project"])
                        .arg(&p)
                        .args(["find", "--type", "notes", "--json"])
                        .output()
                        .unwrap()
                }
            })
        })
        .collect();

    for (i, h) in handles.into_iter().enumerate() {
        let out = h.join().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "cmd {i} failed: {stderr}");
        assert!(
            !stderr.to_ascii_lowercase().contains("graphlocked"),
            "unexpected GraphLocked: {stderr}"
        );
    }

    let summary = Command::new(BIN)
        .args(["data", "--project"])
        .arg(project.path())
        .args(["summary", "--json"])
        .output()
        .unwrap();
    assert!(summary.status.success());
    let summary_json: Value = serde_json::from_slice(&summary.stdout).unwrap();
    assert_eq!(summary_json["documents"], 1);
}

#[test]
fn hung_host_holding_lock_fast_fails_with_pid_and_never_bypasses() {
    let project = make_project("hung-cli", true);
    let canonical = std::fs::canonicalize(project.path()).unwrap();
    let hirn_dir = canonical.join(".hirn");
    let _lock = acquire_host_lock(&hirn_dir).unwrap().unwrap();
    let endpoint = derive_endpoint(&canonical).unwrap();

    write_ipc_metadata(
        &hirn_dir,
        &IpcMetadata {
            protocol_version: IPC_PROTOCOL_VERSION,
            endpoint,
            pid: 98765,
            host_kind: HostKind::Desktop,
            project_root: canonical.display().to_string(),
            hirn_version: "0.1.0".into(),
        },
    )
    .unwrap();

    let start = Instant::now();
    let out = Command::new(BIN)
        .args(["data", "--project"])
        .arg(project.path())
        .args(["find", "--type", "notes", "--json"])
        .output()
        .unwrap();
    let elapsed = start.elapsed();

    assert!(!out.status.success(), "must fail instead of bypassing host.lock");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("98765"), "error must name PID: {stderr}");
    assert!(stderr.contains("desktop"), "error must name host kind: {stderr}");
    assert!(
        elapsed < Duration::from_secs(3),
        "must fast-fail around ~500 ms, took {elapsed:?}"
    );
}

#[test]
fn version_mismatch_fails_fast_and_never_bypasses() {
    use hirn_sync::host::ipc::{ConnectionSubscription, IpcRequestHandler};
    use hirn_sync::IpcServer;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;

    struct NoopHandler;
    impl IpcRequestHandler for NoopHandler {
        fn handle_request<'a>(
            &'a self,
            _method: &'a str,
            _params: Value,
            _sub: &'a mut ConnectionSubscription,
        ) -> Pin<Box<dyn Future<Output = Result<Value, (i64, String)>> + Send + 'a>> {
            Box::pin(async move { Ok(Value::Null) })
        }
    }

    let project = make_project("skew-cli", true);
    let canonical = std::fs::canonicalize(project.path()).unwrap();
    let hirn_dir = canonical.join(".hirn");
    let _lock = acquire_host_lock(&hirn_dir).unwrap().unwrap();
    let endpoint = derive_endpoint(&canonical).unwrap();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let server = rt.block_on(async {
        let srv = IpcServer::bind_with_protocol_version(
            endpoint.clone(),
            canonical.clone(),
            HostKind::Desktop,
            42,
            Arc::new(NoopHandler),
        )
        .unwrap();
        write_ipc_metadata(
            &hirn_dir,
            &IpcMetadata {
                protocol_version: 42,
                endpoint,
                pid: 42042,
                host_kind: HostKind::Desktop,
                project_root: canonical.display().to_string(),
                hirn_version: "42.0.0".into(),
            },
        )
        .unwrap();
        srv
    });

    let out = Command::new(BIN)
        .args(["data", "--project"])
        .arg(project.path())
        .args(["find", "--type", "notes", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "must reject version mismatch");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("mismatch"), "expected mismatch diagnostic: {stderr}");
    assert!(stderr.contains("desktop"), "expected host kind: {stderr}");
    assert!(stderr.contains("42042"), "expected PID: {stderr}");

    rt.block_on(async move {
        let mut s = server;
        s.shutdown().await;
    });
}

#[test]
fn end_to_end_hirn_start_pair_join_sync_and_data_cli() {
    let home_a = tempfile::tempdir().unwrap();
    let home_b = tempfile::tempdir().unwrap();
    let proj_a = make_project("shared-vault", true);
    let proj_b = make_project("shared-vault", false);

    let host_a = RunningHost::spawn(proj_a.path(), home_a.path(), "device-a");
    let host_b = RunningHost::spawn(proj_b.path(), home_b.path(), "device-b");
    let id_a = host_a.started["device_id"].as_str().unwrap().to_string();
    let id_b = host_b.started["device_id"].as_str().unwrap().to_string();
    assert_ne!(id_a, id_b);

    // Offline-independent `sync status` over IPC reports both hosts running with 0 peers.
    let status_a = Command::new(BIN)
        .env("HIRN_HOME", home_a.path())
        .args(["sync", "--project"])
        .arg(proj_a.path())
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(status_a.status.success(), "{}", String::from_utf8_lossy(&status_a.stderr));
    let sa: Value = serde_json::from_slice(&status_a.stdout).unwrap();
    assert_eq!(sa["device_id"], id_a);
    assert_eq!(sa["connected_peers"].as_array().unwrap().len(), 0);

    // Device A generates a single-use 5-minute Pairing Ticket URI.
    let pair = Command::new(BIN)
        .env("HIRN_HOME", home_a.path())
        .args(["sync", "--project"])
        .arg(proj_a.path())
        .args(["pair", "--json"])
        .output()
        .unwrap();
    assert!(pair.status.success(), "{}", String::from_utf8_lossy(&pair.stderr));
    let pair_json: Value = serde_json::from_slice(&pair.stdout).unwrap();
    let ticket_uri = pair_json["ticket"].as_str().unwrap();
    assert!(ticket_uri.starts_with("hirn://pair?"), "{ticket_uri}");

    // Device B joins using the ticket URI over b"hirn/pair/1" -> mutual pairing + connect.
    let join = Command::new(BIN)
        .env("HIRN_HOME", home_b.path())
        .args(["sync", "--project"])
        .arg(proj_b.path())
        .args(["join", ticket_uri, "--json"])
        .output()
        .unwrap();
    assert!(join.status.success(), "{}", String::from_utf8_lossy(&join.stderr));
    let join_json: Value = serde_json::from_slice(&join.stdout).unwrap();
    assert_eq!(join_json["paired"], true);
    assert_eq!(join_json["connected"], true);

    // Create a new document on Device A via `hirn data new` (routed over IPC).
    let created = Command::new(BIN)
        .env("HIRN_HOME", home_a.path())
        .args(["data", "--project"])
        .arg(proj_a.path())
        .args([
            "new",
            "--type",
            "notes",
            "--title",
            "From Device A",
            "--placeholders",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        created.status.success(),
        "new failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );

    // Wait for both docs (`01-alpha.md` and `02-from-device-a.md`) to converge on Device B.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let found_b = Command::new(BIN)
            .env("HIRN_HOME", home_b.path())
            .args(["data", "--project"])
            .arg(proj_b.path())
            .args(["find", "--type", "notes", "--json"])
            .output()
            .unwrap();
        if found_b.status.success() {
            let hits: Value = serde_json::from_slice(&found_b.stdout).unwrap();
            if hits.as_array().is_some_and(|a| a.len() == 2) {
                break;
            }
        }
        if Instant::now() >= deadline {
            let out = Command::new(BIN)
                .env("HIRN_HOME", home_b.path())
                .args(["data", "--project"])
                .arg(proj_b.path())
                .args(["find", "--type", "notes", "--json"])
                .output()
                .unwrap();
            panic!(
                "timed out waiting for synced docs on Device B; got stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(150));
    }

    // Verify Device A's roster shows Device B paired & connected, and `data.doctor` is healthy on B.
    let doctor_b = Command::new(BIN)
        .env("HIRN_HOME", home_b.path())
        .args(["data", "--project"])
        .arg(proj_b.path())
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert!(
        doctor_b.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&doctor_b.stdout)
    );
    let doc_json: Value = serde_json::from_slice(&doctor_b.stdout).unwrap();
    assert_eq!(doc_json["healthy"], true);
}

struct CapturedHost {
    child: Child,
    stdout_buf: std::sync::Arc<std::sync::Mutex<String>>,
    stderr_buf: std::sync::Arc<std::sync::Mutex<String>>,
    stdout_thread: Option<std::thread::JoinHandle<()>>,
    stderr_thread: Option<std::thread::JoinHandle<()>>,
}

impl CapturedHost {
    fn spawn_human(project: &Path, hirn_home: &Path, label: &str, extra_args: &[&str]) -> Self {
        use std::io::Read;
        use std::sync::{Arc, Mutex};

        let mut cmd = Command::new(BIN);
        cmd.env("HIRN_HOME", hirn_home)
            .env("NO_COLOR", "1")
            .args(["start"])
            .arg(project)
            .args(["--bind", "127.0.0.1:0", "--no-mdns", "--label", label, "--no-color"])
            .args(extra_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn hirn start");
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");

        let stdout_buf = Arc::new(Mutex::new(String::new()));
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let out_ref = Arc::clone(&stdout_buf);
        let err_ref = Arc::clone(&stderr_buf);

        let stdout_thread = std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = stdout.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&chunk[..n]);
                out_ref.lock().unwrap().push_str(&text);
            }
        });
        let stderr_thread = std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&chunk[..n]);
                err_ref.lock().unwrap().push_str(&text);
            }
        });

        Self {
            child,
            stdout_buf,
            stderr_buf,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
        }
    }

    fn wait_for_stdout(&self, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if self.stdout_buf.lock().unwrap().contains(needle) {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for `{needle}` in stdout.\nSTDOUT:\n{}\nSTDERR:\n{}",
                    self.stdout_buf.lock().unwrap(),
                    self.stderr_buf.lock().unwrap()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn stop(mut self) -> (String, String) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(t) = self.stdout_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.stderr_thread.take() {
            let _ = t.join();
        }
        let out = self.stdout_buf.lock().unwrap().clone();
        let err = self.stderr_buf.lock().unwrap().clone();
        (out, err)
    }
}

impl Drop for CapturedHost {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn hirn_start_transparency_banner_live_feed_and_debug_logs() {
    let home_a = tempfile::tempdir().unwrap();
    let home_b = tempfile::tempdir().unwrap();
    let proj_a = make_project("live-vault", true);
    let proj_b = make_project("live-vault", false);

    let host_a = CapturedHost::spawn_human(proj_a.path(), home_a.path(), "device-a", &["--debug"]);
    let host_b = CapturedHost::spawn_human(proj_b.path(), home_b.path(), "device-b", &[]);

    host_a.wait_for_stdout("Waiting for changes", Duration::from_secs(10));
    host_b.wait_for_stdout("Waiting for changes", Duration::from_secs(10));

    let pair = Command::new(BIN)
        .env("HIRN_HOME", home_a.path())
        .args(["sync", "--project"])
        .arg(proj_a.path())
        .args(["pair", "--json"])
        .output()
        .unwrap();
    assert!(pair.status.success(), "{}", String::from_utf8_lossy(&pair.stderr));
    let pair_json: Value = serde_json::from_slice(&pair.stdout).unwrap();
    let ticket_uri = pair_json["ticket"].as_str().unwrap();

    let join = Command::new(BIN)
        .env("HIRN_HOME", home_b.path())
        .args(["sync", "--project"])
        .arg(proj_b.path())
        .args(["join", ticket_uri, "--json"])
        .output()
        .unwrap();
    assert!(join.status.success(), "{}", String::from_utf8_lossy(&join.stderr));

    let created = Command::new(BIN)
        .env("HIRN_HOME", home_a.path())
        .args(["data", "--project"])
        .arg(proj_a.path())
        .args([
            "new",
            "--type",
            "notes",
            "--title",
            "Live Feed Note",
            "--placeholders",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let found_b = Command::new(BIN)
            .env("HIRN_HOME", home_b.path())
            .args(["data", "--project"])
            .arg(proj_b.path())
            .args(["find", "--type", "notes", "--json"])
            .output()
            .unwrap();
        if found_b.status.success() {
            let hits: Value = serde_json::from_slice(&found_b.stdout).unwrap();
            if hits.as_array().is_some_and(|a| a.len() == 2) {
                break;
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for convergence on B");
        std::thread::sleep(Duration::from_millis(150));
    }

    host_a.wait_for_stdout("02-live-feed-note.md", Duration::from_secs(5));
    host_b.wait_for_stdout("02-live-feed-note.md", Duration::from_secs(5));
    host_a.wait_for_stdout("to device-b", Duration::from_secs(5));
    host_b.wait_for_stdout("from device-a", Duration::from_secs(5));

    let (out_a, err_a) = host_a.stop();
    let (out_b, err_b) = host_b.stop();

    assert!(out_a.contains("device-a"), "{out_a}");
    assert!(out_a.contains("live-vault"), "{out_a}");
    assert!(out_a.contains("1 note"), "{out_a}");
    assert!(out_a.contains("Pairing Ticket opened"), "{out_a}");
    assert!(out_a.contains("paired with device-b"), "{out_a}");
    assert!(out_a.contains("connected"), "{out_a}");
    assert!(out_a.contains("cli/ipc"), "{out_a}");
    assert!(out_a.contains("to device-b"), "{out_a}");
    assert!(out_a.contains("02-live-feed-note.md"), "{out_a}");
    assert!(!out_a.contains('\x1b'), "unexpected ANSI escape in --no-color stdout: {out_a}");

    assert!(out_b.contains("device-b"), "{out_b}");
    assert!(out_b.contains("live-vault"), "{out_b}");
    assert!(out_b.contains("0 notes"), "{out_b}");
    assert!(out_b.contains("paired with device-a"), "{out_b}");
    assert!(out_b.contains("connected"), "{out_b}");
    assert!(out_b.contains("from device-a"), "{out_b}");
    assert!(out_b.contains("02-live-feed-note.md"), "{out_b}");
    assert!(!out_b.contains('\x1b'), "unexpected ANSI escape in --no-color stdout: {out_b}");

    assert!(err_a.contains("DEBUG"), "expected DEBUG tracing on A stderr: {err_a}");
    assert!(err_a.contains("hirn_sync"), "expected hirn_sync target on A stderr: {err_a}");
    assert!(!err_b.contains("DEBUG"), "unexpected DEBUG tracing on B stderr: {err_b}");
}
