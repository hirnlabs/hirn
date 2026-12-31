//! Terminal presentation, live activity formatting, NDJSON serialization,
//! and optional `tracing` initialization for `hirn start`.

use chrono::{DateTime, Local};
use clap::ValueEnum;
use hirn_data::{DataEvent, EventOrigin};
use hirn_sync::{DeviceId, DeviceRole, SyncEvent};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{IsTerminal, Write};
use std::time::Duration;

const NORMAL_PATH_LIMIT: usize = 4;

/// Log verbosity for `hirn start --log-level`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StartLogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl StartLogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    fn filter_directive(self) -> &'static str {
        match self {
            Self::Error => "hirn_sync=error,hirn_agent=error,error",
            Self::Warn => "hirn_sync=warn,hirn_agent=warn,warn",
            Self::Info => "hirn_sync=info,hirn_agent=info,warn",
            Self::Debug => "hirn_sync=debug,hirn_agent=debug,warn",
            Self::Trace => {
                "hirn_sync=trace,hirn_agent=trace,iroh=debug,iroh_mdns_address_lookup=debug,warn"
            }
        }
    }
}

/// Output formatting options for `hirn start`.
#[derive(Debug, Clone, Copy)]
pub struct DisplayOptions {
    pub json: bool,
    pub quiet: bool,
    pub debug: bool,
    pub color: bool,
    pub stderr_color: bool,
}

impl DisplayOptions {
    /// Resolve terminal color policy from CLI flags, `NO_COLOR`,
    /// `CLICOLOR_FORCE`, and TTY detection.
    pub fn from_flags(json: bool, quiet: bool, debug: bool, no_color: bool) -> Self {
        let env_no_color = std::env::var("NO_COLOR").is_ok_and(|v| !v.is_empty());
        let env_force = std::env::var("CLICOLOR_FORCE").is_ok_and(|v| !v.is_empty() && v != "0");

        let color = if json || no_color || env_no_color {
            false
        } else if env_force {
            true
        } else {
            std::io::stdout().is_terminal()
        };

        let stderr_color = if no_color || env_no_color {
            false
        } else if env_force {
            true
        } else {
            std::io::stderr().is_terminal()
        };

        Self {
            json,
            quiet,
            debug,
            color,
            stderr_color,
        }
    }
}

/// Resolve the effective `tracing` filter string, returning `None` when
/// tracing should stay uninstalled (quiet default mode).
pub fn resolve_log_filter(log_level: Option<StartLogLevel>, debug: bool) -> Option<String> {
    if let Ok(val) = std::env::var("HIRN_LOG")
        && !val.trim().is_empty()
    {
        return Some(val);
    }
    if let Ok(val) = std::env::var("RUST_LOG")
        && !val.trim().is_empty()
    {
        return Some(val);
    }
    if let Some(level) = log_level {
        return Some(level.filter_directive().to_string());
    }
    if debug {
        return Some(StartLogLevel::Debug.filter_directive().to_string());
    }
    None
}

/// Describe the active debug filter for the startup banner.
pub fn describe_log_filter(log_level: Option<StartLogLevel>, debug: bool) -> Option<String> {
    if let Ok(val) = std::env::var("HIRN_LOG")
        && !val.trim().is_empty()
    {
        return Some(format!("HIRN_LOG={val}"));
    }
    if let Ok(val) = std::env::var("RUST_LOG")
        && !val.trim().is_empty()
    {
        return Some(format!("RUST_LOG={val}"));
    }
    if let Some(level) = log_level {
        return Some(level.as_str().to_string());
    }
    if debug {
        return Some("debug".to_string());
    }
    None
}

/// Initialize stderr `tracing` only when `--debug`, `--log-level`, `HIRN_LOG`,
/// or `RUST_LOG` is explicitly requested.
pub fn init_tracing(log_level: Option<StartLogLevel>, debug: bool, stderr_color: bool) {
    let Some(filter_spec) = resolve_log_filter(log_level, debug) else {
        return;
    };
    let filter = tracing_subscriber::EnvFilter::try_new(&filter_spec)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(StartLogLevel::Debug.filter_directive()));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .with_ansi(stderr_color)
        .with_target(true)
        .compact()
        .try_init();
}

/// Initialize a `tracing` subscriber that captures single-line log events and
/// forwards them to the interactive TUI over `tx`.
///
/// Filter precedence: `HIRN_LOG` -> `RUST_LOG` -> explicit `log_level` ->
/// default `"hirn_sync=debug,hirn_agent=debug,warn"`.
pub fn init_tui_tracing(
    log_level: Option<StartLogLevel>,
    tx: tokio::sync::mpsc::UnboundedSender<String>,
) {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let filter_spec = resolve_log_filter(log_level, true)
        .expect("resolve_log_filter(_, true) always returns a filter");
    let filter = tracing_subscriber::EnvFilter::try_new(&filter_spec).unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(StartLogLevel::Debug.filter_directive())
    });
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(TuiLogLayer { tx })
        .try_init();
}

struct TuiLogLayer {
    tx: tokio::sync::mpsc::UnboundedSender<String>,
}

struct TuiFieldVisitor {
    message: Option<String>,
    fields: Vec<String>,
}

impl TuiFieldVisitor {
    fn new() -> Self {
        Self {
            message: None,
            fields: Vec::new(),
        }
    }

    fn push_value(&mut self, field: &tracing::field::Field, value: String) {
        let clean = value.replace(['\r', '\n'], " ");
        if field.name() == "message" {
            self.message = Some(clean);
        } else {
            self.fields.push(format!("{}={clean}", field.name()));
        }
    }
}

impl tracing::field::Visit for TuiFieldVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.push_value(field, value.to_string());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.push_value(field, format!("{value:?}"));
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for TuiLogLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = TuiFieldVisitor::new();
        event.record(&mut visitor);

        let ts = Local::now().format("%H:%M:%S%.3f");
        let lvl = match *event.metadata().level() {
            tracing::Level::ERROR => "ERR",
            tracing::Level::WARN => "WRN",
            tracing::Level::INFO => "INF",
            tracing::Level::DEBUG => "DBG",
            tracing::Level::TRACE => "TRC",
        };
        let target = event.metadata().target();
        let mut line = format!("{ts}  {lvl} {target}:");
        if let Some(msg) = visitor.message {
            line.push(' ');
            line.push_str(&msg);
        }
        if !visitor.fields.is_empty() {
            line.push(' ');
            line.push_str(&visitor.fields.join(" "));
        }
        let _ = self.tx.send(line);
    }
}

/// Write a single line to stdout and flush, ignoring `BrokenPipe` so piped
/// callers that stop reading never crash the host process.
pub fn write_stdout_line(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// Project line rendered in the startup banner.
#[derive(Debug, Clone)]
pub struct ProjectBannerInfo {
    pub slug: String,
    pub root: String,
    pub endpoint: String,
    pub note_count: usize,
    pub schema_count: usize,
}

/// Peer entry rendered in the Device Roster section of the startup banner.
#[derive(Debug, Clone)]
pub struct PeerBannerInfo {
    pub device_id: DeviceId,
    pub label: String,
    pub role: DeviceRole,
    pub connected: bool,
}

/// Aggregated state displayed when `hirn start` finishes booting.
#[derive(Debug, Clone)]
pub struct StartupSummary {
    pub version: String,
    pub device_label: String,
    pub device_id: DeviceId,
    pub mdns_enabled: bool,
    pub addrs: Vec<String>,
    pub watcher_enabled: bool,
    pub watch_debounce: Duration,
    pub log_mode: Option<String>,
    pub projects: Vec<ProjectBannerInfo>,
    pub peers: Vec<PeerBannerInfo>,
    pub revoked_count: usize,
}

#[derive(Clone, Copy)]
struct Style {
    enabled: bool,
}

impl Style {
    fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    fn paint(self, code: &str, text: &str) -> String {
        if self.enabled {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn bold(self, text: &str) -> String {
        self.paint("1", text)
    }

    fn dim(self, text: &str) -> String {
        self.paint("2", text)
    }

    fn green(self, text: &str) -> String {
        self.paint("32", text)
    }

    fn yellow(self, text: &str) -> String {
        self.paint("33", text)
    }

    fn red(self, text: &str) -> String {
        self.paint("31", text)
    }

    fn cyan(self, text: &str) -> String {
        self.paint("36", text)
    }

    fn magenta(self, text: &str) -> String {
        self.paint("35", text)
    }

    fn blue(self, text: &str) -> String {
        self.paint("34", text)
    }
}

pub(crate) fn compact_device_id(id: &DeviceId) -> String {
    let hex = id.to_hex();
    format!("{}…{}", &hex[..8], &hex[hex.len() - 4..])
}

fn format_peer(device_id: &DeviceId, label: Option<&str>) -> String {
    let short = device_id.short_hex();
    match label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => format!("{name} ({short})"),
        None => short,
    }
}

fn format_role(role: DeviceRole) -> &'static str {
    match role {
        DeviceRole::DesktopCli => "desktop/cli",
        DeviceRole::Mobile => "mobile",
    }
}

fn plural<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

/// Format byte sizes cleanly (`42 B`, `1.8 KB`, `2.4 MB`).
pub fn format_bytes(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{:.1} MB", bytes as f64 / MB)
    }
}

fn format_path_list(paths: &[String], debug: bool) -> String {
    if paths.is_empty() {
        return String::new();
    }
    if debug || paths.len() <= NORMAL_PATH_LIMIT {
        paths.join(", ")
    } else {
        let head = paths[..NORMAL_PATH_LIMIT].join(", ");
        let remaining = paths.len() - NORMAL_PATH_LIMIT;
        format!("{head} (+{remaining} more)")
    }
}

fn format_timestamp(debug: bool) -> String {
    let fmt = if debug { "%H:%M:%S%.3f" } else { "%H:%M:%S" };
    Local::now().format(fmt).to_string()
}

fn format_expiry_local(unix_ms: u64) -> String {
    let secs = (unix_ms / 1000) as i64;
    let nanos = ((unix_ms % 1000) * 1_000_000) as u32;
    match DateTime::from_timestamp(secs, nanos) {
        Some(utc) => utc.with_timezone(&Local).format("%H:%M:%S").to_string(),
        None => unix_ms.to_string(),
    }
}

/// Render the startup dashboard banner for `hirn start`.
pub fn render_startup_banner(summary: &StartupSummary, opts: &DisplayOptions) -> String {
    let st = Style::new(opts.color);
    let mut lines = Vec::new();

    let title = format!("hirn host v{}", summary.version);
    let status = "● online";
    let inner_width = 58usize;
    let gap = inner_width
        .saturating_sub(title.chars().count() + status.chars().count() + 2);
    let border_top = format!("╭{}╮", "─".repeat(inner_width));
    let border_bot = format!("╰{}╯", "─".repeat(inner_width));
    let header_row = format!(
        "│ {}{}{} │",
        st.bold(&title),
        " ".repeat(gap),
        st.green(status)
    );
    lines.push(st.cyan(&border_top));
    lines.push(format!(
        "{}{}{}",
        st.cyan("│"),
        &header_row["│".len()..header_row.len() - "│".len()],
        st.cyan("│")
    ));
    lines.push(st.cyan(&border_bot));

    let device_line = if opts.debug {
        format!(
            "{} ({})",
            st.bold(&summary.device_label),
            st.dim(&summary.device_id.to_hex())
        )
    } else {
        format!(
            "{} ({})",
            st.bold(&summary.device_label),
            st.dim(&compact_device_id(&summary.device_id))
        )
    };
    lines.push(format!("  {}   {device_line}", st.dim("Device ")));

    let mdns_label = if summary.mdns_enabled {
        st.green("mDNS active")
    } else {
        st.dim("mDNS off")
    };
    let addr_text = if summary.addrs.is_empty() {
        "unbound".to_string()
    } else {
        summary.addrs.join(", ")
    };
    lines.push(format!(
        "  {}  LAN-only (iroh QUIC) · {mdns_label} · {}",
        st.dim("Network"),
        st.dim(&addr_text)
    ));

    let watcher_text = if summary.watcher_enabled {
        format!(
            "{} ({}ms debounce)",
            st.green("active"),
            summary.watch_debounce.as_millis()
        )
    } else {
        st.yellow("disabled (--no-watch)")
    };
    lines.push(format!("  {}  {watcher_text}", st.dim("Watcher")));

    let debug_text = match &summary.log_mode {
        Some(mode) => st.cyan(&format!("on ({mode}, tracing -> stderr)")),
        None => st.dim("off (pass --debug for detailed sync & protocol logs)"),
    };
    lines.push(format!("  {}    {debug_text}", st.dim("Debug")));

    lines.push(String::new());
    lines.push(format!("  {}", st.bold("Projects")));
    for proj in &summary.projects {
        let counts = format!(
            "({} {}, {} {})",
            proj.note_count,
            plural(proj.note_count, "note", "notes"),
            proj.schema_count,
            plural(proj.schema_count, "schema", "schemas")
        );
        lines.push(format!(
            "    {}  {}  {}  {}",
            st.cyan("•"),
            st.bold(&proj.slug),
            proj.root,
            st.dim(&counts)
        ));
        lines.push(format!(
            "       {} {}",
            st.dim("IPC"),
            st.dim(&proj.endpoint)
        ));
    }

    lines.push(String::new());
    lines.push(format!("  {}", st.bold("Device Roster")));
    if summary.peers.is_empty() {
        lines.push(format!(
            "    {}",
            st.dim("No paired Devices yet. Run `hirn sync pair` in another terminal to generate a Pairing Ticket.")
        ));
    } else {
        for peer in &summary.peers {
            let state = if peer.connected {
                st.green("● connected")
            } else {
                st.dim("○ waiting on LAN")
            };
            lines.push(format!(
                "    {}  {} {}  {}",
                st.dim("·"),
                peer.label,
                st.dim(&format!("({}, {})", peer.device_id.short_hex(), format_role(peer.role))),
                state
            ));
        }
    }
    if summary.revoked_count > 0 {
        lines.push(format!(
            "    {}",
            st.yellow(&format!(
                "{} revoked {} in Device Roster",
                summary.revoked_count,
                plural(summary.revoked_count, "Device", "Devices")
            ))
        ));
    }

    lines.push(String::new());
    lines.push(format!(
        "  {}",
        st.dim("Waiting for changes and device connections… (Ctrl+C to stop)")
    ));
    lines.push(st.dim(&"─".repeat(60)));
    lines.join("\n")
}

/// Render a human-readable line for a [`SyncEvent`].
///
/// Returns `None` for noisy events suppressed in normal mode (such as
/// `PeerDiscovered` when `--debug` is not enabled).
pub fn format_sync_event(
    slug: &str,
    event: &SyncEvent,
    peer_label: Option<&str>,
    online_count: usize,
    opts: &DisplayOptions,
) -> Option<String> {
    let st = Style::new(opts.color);
    let ts = st.dim(&format_timestamp(opts.debug));
    let slug_tag = st.dim(&format!("[{slug}]"));

    let (icon, tag, body) = match event {
        SyncEvent::PeerConnected { device_id } => (
            st.green("●"),
            st.green("peer   "),
            format!(
                "{} connected · {} online",
                format_peer(device_id, peer_label),
                online_count
            ),
        ),
        SyncEvent::PeerDisconnected { device_id, reason } => (
            st.yellow("○"),
            st.yellow("peer   "),
            format!(
                "{} disconnected ({reason}) · {} online",
                format_peer(device_id, peer_label),
                online_count
            ),
        ),
        SyncEvent::PairingCompleted {
            device_id,
            label,
            role,
        } => (
            st.green("✓"),
            st.green("pair   "),
            format!(
                "paired with {} ({}, {}) — added to Device Roster",
                label,
                device_id.short_hex(),
                format_role(*role)
            ),
        ),
        SyncEvent::PairingTicketOpened {
            expires_at_unix_ms,
            addrs,
        } => {
            let expiry = format_expiry_local(*expires_at_unix_ms);
            let detail = if opts.debug && !addrs.is_empty() {
                format!("Pairing Ticket opened (expires {expiry}, addrs={})", addrs.join(", "))
            } else {
                format!("Pairing Ticket opened (expires {expiry})")
            };
            (st.magenta("◆"), st.magenta("pair   "), detail)
        }
        SyncEvent::PairingTicketClosed { reason } => (
            st.dim("◇"),
            st.dim("pair   "),
            format!("Pairing Ticket closed ({reason})"),
        ),
        SyncEvent::ProjectSynced {
            device_id,
            slug: ev_slug,
            updated_docs,
            deleted_docs,
            updated_paths,
            renamed_paths,
            deleted_paths,
            updated_schemas,
            deleted_schemas,
        } => {
            let rename_targets: BTreeSet<&str> =
                renamed_paths.iter().map(|(_, to)| to.as_str()).collect();
            let dedup_updated: Vec<String> = updated_paths
                .iter()
                .filter(|p| !rename_targets.contains(p.as_str()))
                .cloned()
                .collect();

            let mut parts = Vec::new();
            if !dedup_updated.is_empty() {
                parts.push(format_path_list(&dedup_updated, opts.debug));
            }
            if !renamed_paths.is_empty() {
                let renames: Vec<String> = renamed_paths
                    .iter()
                    .map(|(from, to)| format!("{from} -> {to}"))
                    .collect();
                parts.push(format!("renamed {}", format_path_list(&renames, opts.debug)));
            }
            if !updated_schemas.is_empty() {
                parts.push(format!(
                    "schema {}",
                    format_path_list(updated_schemas, opts.debug)
                ));
            }
            if !deleted_paths.is_empty() {
                parts.push(format!(
                    "deleted {}",
                    format_path_list(deleted_paths, opts.debug)
                ));
            }
            if !deleted_schemas.is_empty() {
                parts.push(format!(
                    "deleted schema {}",
                    format_path_list(deleted_schemas, opts.debug)
                ));
            }
            let detail = if parts.is_empty() {
                format!(
                    "{ev_slug}: {updated_docs} updated, {deleted_docs} deleted"
                )
            } else {
                parts.join(" · ")
            };
            (
                st.cyan("↓"),
                st.cyan("sync   "),
                format!("from {} · {detail}", format_peer(device_id, peer_label)),
            )
        }
        SyncEvent::ProjectPushed {
            device_id,
            slug: _,
            doc_paths,
            schema_paths,
            manifest_bytes,
            total_bytes,
        } => {
            let mut parts = Vec::new();
            if !doc_paths.is_empty() {
                parts.push(format_path_list(doc_paths, opts.debug));
            }
            if !schema_paths.is_empty() {
                parts.push(format!("schema {}", format_path_list(schema_paths, opts.debug)));
            }
            let detail = if parts.is_empty() {
                let size = if *manifest_bytes > 0 {
                    format_bytes(*manifest_bytes)
                } else {
                    format_bytes(*total_bytes)
                };
                format!("manifest update ({size})")
            } else {
                format!("{} ({})", parts.join(" · "), format_bytes(*total_bytes))
            };
            (
                st.blue("↑"),
                st.blue("sync   "),
                format!("to {} · {detail}", format_peer(device_id, peer_label)),
            )
        }
        SyncEvent::ConflictDetected {
            slug: _,
            canonical,
            conflict,
        } => (
            st.yellow("⚠"),
            st.yellow("conflic"),
            format!("Conflict Copy created: {canonical} ↔ {conflict}"),
        ),
        SyncEvent::PeerRevoked { device_id, reason } => {
            let suffix = reason
                .as_deref()
                .filter(|r| !r.is_empty())
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            (
                st.red("✕"),
                st.red("revoke "),
                format!(
                    "Revocation recorded for {}{suffix}",
                    format_peer(device_id, peer_label)
                ),
            )
        }
        SyncEvent::RosterUpdated {
            active_peers,
            revoked_peers,
        } => (
            st.cyan("◈"),
            st.cyan("roster "),
            format!(
                "Device Roster updated · {} paired, {} revoked",
                active_peers.len(),
                revoked_peers.len()
            ),
        ),
        SyncEvent::RemoteProjectAvailable {
            device_id,
            slug: remote_slug,
        } => (
            st.cyan("✦"),
            st.cyan("project"),
            format!(
                "{} also hosts Project Slug '{remote_slug}'",
                format_peer(device_id, peer_label)
            ),
        ),
        SyncEvent::PeerDiscovered {
            device_id,
            addrs,
            trusted,
        } => {
            if !opts.debug {
                return None;
            }
            let trust = if *trusted { "paired" } else { "unpaired" };
            let addr_str = if addrs.is_empty() {
                "no addrs".to_string()
            } else {
                addrs.join(", ")
            };
            (
                st.dim("◌"),
                st.dim("mdns   "),
                format!(
                    "discovered {} [{trust}] at {addr_str}",
                    format_peer(device_id, peer_label)
                ),
            )
        }
    };

    Some(format!("{ts} {icon} {tag} {slug_tag} {body}"))
}

/// Render a human-readable line for a local/external [`DataEvent`].
///
/// `EventOrigin::RemoteSync` is skipped here because `SyncEvent::ProjectSynced`
/// and `SyncEvent::ConflictDetected` already report remote updates with peer
/// attribution.
pub fn format_data_event(slug: &str, event: &DataEvent, opts: &DisplayOptions) -> Option<String> {
    let st = Style::new(opts.color);
    let ts = st.dim(&format_timestamp(opts.debug));
    let slug_tag = st.dim(&format!("[{slug}]"));

    let (origin, summary) = match event {
        DataEvent::DocUpdated {
            path,
            doc_id,
            origin,
        } if *origin != EventOrigin::RemoteSync => {
            let extra = if opts.debug {
                format!(" (id={})", doc_id.as_str())
            } else {
                String::new()
            };
            (*origin, format!("updated {path}{extra}"))
        }
        DataEvent::DocRenamed {
            from,
            to,
            doc_id,
            origin,
        } if *origin != EventOrigin::RemoteSync => {
            let extra = if opts.debug {
                format!(" (id={})", doc_id.as_str())
            } else {
                String::new()
            };
            (*origin, format!("renamed {from} -> {to}{extra}"))
        }
        DataEvent::DocDeleted {
            path,
            doc_id,
            origin,
        } if *origin != EventOrigin::RemoteSync => {
            let extra = if opts.debug {
                format!(" (id={})", doc_id.as_str())
            } else {
                String::new()
            };
            (*origin, format!("deleted {path}{extra}"))
        }
        DataEvent::FileWritten {
            path,
            blake3,
            origin,
        } if *origin != EventOrigin::RemoteSync => {
            let extra = if opts.debug {
                let short = &blake3[..blake3.len().min(12)];
                format!(" (blake3={short})")
            } else {
                String::new()
            };
            (*origin, format!("wrote {path}{extra}"))
        }
        DataEvent::SchemaReloaded { origin } if *origin != EventOrigin::RemoteSync => {
            (*origin, "reloaded schema.toml".to_string())
        }
        _ => return None,
    };

    let (icon, tag) = match origin {
        EventOrigin::ExternalDisk => (st.dim("✎"), st.dim("disk   ")),
        EventOrigin::Local => (st.dim("⌘"), st.dim("cli/ipc")),
        EventOrigin::RemoteSync => return None,
    };

    Some(format!("{ts} {icon} {tag} {slug_tag} {summary}"))
}

/// Format a warning when a broadcast event subscriber lagged behind.
pub fn format_lag_warning(slug: &str, channel: &str, skipped: u64, opts: &DisplayOptions) -> String {
    let st = Style::new(opts.color);
    let ts = st.dim(&format_timestamp(opts.debug));
    let slug_tag = st.dim(&format!("[{slug}]"));
    format!(
        "{ts} {} {} {slug_tag} dropped {skipped} {channel} {} (consumer lagged)",
        st.yellow("⚠"),
        st.yellow("warn   "),
        plural(skipped as usize, "event", "events")
    )
}

/// Serialize a [`SyncEvent`] as an NDJSON line payload for `--json` mode.
pub fn sync_event_to_json(
    slug: &str,
    event: &SyncEvent,
    peer_label: Option<&str>,
    online_count: usize,
) -> Value {
    json!({
        "event": "sync",
        "timestamp": Local::now().to_rfc3339(),
        "project_slug": slug,
        "peer_label": peer_label,
        "online_peers": online_count,
        "data": event,
    })
}

/// Serialize a local/external [`DataEvent`] as an NDJSON payload for `--json` mode.
pub fn data_event_to_json(slug: &str, event: &DataEvent) -> Option<Value> {
    let origin = match event {
        DataEvent::DocUpdated { origin, .. }
        | DataEvent::DocRenamed { origin, .. }
        | DataEvent::DocDeleted { origin, .. }
        | DataEvent::FileWritten { origin, .. }
        | DataEvent::SchemaReloaded { origin } => *origin,
        DataEvent::ConflictCreated { .. } => return None,
    };
    if origin == EventOrigin::RemoteSync {
        return None;
    }
    Some(json!({
        "event": "data",
        "timestamp": Local::now().to_rfc3339(),
        "project_slug": slug,
        "data": event,
    }))
}

/// Render shutdown-initiated line for human output.
pub fn render_shutdown_start(opts: &DisplayOptions) -> String {
    let st = Style::new(opts.color);
    format!(
        "{} {} {}",
        st.dim(&format_timestamp(opts.debug)),
        st.dim("■"),
        st.dim("Stopping Host Runtime…")
    )
}

/// Render shutdown-complete line for human output.
pub fn render_shutdown_complete(opts: &DisplayOptions) -> String {
    let st = Style::new(opts.color);
    format!(
        "{} {} {}",
        st.dim(&format_timestamp(opts.debug)),
        st.green("✓"),
        st.dim("Stopped cleanly.")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use hirn_data::{DocId, DocPath};
    use hirn_sync::DeviceKeypair;

    fn plain_opts(debug: bool) -> DisplayOptions {
        DisplayOptions {
            json: false,
            quiet: false,
            debug,
            color: false,
            stderr_color: false,
        }
    }

    #[test]
    fn startup_banner_renders_empty_and_populated_roster_without_ansi() {
        let id_a = DeviceKeypair::generate().device_id();
        let id_b = DeviceKeypair::generate().device_id();
        let empty = StartupSummary {
            version: "0.1.0".into(),
            device_label: "laptop".into(),
            device_id: id_a,
            mdns_enabled: true,
            addrs: vec!["192.168.1.10:4242".into()],
            watcher_enabled: true,
            watch_debounce: Duration::from_millis(150),
            log_mode: None,
            projects: vec![ProjectBannerInfo {
                slug: "demo".into(),
                root: "C:/vault".into(),
                endpoint: r"\\.\pipe\hirn-v1-abc".into(),
                note_count: 1,
                schema_count: 2,
            }],
            peers: Vec::new(),
            revoked_count: 0,
        };
        let rendered_empty = render_startup_banner(&empty, &plain_opts(false));
        assert!(!rendered_empty.contains('\x1b'));
        assert!(rendered_empty.contains("hirn host v0.1.0"));
        assert!(rendered_empty.contains("laptop"));
        assert!(rendered_empty.contains("demo"));
        assert!(rendered_empty.contains("(1 note, 2 schemas)"));
        assert!(rendered_empty.contains("hirn sync pair"));
        assert!(rendered_empty.contains("Pairing Ticket"));

        let mut populated = empty;
        populated.log_mode = Some("debug".into());
        populated.peers = vec![PeerBannerInfo {
            device_id: id_b,
            label: "desktop".into(),
            role: DeviceRole::DesktopCli,
            connected: true,
        }];
        populated.revoked_count = 1;
        let rendered_pop = render_startup_banner(&populated, &plain_opts(true));
        assert!(!rendered_pop.contains('\x1b'));
        assert!(rendered_pop.contains(&id_a.to_hex()));
        assert!(rendered_pop.contains("desktop"));
        assert!(rendered_pop.contains("● connected"));
        assert!(rendered_pop.contains("1 revoked Device in Device Roster"));
        assert!(rendered_pop.contains("on (debug, tracing -> stderr)"));
    }

    #[test]
    fn format_sync_events_cover_all_variants_and_dedup_renames() {
        let id = DeviceKeypair::generate().device_id();
        let normal = plain_opts(false);
        let debug = plain_opts(true);

        let conn = format_sync_event(
            "demo",
            &SyncEvent::PeerConnected { device_id: id },
            Some("phone"),
            2,
            &normal,
        )
        .unwrap();
        assert!(conn.contains("phone"));
        assert!(conn.contains("connected"));
        assert!(conn.contains("2 online"));

        let disc = format_sync_event(
            "demo",
            &SyncEvent::PeerDisconnected {
                device_id: id,
                reason: "timeout".into(),
            },
            Some("phone"),
            1,
            &normal,
        )
        .unwrap();
        assert!(disc.contains("disconnected (timeout)"));

        let paired = format_sync_event(
            "demo",
            &SyncEvent::PairingCompleted {
                device_id: id,
                label: "phone".into(),
                role: DeviceRole::Mobile,
            },
            Some("phone"),
            1,
            &normal,
        )
        .unwrap();
        assert!(paired.contains("paired with phone"));
        assert!(paired.contains("mobile"));

        let opened = format_sync_event(
            "demo",
            &SyncEvent::PairingTicketOpened {
                expires_at_unix_ms: 1_700_000_000_000,
                addrs: vec!["127.0.0.1:1234".into()],
            },
            None,
            0,
            &debug,
        )
        .unwrap();
        assert!(opened.contains("Pairing Ticket opened"));
        assert!(opened.contains("127.0.0.1:1234"));

        let closed = format_sync_event(
            "demo",
            &SyncEvent::PairingTicketClosed {
                reason: "cancelled".into(),
            },
            None,
            0,
            &normal,
        )
        .unwrap();
        assert!(closed.contains("Pairing Ticket closed (cancelled)"));

        // Rename destination must be deduplicated from updated_paths, and >4 paths truncated in normal mode.
        let synced = SyncEvent::ProjectSynced {
            device_id: id,
            slug: "demo".into(),
            updated_docs: 6,
            deleted_docs: 1,
            updated_paths: vec![
                "notes/1.md".into(),
                "notes/2.md".into(),
                "notes/3.md".into(),
                "notes/4.md".into(),
                "notes/5.md".into(),
                "notes/new-name.md".into(),
            ],
            renamed_paths: vec![("notes/old.md".into(), "notes/new-name.md".into())],
            deleted_paths: vec!["notes/gone.md".into()],
            updated_schemas: vec!["notes/schema.toml".into()],
            deleted_schemas: vec!["old/schema.toml".into()],
        };
        let synced_normal =
            format_sync_event("demo", &synced, Some("mac"), 1, &normal).unwrap();
        assert!(synced_normal.contains("(+1 more)"));
        assert!(synced_normal.contains("renamed notes/old.md -> notes/new-name.md"));
        assert_eq!(synced_normal.matches("notes/new-name.md").count(), 1);
        assert!(synced_normal.contains("schema notes/schema.toml"));
        assert!(synced_normal.contains("deleted notes/gone.md"));
        assert!(synced_normal.contains("deleted schema old/schema.toml"));

        let synced_debug =
            format_sync_event("demo", &synced, Some("mac"), 1, &debug).unwrap();
        assert!(synced_debug.contains("notes/5.md"));
        assert!(!synced_debug.contains("more)"));

        let pushed_manifest = format_sync_event(
            "demo",
            &SyncEvent::ProjectPushed {
                device_id: id,
                slug: "demo".into(),
                doc_paths: Vec::new(),
                schema_paths: Vec::new(),
                manifest_bytes: 1536,
                total_bytes: 1536,
            },
            Some("mac"),
            1,
            &normal,
        )
        .unwrap();
        assert!(pushed_manifest.contains("manifest update (1.5 KB)"));

        let pushed_doc = format_sync_event(
            "demo",
            &SyncEvent::ProjectPushed {
                device_id: id,
                slug: "demo".into(),
                doc_paths: vec!["notes/a.md".into()],
                schema_paths: Vec::new(),
                manifest_bytes: 0,
                total_bytes: 42,
            },
            Some("mac"),
            1,
            &normal,
        )
        .unwrap();
        assert!(pushed_doc.contains("to mac"));
        assert!(pushed_doc.contains("notes/a.md (42 B)"));

        let conflict = format_sync_event(
            "demo",
            &SyncEvent::ConflictDetected {
                slug: "demo".into(),
                canonical: "notes/a.md".into(),
                conflict: "notes/a (conflict 12345678).md".into(),
            },
            None,
            1,
            &normal,
        )
        .unwrap();
        assert!(conflict.contains("Conflict Copy created"));

        let revoked = format_sync_event(
            "demo",
            &SyncEvent::PeerRevoked {
                device_id: id,
                reason: Some("lost".into()),
            },
            Some("tablet"),
            0,
            &normal,
        )
        .unwrap();
        assert!(revoked.contains("Revocation recorded for tablet"));
        assert!(revoked.contains("(lost)"));

        let roster = format_sync_event(
            "demo",
            &SyncEvent::RosterUpdated {
                active_peers: vec![id],
                revoked_peers: Vec::new(),
            },
            None,
            1,
            &normal,
        )
        .unwrap();
        assert!(roster.contains("1 paired, 0 revoked"));

        let avail = format_sync_event(
            "demo",
            &SyncEvent::RemoteProjectAvailable {
                device_id: id,
                slug: "work".into(),
            },
            Some("mac"),
            1,
            &normal,
        )
        .unwrap();
        assert!(avail.contains("Project Slug 'work'"));

        let disc_ev = SyncEvent::PeerDiscovered {
            device_id: id,
            addrs: vec!["10.0.0.5:9000".into()],
            trusted: true,
        };
        assert!(format_sync_event("demo", &disc_ev, Some("mac"), 0, &normal).is_none());
        let disc_dbg = format_sync_event("demo", &disc_ev, Some("mac"), 0, &debug).unwrap();
        assert!(disc_dbg.contains("discovered mac"));
        assert!(disc_dbg.contains("10.0.0.5:9000"));
        assert!(!disc_dbg.contains('\x1b'));
    }

    #[test]
    fn format_data_events_skip_remote_sync_and_respect_debug() {
        let normal = plain_opts(false);
        let debug = plain_opts(true);
        let remote = DataEvent::DocUpdated {
            path: DocPath::new("notes/a.md"),
            doc_id: DocId::new("doc123"),
            origin: EventOrigin::RemoteSync,
        };
        assert!(format_data_event("demo", &remote, &normal).is_none());
        assert!(data_event_to_json("demo", &remote).is_none());

        let disk = DataEvent::DocUpdated {
            path: DocPath::new("notes/a.md"),
            doc_id: DocId::new("doc123"),
            origin: EventOrigin::ExternalDisk,
        };
        let disk_line = format_data_event("demo", &disk, &normal).unwrap();
        assert!(disk_line.contains("disk"));
        assert!(disk_line.contains("updated notes/a.md"));
        assert!(!disk_line.contains("doc123"));

        let disk_dbg = format_data_event("demo", &disk, &debug).unwrap();
        assert!(disk_dbg.contains("id=doc123"));

        let local = DataEvent::DocRenamed {
            from: DocPath::new("notes/a.md"),
            to: DocPath::new("notes/b.md"),
            doc_id: DocId::new("doc456"),
            origin: EventOrigin::Local,
        };
        let local_line = format_data_event("demo", &local, &normal).unwrap();
        assert!(local_line.contains("cli/ipc"));
        assert!(local_line.contains("renamed notes/a.md -> notes/b.md"));
        assert!(data_event_to_json("demo", &local).is_some());

        let schema = DataEvent::SchemaReloaded {
            origin: EventOrigin::ExternalDisk,
        };
        assert!(format_data_event("demo", &schema, &normal).unwrap().contains("schema.toml"));
    }

    #[test]
    fn format_bytes_scales_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.0 MB");
    }
}
