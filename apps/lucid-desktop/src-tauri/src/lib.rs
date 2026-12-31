// SPDX-License-Identifier: AGPL-3.0-or-later

//! Sandboxed Tauri v2 desktop backend for LUCID.
//!
//! Security boundaries enforced here:
//! - Refuses to run as root (`effective uid == 0`).
//! - Never exposes the local `lucidd` control bearer token to the WebView JS
//!   layer; all authenticated `/api/lucid/*` calls execute inside Rust against
//!   strictly `127.0.0.1:<port>` with `no_proxy()` and `redirect::Policy::none()`.
//! - Spawns `lucidd` with `env_clear()`, private `0700` state directory, and
//!   fresh per-session `0600` control token file removed on shutdown.
//! - Verifies sidecar binary SHA-256 on launch and validates Open WebUI URLs
//!   strictly before invoking the OS browser opener.
//! - Restricts desktop WebView navigation to the app origin and blocks new windows.

#![deny(unsafe_code)]

mod capabilities;
mod chat;
mod chat_store;
mod lumen;
mod mcp_extensions;
mod tools_hub;
mod usb_boot;
use tools_hub::mcp_mrtr;

use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, State, WebviewUrl, WebviewWindowBuilder,
    WindowEvent,
};
use tauri_plugin_deep_link::DeepLinkExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

const DEFAULT_API_PORT: u16 = 11435;
const DEFAULT_CHAT_URL: &str = "http://localhost:3000";
const ALLOWED_LLAMA_CTX_SIZES: [u32; 6] = [8192, 16384, 32768, 65536, 131072, 262144];
const MIN_HELPER_BUDGET_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB
const MAX_HELPER_BUDGET_BYTES: u64 = 1024 * 1024 * 1024 * 1024; // 1 TiB
const MAIN_WINDOW_MIN_WIDTH: u32 = 820;
const MAIN_WINDOW_MIN_HEIGHT: u32 = 540;
const MAIN_WINDOW_MAX_WIDTH: u32 = 3840;
const MAIN_WINDOW_MAX_HEIGHT: u32 = 2400;
const MONITOR_WINDOW_DEFAULT_WIDTH: u32 = 368;
const MONITOR_WINDOW_DEFAULT_HEIGHT: u32 = 448;
const MONITOR_WINDOW_MIN_WIDTH: u32 = 280;
const MONITOR_WINDOW_MIN_HEIGHT: u32 = 320;
const MONITOR_WINDOW_MAX_WIDTH: u32 = 1600;
const MONITOR_WINDOW_MAX_HEIGHT: u32 = 1600;
const WINDOW_POS_MIN: i32 = -16_384;
const WINDOW_POS_MAX: i32 = 16_384;
/// Bound for every authenticated loopback control response body.
const MAX_CONTROL_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Domain separator for the unauthenticated startup readiness challenge.
/// lucidd answers `HMAC-SHA256(control_token, CONTROL_CHALLENGE_DOMAIN || nonce)`.
const CONTROL_CHALLENGE_DOMAIN: &str = "phase-lucid-ready-v1:";
const CONTROL_CHALLENGE_PATH: &str = "/api/lucid/challenge";
const MAX_CONTROL_CHALLENGE_RESPONSE_BYTES: usize = 4 * 1024;
/// A listener that accepts but never answers the challenge is retried, not waited on.
const CONTROL_CHALLENGE_TIMEOUT: Duration = Duration::from_secs(5);

fn sanitize_saved_window_size(width: u32, height: u32) -> Option<(u32, u32)> {
    if width < MAIN_WINDOW_MIN_WIDTH || height < MAIN_WINDOW_MIN_HEIGHT {
        return None;
    }
    Some((
        width.min(MAIN_WINDOW_MAX_WIDTH),
        height.min(MAIN_WINDOW_MAX_HEIGHT),
    ))
}

fn logical_window_size(
    physical_width: u32,
    physical_height: u32,
    scale_factor: f64,
) -> Option<(u32, u32)> {
    if !scale_factor.is_finite() || scale_factor <= 0.0 {
        return None;
    }
    let w = (f64::from(physical_width) / scale_factor).round() as u32;
    let h = (f64::from(physical_height) / scale_factor).round() as u32;
    sanitize_saved_window_size(w, h)
}

fn sanitize_saved_monitor_size(width: u32, height: u32) -> Option<(u32, u32)> {
    if width < MONITOR_WINDOW_MIN_WIDTH || height < MONITOR_WINDOW_MIN_HEIGHT {
        return None;
    }
    Some((
        width.min(MONITOR_WINDOW_MAX_WIDTH),
        height.min(MONITOR_WINDOW_MAX_HEIGHT),
    ))
}

fn logical_monitor_size(
    physical_width: u32,
    physical_height: u32,
    scale_factor: f64,
) -> Option<(u32, u32)> {
    if !scale_factor.is_finite() || scale_factor <= 0.0 {
        return None;
    }
    let w = (f64::from(physical_width) / scale_factor).round() as u32;
    let h = (f64::from(physical_height) / scale_factor).round() as u32;
    sanitize_saved_monitor_size(w, h)
}

fn sanitize_saved_window_position(x: i32, y: i32) -> Option<(i32, i32)> {
    if !(WINDOW_POS_MIN..=WINDOW_POS_MAX).contains(&x)
        || !(WINDOW_POS_MIN..=WINDOW_POS_MAX).contains(&y)
    {
        return None;
    }
    Some((x, y))
}

fn logical_window_position(
    physical_x: i32,
    physical_y: i32,
    scale_factor: f64,
) -> Option<(i32, i32)> {
    if !scale_factor.is_finite() || scale_factor <= 0.0 {
        return None;
    }
    let x = (f64::from(physical_x) / scale_factor).round() as i32;
    let y = (f64::from(physical_y) / scale_factor).round() as i32;
    sanitize_saved_window_position(x, y)
}

/// Ensures at least a grab-able titlebar slice (64x40 logical px) of a restored
/// window overlaps an attached display so unplugging an external monitor never
/// strands a window off-screen.
fn position_on_any_monitor(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    monitors: &[(i32, i32, u32, u32)],
) -> bool {
    if monitors.is_empty() {
        return false;
    }
    let win_right = i64::from(x) + i64::from(width);
    let win_bottom = i64::from(y) + i64::from(height.min(80));
    monitors.iter().any(|&(mx, my, mw, mh)| {
        let mon_right = i64::from(mx) + i64::from(mw);
        let mon_bottom = i64::from(my) + i64::from(mh);
        let overlap_w = win_right.min(mon_right) - i64::from(x).max(i64::from(mx));
        let overlap_h = win_bottom.min(mon_bottom) - i64::from(y).max(i64::from(my));
        overlap_w >= 64 && overlap_h >= 40
    })
}

fn window_position_visible(
    win: &tauri::WebviewWindow,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> bool {
    let Ok(monitors) = win.available_monitors() else {
        return false;
    };
    let rects: Vec<(i32, i32, u32, u32)> = monitors
        .into_iter()
        .filter_map(|m| {
            let scale = m.scale_factor();
            if !scale.is_finite() || scale <= 0.0 {
                return None;
            }
            let pos = m.position();
            let size = m.size();
            Some((
                (f64::from(pos.x) / scale).round() as i32,
                (f64::from(pos.y) / scale).round() as i32,
                (f64::from(size.width) / scale).round() as u32,
                (f64::from(size.height) / scale).round() as u32,
            ))
        })
        .collect();
    position_on_any_monitor(x, y, width, height, &rects)
}

fn default_chat_sidebar_open() -> bool {
    true
}

fn default_llama_ctx_size() -> u32 {
    ALLOWED_LLAMA_CTX_SIZES[0]
}

fn validate_llama_ctx_size(size: u32) -> Result<u32> {
    if !ALLOWED_LLAMA_CTX_SIZES.contains(&size) {
        bail!("Invalid context window {size}. Choose 8K, 16K, 32K, 64K, 128K, or 256K.");
    }
    Ok(size)
}

fn validate_helper_budget_bytes(bytes: u64) -> Result<()> {
    if !(MIN_HELPER_BUDGET_BYTES..=MAX_HELPER_BUDGET_BYTES).contains(&bytes) {
        bail!("Helper memory budget must be between 1 GiB and 1 TiB.");
    }
    Ok(())
}

fn validate_cluster_spread_mode(mode: &str) -> Result<()> {
    match mode {
        "local_first" | "spread" => Ok(()),
        _ => bail!("Invalid cluster spread mode {mode:?}. Choose \"local_first\" or \"spread\"."),
    }
}

fn deserialize_optional_nullable<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn llama_spawn_args(prefs: &DesktopPrefs) -> Vec<String> {
    let ctx_size =
        validate_llama_ctx_size(prefs.llama_ctx_size).unwrap_or_else(|_| default_llama_ctx_size());
    let mut args = vec!["--llama-ctx-size".to_string(), ctx_size.to_string()];
    if prefs.llama_kv_cache_q8 {
        args.push("--llama-kv-cache-q8".to_string());
    }
    args
}

fn default_chat_output_tokens() -> u32 {
    chat::DEFAULT_CHAT_OUTPUT_TOKENS
}

fn default_chat_auto_compact() -> bool {
    true
}

fn default_chat_image_tool_enabled() -> bool {
    true
}

/// A missing, corrupt or unknown stored reply length loads as the default;
/// the context-window ceiling is applied where the limit is used.
fn deserialize_chat_output_tokens<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<u32, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_u64()
        .and_then(|tokens| u32::try_from(tokens).ok())
        .filter(|tokens| chat::ALLOWED_CHAT_OUTPUT_TOKENS.contains(tokens))
        .unwrap_or_else(default_chat_output_tokens))
}

fn deserialize_llama_ctx_size<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<u32, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_u64()
        .and_then(|size| u32::try_from(size).ok())
        .and_then(|size| validate_llama_ctx_size(size).ok())
        .unwrap_or_else(default_llama_ctx_size))
}
const MAX_INVITATION_LEN: usize = 16 * 1024;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn response_trust_label(headers: &reqwest::header::HeaderMap) -> Option<&'static str> {
    let mut values = headers.get_all("x-lucid-trust-label").iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    parse_trust_label(value)
}

fn parse_trust_label(value: &str) -> Option<&'static str> {
    match value {
        "local" => Some("local"),
        "remote-pending" => Some("remote-pending"),
        "remote-receipt-verified" => Some("remote-receipt-verified"),
        "remote-spot-checked" => Some("remote-spot-checked"),
        "trusted-circle-sharded" => Some("trusted-circle-sharded"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    fn to_tauri_theme(self) -> Option<tauri::Theme> {
        match self {
            Self::System => None,
            Self::Light => Some(tauri::Theme::Light),
            Self::Dark => Some(tauri::Theme::Dark),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DesktopPrefs {
    api_port: u16,
    chat_app_url: String,
    #[serde(
        default = "default_llama_ctx_size",
        deserialize_with = "deserialize_llama_ctx_size"
    )]
    llama_ctx_size: u32,
    #[serde(default)]
    llama_kv_cache_q8: bool,
    /// Desktop Chat reply length (`num_predict`); see `chat::ALLOWED_CHAT_OUTPUT_TOKENS`.
    #[serde(
        default = "default_chat_output_tokens",
        deserialize_with = "deserialize_chat_output_tokens"
    )]
    chat_max_output_tokens: u32,
    /// Summarize earlier turns automatically when a chat nears its context window.
    #[serde(default = "default_chat_auto_compact")]
    chat_auto_compact: bool,
    /// Allow Chat to offer the `generate_image` tool when LUMEN or a mesh image provider is ready.
    /// Per-call user approval is still enforced on every image generation.
    #[serde(default = "default_chat_image_tool_enabled")]
    chat_image_tool_enabled: bool,
    /// Whether the Desktop Chat history sidebar is visible.
    #[serde(default = "default_chat_sidebar_open")]
    chat_sidebar_open: bool,
    #[serde(default)]
    theme: ThemePreference,
    #[serde(default)]
    save_chat_history: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window_x: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window_y: Option<i32>,
    #[serde(default)]
    activity_monitor_open: bool,
    /// Show Activity Monitor as the right panel of the main window instead of
    /// a window of its own.
    #[serde(default)]
    monitor_docked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    monitor_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    monitor_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    monitor_x: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    monitor_y: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_storage_dir: Option<PathBuf>,
}

impl DesktopPrefs {
    fn saved_window_size(&self) -> Option<(u32, u32)> {
        match (self.window_width, self.window_height) {
            (Some(w), Some(h)) => sanitize_saved_window_size(w, h),
            _ => None,
        }
    }

    fn saved_window_position(&self) -> Option<(i32, i32)> {
        match (self.window_x, self.window_y) {
            (Some(x), Some(y)) => sanitize_saved_window_position(x, y),
            _ => None,
        }
    }

    fn saved_monitor_size(&self) -> Option<(u32, u32)> {
        match (self.monitor_width, self.monitor_height) {
            (Some(w), Some(h)) => sanitize_saved_monitor_size(w, h),
            _ => None,
        }
    }

    fn saved_monitor_position(&self) -> Option<(i32, i32)> {
        match (self.monitor_x, self.monitor_y) {
            (Some(x), Some(y)) => sanitize_saved_window_position(x, y),
            _ => None,
        }
    }

    fn effective_artifact_dir(&self, state_dir: &Path) -> (PathBuf, bool) {
        if let Some(ref custom) = self.model_storage_dir {
            if let Ok(valid) = validate_model_storage_dir(custom) {
                return (valid, true);
            }
        }
        (state_dir.join("artifacts"), false)
    }
}

impl Default for DesktopPrefs {
    fn default() -> Self {
        Self {
            api_port: DEFAULT_API_PORT,
            chat_app_url: DEFAULT_CHAT_URL.to_string(),
            llama_ctx_size: default_llama_ctx_size(),
            llama_kv_cache_q8: false,
            chat_max_output_tokens: default_chat_output_tokens(),
            chat_auto_compact: default_chat_auto_compact(),
            chat_image_tool_enabled: default_chat_image_tool_enabled(),
            chat_sidebar_open: default_chat_sidebar_open(),
            theme: ThemePreference::System,
            save_chat_history: false,
            window_width: None,
            window_height: None,
            window_x: None,
            window_y: None,
            activity_monitor_open: false,
            monitor_docked: false,
            monitor_width: None,
            monitor_height: None,
            monitor_x: None,
            monitor_y: None,
            model_storage_dir: None,
        }
    }
}

struct ManagedDaemon {
    child: Child,
    /// Held open for the lifetime of the desktop app; if the app is force-quit,
    /// the kernel closes this pipe and `lucidd --exit-on-stdin-eof` exits cleanly,
    /// releasing `identity.key.lock` so a relaunched app can start immediately.
    _lifeline: Option<tokio::process::ChildStdin>,
    port: u16,
    token: String,
    token_path: PathBuf,
    daemon_sha256: String,
}

struct MonitorGeometryCache {
    size: Option<(u32, u32)>,
    position: Option<(i32, i32)>,
    docked: bool,
}

struct AppController {
    state_dir: PathBuf,
    daemon: Mutex<Option<ManagedDaemon>>,
    prefs: Mutex<DesktopPrefs>,
    initial_window_size: Option<(u32, u32)>,
    initial_window_position: Option<(i32, i32)>,
    initial_activity_monitor_open: bool,
    monitor_geometry: std::sync::RwLock<MonitorGeometryCache>,
    theme_cache: std::sync::RwLock<ThemePreference>,
    settings_update: Mutex<()>,
    http: reqwest::Client,
    active_chat: Mutex<Option<chat::ActiveChat>>,
    /// Rust-side record of model tool calls and approvals that gates every
    /// `execute_chat_tool` IPC call.
    tool_calls: tools_hub::ToolCallAuthority,
    pending_mrtr: mcp_mrtr::PendingMrtrStore,
    lumen_job: lumen::JobSlot,
    capability_job: lumen::JobSlot,
    capability_cancels: capabilities::EarlyCancels,
    updating: std::sync::atomic::AtomicBool,
    initial_boot_emitted: std::sync::atomic::AtomicBool,
    exiting: std::sync::atomic::AtomicBool,
}

#[derive(Debug, Clone, Serialize)]
struct BootStagePayload {
    step: String,
    pct: u8,
    label: String,
}

fn emit_boot_stage(app: &AppHandle, step: &str, pct: u8, label: &str) {
    let _ = app.emit(
        "lucid-boot-stage",
        BootStagePayload {
            step: step.to_string(),
            pct,
            label: label.to_string(),
        },
    );
}

/// Static, PII-free error returned when another `lucidd` holds `identity.key.lock`.
const ENGINE_ALREADY_RUNNING_MSG: &str =
    "Another LUCID instance is already running on this device.";

/// Map newly appended `lucidd.log` milestones to static, PII-free boot stage
/// descriptions without ever surfacing raw log lines, PeerIds, or IP addresses.
fn classify_boot_log_stage(tail: &str) -> Option<(&'static str, u8, &'static str)> {
    let lower = tail.to_ascii_lowercase();
    if lower.contains("cluster")
        || lower.contains("quorum")
        || lower.contains("shard")
        || lower.contains("slice")
    {
        Some(("engine", 56, "Preparing GPU cluster"))
    } else if lower.contains("listen")
        || lower.contains("mdns")
        || lower.contains("relay")
        || lower.contains("swarm")
    {
        Some(("engine", 48, "Binding Noise P2P transport"))
    } else if lower.contains("gguf")
        || lower.contains("model")
        || lower.contains("artifact")
        || lower.contains("catalog")
    {
        Some(("engine", 40, "Verifying local GGUF weights"))
    } else if lower.contains("policy") || lower.contains("identity") {
        Some(("engine", 32, "Loading node identity"))
    } else {
        None
    }
}

/// Map newly appended `lucidd.log` startup failure lines to clear, PII-free messages.
fn classify_boot_error(tail: &str) -> Option<&'static str> {
    let lower = tail.to_ascii_lowercase();
    if lower.contains("another lucidd instance is already running") {
        Some(ENGINE_ALREADY_RUNNING_MSG)
    } else if lower.contains("address already in use") {
        Some("LUCID's local port is already in use by another process.")
    } else if lower.contains("permission denied") {
        Some("LUCID could not access its private data folder (permission denied).")
    } else {
        None
    }
}

fn read_log_tail_since(log_path: &Path, offset: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = fs::File::open(log_path) else {
        return String::new();
    };
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    let _ = file.take(16 * 1024).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn identity_file_path(state_dir: &Path) -> PathBuf {
    if configured_tor_socks5_proxy().ok().flatten().is_some() {
        state_dir.join("tor-identity.key")
    } else {
        state_dir.join("identity.key")
    }
}

fn identity_lock_path(state_dir: &Path) -> PathBuf {
    let mut name = identity_file_path(state_dir)
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("identity.key"))
        .to_os_string();
    name.push(".lock");
    state_dir.join(name)
}

fn identity_pid_path(state_dir: &Path) -> PathBuf {
    let mut name = identity_file_path(state_dir)
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("identity.key"))
        .to_os_string();
    name.push(".pid");
    state_dir.join(name)
}

/// Non-blocking probe checking whether another `lucidd` currently holds
/// `identity.key.lock`. Never creates the lock file or retains the lock.
fn is_identity_lock_held(state_dir: &Path) -> bool {
    let lock_path = identity_lock_path(state_dir);
    let Ok(file) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => false,
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(_)) => false,
    }
}

async fn wait_for_identity_lock_release(state_dir: &Path, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if !is_identity_lock_held(state_dir) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    !is_identity_lock_held(state_dir)
}

fn parse_pid_text(raw: &str) -> Option<u32> {
    let pid = raw.trim().parse::<u32>().ok()?;
    if pid <= 1 || pid == std::process::id() {
        return None;
    }
    Some(pid)
}

#[cfg(unix)]
fn is_verified_lucidd_pid(pid: u32) -> bool {
    let Ok(output) = std::process::Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let comm = String::from_utf8_lossy(&output.stdout);
    let basename = Path::new(comm.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    basename == "lucidd"
}

#[cfg(windows)]
fn is_verified_lucidd_pid(pid: u32) -> bool {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("tasklist");
    cmd.creation_flags(CREATE_NO_WINDOW);
    let Ok(output) = cmd
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
    stdout.contains("lucidd.exe")
}

#[cfg(not(any(unix, windows)))]
fn is_verified_lucidd_pid(_pid: u32) -> bool {
    false
}

/// Find verified `lucidd` PIDs holding this desktop app's `state_dir` identity.
/// Checks `identity.key.pid` first, then falls back on Unix to `ps` matching
/// both `comm == lucidd` and our exact `identity.key` path so older `lucidd`
/// builds (before `.pid` sidecars) can still be stopped safely.
fn find_conflicting_lucidd_pids(state_dir: &Path) -> Vec<u32> {
    let mut pids = Vec::new();
    if let Ok(raw) = fs::read_to_string(identity_pid_path(state_dir)) {
        if let Some(pid) = parse_pid_text(&raw) {
            if is_verified_lucidd_pid(pid) {
                pids.push(pid);
            }
        }
    }
    #[cfg(unix)]
    if pids.is_empty() {
        let identity_marker = identity_file_path(state_dir);
        let identity_str = identity_marker.to_string_lossy();
        if let Ok(output) = std::process::Command::new("/bin/ps")
            .args(["-axo", "pid=,comm=,args="])
            .output()
        {
            if output.status.success() {
                let text = String::from_utf8_lossy(&output.stdout);
                for line in text.lines() {
                    let trimmed = line.trim_start();
                    let mut parts = trimmed.split_whitespace();
                    let Some(pid_token) = parts.next() else {
                        continue;
                    };
                    let Some(comm_token) = parts.next() else {
                        continue;
                    };
                    let Some(pid) = parse_pid_text(pid_token) else {
                        continue;
                    };
                    let basename = Path::new(comm_token)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("");
                    if basename == "lucidd"
                        && line.contains(identity_str.as_ref())
                        && !pids.contains(&pid)
                    {
                        pids.push(pid);
                    }
                }
            }
        }
    }
    pids
}

fn terminate_lucidd_pid(pid: u32) {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("/bin/kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("taskkill");
        cmd.creation_flags(CREATE_NO_WINDOW);
        let _ = cmd.args(["/PID", &pid.to_string()]).status();
    }
    #[cfg(not(any(unix, windows)))]
    let _ = pid;
}

impl AppController {
    fn new(state_dir: PathBuf) -> Result<Self> {
        ensure_private_dir(&state_dir)?;
        let prefs = load_prefs(&state_dir);
        let initial_theme = prefs.theme;
        let initial_window_size = prefs.saved_window_size();
        let initial_window_position = prefs.saved_window_position();
        let initial_activity_monitor_open = prefs.activity_monitor_open;
        let initial_monitor_geom = MonitorGeometryCache {
            size: prefs.saved_monitor_size(),
            position: prefs.saved_monitor_position(),
            docked: prefs.monitor_docked,
        };
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(30))
            .build()
            .context("failed to initialize loopback HTTP client")?;
        Ok(Self {
            state_dir,
            daemon: Mutex::new(None),
            prefs: Mutex::new(prefs),
            initial_window_size,
            initial_window_position,
            initial_activity_monitor_open,
            monitor_geometry: std::sync::RwLock::new(initial_monitor_geom),
            theme_cache: std::sync::RwLock::new(initial_theme),
            settings_update: Mutex::new(()),
            http,
            active_chat: Mutex::new(None),
            tool_calls: tools_hub::ToolCallAuthority::default(),
            pending_mrtr: mcp_mrtr::PendingMrtrStore::default(),
            lumen_job: lumen::JobSlot::default(),
            capability_job: lumen::JobSlot::default(),
            capability_cancels: capabilities::EarlyCancels::default(),
            updating: std::sync::atomic::AtomicBool::new(false),
            initial_boot_emitted: std::sync::atomic::AtomicBool::new(false),
            exiting: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn current_theme(&self) -> ThemePreference {
        *self
            .theme_cache
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set_cached_theme(&self, theme: ThemePreference) {
        let mut guard = self
            .theme_cache
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = theme;
    }

    async fn ensure_started(&self, app: &AppHandle) -> Result<(u16, String)> {
        let mut guard = self.daemon.lock().await;
        if self.updating.load(std::sync::atomic::Ordering::Acquire) {
            bail!("LUCID is installing an update; reopen LUCID once complete.");
        }
        if let Some(d) = guard.as_mut() {
            if d.child.try_wait()?.is_none() {
                return Ok((d.port, d.token.clone()));
            }
            let _ = fs::remove_file(&d.token_path);
            *guard = None;
        }

        emit_boot_stage(app, "engine", 14, "Verifying local engine");
        if is_identity_lock_held(&self.state_dir) {
            emit_boot_stage(app, "engine", 18, "Waiting for previous engine to finish");
            if !wait_for_identity_lock_release(&self.state_dir, Duration::from_millis(2500)).await {
                bail!("{ENGINE_ALREADY_RUNNING_MSG}");
            }
        }
        let prefs = self.prefs.lock().await.clone();
        let port = choose_available_loopback_port(prefs.api_port)?;
        let binary = resolve_sidecar_binary(app)?;
        let daemon_sha256 = verify_sidecar_binary_integrity(&binary)?;

        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let token_path = self
            .state_dir
            .join(format!("control-{}.token", uuid::Uuid::new_v4().simple()));
        write_private_file(&token_path, token.as_bytes())?;
        prune_stale_control_tokens(&self.state_dir, &token_path);

        let tor_proxy = configured_tor_socks5_proxy()?;
        let identity_path = if tor_proxy.is_some() {
            self.state_dir.join("tor-identity.key")
        } else {
            self.state_dir.join("identity.key")
        };
        let policy_path = self.state_dir.join("policy.toml");
        let node_config_path = self.state_dir.join("node.toml");
        let (artifact_dir, is_custom_storage) = prefs.effective_artifact_dir(&self.state_dir);
        if is_custom_storage {
            fs::create_dir_all(&artifact_dir).with_context(|| {
                format!(
                    "failed to prepare model storage directory {}",
                    artifact_dir.display()
                )
            })?;
        } else {
            ensure_private_dir(&artifact_dir)?;
        }

        let mut cmd = Command::new(&binary);
        cmd.env_clear();
        cmd.env("LUCIDD_HOST", "127.0.0.1");
        cmd.env("LUCIDD_PORT", port.to_string());
        cmd.env("RUST_LOG", "warn,lucidd=info");
        cmd.env("NO_COLOR", "1");
        #[cfg(unix)]
        {
            if let Some(home) = dirs::home_dir() {
                cmd.env("HOME", home);
            }
            cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
            cmd.env("TMPDIR", std::env::temp_dir());
        }
        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
            let sys_root = windows_system_root()?;
            cmd.env("SystemRoot", &sys_root);
            for key in [
                "WINDIR",
                "USERPROFILE",
                "LOCALAPPDATA",
                "APPDATA",
                "TEMP",
                "TMP",
            ] {
                if let Some(value) = std::env::var_os(key) {
                    cmd.env(key, value);
                }
            }
            cmd.env(
                "PATH",
                format!("{}\\System32;{}", sys_root.display(), sys_root.display()),
            );
        }
        cmd.current_dir(&self.state_dir);
        cmd.arg("--identity-path").arg(&identity_path);
        cmd.arg("--policy-config").arg(&policy_path);
        cmd.arg("--node-config").arg(&node_config_path);
        cmd.arg("--artifact-dir").arg(&artifact_dir);
        cmd.arg("--control-token-file").arg(&token_path);
        cmd.arg("--exit-on-stdin-eof");
        cmd.args(llama_spawn_args(&prefs));

        // Optional fail-closed Tor SOCKS5 Join-Only mode (validated strictly).
        if let Some(tor_proxy) = tor_proxy {
            cmd.arg("--tor-socks5").arg(tor_proxy.to_string());
            cmd.arg("--mode").arg("consume-only");
        }

        // Optional isolated acceptance relay list (validated strictly).
        if let Ok(raw_relays) = std::env::var("LUCID_RELAY_PEERS") {
            let relays = parse_relay_override(&raw_relays)?;
            cmd.arg("--no-default-bootstrap");
            for relay in relays {
                cmd.arg("--bootstrap-peer").arg(&relay);
                cmd.arg("--relay-peer").arg(&relay);
            }
        }

        let log_path = self.state_dir.join("lucidd.log");
        let log_start_offset = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
        let log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .context("failed to open private daemon log")?;
        let err_file = log_file.try_clone()?;
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::from(log_file));
        cmd.stderr(Stdio::from(err_file));
        cmd.kill_on_drop(true);

        emit_boot_stage(app, "engine", 24, "Starting local engine");

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to start bundled lucidd from {}", binary.display()))?;
        let lifeline = child.stdin.take();

        *guard = Some(ManagedDaemon {
            child,
            _lifeline: lifeline,
            port,
            token: token.clone(),
            token_path,
            daemon_sha256,
        });

        // Hold `guard` while waiting for loopback `/api/version` so concurrent
        // UI polls wait cleanly instead of racing an unready socket. Allow up
        // to 120s because initial startup may SHA-256 verify multi-GB local
        // GGUF models before binding HTTP, while failing fast if the child exits.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        let health_url = format!("http://127.0.0.1:{port}/api/version");
        let mut last_stage_pct: u8 = 24;
        while tokio::time::Instant::now() < deadline {
            if let Some(d) = guard.as_mut() {
                if let Some(status) = d.child.try_wait()? {
                    let tail = read_log_tail_since(&log_path, log_start_offset);
                    drop(guard);
                    self.stop_daemon().await;
                    if let Some(reason) = classify_boot_error(&tail) {
                        bail!("{reason}");
                    }
                    bail!(
                        "LUCID local engine exited during startup ({status}). See {}",
                        log_path.display()
                    );
                }
            }
            let tail = read_log_tail_since(&log_path, log_start_offset);
            if let Some((step, pct, label)) = classify_boot_log_stage(&tail) {
                if pct > last_stage_pct {
                    last_stage_pct = pct;
                    emit_boot_stage(app, step, pct, label);
                }
            }
            if let Ok(resp) = self.http.get(&health_url).send().await {
                if resp.status().is_success() {
                    // `/api/version` is unauthenticated, so anything squatting
                    // on this port can answer it. Before the bearer token,
                    // prompts, or invites go anywhere, the listener must prove
                    // it holds this session's control token.
                    match run_control_challenge(&self.http, port, &token).await {
                        Ok(true) => {
                            emit_boot_stage(app, "gpu", 64, "Probing GPU & runtime");
                            return Ok((port, token));
                        }
                        Ok(false) => {}
                        Err(error) => {
                            drop(guard);
                            self.stop_daemon().await;
                            bail!(
                                "LUCID's local port answered without proving it is this session's engine, so LUCID refused to use it: {error:#}"
                            );
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        drop(guard);
        self.stop_daemon().await;
        bail!(
            "LUCID local engine did not become ready in time. See {}",
            log_path.display()
        );
    }

    /// Start the candidate engine before committing its preferences to disk.
    /// The caller holds `settings_update` across the trial and any rollback.
    async fn restart_with_prefs<F, Fut>(
        &self,
        next: DesktopPrefs,
        mut restart: F,
    ) -> Result<serde_json::Value>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<serde_json::Value>>,
    {
        let previous = std::mem::replace(&mut *self.prefs.lock().await, next.clone());
        let result = match restart().await {
            Ok(overview) => save_prefs(&self.state_dir, &next).map(|()| overview),
            Err(error) => Err(error),
        };
        match result {
            Ok(overview) => Ok(overview),
            Err(error) => {
                *self.prefs.lock().await = previous;
                match restart().await {
                    Ok(_) => bail!("Could not apply the engine settings. Previous settings restored: {error:#}"),
                    Err(rollback) => bail!(
                        "Could not apply the engine settings: {error:#}. Restarting with the previous settings also failed: {rollback:#}"
                    ),
                }
            }
        }
    }

    async fn stop_daemon(&self) {
        let mut guard = self.daemon.lock().await;
        if let Some(mut d) = guard.take() {
            drop(d._lifeline.take());
            // Try graceful SIGTERM first on Unix so lucidd's shutdown handler
            // reaps child llama-server / mlx_lm.server / ggml-rpc-server
            // processes cleanly and frees GPU VRAM before falling back to SIGKILL.
            #[cfg(unix)]
            let exited_gracefully = if let Some(pid) = d.child.id() {
                let _ = tokio::process::Command::new("/bin/kill")
                    .args(["-TERM", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
                matches!(
                    tokio::time::timeout(Duration::from_secs(3), d.child.wait()).await,
                    Ok(Ok(_))
                )
            } else {
                false
            };
            #[cfg(windows)]
            let exited_gracefully = matches!(
                tokio::time::timeout(Duration::from_secs(3), d.child.wait()).await,
                Ok(Ok(_))
            );
            #[cfg(not(any(unix, windows)))]
            let exited_gracefully = false;

            if !exited_gracefully {
                let _ = d.child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(2), d.child.wait()).await;
            }
            let _ = fs::remove_file(&d.token_path);
            let _ = &d.daemon_sha256;
        }
    }

    async fn api_get(&self, app: &AppHandle, path: &str) -> Result<serde_json::Value> {
        self.api_get_with_trust_label(app, path)
            .await
            .map(|(body, _)| body)
    }

    async fn api_get_with_trust_label(
        &self,
        app: &AppHandle,
        path: &str,
    ) -> Result<(serde_json::Value, Option<&'static str>)> {
        let (port, token) = self.ensure_started(app).await?;
        let url = format!("http://127.0.0.1:{port}{path}");
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&token)
            .send()
            .await
            .with_context(|| format!("local control GET {path} failed"))?;
        let status = resp.status();
        let trust_label = response_trust_label(resp.headers());
        let body = read_bounded_control_json(resp, path, MAX_CONTROL_RESPONSE_BYTES).await?;
        if !status.is_success() {
            let msg = body
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Local LUCID control request failed");
            bail!("{msg}");
        }
        Ok((body, trust_label))
    }

    async fn api_post(
        &self,
        app: &AppHandle,
        path: &str,
        payload: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        let (port, token) = self.ensure_started(app).await?;
        let url = format!("http://127.0.0.1:{port}{path}");
        let resp = self
            .http
            .post(&url)
            .timeout(timeout)
            .bearer_auth(&token)
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("local control POST {path} failed"))?;
        let status = resp.status();
        let body = read_bounded_control_json(resp, path, MAX_CONTROL_RESPONSE_BYTES).await?;
        if !status.is_success() {
            let msg = body
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Local LUCID control request failed");
            bail!("{msg}");
        }
        Ok(body)
    }
}

/// Read an authenticated control response under `max_bytes`. An oversized or
/// truncated body is an error; a malformed JSON body reads as `{}`.
async fn read_bounded_control_json(
    resp: reqwest::Response,
    path: &str,
    max_bytes: usize,
) -> Result<serde_json::Value> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        bail!("local control response for {path} exceeded the {max_bytes}-byte limit");
    }
    let bytes = read_bounded_reqwest_bytes(resp, max_bytes)
        .await
        .with_context(|| format!("local control response for {path} could not be read"))?;
    Ok(serde_json::from_slice(&bytes).unwrap_or_else(|_| serde_json::json!({})))
}

fn control_challenge_message(nonce_hex: &str) -> String {
    format!("{CONTROL_CHALLENGE_DOMAIN}{nonce_hex}")
}

/// 32 fresh random bytes as 64 lowercase hex characters.
fn new_control_challenge_nonce() -> Result<String> {
    use ring::rand::SecureRandom;
    let mut nonce = [0u8; 32];
    ring::rand::SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow!("could not generate a readiness challenge nonce"))?;
    Ok(hex::encode(nonce))
}

/// Check lucidd's `{ "hmac": "<64 lowercase hex>" }` proof in constant time.
fn verify_control_challenge_proof(token: &str, nonce_hex: &str, body: &[u8]) -> Result<()> {
    #[derive(Deserialize)]
    struct ChallengeProof {
        hmac: String,
    }
    let proof: ChallengeProof =
        serde_json::from_slice(body).context("readiness challenge reply is not valid JSON")?;
    if proof.hmac.len() != 64
        || !proof
            .hmac
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        bail!("readiness challenge reply is not a 64-character lowercase hex HMAC");
    }
    let tag = hex::decode(&proof.hmac).context("readiness challenge HMAC is not hex")?;
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, token.as_bytes());
    ring::hmac::verify(&key, control_challenge_message(nonce_hex).as_bytes(), &tag).map_err(|_| {
        anyhow!("readiness challenge HMAC does not match this session's control token")
    })
}

/// Ask the listener on `port` to prove it holds `token`, without ever sending
/// the token. `Ok(false)` means nothing answered yet (retry); `Err` means
/// something answered and failed the proof (refuse the port).
async fn run_control_challenge(http: &reqwest::Client, port: u16, token: &str) -> Result<bool> {
    let nonce = new_control_challenge_nonce()?;
    let url = format!("http://127.0.0.1:{port}{CONTROL_CHALLENGE_PATH}?nonce={nonce}");
    let Ok(resp) = http
        .get(&url)
        .timeout(CONTROL_CHALLENGE_TIMEOUT)
        .send()
        .await
    else {
        return Ok(false);
    };
    if resp.status() != reqwest::StatusCode::OK {
        bail!(
            "readiness challenge returned HTTP {} instead of a proof",
            resp.status()
        );
    }
    let body = read_bounded_reqwest_bytes(resp, MAX_CONTROL_CHALLENGE_RESPONSE_BYTES)
        .await
        .context("readiness challenge reply could not be read")?;
    verify_control_challenge_proof(token, &nonce, &body)?;
    Ok(true)
}

#[derive(Debug, Deserialize, Serialize)]
struct SettingsPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    onboarding_completed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_discover_local_models: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    providing_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    public_consume_enabled: Option<bool>,
    /// Lets other apps on this computer choose Public Pool models. Off unless
    /// explicitly enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public_consume_apps_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    public_donate_enabled: Option<bool>,
    /// Advertise this coordinator's pooled cluster model on the Public Pool
    /// as one whole-model provider. Off unless explicitly enabled; strangers
    /// only ever reach the coordinator, never `ggml-rpc` helpers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public_donate_cluster_models: Option<bool>,
    /// Operator approval for Bridged Local Studio capabilities their
    /// licence marks shareable to reach the Public Pool. The bridge token
    /// alone can't publish anything. Off unless explicitly enabled, and only
    /// ever sent when set: older daemons refuse fields they don't know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public_donate_bridged_capabilities: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    manual_pause: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_pause_on_battery: Option<bool>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    thermal_limit_c: Option<Option<f32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cluster_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cluster_rpc_peers: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    cluster_tensor_split: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    cluster_helper_budget_bytes: Option<Option<u64>>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    disk_budget_bytes: Option<Option<u64>>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    device_name: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peer_labels: Option<std::collections::BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cluster_auto_split: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cluster_spread_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cluster_pause_on_relayed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cluster_exclude_local: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cluster_gpu_order: Option<Vec<String>>,
    #[serde(skip_serializing)]
    chat_app_url: Option<String>,
    #[serde(skip_serializing)]
    llama_ctx_size: Option<u32>,
    #[serde(skip_serializing)]
    llama_kv_cache_q8: Option<bool>,
    #[serde(skip_serializing)]
    chat_max_output_tokens: Option<u32>,
    #[serde(skip_serializing)]
    chat_auto_compact: Option<bool>,
    #[serde(skip_serializing)]
    chat_image_tool_enabled: Option<bool>,
    #[serde(skip_serializing)]
    chat_sidebar_open: Option<bool>,
}

impl SettingsPatch {
    fn daemon_payload(&self) -> Result<Option<serde_json::Value>> {
        if let Some(Some(bytes)) = self.cluster_helper_budget_bytes {
            validate_helper_budget_bytes(bytes)?;
        }
        if let Some(mode) = self.cluster_spread_mode.as_deref() {
            validate_cluster_spread_mode(mode)?;
        }
        let payload = serde_json::to_value(self)?;
        Ok(payload
            .as_object()
            .is_some_and(|fields| !fields.is_empty())
            .then_some(payload))
    }
}

#[tauri::command]
async fn get_telemetry(
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    ctrl.api_get(&app, "/api/lucid/telemetry")
        .await
        .map_err(|e| e.to_string())
}

const TRAY_ICON_ID: &str = "lucid-tray";

#[cfg(any(not(target_os = "macos"), test))]
fn tray_icon_for_theme(theme: tauri::Theme) -> tauri::image::Image<'static> {
    match theme {
        tauri::Theme::Light => tauri::include_image!("icons/tray-template.png"),
        _ => tauri::include_image!("icons/tray-white.png"),
    }
}

fn set_macos_dock_regular(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    {
        let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
    }
}

fn should_start_hidden_in_menubar(onboarding_completed: bool, args: &[String]) -> bool {
    onboarding_completed && args.iter().any(|arg| arg == "--background")
}

fn hide_popover_window(app: &AppHandle) {
    if let Some(popover) = app.get_webview_window("popover") {
        let _ = popover.hide();
    }
}

fn show_main_window(app: &AppHandle, action: Option<&str>) {
    hide_popover_window(app);
    set_macos_dock_regular(app);
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        if let Some(act) = action {
            let _ = app.emit_to("main", "lucid-popover-action", act);
        }
    }
}

fn current_app_theme(app: &AppHandle) -> ThemePreference {
    app.try_state::<Arc<AppController>>()
        .map(|ctrl| ctrl.current_theme())
        .unwrap_or_default()
}

fn apply_theme_to_window(window: &tauri::WebviewWindow, theme: ThemePreference) {
    let _ = window.set_theme(theme.to_tauri_theme());
}

fn apply_theme_to_all_windows(app: &AppHandle, theme: ThemePreference) {
    for label in ["main", "popover", "monitor"] {
        if let Some(window) = app.get_webview_window(label) {
            apply_theme_to_window(&window, theme);
        }
    }
    let _ = app.emit("lucid-theme-changed", theme);
}

fn allows_webview_navigation(url: &url::Url, debug_dev: bool, http_app_origin: bool) -> bool {
    // Wry's WebKit navigation callback includes subframes and supplies only a
    // URL, not frame identity. Permit the exact inert srcdoc preview document
    // used by RichMessage's scriptless, originless sandbox. WebView2 reports
    // top-level navigation only, so it needs no such exception.
    if !http_app_origin && url.as_str() == "about:srcdoc" {
        return true;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }

    // Tauri serves bundled assets via its custom protocol on macOS/Linux and
    // via a synthetic HTTP origin on Windows (useHttpsScheme is false).
    let bundled = if http_app_origin {
        url.scheme() == "http" && url.host_str() == Some("tauri.localhost") && url.port().is_none()
    } else {
        url.scheme() == "tauri" && url.host_str() == Some("localhost") && url.port().is_none()
    };
    bundled
        || (debug_dev
            && url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            && url.port() == Some(1420))
}

fn secure_webview_builder<'a>(
    builder: WebviewWindowBuilder<'a, tauri::Wry, AppHandle>,
) -> WebviewWindowBuilder<'a, tauri::Wry, AppHandle> {
    builder
        .on_navigation(|url| {
            allows_webview_navigation(
                url,
                cfg!(debug_assertions) && tauri::is_dev(),
                cfg!(windows),
            )
        })
        // Native, explicitly constructed monitor/popover windows are unaffected.
        .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
}

/// Remember whether Activity Monitor is open, and where when `docked` is given.
async fn save_monitor_state(ctrl: &AppController, open: bool, docked: Option<bool>) {
    let mut prefs = ctrl.prefs.lock().await;
    let docked = docked.unwrap_or(prefs.monitor_docked);
    if prefs.activity_monitor_open != open || prefs.monitor_docked != docked {
        prefs.activity_monitor_open = open;
        prefs.monitor_docked = docked;
        let _ = save_prefs(&ctrl.state_dir, &prefs);
    }
}

/// Open Activity Monitor where the user last had it: the main window's right
/// panel, or its own window.
fn show_monitor(app: &AppHandle, focus: bool) -> Result<()> {
    if focus {
        hide_popover_window(app);
    }
    let ctrl = app.state::<Arc<AppController>>().inner().clone();
    let docked = ctrl.monitor_geometry.read().is_ok_and(|g| g.docked);
    {
        let ctrl = ctrl.clone();
        tauri::async_runtime::spawn(async move { save_monitor_state(&ctrl, true, None).await });
    }
    if !docked {
        return show_or_create_monitor_window(app, focus);
    }
    if focus {
        show_main_window(app, None);
    }
    app.emit_to("main", "lucid-monitor-panel", true)?;
    Ok(())
}

fn show_or_create_monitor_window(app: &AppHandle, focus: bool) -> Result<()> {
    let ctrl = app.state::<Arc<AppController>>().inner().clone();
    let theme = current_app_theme(app);
    if let Some(existing) = app.get_webview_window("monitor") {
        apply_theme_to_window(&existing, theme);
        let _ = existing.show();
        let _ = existing.unminimize();
        if focus {
            let _ = existing.set_focus();
        }
        return Ok(());
    }
    let (saved_size, saved_pos) = ctrl
        .monitor_geometry
        .read()
        .map(|g| (g.size, g.position))
        .unwrap_or((None, None));
    let (init_w, init_h) =
        saved_size.unwrap_or((MONITOR_WINDOW_DEFAULT_WIDTH, MONITOR_WINDOW_DEFAULT_HEIGHT));
    let mut builder = secure_webview_builder(WebviewWindowBuilder::new(
        app,
        "monitor",
        WebviewUrl::App("index.html#monitor".into()),
    ))
    .title("LUCID Activity Monitor")
    .inner_size(f64::from(init_w), f64::from(init_h))
    .min_inner_size(
        f64::from(MONITOR_WINDOW_MIN_WIDTH),
        f64::from(MONITOR_WINDOW_MIN_HEIGHT),
    )
    .resizable(true)
    .minimizable(true)
    .maximizable(true)
    .always_on_top(false)
    .focused(focus);
    if let Some(native_theme) = theme.to_tauri_theme() {
        builder = builder.theme(Some(native_theme));
    }
    #[cfg(target_os = "macos")]
    {
        builder = builder
            .title_bar_style(tauri::TitleBarStyle::Transparent)
            .hidden_title(true)
            .accept_first_mouse(true);
    }
    let monitor_win = builder
        .build()
        .context("failed to open LUCID Activity Monitor window")?;
    if let Some((x, y)) = saved_pos {
        if window_position_visible(&monitor_win, x, y, init_w, init_h) {
            let _ =
                monitor_win.set_position(tauri::LogicalPosition::new(f64::from(x), f64::from(y)));
        }
    }
    let win_for_events = monitor_win.clone();
    let ctrl_for_events = ctrl.clone();
    let geom_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
    monitor_win.on_window_event(move |event| match event {
        WindowEvent::Resized(_) | WindowEvent::Moved(_) => {
            if !win_for_events.is_visible().unwrap_or(false)
                || win_for_events.is_minimized().unwrap_or(false)
            {
                return;
            }
            let scale = win_for_events.scale_factor().unwrap_or(1.0);
            let size = win_for_events
                .inner_size()
                .ok()
                .and_then(|p| logical_monitor_size(p.width, p.height, scale));
            let pos = win_for_events
                .outer_position()
                .ok()
                .and_then(|p| logical_window_position(p.x, p.y, scale));
            if size.is_none() && pos.is_none() {
                return;
            }
            if let Ok(mut cache) = ctrl_for_events.monitor_geometry.write() {
                if let Some(s) = size {
                    cache.size = Some(s);
                }
                if let Some(p) = pos {
                    cache.position = Some(p);
                }
            }
            let seq = geom_seq
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .wrapping_add(1);
            let seq_check = geom_seq.clone();
            let ctrl = ctrl_for_events.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_millis(350)).await;
                if seq_check.load(std::sync::atomic::Ordering::SeqCst) != seq {
                    return;
                }
                let mut prefs = ctrl.prefs.lock().await;
                let mut changed = false;
                if let Some((w, h)) = size {
                    if prefs.monitor_width != Some(w) || prefs.monitor_height != Some(h) {
                        prefs.monitor_width = Some(w);
                        prefs.monitor_height = Some(h);
                        changed = true;
                    }
                }
                if let Some((x, y)) = pos {
                    if prefs.monitor_x != Some(x) || prefs.monitor_y != Some(y) {
                        prefs.monitor_x = Some(x);
                        prefs.monitor_y = Some(y);
                        changed = true;
                    }
                }
                if changed {
                    let _ = save_prefs(&ctrl.state_dir, &prefs);
                }
            });
        }
        WindowEvent::CloseRequested { .. } => {
            let scale = win_for_events.scale_factor().unwrap_or(1.0);
            let visible = win_for_events.is_visible().unwrap_or(false)
                && !win_for_events.is_minimized().unwrap_or(false);
            let size = if visible {
                win_for_events
                    .inner_size()
                    .ok()
                    .and_then(|p| logical_monitor_size(p.width, p.height, scale))
            } else {
                None
            };
            let pos = if visible {
                win_for_events
                    .outer_position()
                    .ok()
                    .and_then(|p| logical_window_position(p.x, p.y, scale))
            } else {
                None
            };
            if let Ok(mut cache) = ctrl_for_events.monitor_geometry.write() {
                if let Some(s) = size {
                    cache.size = Some(s);
                }
                if let Some(p) = pos {
                    cache.position = Some(p);
                }
            }
            let exiting = ctrl_for_events
                .exiting
                .load(std::sync::atomic::Ordering::SeqCst);
            let ctrl = ctrl_for_events.clone();
            tauri::async_runtime::spawn(async move {
                let mut prefs = ctrl.prefs.lock().await;
                let mut changed = false;
                if !exiting && prefs.activity_monitor_open {
                    prefs.activity_monitor_open = false;
                    changed = true;
                }
                if let Some((w, h)) = size {
                    if prefs.monitor_width != Some(w) || prefs.monitor_height != Some(h) {
                        prefs.monitor_width = Some(w);
                        prefs.monitor_height = Some(h);
                        changed = true;
                    }
                }
                if let Some((x, y)) = pos {
                    if prefs.monitor_x != Some(x) || prefs.monitor_y != Some(y) {
                        prefs.monitor_x = Some(x);
                        prefs.monitor_y = Some(y);
                        changed = true;
                    }
                }
                if changed {
                    let _ = save_prefs(&ctrl.state_dir, &prefs);
                }
            });
        }
        _ => {}
    });
    Ok(())
}

// Visible card is 328x468; add a transparent gutter (16px sides, 6px top, 22px bottom)
// so CSS box-shadow renders smoothly around the rounded card with `.shadow(false)`.
const POPOVER_W: f64 = 360.0;
const POPOVER_H: f64 = 496.0;

fn ensure_popover_window(app: &AppHandle) -> Result<tauri::WebviewWindow> {
    let theme = current_app_theme(app);
    if let Some(existing) = app.get_webview_window("popover") {
        apply_theme_to_window(&existing, theme);
        return Ok(existing);
    }
    let mut builder = secure_webview_builder(WebviewWindowBuilder::new(
        app,
        "popover",
        WebviewUrl::App("index.html#popover".into()),
    ))
    .title("LUCID")
    .inner_size(POPOVER_W, POPOVER_H)
    .resizable(false)
    .decorations(false)
    .shadow(false)
    .transparent(true)
    .always_on_top(true)
    .skip_taskbar(true)
    .visible(false);
    if let Some(native_theme) = theme.to_tauri_theme() {
        builder = builder.theme(Some(native_theme));
    }

    let popover = builder
        .build()
        .context("failed to create LUCID menubar popover window")?;
    let popover_for_blur = popover.clone();
    popover.on_window_event(move |event| {
        if let WindowEvent::Focused(false) = event {
            let _ = popover_for_blur.hide();
        }
    });
    Ok(popover)
}

fn toggle_popover_window(app: &AppHandle, anchor: Option<PhysicalPosition<f64>>) -> Result<()> {
    let popover = ensure_popover_window(app)?;
    if popover.is_visible().unwrap_or(false) {
        let _ = popover.hide();
        return Ok(());
    }
    position_popover_window(&popover, anchor, POPOVER_W, POPOVER_H);
    let _ = popover.show();
    let _ = popover.set_focus();
    let _ = app.emit_to("popover", "lucid-popover-opened", ());
    Ok(())
}

fn position_popover_window(
    window: &tauri::WebviewWindow,
    anchor: Option<PhysicalPosition<f64>>,
    logical_w: f64,
    logical_h: f64,
) {
    let scale = window.scale_factor().unwrap_or(1.0);
    let phys_w = logical_w * scale;
    let phys_h = logical_h * scale;
    let monitor = window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| window.primary_monitor().ok().flatten());
    let (mon_x, mon_y, mon_w, mon_h) = if let Some(mon) = monitor {
        let pos = mon.position();
        let size = mon.size();
        (
            pos.x as f64,
            pos.y as f64,
            size.width as f64,
            size.height as f64,
        )
    } else {
        (0.0, 0.0, 1440.0 * scale, 900.0 * scale)
    };
    let margin = 12.0 * scale;
    let (raw_x, raw_y) = if let Some(pos) = anchor {
        let x = pos.x - (phys_w / 2.0);
        // On macOS tray is at the top; on Windows/Linux taskbar may be at the bottom.
        // Account for the 6px transparent top shadow gutter inside the popover frame.
        let y = if pos.y > mon_y + (mon_h / 2.0) {
            pos.y - phys_h + (10.0 * scale)
        } else {
            pos.y + (2.0 * scale)
        };
        (x, y)
    } else {
        (mon_x + mon_w - phys_w - margin, mon_y + (34.0 * scale))
    };
    let clamped_x = raw_x.clamp(mon_x + margin, (mon_x + mon_w - phys_w - margin).max(mon_x));
    let clamped_y = raw_y.clamp(mon_y + margin, (mon_y + mon_h - phys_h - margin).max(mon_y));
    let _ = window.set_position(PhysicalPosition::new(clamped_x as i32, clamped_y as i32));
}

fn node_onboarding_completed(state_dir: &Path) -> bool {
    let path = state_dir.join("node.toml");
    let Ok(contents) = fs::read_to_string(path) else {
        return false;
    };
    contents
        .lines()
        .map(str::trim)
        .any(|line| line == "onboarding_completed = true")
}

pub(crate) fn require_main_window(window: &tauri::WebviewWindow) -> Result<(), String> {
    if window.label() == "main" {
        Ok(())
    } else {
        Err("This command is only permitted from the main LUCID window.".to_string())
    }
}

fn require_control_window(window: &tauri::WebviewWindow) -> Result<(), String> {
    if matches!(window.label(), "main" | "popover") {
        Ok(())
    } else {
        Err("This command is only permitted from LUCID control windows.".to_string())
    }
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(any(target_os = "macos", test))]
fn macos_launch_agent_plist(exe_path: &Path) -> String {
    let escaped = xml_escape(&exe_path.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>net.phasebased.lucid</string>
  <key>ProgramArguments</key>
  <array>
    <string>{escaped}</string>
    <string>--background</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>LimitLoadToSessionType</key>
  <string>Aqua</string>
</dict>
</plist>
"#
    )
}

#[cfg(target_os = "macos")]
fn launch_agent_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context("could not resolve home directory")?;
    Ok(home
        .join("Library")
        .join("LaunchAgents")
        .join("net.phasebased.lucid.plist"))
}

#[cfg(target_os = "linux")]
fn linux_autostart_path() -> Result<PathBuf> {
    let cfg = dirs::config_dir().context("could not resolve config directory")?;
    Ok(cfg.join("autostart").join("lucid.desktop"))
}

fn is_launch_at_login_enabled() -> bool {
    #[cfg(target_os = "macos")]
    {
        launch_agent_path().is_ok_and(|p| p.is_file())
    }
    #[cfg(target_os = "linux")]
    {
        linux_autostart_path().is_ok_and(|p| p.is_file())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new(r"C:\Windows\System32\reg.exe");
        cmd.args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "LUCID",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
        cmd.status().is_ok_and(|s| s.success())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        false
    }
}

fn apply_launch_at_login(enabled: bool) -> Result<bool> {
    #[cfg(target_os = "macos")]
    {
        let path = launch_agent_path()?;
        if enabled {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let exe = std::env::current_exe().context("failed to resolve LUCID executable")?;
            fs::write(&path, macos_launch_agent_plist(&exe))?;
            Ok(true)
        } else {
            if path.exists() {
                fs::remove_file(&path)?;
            }
            Ok(false)
        }
    }
    #[cfg(target_os = "linux")]
    {
        let path = linux_autostart_path()?;
        if enabled {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let exe = std::env::current_exe().context("failed to resolve LUCID executable")?;
            let entry = format!(
                "[Desktop Entry]\nType=Application\nName=LUCID\nExec={}\nX-GNOME-Autostart-enabled=true\n",
                exe.display()
            );
            fs::write(&path, entry)?;
            Ok(true)
        } else {
            if path.exists() {
                fs::remove_file(&path)?;
            }
            Ok(false)
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let reg = r"C:\Windows\System32\reg.exe";
        if enabled {
            let exe = std::env::current_exe().context("failed to resolve LUCID executable")?;
            let mut cmd = std::process::Command::new(reg);
            cmd.args([
                "add",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "LUCID",
                "/t",
                "REG_SZ",
                "/d",
                &format!("\"{}\"", exe.display()),
                "/f",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
            let status = cmd.status()?;
            if !status.success() {
                bail!("failed to register LUCID Launch at Login");
            }
            Ok(true)
        } else {
            let mut cmd = std::process::Command::new(reg);
            cmd.args([
                "delete",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "LUCID",
                "/f",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
            let _ = cmd.status();
            Ok(false)
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = enabled;
        Ok(false)
    }
}

#[tauri::command]
async fn get_launch_at_login(window: tauri::WebviewWindow) -> Result<bool, String> {
    require_control_window(&window)?;
    Ok(is_launch_at_login_enabled())
}

#[tauri::command]
async fn set_launch_at_login(window: tauri::WebviewWindow, enabled: bool) -> Result<bool, String> {
    require_control_window(&window)?;
    apply_launch_at_login(enabled).map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_popover_state(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    require_control_window(&window)?;
    let (status_res, probe_res, cluster_res) = tokio::join!(
        tokio::time::timeout(
            Duration::from_millis(2500),
            ctrl.api_get(&app, "/api/lucid/status"),
        ),
        tokio::time::timeout(
            Duration::from_millis(1500),
            ctrl.api_get(&app, "/api/lucid/probe"),
        ),
        tokio::time::timeout(
            Duration::from_millis(1500),
            ctrl.api_get(&app, "/api/lucid/cluster?summary=1"),
        ),
    );
    let status = status_res
        .map_err(|_| "Timed out waiting for local LUCID status".to_string())?
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "status": status,
        "probe": probe_res.ok().and_then(|res| res.ok()),
        "cluster": cluster_res.ok().and_then(|res| res.ok()),
        "launch_at_login": is_launch_at_login_enabled(),
    }))
}

#[tauri::command]
async fn toggle_sharing(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    enabled: bool,
) -> Result<serde_json::Value, String> {
    require_control_window(&window)?;
    if enabled
        && configured_tor_socks5_proxy()
            .map_err(|e| e.to_string())?
            .is_some()
    {
        return Err(
            "Compute sharing is disabled while LUCID_TOR_SOCKS5 Join-Only mode is active."
                .to_string(),
        );
    }
    let _update = ctrl.settings_update.lock().await;
    let mut payload = serde_json::json!({
        "providing_enabled": enabled,
    });
    // Turning sharing ON explicitly resumes a paused node (including from the
    // menubar popover switch); turning sharing OFF never lifts a manual pause
    // and immediately disables cluster helper sharing.
    if enabled {
        payload["manual_pause"] = serde_json::json!(false);
    } else {
        payload["cluster_enabled"] = serde_json::json!(false);
    }
    let response = ctrl
        .api_post(
            &app,
            "/api/lucid/settings",
            payload,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    let mut needs_restart = settings_response_requires_restart(&response);
    if enabled {
        if let Ok(probe) = ctrl.api_get(&app, "/api/lucid/probe").await {
            let rt_status = probe
                .pointer("/runtime/status")
                .and_then(|v| v.as_str())
                .unwrap_or("not_installed");
            if rt_status != "ready" {
                let action = if rt_status == "detected_unpinned" {
                    "pin_detected"
                } else {
                    "download_pinned"
                };
                if ctrl
                    .api_post(
                        &app,
                        "/api/lucid/runtime/setup",
                        serde_json::json!({
                            "action": action,
                            "confirm_permission": true,
                        }),
                        Duration::from_secs(300),
                    )
                    .await
                    .is_ok()
                {
                    needs_restart = true;
                }
            }
        }
    }
    if needs_restart {
        ctrl.stop_daemon().await;
        let _ = ctrl.ensure_started(&app).await;
    }
    ctrl.api_get(&app, "/api/lucid/status")
        .await
        .map_err(|e| e.to_string())
}

#[derive(Debug, Deserialize)]
struct CompleteOnboardingArgs {
    sharing_enabled: bool,
    memory_budget_bytes: Option<u64>,
    disk_budget_bytes: Option<u64>,
    device_name: Option<String>,
    #[serde(default)]
    public_consume_enabled: Option<bool>,
}

fn onboarding_settings_payload(
    args: &CompleteOnboardingArgs,
    tor_active: bool,
) -> Result<serde_json::Value, String> {
    if args.sharing_enabled && tor_active {
        return Err(
            "Compute sharing is disabled while LUCID_TOR_SOCKS5 Join-Only mode is active."
                .to_string(),
        );
    }
    if args.public_consume_enabled == Some(true) && tor_active {
        return Err(
            "Public Community Pool is disabled while LUCID_TOR_SOCKS5 Join-Only mode is active."
                .to_string(),
        );
    }
    let mem_budget = if args.sharing_enabled {
        args.memory_budget_bytes.filter(|b| *b > 0)
    } else {
        None
    };
    let disk_budget = if args.sharing_enabled {
        args.disk_budget_bytes
    } else {
        Some(0)
    };
    let mut payload = serde_json::json!({
        "onboarding_completed": true,
        "providing_enabled": args.sharing_enabled,
        "cluster_enabled": args.sharing_enabled && mem_budget.is_some(),
        "cluster_auto_split": true,
        "cluster_helper_budget_bytes": mem_budget,
        "disk_budget_bytes": disk_budget,
        "device_name": args.device_name,
        "auto_pause_on_battery": true,
    });
    if let Some(public_consume) = args.public_consume_enabled {
        payload["public_consume_enabled"] = serde_json::json!(public_consume);
    }
    Ok(payload)
}

#[tauri::command]
async fn complete_onboarding(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    args: CompleteOnboardingArgs,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    let tor_active = configured_tor_socks5_proxy()
        .map_err(|e| e.to_string())?
        .is_some();
    if let Some(mem) = args.memory_budget_bytes {
        if mem > 0 {
            validate_helper_budget_bytes(mem).map_err(|e| e.to_string())?;
        }
    }
    let settings_payload = onboarding_settings_payload(&args, tor_active)?;
    let _update = ctrl.settings_update.lock().await;
    let response = ctrl
        .api_post(
            &app,
            "/api/lucid/settings",
            settings_payload,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;

    let mut needs_restart = settings_response_requires_restart(&response);
    if args.sharing_enabled {
        if let Ok(probe) = ctrl.api_get(&app, "/api/lucid/probe").await {
            let rt_status = probe
                .pointer("/runtime/status")
                .and_then(|v| v.as_str())
                .unwrap_or("not_installed");
            if rt_status != "ready" {
                let action = if rt_status == "detected_unpinned" {
                    "pin_detected"
                } else {
                    "download_pinned"
                };
                let _ = ctrl
                    .api_post(
                        &app,
                        "/api/lucid/runtime/setup",
                        serde_json::json!({
                            "action": action,
                            "confirm_permission": true,
                        }),
                        Duration::from_secs(300),
                    )
                    .await;
                needs_restart = true;
            }
        }
    }
    if needs_restart {
        ctrl.stop_daemon().await;
    }
    build_overview(&app, &ctrl).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn popover_action(
    window: tauri::WebviewWindow,
    app: AppHandle,
    action: String,
) -> Result<(), String> {
    require_control_window(&window)?;
    match action.as_str() {
        "open_main" => show_main_window(&app, None),
        "open_chat" => show_main_window(&app, Some("chat")),
        "open_pair" => show_main_window(&app, Some("pair")),
        "open_onboarding" => show_main_window(&app, Some("onboarding")),
        "open_settings" => show_main_window(&app, Some("settings")),
        "open_monitor" => {
            show_monitor(&app, true).map_err(|e| e.to_string())?;
        }
        "quit" => {
            if let Some(ctrl) = app.try_state::<Arc<AppController>>() {
                ctrl.exiting
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            app.exit(0);
        }
        other => return Err(format!("Unknown popover action: {other}")),
    }
    Ok(())
}

#[tauri::command]
async fn open_monitor_window(window: tauri::WebviewWindow, app: AppHandle) -> Result<(), String> {
    require_main_window(&window)?;
    show_monitor(&app, true).map_err(|e| e.to_string())
}

/// Whether the main window shows Activity Monitor as its right panel.
#[tauri::command]
async fn get_monitor_panel_open(
    window: tauri::WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<bool, String> {
    require_main_window(&window)?;
    let prefs = ctrl.prefs.lock().await;
    Ok(prefs.monitor_docked && prefs.activity_monitor_open)
}

#[tauri::command]
async fn close_monitor_panel(
    window: tauri::WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<(), String> {
    require_main_window(&window)?;
    save_monitor_state(&ctrl, false, None).await;
    Ok(())
}

/// Move Activity Monitor into the main window, or back to its own window.
#[tauri::command]
async fn set_monitor_docked(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    docked: bool,
) -> Result<(), String> {
    if window.label() != "main" && window.label() != "monitor" {
        return Err("Unauthorized window".to_string());
    }
    if !docked {
        // Open the window first: if that fails, the panel stays.
        show_or_create_monitor_window(&app, true).map_err(|e| e.to_string())?;
    }
    if let Ok(mut cache) = ctrl.monitor_geometry.write() {
        cache.docked = docked;
    }
    save_monitor_state(&ctrl, true, Some(docked)).await;
    app.emit_to("main", "lucid-monitor-panel", docked)
        .map_err(|e| e.to_string())?;
    if docked {
        show_main_window(&app, None);
        if let Some(monitor) = app.get_webview_window("monitor") {
            // Not `close`, which would record that the user closed the monitor.
            monitor.destroy().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[tauri::command]
async fn set_monitor_always_on_top(app: AppHandle, always_on_top: bool) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("monitor") {
        window
            .set_always_on_top(always_on_top)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn get_theme(ctrl: State<'_, Arc<AppController>>) -> ThemePreference {
    ctrl.current_theme()
}

#[tauri::command]
async fn set_theme(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    theme: ThemePreference,
) -> Result<ThemePreference, String> {
    require_main_window(&window)?;
    let next = {
        let mut guard = ctrl.prefs.lock().await;
        guard.theme = theme;
        guard.clone()
    };
    save_prefs(&ctrl.state_dir, &next).map_err(|e| e.to_string())?;
    ctrl.set_cached_theme(theme);
    apply_theme_to_all_windows(&app, theme);
    Ok(theme)
}

#[tauri::command]
async fn get_overview(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    let _update = ctrl.settings_update.lock().await;
    build_overview(&app, &ctrl).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn takeover_existing_engine(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    let _update = ctrl.settings_update.lock().await;
    ctrl.stop_daemon().await;
    if is_identity_lock_held(&ctrl.state_dir) {
        emit_boot_stage(&app, "engine", 16, "Stopping previous LUCID engine");
        let pids = find_conflicting_lucidd_pids(&ctrl.state_dir);
        for pid in pids {
            terminate_lucidd_pid(pid);
        }
        if !wait_for_identity_lock_release(&ctrl.state_dir, Duration::from_secs(4)).await {
            return Err(
                "Could not stop the other LUCID engine automatically. Quit the other LUCID window and try again."
                    .to_string(),
            );
        }
    }
    build_overview(&app, &ctrl).await.map_err(|e| e.to_string())
}

async fn build_overview(app: &AppHandle, ctrl: &AppController) -> Result<serde_json::Value> {
    let (port, _token) = ctrl.ensure_started(app).await?;
    let prefs = ctrl.prefs.lock().await.clone();
    let emit_steps = !ctrl
        .initial_boot_emitted
        .swap(true, std::sync::atomic::Ordering::AcqRel);

    let (status_res, probe_res, models_res, peers_res) = tokio::join!(
        ctrl.api_get(app, "/api/lucid/status"),
        async {
            let res = ctrl.api_get(app, "/api/lucid/probe").await;
            if emit_steps {
                emit_boot_stage(app, "models", 76, "Indexing models");
            }
            res
        },
        async {
            let res = ctrl.api_get(app, "/api/lucid/models").await;
            if emit_steps {
                emit_boot_stage(app, "circle", 88, "Syncing Trusted Circle");
            }
            res
        },
        async {
            let res = ctrl.api_get(app, "/api/lucid/peers").await;
            if emit_steps {
                emit_boot_stage(app, "ready", 96, "Finalizing workspace");
            }
            res
        },
    );

    let mut status = status_res?;
    if let Some(obj) = status.as_object_mut() {
        obj.insert("running".to_string(), serde_json::json!(true));
        obj.insert(
            "api_address".to_string(),
            serde_json::json!(format!("http://127.0.0.1:{port}")),
        );
        obj.insert(
            "chat_app_url".to_string(),
            serde_json::json!(prefs.chat_app_url),
        );
        obj.insert(
            "llama_ctx_size".to_string(),
            serde_json::json!(prefs.llama_ctx_size),
        );
        obj.insert(
            "llama_kv_cache_q8".to_string(),
            serde_json::json!(prefs.llama_kv_cache_q8),
        );
        obj.insert(
            "chat_max_output_tokens".to_string(),
            serde_json::json!(chat::effective_chat_output_tokens(
                prefs.chat_max_output_tokens,
                prefs.llama_ctx_size
            )),
        );
        obj.insert(
            "chat_auto_compact".to_string(),
            serde_json::json!(prefs.chat_auto_compact),
        );
        obj.insert(
            "chat_image_tool_enabled".to_string(),
            serde_json::json!(prefs.chat_image_tool_enabled),
        );
        obj.insert(
            "chat_sidebar_open".to_string(),
            serde_json::json!(prefs.chat_sidebar_open),
        );
        let (active_storage_dir, storage_is_custom) = prefs.effective_artifact_dir(&ctrl.state_dir);
        obj.insert(
            "model_storage_dir".to_string(),
            serde_json::json!(active_storage_dir.display().to_string()),
        );
        obj.insert(
            "model_storage_is_custom".to_string(),
            serde_json::json!(storage_is_custom),
        );
    }

    let models_json = models_res?;
    let peers_json = peers_res?;

    Ok(serde_json::json!({
        "status": status,
        "probe": probe_res.ok(),
        "models": models_json.get("models").cloned().unwrap_or_else(|| serde_json::json!([])),
        "model_dirs": models_json.get("model_dirs").cloned().unwrap_or_else(|| serde_json::json!([])),
        "pool": models_json.get("pool").cloned(),
        "peers": peers_json.get("peers").and_then(serde_json::Value::as_array),
        "enrolled_peers": peers_json
            .get("enrolled_peers")
            .and_then(serde_json::Value::as_array),
        "recent_joins": peers_json
            .get("recent_joins")
            .cloned()
            .unwrap_or_else(|| serde_json::json!([])),
    }))
}

#[tauri::command]
async fn refresh_probe(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    ctrl.api_post(
        &app,
        "/api/lucid/probe/refresh",
        serde_json::json!({}),
        Duration::from_secs(15),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn set_provide_permission(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    model_name: String,
    enable: bool,
    confirm_permission: bool,
    make_available_locally: Option<bool>,
    local_path: Option<String>,
    purge_storage: Option<bool>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    ctrl.api_post(
        &app,
        "/api/lucid/provide",
        serde_json::json!({
            "model_name": model_name,
            "enable": enable,
            "confirm_permission": confirm_permission,
            "make_available_locally": make_available_locally,
            "local_path": local_path,
            "purge_storage": purge_storage.unwrap_or(false),
        }),
        Duration::from_secs(120),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn pull_model(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    model: String,
    cid: Option<String>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    ctrl.api_post(
        &app,
        "/api/lucid/pull",
        serde_json::json!({
            "model": model,
            "cid": cid,
        }),
        Duration::from_secs(3600),
    )
    .await
    .map_err(|e| e.to_string())
}

/// Curated starter models are pinned and verified by lucidd; Desktop only
/// forwards ids. Fails closed in Tor Join-Only mode before any request.
fn require_starter_models_available(window: &tauri::WebviewWindow) -> Result<(), String> {
    require_main_window(window)?;
    if configured_tor_socks5_proxy()
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Err("Starter model downloads are disabled in Tor mode".to_string());
    }
    Ok(())
}

/// Syntactic id check only; lucidd owns the pinned catalog and rejects
/// unknown ids.
fn valid_starter_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b))
}

async fn starter_models_action(
    window: &tauri::WebviewWindow,
    app: &AppHandle,
    ctrl: &AppController,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    require_starter_models_available(window)?;
    ctrl.api_post(
        app,
        "/api/lucid/starter-models",
        payload,
        Duration::from_secs(120),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_starter_models(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    require_starter_models_available(&window)?;
    ctrl.api_get(&app, "/api/lucid/starter-models")
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn download_starter_model(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    id: String,
    verify_only: Option<bool>,
) -> Result<serde_json::Value, String> {
    if !valid_starter_model_id(&id) {
        return Err("Unknown starter model".to_string());
    }
    let verify_only = verify_only.unwrap_or(false);
    // The explicit Download click is the user's permission for downloading;
    // Finish Setup passes verify_only=true and never initiates a download.
    starter_models_action(
        &window,
        &app,
        &ctrl,
        serde_json::json!({
            "action": "download",
            "id": id,
            "confirm_permission": !verify_only,
            "verify_only": verify_only
        }),
    )
    .await
}

#[tauri::command]
async fn cancel_starter_model_download(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    starter_models_action(
        &window,
        &app,
        &ctrl,
        serde_json::json!({"action": "cancel"}),
    )
    .await
}

#[tauri::command]
async fn remove_starter_model(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    id: String,
) -> Result<serde_json::Value, String> {
    if !valid_starter_model_id(&id) {
        return Err("Unknown starter model".to_string());
    }
    starter_models_action(
        &window,
        &app,
        &ctrl,
        serde_json::json!({"action": "remove", "id": id}),
    )
    .await
}

#[tauri::command]
async fn activate_chat_model(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    model: String,
    local_only: bool,
    unload_others: Option<bool>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    ctrl.api_post(
        &app,
        "/api/lucid/models/activate",
        serde_json::json!({
            "model": model,
            "local_only": local_only,
            "unload_others": unload_others.unwrap_or(true),
        }),
        Duration::from_secs(900),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cancel_model_activation(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    if window.label() != "main" && window.label() != "monitor" {
        return Err("Unauthorized window".to_string());
    }
    ctrl.api_post(
        &app,
        "/api/lucid/models/cancel",
        serde_json::json!({}),
        Duration::from_secs(10),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn setup_runtime(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    action: String,
    confirm_permission: bool,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    ctrl.api_post(
        &app,
        "/api/lucid/runtime/setup",
        serde_json::json!({
            "action": action,
            "confirm_permission": confirm_permission,
        }),
        Duration::from_secs(360),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn add_model_folder(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    path: String,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    ctrl.api_post(
        &app,
        "/api/lucid/folders",
        serde_json::json!({ "action": "add", "path": path }),
        Duration::from_secs(15),
    )
    .await
    .map_err(|e| e.to_string())?;
    build_overview(&app, &ctrl).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn remove_model_folder(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    path: String,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    ctrl.api_post(
        &app,
        "/api/lucid/folders",
        serde_json::json!({ "action": "remove", "path": path }),
        Duration::from_secs(15),
    )
    .await
    .map_err(|e| e.to_string())?;
    build_overview(&app, &ctrl).await.map_err(|e| e.to_string())
}

fn validate_model_storage_dir(path: &Path) -> Result<PathBuf> {
    if !path.is_dir() {
        bail!("Selected model storage folder does not exist or is not a directory.");
    }
    let canonical = path
        .canonicalize()
        .context("Failed to resolve selected model storage folder.")?;
    if canonical.parent().is_none() {
        bail!("Please choose a folder inside a drive rather than the filesystem root.");
    }
    #[cfg(unix)]
    {
        let forbidden = [
            "/System",
            "/Library/System",
            "/usr",
            "/bin",
            "/sbin",
            "/etc",
            "/var",
            "/dev",
            "/proc",
            "/sys",
        ];
        for prefix in forbidden {
            if canonical == Path::new(prefix) || canonical.starts_with(prefix) {
                bail!("System directories cannot be used for model storage.");
            }
        }
    }
    #[cfg(windows)]
    {
        let lower = canonical.to_string_lossy().to_ascii_lowercase();
        for forbidden in ["\\windows", "\\program files", "\\programdata"] {
            if lower.contains(forbidden) {
                bail!("System directories cannot be used for model storage.");
            }
        }
    }
    let probe = canonical.join(format!(
        ".lucid-write-probe-{}",
        uuid::Uuid::new_v4().simple()
    ));
    fs::write(&probe, b"ok")
        .context("Selected folder is not writable. Choose a writable folder or drive.")?;
    let _ = fs::remove_file(&probe);
    Ok(canonical)
}

#[tauri::command]
async fn choose_model_storage_dir(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<Option<serde_json::Value>, String> {
    require_main_window(&window)?;
    let dialog_app = app.clone();
    let picked = tokio::task::spawn_blocking(move || {
        use tauri_plugin_dialog::DialogExt;
        let Some(folder) = dialog_app
            .dialog()
            .file()
            .set_title("Choose Model Storage Folder")
            .blocking_pick_folder()
        else {
            return Ok::<Option<PathBuf>, anyhow::Error>(None);
        };
        let path = folder
            .into_path()
            .map_err(|_| anyhow!("Selected folder must be a local filesystem path."))?;
        Ok(Some(validate_model_storage_dir(&path)?))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    let Some(valid_dir) = picked else {
        return Ok(None);
    };

    let _update = ctrl.settings_update.lock().await;
    let mut next = ctrl.prefs.lock().await.clone();
    next.model_storage_dir = Some(valid_dir);
    let overview = ctrl
        .restart_with_prefs(next, || async {
            ctrl.stop_daemon().await;
            build_overview(&app, &ctrl).await
        })
        .await
        .map_err(|e| e.to_string())?;
    Ok(Some(overview))
}

#[tauri::command]
async fn reset_model_storage_dir(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    let _update = ctrl.settings_update.lock().await;
    let mut next = ctrl.prefs.lock().await.clone();
    next.model_storage_dir = None;
    ctrl.restart_with_prefs(next, || async {
        ctrl.stop_daemon().await;
        build_overview(&app, &ctrl).await
    })
    .await
    .map_err(|e| e.to_string())
}

fn settings_response_requires_restart(response: &serde_json::Value) -> bool {
    response.get("restart_required").and_then(|v| v.as_bool()) == Some(true)
}

const DONATION_EXTRA_NEEDS_DONATION: &str =
    "Turn on Contribute idle GPU to Public Pool before sharing pooled cluster models or bridged studio capabilities.";

impl SettingsPatch {
    /// Turns on something that is shared only through Public Pool donation.
    fn enables_donation_extra(&self) -> bool {
        self.public_donate_cluster_models == Some(true)
            || self.public_donate_bridged_capabilities == Some(true)
    }
}

/// Pooled cluster models and bridged studio capabilities are shared only
/// through Public Pool donation: a patch may turn either on only if donation
/// is on after it.
fn donation_extra_permitted(settings: &SettingsPatch, donating_now: bool) -> bool {
    !settings.enables_donation_extra() || settings.public_donate_enabled.unwrap_or(donating_now)
}

#[tauri::command]
async fn update_settings(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    settings: SettingsPatch,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    if (settings.public_donate_enabled == Some(true) || settings.enables_donation_extra())
        && configured_tor_socks5_proxy()
            .map_err(|e| e.to_string())?
            .is_some()
    {
        return Err(
            "Public pool donation is disabled while Tor SOCKS5 Join-Only mode is active."
                .to_string(),
        );
    }
    let context_size = settings
        .llama_ctx_size
        .map(validate_llama_ctx_size)
        .transpose()
        .map_err(|e| e.to_string())?;
    let chat_url = settings
        .chat_app_url
        .as_deref()
        .map(validate_chat_app_url)
        .transpose()
        .map_err(|e| e.to_string())?;
    let payload = settings.daemon_payload().map_err(|e| e.to_string())?;
    let _update = ctrl.settings_update.lock().await;
    if settings.enables_donation_extra() {
        // Read under the settings lock so a concurrent change cannot slip between.
        let donating_now = match settings.public_donate_enabled {
            Some(_) => false,
            None => ctrl
                .api_get(&app, "/api/lucid/status")
                .await
                .map_err(|e| e.to_string())?
                .get("public_donate_enabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        };
        if !donation_extra_permitted(&settings, donating_now) {
            return Err(DONATION_EXTRA_NEEDS_DONATION.to_string());
        }
    }
    // Validate the reply length against the window it will run with before
    // anything is applied, so a refusal leaves every setting unchanged.
    let output_tokens = match settings.chat_max_output_tokens {
        Some(tokens) => {
            let ctx = match context_size {
                Some(size) => size,
                None => ctrl.prefs.lock().await.llama_ctx_size,
            };
            Some(chat::validate_chat_output_tokens(tokens, ctx).map_err(|e| e.to_string())?)
        }
        None => None,
    };

    let daemon_restart = if let Some(payload) = payload {
        let response = ctrl
            .api_post(
                &app,
                "/api/lucid/settings",
                payload,
                Duration::from_secs(10),
            )
            .await
            .map_err(|e| e.to_string())?;
        settings_response_requires_restart(&response)
    } else {
        false
    };

    let mut next = ctrl.prefs.lock().await.clone();
    let prefs_restart = context_size.is_some_and(|size| size != next.llama_ctx_size)
        || settings
            .llama_kv_cache_q8
            .is_some_and(|q8| q8 != next.llama_kv_cache_q8);
    if let Some(size) = context_size {
        next.llama_ctx_size = size;
    }
    if let Some(q8) = settings.llama_kv_cache_q8 {
        next.llama_kv_cache_q8 = q8;
    }
    let update_chat_url = chat_url.is_some();
    if let Some(url) = chat_url {
        next.chat_app_url = url;
    }
    if let Some(tokens) = output_tokens {
        next.chat_max_output_tokens = tokens;
    }
    // A smaller context window can no longer offer the extended reply length.
    let clamped_output =
        chat::effective_chat_output_tokens(next.chat_max_output_tokens, next.llama_ctx_size);
    let output_changed = clamped_output != next.chat_max_output_tokens || output_tokens.is_some();
    next.chat_max_output_tokens = clamped_output;
    if let Some(auto_compact) = settings.chat_auto_compact {
        next.chat_auto_compact = auto_compact;
    }
    if let Some(image_tool) = settings.chat_image_tool_enabled {
        next.chat_image_tool_enabled = image_tool;
    }
    if let Some(sidebar_open) = settings.chat_sidebar_open {
        next.chat_sidebar_open = sidebar_open;
    }
    let save_local_prefs = update_chat_url
        || output_changed
        || settings.chat_auto_compact.is_some()
        || settings.chat_image_tool_enabled.is_some()
        || settings.chat_sidebar_open.is_some();

    let ov = if prefs_restart {
        let app = &app;
        let ctrl = ctrl.inner().as_ref();
        ctrl.restart_with_prefs(next, move || async move {
            ctrl.stop_daemon().await;
            build_overview(app, ctrl).await
        })
        .await
    } else {
        if save_local_prefs {
            save_prefs(&ctrl.state_dir, &next).map_err(|e| e.to_string())?;
            *ctrl.prefs.lock().await = next;
        }
        if daemon_restart {
            ctrl.stop_daemon().await;
        }
        build_overview(&app, &ctrl).await
    }
    .map_err(|e| e.to_string())?;
    Ok(ov
        .get("status")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({})))
}

/// Omitted `ttl_seconds` takes the daemon's default; omitted `mutual` is one-way.
fn invite_payload(ttl_seconds: Option<u64>, mutual: Option<bool>) -> serde_json::Value {
    let mut payload = serde_json::json!({ "mutual": mutual.unwrap_or(false) });
    if let Some(ttl_seconds) = ttl_seconds {
        payload["ttl_seconds"] = serde_json::json!(ttl_seconds);
    }
    payload
}

/// Granting the issuer access back needs this device's explicit consent.
fn join_payload(invitation: &str, accept_mutual: Option<bool>) -> serde_json::Value {
    serde_json::json!({
        "invitation": invitation,
        "accept_mutual": accept_mutual.unwrap_or(false),
    })
}

#[tauri::command]
async fn create_invite(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    ttl_seconds: Option<u64>,
    mutual: Option<bool>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    ctrl.api_post(
        &app,
        "/api/lucid/invite",
        invite_payload(ttl_seconds, mutual),
        Duration::from_secs(10),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn join_invite(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    invitation: String,
    accept_mutual: Option<bool>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    let clean = validate_invitation(&invitation).map_err(|e| e.to_string())?;
    ctrl.api_post(
        &app,
        "/api/lucid/join",
        join_payload(&clean, accept_mutual),
        Duration::from_secs(15),
    )
    .await
    .map_err(|e| e.to_string())
}

fn nearby_pair_path(discoverable: Option<bool>) -> &'static str {
    match discoverable {
        None => "/api/lucid/pair/nearby",
        Some(false) => "/api/lucid/pair/nearby?discoverable=0",
        Some(true) => "/api/lucid/pair/nearby?discoverable=1",
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum PairPost {
    Start {
        peer_id: String,
        mutual: bool,
    },
    Confirm {
        session_id: String,
        approve: bool,
        accept_mutual: bool,
    },
    CreateCode {
        mutual: bool,
    },
    JoinCode {
        code: String,
        accept_mutual: bool,
    },
    Cancel {
        session_id: String,
    },
}

impl PairPost {
    fn path(&self) -> &'static str {
        match self {
            Self::Start { .. } => "/api/lucid/pair/nearby/start",
            Self::Confirm { .. } => "/api/lucid/pair/confirm",
            Self::CreateCode { .. } => "/api/lucid/pair/code/create",
            Self::JoinCode { .. } => "/api/lucid/pair/code/join",
            Self::Cancel { .. } => "/api/lucid/pair/cancel",
        }
    }

    async fn send(
        self,
        window: &tauri::WebviewWindow,
        app: &AppHandle,
        ctrl: &AppController,
    ) -> Result<serde_json::Value, String> {
        require_main_window(window)?;
        let path = self.path();
        let payload = serde_json::to_value(self).map_err(|e| e.to_string())?;
        ctrl.api_post(app, path, payload, Duration::from_secs(25))
            .await
            .map_err(|e| e.to_string())
    }
}

#[tauri::command]
async fn list_nearby_peers(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    discoverable: Option<bool>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    ctrl.api_get(&app, nearby_pair_path(discoverable))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn start_nearby_pair(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    peer_id: String,
    mutual: bool,
) -> Result<serde_json::Value, String> {
    PairPost::Start { peer_id, mutual }
        .send(&window, &app, &ctrl)
        .await
}

#[tauri::command]
async fn get_pending_pairs(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    ctrl.api_get(&app, "/api/lucid/pair/pending")
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn confirm_pair(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    session_id: String,
    approve: bool,
    accept_mutual: bool,
) -> Result<serde_json::Value, String> {
    PairPost::Confirm {
        session_id,
        approve,
        accept_mutual,
    }
    .send(&window, &app, &ctrl)
    .await
}

#[tauri::command]
async fn create_pair_code(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    mutual: bool,
) -> Result<serde_json::Value, String> {
    PairPost::CreateCode { mutual }
        .send(&window, &app, &ctrl)
        .await
}

#[tauri::command]
async fn join_pair_code(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    code: String,
    accept_mutual: bool,
) -> Result<serde_json::Value, String> {
    PairPost::JoinCode {
        code,
        accept_mutual,
    }
    .send(&window, &app, &ctrl)
    .await
}

#[tauri::command]
async fn cancel_pair(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    session_id: String,
) -> Result<serde_json::Value, String> {
    PairPost::Cancel { session_id }
        .send(&window, &app, &ctrl)
        .await
}

/// Check an invitation before joining. Read-only on the daemon; a link that
/// fails local validation gets the same `{ valid: false, error }` shape.
#[tauri::command]
async fn inspect_invite(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    invitation: String,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    let clean = match validate_invitation(&invitation) {
        Ok(clean) => clean,
        Err(error) => return Ok(invalid_inspection(&error.to_string())),
    };
    ctrl.api_post(
        &app,
        "/api/lucid/invite/inspect",
        serde_json::json!({ "invitation": clean }),
        Duration::from_secs(5),
    )
    .await
    .map_err(|e| e.to_string())
}

fn invalid_inspection(error: &str) -> serde_json::Value {
    serde_json::json!({
        "valid": false,
        "error": error,
        "mutual": false,
        "expires_at": null,
        "issuer_fingerprint": null,
        "issuer_peer_id": null,
    })
}

const ABOUT_GITHUB_URL: &str = "https://github.com/msitarzewski/phase";
const ABOUT_DONATE_URL: &str = "https://github.com/sponsors/msitarzewski";
const ABOUT_WEBSITE_URL: &str = "https://msitarzewski.com";

fn resolve_about_link_url(key: &str) -> Result<&'static str> {
    match key {
        "github" => Ok(ABOUT_GITHUB_URL),
        "donate" => Ok(ABOUT_DONATE_URL),
        "website" => Ok(ABOUT_WEBSITE_URL),
        _ => bail!("Unsupported About link key."),
    }
}

#[tauri::command]
async fn open_about_link(window: tauri::WebviewWindow, key: String) -> Result<(), String> {
    require_main_window(&window)?;
    if configured_tor_socks5_proxy()
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Err("External links are disabled in Tor mode. Copy the URL instead.".to_string());
    }
    let url = resolve_about_link_url(key.trim()).map_err(|e| e.to_string())?;
    open::that_detached(url).map_err(|e| format!("Failed to open browser: {e}"))
}

#[tauri::command]
async fn open_chat(
    window: tauri::WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    model_id: String,
) -> Result<(), String> {
    require_main_window(&window)?;
    let prefs = ctrl.prefs.lock().await.clone();
    let target =
        build_chat_launch_url(&prefs.chat_app_url, &model_id).map_err(|e| e.to_string())?;
    open::that_detached(target).map_err(|e| e.to_string())
}

#[tauri::command]
async fn restart_daemon(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    ctrl.stop_daemon().await;
    build_overview(&app, &ctrl).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_cluster_status(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    let (status, trust_label) = ctrl
        .api_get_with_trust_label(&app, "/api/lucid/cluster")
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "status": status,
        "response_trust_label": trust_label,
    }))
}

#[tauri::command]
async fn preview_cluster_plan(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    ctrl.api_post(
        &app,
        "/api/lucid/cluster/plan",
        payload,
        Duration::from_secs(15),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn rebalance_cluster(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    ctrl.api_post(
        &app,
        "/api/lucid/cluster/rebalance",
        serde_json::json!({}),
        Duration::from_secs(30),
    )
    .await
    .map_err(|e| e.to_string())
}

/// Longest model name lucidd accepts (`normalize_model_alias`).
const MAX_PIN_MODEL_NAME_LEN: usize = 128;

/// Body for `POST /api/lucid/cluster/pin`, checked before it leaves the app.
/// lucidd validates again; this only keeps junk off the control socket.
fn cluster_pin_payload(model: &str, pinned: bool) -> Result<serde_json::Value> {
    let model = model.trim();
    if model.is_empty()
        || model.len() > MAX_PIN_MODEL_NAME_LEN
        || !model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
    {
        bail!("Invalid model name.");
    }
    Ok(serde_json::json!({ "model": model, "pinned": pinned }))
}

/// Keep a provided model warm in the cluster (or stop doing so).
#[tauri::command]
async fn set_cluster_model_pin(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    model: String,
    pinned: bool,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    let payload = cluster_pin_payload(&model, pinned).map_err(|e| e.to_string())?;
    ctrl.api_post(
        &app,
        "/api/lucid/cluster/pin",
        payload,
        Duration::from_secs(15),
    )
    .await
    .map_err(|e| e.to_string())
}

const UPDATE_REPO: &str = "msitarzewski/phase";
const MAX_UPDATE_META_BYTES: usize = 512 * 1024;
const MAX_UPDATE_SUMS_BYTES: usize = 128 * 1024;
const MAX_UPDATE_ARCHIVE_BYTES: u64 = 150 * 1024 * 1024;
const MAX_UPDATE_SIG_BYTES: usize = 1024;
/// Optional Ed25519 release-signing public key (64 hex characters), baked in
/// at build time. When present, every update requires `SHA256SUMS.txt.sig`
/// (raw 64 bytes, 128 hex characters, or base64) to verify against it before
/// any checksum is trusted. When absent, `SHA256SUMS.txt` is only same-origin.
const RELEASE_SUMS_ED25519_PUBKEY_HEX: Option<&str> =
    option_env!("LUCID_RELEASE_SUMS_ED25519_PUBKEY");

/// Where the trusted SHA-256 for an update package came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReleaseSumsProvenance {
    /// `SHA256SUMS.txt` verified against the embedded Ed25519 release key.
    Ed25519Signed,
    /// `SHA256SUMS.txt` downloaded from the same GitHub release as the
    /// package: it catches corruption, not a tampered release.
    UnsignedSameOrigin,
}

fn embedded_release_sums_pubkey() -> Option<&'static str> {
    RELEASE_SUMS_ED25519_PUBKEY_HEX
        .map(str::trim)
        .filter(|key| !key.is_empty())
}

fn decode_release_sums_signature(raw: &[u8]) -> Result<[u8; 64]> {
    if let Ok(sig) = <[u8; 64]>::try_from(raw) {
        return Ok(sig);
    }
    let text = std::str::from_utf8(raw)
        .context("SHA256SUMS.txt.sig is neither a raw signature nor text")?
        .trim();
    let bytes = if text.len() == 128 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        hex::decode(text).context("SHA256SUMS.txt.sig hex is invalid")?
    } else {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .context("SHA256SUMS.txt.sig is not hex or base64")?
    };
    <[u8; 64]>::try_from(bytes.as_slice())
        .map_err(|_| anyhow!("SHA256SUMS.txt.sig must hold exactly one 64-byte Ed25519 signature"))
}

/// Verify `SHA256SUMS.txt` against an Ed25519 release key (`pubkey_hex`, 32 bytes).
fn verify_release_sums_signature(sums: &[u8], sig_raw: &[u8], pubkey_hex: &str) -> Result<()> {
    let pubkey = hex::decode(pubkey_hex.trim()).context("embedded release key is not hex")?;
    if pubkey.len() != 32 {
        bail!("embedded release key must be a 32-byte Ed25519 public key");
    }
    let signature = decode_release_sums_signature(sig_raw)?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &pubkey)
        .verify(sums, &signature)
        .map_err(|_| anyhow!("SHA256SUMS.txt signature does not match the LUCID release key"))
}

/// The version an update package declares (from its file name or bundle)
/// must be the verified release, and that release must be strictly newer than
/// the running app, so an older signed build can never be installed as an update.
fn ensure_update_is_newer(
    current: &str,
    tag: &str,
    packaged_version: &str,
    what: &str,
) -> Result<()> {
    if !is_newer_desktop_release(current, tag) {
        bail!("refusing update: release {tag} is not newer than the running LUCID {current}");
    }
    let release =
        parse_update_semver(tag).ok_or_else(|| anyhow!("release tag {tag} is not a version"))?;
    let packaged = parse_update_semver(packaged_version).ok_or_else(|| {
        anyhow!("{what} does not declare a version; refusing a possible downgrade")
    })?;
    let core_matches = (packaged.major, packaged.minor, packaged.patch)
        == (release.major, release.minor, release.patch);
    let prerelease_matches =
        packaged.prerelease.is_none() || packaged.prerelease == release.prerelease;
    if !core_matches || !prerelease_matches {
        bail!(
            "{what} declares version {packaged_version}, not release {tag}; refusing a possible downgrade"
        );
    }
    Ok(())
}

/// The version segment of a release asset named `{prefix}{version}{suffix}`.
fn release_asset_version<'a>(asset_name: &'a str, prefix: &str, suffix: &str) -> &'a str {
    asset_name
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(suffix))
        .unwrap_or_default()
}

/// Operator-facing description of a downloaded (not auto-installed) package.
/// Only an Ed25519-signed checksum list is called verified.
#[cfg_attr(any(target_os = "macos", windows), allow(dead_code))]
fn downloaded_update_detail(
    provenance: ReleaseSumsProvenance,
    sha256: &str,
    saved_path: &str,
    linux: bool,
) -> String {
    let digest = &sha256[..sha256.len().min(16)];
    match (provenance, linux) {
        (ReleaseSumsProvenance::Ed25519Signed, true) => format!(
            "SHA-256 ({digest}) matched Ed25519-signed release checksums. Install with: sudo apt install \"{saved_path}\""
        ),
        (ReleaseSumsProvenance::UnsignedSameOrigin, true) => format!(
            "SHA-256 matched release checksums (unsigned on Linux — review before running sudo). SHA-256 {digest}…; install with: sudo apt install \"{saved_path}\""
        ),
        (ReleaseSumsProvenance::Ed25519Signed, false) => format!(
            "SHA-256 ({digest}) matched Ed25519-signed release checksums. Saved to {saved_path}"
        ),
        (ReleaseSumsProvenance::UnsignedSameOrigin, false) => format!(
            "SHA-256 matched release checksums (unsigned — review before running). SHA-256 {digest}…; saved to {saved_path}"
        ),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DesktopUpdateCheck {
    current_version: String,
    latest_tag: String,
    update_available: bool,
    prerelease: bool,
    release_url: String,
    asset_name: Option<String>,
    can_auto_install: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DesktopUpdateInstall {
    tag: String,
    asset_name: String,
    sha256: String,
    installed: bool,
    restart_required: bool,
    downloaded_path: Option<String>,
    detail: String,
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
}

fn desktop_update_asset_pattern() -> Result<(&'static str, &'static str, bool)> {
    desktop_asset_pattern_for(std::env::consts::OS, std::env::consts::ARCH)
}

fn desktop_asset_pattern_for(os: &str, arch: &str) -> Result<(&'static str, &'static str, bool)> {
    match (os, arch) {
        ("macos", "aarch64") => Ok(("LUCID-", "-aarch64-apple-darwin.zip", true)),
        ("macos", "x86_64") => Ok(("LUCID-", "-x86_64-apple-darwin.zip", true)),
        ("linux", "x86_64") => Ok(("LUCID_", "_amd64.deb", false)),
        ("linux", "aarch64") => Ok(("LUCID_", "_arm64.deb", false)),
        ("windows", "x86_64") => Ok(("LUCID-", "-x86_64-pc-windows-msvc-setup.exe", true)),
        (os, arch) => bail!("unsupported desktop update platform: {os}/{arch}"),
    }
}

fn validate_release_tag(tag: &str) -> Result<()> {
    let mut chars = tag.chars();
    let Some(first) = chars.next() else {
        bail!("release tag cannot be empty");
    };
    if !first.is_ascii_alphanumeric()
        || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        bail!("invalid release tag");
    }
    Ok(())
}

struct ParsedDesktopVersion {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<(String, u64)>,
}

fn parse_update_semver(raw: &str) -> Option<ParsedDesktopVersion> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let (core, pre) = match trimmed.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (trimmed, None),
    };
    let mut nums = core.split('.');
    let major = nums.next()?.parse::<u64>().ok()?;
    let minor = nums.next()?.parse::<u64>().ok()?;
    let patch = nums.next()?.parse::<u64>().ok()?;
    if nums.next().is_some() {
        return None;
    }
    let prerelease = pre.map(|p| {
        let digits_start = p
            .char_indices()
            .find(|(_, c)| c.is_ascii_digit())
            .map(|(i, _)| i)
            .unwrap_or(p.len());
        let prefix = p[..digits_start].to_ascii_lowercase();
        let num = p[digits_start..].parse::<u64>().unwrap_or(0);
        (prefix, num)
    });
    Some(ParsedDesktopVersion {
        major,
        minor,
        patch,
        prerelease,
    })
}

fn is_newer_desktop_release(current: &str, latest_tag: &str) -> bool {
    let Some(cur) = parse_update_semver(current) else {
        return false;
    };
    let Some(lat) = parse_update_semver(latest_tag) else {
        return false;
    };
    let cur_core = (cur.major, cur.minor, cur.patch);
    let lat_core = (lat.major, lat.minor, lat.patch);
    if lat_core != cur_core {
        return lat_core > cur_core;
    }
    match (cur.prerelease, lat.prerelease) {
        (Some(c), Some(l)) => l > c,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => false,
    }
}

fn is_allowed_desktop_update_host(host: &str) -> bool {
    matches!(
        host,
        "github.com"
            | "api.github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
    )
}

fn build_desktop_update_client(timeout: Duration) -> Result<reqwest::Client> {
    let redirect = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many redirects during update download");
        }
        let url = attempt.url();
        let host = url.host_str().unwrap_or("");
        if url.scheme() != "https" || !is_allowed_desktop_update_host(host) {
            let origin = url.origin().ascii_serialization();
            return attempt.error(format!(
                "refusing update redirect to disallowed URL: {origin}"
            ));
        }
        attempt.follow()
    });
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(redirect)
        .user_agent("LUCID-Desktop-Updater")
        .build()
        .context("build update HTTP client")
}

fn desktop_current_version() -> &'static str {
    match option_env!("LUCID_RELEASE_TAG") {
        Some(tag) => tag,
        None => env!("CARGO_PKG_VERSION"),
    }
}

fn select_verified_sum_entry(sums: &str, prefix: &str, suffix: &str) -> Result<(String, String)> {
    let mut matches = Vec::new();
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(rest) = parts.next() else { continue };
        if parts.next().is_some() {
            continue;
        }
        let name = rest.strip_prefix('*').unwrap_or(rest);
        if hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && name.starts_with(prefix)
            && name.ends_with(suffix)
        {
            matches.push((name.to_string(), hash.to_ascii_lowercase()));
        }
    }
    if matches.len() != 1 {
        bail!(
            "expected exactly one {prefix}*{suffix} entry in SHA256SUMS.txt; found {}",
            matches.len()
        );
    }
    let (name, hash) = matches.remove(0);
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        || name.contains("..")
    {
        bail!("unsafe release asset filename in SHA256SUMS.txt");
    }
    Ok((name, hash))
}

async fn read_bounded_reqwest_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.context("read HTTP chunk")? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            bail!("HTTP response exceeded {max_bytes} byte limit");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn is_prerelease_desktop_tag(tag: &str) -> bool {
    tag.contains('-')
}

fn select_desktop_release(releases: Vec<GhRelease>, include_prerelease: bool) -> Result<GhRelease> {
    let release = releases
        .into_iter()
        .find(|r| {
            !r.draft
                && (include_prerelease
                    || (!r.prerelease && !is_prerelease_desktop_tag(&r.tag_name)))
        })
        .ok_or_else(|| {
            if include_prerelease {
                anyhow!("no published LUCID releases found")
            } else {
                anyhow!("no published stable LUCID releases found")
            }
        })?;
    validate_release_tag(&release.tag_name)?;
    Ok(release)
}

fn desktop_include_prereleases() -> bool {
    std::env::var("LUCID_UPDATE_CHANNEL").ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "prerelease" | "preview"
        )
    })
}

#[tauri::command]
async fn check_for_update(window: tauri::WebviewWindow) -> Result<DesktopUpdateCheck, String> {
    require_main_window(&window)?;
    check_for_update_inner().await.map_err(|e| e.to_string())
}

async fn check_for_update_inner() -> Result<DesktopUpdateCheck> {
    if configured_tor_socks5_proxy()?.is_some() {
        bail!(
            "Automatic update checks use clearnet GitHub HTTPS and are disabled while LUCID_TOR_SOCKS5 is active."
        );
    }
    let (prefix, suffix, can_auto_install) = desktop_update_asset_pattern()?;
    let client = build_desktop_update_client(Duration::from_secs(15))?;
    let include_prerelease = desktop_include_prereleases();
    let release = if include_prerelease {
        let resp = client
            .get(format!(
                "https://api.github.com/repos/{UPDATE_REPO}/releases?per_page=20"
            ))
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .context("reach GitHub Releases API")?;
        if !resp.status().is_success() {
            bail!("GitHub Releases returned HTTP {}", resp.status());
        }
        let bytes = read_bounded_reqwest_bytes(resp, MAX_UPDATE_META_BYTES).await?;
        let releases: Vec<GhRelease> =
            serde_json::from_slice(&bytes).context("parse GitHub Releases JSON")?;
        select_desktop_release(releases, true)?
    } else {
        let resp = client
            .get(format!(
                "https://api.github.com/repos/{UPDATE_REPO}/releases/latest"
            ))
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .context("reach GitHub Releases API")?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            bail!("no published stable LUCID releases found");
        }
        if !resp.status().is_success() {
            bail!("GitHub Releases returned HTTP {}", resp.status());
        }
        let bytes = read_bounded_reqwest_bytes(resp, MAX_UPDATE_META_BYTES).await?;
        let latest: GhRelease =
            serde_json::from_slice(&bytes).context("parse GitHub latest Release JSON")?;
        select_desktop_release(vec![latest], false)?
    };
    let asset_name = release
        .assets
        .iter()
        .find(|a| a.name.starts_with(prefix) && a.name.ends_with(suffix))
        .map(|a| a.name.clone());
    let current_version = desktop_current_version().to_string();
    let update_available = is_newer_desktop_release(&current_version, &release.tag_name);
    let release_url = if release.html_url.starts_with("https://github.com/") {
        release.html_url
    } else {
        format!(
            "https://github.com/{UPDATE_REPO}/releases/tag/{}",
            release.tag_name
        )
    };
    Ok(DesktopUpdateCheck {
        current_version,
        latest_tag: release.tag_name,
        update_available,
        prerelease: release.prerelease,
        release_url,
        asset_name,
        can_auto_install,
    })
}

#[tauri::command]
async fn install_update(
    window: tauri::WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    tag: String,
) -> Result<DesktopUpdateInstall, String> {
    require_main_window(&window)?;
    if ctrl
        .updating
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return Err("An update is already in progress.".to_string());
    }
    let res = install_update_inner(
        ctrl.inner(),
        &tag,
        #[cfg(windows)]
        window.app_handle(),
    )
    .await;
    if !res.as_ref().is_ok_and(|update| update.installed) {
        ctrl.updating
            .store(false, std::sync::atomic::Ordering::Release);
    }
    res.map_err(|e| e.to_string())
}

async fn install_update_inner(
    ctrl: &Arc<AppController>,
    requested_tag: &str,
    #[cfg(windows)] app: &AppHandle,
) -> Result<DesktopUpdateInstall> {
    validate_release_tag(requested_tag)?;
    // Re-run our own release check rather than trusting an arbitrary webview tag,
    // and refuse silent downgrades.
    let verified_check = check_for_update_inner().await?;
    if !verified_check.update_available {
        bail!(
            "already up to date (current {}, latest {})",
            verified_check.current_version,
            verified_check.latest_tag
        );
    }
    if verified_check.latest_tag != requested_tag {
        bail!(
            "requested tag {requested_tag} does not match latest verified release {}",
            verified_check.latest_tag
        );
    }
    let tag = verified_check.latest_tag.as_str();
    let (prefix, suffix, _) = desktop_update_asset_pattern()?;
    let base_url = format!("https://github.com/{UPDATE_REPO}/releases/download/{tag}");
    let client = build_desktop_update_client(Duration::from_secs(300))?;

    let sums_resp = client
        .get(format!("{base_url}/SHA256SUMS.txt"))
        .header("Accept", "application/octet-stream")
        .send()
        .await
        .context("download SHA256SUMS.txt")?;
    if !sums_resp.status().is_success() {
        bail!(
            "SHA256SUMS.txt download failed (HTTP {})",
            sums_resp.status()
        );
    }
    let sums_bytes = read_bounded_reqwest_bytes(sums_resp, MAX_UPDATE_SUMS_BYTES).await?;
    let provenance = if let Some(pubkey) = embedded_release_sums_pubkey() {
        let sig_resp = client
            .get(format!("{base_url}/SHA256SUMS.txt.sig"))
            .header("Accept", "application/octet-stream")
            .send()
            .await
            .context("download SHA256SUMS.txt.sig")?;
        if !sig_resp.status().is_success() {
            bail!(
                "SHA256SUMS.txt.sig download failed (HTTP {}); this build requires signed release checksums",
                sig_resp.status()
            );
        }
        let sig_bytes = read_bounded_reqwest_bytes(sig_resp, MAX_UPDATE_SIG_BYTES).await?;
        verify_release_sums_signature(&sums_bytes, &sig_bytes, pubkey)?;
        ReleaseSumsProvenance::Ed25519Signed
    } else {
        ReleaseSumsProvenance::UnsignedSameOrigin
    };
    let sums_text = String::from_utf8(sums_bytes).context("invalid UTF-8 in SHA256SUMS.txt")?;
    let (asset_name, expected_sha256) = select_verified_sum_entry(&sums_text, prefix, suffix)?;
    ensure_update_is_newer(
        &verified_check.current_version,
        tag,
        release_asset_version(&asset_name, prefix, suffix),
        &asset_name,
    )?;

    let temp_dir = std::env::temp_dir().join(format!(
        "lucid-desktop-update-{}",
        uuid::Uuid::new_v4().simple()
    ));
    ensure_private_dir(&temp_dir).context("create private update staging directory")?;
    let archive_path = temp_dir.join(&asset_name);

    let mut asset_resp = client
        .get(format!("{base_url}/{asset_name}"))
        .header("Accept", "application/octet-stream")
        .send()
        .await
        .with_context(|| format!("download {asset_name}"))?;
    if !asset_resp.status().is_success() {
        let _ = fs::remove_dir_all(&temp_dir);
        bail!(
            "download {asset_name} failed (HTTP {})",
            asset_resp.status()
        );
    }
    {
        use std::io::Write;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&archive_path)
            .context("create staged update file")?;
        let mut hasher = Sha256::new();
        let mut total: u64 = 0;
        while let Some(chunk) = asset_resp.chunk().await.context("read update archive")? {
            total = total.saturating_add(chunk.len() as u64);
            if total > MAX_UPDATE_ARCHIVE_BYTES {
                drop(file);
                let _ = fs::remove_dir_all(&temp_dir);
                bail!("update archive exceeded {MAX_UPDATE_ARCHIVE_BYTES} byte limit");
            }
            hasher.update(&chunk);
            file.write_all(&chunk).context("write update archive")?;
        }
        file.sync_all().context("sync staged update file")?;
        let actual_sha256 = hex::encode(hasher.finalize());
        if actual_sha256 != expected_sha256 {
            let _ = fs::remove_dir_all(&temp_dir);
            bail!(
                "SHA-256 mismatch for {asset_name}: expected {expected_sha256}, got {actual_sha256}"
            );
        }
    }

    // macOS and Windows additionally verify the platform code signature.
    #[cfg(any(target_os = "macos", windows))]
    let _ = provenance;

    #[cfg(target_os = "macos")]
    {
        let res = install_verified_macos_app(
            ctrl,
            &archive_path,
            &temp_dir,
            tag,
            &asset_name,
            &expected_sha256,
        )
        .await;
        let _ = fs::remove_dir_all(&temp_dir);
        res
    }

    #[cfg(windows)]
    {
        let result = install_verified_windows_app(
            ctrl,
            app,
            &archive_path,
            tag,
            &asset_name,
            &expected_sha256,
        )
        .await;
        let _ = fs::remove_dir_all(&temp_dir);
        result
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = ctrl;
        let dest_dir = dirs::download_dir().unwrap_or_else(|| ctrl.state_dir.join("updates"));
        fs::create_dir_all(&dest_dir).context("create downloads directory")?;
        let final_path = dest_dir.join(&asset_name);
        fs::copy(&archive_path, &final_path).context("save verified update package")?;
        let _ = fs::remove_dir_all(&temp_dir);
        let detail = downloaded_update_detail(
            provenance,
            &expected_sha256,
            &final_path.display().to_string(),
            cfg!(target_os = "linux"),
        );
        Ok(DesktopUpdateInstall {
            tag: tag.to_string(),
            asset_name,
            sha256: expected_sha256,
            installed: false,
            restart_required: false,
            downloaded_path: Some(final_path.display().to_string()),
            detail,
        })
    }
}

#[cfg(windows)]
fn windows_system_root() -> Result<PathBuf> {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    if !root.is_absolute() {
        bail!("SystemRoot must be an absolute Windows path");
    }
    Ok(root)
}

#[cfg(any(windows, test))]
const WINDOWS_VERIFY_INSTALLER: &str = r#"
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$sig = Get-AuthenticodeSignature -LiteralPath $env:LUCID_VERIFY_INSTALLER
if ($sig.Status -ne 'Valid' -or $null -eq $sig.SignerCertificate -or $null -eq $sig.TimeStamperCertificate) {
    throw "Installer requires a valid, timestamped Authenticode signature"
}
$eku = $sig.SignerCertificate.Extensions | Where-Object { $_.Oid.Value -eq '2.5.29.37' }
if ($null -eq $eku -or '1.3.6.1.5.5.7.3.3' -notin $eku.EnhancedKeyUsages.Value) {
    throw "Installer certificate lacks the Code Signing EKU"
}
if ([string]::IsNullOrWhiteSpace($env:LUCID_EXPECTED_PUBLISHER) -or
    $sig.SignerCertificate.Subject -cne $env:LUCID_EXPECTED_PUBLISHER) {
    throw "Installer publisher does not match the LUCID release signing profile"
}
$cur = Get-AuthenticodeSignature -LiteralPath $env:LUCID_CURRENT_EXE
if ($cur.Status -eq 'Valid' -and $null -ne $cur.SignerCertificate) {
    if ($sig.SignerCertificate.Subject -cne $cur.SignerCertificate.Subject) {
        throw "Installer publisher does not match the running LUCID executable"
    }
} else {
    throw "The running LUCID executable is unsigned or its signature could not be verified"
}

# WinVerifyTrust validated the signature and timestamp above. Confirm that the
# authenticated signer carries an RFC 3161 token, not a legacy countersignature.
Add-Type -AssemblyName System.Security
$reader = [IO.BinaryReader]::new([IO.File]::OpenRead($env:LUCID_VERIFY_INSTALLER))
try {
    $reader.BaseStream.Position = 0x3c
    $pe = [long]$reader.ReadUInt32()
    $reader.BaseStream.Position = $pe
    if ($reader.ReadUInt32() -ne 0x4550) { throw "Invalid installer PE header" }
    $optional = $pe + 24
    $reader.BaseStream.Position = $optional
    $magic = $reader.ReadUInt16()
    if ($magic -eq 0x10b) { $directories = $optional + 96 }
    elseif ($magic -eq 0x20b) { $directories = $optional + 112 }
    else { throw "Unsupported installer PE header" }
    $reader.BaseStream.Position = $directories + 32
    $offset = [long]$reader.ReadUInt32()
    $tableSize = [long]$reader.ReadUInt32()
    $end = $offset + $tableSize
    if ($offset -eq 0 -or $tableSize -gt 4194304 -or $end -gt $reader.BaseStream.Length) {
        throw "Invalid installer certificate table"
    }
    while ($offset + 8 -le $end) {
        $reader.BaseStream.Position = $offset
        $length = [long]$reader.ReadUInt32()
        $revision = $reader.ReadUInt16()
        $type = $reader.ReadUInt16()
        if ($length -le 8 -or $offset + $length -gt $end) { throw "Invalid installer certificate entry" }
        if ($revision -eq 0x200 -and $type -eq 2) {
            $cms = [Security.Cryptography.Pkcs.SignedCms]::new()
            $cms.Decode($reader.ReadBytes([int]($length - 8)))
            foreach ($signer in $cms.SignerInfos) {
                if ($null -eq $signer.Certificate -or
                    $signer.Certificate.Thumbprint -ne $sig.SignerCertificate.Thumbprint) { continue }
                foreach ($attribute in $signer.UnsignedAttributes) {
                    if ($attribute.Oid.Value -ne '1.3.6.1.4.1.311.3.3.1' -and
                        $attribute.Oid.Value -ne '1.2.840.113549.1.9.16.2.14') { continue }
                    foreach ($value in $attribute.Values) {
                        $timestamp = [Security.Cryptography.Pkcs.SignedCms]::new()
                        $timestamp.Decode($value.RawData)
                        if ($timestamp.ContentInfo.ContentType.Value -eq '1.2.840.113549.1.9.16.1.4') {
                            foreach ($tsa in $timestamp.SignerInfos) {
                                if ($null -ne $tsa.Certificate -and
                                    $tsa.Certificate.Thumbprint -eq $sig.TimeStamperCertificate.Thumbprint) {
                                    $timestamp.CheckSignature($true)
                                    exit 0
                                }
                            }
                        }
                    }
                }
            }
        }
        $offset += $length + ((8 - ($length % 8)) % 8)
    }
} finally { $reader.Dispose() }
throw "Installer lacks an RFC 3161 timestamp for its Authenticode signer"
"#;

/// Prints the signed installer's `ProductVersion` (Tauri's NSIS template sets
/// it to the app version). Read only after Authenticode verification, so the
/// version resource is covered by the publisher's signature.
#[cfg(any(windows, test))]
const WINDOWS_INSTALLER_PRODUCT_VERSION: &str = r#"
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$info = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($env:LUCID_VERIFY_INSTALLER)
if ([string]::IsNullOrWhiteSpace($info.ProductVersion)) {
    throw "Installer has no ProductVersion"
}
[Console]::Out.Write($info.ProductVersion.Trim())
"#;

#[cfg(windows)]
const WINDOWS_PRIVATE_UPDATE_DIRECTORY: &str = r#"
$ErrorActionPreference = 'Stop'
$path = $env:LUCID_UPDATE_DIR
$user = [Security.Principal.WindowsIdentity]::GetCurrent().User
$acl = [Security.AccessControl.DirectorySecurity]::new()
$acl.SetOwner($user)
$acl.SetAccessRuleProtection($true, $false)
$acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
    $user, 'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow'))
if ([IO.Directory]::Exists($path)) {
    if (([IO.File]::GetAttributes($path) -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Update staging directory cannot be a reparse point"
    }
    [IO.Directory]::SetAccessControl($path, $acl)
} else {
    [void][IO.Directory]::CreateDirectory($path, $acl)
}
"#;

#[cfg(any(windows, test))]
fn windows_powershell_command(root: &Path, script: &str) -> std::process::Command {
    let powershell_dir = root.join("System32").join("WindowsPowerShell").join("v1.0");
    let mut cmd = std::process::Command::new(powershell_dir.join("powershell.exe"));
    cmd.env_clear()
        .env("SystemRoot", root)
        .env("WINDIR", root)
        .env("PSModulePath", powershell_dir.join("Modules"));
    for key in ["USERPROFILE", "LOCALAPPDATA", "APPDATA", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        script,
    ]);
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[cfg(any(windows, test))]
fn windows_signature_command(
    root: &Path,
    installer: &Path,
    current_exe: &Path,
    publisher: &str,
) -> std::process::Command {
    let mut cmd = windows_powershell_command(root, WINDOWS_VERIFY_INSTALLER);
    cmd.env("LUCID_VERIFY_INSTALLER", installer)
        .env("LUCID_CURRENT_EXE", current_exe)
        .env("LUCID_EXPECTED_PUBLISHER", publisher);
    cmd
}

#[cfg(any(windows, test))]
fn windows_product_version_command(root: &Path, installer: &Path) -> std::process::Command {
    let mut cmd = windows_powershell_command(root, WINDOWS_INSTALLER_PRODUCT_VERSION);
    cmd.env("LUCID_VERIFY_INSTALLER", installer);
    cmd
}

/// Runs a PowerShell update helper and returns its standard output.
#[cfg(windows)]
async fn run_windows_update_helper(command: std::process::Command, action: &str) -> Result<String> {
    let mut command = Command::from(command);
    command.kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(45), command.output())
        .await
        .with_context(|| format!("{action} timed out"))?
        .with_context(|| format!("start PowerShell to {action}"))?;
    if !output.status.success() {
        bail!(
            "Could not {action}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(windows)]
async fn install_verified_windows_app(
    ctrl: &Arc<AppController>,
    app: &AppHandle,
    archive_path: &Path,
    tag: &str,
    asset_name: &str,
    sha256: &str,
) -> Result<DesktopUpdateInstall> {
    let publisher = option_env!("LUCID_WINDOWS_PUBLISHER_SUBJECT")
        .filter(|subject| !subject.trim().is_empty())
        .context("This build has no LUCID Windows release publisher pin")?;
    let state_dir = ctrl
        .state_dir
        .canonicalize()
        .context("resolve app state directory")?;
    let profile = dirs::data_local_dir()
        .context("resolve LocalAppData")?
        .canonicalize()
        .context("resolve LocalAppData directory")?;
    if !state_dir.starts_with(&profile) {
        bail!("Windows updates require the app state directory to be inside LocalAppData");
    }

    let root = windows_system_root()?;
    let updates = ctrl.state_dir.join("updates");
    let mut prepare = windows_powershell_command(&root, WINDOWS_PRIVATE_UPDATE_DIRECTORY);
    prepare.env("LUCID_UPDATE_DIR", &updates);
    run_windows_update_helper(prepare, "secure the update staging directory").await?;

    for entry in fs::read_dir(&updates)? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_file()
            && name
                .to_str()
                .is_some_and(|name| name.starts_with("LUCID-update-") && name.ends_with(".exe"))
        {
            if let Err(error) = fs::remove_file(entry.path()) {
                if error.kind() != std::io::ErrorKind::NotFound
                    && error.kind() != std::io::ErrorKind::PermissionDenied
                    && error.raw_os_error() != Some(32)
                // Windows sharing violation
                {
                    return Err(error).context("remove stale LUCID installer");
                }
            }
        }
    }

    let staged = updates.join(format!(
        "LUCID-update-{}.exe",
        uuid::Uuid::new_v4().simple()
    ));
    let result = async {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&staged)?;
        std::io::copy(&mut File::open(archive_path)?, &mut file)?;
        file.sync_all()?;
        drop(file);
        if sha256_file_hex(&staged)? != sha256 {
            bail!("SHA-256 mismatch for the persisted Windows installer");
        }
        let current = std::env::current_exe().context("resolve current LUCID executable")?;
        run_windows_update_helper(
            windows_signature_command(&root, &staged, &current, publisher),
            "verify the Windows installer signature",
        )
        .await?;
        // The signed version resource, not the release asset's name, decides
        // whether this is an upgrade: an older signed setup.exe is refused.
        let installer_version = run_windows_update_helper(
            windows_product_version_command(&root, &staged),
            "read the Windows installer version",
        )
        .await?;
        ensure_update_is_newer(
            desktop_current_version(),
            tag,
            &installer_version,
            "the LUCID installer in this update",
        )?;

        ctrl.stop_daemon().await;
        let mut installer = std::process::Command::new(&staged)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("launch verified LUCID NSIS installer")?;
        let ctrl = Arc::clone(ctrl);
        let app = app.clone();
        tokio::spawn(async move {
            match tokio::task::spawn_blocking(move || installer.wait()).await {
                Ok(Ok(status)) if !status.success() => {
                    ctrl.updating.store(false, std::sync::atomic::Ordering::SeqCst);
                    if let Err(error) = ctrl.ensure_started(&app).await {
                        eprintln!("LUCID could not restart the local engine after setup exited ({status}): {error}");
                    }
                }
                Ok(Ok(_)) => {}
                Ok(Err(error)) => eprintln!("LUCID could not wait for setup: {error}"),
                Err(error) => eprintln!("LUCID setup watcher stopped: {error}"),
            }
        });
        Ok(DesktopUpdateInstall {
            tag: tag.to_string(),
            asset_name: asset_name.to_string(),
            sha256: sha256.to_string(),
            installed: true,
            restart_required: true,
            downloaded_path: Some(staged.display().to_string()),
            detail: "Verified SHA-256 + Windows Authenticode signature. Complete the LUCID installer and reopen LUCID.".to_string(),
        })
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

/// `CFBundleShortVersionString` of an unpacked `.app` bundle.
#[cfg(target_os = "macos")]
fn read_app_bundle_short_version(app: &Path) -> Result<String> {
    let plist = app.join("Contents").join("Info.plist");
    let out = std::process::Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleShortVersionString", "raw", "-o", "-"])
        .arg(&plist)
        .stdin(Stdio::null())
        .output()
        .context("read the update bundle's version")?;
    if !out.status.success() {
        bail!("the LUCID.app in this update has no CFBundleShortVersionString");
    }
    let version = String::from_utf8(out.stdout)
        .context("the update bundle's version is not UTF-8")?
        .trim()
        .to_string();
    if version.is_empty() || version.len() > 64 {
        bail!("the LUCID.app in this update has an invalid version");
    }
    Ok(version)
}

/// Mach-O `cputype` values from `<mach/machine.h>`.
#[cfg(any(target_os = "macos", test))]
const MACHO_CPU_TYPE_X86_64: u32 = 0x0100_0007;
#[cfg(any(target_os = "macos", test))]
const MACHO_CPU_TYPE_ARM64: u32 = 0x0100_000c;

/// The Mach-O `cputype` a macOS build for `arch` must contain.
#[cfg(any(target_os = "macos", test))]
fn macho_cpu_type_for_arch(arch: &str) -> Result<u32> {
    match arch {
        "aarch64" => Ok(MACHO_CPU_TYPE_ARM64),
        "x86_64" => Ok(MACHO_CPU_TYPE_X86_64),
        other => bail!("unsupported macOS architecture: {other}"),
    }
}

/// Byte length of a complete `mach_header_64`.
#[cfg(any(target_os = "macos", test))]
const MACH_HEADER_64_LEN: u64 = 32;

/// Fill `buf` from `offset` of a `len`-byte image, refusing any read that
/// would run past the end of the image.
#[cfg(any(target_os = "macos", test))]
fn read_macho_bytes<R: Read + std::io::Seek>(
    image: &mut R,
    len: u64,
    offset: u64,
    buf: &mut [u8],
) -> Result<()> {
    if !offset
        .checked_add(buf.len() as u64)
        .is_some_and(|end| end <= len)
    {
        bail!("truncated Mach-O image");
    }
    image
        .seek(std::io::SeekFrom::Start(offset))
        .context("seek in Mach-O image")?;
    image.read_exact(buf).context("read Mach-O image")
}

/// The CPU type of the thin 64-bit little-endian Mach-O executable occupying
/// `size` bytes at `offset`: it must hold a complete `mach_header_64` of an
/// `MH_EXECUTE` image whose load commands fit inside it.
#[cfg(any(target_os = "macos", test))]
fn thin_macho_cpu_type<R: Read + std::io::Seek>(
    image: &mut R,
    len: u64,
    offset: u64,
    size: u64,
) -> Result<u32> {
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const MH_EXECUTE: u32 = 0x2;
    if size < MACH_HEADER_64_LEN {
        bail!("truncated mach_header_64");
    }
    let mut header = [0u8; MACH_HEADER_64_LEN as usize];
    read_macho_bytes(image, len, offset, &mut header)?;
    let field = |at: usize| {
        u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    if field(0) != MH_MAGIC_64 {
        bail!("not a 64-bit Mach-O executable");
    }
    if field(12) != MH_EXECUTE {
        bail!("not a Mach-O executable (file type {})", field(12));
    }
    if MACH_HEADER_64_LEN + u64::from(field(20)) > size {
        bail!("Mach-O load commands overrun the image");
    }
    Ok(field(4))
}

/// CPU types of a `len`-byte Mach-O executable image: the one type of a thin
/// 64-bit image, or every slice of a universal (fat) image in either byte
/// order. A fat table must lie wholly inside the file, every slice must be a
/// non-empty range past the table and inside the file, and every slice's own
/// header must be a complete 64-bit executable of the CPU type its table
/// entry declares. Anything else, including a Java class file (which shares
/// the fat magic), is rejected.
#[cfg(any(target_os = "macos", test))]
fn macho_cpu_types<R: Read + std::io::Seek>(image: &mut R, len: u64) -> Result<Vec<u32>> {
    const FAT_MAGIC: u32 = 0xcafe_babe;
    const FAT_CIGAM: u32 = 0xbeba_feca;
    const FAT_MAGIC_64: u32 = 0xcafe_babf;
    const FAT_CIGAM_64: u32 = 0xbfba_feca;
    const FAT_HEADER_LEN: u64 = 8;
    const MAX_FAT_SLICES: u32 = 8;

    let mut fat_header = [0u8; FAT_HEADER_LEN as usize];
    read_macho_bytes(image, len, 0, &mut fat_header[..4])?;
    let magic = u32::from_be_bytes([fat_header[0], fat_header[1], fat_header[2], fat_header[3]]);
    let (big_endian, wide) = match magic {
        FAT_MAGIC => (true, false),
        FAT_CIGAM => (false, false),
        FAT_MAGIC_64 => (true, true),
        FAT_CIGAM_64 => (false, true),
        _ => return Ok(vec![thin_macho_cpu_type(image, len, 0, len)?]),
    };
    let word = |b: &[u8]| {
        let bytes = [b[0], b[1], b[2], b[3]];
        if big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        }
    };
    let dword = |b: &[u8]| {
        let bytes = [b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]];
        if big_endian {
            u64::from_be_bytes(bytes)
        } else {
            u64::from_le_bytes(bytes)
        }
    };

    read_macho_bytes(image, len, 0, &mut fat_header)?;
    let slices = word(&fat_header[4..8]);
    if slices == 0 || slices > MAX_FAT_SLICES {
        bail!("not a universal Mach-O ({slices} slices)");
    }
    let entry_len: usize = if wide { 32 } else { 20 };
    let mut table = vec![0u8; slices as usize * entry_len];
    read_macho_bytes(image, len, FAT_HEADER_LEN, &mut table)
        .context("truncated universal Mach-O table")?;
    let table_end = FAT_HEADER_LEN + table.len() as u64;

    let mut cpu_types = Vec::with_capacity(slices as usize);
    for entry in table.chunks_exact(entry_len) {
        let declared = word(&entry[0..4]);
        let (offset, size) = if wide {
            (dword(&entry[8..16]), dword(&entry[16..24]))
        } else {
            (
                u64::from(word(&entry[8..12])),
                u64::from(word(&entry[12..16])),
            )
        };
        let inside_file = offset.checked_add(size).is_some_and(|end| end <= len);
        if offset < table_end || size == 0 || !inside_file {
            bail!("universal Mach-O slice at {offset} ({size} bytes) lies outside the file");
        }
        let actual = thin_macho_cpu_type(image, len, offset, size)
            .context("universal Mach-O slice is not a 64-bit executable")?;
        if actual != declared {
            bail!("universal Mach-O slice declares CPU type {declared:#x} but holds {actual:#x}");
        }
        cpu_types.push(declared);
    }
    Ok(cpu_types)
}

/// True for a regular (non-symlink) file with an execute bit set.
#[cfg(all(unix, any(target_os = "macos", test)))]
fn is_regular_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.file_type().is_file() && meta.permissions().mode() & 0o111 != 0
}

#[cfg(all(not(unix), test))]
fn is_regular_executable(meta: &fs::Metadata) -> bool {
    meta.file_type().is_file()
}

/// The staged bundle must hold the desktop binary and its `lucidd` sidecar
/// as regular, non-symlink executables in real (non-symlink) `Contents` and
/// `Contents/MacOS` directories, and every executable there must run
/// natively on this Mac's `arch`, so an Intel Mac never installs an Apple
/// Silicon build, or the reverse, even under a mislabeled release asset.
#[cfg(any(target_os = "macos", test))]
fn ensure_app_bundle_arch(app: &Path, arch: &str) -> Result<()> {
    const REQUIRED_EXECUTABLES: [&str; 2] = ["lucid-desktop", "lucidd"];
    let expected = macho_cpu_type_for_arch(arch)?;
    let contents = app.join("Contents");
    let macos_dir = contents.join("MacOS");
    for (dir, label) in [
        (app, "LUCID.app"),
        (contents.as_path(), "Contents"),
        (macos_dir.as_path(), "Contents/MacOS"),
    ] {
        let meta = fs::symlink_metadata(dir)
            .with_context(|| format!("the update bundle has no {label}"))?;
        if !meta.file_type().is_dir() {
            bail!("{label} in the update bundle is not a real directory");
        }
    }
    for name in REQUIRED_EXECUTABLES {
        let meta = fs::symlink_metadata(macos_dir.join(name)).with_context(|| {
            format!("the LUCID.app in this update has no Contents/MacOS/{name}")
        })?;
        if !is_regular_executable(&meta) {
            bail!("Contents/MacOS/{name} in this update is not a regular, non-symlink executable");
        }
    }
    for entry in fs::read_dir(&macos_dir).context("read the update bundle's Contents/MacOS")? {
        let path = entry
            .context("read the update bundle's Contents/MacOS")?
            .path();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !fs::symlink_metadata(&path)
            .with_context(|| format!("inspect {name} in the update bundle"))?
            .file_type()
            .is_file()
        {
            bail!("the LUCID.app in this update has a non-file entry {name:?} in Contents/MacOS");
        }
        let mut file =
            File::open(&path).with_context(|| format!("open {name} in the update bundle"))?;
        let len = file
            .metadata()
            .with_context(|| format!("inspect {name} in the update bundle"))?
            .len();
        let cpu_types = macho_cpu_types(&mut file, len)
            .with_context(|| format!("{name} in the update bundle is not a macOS executable"))?;
        if !cpu_types.contains(&expected) {
            bail!(
                "{name} in this update is not built for this Mac ({arch}); refusing to install another architecture's LUCID.app"
            );
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
async fn install_verified_macos_app(
    ctrl: &AppController,
    archive_path: &Path,
    temp_dir: &Path,
    tag: &str,
    asset_name: &str,
    sha256: &str,
) -> Result<DesktopUpdateInstall> {
    let exe = std::env::current_exe().context("resolve current app path")?;
    let current_app = exe
        .ancestors()
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("app"))
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            anyhow!(
                "LUCID is not running from a .app bundle; download the verified release from GitHub"
            )
        })?;
    let app_parent = current_app
        .parent()
        .ok_or_else(|| anyhow!("current .app bundle has no parent directory"))?;

    // Inspect zip entries before unpacking to block path traversal.
    let list_out = std::process::Command::new("/usr/bin/unzip")
        .arg("-Z1")
        .arg(archive_path)
        .output()
        .context("inspect macOS update zip")?;
    if !list_out.status.success() {
        bail!("failed to inspect macOS update zip");
    }
    for line in String::from_utf8_lossy(&list_out.stdout).lines() {
        let entry = line.trim();
        let norm = entry.replace('\\', "/");
        if entry.is_empty()
            || entry.contains('\0')
            || norm.starts_with('/')
            || (norm.len() >= 2 && norm.as_bytes()[1] == b':')
            || norm.split('/').any(|s| s == "..")
        {
            bail!("unsafe entry in macOS update archive: {entry:?}");
        }
    }

    let unpack_dir = temp_dir.join("unpack");
    ensure_private_dir(&unpack_dir)?;
    let unpack_status = std::process::Command::new("/usr/bin/ditto")
        .arg("-xk")
        .arg(archive_path)
        .arg(&unpack_dir)
        .status()
        .context("unpack verified macOS .app zip")?;
    if !unpack_status.success() {
        bail!("failed to unpack verified macOS .app zip");
    }
    let staged_app = unpack_dir.join("LUCID.app");
    let staged_meta = fs::symlink_metadata(&staged_app)
        .context("verified macOS update archive did not contain LUCID.app")?;
    if staged_meta.file_type().is_symlink() || !staged_meta.is_dir() {
        bail!("verified macOS update archive LUCID.app is not a real directory");
    }
    // A correctly signed but older LUCID.app must never replace this one.
    let bundle_version = read_app_bundle_short_version(&staged_app)?;
    ensure_update_is_newer(
        desktop_current_version(),
        tag,
        &bundle_version,
        "the LUCID.app in this update",
    )?;
    // Its executables must be this Mac's architecture (arm64 or x86_64).
    ensure_app_bundle_arch(&staged_app, std::env::consts::ARCH)?;

    let backup_app = app_parent.join(format!(
        ".LUCID.app.backup-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let staged_sibling =
        app_parent.join(format!(".LUCID.app.new-{}", uuid::Uuid::new_v4().simple()));
    let copy_status = std::process::Command::new("/usr/bin/ditto")
        .arg(&staged_app)
        .arg(&staged_sibling)
        .status()
        .context("stage verified LUCID.app beside current bundle")?;
    if !copy_status.success() {
        let _ = fs::remove_dir_all(&staged_sibling);
        bail!(
            "failed to stage LUCID.app (check write permissions on {})",
            app_parent.display()
        );
    }

    // Fail-closed macOS Developer ID + Team ID + bundle identifier + Gatekeeper check on
    // the FINAL staged sibling bundle (rejects ad-hoc and wrong-publisher apps).
    const DEV_ID_REQ: &str = r#"=identifier "net.phasebased.lucid" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = "7JQGQ7CRH8""#;
    let verify_status = std::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict", "-R", DEV_ID_REQ])
        .arg(&staged_sibling)
        .status()
        .context("verify macOS Developer ID code signature")?;
    if !verify_status.success() {
        let _ = fs::remove_dir_all(&staged_sibling);
        bail!("macOS Developer ID signature verification failed (ad-hoc or unsigned release rejected)");
    }
    let spctl_status = std::process::Command::new("/usr/sbin/spctl")
        .args(["-a", "-t", "exec", "-vv"])
        .arg(&staged_sibling)
        .status()
        .context("verify macOS Gatekeeper / notarization assessment")?;
    if !spctl_status.success() {
        let _ = fs::remove_dir_all(&staged_sibling);
        bail!("macOS Gatekeeper/notarization check failed; aborting update");
    }

    // Stop managed lucidd sidecar cleanly right before the atomic bundle swap.
    ctrl.stop_daemon().await;

    fs::rename(&current_app, &backup_app).context("back up existing LUCID.app")?;
    if let Err(err) = fs::rename(&staged_sibling, &current_app) {
        if let Err(rb_err) = fs::rename(&backup_app, &current_app) {
            bail!(
                "swap updated LUCID.app failed ({err}) and rollback from {} also failed ({rb_err})",
                backup_app.display()
            );
        }
        let _ = fs::remove_dir_all(&staged_sibling);
        return Err(err).context("swap updated LUCID.app into place");
    }
    let _ = fs::remove_dir_all(&backup_app);

    Ok(DesktopUpdateInstall {
        tag: tag.to_string(),
        asset_name: asset_name.to_string(),
        sha256: sha256.to_string(),
        installed: true,
        restart_required: true,
        downloaded_path: None,
        detail: format!(
            "Installed {tag} (SHA-256 + Apple Developer ID + Gatekeeper notarization verified). Quit and reopen LUCID to run the new version."
        ),
    })
}

fn resolve_state_dir() -> Result<PathBuf> {
    if let Ok(explicit) = std::env::var("LUCID_APP_STATE_DIR") {
        let p = PathBuf::from(explicit);
        if !p.is_absolute() {
            bail!("LUCID_APP_STATE_DIR must be an absolute path");
        }
        return Ok(p);
    }
    let base =
        dirs::data_local_dir().context("could not resolve platform application data directory")?;
    Ok(base.join("LUCID"))
}

fn sidecar_binary_name(exe_suffix: &str) -> String {
    format!("lucidd{exe_suffix}")
}

#[cfg(target_os = "macos")]
const SIDECAR_TEAM_REQ: &str = r#"=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = "7JQGQ7CRH8""#;

/// Fail-closed pre-spawn integrity check for the resolved `lucidd` sidecar.
/// Rejects world-writable binaries/directories on Unix, verifies against an
/// optional pinned `LUCID_DAEMON_SHA256` digest, and on macOS enforces matching
/// Team ID Developer ID signing whenever the host desktop executable is itself
/// Developer ID signed.
fn verify_sidecar_binary_integrity(binary: &Path) -> Result<String> {
    let meta = fs::symlink_metadata(binary)
        .with_context(|| format!("inspect sidecar binary {}", binary.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!(
            "refusing to launch non-regular or symlinked sidecar binary {}",
            binary.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        if mode & 0o002 != 0 {
            bail!(
                "refusing to launch world-writable sidecar binary {}",
                binary.display()
            );
        }
        if let Some(parent) = binary.parent() {
            if let Ok(parent_meta) = fs::metadata(parent) {
                let pmode = parent_meta.permissions().mode();
                if pmode & 0o002 != 0 && pmode & 0o1000 == 0 {
                    bail!(
                        "refusing to launch sidecar from world-writable directory {}",
                        parent.display()
                    );
                }
            }
        }
    }
    let actual_sha256 = sha256_file_hex(binary)?;
    if let Ok(expected) = std::env::var("LUCID_DAEMON_SHA256") {
        let trimmed = expected.trim().to_ascii_lowercase();
        if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("LUCID_DAEMON_SHA256 must be a 64-character hex SHA-256 digest");
        }
        if actual_sha256 != trimmed {
            bail!("sidecar SHA-256 mismatch: expected {trimmed}, got {actual_sha256}");
        }
    }
    #[cfg(target_os = "macos")]
    {
        // Inspect the host executable's own embedded Mach-O signature metadata
        // (TeamIdentifier + Developer ID Authority) rather than verifying the
        // whole .app bundle seal, so a tampered sibling sidecar cannot make
        // the host probe fail and skip the sidecar signature check.
        let self_signed_by_team = std::env::current_exe()
            .ok()
            .and_then(|exe| {
                std::process::Command::new("/usr/bin/codesign")
                    .args(["--display", "--verbose=2"])
                    .arg(&exe)
                    .output()
                    .ok()
            })
            .is_some_and(|out| {
                if !out.status.success() {
                    return false;
                }
                let info = String::from_utf8_lossy(&out.stderr);
                info.lines()
                    .any(|l| l.trim() == "TeamIdentifier=7JQGQ7CRH8")
                    && info
                        .lines()
                        .any(|l| l.trim().starts_with("Authority=Developer ID Application:"))
            });
        if self_signed_by_team {
            let sidecar_ok = std::process::Command::new("/usr/bin/codesign")
                .args(["--verify", "--strict", "-R", SIDECAR_TEAM_REQ])
                .arg(binary)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .context("verify macOS Developer ID signature on lucidd sidecar")?
                .success();
            if !sidecar_ok {
                bail!(
                    "refusing to launch sidecar {} that fails Developer ID Team 7JQGQ7CRH8 verification",
                    binary.display()
                );
            }
        }
    }
    Ok(actual_sha256)
}

fn accept_regular_sidecar_candidate(path: &Path, label: &str) -> Result<Option<PathBuf>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!(
                    "refusing to launch symlinked {label} binary {}",
                    path.display()
                );
            }
            if !meta.is_file() {
                return Ok(None);
            }
            let canon = path
                .canonicalize()
                .with_context(|| format!("failed to canonicalize {label}"))?;
            Ok(Some(canon))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("inspect {label} {}", path.display())),
    }
}

fn resolve_sidecar_binary(app: &AppHandle) -> Result<PathBuf> {
    let bin_name = sidecar_binary_name(std::env::consts::EXE_SUFFIX);
    if let Ok(override_path) = std::env::var("LUCID_DAEMON_PATH") {
        let p = PathBuf::from(override_path);
        if p.is_absolute() {
            if let Some(resolved) = accept_regular_sidecar_candidate(&p, "LUCID_DAEMON_PATH")? {
                return Ok(resolved);
            }
        }
    }
    // 1. Check sibling executable directory (Tauri bundled externalBin location).
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let direct = dir.join(&bin_name);
            if let Some(resolved) = accept_regular_sidecar_candidate(&direct, "sidecar")? {
                return Ok(resolved);
            }
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.file_name().and_then(|s| s.to_str()).is_some_and(|n| {
                        n.starts_with("lucidd-")
                            && n.ends_with(std::env::consts::EXE_SUFFIX)
                            && !n.ends_with(".d")
                            && !n.ends_with(".pdb")
                    }) {
                        if let Some(resolved) = accept_regular_sidecar_candidate(&path, "sidecar")?
                        {
                            return Ok(resolved);
                        }
                    }
                }
            }
        }
    }
    // 2. Check Tauri resource directory.
    if let Ok(res_dir) = app.path().resource_dir() {
        for dir in [res_dir.clone(), res_dir.join("binaries")] {
            let p = dir.join(&bin_name);
            if let Some(resolved) = accept_regular_sidecar_candidate(&p, "resource lucidd")? {
                return Ok(resolved);
            }
        }
    }
    #[cfg(unix)]
    let local_bin = dirs::home_dir().map(|home| home.join(".local/bin").join(&bin_name));
    #[cfg(windows)]
    let local_bin = dirs::data_local_dir().map(|dir| dir.join("LUCID").join("bin").join(&bin_name));
    #[cfg(not(any(unix, windows)))]
    let local_bin: Option<PathBuf> = None;
    if let Some(path) = local_bin {
        if let Some(resolved) = accept_regular_sidecar_candidate(&path, "local lucidd")? {
            return Ok(resolved);
        }
    }
    bail!("Bundled lucidd binary not found. Reinstall LUCID or set LUCID_DAEMON_PATH for development.")
}

fn choose_available_loopback_port(preferred: u16) -> Result<u16> {
    if preferred >= 1024 && TcpListener::bind(("127.0.0.1", preferred)).is_ok() {
        return Ok(preferred);
    }
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .context("failed to reserve an ephemeral loopback port")?;
    Ok(listener.local_addr()?.port())
}

/// Link forms that carry an invitation token; must match `lucidd`'s parser.
/// The web forms keep the token in the fragment, which is never sent to the
/// server, and nothing here fetches the link.
const INVITATION_LINK_PREFIXES: [&str; 4] = [
    "lucid://join/",
    "https://phasebased.net/join#",
    "https://phasebased.net/join/#",
    "https://phasebased.net/join.html#",
];

/// Accept any supported link form and return the canonical `lucid://join/`
/// link. The daemon still verifies the token's signature and expiry.
fn validate_invitation(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_INVITATION_LEN {
        bail!("Invitation is empty or exceeds maximum length.");
    }
    let Some(token) = INVITATION_LINK_PREFIXES
        .iter()
        .find_map(|prefix| trimmed.strip_prefix(prefix))
    else {
        bail!("Invitation must be a lucid://join/ or https://phasebased.net/join link.");
    };
    if token.is_empty()
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("Invitation link is incomplete or contains invalid characters.");
    }
    Ok(format!("lucid://join/{token}"))
}

fn validate_chat_app_url(raw: &str) -> Result<String> {
    let parsed = url::Url::parse(raw.trim()).context("Invalid chat app URL")?;
    match parsed.scheme() {
        "http" | "https" => {}
        _ => bail!("Chat app URL must use http:// or https://"),
    }
    if parsed.scheme() == "http" {
        match parsed.host_str() {
            Some("localhost" | "127.0.0.1" | "::1" | "[::1]") => {}
            _ => bail!("Unencrypted http:// chat URLs are only allowed on localhost"),
        }
    }
    Ok(parsed.to_string().trim_end_matches('/').to_string())
}

fn build_chat_launch_url(base: &str, model_id: &str) -> Result<String> {
    let clean_base = validate_chat_app_url(base)?;
    let mut parsed = url::Url::parse(&clean_base)?;
    parsed
        .query_pairs_mut()
        .append_pair("model", model_id.trim());
    Ok(parsed.to_string())
}

fn parse_tor_socks5_env(raw: Option<&str>) -> Result<Option<std::net::SocketAddr>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let addr: std::net::SocketAddr = trimmed.parse().with_context(|| {
        format!(
            "LUCID_TOR_SOCKS5 must be a loopback HOST:PORT socket address (e.g. 127.0.0.1:9050), got {trimmed:?}"
        )
    })?;
    if addr.port() == 0 {
        bail!("LUCID_TOR_SOCKS5 port must be non-zero");
    }
    if !addr.ip().is_loopback() {
        bail!("LUCID_TOR_SOCKS5 must point to a loopback address (127.0.0.1 or ::1), got {addr}");
    }
    Ok(Some(addr))
}

fn configured_tor_socks5_proxy() -> Result<Option<std::net::SocketAddr>> {
    let raw = std::env::var("LUCID_TOR_SOCKS5").ok();
    parse_tor_socks5_env(raw.as_deref())
}

fn parse_relay_override(raw: &str) -> Result<Vec<String>> {
    let list: Vec<String> =
        serde_json::from_str(raw).context("LUCID_RELAY_PEERS must be a JSON string array")?;
    if list.len() > 4 {
        bail!("LUCID_RELAY_PEERS allows at most 4 relay multiaddrs");
    }
    for entry in &list {
        if entry.len() > 512 || !entry.starts_with('/') || !entry.contains("/p2p/") {
            bail!("Invalid peer-pinned multiaddr in LUCID_RELAY_PEERS");
        }
    }
    Ok(list)
}

fn load_prefs(state_dir: &Path) -> DesktopPrefs {
    let path = state_dir.join("desktop-prefs.json");
    fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_prefs(state_dir: &Path, prefs: &DesktopPrefs) -> Result<()> {
    let path = state_dir.join("desktop-prefs.json");
    let bytes = serde_json::to_vec_pretty(prefs)?;
    write_private_file(&path, &bytes)
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        fs::create_dir_all(dir)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| anyhow!("missing parent dir"))?;
    ensure_private_dir(parent)?;
    let tmp = parent.join(format!(".tmp-{}", uuid::Uuid::new_v4().simple()));
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Prunes abandoned `control-*.token` files older than 24 hours inside
/// `state_dir` (never follows symlinks and never touches `keep_path`).
fn prune_stale_control_tokens(state_dir: &Path, keep_path: &Path) {
    let cutoff = Duration::from_secs(24 * 60 * 60);
    let Ok(entries) = fs::read_dir(state_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep_path {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("control-") && name.ends_with(".token")) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        if let Ok(modified) = meta.modified() {
            if modified.elapsed().is_ok_and(|age| age >= cutoff) {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn sha256_file_hex(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    // Match the Phase artifact store's hardware-accelerated streaming SHA-256
    // so importing multi-GB image checkpoints is practical even in dev builds.
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finish().as_ref()))
}

#[cfg(any(unix, test))]
fn validate_effective_uid(stdout: &[u8]) -> Result<()> {
    let uid = std::str::from_utf8(stdout).context("Invalid effective UID output")?;
    let uid = uid.strip_suffix('\n').unwrap_or(uid);
    if uid.is_empty() || !uid.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("Invalid effective UID output");
    }
    if uid.parse::<u32>().context("Invalid effective UID output")? == 0 {
        bail!("Refusing to run LUCID desktop as root. Run as your normal user account.");
    }
    Ok(())
}

fn refuse_root_execution() -> Result<()> {
    #[cfg(unix)]
    {
        // `id -u` (without -r) returns the effective UID. Neither USER nor
        // PATH is authoritative, and an unavailable/failed probe must not pass.
        let out = std::process::Command::new("/usr/bin/id")
            .arg("-u")
            .env_clear()
            .output()
            .context("Failed to determine effective UID")?;
        if !out.status.success() {
            bail!("Failed to determine effective UID");
        }
        validate_effective_uid(&out.stdout)?;
    }
    Ok(())
}

#[tauri::command]
async fn revoke_peer(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    peer_id: String,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    let trimmed = peer_id.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err("Invalid peer ID.".to_string());
    }
    ctrl.api_post(
        &app,
        "/api/lucid/peers/revoke",
        serde_json::json!({ "peer_id": trimmed }),
        Duration::from_secs(10),
    )
    .await
    .map_err(|e| e.to_string())
}

#[allow(unsafe_code)]
fn disable_core_dumps() {
    #[cfg(unix)]
    unsafe {
        let zero = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let _ = libc::setrlimit(libc::RLIMIT_CORE, &zero);
        #[cfg(target_os = "linux")]
        {
            let _ = libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    disable_core_dumps();
    if let Err(err) = refuse_root_execution() {
        eprintln!("ERROR: {err}");
        std::process::exit(1);
    }

    let state_dir = resolve_state_dir().expect("failed to resolve LUCID state directory");
    let launch_args: Vec<String> = std::env::args().collect();
    let start_in_menubar =
        should_start_hidden_in_menubar(node_onboarding_completed(&state_dir), &launch_args);
    let controller = Arc::new(AppController::new(state_dir).expect("failed to init LUCID state"));
    let ctrl_for_exit = controller.clone();
    let ctrl_for_boot = controller.clone();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_deep_link::init())
        .manage(controller)
        .setup(move |app| {
            // The configured main window has create=false so it cannot load
            // before these handlers are installed. Preserve all its settings.
            let main_config = app
                .config()
                .app
                .windows
                .iter()
                .find(|config| config.label == "main")
                .context("Missing main window configuration")?;
            let main_win_built = secure_webview_builder(WebviewWindowBuilder::from_config(
                app.handle(),
                main_config,
            )?)
            .build()?;

            let create_boot_usb_item = MenuItem::with_id(
                app,
                "menu_create_boot_usb",
                "Create Boot Image…",
                true,
                Some("CmdOrCtrl+Shift+B"),
            )?;
            let menu_settings_item =
                MenuItem::with_id(app, "menu_settings", "Settings…", true, Some("CmdOrCtrl+,"))?;
            let menu_about_item =
                MenuItem::with_id(app, "menu_about", "About LUCID", true, None::<&str>)?;
            let menu_monitor_item = MenuItem::with_id(
                app,
                "menu_monitor",
                "Activity Monitor",
                true,
                Some("CmdOrCtrl+Shift+M"),
            )?;
            let file_menu = Submenu::with_items(
                app,
                "File",
                true,
                &[
                    &create_boot_usb_item,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::close_window(app, None)?,
                ],
            )?;
            let edit_menu = Submenu::with_items(
                app,
                "Edit",
                true,
                &[
                    &PredefinedMenuItem::undo(app, None)?,
                    &PredefinedMenuItem::redo(app, None)?,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::cut(app, None)?,
                    &PredefinedMenuItem::copy(app, None)?,
                    &PredefinedMenuItem::paste(app, None)?,
                    &PredefinedMenuItem::select_all(app, None)?,
                ],
            )?;
            let window_menu = Submenu::with_items(
                app,
                "Window",
                true,
                &[
                    &PredefinedMenuItem::minimize(app, None)?,
                    &PredefinedMenuItem::maximize(app, None)?,
                    &PredefinedMenuItem::separator(app)?,
                    &menu_monitor_item,
                ],
            )?;
            #[cfg(target_os = "macos")]
            {
                let app_submenu = Submenu::with_items(
                    app,
                    "LUCID",
                    true,
                    &[
                        &menu_about_item,
                        &PredefinedMenuItem::separator(app)?,
                        &menu_settings_item,
                        &PredefinedMenuItem::separator(app)?,
                        &PredefinedMenuItem::hide(app, None)?,
                        &PredefinedMenuItem::hide_others(app, None)?,
                        &PredefinedMenuItem::show_all(app, None)?,
                        &PredefinedMenuItem::separator(app)?,
                        &PredefinedMenuItem::quit(app, None)?,
                    ],
                )?;
                let app_menu =
                    Menu::with_items(app, &[&app_submenu, &file_menu, &edit_menu, &window_menu])?;
                app.set_menu(app_menu)?;
            }
            #[cfg(not(target_os = "macos"))]
            {
                let help_menu = Submenu::with_items(
                    app,
                    "Help",
                    true,
                    &[&menu_settings_item, &menu_about_item],
                )?;
                let app_menu =
                    Menu::with_items(app, &[&file_menu, &edit_menu, &window_menu, &help_menu])?;
                main_win_built.set_menu(app_menu)?;
            }
            let _ = main_win_built;
            app.on_menu_event(|app, event| match event.id().as_ref() {
                "menu_create_boot_usb" => show_main_window(app, Some("create_boot_usb")),
                "menu_settings" => show_main_window(app, Some("settings")),
                "menu_about" => show_main_window(app, Some("about")),
                "menu_monitor" => {
                    let _ = show_monitor(app, true);
                }
                _ => {}
            });

            let open_item = MenuItem::with_id(app, "open", "Open LUCID", true, None::<&str>)?;
            let chat_item = MenuItem::with_id(app, "chat", "Open Chat", true, None::<&str>)?;
            let monitor_item =
                MenuItem::with_id(app, "monitor", "Activity Monitor", true, None::<&str>)?;
            let adjust_item = MenuItem::with_id(
                app,
                "onboarding",
                "Adjust Memory & Disk…",
                true,
                None::<&str>,
            )?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit LUCID", true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[
                    &open_item,
                    &chat_item,
                    &monitor_item,
                    &adjust_item,
                    &quit_item,
                ],
            )?;

            let mut tray = TrayIconBuilder::with_id(TRAY_ICON_ID)
                .menu(&menu)
                .show_menu_on_left_click(false)
                .tooltip("LUCID");
            #[cfg(target_os = "macos")]
            {
                tray = tray
                    .icon(tauri::include_image!("icons/tray-template.png"))
                    .icon_as_template(true);
            }
            #[cfg(not(target_os = "macos"))]
            {
                let initial_theme = app
                    .get_webview_window("main")
                    .and_then(|w| w.theme().ok())
                    .unwrap_or(tauri::Theme::Dark);
                tray = tray.icon(tray_icon_for_theme(initial_theme));
            }
            tray.on_menu_event(|app, event| match event.id.as_ref() {
                "open" => show_main_window(app, None),
                "chat" => show_main_window(app, Some("chat")),
                "onboarding" => show_main_window(app, Some("onboarding")),
                "monitor" => {
                    let _ = show_monitor(app, true);
                }
                "quit" => {
                    if let Some(ctrl) = app.try_state::<Arc<AppController>>() {
                        ctrl.exiting
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    app.exit(0);
                }
                _ => {}
            })
            .on_tray_icon_event(|tray, event| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    position,
                    ..
                } = event
                {
                    let _ = toggle_popover_window(tray.app_handle(), Some(position));
                }
            })
            .build(app)?;

            set_macos_dock_regular(app.handle());

            if let Some(main_win) = app.get_webview_window("main") {
                let (init_w, init_h) = ctrl_for_boot.initial_window_size.unwrap_or((1020, 680));
                if let Some((w, h)) = ctrl_for_boot.initial_window_size {
                    let _ = main_win.set_size(tauri::LogicalSize::new(f64::from(w), f64::from(h)));
                }
                if let Some((x, y)) = ctrl_for_boot.initial_window_position {
                    if window_position_visible(&main_win, x, y, init_w, init_h) {
                        let _ = main_win
                            .set_position(tauri::LogicalPosition::new(f64::from(x), f64::from(y)));
                    }
                }
                apply_theme_to_window(&main_win, current_app_theme(app.handle()));
                let win_for_events = main_win.clone();
                let ctrl_for_resize = ctrl_for_boot.clone();
                let geom_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
                #[cfg(not(target_os = "macos"))]
                let app_for_close = app.handle().clone();
                main_win.on_window_event(move |event| match event {
                    WindowEvent::Resized(_) | WindowEvent::Moved(_) => {
                        if !win_for_events.is_visible().unwrap_or(false)
                            || win_for_events.is_minimized().unwrap_or(false)
                        {
                            return;
                        }
                        let scale = win_for_events.scale_factor().unwrap_or(1.0);
                        let size = win_for_events
                            .inner_size()
                            .ok()
                            .and_then(|p| logical_window_size(p.width, p.height, scale));
                        let pos = win_for_events
                            .outer_position()
                            .ok()
                            .and_then(|p| logical_window_position(p.x, p.y, scale));
                        if size.is_none() && pos.is_none() {
                            return;
                        }
                        let seq = geom_seq
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                            .wrapping_add(1);
                        let seq_check = geom_seq.clone();
                        let ctrl = ctrl_for_resize.clone();
                        tauri::async_runtime::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(350)).await;
                            if seq_check.load(std::sync::atomic::Ordering::SeqCst) != seq {
                                return;
                            }
                            let mut prefs = ctrl.prefs.lock().await;
                            let mut changed = false;
                            if let Some((w, h)) = size {
                                if prefs.window_width != Some(w) || prefs.window_height != Some(h) {
                                    prefs.window_width = Some(w);
                                    prefs.window_height = Some(h);
                                    changed = true;
                                }
                            }
                            if let Some((x, y)) = pos {
                                if prefs.window_x != Some(x) || prefs.window_y != Some(y) {
                                    prefs.window_x = Some(x);
                                    prefs.window_y = Some(y);
                                    changed = true;
                                }
                            }
                            if changed {
                                let _ = save_prefs(&ctrl.state_dir, &prefs);
                            }
                        });
                    }
                    WindowEvent::CloseRequested { api, .. } => {
                        let visible = win_for_events.is_visible().unwrap_or(false)
                            && !win_for_events.is_minimized().unwrap_or(false);
                        if visible {
                            let scale = win_for_events.scale_factor().unwrap_or(1.0);
                            let size = win_for_events
                                .inner_size()
                                .ok()
                                .and_then(|p| logical_window_size(p.width, p.height, scale));
                            let pos = win_for_events
                                .outer_position()
                                .ok()
                                .and_then(|p| logical_window_position(p.x, p.y, scale));
                            if size.is_some() || pos.is_some() {
                                let ctrl = ctrl_for_resize.clone();
                                tauri::async_runtime::spawn(async move {
                                    let mut prefs = ctrl.prefs.lock().await;
                                    let mut changed = false;
                                    if let Some((w, h)) = size {
                                        if prefs.window_width != Some(w)
                                            || prefs.window_height != Some(h)
                                        {
                                            prefs.window_width = Some(w);
                                            prefs.window_height = Some(h);
                                            changed = true;
                                        }
                                    }
                                    if let Some((x, y)) = pos {
                                        if prefs.window_x != Some(x) || prefs.window_y != Some(y) {
                                            prefs.window_x = Some(x);
                                            prefs.window_y = Some(y);
                                            changed = true;
                                        }
                                    }
                                    if changed {
                                        let _ = save_prefs(&ctrl.state_dir, &prefs);
                                    }
                                });
                            }
                        }
                        api.prevent_close();
                        let _ = win_for_events.hide();
                    }
                    #[cfg(not(target_os = "macos"))]
                    WindowEvent::ThemeChanged(theme) => {
                        if let Some(tray) = app_for_close.tray_by_id(TRAY_ICON_ID) {
                            let _ = tray.set_icon(Some(tray_icon_for_theme(*theme)));
                        }
                    }
                    _ => {}
                });

                if start_in_menubar {
                    let _ = main_win.hide();
                } else {
                    if ctrl_for_boot.initial_activity_monitor_open {
                        let _ = show_monitor(app.handle(), false);
                    }
                    let _ = main_win.show();
                    let _ = main_win.set_focus();
                }
            }

            // Pre-warm the hidden menubar popover WebView so the very first click
            // opens with live status and device state already painted (0 ms flash).
            let _ = ensure_popover_window(app.handle());

            // Ensure the sandboxed `lucidd` sidecar boots immediately even when
            // starting quietly in the menubar (no main window visible yet).
            let boot_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if ctrl_for_boot.ensure_started(&boot_handle).await.is_ok() {
                    let _ = boot_handle.emit_to("popover", "lucid-popover-opened", ());
                }
            });

            let handle = app.handle().clone();
            app.deep_link().on_open_url(move |event| {
                for url in event.urls() {
                    if let Ok(invitation) = validate_invitation(url.as_str()) {
                        show_main_window(&handle, None);
                        let _ = handle.emit_to("main", "lucid-invitation", invitation);
                    }
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_overview,
            takeover_existing_engine,
            get_popover_state,
            toggle_sharing,
            complete_onboarding,
            popover_action,
            get_launch_at_login,
            set_launch_at_login,
            get_telemetry,
            open_monitor_window,
            get_monitor_panel_open,
            close_monitor_panel,
            set_monitor_docked,
            set_monitor_always_on_top,
            get_theme,
            set_theme,
            refresh_probe,
            set_provide_permission,
            pull_model,
            get_starter_models,
            download_starter_model,
            cancel_starter_model_download,
            remove_starter_model,
            activate_chat_model,
            cancel_model_activation,
            setup_runtime,
            add_model_folder,
            remove_model_folder,
            choose_model_storage_dir,
            reset_model_storage_dir,
            update_settings,
            create_invite,
            join_invite,
            inspect_invite,
            list_nearby_peers,
            start_nearby_pair,
            get_pending_pairs,
            confirm_pair,
            create_pair_code,
            join_pair_code,
            cancel_pair,
            open_about_link,
            open_chat,
            lumen::lumen_status,
            lumen::lumen_configure_runtime,
            lumen::lumen_configure_helper,
            lumen::lumen_share_images,
            lumen::lumen_import_model,
            lumen::lumen_download_model,
            lumen::lumen_cancel_download,
            lumen::lumen_set_budget,
            lumen::lumen_remove_model,
            lumen::lumen_export_png,
            lumen::lumen_pick_reference,
            lumen::lumen_generate,
            lumen::lumen_cancel,
            capabilities::list_capabilities,
            capabilities::invoke_capability,
            capabilities::cancel_capability,
            capabilities::save_capability_artifact,
            chat::send_chat_message,
            chat::cancel_chat_message,
            chat_store::get_chat_history_config,
            chat_store::set_chat_history_enabled,
            chat_store::list_chat_threads,
            chat_store::load_chat_thread,
            chat_store::save_chat_thread,
            chat_store::rename_chat_thread,
            chat_store::delete_chat_thread,
            chat_store::clear_chat_history,
            chat_store::list_chat_folders,
            chat_store::create_chat_folder,
            chat_store::rename_chat_folder,
            chat_store::delete_chat_folder,
            chat_store::move_chat_thread,
            tools_hub::get_tools_hub,
            tools_hub::update_builtin_tools,
            tools_hub::update_tool_approvals,
            tools_hub::update_system_prompt,
            tools_hub::save_skill,
            tools_hub::delete_skill,
            tools_hub::import_skill_file,
            tools_hub::save_mcp_server,
            tools_hub::delete_mcp_server,
            tools_hub::test_mcp_server,
            tools_hub::mcp_oauth::start_mcp_oauth,
            tools_hub::mcp_oauth::disconnect_mcp_oauth,
            tools_hub::detect_chromium_browsers,
            tools_hub::launch_chromium_browser,
            tools_hub::install_or_update_managed_node_runtime,
            tools_hub::remove_managed_node_runtime,
            tools_hub::discover_external_mcp_servers,
            tools_hub::execute_chat_tool,
            mcp_extensions::read_mcp_resource,
            mcp_extensions::get_mcp_prompt,
            mcp_mrtr::resume_mcp_tool_call,
            mcp_mrtr::discard_mcp_tool_call,
            restart_daemon,
            get_cluster_status,
            preview_cluster_plan,
            rebalance_cluster,
            set_cluster_model_pin,
            check_for_update,
            install_update,
            revoke_peer,
            usb_boot::discover_local_boot_images,
            usb_boot::list_boot_usb_drives,
            usb_boot::pick_boot_usb_image,
            usb_boot::download_verified_boot_image,
            usb_boot::inspect_boot_usb_image,
            usb_boot::write_boot_usb_image,
        ])
        .build(tauri::generate_context!())
        .expect("error while building LUCID desktop app");

    app.run(move |handle, event| match event {
        tauri::RunEvent::ExitRequested { .. } => {
            ctrl_for_exit
                .exiting
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        tauri::RunEvent::Exit => {
            ctrl_for_exit
                .exiting
                .store(true, std::sync::atomic::Ordering::SeqCst);
            tauri::async_runtime::block_on(async {
                lumen::stop_on_exit(&ctrl_for_exit.lumen_job).await;
                lumen::stop_on_exit(&ctrl_for_exit.capability_job).await;
                tools_hub::shutdown_all_mcp_sessions().await;
                ctrl_for_exit.stop_daemon().await;
            });
        }
        #[cfg(target_os = "macos")]
        tauri::RunEvent::Reopen {
            has_visible_windows,
            ..
        } => {
            if !has_visible_windows {
                show_main_window(handle, None);
            }
        }
        _ => {
            let _ = handle;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Accept one loopback HTTP request, hand its head to `respond`, and write
    /// back whatever it returns. Yields the raw request head.
    async fn serve_one_http(
        listener: tokio::net::TcpListener,
        respond: impl FnOnce(&str) -> Vec<u8> + Send + 'static,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if socket.read(&mut byte).await.unwrap() == 0 {
                break;
            }
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let reply = respond(&head);
        socket.write_all(&reply).await.unwrap();
        let _ = socket.shutdown().await;
        head
    }

    fn http_json(status: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn nonce_from_request(head: &str) -> String {
        let target = head.split_whitespace().nth(1).unwrap();
        target
            .split_once("?nonce=")
            .map(|(_, nonce)| nonce.to_string())
            .unwrap()
    }

    fn challenge_hmac(token: &str, nonce: &str) -> String {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, token.as_bytes());
        hex::encode(ring::hmac::sign(&key, control_challenge_message(nonce).as_bytes()).as_ref())
    }

    fn loopback_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    }

    #[test]
    fn control_challenge_proof_accepts_only_the_session_token_hmac() {
        let token = "a".repeat(64);
        let nonce = new_control_challenge_nonce().unwrap();
        assert_eq!(nonce.len(), 64);
        assert!(nonce
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(nonce, new_control_challenge_nonce().unwrap());

        let good = challenge_hmac(&token, &nonce);
        let body = |hmac: &str| serde_json::json!({ "hmac": hmac }).to_string();
        verify_control_challenge_proof(&token, &nonce, body(&good).as_bytes()).unwrap();

        // Wrong token, wrong nonce, wrong domain, wrong case, wrong length, junk.
        let other_token = challenge_hmac("b", &nonce);
        assert!(
            verify_control_challenge_proof(&token, &nonce, body(&other_token).as_bytes()).is_err()
        );
        let other_nonce = challenge_hmac(&token, &"0".repeat(64));
        assert!(
            verify_control_challenge_proof(&token, &nonce, body(&other_nonce).as_bytes()).is_err()
        );
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, token.as_bytes());
        let no_domain = hex::encode(ring::hmac::sign(&key, nonce.as_bytes()).as_ref());
        assert!(
            verify_control_challenge_proof(&token, &nonce, body(&no_domain).as_bytes()).is_err()
        );
        assert!(verify_control_challenge_proof(
            &token,
            &nonce,
            body(&good.to_ascii_uppercase()).as_bytes()
        )
        .is_err());
        assert!(
            verify_control_challenge_proof(&token, &nonce, body(&good[..62]).as_bytes()).is_err()
        );
        assert!(verify_control_challenge_proof(&token, &nonce, b"not json").is_err());
        assert!(verify_control_challenge_proof(&token, &nonce, b"{}").is_err());
    }

    #[tokio::test]
    async fn control_challenge_never_sends_the_token_and_refuses_an_impostor() {
        let token = "f".repeat(64);
        let http = loopback_client();

        // The real engine proves the token; the request never carries it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_token = token.clone();
        let server = tokio::spawn(serve_one_http(listener, move |head| {
            let nonce = nonce_from_request(head);
            http_json(
                "200 OK",
                &serde_json::json!({ "hmac": challenge_hmac(&server_token, &nonce) }).to_string(),
            )
        }));
        assert!(run_control_challenge(&http, port, &token).await.unwrap());
        let head = server.await.unwrap();
        assert!(head.starts_with(&format!("GET {CONTROL_CHALLENGE_PATH}?nonce=")));
        assert!(!head.to_ascii_lowercase().contains("authorization"));
        assert!(!head.contains(&token));

        // A squatter that answers but cannot prove the token is refused.
        for reply in [
            http_json(
                "200 OK",
                &serde_json::json!({ "hmac": "0".repeat(64) }).to_string(),
            ),
            http_json("404 Not Found", "{}"),
            http_json("200 OK", "{\"ok\":true}"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(serve_one_http(listener, move |_| reply));
            assert!(run_control_challenge(&http, port, &token).await.is_err());
            server.await.unwrap();
        }

        // Nothing listening yet: retry, not refuse.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);
        assert!(!run_control_challenge(&http, closed_port, &token)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn control_responses_are_bounded() {
        let http = loopback_client();
        let fetch = |port: u16| {
            let http = http.clone();
            async move {
                let resp = http
                    .get(format!("http://127.0.0.1:{port}/api/lucid/x"))
                    .send()
                    .await
                    .unwrap();
                read_bounded_control_json(resp, "/api/lucid/x", 64).await
            }
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve_one_http(listener, |_| {
            http_json("200 OK", "{\"a\":1}")
        }));
        assert_eq!(fetch(port).await.unwrap(), serde_json::json!({ "a": 1 }));
        server.await.unwrap();

        // Malformed JSON still reads as `{}`, as before.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve_one_http(listener, |_| http_json("200 OK", "nope")));
        assert_eq!(fetch(port).await.unwrap(), serde_json::json!({}));
        server.await.unwrap();

        // Declared and streamed oversize bodies are both refused.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let big = format!("{{\"a\":\"{}\"}}", "x".repeat(200));
        let server = tokio::spawn(serve_one_http(listener, move |_| http_json("200 OK", &big)));
        assert!(fetch(port).await.is_err());
        server.await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve_one_http(listener, |_| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{{\"a\":\"{}\"}}",
                "y".repeat(500)
            )
            .into_bytes()
        }));
        assert!(fetch(port).await.is_err());
        server.await.unwrap();
    }

    #[test]
    fn release_sums_signature_verifies_raw_hex_and_base64_and_rejects_tampering() {
        use base64::Engine as _;
        use ring::signature::KeyPair as _;
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let pubkey_hex = hex::encode(pair.public_key().as_ref());
        let sums = b"0123abcd  LUCID_0.3.3_amd64.deb\n";
        let sig = pair.sign(sums);

        let raw = sig.as_ref().to_vec();
        let hex_text = format!("{}\n", hex::encode(sig.as_ref()));
        let b64_text = format!(
            "{}\n",
            base64::engine::general_purpose::STANDARD.encode(sig.as_ref())
        );
        for encoded in [raw.clone(), hex_text.into_bytes(), b64_text.into_bytes()] {
            verify_release_sums_signature(sums, &encoded, &pubkey_hex).unwrap();
        }

        assert!(verify_release_sums_signature(b"tampered", &raw, &pubkey_hex).is_err());
        let other = ring::signature::Ed25519KeyPair::from_pkcs8(
            ring::signature::Ed25519KeyPair::generate_pkcs8(&rng)
                .unwrap()
                .as_ref(),
        )
        .unwrap();
        let other_hex = hex::encode(other.public_key().as_ref());
        assert!(verify_release_sums_signature(sums, &raw, &other_hex).is_err());
        assert!(verify_release_sums_signature(sums, &raw, "abcd").is_err());
        assert!(verify_release_sums_signature(sums, &raw[..63], &pubkey_hex).is_err());
        assert!(verify_release_sums_signature(sums, b"not a signature", &pubkey_hex).is_err());
    }

    #[test]
    fn update_version_guard_refuses_same_older_and_mismatched_packages() {
        for (os, arch, asset) in [
            ("macos", "aarch64", "LUCID-0.3.3-aarch64-apple-darwin.zip"),
            ("macos", "x86_64", "LUCID-0.3.3-x86_64-apple-darwin.zip"),
            ("linux", "x86_64", "LUCID_0.3.3_amd64.deb"),
            ("linux", "aarch64", "LUCID_0.3.3_arm64.deb"),
            (
                "windows",
                "x86_64",
                "LUCID-0.3.3-x86_64-pc-windows-msvc-setup.exe",
            ),
        ] {
            let (prefix, suffix, _) = desktop_asset_pattern_for(os, arch).unwrap();
            assert_eq!(release_asset_version(asset, prefix, suffix), "0.3.3");
            ensure_update_is_newer("0.3.2", "v0.3.3", "0.3.3", asset).unwrap();
        }
        assert_eq!(release_asset_version("other.zip", "LUCID-", "-x.zip"), "");

        // The release itself must be strictly newer.
        assert!(ensure_update_is_newer("0.3.3", "v0.3.3", "0.3.3", "pkg").is_err());
        assert!(ensure_update_is_newer("0.3.4", "v0.3.3", "0.3.3", "pkg").is_err());
        // An older (validly signed) package under a newer tag is a downgrade.
        assert!(ensure_update_is_newer("0.3.2", "v0.3.3", "0.3.1", "pkg").is_err());
        assert!(ensure_update_is_newer("0.3.2", "v0.3.3", "0.3.2", "pkg").is_err());
        assert!(ensure_update_is_newer("0.3.2", "v0.3.3", "", "pkg").is_err());
        assert!(ensure_update_is_newer("0.3.2", "v0.3.3", "garbage", "pkg").is_err());
        // Prerelease channels: a final release after its rc, packaged without a suffix.
        ensure_update_is_newer("v0.3.3-rc1", "v0.3.3", "0.3.3", "pkg").unwrap();
        ensure_update_is_newer("v0.3.3-rc1", "v0.3.3-rc2", "0.3.3", "pkg").unwrap();
        assert!(ensure_update_is_newer("v0.3.3-rc1", "v0.3.3-rc2", "0.3.3-rc1", "pkg").is_err());
    }

    #[test]
    fn downloaded_update_detail_never_calls_unsigned_checksums_verified() {
        let sha = "ab".repeat(32);
        let unsigned = downloaded_update_detail(
            ReleaseSumsProvenance::UnsignedSameOrigin,
            &sha,
            "/home/u/Downloads/LUCID_0.3.3_amd64.deb",
            true,
        );
        assert!(unsigned.starts_with(
            "SHA-256 matched release checksums (unsigned on Linux — review before running sudo)"
        ));
        assert!(unsigned.contains("sudo apt install \"/home/u/Downloads/LUCID_0.3.3_amd64.deb\""));
        assert!(!unsigned.to_ascii_lowercase().contains("verified"));

        let signed = downloaded_update_detail(
            ReleaseSumsProvenance::Ed25519Signed,
            &sha,
            "/tmp/x.deb",
            true,
        );
        assert!(signed.contains("Ed25519-signed release checksums"));
        let other = downloaded_update_detail(
            ReleaseSumsProvenance::UnsignedSameOrigin,
            &sha,
            "/tmp/x",
            false,
        );
        assert!(other.contains("unsigned"));
        assert!(!other.to_ascii_lowercase().contains("verified"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_update_reads_staged_bundle_version() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("LUCID.app");
        fs::create_dir_all(app.join("Contents")).unwrap();
        fs::write(
            app.join("Contents").join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>CFBundleShortVersionString</key><string>0.3.1</string></dict></plist>"#,
        )
        .unwrap();
        let version = read_app_bundle_short_version(&app).unwrap();
        assert_eq!(version, "0.3.1");
        // An older signed bundle under a newer release tag is refused.
        assert!(ensure_update_is_newer("0.3.2", "v0.3.3", &version, "LUCID.app").is_err());

        let missing = dir.path().join("Missing.app");
        assert!(read_app_bundle_short_version(&missing).is_err());
    }

    #[test]
    fn webview_policy_allows_only_platform_app_origin_and_debug_dev_origin() {
        for (http_app_origin, bundled) in [
            (false, "tauri://localhost/index.html#monitor"),
            (true, "http://tauri.localhost/index.html#popover"),
        ] {
            assert!(allows_webview_navigation(
                &url::Url::parse(bundled).unwrap(),
                false,
                http_app_origin,
            ));
            let dev_url = url::Url::parse("http://127.0.0.1:1420/index.html").unwrap();
            assert!(allows_webview_navigation(&dev_url, true, http_app_origin));
            assert!(!allows_webview_navigation(&dev_url, false, http_app_origin));
            for denied in [
                "https://example.com/",
                "http://localhost:1420/",
                "http://127.0.0.1:11435/",
                "http://192.168.1.1/",
                "http://tauri.localhost:1420/",
                "http://user@tauri.localhost/",
                "http://user:pass@127.0.0.1:1420/",
                "https://tauri.localhost/",
                "tauri://localhost:1420/",
                "tauri://user@localhost/",
                "tauri://other.localhost/",
                "file:///tmp/index.html",
                "data:text/plain,preview",
                "blob:https://example.com/id",
                "about:blank",
                "about:srcdoc?other",
                "lucid://join/example",
            ] {
                assert!(
                    !allows_webview_navigation(
                        &url::Url::parse(denied).unwrap(),
                        true,
                        http_app_origin
                    ),
                    "Unexpectedly allowed {denied}"
                );
            }
        }
        assert!(!allows_webview_navigation(
            &url::Url::parse("http://tauri.localhost/").unwrap(),
            true,
            false,
        ));
        assert!(!allows_webview_navigation(
            &url::Url::parse("tauri://localhost/").unwrap(),
            true,
            true,
        ));
    }

    #[test]
    fn webview_policy_preserves_only_exact_sandbox_preview_document_on_webkit() {
        let srcdoc = url::Url::parse("about:srcdoc").unwrap();
        assert!(allows_webview_navigation(&srcdoc, false, false));
        assert!(!allows_webview_navigation(&srcdoc, false, true));
    }

    #[test]
    fn desktop_config_requires_native_window_creation_and_has_no_opener_permission() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let windows = config["app"]["windows"].as_array().unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0]["label"], "main");
        assert_eq!(windows[0]["create"], false);
        assert_ne!(windows[0]["useHttpsScheme"], true);
        assert_eq!(config["build"]["devUrl"], "http://127.0.0.1:1420");
        let capability: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/default.json")).unwrap();
        let permissions = capability["permissions"].as_array().unwrap();
        assert_eq!(permissions, &["core:default", "dialog:allow-open"]);
    }

    #[test]
    fn effective_uid_validation_rejects_root_and_malformed_output() {
        for valid in [b"501\n".as_slice(), b"1000", b"4294967294\n"] {
            assert!(validate_effective_uid(valid).is_ok());
        }
        for invalid in [
            b"0\n".as_slice(),
            b"0000",
            b"",
            b"\n",
            b"-1",
            b"+1",
            b" 501",
            b"501\n1000\n",
            b"501\n\n",
            b"4294967296\n",
            b"\xff",
        ] {
            assert!(validate_effective_uid(invalid).is_err());
        }
    }

    #[test]
    fn validates_only_allowlisted_context_windows() {
        for size in ALLOWED_LLAMA_CTX_SIZES {
            assert_eq!(validate_llama_ctx_size(size).unwrap(), size);
        }
        for size in [0, 4096, 999999, u32::MAX] {
            assert!(validate_llama_ctx_size(size).is_err());
        }
    }

    #[test]
    fn desktop_prefs_load_legacy_and_corrupt_context_sizes() {
        let legacy = serde_json::json!({"api_port": 8080, "chat_app_url": "http://localhost:4000"});
        let prefs: DesktopPrefs = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(prefs.llama_ctx_size, 8192);
        assert!(!prefs.llama_kv_cache_q8);
        for value in [
            serde_json::json!(4096),
            serde_json::json!("bad"),
            serde_json::Value::Null,
        ] {
            let mut saved = legacy.clone();
            saved["llama_ctx_size"] = value;
            let prefs: DesktopPrefs = serde_json::from_value(saved).unwrap();
            assert_eq!(prefs.llama_ctx_size, 8192);
            assert_eq!(prefs.api_port, 8080);
            assert!(!prefs.llama_kv_cache_q8);
        }
        let mut saved = legacy;
        saved["llama_ctx_size"] = serde_json::json!(262144);
        saved["llama_kv_cache_q8"] = serde_json::json!(true);
        let prefs: DesktopPrefs = serde_json::from_value(saved).unwrap();
        assert_eq!(prefs.llama_ctx_size, 262144);
        assert!(prefs.llama_kv_cache_q8);
    }

    #[test]
    fn desktop_prefs_load_chat_limits_safely() {
        let legacy = serde_json::json!({"api_port": 8080, "chat_app_url": "http://localhost:4000"});
        let prefs: DesktopPrefs = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(prefs.chat_max_output_tokens, 4096);
        assert!(prefs.chat_auto_compact);
        assert!(prefs.chat_image_tool_enabled);
        for value in [
            serde_json::json!(0),
            serde_json::json!(3000),
            serde_json::json!(1_000_000),
            serde_json::json!("16384"),
            serde_json::Value::Null,
        ] {
            let mut saved = legacy.clone();
            saved["chat_max_output_tokens"] = value;
            let prefs: DesktopPrefs = serde_json::from_value(saved).unwrap();
            assert_eq!(prefs.chat_max_output_tokens, 4096);
            assert_eq!(prefs.api_port, 8080);
        }
        let mut saved = legacy;
        saved["chat_max_output_tokens"] = serde_json::json!(16384);
        saved["chat_auto_compact"] = serde_json::json!(false);
        saved["chat_image_tool_enabled"] = serde_json::json!(false);
        let prefs: DesktopPrefs = serde_json::from_value(saved).unwrap();
        assert_eq!(prefs.chat_max_output_tokens, 16384);
        assert!(!prefs.chat_auto_compact);
        assert!(!prefs.chat_image_tool_enabled);
        let round_trip: DesktopPrefs =
            serde_json::from_value(serde_json::to_value(&prefs).unwrap()).unwrap();
        assert_eq!(round_trip.chat_max_output_tokens, 16384);
        assert!(!round_trip.chat_auto_compact);
        assert!(!round_trip.chat_image_tool_enabled);
    }

    #[test]
    fn chat_settings_stay_desktop_local() {
        let patch: SettingsPatch = serde_json::from_value(serde_json::json!({
            "chat_max_output_tokens": 8192,
            "chat_auto_compact": false,
            "chat_image_tool_enabled": false,
            "chat_sidebar_open": false,
        }))
        .unwrap();
        assert_eq!(patch.chat_max_output_tokens, Some(8192));
        assert_eq!(patch.chat_auto_compact, Some(false));
        assert_eq!(patch.chat_image_tool_enabled, Some(false));
        assert_eq!(patch.chat_sidebar_open, Some(false));
        assert!(patch.daemon_payload().unwrap().is_none());
    }

    #[test]
    fn helper_budget_validation_bounds_explicit_values() {
        for valid in [
            MIN_HELPER_BUDGET_BYTES,
            16 * 1024 * 1024 * 1024,
            MAX_HELPER_BUDGET_BYTES,
        ] {
            validate_helper_budget_bytes(valid).unwrap();
        }
        for invalid in [
            0,
            MIN_HELPER_BUDGET_BYTES - 1,
            MAX_HELPER_BUDGET_BYTES + 1,
            u64::MAX,
        ] {
            assert!(validate_helper_budget_bytes(invalid).is_err());
        }
    }

    #[test]
    fn llama_spawn_args_includes_q8_flag_only_when_enabled() {
        let mut prefs = DesktopPrefs::default();
        assert_eq!(llama_spawn_args(&prefs), vec!["--llama-ctx-size", "8192"]);
        prefs.llama_ctx_size = 32768;
        prefs.llama_kv_cache_q8 = true;
        assert_eq!(
            llama_spawn_args(&prefs),
            vec!["--llama-ctx-size", "32768", "--llama-kv-cache-q8"]
        );
    }

    #[test]
    fn settings_patch_preserves_omitted_clear_and_set_values_on_the_wire() {
        use serde_json::json;

        let parse = |value| serde_json::from_value::<SettingsPatch>(value).unwrap();
        assert!(parse(json!({})).daemon_payload().unwrap().is_none());
        let local_only = parse(json!({"llama_kv_cache_q8": true, "llama_ctx_size": 8192}));
        assert_eq!(local_only.llama_kv_cache_q8, Some(true));
        assert!(local_only.daemon_payload().unwrap().is_none());

        let legacy = json!({"cluster_rpc_peers": ["test-helper"]});
        assert_eq!(
            parse(legacy.clone()).daemon_payload().unwrap(),
            Some(legacy)
        );
        let clear = json!({"cluster_helper_budget_bytes": null, "cluster_tensor_split": null});
        let cleared = parse(clear.clone());
        assert_eq!(cleared.cluster_helper_budget_bytes, Some(None));
        assert_eq!(cleared.cluster_tensor_split, Some(None));
        assert_eq!(cleared.daemon_payload().unwrap(), Some(clear));
        let limit_off = json!({"thermal_limit_c": null});
        assert_eq!(
            parse(limit_off.clone()).daemon_payload().unwrap(),
            Some(limit_off)
        );

        let set = json!({
            "cluster_helper_budget_bytes": 17_179_869_184u64,
            "cluster_tensor_split": "10,90",
            "cluster_auto_split": false
        });
        assert_eq!(parse(set.clone()).daemon_payload().unwrap(), Some(set));
        let public_pool = json!({
            "public_consume_enabled": true,
            "public_donate_enabled": false
        });
        assert_eq!(
            parse(public_pool.clone()).daemon_payload().unwrap(),
            Some(public_pool)
        );
        let public_apps = json!({"public_consume_apps_enabled": true});
        assert_eq!(
            parse(public_apps.clone()).daemon_payload().unwrap(),
            Some(public_apps)
        );
        let auto_discover = json!({
            "auto_discover_local_models": true
        });
        assert_eq!(
            parse(auto_discover.clone()).daemon_payload().unwrap(),
            Some(auto_discover)
        );
        assert!(parse(json!({"cluster_helper_budget_bytes": 0}))
            .daemon_payload()
            .is_err());
    }

    #[test]
    fn cluster_model_donation_defaults_off_and_is_forwarded_only_when_set() {
        use serde_json::json;

        let parse = |value| serde_json::from_value::<SettingsPatch>(value).unwrap();
        // Omitted means unchanged: never silently sent, never defaulted on.
        let omitted = parse(json!({"public_donate_enabled": true}));
        assert_eq!(omitted.public_donate_cluster_models, None);
        assert_eq!(
            omitted.daemon_payload().unwrap(),
            Some(json!({"public_donate_enabled": true}))
        );
        for enabled in [true, false] {
            let patch = json!({"public_donate_cluster_models": enabled});
            assert_eq!(parse(patch.clone()).daemon_payload().unwrap(), Some(patch));
        }
        // Turning donation off also turns cluster donation off in one patch.
        let both = json!({"public_donate_enabled": false, "public_donate_cluster_models": false});
        assert_eq!(parse(both.clone()).daemon_payload().unwrap(), Some(both));
        assert!(serde_json::from_value::<SettingsPatch>(
            json!({"public_donate_cluster_models": "yes"})
        )
        .is_err());
    }

    #[test]
    fn cluster_pin_payload_trims_and_rejects_invalid_model_names() {
        use serde_json::json;

        assert_eq!(
            cluster_pin_payload("  Qwen3:latest ", true).unwrap(),
            json!({"model": "Qwen3:latest", "pinned": true})
        );
        let cid = "ab".repeat(32);
        assert_eq!(
            cluster_pin_payload(&cid, false).unwrap(),
            json!({"model": cid, "pinned": false})
        );
        for bad in [
            "",
            "   ",
            "bad model",
            "../escape",
            "a/b",
            "naïve",
            &"x".repeat(MAX_PIN_MODEL_NAME_LEN + 1),
        ] {
            assert!(cluster_pin_payload(bad, true).is_err(), "{bad:?}");
        }
        assert!(cluster_pin_payload(&"x".repeat(MAX_PIN_MODEL_NAME_LEN), true).is_ok());
    }

    #[test]
    fn cluster_donation_turns_on_only_with_public_pool_donation() {
        use serde_json::json;

        let parse = |value| serde_json::from_value::<SettingsPatch>(value).unwrap();
        let on = parse(json!({"public_donate_cluster_models": true}));
        assert!(donation_extra_permitted(&on, true));
        assert!(!donation_extra_permitted(&on, false));
        // The patch's own donation setting wins over the current one.
        let with_donation =
            parse(json!({"public_donate_enabled": true, "public_donate_cluster_models": true}));
        assert!(donation_extra_permitted(&with_donation, false));
        let without =
            parse(json!({"public_donate_enabled": false, "public_donate_cluster_models": true}));
        assert!(!donation_extra_permitted(&without, true));
        // Turning it off, or leaving it alone, is always allowed.
        for patch in [
            json!({"public_donate_cluster_models": false}),
            json!({"public_donate_enabled": false}),
        ] {
            assert!(donation_extra_permitted(&parse(patch), false));
        }
    }

    #[test]
    fn bridged_capability_donation_defaults_off_and_needs_public_pool_donation() {
        use serde_json::json;

        let parse = |value| serde_json::from_value::<SettingsPatch>(value).unwrap();
        // Omitted means unchanged, and is never sent: older daemons refuse
        // settings fields they don't know.
        let omitted = parse(json!({"public_donate_enabled": true}));
        assert_eq!(omitted.public_donate_bridged_capabilities, None);
        assert!(omitted
            .daemon_payload()
            .unwrap()
            .unwrap()
            .get("public_donate_bridged_capabilities")
            .is_none());
        for enabled in [true, false] {
            let patch = json!({"public_donate_bridged_capabilities": enabled});
            assert_eq!(parse(patch.clone()).daemon_payload().unwrap(), Some(patch));
        }
        // Turning donation off clears it in the same patch.
        let both =
            json!({"public_donate_enabled": false, "public_donate_bridged_capabilities": false});
        assert_eq!(parse(both.clone()).daemon_payload().unwrap(), Some(both));
        assert!(serde_json::from_value::<SettingsPatch>(
            json!({"public_donate_bridged_capabilities": 1})
        )
        .is_err());

        // On only with donation on after the patch, like cluster models.
        let on = parse(json!({"public_donate_bridged_capabilities": true}));
        assert!(on.enables_donation_extra());
        assert!(donation_extra_permitted(&on, true));
        assert!(!donation_extra_permitted(&on, false));
        assert!(donation_extra_permitted(
            &parse(
                json!({"public_donate_enabled": true, "public_donate_bridged_capabilities": true})
            ),
            false
        ));
        assert!(!donation_extra_permitted(
            &parse(
                json!({"public_donate_enabled": false, "public_donate_bridged_capabilities": true})
            ),
            true
        ));
        assert!(donation_extra_permitted(
            &parse(json!({"public_donate_bridged_capabilities": false})),
            false
        ));
    }

    #[test]
    fn webview_csp_allows_only_local_blob_media_and_no_remote_sources() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let csp = config["app"]["security"]["csp"].as_str().unwrap();
        let directive = |name: &str| {
            csp.split(';')
                .map(str::trim)
                .find(|part| part.split_whitespace().next() == Some(name))
                .map(str::to_owned)
        };
        // Verified audio and video artifacts play from in-memory blob URLs.
        assert_eq!(directive("media-src").as_deref(), Some("media-src blob:"));
        assert_eq!(
            directive("default-src").as_deref(),
            Some("default-src 'self'")
        );
        assert_eq!(
            directive("img-src").as_deref(),
            Some("img-src 'self' data:")
        );
        assert_eq!(
            directive("object-src").as_deref(),
            Some("object-src 'none'")
        );
        for part in csp.split(';') {
            if !part.trim().starts_with("connect-src") {
                assert!(!part.contains("http"), "remote source in {part}");
                assert!(!part.contains('*'), "wildcard in {part}");
            }
        }
    }

    #[test]
    fn settings_patch_validates_and_forwards_cluster_spread_and_relay_guard() {
        use serde_json::json;

        let parse = |value| serde_json::from_value::<SettingsPatch>(value).unwrap();

        let local_first = json!({
            "cluster_spread_mode": "local_first",
            "cluster_pause_on_relayed": true
        });
        assert_eq!(
            parse(local_first.clone()).daemon_payload().unwrap(),
            Some(local_first)
        );

        let spread = json!({
            "cluster_spread_mode": "spread",
            "cluster_pause_on_relayed": false
        });
        assert_eq!(
            parse(spread.clone()).daemon_payload().unwrap(),
            Some(spread)
        );

        for order in [json!(["12D3KooWHelper", "local"]), json!([])] {
            let gpu_order = json!({ "cluster_gpu_order": order });
            assert_eq!(
                parse(gpu_order.clone()).daemon_payload().unwrap(),
                Some(gpu_order)
            );
        }

        let relay_only = json!({"cluster_pause_on_relayed": true});
        assert_eq!(
            parse(relay_only.clone()).daemon_payload().unwrap(),
            Some(relay_only)
        );

        for invalid in ["", "auto", "SPREAD", "local-first", "round_robin"] {
            assert!(parse(json!({"cluster_spread_mode": invalid}))
                .daemon_payload()
                .is_err());
        }
    }

    #[test]
    fn settings_response_requires_restart_only_for_boolean_true() {
        use serde_json::json;

        assert!(settings_response_requires_restart(
            &json!({"restart_required": true})
        ));
        for response in [
            json!({}),
            json!({"restart_required": false}),
            json!({"restart_required": null}),
            json!({"restart_required": "true"}),
            json!({"restart_required": 1}),
        ] {
            assert!(!settings_response_requires_restart(&response));
        }
    }

    #[test]
    fn starter_model_ids_are_syntactically_gated_before_forwarding() {
        for id in [
            "gemma-3-4b-it",
            "gemma-4-12b-it",
            "gemma-4-26b-a4b",
            "qwen3.6-35b-a3b",
        ] {
            assert!(valid_starter_model_id(id), "{id}");
        }
        for id in [
            "",
            "../verified-models",
            "gemma..evil",
            "-leading",
            ".hidden",
            "Gemma-3-4B",
            "gemma/3",
            "gemma 3",
            "gemma\u{0}",
            &"a".repeat(65),
        ] {
            assert!(!valid_starter_model_id(id), "{id:?}");
        }
    }

    #[tokio::test]
    async fn failed_q8_start_restarts_with_previous_prefs_and_preserves_disk() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = AppController::new(dir.path().to_path_buf()).unwrap();
        let previous = DesktopPrefs {
            llama_ctx_size: 32768,
            ..DesktopPrefs::default()
        };
        save_prefs(dir.path(), &previous).unwrap();
        *ctrl.prefs.lock().await = previous.clone();
        let trial = DesktopPrefs {
            llama_kv_cache_q8: true,
            ..previous.clone()
        };
        let calls = std::sync::Mutex::new(Vec::new());
        let error = ctrl
            .restart_with_prefs(trial, || async {
                let prefs = ctrl.prefs.lock().await;
                calls.lock().unwrap().push(llama_spawn_args(&prefs));
                assert!(
                    !load_prefs(dir.path()).llama_kv_cache_q8,
                    "trial must stay off disk"
                );
                if prefs.llama_kv_cache_q8 {
                    bail!("older sidecar rejected the Q8 flag");
                }
                Ok(serde_json::json!({}))
            })
            .await
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("older sidecar rejected the Q8 flag"));
        assert_eq!(
            *calls.lock().unwrap(),
            [
                vec!["--llama-ctx-size", "32768", "--llama-kv-cache-q8"],
                vec!["--llama-ctx-size", "32768"],
            ]
        );
        assert!(!ctrl.prefs.lock().await.llama_kv_cache_q8);
        assert_eq!(load_prefs(dir.path()).llama_ctx_size, 32768);
        assert!(!load_prefs(dir.path()).llama_kv_cache_q8);
    }

    #[tokio::test]
    async fn successful_q8_start_commits_prefs_after_readiness() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = AppController::new(dir.path().to_path_buf()).unwrap();
        let trial = DesktopPrefs {
            llama_kv_cache_q8: true,
            ..DesktopPrefs::default()
        };
        let overview = ctrl
            .restart_with_prefs(trial, || async {
                assert!(ctrl.prefs.lock().await.llama_kv_cache_q8);
                assert!(!load_prefs(dir.path()).llama_kv_cache_q8);
                Ok(serde_json::json!({"status": {"running": true}}))
            })
            .await
            .unwrap();

        assert_eq!(overview["status"]["running"], true);
        assert!(load_prefs(dir.path()).llama_kv_cache_q8);
    }

    #[test]
    fn windows_update_selects_setup_exe_and_rejects_cli_zip() {
        let (prefix, suffix, auto_install) =
            desktop_asset_pattern_for("windows", "x86_64").unwrap();
        assert!(auto_install);
        let asset = "LUCID-0.2.0-x86_64-pc-windows-msvc-setup.exe";
        let hash = "a".repeat(64);
        let cli = format!("{hash}  lucidd-0.2.0-x86_64-pc-windows-msvc.zip");
        assert!(select_verified_sum_entry(&cli, prefix, suffix).is_err());
        let sums = format!("{cli}\n{hash}  {asset}");
        assert_eq!(
            select_verified_sum_entry(&sums, prefix, suffix).unwrap(),
            (asset.to_string(), hash)
        );
    }

    #[test]
    fn macos_update_selects_only_this_macs_architecture() {
        let arm_hash = "1".repeat(64);
        let intel_hash = "2".repeat(64);
        let other = "3".repeat(64);
        let arm_zip = "LUCID-0.3.6-aarch64-apple-darwin.zip";
        let intel_zip = "LUCID-0.3.6-x86_64-apple-darwin.zip";
        let sums = format!(
            "{arm_hash}  {arm_zip}\n{intel_hash}  {intel_zip}\n\
             {other}  LUCID_0.3.6_aarch64.dmg\n{other}  LUCID_0.3.6_x64.dmg\n\
             {other}  lucidd-0.3.6-aarch64-apple-darwin.tar.gz\n\
             {other}  lucidd-0.3.6-x86_64-apple-darwin.tar.gz\n"
        );
        for (arch, native, native_hash, foreign) in [
            ("aarch64", arm_zip, &arm_hash, intel_zip),
            ("x86_64", intel_zip, &intel_hash, arm_zip),
        ] {
            let (prefix, suffix, auto_install) = desktop_asset_pattern_for("macos", arch).unwrap();
            assert!(auto_install);
            assert_eq!(
                select_verified_sum_entry(&sums, prefix, suffix).unwrap(),
                (native.to_string(), native_hash.clone())
            );
            assert_eq!(release_asset_version(native, prefix, suffix), "0.3.6");
            // The release check's asset match and the version guard both
            // refuse the other architecture's bundle.
            assert!(!(foreign.starts_with(prefix) && foreign.ends_with(suffix)));
            let foreign_version = release_asset_version(foreign, prefix, suffix);
            assert_eq!(foreign_version, "");
            assert!(ensure_update_is_newer("0.3.5", "v0.3.6", foreign_version, foreign).is_err());
        }

        // A release that predates Intel builds offers an Intel Mac nothing,
        // never the Apple Silicon bundle.
        let arm_only = format!("{arm_hash}  {arm_zip}\n");
        let (prefix, suffix, _) = desktop_asset_pattern_for("macos", "x86_64").unwrap();
        assert!(select_verified_sum_entry(&arm_only, prefix, suffix).is_err());
        assert!(desktop_asset_pattern_for("macos", "powerpc").is_err());
    }

    /// A complete thin `mach_header_64` (MH_EXECUTE, no load commands) plus a
    /// little body.
    fn thin_macho(cpu_type: u32) -> Vec<u8> {
        let mut image = Vec::new();
        for field in [0xfeed_facf_u32, cpu_type, 0, 2, 0, 0, 0, 0] {
            image.extend_from_slice(&field.to_le_bytes());
        }
        image.extend_from_slice(&[0; 32]);
        image
    }

    /// A structurally valid universal image: a 32- or 64-bit fat table in
    /// either byte order whose entries point at complete thin slices.
    fn fat_macho(cpu_types: &[u32], wide: bool, big_endian: bool) -> Vec<u8> {
        let word = |v: u32| {
            if big_endian {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let dword = |v: u64| {
            if big_endian {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let entry_len = if wide { 32 } else { 20 };
        let slice_len = thin_macho(0).len();
        let table_end = 8 + entry_len * cpu_types.len();
        let mut image = word(if wide { 0xcafe_babf } else { 0xcafe_babe }).to_vec();
        image.extend_from_slice(&word(cpu_types.len() as u32));
        for (i, cpu_type) in cpu_types.iter().enumerate() {
            let offset = table_end + i * slice_len;
            image.extend_from_slice(&word(*cpu_type));
            image.extend_from_slice(&word(0));
            if wide {
                image.extend_from_slice(&dword(offset as u64));
                image.extend_from_slice(&dword(slice_len as u64));
                image.extend_from_slice(&word(0));
                image.extend_from_slice(&word(0));
            } else {
                image.extend_from_slice(&word(offset as u32));
                image.extend_from_slice(&word(slice_len as u32));
                image.extend_from_slice(&word(0));
            }
        }
        for cpu_type in cpu_types {
            image.extend_from_slice(&thin_macho(*cpu_type));
        }
        image
    }

    fn cpu_types_of(image: &[u8]) -> Result<Vec<u32>> {
        macho_cpu_types(&mut std::io::Cursor::new(image), image.len() as u64)
    }

    fn write_executable(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn macho_parser_accepts_only_complete_executables_and_bounded_slices() {
        const X86: u32 = MACHO_CPU_TYPE_X86_64;
        const ARM: u32 = MACHO_CPU_TYPE_ARM64;
        let arm = thin_macho(ARM);
        let intel = thin_macho(X86);
        assert_eq!(cpu_types_of(&arm).unwrap(), vec![ARM]);
        assert_eq!(cpu_types_of(&intel).unwrap(), vec![X86]);
        // FAT_MAGIC, FAT_CIGAM, FAT_MAGIC_64, and FAT_CIGAM_64 tables.
        for (wide, big_endian) in [(false, true), (false, false), (true, true), (true, false)] {
            assert_eq!(
                cpu_types_of(&fat_macho(&[X86, ARM], wide, big_endian)).unwrap(),
                vec![X86, ARM],
                "wide={wide} big_endian={big_endian}"
            );
        }

        // A thin header must be a complete 32-byte MH_EXECUTE mach_header_64
        // whose load commands fit in the file.
        assert!(cpu_types_of(&arm[..31]).is_err());
        let mut dylib = intel.clone();
        dylib[12] = 6;
        assert!(cpu_types_of(&dylib).is_err());
        let mut overrun = intel.clone();
        overrun[20..24].copy_from_slice(&1000u32.to_le_bytes());
        assert!(cpu_types_of(&overrun).is_err());

        let universal = fat_macho(&[X86, ARM], false, true);
        let entry = |i: usize| 8 + i * 20;
        // The whole fat table must be present.
        assert!(cpu_types_of(&universal[..entry(1)]).is_err());
        // A slice cut short by the end of the file.
        assert!(cpu_types_of(&universal[..universal.len() - 1]).is_err());
        // Zero-length slices (no slice header at all).
        let mut empty_slices = universal.clone();
        for i in 0..2 {
            empty_slices[entry(i) + 12..entry(i) + 16].copy_from_slice(&0u32.to_be_bytes());
        }
        assert!(cpu_types_of(&empty_slices).is_err());
        // A slice at offset 0, or overlapping the fat table itself.
        for offset in [0u32, 8] {
            let mut bad = universal.clone();
            bad[entry(0) + 8..entry(0) + 12].copy_from_slice(&offset.to_be_bytes());
            assert!(cpu_types_of(&bad).is_err(), "slice offset {offset}");
        }
        // A slice offset past the end of the file.
        let mut past_end = universal.clone();
        past_end[entry(1) + 8..entry(1) + 12].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(cpu_types_of(&past_end).is_err());
        // A 64-bit table whose offset + size overflows.
        let mut overflow = fat_macho(&[X86], true, true);
        overflow[16..24].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(cpu_types_of(&overflow).is_err());
        // The table claims x86_64, but the slice's own header is arm64.
        let mut mislabeled = universal.clone();
        mislabeled[entry(1)..entry(1) + 4].copy_from_slice(&X86.to_be_bytes());
        assert!(cpu_types_of(&mislabeled).is_err());

        // A Java class file shares the fat magic; its version is no slice count.
        assert!(cpu_types_of(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 0x41]).is_err());
        for not_macho in [
            &b"\x7fELF\x02\x01\x01\x00"[..],
            b"MZ\x90\x00\x03\x00\x00\x00",
            b"#!/bin/sh\n",
            &arm[..6],
            &universal[..12],
            b"",
        ] {
            assert!(cpu_types_of(not_macho).is_err());
        }
    }

    #[test]
    fn macos_update_refuses_executables_for_another_architecture() {
        let arm = thin_macho(MACHO_CPU_TYPE_ARM64);
        let intel = thin_macho(MACHO_CPU_TYPE_X86_64);
        let universal = fat_macho(&[MACHO_CPU_TYPE_X86_64, MACHO_CPU_TYPE_ARM64], false, true);

        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("LUCID.app");
        let contents = app.join("Contents");
        let macos = contents.join("MacOS");
        assert!(ensure_app_bundle_arch(&app, "x86_64").is_err());
        fs::create_dir_all(&macos).unwrap();
        assert!(ensure_app_bundle_arch(&app, "x86_64").is_err());
        // Both the desktop binary and the lucidd sidecar are required.
        write_executable(&macos.join("lucid-desktop"), &intel);
        assert!(ensure_app_bundle_arch(&app, "x86_64").is_err());
        write_executable(&macos.join("lucidd"), &intel);
        ensure_app_bundle_arch(&app, "x86_64").unwrap();
        assert!(ensure_app_bundle_arch(&app, "aarch64").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sidecar = macos.join("lucidd");
            fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(ensure_app_bundle_arch(&app, "x86_64").is_err());
            fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o755)).unwrap();
            ensure_app_bundle_arch(&app, "x86_64").unwrap();
        }
        // One Apple Silicon sidecar inside an Intel bundle is enough to refuse it.
        write_executable(&macos.join("lucidd"), &arm);
        assert!(ensure_app_bundle_arch(&app, "x86_64").is_err());
        assert!(ensure_app_bundle_arch(&app, "aarch64").is_err());
        write_executable(&macos.join("lucid-desktop"), &arm);
        ensure_app_bundle_arch(&app, "aarch64").unwrap();
        assert!(ensure_app_bundle_arch(&app, "x86_64").is_err());
        // A universal build carries a native slice for both.
        write_executable(&macos.join("lucid-desktop"), &universal);
        write_executable(&macos.join("lucidd"), &universal);
        ensure_app_bundle_arch(&app, "x86_64").unwrap();
        ensure_app_bundle_arch(&app, "aarch64").unwrap();
        assert!(ensure_app_bundle_arch(&app, "powerpc").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // An extra symlinked entry.
            symlink(macos.join("lucidd"), macos.join("helper")).unwrap();
            assert!(ensure_app_bundle_arch(&app, "x86_64").is_err());
            fs::remove_file(macos.join("helper")).unwrap();
            // A required executable that is a symlink.
            fs::rename(macos.join("lucidd"), dir.path().join("lucidd")).unwrap();
            symlink(dir.path().join("lucidd"), macos.join("lucidd")).unwrap();
            assert!(ensure_app_bundle_arch(&app, "x86_64").is_err());
            fs::remove_file(macos.join("lucidd")).unwrap();
            fs::rename(dir.path().join("lucidd"), macos.join("lucidd")).unwrap();
            ensure_app_bundle_arch(&app, "x86_64").unwrap();
            // A symlinked Contents/MacOS, then a symlinked Contents.
            for linked in [&macos, &contents] {
                let real = dir.path().join("real");
                fs::rename(linked, &real).unwrap();
                symlink(&real, linked).unwrap();
                assert!(ensure_app_bundle_arch(&app, "x86_64").is_err());
                fs::remove_file(linked).unwrap();
                fs::rename(&real, linked).unwrap();
                ensure_app_bundle_arch(&app, "x86_64").unwrap();
            }
        }
        fs::write(macos.join("README"), b"not an executable").unwrap();
        assert!(ensure_app_bundle_arch(&app, "x86_64").is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_update_arch_check_reads_a_real_binary() {
        let mut file = File::open(std::env::current_exe().unwrap()).unwrap();
        let len = file.metadata().unwrap().len();
        let cpu_types = macho_cpu_types(&mut file, len).unwrap();
        let other = match std::env::consts::ARCH {
            "x86_64" => "aarch64",
            _ => "x86_64",
        };
        assert!(cpu_types.contains(&macho_cpu_type_for_arch(std::env::consts::ARCH).unwrap()));
        assert!(!cpu_types.contains(&macho_cpu_type_for_arch(other).unwrap()));
    }

    #[test]
    fn sidecar_binary_name_respects_platform_suffix() {
        assert_eq!(sidecar_binary_name(""), "lucidd");
        assert_eq!(sidecar_binary_name(".exe"), "lucidd.exe");
        assert_eq!(
            sidecar_binary_name(std::env::consts::EXE_SUFFIX),
            format!("lucidd{}", std::env::consts::EXE_SUFFIX)
        );
    }

    #[test]
    fn windows_verifier_passes_untrusted_paths_only_by_environment() {
        let root = Path::new(r"C:\Windows");
        let installer = Path::new(r"C:\Updates\O'Brien & [new]\LUCID.exe");
        let current = Path::new(r"C:\Program Files\LUCID\LUCID.exe");
        let publisher = "CN=Release Publisher";
        let cmd = windows_signature_command(root, installer, current, publisher);
        assert_eq!(
            Path::new(cmd.get_program()),
            root.join("System32/WindowsPowerShell/v1.0/powershell.exe")
        );
        let args = cmd.get_args().collect::<Vec<_>>();
        assert_eq!(
            &args[..5],
            &[
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command"
            ]
        );
        assert_eq!(args[5], WINDOWS_VERIFY_INSTALLER);
        assert!(!WINDOWS_VERIFY_INSTALLER.contains("O'Brien"));
        assert!(WINDOWS_VERIFY_INSTALLER
            .contains("Get-AuthenticodeSignature -LiteralPath $env:LUCID_VERIFY_INSTALLER"));
        assert!(WINDOWS_VERIFY_INSTALLER.contains("$sig.Status -ne 'Valid'"));
        assert!(WINDOWS_VERIFY_INSTALLER.contains("$sig.TimeStamperCertificate"));
        assert!(WINDOWS_VERIFY_INSTALLER.contains("1.3.6.1.5.5.7.3.3"));
        assert!(WINDOWS_VERIFY_INSTALLER.contains("1.3.6.1.4.1.311.3.3.1"));
        assert!(WINDOWS_VERIFY_INSTALLER
            .contains("$sig.SignerCertificate.Subject -cne $cur.SignerCertificate.Subject"));
        let env = cmd.get_envs().collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            env[std::ffi::OsStr::new("LUCID_VERIFY_INSTALLER")],
            Some(installer.as_os_str())
        );
        assert_eq!(
            env[std::ffi::OsStr::new("LUCID_CURRENT_EXE")],
            Some(current.as_os_str())
        );
        assert_eq!(
            env[std::ffi::OsStr::new("LUCID_EXPECTED_PUBLISHER")],
            Some(std::ffi::OsStr::new(publisher))
        );

        let version = windows_product_version_command(root, installer);
        let args = version.get_args().collect::<Vec<_>>();
        assert_eq!(args[4], "-Command");
        assert_eq!(args[5], WINDOWS_INSTALLER_PRODUCT_VERSION);
        assert!(!WINDOWS_INSTALLER_PRODUCT_VERSION.contains("O'Brien"));
        assert!(WINDOWS_INSTALLER_PRODUCT_VERSION
            .contains("GetVersionInfo($env:LUCID_VERIFY_INSTALLER)"));
        assert!(WINDOWS_INSTALLER_PRODUCT_VERSION.contains(".ProductVersion"));
        let env = version
            .get_envs()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            env[std::ffi::OsStr::new("LUCID_VERIFY_INSTALLER")],
            Some(installer.as_os_str())
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_release_installer_signature_verifies() {
        let installer = std::env::var_os("LUCID_TEST_SIGNED_INSTALLER");
        let current = std::env::var_os("LUCID_TEST_SIGNED_DESKTOP");
        let (installer, current) = match (installer, current) {
            (None, None) => return,
            (Some(installer), Some(current)) => (PathBuf::from(installer), PathBuf::from(current)),
            _ => panic!("signed installer and signed desktop fixtures must be supplied together"),
        };
        let root = windows_system_root().unwrap();
        let publisher =
            option_env!("LUCID_WINDOWS_PUBLISHER_SUBJECT").expect("release publisher pin");
        run_windows_update_helper(
            windows_signature_command(&root, &installer, &current, publisher),
            "verify signed release fixture",
        )
        .await
        .unwrap();
        let error = run_windows_update_helper(
            windows_signature_command(&root, &installer, &current, "CN=Wrong LUCID test publisher"),
            "reject mismatched release fixture",
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("publisher does not match"));
    }

    #[test]
    fn trust_label_requires_one_recognized_header_value() {
        use reqwest::header::{HeaderMap, HeaderValue};

        let mut headers = HeaderMap::new();
        assert_eq!(response_trust_label(&headers), None);
        headers.insert("x-lucid-trust-label", HeaderValue::from_static("unknown"));
        assert_eq!(response_trust_label(&headers), None);
        headers.insert(
            "x-lucid-trust-label",
            HeaderValue::from_static("trusted-circle-sharded"),
        );
        assert_eq!(
            response_trust_label(&headers),
            Some("trusted-circle-sharded")
        );
        headers.append("x-lucid-trust-label", HeaderValue::from_static("local"));
        assert_eq!(response_trust_label(&headers), None);
    }

    #[test]
    fn chat_url_validation_rejects_remote_http_and_non_http_schemes() {
        assert_eq!(
            validate_chat_app_url("http://localhost:3000/").unwrap(),
            "http://localhost:3000"
        );
        assert_eq!(
            validate_chat_app_url("http://127.0.0.1:8080").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert!(validate_chat_app_url("https://chat.example.com").is_ok());
        assert!(validate_chat_app_url("http://evil.example.com").is_err());
        assert!(validate_chat_app_url("file:///etc/passwd").is_err());
        assert!(validate_chat_app_url("javascript:alert(1)").is_err());

        let url = build_chat_launch_url("http://localhost:3000", "qwen2.5:14b").unwrap();
        assert_eq!(url, "http://localhost:3000/?model=qwen2.5%3A14b");
    }

    #[test]
    fn invitation_validation_enforces_scheme_and_cap() {
        assert!(validate_invitation("lucid://join/abc123").is_ok());
        assert!(validate_invitation("http://evil.example/join").is_err());
        assert!(validate_invitation("").is_err());
        let oversized = format!("lucid://join/{}", "a".repeat(MAX_INVITATION_LEN));
        assert!(validate_invitation(&oversized).is_err());
    }

    #[test]
    fn universal_invitation_links_normalize_to_the_canonical_link() {
        let token = "eyJkZXNjcmlwdG9yIjp7fX0-_09";
        for link in [
            format!("lucid://join/{token}"),
            format!("https://phasebased.net/join#{token}"),
            format!("https://phasebased.net/join/#{token}"),
            format!("https://phasebased.net/join.html#{token}"),
            format!("  https://phasebased.net/join#{token}\n"),
        ] {
            assert_eq!(
                validate_invitation(&link).unwrap(),
                format!("lucid://join/{token}"),
                "{link}"
            );
        }
        for bad in [
            format!("https://evil.example/join#{token}"),
            format!("http://phasebased.net/join#{token}"),
            format!("https://phasebased.net.evil.example/join#{token}"),
            format!("https://phasebased.net/join?x=1#{token}"),
            format!("https://phasebased.net/join#{token}&x=1"),
            format!("https://phasebased.net/join#{token}="),
            format!("https://phasebased.net/join#{token}+"),
            format!("https://phasebased.net/join#{token}/"),
            format!("https://phasebased.net/join#%20{token}"),
            format!("lucid://join/{token} {token}"),
            "https://phasebased.net/join#".to_string(),
            "lucid://join/".to_string(),
            format!(
                "https://phasebased.net/join#{}",
                "a".repeat(MAX_INVITATION_LEN)
            ),
        ] {
            assert!(validate_invitation(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pairing_discoverability_uses_explicit_query_values() {
        assert_eq!(nearby_pair_path(None), "/api/lucid/pair/nearby");
        assert_eq!(
            nearby_pair_path(Some(true)),
            "/api/lucid/pair/nearby?discoverable=1"
        );
        assert_eq!(
            nearby_pair_path(Some(false)),
            "/api/lucid/pair/nearby?discoverable=0"
        );
    }

    #[test]
    fn pairing_posts_map_to_the_loopback_contract() {
        use serde_json::json;

        for (request, path, body) in [
            (
                PairPost::Start {
                    peer_id: "peer".into(),
                    mutual: true,
                },
                "/api/lucid/pair/nearby/start",
                json!({"peer_id": "peer", "mutual": true}),
            ),
            (
                PairPost::Confirm {
                    session_id: "id".into(),
                    approve: true,
                    accept_mutual: false,
                },
                "/api/lucid/pair/confirm",
                json!({"session_id": "id", "approve": true, "accept_mutual": false}),
            ),
            (
                PairPost::CreateCode { mutual: true },
                "/api/lucid/pair/code/create",
                json!({"mutual": true}),
            ),
            (
                PairPost::JoinCode {
                    code: "742-coral-pine".into(),
                    accept_mutual: true,
                },
                "/api/lucid/pair/code/join",
                json!({"code": "742-coral-pine", "accept_mutual": true}),
            ),
            (
                PairPost::Cancel {
                    session_id: "id".into(),
                },
                "/api/lucid/pair/cancel",
                json!({"session_id": "id"}),
            ),
        ] {
            assert_eq!(request.path(), path);
            assert_eq!(serde_json::to_value(request).unwrap(), body);
        }
    }

    #[test]
    fn invite_and_join_payloads_default_to_one_way() {
        assert_eq!(
            invite_payload(None, None),
            serde_json::json!({"mutual": false})
        );
        assert_eq!(
            invite_payload(Some(600), Some(true)),
            serde_json::json!({"ttl_seconds": 600, "mutual": true})
        );
        assert_eq!(
            join_payload("lucid://join/abc", None),
            serde_json::json!({"invitation": "lucid://join/abc", "accept_mutual": false})
        );
        assert_eq!(
            join_payload("lucid://join/abc", Some(true))["accept_mutual"],
            true
        );
        let invalid = invalid_inspection("Invitation link is incomplete.");
        assert_eq!(invalid["valid"], false);
        assert_eq!(invalid["error"], "Invitation link is incomplete.");
        assert_eq!(invalid["mutual"], false);
        assert!(invalid["expires_at"].is_null());
        assert!(invalid["issuer_fingerprint"].is_null());
    }

    #[test]
    fn relay_override_requires_peer_pin_and_bounds_count() {
        let valid = r#"["/ip4/203.0.113.10/tcp/4001/p2p/12D3KooWTest"]"#;
        assert_eq!(parse_relay_override(valid).unwrap().len(), 1);
        assert!(parse_relay_override(r#"["/ip4/203.0.113.10/tcp/4001"]"#).is_err());
        assert!(parse_relay_override(r#"["a","b","c","d","e"]"#).is_err());
    }

    #[test]
    fn desktop_update_tag_and_checksum_selection_fail_closed() {
        assert!(validate_release_tag("v0.2.0-rc12").is_ok());
        assert!(validate_release_tag("../evil").is_err());
        assert!(is_newer_desktop_release("0.2.0-rc12", "v0.2.0-rc13"));
        assert!(is_newer_desktop_release("0.2.0-rc12", "v0.2.0"));
        assert!(!is_newer_desktop_release("0.2.0", "v0.2.0-rc12"));
        assert!(is_newer_desktop_release("0.2.0", "v0.2.1"));
        assert!(!is_newer_desktop_release("0.2.1", "v0.2.0"));

        let h1 = "1".repeat(64);
        let h2 = "2".repeat(64);
        let sums =
            format!("{h1}  LUCID-0.2.0-aarch64-apple-darwin.zip\n{h2}  LUCID_0.2.0_amd64.deb\n");
        let (file, hash) =
            select_verified_sum_entry(&sums, "LUCID-", "-aarch64-apple-darwin.zip").unwrap();
        assert_eq!(file, "LUCID-0.2.0-aarch64-apple-darwin.zip");
        assert_eq!(hash, h1);
        assert!(select_verified_sum_entry(&sums, "LUCID_", "_arm64.deb").is_err());
    }

    #[test]
    fn macos_launch_agent_plist_escapes_path_and_sets_aqua_session() {
        let plist = macos_launch_agent_plist(Path::new(
            "/Applications/LUCID & Co.app/Contents/MacOS/lucid-desktop",
        ));
        assert!(plist.contains("net.phasebased.lucid"));
        assert!(plist.contains("/Applications/LUCID &amp; Co.app/Contents/MacOS/lucid-desktop"));
        assert!(plist.contains("<string>--background</string>"));
        assert!(plist.contains("<string>Aqua</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
    }

    #[test]
    fn starts_hidden_only_when_launched_in_background_after_onboarding() {
        let normal = vec!["lucid-desktop".to_string()];
        let bg = vec!["lucid-desktop".to_string(), "--background".to_string()];
        assert!(!should_start_hidden_in_menubar(false, &normal));
        assert!(!should_start_hidden_in_menubar(true, &normal));
        assert!(!should_start_hidden_in_menubar(false, &bg));
        assert!(should_start_hidden_in_menubar(true, &bg));
    }

    #[test]
    fn node_onboarding_completed_reads_persisted_flag() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!node_onboarding_completed(dir.path()));
        fs::write(
            dir.path().join("node.toml"),
            "onboarding_completed = false\n",
        )
        .unwrap();
        assert!(!node_onboarding_completed(dir.path()));
        fs::write(
            dir.path().join("node.toml"),
            "schema = 1\nonboarding_completed = true\n",
        )
        .unwrap();
        assert!(node_onboarding_completed(dir.path()));
    }

    #[test]
    fn tor_socks5_env_parsing_requires_loopback_and_nonzero_port() {
        assert_eq!(parse_tor_socks5_env(None).unwrap(), None);
        assert_eq!(parse_tor_socks5_env(Some("   ")).unwrap(), None);
        assert_eq!(
            parse_tor_socks5_env(Some("127.0.0.1:9050"))
                .unwrap()
                .unwrap()
                .to_string(),
            "127.0.0.1:9050"
        );
        assert_eq!(
            parse_tor_socks5_env(Some("[::1]:9150"))
                .unwrap()
                .unwrap()
                .to_string(),
            "[::1]:9150"
        );
        assert!(parse_tor_socks5_env(Some("192.168.1.5:9050")).is_err());
        assert!(parse_tor_socks5_env(Some("127.0.0.1:0")).is_err());
        assert!(parse_tor_socks5_env(Some("not-an-addr")).is_err());

        let onion_relays = r#"["/onion3/vww6ybal4bd7szmgncyruucpgfkqahzddi37ktceo3ah7ngmcopnpyyd:4001/p2p/12D3KooWTest"]"#;
        assert_eq!(parse_relay_override(onion_relays).unwrap().len(), 1);
    }

    #[test]
    fn tray_icons_are_monochrome_and_theme_matched() {
        let light = tray_icon_for_theme(tauri::Theme::Light);
        let dark = tray_icon_for_theme(tauri::Theme::Dark);
        assert_eq!((light.width(), light.height()), (64, 64));
        assert_eq!((dark.width(), dark.height()), (64, 64));

        let mut visible_light = 0usize;
        for px in light.rgba().as_chunks::<4>().0 {
            if px[3] > 0 {
                visible_light += 1;
                assert_eq!(&px[..3], &[0, 0, 0], "template icon must be pure black RGB");
            }
        }
        let mut visible_dark = 0usize;
        for px in dark.rgba().as_chunks::<4>().0 {
            if px[3] > 0 {
                visible_dark += 1;
                assert_eq!(
                    &px[..3],
                    &[255, 255, 255],
                    "dark-mode tray icon must be pure white RGB"
                );
            }
        }
        assert!(visible_light > 500 && visible_light == visible_dark);
    }

    #[test]
    fn desktop_prefs_theme_defaults_to_system_and_roundtrips() {
        let legacy = serde_json::json!({
            "api_port": 11435,
            "chat_app_url": "http://127.0.0.1:3000"
        });
        let parsed: DesktopPrefs = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.theme, ThemePreference::System);
        assert_eq!(parsed.theme.to_tauri_theme(), None);

        for (raw, expected, native) in [
            ("system", ThemePreference::System, None),
            ("light", ThemePreference::Light, Some(tauri::Theme::Light)),
            ("dark", ThemePreference::Dark, Some(tauri::Theme::Dark)),
        ] {
            let serialized = serde_json::to_string(&expected).unwrap();
            assert_eq!(serialized, format!("\"{raw}\""));
            let roundtrip: ThemePreference = serde_json::from_str(&serialized).unwrap();
            assert_eq!(roundtrip, expected);
            assert_eq!(roundtrip.to_tauri_theme(), native);
        }
    }

    #[test]
    fn desktop_prefs_window_size_validates_and_roundtrips() {
        // Legacy prefs without window dimensions default cleanly.
        let legacy = serde_json::json!({
            "api_port": 11435,
            "chat_app_url": "http://127.0.0.1:3000"
        });
        let parsed: DesktopPrefs = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.saved_window_size(), None);
        assert_eq!(parsed.saved_window_position(), None);
        assert!(parsed.chat_sidebar_open);
        assert!(!parsed.activity_monitor_open);
        assert!(!parsed.monitor_docked);
        assert_eq!(parsed.saved_monitor_size(), None);
        assert_eq!(parsed.saved_monitor_position(), None);

        // Position sanitization accepts negative multi-monitor coordinates and
        // rejects Windows' -32000 minimized sentinel.
        assert_eq!(logical_window_position(-1600, 200, 2.0), Some((-800, 100)));
        assert_eq!(sanitize_saved_window_position(-32000, -32000), None);
        assert_eq!(logical_monitor_size(800, 1000, 2.0), Some((400, 500)));
        assert_eq!(sanitize_saved_monitor_size(100, 100), None);

        // Monitor visibility guard catches unplugged external displays.
        let displays = [(0, 0, 1728, 1117)];
        assert!(position_on_any_monitor(100, 80, 1020, 680, &displays));
        assert!(!position_on_any_monitor(2500, 100, 1020, 680, &displays));
        assert!(!position_on_any_monitor(-2000, 100, 1020, 680, &displays));
        let dual = [(-1920, 0, 1920, 1080), (0, 0, 1728, 1117)];
        assert!(position_on_any_monitor(-1400, 100, 1020, 680, &dual));

        // Retina 2x physical dimensions convert to logical pixels cleanly.
        assert_eq!(logical_window_size(2400, 1600, 2.0), Some((1200, 800)));
        // Minimized / below-minimum sizes are rejected.
        assert_eq!(logical_window_size(0, 0, 2.0), None);
        assert_eq!(sanitize_saved_window_size(600, 500), None);
        // Oversized values clamp safely.
        assert_eq!(
            sanitize_saved_window_size(9999, 9999),
            Some((MAIN_WINDOW_MAX_WIDTH, MAIN_WINDOW_MAX_HEIGHT))
        );

        let prefs = DesktopPrefs {
            window_width: Some(1280),
            window_height: Some(860),
            ..Default::default()
        };
        let encoded = serde_json::to_string(&prefs).unwrap();
        let decoded: DesktopPrefs = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.saved_window_size(), Some((1280, 860)));
    }

    #[test]
    fn identity_lock_probe_and_boot_error_classification() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            !is_identity_lock_held(dir.path()),
            "missing lock file must not report held"
        );

        let lock_path = identity_lock_path(dir.path());
        let holder = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        holder.try_lock().expect("acquire test lock");
        assert!(
            is_identity_lock_held(dir.path()),
            "actively locked identity.key.lock must report held"
        );
        drop(holder);
        // A child another test forks at this moment shares the lock's open
        // file description until it execs, so release can lag the drop by a
        // moment; production waits the same way (`wait_for_identity_lock_release`).
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while is_identity_lock_held(dir.path()) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !is_identity_lock_held(dir.path()),
            "released lock must no longer report held"
        );

        assert_eq!(
            classify_boot_error(
                r#"Error: "another lucidd instance is already running for this identity""#
            ),
            Some(ENGINE_ALREADY_RUNNING_MSG)
        );
        assert_eq!(
            classify_boot_error("failed to bind: Address already in use"),
            Some("LUCID's local port is already in use by another process.")
        );
        assert_eq!(classify_boot_error("unrelated startup log line"), None);

        assert_eq!(parse_pid_text("0"), None);
        assert_eq!(parse_pid_text("1"), None);
        assert_eq!(parse_pid_text(&std::process::id().to_string()), None);
        assert_eq!(parse_pid_text("99999\n"), Some(99999));
    }

    #[test]
    fn model_storage_dir_validation_and_prefs_fallback() {
        let state_dir = tempfile::tempdir().unwrap();
        let custom_dir = tempfile::tempdir().unwrap();

        let valid = validate_model_storage_dir(custom_dir.path()).expect("writable temp dir ok");
        assert_eq!(valid, custom_dir.path().canonicalize().unwrap());

        let missing = custom_dir.path().join("does-not-exist");
        assert!(validate_model_storage_dir(&missing).is_err());

        #[cfg(unix)]
        assert!(validate_model_storage_dir(Path::new("/")).is_err());

        let prefs = DesktopPrefs {
            model_storage_dir: Some(valid.clone()),
            ..Default::default()
        };
        let (resolved, is_custom) = prefs.effective_artifact_dir(state_dir.path());
        assert!(is_custom);
        assert_eq!(resolved, valid);

        // If a previously selected external drive is disconnected, fall back cleanly.
        let disconnected = DesktopPrefs {
            model_storage_dir: Some(missing),
            ..Default::default()
        };
        let (fallback, fallback_custom) = disconnected.effective_artifact_dir(state_dir.path());
        assert!(!fallback_custom);
        assert_eq!(fallback, state_dir.path().join("artifacts"));

        assert_eq!(resolve_about_link_url("github").unwrap(), ABOUT_GITHUB_URL);
        assert_eq!(resolve_about_link_url("donate").unwrap(), ABOUT_DONATE_URL);
        assert_eq!(
            resolve_about_link_url("website").unwrap(),
            ABOUT_WEBSITE_URL
        );
        assert!(resolve_about_link_url("https://evil.example").is_err());
    }

    #[test]
    fn desktop_update_selector_filters_drafts_and_prereleases_by_default() {
        let make = |tag: &str, draft: bool, prerelease: bool| GhRelease {
            tag_name: tag.to_string(),
            draft,
            prerelease,
            html_url: format!("https://github.com/msitarzewski/phase/releases/tag/{tag}"),
            assets: Vec::new(),
        };
        let list = vec![
            make("v0.3.0-draft", true, false),
            make("v0.3.0-rc1", false, true),
            make("v0.2.0", false, false),
        ];
        let stable = select_desktop_release(list, false).unwrap();
        assert_eq!(stable.tag_name, "v0.2.0");

        let preview_list = vec![
            make("v0.3.0-draft", true, false),
            make("v0.3.0-rc1", false, true),
            make("v0.2.0", false, false),
        ];
        let preview = select_desktop_release(preview_list, true).unwrap();
        assert_eq!(preview.tag_name, "v0.3.0-rc1");

        let only_pre = vec![make("v0.2.0-rc46", false, true)];
        assert!(select_desktop_release(only_pre, false).is_err());

        let mislabeled_pre = vec![make("v0.2.0-rc47", false, false)];
        assert!(select_desktop_release(mislabeled_pre, false).is_err());
    }

    #[test]
    fn sidecar_integrity_rejects_world_writable_binary() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("lucidd");
        fs::write(&bin, b"dummy-sidecar").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
            let digest = verify_sidecar_binary_integrity(&bin).unwrap();
            assert_eq!(digest.len(), 64);

            // Symlinks must be rejected before canonicalization.
            let link = dir.path().join("lucidd-link");
            std::os::unix::fs::symlink(&bin, &link).unwrap();
            assert!(accept_regular_sidecar_candidate(&link, "sidecar").is_err());

            fs::set_permissions(&bin, fs::Permissions::from_mode(0o777)).unwrap();
            assert!(verify_sidecar_binary_integrity(&bin).is_err());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_sidecar_codesign_requirement_parses_cleanly() {
        let output = std::process::Command::new("/usr/bin/csreq")
            .args(["-r", SIDECAR_TEAM_REQ, "-t"])
            .output()
            .expect("run /usr/bin/csreq");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "csreq rejected TEAM_REQ syntax: {stderr}"
        );
        assert!(
            stdout.contains("7JQGQ7CRH8"),
            "parsed requirement missing Team ID: {stdout}"
        );
    }

    #[test]
    fn onboarding_payload_supports_public_pool_opt_in_and_fails_closed_on_tor() {
        let public_args = CompleteOnboardingArgs {
            sharing_enabled: false,
            memory_budget_bytes: None,
            disk_budget_bytes: Some(0),
            device_name: Some("Test Mac".into()),
            public_consume_enabled: Some(true),
        };
        let payload = onboarding_settings_payload(&public_args, false).unwrap();
        assert_eq!(payload["onboarding_completed"], true);
        assert_eq!(payload["providing_enabled"], false);
        assert_eq!(payload["cluster_enabled"], false);
        assert_eq!(payload["public_consume_enabled"], true);

        // Tor mode refuses both sharing and Public Community Pool opt-in.
        assert!(onboarding_settings_payload(&public_args, true).is_err());

        // Standard private default omits public_consume_enabled (leaves default off).
        let private_args = CompleteOnboardingArgs {
            sharing_enabled: true,
            memory_budget_bytes: Some(8 * 1024 * 1024 * 1024),
            disk_budget_bytes: Some(50 * 1024 * 1024 * 1024),
            device_name: Some("My Mac".into()),
            public_consume_enabled: None,
        };
        let private_payload = onboarding_settings_payload(&private_args, false).unwrap();
        assert_eq!(private_payload["providing_enabled"], true);
        assert_eq!(private_payload["cluster_enabled"], true);
        assert!(private_payload.get("public_consume_enabled").is_none());
    }
}
