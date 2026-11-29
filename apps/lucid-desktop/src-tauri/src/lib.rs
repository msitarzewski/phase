// SPDX-License-Identifier: AGPL-3.0-or-later

//! Sandboxed Tauri v2 desktop backend for LUCID.
//!
//! Security boundaries enforced here:
//! - Refuses to run as root (`uid == 0`).
//! - Never exposes the local `lucidd` control bearer token to the WebView JS
//!   layer; all authenticated `/api/lucid/*` calls execute inside Rust against
//!   strictly `127.0.0.1:<port>` with `no_proxy()` and `redirect::Policy::none()`.
//! - Spawns `lucidd` with `env_clear()`, private `0700` state directory, and
//!   fresh per-session `0600` control token file removed on shutdown.
//! - Verifies sidecar binary SHA-256 on launch and validates Open WebUI URLs
//!   strictly before invoking the OS browser opener.

#![deny(unsafe_code)]

mod chat;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_deep_link::DeepLinkExt;
use tauri_plugin_opener::OpenerExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

const DEFAULT_API_PORT: u16 = 11435;
const DEFAULT_CHAT_URL: &str = "http://localhost:3000";
const MAX_INVITATION_LEN: usize = 16 * 1024;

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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DesktopPrefs {
    api_port: u16,
    chat_app_url: String,
}

impl Default for DesktopPrefs {
    fn default() -> Self {
        Self {
            api_port: DEFAULT_API_PORT,
            chat_app_url: DEFAULT_CHAT_URL.to_string(),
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

struct AppController {
    state_dir: PathBuf,
    daemon: Mutex<Option<ManagedDaemon>>,
    prefs: Mutex<DesktopPrefs>,
    http: reqwest::Client,
    active_chat: Mutex<Option<chat::ActiveChat>>,
    updating: std::sync::atomic::AtomicBool,
}

impl AppController {
    fn new(state_dir: PathBuf) -> Result<Self> {
        ensure_private_dir(&state_dir)?;
        let prefs = load_prefs(&state_dir);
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
            http,
            active_chat: Mutex::new(None),
            updating: std::sync::atomic::AtomicBool::new(false),
        })
    }

    async fn ensure_started(&self, app: &AppHandle) -> Result<(u16, String)> {
        if self.updating.load(std::sync::atomic::Ordering::Acquire) {
            bail!("LUCID is installing an update; reopen LUCID once complete.");
        }
        let mut guard = self.daemon.lock().await;
        if let Some(d) = guard.as_mut() {
            if d.child.try_wait()?.is_none() {
                return Ok((d.port, d.token.clone()));
            }
            let _ = fs::remove_file(&d.token_path);
            *guard = None;
        }

        let prefs = self.prefs.lock().await.clone();
        let port = choose_available_loopback_port(prefs.api_port)?;
        let binary = resolve_sidecar_binary(app)?;
        let daemon_sha256 = sha256_file_hex(&binary)?;

        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let token_path = self
            .state_dir
            .join(format!("control-{}.token", uuid::Uuid::new_v4().simple()));
        write_private_file(&token_path, token.as_bytes())?;

        let identity_path = self.state_dir.join("identity.key");
        let policy_path = self.state_dir.join("policy.toml");
        let node_config_path = self.state_dir.join("node.toml");
        let artifact_dir = self.state_dir.join("artifacts");
        ensure_private_dir(&artifact_dir)?;

        let mut cmd = Command::new(&binary);
        cmd.env_clear();
        cmd.env("LUCIDD_HOST", "127.0.0.1");
        cmd.env("LUCIDD_PORT", port.to_string());
        cmd.env("RUST_LOG", "warn,lucidd=info");
        cmd.env("NO_COLOR", "1");
        if let Some(home) = dirs::home_dir() {
            cmd.env("HOME", home);
        }
        cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        cmd.env("TMPDIR", std::env::temp_dir());
        cmd.current_dir(&self.state_dir);
        cmd.arg("--identity-path").arg(&identity_path);
        cmd.arg("--policy-config").arg(&policy_path);
        cmd.arg("--node-config").arg(&node_config_path);
        cmd.arg("--artifact-dir").arg(&artifact_dir);
        cmd.arg("--control-token-file").arg(&token_path);
        cmd.arg("--exit-on-stdin-eof");

        // Optional isolated acceptance relay list (validated strictly).
        if let Ok(raw_relays) = std::env::var("LUCID_RELAY_PEERS") {
            let relays = parse_relay_override(&raw_relays)?;
            cmd.arg("--no-default-bootstrap");
            for relay in relays {
                cmd.arg("--bootstrap-peer").arg(&relay);
                cmd.arg("--relay-peer").arg(&relay);
            }
        }

        let log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.state_dir.join("lucidd.log"))
            .context("failed to open private daemon log")?;
        let err_file = log_file.try_clone()?;
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::from(log_file));
        cmd.stderr(Stdio::from(err_file));
        cmd.kill_on_drop(true);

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
        let log_path = self.state_dir.join("lucidd.log");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        let health_url = format!("http://127.0.0.1:{port}/api/version");
        while tokio::time::Instant::now() < deadline {
            if let Some(d) = guard.as_mut() {
                if let Some(status) = d.child.try_wait()? {
                    drop(guard);
                    self.stop_daemon().await;
                    bail!(
                        "LUCID local engine exited during startup ({status}). See {}",
                        log_path.display()
                    );
                }
            }
            if let Ok(resp) = self.http.get(&health_url).send().await {
                if resp.status().is_success() {
                    return Ok((port, token));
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

    async fn stop_daemon(&self) {
        let mut guard = self.daemon.lock().await;
        if let Some(mut d) = guard.take() {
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
            #[cfg(not(unix))]
            let exited_gracefully = false;

            if !exited_gracefully {
                let _ = d.child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(2), d.child.wait()).await;
            }
            let _ = fs::remove_file(&d.token_path);
            let _ = d.daemon_sha256; // retained for diagnostics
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
        let body: serde_json::Value = resp.json().await.unwrap_or_else(|_| serde_json::json!({}));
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
        let body: serde_json::Value = resp.json().await.unwrap_or_else(|_| serde_json::json!({}));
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

#[derive(Debug, Deserialize)]
struct SettingsPatch {
    onboarding_completed: Option<bool>,
    manual_pause: Option<bool>,
    auto_pause_on_battery: Option<bool>,
    thermal_limit_c: Option<Option<f32>>,
    cluster_enabled: Option<bool>,
    cluster_rpc_peers: Option<Vec<String>>,
    cluster_tensor_split: Option<Option<String>>,
    chat_app_url: Option<String>,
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

fn show_or_create_monitor_window(app: &AppHandle) -> Result<()> {
    if let Some(existing) = app.get_webview_window("monitor") {
        let _ = existing.show();
        let _ = existing.unminimize();
        let _ = existing.set_focus();
        return Ok(());
    }
    WebviewWindowBuilder::new(
        app,
        "monitor",
        WebviewUrl::App("index.html#monitor".into()),
    )
    .title("LUCID Activity Monitor")
    .inner_size(450.0, 580.0)
    .min_inner_size(380.0, 420.0)
    .resizable(true)
    .always_on_top(true)
    .build()
    .context("failed to open LUCID Activity Monitor window")?;
    Ok(())
}

pub(crate) fn require_main_window(window: &tauri::WebviewWindow) -> Result<(), String> {
    if window.label() == "main" {
        Ok(())
    } else {
        Err("This command is only permitted from the main LUCID window.".to_string())
    }
}

#[tauri::command]
async fn open_monitor_window(window: tauri::WebviewWindow, app: AppHandle) -> Result<(), String> {
    require_main_window(&window)?;
    show_or_create_monitor_window(&app).map_err(|e| e.to_string())
}

#[tauri::command]
async fn set_monitor_always_on_top(
    app: AppHandle,
    always_on_top: bool,
) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("monitor") {
        window
            .set_always_on_top(always_on_top)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
async fn get_overview(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    build_overview(&app, &ctrl).await.map_err(|e| e.to_string())
}

async fn build_overview(app: &AppHandle, ctrl: &AppController) -> Result<serde_json::Value> {
    let (port, _token) = ctrl.ensure_started(app).await?;
    let prefs = ctrl.prefs.lock().await.clone();

    let (status_res, probe_res, models_res, peers_res) = tokio::join!(
        ctrl.api_get(app, "/api/lucid/status"),
        ctrl.api_get(app, "/api/lucid/probe"),
        ctrl.api_get(app, "/api/lucid/models"),
        ctrl.api_get(app, "/api/lucid/peers"),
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
    }

    let models_json = models_res?;
    let peers_json = peers_res?;

    Ok(serde_json::json!({
        "status": status,
        "probe": probe_res.ok(),
        "models": models_json.get("models").cloned().unwrap_or_else(|| serde_json::json!([])),
        "model_dirs": models_json.get("model_dirs").cloned().unwrap_or_else(|| serde_json::json!([])),
        "peers": peers_json.get("peers").and_then(serde_json::Value::as_array),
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

#[tauri::command]
async fn update_settings(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    settings: SettingsPatch,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    if let Some(chat_url) = &settings.chat_app_url {
        let validated = validate_chat_app_url(chat_url).map_err(|e| e.to_string())?;
        let mut prefs = ctrl.prefs.lock().await;
        prefs.chat_app_url = validated;
        save_prefs(&ctrl.state_dir, &prefs).map_err(|e| e.to_string())?;
    }
    ctrl.api_post(
        &app,
        "/api/lucid/settings",
        serde_json::json!({
            "onboarding_completed": settings.onboarding_completed,
            "manual_pause": settings.manual_pause,
            "auto_pause_on_battery": settings.auto_pause_on_battery,
            "thermal_limit_c": settings.thermal_limit_c,
            "cluster_enabled": settings.cluster_enabled,
            "cluster_rpc_peers": settings.cluster_rpc_peers,
            "cluster_tensor_split": settings.cluster_tensor_split,
        }),
        Duration::from_secs(10),
    )
    .await
    .map_err(|e| e.to_string())?;
    let ov = build_overview(&app, &ctrl)
        .await
        .map_err(|e| e.to_string())?;
    Ok(ov
        .get("status")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({})))
}

#[tauri::command]
async fn create_invite(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    ttl_seconds: u64,
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    ctrl.api_post(
        &app,
        "/api/lucid/invitations",
        serde_json::json!({ "ttl_seconds": ttl_seconds }),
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
) -> Result<serde_json::Value, String> {
    require_main_window(&window)?;
    let clean = validate_invitation(&invitation).map_err(|e| e.to_string())?;
    ctrl.api_post(
        &app,
        "/api/lucid/enroll",
        serde_json::json!({ "invitation": clean }),
        Duration::from_secs(15),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn open_chat(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    model_id: String,
) -> Result<(), String> {
    require_main_window(&window)?;
    let prefs = ctrl.prefs.lock().await.clone();
    let target =
        build_chat_launch_url(&prefs.chat_app_url, &model_id).map_err(|e| e.to_string())?;
    app.opener()
        .open_url(target, None::<&str>)
        .map_err(|e| e.to_string())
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

const UPDATE_REPO: &str = "msitarzewski/phase";
const MAX_UPDATE_META_BYTES: usize = 512 * 1024;
const MAX_UPDATE_SUMS_BYTES: usize = 128 * 1024;
const MAX_UPDATE_ARCHIVE_BYTES: u64 = 150 * 1024 * 1024;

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
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok(("LUCID-", "-aarch64-apple-darwin.zip", true)),
        ("linux", "x86_64") => Ok(("LUCID_", "_amd64.deb", false)),
        ("linux", "aarch64") => Ok(("LUCID_", "_arm64.deb", false)),
        ("windows", "x86_64") => Ok(("lucidd-", "-x86_64-pc-windows-msvc.zip", false)),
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
    if name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || Path::new(&name).file_name().and_then(|s| s.to_str()) != Some(name.as_str())
    {
        bail!("unsafe release asset filename in SHA256SUMS.txt");
    }
    Ok((name, hash))
}

async fn read_bounded_reqwest_bytes(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.context("read HTTP chunk")? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            bail!("HTTP response exceeded {max_bytes} byte limit");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[tauri::command]
async fn check_for_update(window: tauri::WebviewWindow) -> Result<DesktopUpdateCheck, String> {
    require_main_window(&window)?;
    check_for_update_inner().await.map_err(|e| e.to_string())
}

async fn check_for_update_inner() -> Result<DesktopUpdateCheck> {
    let (prefix, suffix, can_auto_install) = desktop_update_asset_pattern()?;
    let client = build_desktop_update_client(Duration::from_secs(15))?;
    let resp = client
        .get(format!(
            "https://api.github.com/repos/{UPDATE_REPO}/releases?per_page=5"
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
    let release = releases
        .into_iter()
        .find(|r| !r.draft)
        .ok_or_else(|| anyhow!("no published LUCID releases found"))?;
    validate_release_tag(&release.tag_name)?;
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
    let res = install_update_inner(&ctrl, &tag).await;
    if res.is_err() {
        ctrl.updating
            .store(false, std::sync::atomic::Ordering::Release);
    }
    res.map_err(|e| e.to_string())
}

async fn install_update_inner(ctrl: &AppController, requested_tag: &str) -> Result<DesktopUpdateInstall> {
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
        bail!("SHA256SUMS.txt download failed (HTTP {})", sums_resp.status());
    }
    let sums_bytes = read_bounded_reqwest_bytes(sums_resp, MAX_UPDATE_SUMS_BYTES).await?;
    let sums_text = String::from_utf8(sums_bytes).context("invalid UTF-8 in SHA256SUMS.txt")?;
    let (asset_name, expected_sha256) = select_verified_sum_entry(&sums_text, prefix, suffix)?;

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
        bail!("download {asset_name} failed (HTTP {})", asset_resp.status());
    }
    {
        use std::io::Write;
        let mut file = fs::File::create(&archive_path).context("create staged update file")?;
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
        file.sync_all().ok();
        let actual_sha256 = hex::encode(hasher.finalize());
        if actual_sha256 != expected_sha256 {
            let _ = fs::remove_dir_all(&temp_dir);
            bail!(
                "SHA-256 mismatch for {asset_name}: expected {expected_sha256}, got {actual_sha256}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    {
        let res = install_verified_macos_app(ctrl, &archive_path, &temp_dir, tag, &asset_name, &expected_sha256).await;
        let _ = fs::remove_dir_all(&temp_dir);
        res
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = ctrl;
        let dest_dir = dirs::download_dir().unwrap_or_else(|| ctrl.state_dir.join("updates"));
        fs::create_dir_all(&dest_dir).context("create downloads directory")?;
        let final_path = dest_dir.join(&asset_name);
        fs::copy(&archive_path, &final_path).context("save verified update package")?;
        let _ = fs::remove_dir_all(&temp_dir);
        let detail = if cfg!(target_os = "linux") {
            format!(
                "Verified SHA-256 ({}). Install with: sudo apt install \"{}\"",
                &expected_sha256[..16],
                final_path.display()
            )
        } else {
            format!(
                "Verified SHA-256 ({}). Saved to {}",
                &expected_sha256[..16],
                final_path.display()
            )
        };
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

    let backup_app = app_parent.join(format!(".LUCID.app.backup-{}", uuid::Uuid::new_v4().simple()));
    let staged_sibling = app_parent.join(format!(".LUCID.app.new-{}", uuid::Uuid::new_v4().simple()));
    let copy_status = std::process::Command::new("/usr/bin/ditto")
        .arg(&staged_app)
        .arg(&staged_sibling)
        .status()
        .context("stage verified LUCID.app beside current bundle")?;
    if !copy_status.success() {
        let _ = fs::remove_dir_all(&staged_sibling);
        bail!("failed to stage LUCID.app (check write permissions on {})", app_parent.display());
    }

    // Fail-closed macOS Developer ID + bundle identifier + Gatekeeper check on
    // the FINAL staged sibling bundle (rejects ad-hoc and wrong-publisher apps).
    const DEV_ID_REQ: &str =
        r#"=identifier "net.phasebased.lucid" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13]"#;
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

fn resolve_sidecar_binary(app: &AppHandle) -> Result<PathBuf> {
    if let Ok(override_path) = std::env::var("LUCID_DAEMON_PATH") {
        let p = PathBuf::from(override_path);
        if p.is_absolute() && p.is_file() {
            return p
                .canonicalize()
                .context("failed to canonicalize LUCID_DAEMON_PATH");
        }
    }
    // 1. Check sibling executable directory (Tauri bundled externalBin location).
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let direct = dir.join("lucidd");
            if direct.is_file() {
                return direct
                    .canonicalize()
                    .context("failed to canonicalize sidecar");
            }
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n.starts_with("lucidd-") && !n.ends_with(".d"))
                        && path.is_file()
                    {
                        return path
                            .canonicalize()
                            .context("failed to canonicalize sidecar");
                    }
                }
            }
        }
    }
    // 2. Check Tauri resource directory.
    if let Ok(res_dir) = app.path().resource_dir() {
        for rel in ["lucidd", "binaries/lucidd"] {
            let p = res_dir.join(rel);
            if p.is_file() {
                return p
                    .canonicalize()
                    .context("failed to canonicalize resource lucidd");
            }
        }
    }
    // 3. Fallback for local development (`~/.local/bin/lucidd`).
    if let Some(home) = dirs::home_dir() {
        let local_bin = home.join(".local/bin/lucidd");
        if local_bin.is_file() {
            return local_bin
                .canonicalize()
                .context("failed to canonicalize ~/.local/bin/lucidd");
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

fn validate_invitation(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_INVITATION_LEN {
        bail!("Invitation is empty or exceeds maximum length.");
    }
    if !trimmed.starts_with("lucid://join/") {
        bail!("Invitation must start with lucid://join/");
    }
    Ok(trimmed.to_string())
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

fn sha256_file_hex(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn refuse_root_execution() -> Result<()> {
    #[cfg(unix)]
    {
        if std::env::var("USER").as_deref() == Ok("root") {
            if let Ok(out) = std::process::Command::new("/usr/bin/id").arg("-u").output() {
                if String::from_utf8_lossy(&out.stdout).trim() == "0" {
                    bail!(
                        "Refusing to run LUCID desktop as root. Run as your normal user account."
                    );
                }
            }
        }
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if let Err(err) = refuse_root_execution() {
        eprintln!("ERROR: {err}");
        std::process::exit(1);
    }

    let state_dir = resolve_state_dir().expect("failed to resolve LUCID state directory");
    let controller = Arc::new(AppController::new(state_dir).expect("failed to init LUCID state"));
    let ctrl_for_exit = controller.clone();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_deep_link::init())
        .manage(controller)
        .setup(|app| {
            let open_item = MenuItem::with_id(app, "open", "Open LUCID", true, None::<&str>)?;
            let monitor_item =
                MenuItem::with_id(app, "monitor", "Activity Monitor", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit LUCID", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open_item, &monitor_item, &quit_item])?;

            let mut tray = TrayIconBuilder::new().menu(&menu).tooltip("LUCID");
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.on_menu_event(|app, event| match event.id.as_ref() {
                "open" => {
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.show();
                        let _ = window.set_focus();
                    }
                }
                "monitor" => {
                    let _ = show_or_create_monitor_window(app);
                }
                "quit" => {
                    app.exit(0);
                }
                _ => {}
            })
            .build(app)?;

            let handle = app.handle().clone();
            app.deep_link().on_open_url(move |event| {
                for url in event.urls() {
                    let s = url.to_string();
                    if s.starts_with("lucid://join/") {
                        let _ = handle.emit_to("main", "lucid-invitation", s);
                        if let Some(win) = handle.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                    }
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_overview,
            get_telemetry,
            open_monitor_window,
            set_monitor_always_on_top,
            refresh_probe,
            set_provide_permission,
            pull_model,
            setup_runtime,
            add_model_folder,
            remove_model_folder,
            update_settings,
            create_invite,
            join_invite,
            open_chat,
            chat::send_chat_message,
            chat::cancel_chat_message,
            restart_daemon,
            get_cluster_status,
            preview_cluster_plan,
            check_for_update,
            install_update,
        ])
        .build(tauri::generate_context!())
        .expect("error while building LUCID desktop app");

    app.run(move |_handle, event| {
        if let tauri::RunEvent::Exit = event {
            tauri::async_runtime::block_on(ctrl_for_exit.stop_daemon());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let sums = format!(
            "{h1}  LUCID-0.2.0-aarch64-apple-darwin.zip\n{h2}  LUCID_0.2.0_amd64.deb\n"
        );
        let (file, hash) =
            select_verified_sum_entry(&sums, "LUCID-", "-aarch64-apple-darwin.zip").unwrap();
        assert_eq!(file, "LUCID-0.2.0-aarch64-apple-darwin.zip");
        assert_eq!(hash, h1);
        assert!(select_verified_sum_entry(&sums, "LUCID_", "_arm64.deb").is_err());
    }
}
