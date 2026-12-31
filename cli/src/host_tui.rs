//! Lightweight, box-free interactive terminal UI for `hirn start`.
//!
//! Uses only `crossterm` and `qrcode` — no `ratatui`, no rounded boxes, no
//! external clipboard or base64 crates.

use crate::host_display::{self, DisplayOptions, PeerBannerInfo, StartupSummary};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode,
};
use crossterm::{cursor, execute, queue};
use hirn_data::{AssetKind, DataEvent, EventOrigin};
use hirn_sync::{DeviceId, HostRuntime, SyncEvent, now_unix_ms};
use qrcode::{Color, EcLevel, QrCode};
use serde_json::json;
use std::collections::{BTreeSet, VecDeque};
use std::io::{self, Stdout, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};

const ACTIVITY_CAP: usize = 200;
const NORMAL_MAX_ACTIVITY_ROWS: usize = 8;
const FLASH_TTL: Duration = Duration::from_secs(4);
const COPIED_TTL: Duration = Duration::from_secs(3);

static TERMINAL_RAW_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_ONCE: Once = Once::new();

fn restore_terminal_best_effort() {
    let _ = disable_raw_mode();
    let mut out = io::stdout();
    let _ = execute!(
        out,
        event::DisableBracketedPaste,
        cursor::Show,
        LeaveAlternateScreen
    );
    let _ = out.flush();
}

/// RAII guard that enters alternate screen / raw mode and restores the terminal
/// on normal drop or panic.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self, String> {
        PANIC_HOOK_ONCE.call_once(|| {
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                if TERMINAL_RAW_ACTIVE.swap(false, Ordering::SeqCst) {
                    restore_terminal_best_effort();
                }
                prev(info);
            }));
        });

        enable_raw_mode().map_err(|e| format!("failed to enable raw mode: {e}"))?;
        let mut out = io::stdout();
        if let Err(err) = execute!(
            out,
            EnterAlternateScreen,
            event::EnableBracketedPaste,
            cursor::Hide
        ) {
            restore_terminal_best_effort();
            return Err(format!("failed to enter alternate screen: {err}"));
        }
        TERMINAL_RAW_ACTIVE.store(true, Ordering::SeqCst);
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if TERMINAL_RAW_ACTIVE.swap(false, Ordering::SeqCst) {
            restore_terminal_best_effort();
        }
    }
}

/// Render a QR code using Unicode half-blocks (`▀`, `▄`, `█`, ` `) with a
/// 1-module quiet zone around the matrix.
pub fn render_qr_half_blocks(uri: &str, color: bool) -> Result<Vec<String>, String> {
    let code = QrCode::with_error_correction_level(uri.as_bytes(), EcLevel::L)
        .map_err(|e| format!("QR encoding failed: {e}"))?;
    let w = code.width();
    let padded = w + 2;
    let is_dark = |x: usize, y: usize| -> bool {
        if x == 0 || y == 0 || x > w || y > w {
            false
        } else {
            code[(x - 1, y - 1)] == Color::Dark
        }
    };

    let mut rows = Vec::with_capacity(padded.div_ceil(2));
    let mut y = 0;
    while y < padded {
        let mut row = String::with_capacity(padded + if color { 12 } else { 0 });
        if color {
            row.push_str("\x1b[30;47m");
        }
        for x in 0..padded {
            let top = is_dark(x, y);
            let bottom = y + 1 < padded && is_dark(x, y + 1);
            row.push(match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        if color {
            row.push_str("\x1b[0m");
        }
        rows.push(row);
        y += 2;
    }
    Ok(rows)
}

/// Standard RFC 4648 base64 encoder (zero external dependencies).
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn pipe_to_clipboard_cmd(program: &str, args: &[&str], text: &str) -> bool {
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    let deadline = Instant::now() + Duration::from_millis(300);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(15));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn emit_osc52(text: &str) -> bool {
    let b64 = base64_encode(text.as_bytes());
    let mut out = io::stdout();
    write!(out, "\x1b]52;c;{b64}\x07").is_ok() && out.flush().is_ok()
}

fn copy_via_os_clipboard(text: &str) -> bool {
    #[cfg(target_os = "windows")]
    let ok = pipe_to_clipboard_cmd("clip.exe", &[], text);
    #[cfg(target_os = "macos")]
    let ok = pipe_to_clipboard_cmd("pbcopy", &[], text);
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let ok = pipe_to_clipboard_cmd("wl-copy", &[], text)
        || pipe_to_clipboard_cmd("xclip", &["-selection", "clipboard"], text);
    ok
}

/// A single entry in the TUI activity ring buffer.
#[derive(Debug, Clone)]
pub struct ActivityEntry {
    pub line: String,
    pub is_debug: bool,
}

/// Active view mode for the lower TUI pane.
#[derive(Debug, Clone)]
pub enum TuiMode {
    Normal,
    Pairing {
        uri: String,
        expires_at_unix_ms: u64,
        qr_lines: Vec<String>,
        copied_until: Option<Instant>,
    },
    Joining {
        input: String,
        submitting: bool,
        error: Option<String>,
    },
}

/// Pure, testable state model for the interactive `hirn start` TUI.
#[derive(Debug, Clone)]
pub struct TuiState {
    pub summary: StartupSummary,
    pub mode: TuiMode,
    pub activity: VecDeque<ActivityEntry>,
    pub scroll_offset: usize,
    pub debug_enabled: bool,
    pub color: bool,
    pub flash: Option<(String, bool, Instant)>,
    action_gen: u64,
    pending_pair_gen: Option<u64>,
    pending_join_gen: Option<u64>,
}

impl TuiState {
    pub fn new(summary: StartupSummary, debug_enabled: bool, color: bool) -> Self {
        Self {
            summary,
            mode: TuiMode::Normal,
            activity: VecDeque::with_capacity(ACTIVITY_CAP),
            scroll_offset: 0,
            debug_enabled,
            color,
            flash: None,
            action_gen: 0,
            pending_pair_gen: None,
            pending_join_gen: None,
        }
    }

    fn next_action_gen(&mut self) -> u64 {
        self.action_gen = self.action_gen.wrapping_add(1);
        self.action_gen
    }

    pub fn visible_count(&self) -> usize {
        if self.debug_enabled {
            self.activity.len()
        } else {
            self.activity.iter().filter(|e| !e.is_debug).count()
        }
    }

    pub fn push_activity(&mut self, line: String, is_debug: bool) {
        let was_visible_insert = !is_debug || self.debug_enabled;
        if self.activity.len() >= ACTIVITY_CAP {
            self.activity.pop_front();
        }
        self.activity.push_back(ActivityEntry {
            line: sanitize_single_line(&line),
            is_debug,
        });
        if was_visible_insert && self.scroll_offset > 0 {
            self.scroll_offset = self.scroll_offset.saturating_add(1);
        }
        let max_off = self.visible_count().saturating_sub(1);
        if self.scroll_offset > max_off {
            self.scroll_offset = max_off;
        }
    }

    pub fn toggle_debug(&mut self) {
        self.debug_enabled = !self.debug_enabled;
        self.scroll_offset = 0;
    }

    pub fn scroll_up(&mut self, step: usize, page_rows: usize) {
        let max_scroll = self.visible_count().saturating_sub(page_rows.max(1));
        self.scroll_offset = self.scroll_offset.saturating_add(step).min(max_scroll);
    }

    pub fn scroll_down(&mut self, step: usize) {
        self.scroll_offset = self.scroll_offset.saturating_sub(step);
    }

    pub fn scroll_home(&mut self, page_rows: usize) {
        self.scroll_offset = self.visible_count().saturating_sub(page_rows.max(1));
    }

    pub fn scroll_end(&mut self) {
        self.scroll_offset = 0;
    }

    pub fn set_flash(&mut self, text: impl Into<String>, is_error: bool, ttl: Duration) {
        self.flash = Some((text.into(), is_error, Instant::now() + ttl));
    }

    pub fn prune_expired(&mut self, now: Instant) {
        if self.flash.as_ref().is_some_and(|(_, _, exp)| now >= *exp) {
            self.flash = None;
        }
        if let TuiMode::Pairing { copied_until, .. } = &mut self.mode
            && copied_until.is_some_and(|exp| now >= exp)
        {
            *copied_until = None;
        }
    }

    fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn header_line_count(&self) -> usize {
        // Title + Device + Projects (min 1 row if empty) + Peers
        1 + 1 + self.summary.projects.len().max(1) + 1
    }

    fn activity_body_rows(&self, rows: u16) -> usize {
        let chrome = self.header_line_count() + 1 + 1 + 1; // dividers + footer
        let available = (rows as usize).saturating_sub(chrome);
        let body = available.saturating_sub(1); // "Activity (...)" heading
        if self.debug_enabled {
            body
        } else {
            body.min(NORMAL_MAX_ACTIVITY_ROWS)
        }
    }
}

fn sanitize_single_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\r' | '\n' => out.push(' '),
            '\t' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

/// Clip `s` to at most `max_cols` visible terminal characters while preserving
/// valid CSI ANSI escape sequences (`\x1b[...m`).
fn clip_to_width(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    let mut visible = 0usize;
    let mut saw_ansi = false;

    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            saw_ansi = true;
            out.push(ch);
            out.push(chars.next().unwrap());
            for esc_ch in chars.by_ref() {
                out.push(esc_ch);
                if ('@'..='~').contains(&esc_ch) {
                    break;
                }
            }
            continue;
        }
        if ch == '\r' || ch == '\n' {
            continue;
        }
        if visible >= max_cols {
            break;
        }
        out.push(ch);
        visible += 1;
    }

    if saw_ansi && !out.ends_with("\x1b[0m") {
        out.push_str("\x1b[0m");
    }
    out
}

fn visible_len(s: &str) -> usize {
    let mut chars = s.chars().peekable();
    let mut visible = 0usize;
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for esc_ch in chars.by_ref() {
                if ('@'..='~').contains(&esc_ch) {
                    break;
                }
            }
            continue;
        }
        if ch == '\r' || ch == '\n' {
            continue;
        }
        visible += 1;
    }
    visible
}

fn tail_window(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let tail: String = chars[chars.len() - (max_chars - 1)..].iter().collect();
    format!("…{tail}")
}

fn wrap_text(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    chars
        .chunks(width)
        .map(|c| c.iter().collect::<String>())
        .collect()
}

fn plural<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

/// Render the entire TUI frame as clipped, box-free lines.
pub fn render_frame(
    state: &TuiState,
    cols: u16,
    rows: u16,
    now: Instant,
    now_unix_ms: u64,
) -> Vec<String> {
    let w = cols as usize;
    let h = rows as usize;
    if w == 0 || h == 0 {
        return Vec::new();
    }

    let mut lines: Vec<String> = Vec::with_capacity(h);
    let s = &state.summary;

    // Top pinned status block (box-free).
    let title = format!("hirn host v{}", s.version);
    lines.push(format!(
        "{}  {}",
        state.paint("1;36", &title),
        state.paint("32", "● online")
    ));

    let mdns = if s.mdns_enabled {
        state.paint("32", "mDNS on")
    } else {
        state.paint("2", "mDNS off")
    };
    let addrs = if s.addrs.is_empty() {
        "unbound".to_string()
    } else {
        s.addrs.join(", ")
    };
    lines.push(format!(
        "  {}   {} ({}) · LAN-only · {} · {}",
        state.paint("2", "Device"),
        state.paint("1", &s.device_label),
        state.paint("2", &host_display::compact_device_id(&s.device_id)),
        mdns,
        state.paint("2", &addrs)
    ));

    if s.projects.is_empty() {
        lines.push(format!(
            "  {}  {}",
            state.paint("2", "Project"),
            state.paint("2", "(none)")
        ));
    } else {
        for proj in &s.projects {
            let counts = format!(
                "({} {}, {} {})",
                proj.note_count,
                plural(proj.note_count, "note", "notes"),
                proj.schema_count,
                plural(proj.schema_count, "schema", "schemas")
            );
            lines.push(format!(
                "  {}  {}  {}  {}",
                state.paint("2", "Project"),
                state.paint("1", &proj.slug),
                proj.root,
                state.paint("2", &counts)
            ));
        }
    }

    let peers_body = if s.peers.is_empty() {
        state.paint("2", "No paired Devices yet — press [p] to pair")
    } else {
        s.peers
            .iter()
            .map(|p| {
                let marker = if p.connected {
                    state.paint("32", "●")
                } else {
                    state.paint("2", "○")
                };
                format!(
                    "{marker} {} ({})",
                    p.label,
                    state.paint("2", &p.device_id.short_hex())
                )
            })
            .collect::<Vec<_>>()
            .join("  ")
    };
    lines.push(format!("  {}    {peers_body}", state.paint("2", "Peers")));

    // Top horizontal divider.
    let divider = state.paint("2", &"─".repeat(w));
    lines.push(divider.clone());

    // Reserve bottom divider + footer (2 rows).
    let available = h.saturating_sub(lines.len() + 2);
    let mut body: Vec<String> = Vec::with_capacity(available);

    match &state.mode {
        TuiMode::Normal => {
            let visible: Vec<&ActivityEntry> = state
                .activity
                .iter()
                .filter(|e| state.debug_enabled || !e.is_debug)
                .collect();
            let total = visible.len();
            let body_cap = available.saturating_sub(1);
            let display_cap = if state.debug_enabled {
                body_cap
            } else {
                body_cap.min(NORMAL_MAX_ACTIVITY_ROWS)
            };
            let max_off = total.saturating_sub(display_cap.max(1));
            let offset = state.scroll_offset.min(max_off);

            let heading = if offset == 0 {
                format!("Activity ({total} · live)")
            } else {
                format!("Activity ({total} · scrolled ↑{offset} · End=live)")
            };
            body.push(state.paint("1", &heading));

            let end = total.saturating_sub(offset);
            let start = end.saturating_sub(display_cap);
            for entry in &visible[start..end] {
                body.push(format!("  {}", entry.line));
            }
        }
        TuiMode::Pairing {
            uri,
            expires_at_unix_ms,
            qr_lines,
            ..
        } => {
            let rem_secs = expires_at_unix_ms.saturating_sub(now_unix_ms) / 1000;
            let mins = rem_secs / 60;
            let secs = rem_secs % 60;
            body.push(format!(
                "{} · expires in {:02}:{:02}",
                state.paint("1;35", "Pair a new Device"),
                mins,
                secs
            ));
            let wrapped_uri = wrap_text(uri, w.saturating_sub(4).max(1));
            let qr_visible_w = qr_lines.first().map_or(0, |l| visible_len(l));
            if !qr_lines.is_empty()
                && w >= qr_visible_w + 2
                && available >= qr_lines.len() + wrapped_uri.len() + 3
            {
                let pad = w.saturating_sub(qr_visible_w) / 2;
                let indent = " ".repeat(pad);
                for qr in qr_lines {
                    body.push(format!("{indent}{qr}"));
                }
            } else {
                body.push(state.paint(
                    "2",
                    "  Terminal too small/narrow for QR code — resize or press [c] Copy URI",
                ));
            }
            for chunk in wrapped_uri {
                body.push(format!("  {}", state.paint("36", &chunk)));
            }
        }
        TuiMode::Joining {
            input,
            submitting,
            error,
        } => {
            body.push(state.paint("1;36", "Join a Device"));
            let shown_input = tail_window(input, w.saturating_sub(8));
            body.push(format!("  {} {shown_input}█", state.paint("1", "URI>")));
            if *submitting {
                body.push(format!("  {}", state.paint("33", "Connecting…")));
            } else if let Some(err) = error {
                body.push(format!("  {}", state.paint("31", err)));
            }
        }
    }

    body.truncate(available);
    let pad_count = available.saturating_sub(body.len());
    lines.extend(body);
    lines.extend(std::iter::repeat_n(String::new(), pad_count));

    // Bottom horizontal divider + 1-line footer.
    lines.push(divider);
    let mut footer = match &state.mode {
        TuiMode::Normal => {
            let dbg = if state.debug_enabled { "on" } else { "off" };
            format!(
                "[p] Pair (QR)   [j] Join   [d] Debug: {dbg}   [↑/↓] Scroll   [q] Quit"
            )
        }
        TuiMode::Pairing { .. } => "[c] Copy URI   [Esc] Cancel ticket".to_string(),
        TuiMode::Joining { .. } => "[Enter] Connect   [Esc] Cancel".to_string(),
    };
    if let Some((msg, is_err, exp)) = &state.flash
        && now < *exp
    {
        let styled = if *is_err {
            state.paint("31", msg)
        } else {
            state.paint("32", msg)
        };
        footer.push_str(&format!("   {styled}"));
    } else if let TuiMode::Pairing {
        copied_until: Some(exp),
        ..
    } = &state.mode
        && now < *exp
    {
        footer.push_str(&format!("   {}", state.paint("32", "✓ Copied URI")));
    }
    lines.push(footer);

    lines.truncate(h);
    lines
        .into_iter()
        .map(|l| clip_to_width(&l, w))
        .collect()
}

fn draw_frame(out: &mut Stdout, state: &TuiState, cols: u16, rows: u16) -> io::Result<()> {
    let lines = render_frame(state, cols, rows, Instant::now(), now_unix_ms());
    let mut buf: Vec<u8> = Vec::with_capacity(lines.len() * (cols as usize + 16));
    for (idx, line) in lines.iter().enumerate() {
        let _ = queue!(
            buf,
            cursor::MoveTo(0, idx as u16),
            Clear(ClearType::CurrentLine)
        );
        buf.extend_from_slice(line.as_bytes());
    }
    for idx in lines.len()..(rows as usize) {
        let _ = queue!(
            buf,
            cursor::MoveTo(0, idx as u16),
            Clear(ClearType::CurrentLine)
        );
    }
    out.write_all(&buf)?;
    out.flush()
}

enum RuntimeMsg {
    Sync {
        slug: String,
        peer_label: Option<String>,
        online_count: usize,
        event: SyncEvent,
    },
    SyncLagged {
        slug: String,
        skipped: u64,
    },
    Data {
        idx: usize,
        slug: String,
        event: DataEvent,
    },
    DataLagged {
        slug: String,
        skipped: u64,
    },
}

enum ActionMsg {
    TicketOpened {
        req_gen: u64,
        uri: String,
        expires_at_unix_ms: u64,
    },
    TicketError {
        req_gen: u64,
        error: String,
    },
    JoinOk {
        req_gen: u64,
        label: String,
        connected: bool,
    },
    JoinError {
        req_gen: u64,
        error: String,
    },
    Copied {
        osc_ok: bool,
        os_ok: bool,
    },
    ProjectCounts {
        idx: usize,
        note_count: usize,
        schema_count: usize,
    },
    PeersRefreshed {
        peers: Vec<PeerBannerInfo>,
        revoked_count: usize,
    },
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

fn spawn_project_count_refresh(
    rt: Arc<HostRuntime>,
    idx: usize,
    tx: mpsc::UnboundedSender<ActionMsg>,
) {
    tokio::spawn(async move {
        let backend = rt.backend();
        let (note_count, schema_count) = tokio::task::spawn_blocking(move || {
            let guard = backend.lock().expect("DataBackend lock poisoned");
            match guard.manifest_entries() {
                Ok(entries) => {
                    let notes = entries.docs.iter().filter(|d| !d.deleted).count();
                    let schemas = entries
                        .assets
                        .iter()
                        .filter(|a| a.kind == AssetKind::Schema && !a.deleted)
                        .count();
                    (notes, schemas)
                }
                Err(_) => (0, 0),
            }
        })
        .await
        .unwrap_or((0, 0));
        let _ = tx.send(ActionMsg::ProjectCounts {
            idx,
            note_count,
            schema_count,
        });
    });
}

fn spawn_peer_refresh(runtimes: &[Arc<HostRuntime>], tx: mpsc::UnboundedSender<ActionMsg>) {
    let runtimes = runtimes.to_vec();
    tokio::spawn(async move {
        let Some(first) = runtimes.first() else {
            return;
        };
        let local_id = first.local_device_id();
        let mut connected_set = BTreeSet::new();
        for rt in &runtimes {
            for id in rt.sync_engine().connected_peers().await {
                connected_set.insert(id);
            }
        }
        let (peers, revoked_count) = {
            let roster_arc = first.roster();
            let roster = roster_arc.read().expect("roster lock poisoned");
            let mut peers = Vec::new();
            let mut revoked_count = 0usize;
            for entry in roster.entries() {
                if entry.device_id == local_id || entry.locally_unpaired {
                    continue;
                }
                if entry.revoked {
                    revoked_count += 1;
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
        let _ = tx.send(ActionMsg::PeersRefreshed {
            peers,
            revoked_count,
        });
    });
}

fn spawn_cancel_ticket(rt: Arc<HostRuntime>) {
    tokio::spawn(async move {
        let _ = rt.sync_command("sync.pair", json!({ "cancel": true })).await;
    });
}

fn spawn_input_thread(stop: Arc<AtomicBool>, tx: mpsc::UnboundedSender<Event>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            match event::poll(Duration::from_millis(50)) {
                Ok(true) => {
                    if let Ok(ev) = event::read()
                        && tx.send(ev).is_err()
                    {
                        break;
                    }
                }
                Ok(false) => {}
                Err(_) => break,
            }
        }
    })
}

/// Run the interactive `hirn start` TUI until quit or shutdown signal.
pub async fn run_tui(
    runtimes: Vec<Arc<HostRuntime>>,
    subs: Vec<(
        Arc<HostRuntime>,
        broadcast::Receiver<SyncEvent>,
        broadcast::Receiver<DataEvent>,
    )>,
    initial_summary: StartupSummary,
    opts: DisplayOptions,
    mut debug_rx: mpsc::UnboundedReceiver<String>,
) -> Result<(), String> {
    let guard = TerminalGuard::enter()?;
    let mut stdout = io::stdout();
    let (mut cols, mut rows) = crossterm::terminal::size().unwrap_or((80, 24));

    let mut state = TuiState::new(initial_summary, opts.debug, opts.color);
    let _ = draw_frame(&mut stdout, &state, cols, rows);

    let stop_input = Arc::new(AtomicBool::new(false));
    let (term_tx, mut term_rx) = mpsc::unbounded_channel::<Event>();
    let input_thread = spawn_input_thread(Arc::clone(&stop_input), term_tx);

    let (rt_tx, mut rt_rx) = mpsc::unbounded_channel::<RuntimeMsg>();
    let mut forwarders = Vec::with_capacity(subs.len());
    for (idx, (rt, mut sync_rx, mut data_rx)) in subs.into_iter().enumerate() {
        let tx = rt_tx.clone();
        forwarders.push(tokio::spawn(async move {
            let slug = rt.project_slug().to_string();
            let mut sync_open = true;
            let mut data_open = true;
            while sync_open || data_open {
                tokio::select! {
                    res = sync_rx.recv(), if sync_open => match res {
                        Ok(event) => {
                            let peer_label = sync_event_peer_id(&event)
                                .and_then(|id| rt.peer_display_label(&id));
                            let online_count = rt.sync_engine().connected_peers().await.len();
                            if tx.send(RuntimeMsg::Sync {
                                slug: slug.clone(),
                                peer_label,
                                online_count,
                                event,
                            }).is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            let _ = tx.send(RuntimeMsg::SyncLagged { slug: slug.clone(), skipped });
                        }
                        Err(broadcast::error::RecvError::Closed) => sync_open = false,
                    },
                    res = data_rx.recv(), if data_open => match res {
                        Ok(event) => {
                            if tx.send(RuntimeMsg::Data {
                                idx,
                                slug: slug.clone(),
                                event,
                            }).is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            let _ = tx.send(RuntimeMsg::DataLagged { slug: slug.clone(), skipped });
                        }
                        Err(broadcast::error::RecvError::Closed) => data_open = false,
                    },
                }
            }
        }));
    }
    drop(rt_tx);

    let (action_tx, mut action_rx) = mpsc::unbounded_channel::<ActionMsg>();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut fmt_opts = opts;
    fmt_opts.color = state.color;

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    let mut should_quit = false;
    while !should_quit {
        let mut dirty = false;
        tokio::select! {
            _ = &mut shutdown => {
                should_quit = true;
            }
            _ = tick.tick() => {
                let had_flash = state.flash.is_some();
                let is_pairing = matches!(state.mode, TuiMode::Pairing { .. });
                state.prune_expired(Instant::now());
                if is_pairing || had_flash != state.flash.is_some() {
                    dirty = true;
                }
            }
            Some(ev) = term_rx.recv() => {
                match ev {
                    Event::Resize(c, r) => {
                        cols = c;
                        rows = r;
                        dirty = true;
                    }
                    Event::Paste(text) => {
                        dirty = handle_paste(&text, &mut state);
                    }
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        if handle_key(key, &mut state, &runtimes, &action_tx, rows) {
                            should_quit = true;
                        }
                        dirty = true;
                    }
                    _ => {}
                }
            }
            Some(msg) = rt_rx.recv() => {
                dirty = handle_runtime_msg(msg, &mut state, &runtimes, &action_tx, &fmt_opts);
            }
            Some(line) = debug_rx.recv() => {
                let was_visible = state.debug_enabled;
                state.push_activity(line, true);
                if was_visible {
                    dirty = true;
                }
            }
            Some(action) = action_rx.recv() => {
                if handle_action_msg(action, &mut state)
                    && let Some(rt) = runtimes.first().cloned()
                {
                    spawn_cancel_ticket(rt);
                }
                dirty = true;
            }
        }

        if dirty && !should_quit {
            let _ = draw_frame(&mut stdout, &state, cols, rows);
        }
    }

    if matches!(state.mode, TuiMode::Pairing { .. })
        && let Some(rt) = runtimes.first()
    {
        let _ = rt.sync_command("sync.pair", json!({ "cancel": true })).await;
    }

    stop_input.store(true, Ordering::SeqCst);
    for task in forwarders {
        task.abort();
        let _ = task.await;
    }
    let _ = input_thread.join();
    drop(guard);
    Ok(())
}

fn handle_paste(text: &str, state: &mut TuiState) -> bool {
    if let TuiMode::Joining {
        input,
        submitting,
        error,
    } = &mut state.mode
        && !*submitting
    {
        let clean = text.replace(['\r', '\n'], "");
        input.push_str(clean.trim());
        *error = None;
        return true;
    }
    false
}

fn handle_key(
    key: KeyEvent,
    state: &mut TuiState,
    runtimes: &[Arc<HostRuntime>],
    action_tx: &mpsc::UnboundedSender<ActionMsg>,
    rows: u16,
) -> bool {
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
        return true;
    }
    let page = state.activity_body_rows(rows);
    match &mut state.mode {
        TuiMode::Normal if !key.modifiers.contains(KeyModifiers::CONTROL) => match key.code {
            KeyCode::Char('q') | KeyCode::Char('Q') => return true,
            KeyCode::Char('d') | KeyCode::Char('D') => state.toggle_debug(),
            KeyCode::Up | KeyCode::Char('k') => state.scroll_up(1, page),
            KeyCode::Down => state.scroll_down(1),
            KeyCode::PageUp => state.scroll_up(page.max(1), page),
            KeyCode::PageDown => state.scroll_down(page.max(1)),
            KeyCode::Home => state.scroll_home(page),
            KeyCode::End => state.scroll_end(),
            KeyCode::Char('j') | KeyCode::Char('J') => {
                state.pending_pair_gen = None;
                state.mode = TuiMode::Joining {
                    input: String::new(),
                    submitting: false,
                    error: None,
                };
            }
            KeyCode::Char('p') | KeyCode::Char('P') => {
                if state.pending_pair_gen.is_some() {
                    return false;
                }
                if let Some(rt) = runtimes.first().cloned() {
                    let req_gen = state.next_action_gen();
                    state.pending_pair_gen = Some(req_gen);
                    let tx = action_tx.clone();
                    state.set_flash("Opening Pairing Ticket…", false, FLASH_TTL);
                    tokio::spawn(async move {
                        match rt.sync_command("sync.pair", json!({})).await {
                            Ok(val) => {
                                let uri = val["ticket"].as_str().unwrap_or("").to_string();
                                let expires = val["expires_at_unix_ms"].as_u64().unwrap_or(0);
                                if uri.is_empty() {
                                    let _ = tx.send(ActionMsg::TicketError {
                                        req_gen,
                                        error: "empty ticket URI".into(),
                                    });
                                } else {
                                    let _ = tx.send(ActionMsg::TicketOpened {
                                        req_gen,
                                        uri,
                                        expires_at_unix_ms: expires,
                                    });
                                }
                            }
                            Err(err) => {
                                let _ = tx.send(ActionMsg::TicketError {
                                    req_gen,
                                    error: err.to_string(),
                                });
                            }
                        }
                    });
                }
            }
            _ => {}
        },
        TuiMode::Pairing {
            uri, copied_until, ..
        } if !key.modifiers.contains(KeyModifiers::CONTROL) => match key.code {
            KeyCode::Char('c') | KeyCode::Char('C') => {
                let osc_ok = emit_osc52(uri);
                if osc_ok {
                    *copied_until = Some(Instant::now() + COPIED_TTL);
                }
                let uri_owned = uri.clone();
                let tx = action_tx.clone();
                tokio::spawn(async move {
                    let os_ok =
                        tokio::task::spawn_blocking(move || copy_via_os_clipboard(&uri_owned))
                            .await
                            .unwrap_or(false);
                    let _ = tx.send(ActionMsg::Copied { osc_ok, os_ok });
                });
            }
            KeyCode::Esc => {
                state.mode = TuiMode::Normal;
                if let Some(rt) = runtimes.first().cloned() {
                    spawn_cancel_ticket(rt);
                }
            }
            _ => {}
        },
        TuiMode::Normal | TuiMode::Pairing { .. } => {}
        TuiMode::Joining {
            input,
            submitting,
            error,
        } => match key.code {
            KeyCode::Esc => {
                state.pending_join_gen = None;
                state.mode = TuiMode::Normal;
            }
            KeyCode::Char('u')
                if key.modifiers.contains(KeyModifiers::CONTROL) && !*submitting =>
            {
                input.clear();
                *error = None;
            }
            KeyCode::Backspace => {
                if !*submitting {
                    input.pop();
                    *error = None;
                }
            }
            KeyCode::Enter => {
                let ticket = input.trim().to_string();
                if !*submitting && !ticket.is_empty() {
                    *submitting = true;
                    *error = None;
                    if let Some(rt) = runtimes.first().cloned() {
                        let req_gen = state.next_action_gen();
                        state.pending_join_gen = Some(req_gen);
                        let tx = action_tx.clone();
                        tokio::spawn(async move {
                            match rt.sync_command("sync.join", json!({ "ticket": ticket })).await {
                                Ok(val) => {
                                    let label = val["label"].as_str().unwrap_or("device").to_string();
                                    let connected = val["connected"].as_bool().unwrap_or(false);
                                    let _ = tx.send(ActionMsg::JoinOk {
                                        req_gen,
                                        label,
                                        connected,
                                    });
                                }
                                Err(err) => {
                                    let _ = tx.send(ActionMsg::JoinError {
                                        req_gen,
                                        error: err.to_string(),
                                    });
                                }
                            }
                        });
                    }
                }
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && !*submitting =>
            {
                input.push(c);
                *error = None;
            }
            _ => {}
        },
    }
    false
}

fn handle_runtime_msg(
    msg: RuntimeMsg,
    state: &mut TuiState,
    runtimes: &[Arc<HostRuntime>],
    action_tx: &mpsc::UnboundedSender<ActionMsg>,
    fmt_opts: &DisplayOptions,
) -> bool {
    match msg {
        RuntimeMsg::Sync {
            slug,
            peer_label,
            online_count,
            event,
        } => {
            let mut dirty = false;
            match &event {
                SyncEvent::PeerConnected { .. }
                | SyncEvent::PeerDisconnected { .. }
                | SyncEvent::PeerRevoked { .. }
                | SyncEvent::RosterUpdated { .. } => {
                    spawn_peer_refresh(runtimes, action_tx.clone());
                    dirty = true;
                }
                SyncEvent::PairingCompleted { label, .. } => {
                    spawn_peer_refresh(runtimes, action_tx.clone());
                    if matches!(state.mode, TuiMode::Pairing { .. }) {
                        state.mode = TuiMode::Normal;
                        state.set_flash(format!("✓ Paired with {label}"), false, Duration::from_secs(5));
                    }
                    dirty = true;
                }
                SyncEvent::PairingTicketClosed { reason } => {
                    if matches!(state.mode, TuiMode::Pairing { .. }) {
                        state.mode = TuiMode::Normal;
                        state.set_flash(format!("Pairing Ticket closed ({reason})"), false, FLASH_TTL);
                        dirty = true;
                    }
                }
                SyncEvent::ProjectSynced { .. } => {
                    for (idx, rt) in runtimes.iter().enumerate() {
                        if rt.project_slug() == slug {
                            spawn_project_count_refresh(Arc::clone(rt), idx, action_tx.clone());
                        }
                    }
                }
                _ => {}
            }

            let is_debug_event = matches!(event, SyncEvent::PeerDiscovered { .. });
            let mut ev_opts = *fmt_opts;
            ev_opts.debug = is_debug_event || state.debug_enabled;
            if let Some(line) = host_display::format_sync_event(
                &slug,
                &event,
                peer_label.as_deref(),
                online_count,
                &ev_opts,
            ) {
                state.push_activity(line, is_debug_event);
                if !is_debug_event || state.debug_enabled {
                    dirty = true;
                }
            }
            dirty
        }
        RuntimeMsg::SyncLagged { slug, skipped } => {
            state.push_activity(
                host_display::format_lag_warning(&slug, "sync", skipped, fmt_opts),
                false,
            );
            true
        }
        RuntimeMsg::Data { idx, slug, event } => {
            let is_remote = matches!(
                event,
                DataEvent::DocUpdated { origin: EventOrigin::RemoteSync, .. }
                    | DataEvent::DocRenamed { origin: EventOrigin::RemoteSync, .. }
                    | DataEvent::DocDeleted { origin: EventOrigin::RemoteSync, .. }
                    | DataEvent::FileWritten { origin: EventOrigin::RemoteSync, .. }
                    | DataEvent::SchemaReloaded { origin: EventOrigin::RemoteSync }
            );
            if !is_remote {
                if let Some(rt) = runtimes.get(idx) {
                    spawn_project_count_refresh(Arc::clone(rt), idx, action_tx.clone());
                }
                let mut ev_opts = *fmt_opts;
                ev_opts.debug = state.debug_enabled;
                if let Some(line) = host_display::format_data_event(&slug, &event, &ev_opts) {
                    state.push_activity(line, false);
                    return true;
                }
            }
            false
        }
        RuntimeMsg::DataLagged { slug, skipped } => {
            state.push_activity(
                host_display::format_lag_warning(&slug, "data", skipped, fmt_opts),
                false,
            );
            true
        }
    }
}

/// Handle an async action result. Returns `true` if a stale opened Pairing
/// Ticket should be cancelled immediately.
fn handle_action_msg(action: ActionMsg, state: &mut TuiState) -> bool {
    match action {
        ActionMsg::TicketOpened {
            req_gen,
            uri,
            expires_at_unix_ms,
        } => {
            if state.pending_pair_gen == Some(req_gen) && matches!(state.mode, TuiMode::Normal) {
                state.pending_pair_gen = None;
                let qr_lines = render_qr_half_blocks(&uri, state.color).unwrap_or_default();
                state.flash = None;
                state.mode = TuiMode::Pairing {
                    uri,
                    expires_at_unix_ms,
                    qr_lines,
                    copied_until: None,
                };
                false
            } else {
                if state.pending_pair_gen == Some(req_gen) {
                    state.pending_pair_gen = None;
                }
                true
            }
        }
        ActionMsg::TicketError { req_gen, error } => {
            if state.pending_pair_gen == Some(req_gen) {
                state.pending_pair_gen = None;
                state.set_flash(format!("Pair failed: {error}"), true, FLASH_TTL);
            }
            false
        }
        ActionMsg::JoinOk {
            req_gen,
            label,
            connected,
        } => {
            if state.pending_join_gen == Some(req_gen)
                && matches!(state.mode, TuiMode::Joining { .. })
            {
                state.pending_join_gen = None;
                state.mode = TuiMode::Normal;
                let suffix = if connected { "" } else { " (connecting…)" };
                state.set_flash(
                    format!("✓ Paired with {label}{suffix}"),
                    false,
                    Duration::from_secs(5),
                );
            }
            false
        }
        ActionMsg::JoinError { req_gen, error } => {
            if state.pending_join_gen == Some(req_gen)
                && let TuiMode::Joining {
                    submitting, error: err_slot, ..
                } = &mut state.mode
            {
                state.pending_join_gen = None;
                *submitting = false;
                *err_slot = Some(error);
            }
            false
        }
        ActionMsg::Copied { osc_ok, os_ok } => {
            if os_ok {
                if let TuiMode::Pairing { copied_until, .. } = &mut state.mode {
                    *copied_until = Some(Instant::now() + COPIED_TTL);
                }
            } else if !osc_ok {
                if let TuiMode::Pairing { copied_until, .. } = &mut state.mode {
                    *copied_until = None;
                }
                state.set_flash("Copy failed — select URI manually", true, FLASH_TTL);
            }
            false
        }
        ActionMsg::ProjectCounts {
            idx,
            note_count,
            schema_count,
        } => {
            if let Some(proj) = state.summary.projects.get_mut(idx) {
                proj.note_count = note_count;
                proj.schema_count = schema_count;
            }
            false
        }
        ActionMsg::PeersRefreshed {
            peers,
            revoked_count,
        } => {
            state.summary.peers = peers;
            state.summary.revoked_count = revoked_count;
            false
        }
    }
}

async fn shutdown_signal() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_display::ProjectBannerInfo;
    use hirn_sync::{DeviceKeypair, DeviceRole};

    fn sample_summary() -> StartupSummary {
        StartupSummary {
            version: "0.1.0".into(),
            device_label: "desktop".into(),
            device_id: DeviceKeypair::generate().device_id(),
            mdns_enabled: true,
            addrs: vec!["192.168.1.10:4242".into()],
            watcher_enabled: true,
            watch_debounce: Duration::from_millis(150),
            log_mode: Some("debug".into()),
            projects: vec![ProjectBannerInfo {
                slug: "demo".into(),
                root: "C:/vault".into(),
                endpoint: r"\\.\pipe\hirn-v1-test".into(),
                note_count: 3,
                schema_count: 1,
            }],
            peers: vec![PeerBannerInfo {
                device_id: DeviceKeypair::generate().device_id(),
                label: "laptop".into(),
                role: DeviceRole::DesktopCli,
                connected: true,
            }],
            revoked_count: 0,
        }
    }

    fn assert_no_boxes(lines: &[String]) {
        for line in lines {
            for ch in ['╭', '╰', '╮', '╯', '│'] {
                assert!(!line.contains(ch), "unexpected box char `{ch}` in `{line}`");
            }
        }
    }

    #[test]
    fn base64_encode_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn render_qr_half_blocks_supports_color_and_plain() {
        let uri = "hirn://pair?device=abc123&secret=xyz789&addr=127.0.0.1:4242";
        let colored = render_qr_half_blocks(uri, true).unwrap();
        assert!(!colored.is_empty());
        assert!(colored.iter().all(|l| l.starts_with("\x1b[30;47m") && l.ends_with("\x1b[0m")));

        let plain = render_qr_half_blocks(uri, false).unwrap();
        assert_eq!(plain.len(), colored.len());
        assert!(plain.iter().all(|l| !l.contains('\x1b')));
    }

    #[test]
    fn activity_ring_buffer_filters_debug_and_clamps_scroll() {
        let mut state = TuiState::new(sample_summary(), false, false);
        for i in 0..220 {
            state.push_activity(format!("normal-{i}"), false);
            state.push_activity(format!("debug-{i}"), true);
        }
        assert_eq!(state.activity.len(), ACTIVITY_CAP);
        assert_eq!(state.visible_count(), 100);

        state.scroll_up(500, 8);
        assert_eq!(state.scroll_offset, 92);
        state.scroll_down(100);
        assert_eq!(state.scroll_offset, 0);

        state.toggle_debug();
        assert!(state.debug_enabled);
        assert_eq!(state.visible_count(), ACTIVITY_CAP);
    }

    #[test]
    fn render_frame_is_box_free_in_all_modes() {
        let now = Instant::now();
        let now_ms = 1_700_000_000_000;
        let mut state = TuiState::new(sample_summary(), false, false);
        for i in 0..12 {
            state.push_activity(format!("event-{i}"), false);
        }

        let normal = render_frame(&state, 80, 24, now, now_ms);
        assert_no_boxes(&normal);
        assert!(normal.iter().any(|l| l.contains("hirn host v0.1.0")));
        assert!(normal.iter().any(|l| l.contains("Activity (12 · live)")));
        assert!(normal.iter().any(|l| l.contains("Debug: off")));
        // Normal mode caps visible activity to 8 rows -> oldest visible is event-4.
        assert!(normal.iter().any(|l| l.contains("event-4")));
        assert!(!normal.iter().any(|l| l.contains("event-3")));

        let uri = "hirn://pair?device=abc&secret=xyz";
        let qr = render_qr_half_blocks(uri, false).unwrap();
        state.mode = TuiMode::Pairing {
            uri: uri.into(),
            expires_at_unix_ms: now_ms + 125_000,
            qr_lines: qr,
            copied_until: Some(now + Duration::from_secs(2)),
        };
        let pairing_tall = render_frame(&state, 80, 40, now, now_ms);
        assert_no_boxes(&pairing_tall);
        assert!(pairing_tall.iter().any(|l| l.contains("expires in 02:05")));
        assert_eq!(
            pairing_tall.iter().filter(|l| l.contains("Copied URI")).count(),
            1,
            "Copied URI should only appear in footer"
        );

        let pairing_short = render_frame(&state, 80, 14, now, now_ms);
        assert_no_boxes(&pairing_short);
        assert!(pairing_short.iter().any(|l| l.contains("too small/narrow for QR")));
        assert!(pairing_short.iter().any(|l| l.contains(uri)));

        state.mode = TuiMode::Joining {
            input: "hirn://pair?test".into(),
            submitting: true,
            error: None,
        };
        let joining = render_frame(&state, 80, 24, now, now_ms);
        assert_no_boxes(&joining);
        assert!(joining.iter().any(|l| l.contains("Join a Device")));
        assert!(joining.iter().any(|l| l.contains("URI> hirn://pair?test█")));
        assert!(joining.iter().any(|l| l.contains("Connecting…")));
    }

    #[test]
    fn narrow_terminal_falls_back_to_qr_resize_hint() {
        let now = Instant::now();
        let now_ms = 1_700_000_000_000;
        let uri = "hirn://pair?device=abc123&secret=xyz789&addr=127.0.0.1:4242";
        let qr = render_qr_half_blocks(uri, true).unwrap();
        let qr_w = visible_len(&qr[0]);
        let mut state = TuiState::new(sample_summary(), false, true);
        state.mode = TuiMode::Pairing {
            uri: uri.into(),
            expires_at_unix_ms: now_ms + 60_000,
            qr_lines: qr,
            copied_until: None,
        };
        let frame = render_frame(&state, (qr_w - 1) as u16, 40, now, now_ms);
        assert!(frame.iter().any(|l| l.contains("too small/narrow for QR")));
        assert!(!frame.iter().any(|l| l.contains("\x1b[30;47m")));
    }

    #[test]
    fn paste_and_ctrl_u_ignored_while_submitting() {
        let mut state = TuiState::new(sample_summary(), false, false);
        state.mode = TuiMode::Joining {
            input: "hirn://pair?locked".into(),
            submitting: true,
            error: Some("keep-me".into()),
        };
        assert!(!handle_paste("extra", &mut state));
        let (tx, _rx) = mpsc::unbounded_channel();
        handle_key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &mut state,
            &[],
            &tx,
            24,
        );
        match &state.mode {
            TuiMode::Joining {
                input,
                submitting,
                error,
            } => {
                assert_eq!(input, "hirn://pair?locked");
                assert!(*submitting);
                assert_eq!(error.as_deref(), Some("keep-me"));
            }
            other => panic!("unexpected mode: {other:?}"),
        }
    }

    #[test]
    fn stale_ticket_and_join_generations_do_not_clobber_state() {
        let mut state = TuiState::new(sample_summary(), false, false);
        let stale_pair_gen = state.next_action_gen();
        state.pending_pair_gen = Some(stale_pair_gen);
        state.pending_pair_gen = None;
        state.mode = TuiMode::Joining {
            input: "hirn://pair?current".into(),
            submitting: true,
            error: None,
        };
        let should_cancel = handle_action_msg(
            ActionMsg::TicketOpened {
                req_gen: stale_pair_gen,
                uri: "hirn://pair?stale".into(),
                expires_at_unix_ms: 999,
            },
            &mut state,
        );
        assert!(should_cancel);
        assert!(matches!(state.mode, TuiMode::Joining { .. }));

        state.pending_join_gen = Some(state.next_action_gen());
        let stale_join_gen = state.pending_join_gen.unwrap() + 1;
        assert!(!handle_action_msg(
            ActionMsg::JoinOk {
                req_gen: stale_join_gen,
                label: "wrong-peer".into(),
                connected: true,
            },
            &mut state,
        ));
        assert!(matches!(state.mode, TuiMode::Joining { submitting: true, .. }));
    }

    #[test]
    fn long_uri_input_tail_windows_with_cursor_visible() {
        let now = Instant::now();
        let mut state = TuiState::new(sample_summary(), false, false);
        let long_uri = format!("hirn://pair?{}", "a".repeat(80) + "TAIL123");
        state.mode = TuiMode::Joining {
            input: long_uri,
            submitting: false,
            error: None,
        };
        let frame = render_frame(&state, 40, 24, now, 1_700_000_000_000);
        let prompt = frame.iter().find(|l| l.contains("URI>")).unwrap();
        assert!(prompt.contains("…"), "{prompt}");
        assert!(prompt.contains("TAIL123█"), "{prompt}");
    }
}
