//! `hirn start` and `hirn sync` CLI commands backed by `hirn-sync` (`host` feature).

use crate::host_display::{
    self, DisplayOptions, PeerBannerInfo, ProjectBannerInfo, StartLogLevel, StartupSummary,
};
use clap::{Args, Parser, Subcommand};
use hirn_sync::{
    DeviceId, DeviceRole, DeviceRoster, FileKeyStore, HostConfig, HostError, HostKind, HostRuntime,
    IpcClient, KeyStore, SyncEvent, hirn_home_dir, now_unix_ms, read_ipc_metadata,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};

#[derive(Debug, Parser)]
#[command(
    name = "hirn start",
    bin_name = "hirn start",
    version,
    about = "Run the foreground Host Runtime (file watcher, sync engine, and Local IPC) for one or more Projects"
)]
struct StartCli {
    /// Project directories to host (defaults to the current Project).
    paths: Vec<PathBuf>,
    /// Local UDP bind address for LAN-first iroh transport.
    #[arg(long, default_value = "0.0.0.0:0")]
    bind: SocketAddr,
    /// Disable local-network mDNS discovery.
    #[arg(long)]
    no_mdns: bool,
    /// Optional human-readable label for this Device.
    #[arg(long)]
    label: Option<String>,
    /// Optional explicit Project Slug override (only valid with a single path).
    #[arg(long)]
    slug: Option<String>,
    /// Disable the local file watcher.
    #[arg(long)]
    no_watch: bool,
    /// Emit JSON startup/shutdown events.
    #[arg(long)]
    json: bool,
    /// Enable detailed debug sync & protocol logging (tracing -> stderr).
    #[arg(short = 'd', long)]
    debug: bool,
    /// Set tracing verbosity for `hirn start` logs (stderr).
    #[arg(long, value_enum)]
    log_level: Option<StartLogLevel>,
    /// Disable ANSI colors in output and logs.
    #[arg(long)]
    no_color: bool,
    /// Suppress startup banner and live activity feed (errors still print).
    #[arg(short = 'q', long)]
    quiet: bool,
    /// Disable the interactive TUI and use plain streaming output.
    #[arg(long)]
    no_tui: bool,
}

#[derive(Debug, Parser)]
#[command(
    name = "hirn sync",
    bin_name = "hirn sync",
    version,
    about = "Pair, inspect, and manage trusted Devices for a Hirn Project"
)]
struct SyncCli {
    #[arg(long, global = true)]
    project: Option<PathBuf>,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: SyncCommand,
}

#[derive(Debug, Subcommand)]
enum SyncCommand {
    /// Generate a 5-minute single-use Pairing Ticket URI, or accept a ticket URI to complete pairing.
    Pair(PairArgs),
    /// Join a peer using a `hirn://pair?...` Pairing Ticket URI.
    Join(JoinArgs),
    /// Show sync status, Device ID, roster entries, and active connections.
    Status,
    /// Permanently revoke a Device from the mesh (global tombstone).
    Revoke(RevokeArgs),
}

#[derive(Debug, Args)]
struct PairArgs {
    /// Optional `hirn://pair?...` ticket URI to accept and complete mutual pairing.
    ticket: Option<String>,
    /// Extra `ip:port` reachability hints embedded in a newly generated ticket.
    #[arg(long = "addr")]
    addrs: Vec<SocketAddr>,
    /// Cancel any currently open Pairing Ticket.
    #[arg(long)]
    cancel: bool,
}

#[derive(Debug, Args)]
struct JoinArgs {
    /// `hirn://pair?...` Pairing Ticket URI from the initiator Device.
    ticket: String,
}

#[derive(Debug, Args)]
struct RevokeArgs {
    /// 64-character hex Device ID to permanently revoke.
    device_id: String,
    /// Optional human-readable revocation reason.
    #[arg(long)]
    reason: Option<String>,
}

pub fn find_project_root() -> Result<PathBuf, String> {
    let start = std::env::current_dir().map_err(|e| e.to_string())?;
    let mut current = start.clone();
    loop {
        if current.join(".hirn").is_dir() {
            return Ok(current);
        }
        if !current.pop() {
            return Ok(start);
        }
    }
}

pub fn run_start_from<I, T>(args: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = StartCli::parse_from(args);
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            print_error(cli.json, &format!("failed to start async runtime: {err}"));
            return ExitCode::from(2);
        }
    };
    let is_json = cli.json;
    match rt.block_on(run_start(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, msg)) => {
            print_error(is_json, &msg);
            ExitCode::from(code)
        }
    }
}

async fn run_start(cli: StartCli) -> Result<(), (u8, String)> {
    let paths = if cli.paths.is_empty() {
        vec![find_project_root().map_err(|e| (1, e))?]
    } else {
        cli.paths.clone()
    };
    if cli.slug.is_some() && paths.len() > 1 {
        return Err((1, "--slug can only be used when hosting a single project".into()));
    }

    let opts = DisplayOptions::from_flags(cli.json, cli.quiet, cli.debug, cli.no_color);
    let log_mode = host_display::describe_log_filter(cli.log_level, cli.debug);
    let use_tui = !cli.json
        && !cli.quiet
        && !cli.no_tui
        && std::io::stdout().is_terminal()
        && std::io::stdin().is_terminal();

    let debug_rx = if use_tui {
        let (debug_tx, debug_rx) = mpsc::unbounded_channel();
        host_display::init_tui_tracing(cli.log_level, debug_tx);
        Some(debug_rx)
    } else {
        host_display::init_tracing(cli.log_level, cli.debug, opts.stderr_color);
        None
    };

    let mut runtimes: Vec<Arc<HostRuntime>> = Vec::with_capacity(paths.len());
    let mut subs = Vec::with_capacity(paths.len());
    for path in &paths {
        let cfg = HostConfig {
            host_kind: HostKind::Cli,
            device_label: cli.label.clone(),
            hirn_home: None,
            project_slug: cli.slug.clone(),
            bind_addr: cli.bind,
            enable_mdns: !cli.no_mdns,
            custom_relay_url: None,
            peer_addr_hints: Vec::new(),
            watch_debounce: Duration::from_millis(150),
            flush_interval: Duration::from_millis(hirn_data::FLUSH_INTERVAL_MS),
            enable_watcher: !cli.no_watch,
        };
        match HostRuntime::start(path, cfg).await {
            Ok(runtime) => {
                // Subscribe immediately after start so no early sync/data events are missed.
                let sync_rx = runtime.subscribe_sync_events();
                let data_rx = runtime.subscribe_data_events();
                if cli.json {
                    let payload = json!({
                        "event": "started",
                        "project_root": runtime.canonical_root().display().to_string(),
                        "project_slug": runtime.project_slug(),
                        "device_id": runtime.local_device_id().to_hex(),
                        "endpoint": runtime.endpoint(),
                        "pid": std::process::id(),
                        "bound_addrs": runtime
                            .transport()
                            .bound_addrs()
                            .into_iter()
                            .map(|a| a.to_string())
                            .collect::<Vec<_>>(),
                    });
                    host_display::write_stdout_line(&payload.to_string());
                }
                subs.push((Arc::clone(&runtime), sync_rx, data_rx));
                runtimes.push(runtime);
            }
            Err(err) => {
                for prev in runtimes {
                    prev.shutdown().await;
                }
                return Err((2, err.to_string()));
            }
        }
    }

    if let Some(debug_rx) = debug_rx {
        let summary = build_startup_summary(&runtimes, log_mode).await;
        let tui_res =
            crate::host_tui::run_tui(runtimes.clone(), subs, summary, opts, debug_rx).await;
        for runtime in runtimes {
            runtime.shutdown().await;
        }
        if let Err(err) = tui_res {
            return Err((2, err));
        }
        host_display::write_stdout_line(&host_display::render_shutdown_complete(&opts));
        return Ok(());
    }

    if !opts.json && !opts.quiet && !runtimes.is_empty() {
        let summary = build_startup_summary(&runtimes, log_mode).await;
        let banner = host_display::render_startup_banner(&summary, &opts);
        host_display::write_stdout_line(&banner);
    }

    // Serialize all stdout lines across hosted projects through a single printer task.
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let printer_task = tokio::spawn(async move {
        while let Some(line) = out_rx.recv().await {
            host_display::write_stdout_line(&line);
        }
    });

    let mut listener_tasks = Vec::with_capacity(subs.len());
    if !opts.quiet || opts.json {
        for (runtime, sync_rx, data_rx) in subs {
            let tx = out_tx.clone();
            listener_tasks.push(tokio::spawn(async move {
                forward_runtime_events(runtime, sync_rx, data_rx, opts, tx).await;
            }));
        }
    }

    // Block in foreground until Ctrl-C (or SIGTERM on Unix).
    wait_for_shutdown_signal().await;

    if !opts.json && !opts.quiet {
        let _ = out_tx.send(host_display::render_shutdown_start(&opts));
    }

    for runtime in runtimes {
        runtime.shutdown().await;
    }
    for task in listener_tasks {
        task.abort();
        let _ = task.await;
    }
    drop(out_tx);
    let _ = printer_task.await;

    if opts.json {
        host_display::write_stdout_line(&json!({ "event": "stopped" }).to_string());
    } else if !opts.quiet {
        host_display::write_stdout_line(&host_display::render_shutdown_complete(&opts));
    }
    Ok(())
}

async fn build_startup_summary(
    runtimes: &[Arc<HostRuntime>],
    log_mode: Option<String>,
) -> StartupSummary {
    let first = &runtimes[0];
    let local_id = first.local_device_id();

    let mut addrs: Vec<String> = first
        .transport()
        .local_addr()
        .addrs
        .into_iter()
        .filter(|a| !a.ip().is_unspecified())
        .map(|a| a.to_string())
        .collect();
    if addrs.is_empty() {
        addrs = first
            .transport()
            .bound_addrs()
            .into_iter()
            .map(|a| a.to_string())
            .collect();
    }

    let mut projects = Vec::with_capacity(runtimes.len());
    let mut connected_set: BTreeSet<DeviceId> = BTreeSet::new();
    for rt in runtimes {
        let backend = rt.backend();
        let (note_count, schema_count) = tokio::task::spawn_blocking(move || {
            let guard = backend.lock().expect("DataBackend lock poisoned");
            match guard.manifest_entries() {
                Ok(entries) => {
                    let notes = entries.docs.iter().filter(|d| !d.deleted).count();
                    let schemas = entries
                        .assets
                        .iter()
                        .filter(|a| a.kind == hirn_data::AssetKind::Schema && !a.deleted)
                        .count();
                    (notes, schemas)
                }
                Err(_) => (0, 0),
            }
        })
        .await
        .unwrap_or((0, 0));

        for id in rt.sync_engine().connected_peers().await {
            connected_set.insert(id);
        }

        projects.push(ProjectBannerInfo {
            slug: rt.project_slug().to_string(),
            root: rt.canonical_root().display().to_string(),
            endpoint: rt.endpoint().to_string(),
            note_count,
            schema_count,
        });
    }

    let (peers, revoked_count) = {
        let roster_arc = first.roster();
        let roster = roster_arc.read().expect("roster lock poisoned");
        let mut peers = Vec::new();
        let mut revoked_count = 0usize;
        for entry in roster.entries() {
            if entry.device_id == local_id {
                continue;
            }
            if entry.revoked {
                revoked_count += 1;
                continue;
            }
            if entry.locally_unpaired {
                continue;
            }
            peers.push(PeerBannerInfo {
                device_id: entry.device_id,
                label: entry.label.clone(),
                role: entry.role,
                connected: connected_set.contains(&entry.device_id),
            });
        }
        (peers, revoked_count)
    };

    StartupSummary {
        version: env!("CARGO_PKG_VERSION").to_string(),
        device_label: first.device_label(),
        device_id: local_id,
        mdns_enabled: first.is_mdns_enabled(),
        addrs,
        watcher_enabled: first.is_watcher_enabled(),
        watch_debounce: first.watch_debounce(),
        log_mode,
        projects,
        peers,
        revoked_count,
    }
}

async fn forward_runtime_events(
    runtime: Arc<HostRuntime>,
    mut sync_rx: broadcast::Receiver<SyncEvent>,
    mut data_rx: broadcast::Receiver<hirn_data::DataEvent>,
    opts: DisplayOptions,
    out_tx: mpsc::UnboundedSender<String>,
) {
    let slug = runtime.project_slug().to_string();
    let mut sync_open = true;
    let mut data_open = true;
    while sync_open || data_open {
        tokio::select! {
            res = sync_rx.recv(), if sync_open => {
                match res {
                    Ok(event) => {
                        let peer_label = sync_event_peer_id(&event)
                            .and_then(|id| runtime.peer_display_label(&id));
                        let online_count = runtime.sync_engine().connected_peers().await.len();
                        if opts.json {
                            let payload = host_display::sync_event_to_json(
                                &slug,
                                &event,
                                peer_label.as_deref(),
                                online_count,
                            );
                            let _ = out_tx.send(payload.to_string());
                        } else if let Some(line) = host_display::format_sync_event(
                            &slug,
                            &event,
                            peer_label.as_deref(),
                            online_count,
                            &opts,
                        ) {
                            let _ = out_tx.send(line);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        if !opts.json {
                            let _ = out_tx.send(host_display::format_lag_warning(
                                &slug,
                                "sync",
                                skipped,
                                &opts,
                            ));
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        sync_open = false;
                    }
                }
            }
            res = data_rx.recv(), if data_open => {
                match res {
                    Ok(event) => {
                        tracing::debug!(slug = %slug, ?event, "data event");
                        if opts.json {
                            if let Some(payload) = host_display::data_event_to_json(&slug, &event) {
                                let _ = out_tx.send(payload.to_string());
                            }
                        } else if let Some(line) =
                            host_display::format_data_event(&slug, &event, &opts)
                        {
                            let _ = out_tx.send(line);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        if !opts.json {
                            let _ = out_tx.send(host_display::format_lag_warning(
                                &slug,
                                "data",
                                skipped,
                                &opts,
                            ));
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        data_open = false;
                    }
                }
            }
        }
    }
}

fn sync_event_peer_id(event: &SyncEvent) -> Option<DeviceId> {
    match event {
        SyncEvent::PeerConnected { device_id }
        | SyncEvent::PeerDisconnected { device_id, .. }
        | SyncEvent::ProjectSynced { device_id, .. }
        | SyncEvent::ProjectPushed { device_id, .. }
        | SyncEvent::PairingCompleted { device_id, .. }
        | SyncEvent::PeerRevoked { device_id, .. }
        | SyncEvent::RemoteProjectAvailable { device_id, .. }
        | SyncEvent::PeerDiscovered { device_id, .. } => Some(*device_id),
        SyncEvent::RosterUpdated { .. }
        | SyncEvent::ConflictDetected { .. }
        | SyncEvent::PairingTicketOpened { .. }
        | SyncEvent::PairingTicketClosed { .. } => None,
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub fn run_sync_from<I, T>(args: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = SyncCli::parse_from(args);
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            print_error(cli.json, &format!("failed to start async runtime: {err}"));
            return ExitCode::from(2);
        }
    };
    match rt.block_on(run_sync(&cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, msg)) => {
            print_error(cli.json, &msg);
            ExitCode::from(code)
        }
    }
}

async fn run_sync(cli: &SyncCli) -> Result<(), (u8, String)> {
    let root = match &cli.project {
        Some(p) => p.clone(),
        None => find_project_root().map_err(|e| (1, e))?,
    };
    match &cli.command {
        SyncCommand::Pair(args) => cmd_pair(&root, args, cli.json).await,
        SyncCommand::Join(args) => cmd_join(&root, args, cli.json).await,
        SyncCommand::Status => cmd_status(&root, cli.json).await,
        SyncCommand::Revoke(args) => cmd_revoke(&root, args, cli.json).await,
    }
}

async fn connect_live_host(root: &Path) -> Result<IpcClient, HostError> {
    IpcClient::connect_project(root).await
}

async fn cmd_pair(root: &Path, args: &PairArgs, json_out: bool) -> Result<(), (u8, String)> {
    let client = connect_live_host(root).await.map_err(|err| {
        if matches!(err, HostError::NotRunning { .. }) {
            (
                1,
                "no running Hirn host for this project — run `hirn start` first".to_string(),
            )
        } else {
            (2, err.to_string())
        }
    })?;
    let params = if args.cancel {
        json!({ "cancel": true })
    } else if let Some(ref ticket) = args.ticket {
        json!({ "ticket": ticket })
    } else {
        let extra: Vec<String> = args.addrs.iter().map(|a| a.to_string()).collect();
        json!({ "extra_addrs": extra })
    };
    let res = client
        .call("sync.pair", params)
        .await
        .map_err(|e| (2, e.to_string()))?;
    print_value(json_out, &res, |v| {
        if v.get("cancelled").and_then(Value::as_bool) == Some(true) {
            println!("cancelled open pairing ticket");
        } else if v.get("paired").and_then(Value::as_bool) == Some(true) {
            println!(
                "paired with {} ({})",
                v["label"].as_str().unwrap_or("unknown"),
                v["device_id"].as_str().unwrap_or("")
            );
        } else if let Some(uri) = v.get("ticket").and_then(Value::as_str) {
            println!("{uri}");
        } else {
            println!("{v}");
        }
    });
    Ok(())
}

async fn cmd_join(root: &Path, args: &JoinArgs, json_out: bool) -> Result<(), (u8, String)> {
    let client = connect_live_host(root).await.map_err(|err| {
        if matches!(err, HostError::NotRunning { .. }) {
            (
                1,
                "no running Hirn host for this project — run `hirn start` first".to_string(),
            )
        } else {
            (2, err.to_string())
        }
    })?;
    let res = client
        .call("sync.join", json!({ "ticket": args.ticket }))
        .await
        .map_err(|e| (2, e.to_string()))?;
    print_value(json_out, &res, |v| {
        println!(
            "joined {} ({}) — connected={}",
            v["label"].as_str().unwrap_or("unknown"),
            v["device_id"].as_str().unwrap_or(""),
            v["connected"].as_bool().unwrap_or(false)
        );
    });
    Ok(())
}

async fn cmd_status(root: &Path, json_out: bool) -> Result<(), (u8, String)> {
    match connect_live_host(root).await {
        Ok(client) => {
            let res = client
                .call("sync.status", json!({}))
                .await
                .map_err(|e| (2, e.to_string()))?;
            print_value(json_out, &res, print_status_human);
            Ok(())
        }
        Err(HostError::NotRunning { .. }) => {
            // Fall back to local offline config if no host is running.
            let val = offline_status(root).map_err(|e| (1, e))?;
            print_value(json_out, &val, print_status_human);
            Ok(())
        }
        Err(err) => Err((2, err.to_string())),
    }
}

async fn cmd_revoke(root: &Path, args: &RevokeArgs, json_out: bool) -> Result<(), (u8, String)> {
    match connect_live_host(root).await {
        Ok(client) => {
            let res = client
                .call(
                    "sync.revoke",
                    json!({ "device_id": args.device_id, "reason": args.reason }),
                )
                .await
                .map_err(|e| (2, e.to_string()))?;
            print_value(json_out, &res, |v| {
                println!(
                    "revoked {}",
                    v["device_id"].as_str().unwrap_or(&args.device_id)
                );
            });
            Ok(())
        }
        Err(HostError::NotRunning { .. }) => {
            let hirn_dir = root.join(".hirn");
            if let Ok(true) = hirn_sync::try_lock_status(&hirn_dir) {
                let (kind, pid) = read_ipc_metadata(&hirn_dir)
                    .map(|m| (m.host_kind.to_string(), m.pid))
                    .unwrap_or_else(|| ("unknown".to_string(), 0));
                return Err((
                    2,
                    format!("host ({kind}, PID {pid}) holds host.lock but IPC endpoint is unreachable"),
                ));
            }
            let target_id = DeviceId::from_hex(&args.device_id).map_err(|e| (1, e.to_string()))?;
            let home = hirn_home_dir().map_err(|e| (1, e.to_string()))?;
            let key_store = FileKeyStore::new(home.join("device.key"));
            let keypair = key_store.load_or_generate().map_err(|e| (1, e.to_string()))?;
            let roster_path = home.join("roster.json");
            let mut roster = DeviceRoster::load_or_new(
                &roster_path,
                keypair.device_id(),
                "hirn-cli",
                DeviceRole::DesktopCli,
            )
            .map_err(|e| (1, e.to_string()))?;
            roster
                .introducer_revoke_device(&keypair, target_id, args.reason.clone(), now_unix_ms())
                .map_err(|e| (1, e.to_string()))?;
            roster.save_to_path(&roster_path).map_err(|e| (1, e.to_string()))?;
            let val = json!({
                "revoked": true,
                "offline": true,
                "device_id": target_id.to_hex(),
                "reason": args.reason,
            });
            print_value(json_out, &val, |v| {
                println!(
                    "revoked {} offline (will propagate on next `hirn start`)",
                    v["device_id"].as_str().unwrap_or(&args.device_id)
                );
            });
            Ok(())
        }
        Err(err) => Err((2, err.to_string())),
    }
}

fn offline_status(root: &Path) -> Result<Value, String> {
    let home = hirn_home_dir().map_err(|e| e.to_string())?;
    let key_store = FileKeyStore::new(home.join("device.key"));
    let keypair = key_store.load().map_err(|e| e.to_string())?;
    let device_id = keypair.as_ref().map(|kp| kp.device_id());
    let roster_path = home.join("roster.json");
    let (active_peers, revoked_peers, entries) = if roster_path.exists() {
        let roster = DeviceRoster::load_from_path(&roster_path).map_err(|e| e.to_string())?;
        let active: Vec<String> = roster.active_peers().into_iter().map(|d| d.to_hex()).collect();
        let revoked: Vec<String> = roster
            .entries()
            .into_iter()
            .filter(|e| e.revoked)
            .map(|e| e.device_id.to_hex())
            .collect();
        let entries: Vec<Value> = roster
            .entries()
            .into_iter()
            .filter_map(|e| serde_json::to_value(e).ok())
            .collect();
        (active, revoked, entries)
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };
    let slug = hirn_data::types::ProjectLayout::new(root)
        .project_slug()
        .ok()
        .flatten();
    Ok(json!({
        "host_online": false,
        "device_id": device_id.map(|d| d.to_hex()),
        "hirn_home": home.display().to_string(),
        "project_root": root.display().to_string(),
        "project_slug": slug,
        "connected_peers": [],
        "active_peers": active_peers,
        "revoked_peers": revoked_peers,
        "entries": entries,
    }))
}

fn print_status_human(v: &Value) {
    let online = v.get("host_online").and_then(Value::as_bool).unwrap_or(true);
    println!("host: {}", if online { "running" } else { "offline" });
    if let Some(id) = v.get("device_id").and_then(Value::as_str) {
        println!("device: {id}");
    }
    if let Some(slug) = v.get("project_slug").and_then(Value::as_str) {
        println!("slug: {slug}");
    }
    if let Some(ep) = v.get("endpoint").and_then(Value::as_str) {
        println!("endpoint: {ep}");
    }
    if let Some(pid) = v.get("pid").and_then(Value::as_u64) {
        println!("pid: {pid}");
    }
    if let Some(open) = v.get("pairing_open").and_then(Value::as_bool) {
        println!("pairing: {}", if open { "open" } else { "closed" });
    }
    let connected = v
        .get("connected_peers")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let active = v
        .get("active_peers")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let revoked = v
        .get("revoked_peers")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    println!("peers: {connected} connected, {active} paired, {revoked} revoked");
}

fn print_value(json_out: bool, value: &Value, human: impl FnOnce(&Value)) {
    if json_out {
        match serde_json::to_string_pretty(value) {
            Ok(s) => println!("{s}"),
            Err(e) => eprintln!("error: cannot serialise output: {e}"),
        }
    } else {
        human(value);
    }
}

fn print_error(json_out: bool, msg: &str) {
    if json_out {
        eprintln!("{}", json!({ "error": msg }));
    } else {
        eprintln!("error: {msg}");
    }
}
