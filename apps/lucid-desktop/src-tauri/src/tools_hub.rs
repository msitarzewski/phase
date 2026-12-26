// SPDX-License-Identifier: AGPL-3.0-or-later

//! GUI-first Skills, Built-in Tools (including Tor-native DuckDuckGo .onion
//! search & fetch), and Visual Stdio MCP Host for LUCID Desktop.
//!
//! Security boundaries:
//! - Every tool executes locally inside Tauri Rust (`src-tauri`), never inside
//!   the WebView and never on a remote inference peer.
//! - Every `web_search` / `web_fetch` call enforces strict SSRF blocking
//!   (no loopback, RFC1918, link-local, or `.local`/`.internal` targets) and
//!   routes fail-closed over `socks5h://` (remote DNS via Tor) whenever
//!   `LUCID_TOR_SOCKS5` is active.
//! - External stdio MCP subprocesses are disabled in Tor / TailsOS mode so an
//!   untrusted child binary can never bypass the SOCKS5 proxy.
//! - Local file access is strictly restricted to canonicalized paths under
//!   folders explicitly selected by the user via the OS folder picker.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, State, WebviewWindow};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::timeout;
use url::Url;
use uuid::Uuid;

#[cfg(windows)]
use super::CREATE_NO_WINDOW;
use super::{configured_tor_socks5_proxy, require_main_window, write_private_file, AppController};

#[path = "mcp_oauth.rs"]
pub(crate) mod mcp_oauth;
// Keep MRTR inside the Tools Hub security boundary so it can reuse private
// transport, approval and folder checks without widening their visibility.
#[path = "mcp_mrtr.rs"]
pub(crate) mod mcp_mrtr;

const TOOLS_STATE_FILE: &str = "tools-hub.json";
const MANAGED_RUNTIMES_JSON: &str = include_str!("../managed-runtimes.json");
const MAX_MANAGED_NODE_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_TOOL_OUTPUT_CHARS: usize = 48_000;
const MAX_FETCH_BODY_BYTES: usize = 256 * 1024;
const MAX_SKILL_FILE_BYTES: u64 = 256 * 1024;
const MAX_LOCAL_FILE_BYTES: u64 = 1024 * 1024;
const MAX_WEB_REDIRECTS: usize = 4;
const WEB_DNS_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_MCP_HTTP_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_MCP_STDIO_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_APPROVED_FOLDERS: usize = 32;
const MAX_STDIO_MCP_COMMAND_CHARS: usize = 512;
const MAX_STDIO_MCP_ARGS: usize = 64;
const MAX_STDIO_MCP_ARGS_TOTAL_CHARS: usize = 2_048;
const MAX_STDIO_MCP_ENV_ENTRIES: usize = 64;
const MAX_HTTP_MCP_URL_CHARS: usize = 2_048;
const MAX_HTTP_MCP_HEADERS: usize = 32;
const MAX_MCP_SERVER_NAME_CHARS: usize = 128;
/// Longest non-secret env value shown verbatim in the native confirmation.
const MAX_CONFIRM_ENV_VALUE_CHARS: usize = 200;

/// Placeholder the WebView receives in place of every stored MCP environment
/// or header value. Sending it back unchanged on save keeps the stored value.
pub const REDACTED_SECRET_SENTINEL: &str = "__LUCID_REDACTED_SECRET__";

/// Loader, interpreter, and shell variables that make a stdio MCP child run
/// code other than the confirmed command. Matched case-insensitively.
const BLOCKED_STDIO_MCP_ENV_KEYS: &[&str] = &[
    "NODE_OPTIONS",
    "NODE_PATH",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "PYTHONSTARTUP",
    "PYTHONPATH",
    "PYTHONHOME",
    "PERL5OPT",
    "PERL5LIB",
    "PERLLIB",
    "PERL5DB",
    "RUBYOPT",
    "RUBYLIB",
    "BASH_ENV",
    "ENV",
    "IFS",
    "PATH",
    "CLASSPATH",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "RUSTFLAGS",
    "RUSTC_WRAPPER",
    "CARGO_RUSTC_WRAPPER",
    "GIT_SSH_COMMAND",
    "SHELLOPTS",
    "BASHOPTS",
    "PS4",
    "PROMPT_COMMAND",
    "ZDOTDIR",
    "COMSPEC",
    "ELECTRON_RUN_AS_NODE",
    "GCONV_PATH",
    "OPENSSL_CONF",
    "OPENSSL_ENGINES",
    "OPENSSL_MODULES",
    "DOTNET_STARTUP_HOOKS",
    "COR_ENABLE_PROFILING",
];
/// Whole families of loader / interpreter variables (`LD_*`, `DYLD_*`,
/// `PYTHON*`, .NET profilers, and npm config such as `npm_config_node_options`).
const BLOCKED_STDIO_MCP_ENV_PREFIXES: &[&str] = &[
    "LD_",
    "DYLD_",
    "PYTHON",
    "CORECLR_",
    "COR_PROFILER",
    "NPM_CONFIG_",
];
/// `PYTHON*` switches that only change I/O behavior and load no code; common in
/// Python MCP server setup instructions.
const ALLOWED_STDIO_MCP_PYTHON_ENV_KEYS: &[&str] = &[
    "PYTHONUNBUFFERED",
    "PYTHONIOENCODING",
    "PYTHONUTF8",
    "PYTHONDONTWRITEBYTECODE",
];

/// Documented minimal inherited environment allowlist for stdio MCP children.
/// All other parent process environment variables (such as cloud/API tokens or
/// unrelated secrets) are stripped via `Command::env_clear()`.
/// - Unix (`HOME`, `USER`, `LOGNAME`, `TMPDIR`/`TMP`/`TEMP`, `LANG`/`LC_*`,
///   `XDG_*`, `DISPLAY`/`WAYLAND_DISPLAY`/`DBUS_SESSION_BUS_ADDRESS`,
///   `SSL_CERT_FILE`/`SSL_CERT_DIR`): required by managed Node.js/npm/npx
///   caches, Python/uv user dirs, UTF-8 stdio, TLS roots, and GUI browser launch.
/// - Windows (`SystemRoot`, `WINDIR`, `ComSpec`, `SYSTEMDRIVE`, `PATHEXT`,
///   `USERPROFILE`, `HOMEDRIVE`, `HOMEPATH`, `APPDATA`, `LOCALAPPDATA`,
///   `PROGRAMDATA`, `TEMP`, `TMP`, `OS`, `NUMBER_OF_PROCESSORS`,
///   `PROCESSOR_ARCHITECTURE`): required for DLL loading, `.cmd` shim execution
///   (`npx.cmd`), npm/Chrome AppData paths, and Node.js libuv runtime.
const STDIO_MCP_ALLOWED_INHERITED_ENV: &[&str] = &[
    // Cross-platform / Unix essentials
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "DBUS_SESSION_BUS_ADDRESS",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    // Windows essentials (DLL loading, .cmd shims, managed Node/npm & Chrome)
    "SystemRoot",
    "WINDIR",
    "ComSpec",
    "SYSTEMDRIVE",
    "PATHEXT",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "OS",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
];
/// Startup / `tools/list` timeout allows cold `npx -y` package download on
/// first enable (e.g. Google's `chrome-devtools-mcp`).
const MCP_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const MCP_CALL_TIMEOUT: Duration = Duration::from_secs(30);
const MCP_PROTOCOL_VERSION_LATEST: &str = "2026-07-28";
const MCP_PROTOCOL_VERSION_LEGACY_DEFAULT: &str = "2025-11-25";
const MCP_SUPPORTED_VERSIONS: &[&str] = &[
    "2026-07-28",
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];
const MCP_ERR_HEADER_MISMATCH: i64 = -32020;
const MCP_ERR_UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;
const MCP_CLIENT_NAME: &str = "LUCID Desktop";
const MCP_CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const MCP_MAX_DISCOVERED_TOOLS: usize = 128;
pub(crate) const MCP_MAX_LIST_PAGES: usize = 16;
const MCP_MAX_SERVER_INSTRUCTIONS_CHARS: usize = 2_048;
const MCP_MAX_STDERR_CAPTURE_BYTES: usize = 2_048;
const WEB_TIMEOUT: Duration = Duration::from_secs(20);
const DDG_ONION_HTML_URL: &str =
    "https://duckduckgogg42xjoc72x3sjasowoarfbgcmvfimaftt6twagswzczad.onion/html/";
const DDG_CLEARNET_HTML_URL: &str = "https://html.duckduckgo.com/html/";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuiltinToolsConfig {
    #[serde(default = "default_true")]
    pub date_time: bool,
    #[serde(default = "default_true")]
    pub calculate: bool,
    #[serde(default)]
    pub web_search: bool,
    #[serde(default)]
    pub web_fetch: bool,
    #[serde(default)]
    pub local_files: bool,
    #[serde(default)]
    pub allowed_folders: Vec<String>,
    #[serde(default = "default_true")]
    pub auto_approve_safe_tools: bool,
}

fn default_true() -> bool {
    true
}

impl Default for BuiltinToolsConfig {
    fn default() -> Self {
        Self {
            date_time: true,
            calculate: true,
            web_search: false,
            web_fetch: false,
            local_files: false,
            allowed_folders: Vec::new(),
            auto_approve_safe_tools: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillDefinition {
    pub id: String,
    pub name: String,
    pub trigger: String,
    #[serde(default)]
    pub description: String,
    pub instructions: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub attached_tools: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpTransport {
    #[default]
    Stdio,
    Http,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpToolAnnotations {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, rename = "readOnlyHint")]
    pub read_only_hint: Option<bool>,
    #[serde(default, rename = "destructiveHint")]
    pub destructive_hint: Option<bool>,
    #[serde(default, rename = "idempotentHint")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, rename = "openWorldHint")]
    pub open_world_hint: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpDiscoveredTool {
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_object_schema")]
    pub input_schema: serde_json::Value,
    #[serde(default)]
    pub output_schema: Option<serde_json::Value>,
    #[serde(default)]
    pub annotations: Option<McpToolAnnotations>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_object_schema() -> serde_json::Value {
    serde_json::json!({ "type": "object", "properties": {} })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub transport: McpTransport,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_client_id: Option<String>,
    #[serde(flatten, skip_deserializing)]
    pub oauth: Option<mcp_oauth::Status>,
    /// Process-local binding for composer selections and discovery. Neither
    /// persisted nor accepted as part of a renderer-authored server config.
    #[serde(skip_deserializing, skip_serializing_if = "String::is_empty")]
    pub mcp_revision: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub discovered_tools: Vec<McpDiscoveredTool>,
    #[serde(default)]
    pub last_status: Option<String>,
    #[serde(default)]
    pub protocol_version: Option<String>,
    #[serde(default)]
    pub server_instructions: Option<String>,
    #[serde(default)]
    pub tools_cache_ttl_ms: Option<u64>,
    #[serde(default)]
    pub preferred_browser_executable: Option<String>,
    /// Rust-owned SHA-256 fingerprint of the natively confirmed stdio
    /// executable configuration (`command`, `args`, `env`, and
    /// `preferred_browser_executable`). Never trusted from WebView IPC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_stdio_fingerprint: Option<String>,
    /// Rust-owned SHA-256 fingerprint of the natively confirmed Streamable HTTP
    /// endpoint configuration (URL, headers and OAuth client ID). Never trusted from
    /// WebView IPC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_http_fingerprint: Option<String>,
    /// Rust-owned resources, resource templates and prompts from the last
    /// Test & Discover (see `mcp_extensions`).
    #[serde(flatten)]
    pub context_catalog: crate::mcp_extensions::McpContextCatalog,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolsHubState {
    #[serde(default)]
    pub builtins: BuiltinToolsConfig,
    #[serde(default = "default_starter_skills")]
    pub skills: Vec<SkillDefinition>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default)]
    pub always_allowed_tools: Vec<String>,
    #[serde(default)]
    pub always_allow_all_tools: bool,
    /// Rust-owned SHA-256 pins of custom (non-detected) browser executables
    /// explicitly confirmed by the operator through a native dialog.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub approved_custom_browsers: HashMap<String, String>,
    /// Absent in files saved before `mcp_tool_wire_name` tagged changed names;
    /// loading one drops the approvals that could now mean another tool.
    #[serde(default)]
    pub tagged_tool_names: bool,
}

impl Default for ToolsHubState {
    fn default() -> Self {
        Self {
            builtins: BuiltinToolsConfig::default(),
            skills: default_starter_skills(),
            mcp_servers: Vec::new(),
            system_prompt: String::new(),
            always_allowed_tools: Vec::new(),
            always_allow_all_tools: false,
            approved_custom_browsers: HashMap::new(),
            tagged_tool_names: true,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeRuntimeStatus {
    pub available: bool,
    /// `"managed"`, `"system"`, or `"none"`.
    pub source: String,
    pub managed_installed_version: Option<String>,
    pub managed_target_version: String,
    pub managed_codename: String,
    pub managed_eol: String,
    pub update_available: bool,
    pub target_supported: bool,
    pub active_npx_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolsHubSnapshot {
    pub state: ToolsHubState,
    pub tor_active: bool,
    pub mcp_locked_by_tor: bool,
    pub active_tool_definitions: Vec<ActiveToolSpec>,
    pub node_runtime: NodeRuntimeStatus,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActiveToolSpec {
    pub name: String,
    pub display_name: String,
    pub source: String,
    pub safe_auto_approve: bool,
    /// Never offered as "Always" (see [`never_always_allowed`]).
    pub never_always: bool,
    pub definition: serde_json::Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalMcpCandidate {
    pub source_app: String,
    pub name: String,
    pub transport: McpTransport,
    pub command: String,
    pub args: Vec<String>,
    pub env_keys: Vec<String>,
    pub env: HashMap<String, String>,
    pub url: String,
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolExecutionResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_required: Option<mcp_mrtr::McpInputRequired>,
    pub ok: bool,
    pub output: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DetectedChromiumBrowser {
    pub id: String,
    pub name: String,
    pub executable_path: String,
    pub supports_auto_connect: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChromiumBrowsersInfo {
    pub browsers: Vec<DetectedChromiumBrowser>,
    pub persistent_profile_dir: String,
    pub platform: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct BrowserLaunchOutcome {
    pub already_running: bool,
    pub browser_name: String,
    pub cdp_url: String,
    pub profile_dir: String,
}

fn default_starter_skills() -> Vec<SkillDefinition> {
    vec![
        SkillDefinition {
            id: "starter-concise".to_string(),
            name: "Concise Technical".to_string(),
            trigger: "concise".to_string(),
            description: "Direct, structured answers with minimal filler.".to_string(),
            instructions: "Answer directly and concisely. Lead with the answer, use clean Markdown lists or tables for comparisons, and avoid filler or repetition.".to_string(),
            enabled: false,
            attached_tools: Vec::new(),
        },
        SkillDefinition {
            id: "starter-diagram".to_string(),
            name: "Diagram Architect".to_string(),
            trigger: "diagram".to_string(),
            description: "Explains systems with clean Mermaid flowcharts and sequence diagrams.".to_string(),
            instructions: "When explaining architectures, protocols, or workflows, include a clean ```mermaid fenced diagram (flowchart TD/LR or sequenceDiagram) with quoted labels for any parentheses or special characters, followed by a concise breakdown.".to_string(),
            enabled: false,
            attached_tools: Vec::new(),
        },
        SkillDefinition {
            id: "starter-chart".to_string(),
            name: "Data Visualizer".to_string(),
            trigger: "chart".to_string(),
            description: "Builds interactive Chart.js line, bar, pie, and radar charts.".to_string(),
            instructions: "Output an interactive chart inside a fenced ```chart block containing strict Chart.js JSON: {\"type\":\"line|bar|pie|doughnut|radar|scatter\",\"data\":{\"labels\":[...],\"datasets\":[{\"label\":\"Series\",\"data\":[...]}]},\"options\":{\"plugins\":{\"title\":{\"display\":true,\"text\":\"Chart Title\"}}}}. Use valid JSON only (double quotes, no comments, no JS functions), followed by concise analytical takeaways.".to_string(),
            enabled: false,
            attached_tools: vec!["web_search".to_string()],
        },
        SkillDefinition {
            id: "starter-research".to_string(),
            name: "Research Analyst".to_string(),
            trigger: "research".to_string(),
            description: "Uses web search and page fetching to cite current sources.".to_string(),
            instructions: "Use the web_search and web_fetch tools to verify current facts before answering. Cite URLs inline in Markdown and distinguish verified facts from speculation.".to_string(),
            enabled: false,
            attached_tools: vec!["web_search".to_string(), "web_fetch".to_string()],
        },
    ]
}

fn state_path(state_dir: &Path) -> PathBuf {
    state_dir.join(TOOLS_STATE_FILE)
}

/// Serializes every read-modify-write of `tools-hub.json` in this process.
/// Never hold it across a native dialog or an MCP probe: release it, await,
/// then re-acquire, reload fresh state from disk, and apply only the delta.
fn tools_state_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

pub(crate) fn load_tools_state(state_dir: &Path) -> ToolsHubState {
    let path = state_path(state_dir);
    let mut state = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<ToolsHubState>(&bytes).ok())
        .unwrap_or_default();
    if !state.tagged_tool_names {
        drop_ambiguous_mcp_grants(&mut state);
    }
    // Browser navigation / script tools are never "always" allowed, including
    // entries saved before that rule; the chat then asks for them again.
    let servers = &state.mcp_servers;
    state
        .always_allowed_tools
        .retain(|tool| !never_always_allowed(servers, tool));
    state
}

/// `list.files` and `list_files` once shared a wire name, so an "Always" saved
/// then may have been given to either. Keep it only when a single known tool
/// can own it and still has that name; the chat asks again for the others.
/// Every save starts from a load, so this runs before the catalog can change.
fn drop_ambiguous_mcp_grants(state: &mut ToolsHubState) {
    let servers = &state.mcp_servers;
    state.always_allowed_tools.retain(|grant| {
        if !grant.starts_with("mcp__") {
            return true;
        }
        let mut owners = mcp_tools(servers).filter(|(server, tool)| {
            format!(
                "{}{}",
                mcp_wire_prefix(server),
                clean_mcp_tool_name(&tool.name)
            ) == *grant
        });
        matches!(
            (owners.next(), owners.next()),
            (Some((server, tool)), None) if mcp_tool_wire_name(server, &tool.name) == *grant
        )
    });
    state.tagged_tool_names = true;
}

/// Every tool the stored servers list, switched on or not.
fn mcp_tools(
    servers: &[McpServerConfig],
) -> impl Iterator<Item = (&McpServerConfig, &McpDiscoveredTool)> {
    servers.iter().flat_map(|server| {
        server
            .discovered_tools
            .iter()
            .map(move |tool| (server, tool))
    })
}

pub(crate) fn save_tools_state(state_dir: &Path, state: &ToolsHubState) -> Result<()> {
    let encoded = serde_json::to_vec_pretty(state).context("serialize tools hub state")?;
    write_private_file(&state_path(state_dir), &encoded)
}

pub(crate) fn tor_proxy_addr() -> Result<Option<std::net::SocketAddr>> {
    configured_tor_socks5_proxy()
}

fn slugify_name(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "server".to_string()
    } else {
        trimmed.chars().take(24).collect()
    }
}

const MAX_WIRE_TOOL_CHARS: usize = 64;

/// A tool name with only the characters, and the length, a wire name may have.
fn clean_mcp_tool_name(tool_name: &str) -> String {
    tool_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(MAX_WIRE_TOOL_CHARS)
        .collect()
}

/// The name the model calls an MCP tool by. A tool name that does not survive
/// intact gets a tag of its own, or `list.files` and `list_files` would share
/// one name and the approval could show one tool while the other runs. So does
/// a name that already looks tagged, or it could pass for another tool.
fn mcp_tool_wire_name(server: &McpServerConfig, tool_name: &str) -> String {
    let prefix = mcp_wire_prefix(server);
    let clean_tool = clean_mcp_tool_name(tool_name);
    let looks_tagged = tool_name
        .split_once("__")
        .is_some_and(|(tag, _)| tag.len() == 8 && tag.bytes().all(|b| b.is_ascii_hexdigit()));
    if clean_tool == tool_name && !looks_tagged {
        return format!("{prefix}{clean_tool}");
    }
    let tag = &hex::encode(Sha256::digest(tool_name.as_bytes()))[..8];
    let clean_tool: String = clean_tool.chars().take(MAX_WIRE_TOOL_CHARS - 10).collect();
    format!("{prefix}{tag}__{clean_tool}")
}

fn tool_output_char_budget(ctx_size: u32) -> usize {
    match ctx_size {
        0..=8_192 => 7_500,
        8_193..=16_384 => 15_000,
        16_385..=32_768 => 26_000,
        _ => 44_000,
    }
}

fn truncate_output(text: &str) -> String {
    if text.chars().count() <= MAX_TOOL_OUTPUT_CHARS {
        return text.to_string();
    }
    text.chars().take(MAX_TOOL_OUTPUT_CHARS).collect()
}

fn truncate_output_for_context(text: &str, ctx_size: u32) -> String {
    let limit = tool_output_char_budget(ctx_size);
    let total_chars = text.chars().count();
    if total_chars <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    let ctx_k = (ctx_size.max(1024)) / 1024;
    out.push_str(&format!(
        "\n\n[Output truncated from {total_chars} to {limit} chars to fit the active {ctx_k}K context window. For heavy web pages, use evaluate_script with targeted DOM selectors to read specific sections, or increase Context Size in LUCID Settings.]"
    ));
    out
}

fn build_active_tool_specs(state: &ToolsHubState, tor_active: bool) -> Vec<ActiveToolSpec> {
    let mut tools = Vec::new();

    if state.builtins.date_time {
        tools.push(ActiveToolSpec {
            name: "date_time".to_string(),
            display_name: "Date & Time".to_string(),
            source: "Built-in".to_string(),
            safe_auto_approve: state.builtins.auto_approve_safe_tools,
            never_always: false,
            definition: serde_json::json!({
                "type": "function",
                "function": {
                    "name": "date_time",
                    "description": "Return the current UTC date, time, and Unix timestamp.",
                    "parameters": {
                        "type": "object",
                        "properties": {},
                        "required": []
                    }
                }
            }),
        });
    }

    if state.builtins.calculate {
        tools.push(ActiveToolSpec {
            name: "calculate".to_string(),
            display_name: "Calculator".to_string(),
            source: "Built-in".to_string(),
            safe_auto_approve: state.builtins.auto_approve_safe_tools,
            never_always: false,
            definition: serde_json::json!({
                "type": "function",
                "function": {
                    "name": "calculate",
                    "description": "Evaluate a mathematical expression using +, -, *, /, %, ^, parentheses, sqrt, abs, round, floor, ceil, sin, cos, tan, ln, log10, pi, and e.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "expression": {
                                "type": "string",
                                "description": "The arithmetic expression to evaluate, e.g. '(6 * 4) + (2 * 4)'"
                            }
                        },
                        "required": ["expression"]
                    }
                }
            }),
        });
    }

    if state.builtins.web_search {
        tools.push(ActiveToolSpec {
            name: "web_search".to_string(),
            display_name: if tor_active {
                "Web Search (Tor .onion)".to_string()
            } else {
                "Web Search (DuckDuckGo)".to_string()
            },
            source: if tor_active {
                "Built-in · Tor".to_string()
            } else {
                "Built-in".to_string()
            },
            safe_auto_approve: false,
            never_always: false,
            definition: serde_json::json!({
                "type": "function",
                "function": {
                    "name": "web_search",
                    "description": "Search the web using DuckDuckGo and return top result titles, URLs, and snippets.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Search query string"
                            },
                            "max_results": {
                                "type": "integer",
                                "description": "Maximum results to return (1-8, default 5)"
                            }
                        },
                        "required": ["query"]
                    }
                }
            }),
        });
    }

    if state.builtins.web_fetch {
        tools.push(ActiveToolSpec {
            name: "web_fetch".to_string(),
            display_name: if tor_active {
                "Web Fetch (Tor)".to_string()
            } else {
                "Web Fetch".to_string()
            },
            source: if tor_active {
                "Built-in · Tor".to_string()
            } else {
                "Built-in".to_string()
            },
            safe_auto_approve: false,
            never_always: false,
            definition: serde_json::json!({
                "type": "function",
                "function": {
                    "name": "web_fetch",
                    "description": "Fetch a public HTTP/HTTPS webpage (or .onion page in Tor mode) and extract readable plain text.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "url": {
                                "type": "string",
                                "description": "Full http:// or https:// URL to fetch"
                            }
                        },
                        "required": ["url"]
                    }
                }
            }),
        });
    }

    if state.builtins.local_files && !state.builtins.allowed_folders.is_empty() {
        tools.push(ActiveToolSpec {
            name: "list_local_folder".to_string(),
            display_name: "List Local Folder".to_string(),
            source: "Built-in · Files".to_string(),
            safe_auto_approve: false,
            never_always: false,
            definition: serde_json::json!({
                "type": "function",
                "function": {
                    "name": "list_local_folder",
                    "description": "List files and subdirectories inside one of the user's approved local folders.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Optional path inside an approved folder. Omit to list the approved root folders."
                            }
                        },
                        "required": []
                    }
                }
            }),
        });
        tools.push(ActiveToolSpec {
            name: "read_local_file".to_string(),
            display_name: "Read Local File".to_string(),
            source: "Built-in · Files".to_string(),
            safe_auto_approve: false,
            never_always: false,
            definition: serde_json::json!({
                "type": "function",
                "function": {
                    "name": "read_local_file",
                    "description": "Read a UTF-8 text file located inside one of the user's approved local folders.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Path to a text file inside an approved local folder"
                            }
                        },
                        "required": ["path"]
                    }
                }
            }),
        });
    }

    if !tor_active {
        for server in &state.mcp_servers {
            if !server.enabled {
                continue;
            }
            for tool in &server.discovered_tools {
                if !tool.enabled {
                    continue;
                }
                let wire_name = mcp_tool_wire_name(server, &tool.name);
                // `execute_chat_tool` runs the first match, so only offer that one.
                if tools.iter().any(|spec| spec.name == wire_name) {
                    continue;
                }
                let schema = if tool.input_schema.is_object() {
                    tool.input_schema.clone()
                } else {
                    default_object_schema()
                };
                let label = tool
                    .title
                    .as_deref()
                    .or_else(|| tool.annotations.as_ref().and_then(|a| a.title.as_deref()))
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or(&tool.name);
                // Per MCP 2026-07-28, ToolAnnotations (e.g. readOnlyHint) are
                // untrusted hints unless from a trusted server; keep approval
                // enabled unless the user explicitly clicks "Always".
                tools.push(ActiveToolSpec {
                    name: wire_name.clone(),
                    display_name: format!("{label} ({})", server.name),
                    source: format!("MCP · {}", server.name),
                    safe_auto_approve: false,
                    never_always: never_always_allowed(&state.mcp_servers, &wire_name),
                    definition: serde_json::json!({
                        "type": "function",
                        "function": {
                            "name": wire_name,
                            "description": if tool.description.trim().is_empty() {
                                format!("MCP tool '{}' from server '{}'", tool.name, server.name)
                            } else {
                                tool.description.clone()
                            },
                            "parameters": schema
                        }
                    }),
                });
            }
        }
    }

    tools.truncate(64);
    tools
}

/// Replace every stored MCP env and header value with
/// [`REDACTED_SECRET_SENTINEL`] before state crosses into the WebView, and
/// drop the approval fingerprints, which are hashes over those secrets.
fn redact_mcp_secrets(state: &mut ToolsHubState) {
    for server in &mut state.mcp_servers {
        for value in server.env.values_mut().chain(server.headers.values_mut()) {
            if !value.is_empty() {
                *value = REDACTED_SECRET_SENTINEL.to_string();
            }
        }
        server.approved_stdio_fingerprint = None;
        server.approved_http_fingerprint = None;
    }
}

/// Swap each [`REDACTED_SECRET_SENTINEL`] the WebView sent back for the value
/// already stored for the same server and key. A sentinel with nothing stored
/// behind it is refused rather than saved as a literal.
/// Where a server's secrets go: the exact stdio command line, or the HTTP
/// endpoint's origin.
fn mcp_secret_destination(server: &McpServerConfig) -> Option<String> {
    match server.transport {
        McpTransport::Stdio => serde_json::to_string(&(
            "stdio",
            server.command.trim(),
            server.args.iter().map(|a| a.trim()).collect::<Vec<_>>(),
        ))
        .ok(),
        McpTransport::Http => Url::parse(server.url.trim())
            .ok()
            .map(|url| format!("http:{}", url.origin().ascii_serialization())),
    }
}

fn restore_redacted_mcp_secrets(
    existing: Option<&McpServerConfig>,
    incoming: &mut McpServerConfig,
) -> Result<()> {
    let has_placeholder = incoming
        .env
        .values()
        .chain(incoming.headers.values())
        .any(|value| value == REDACTED_SECRET_SENTINEL);
    if !has_placeholder {
        return Ok(());
    }
    // A kept secret only ever goes where it went before: a changed command or
    // endpoint must have its secrets typed in again.
    let destination = mcp_secret_destination(incoming);
    let existing = existing
        .filter(|prev| destination.is_some() && mcp_secret_destination(prev) == destination);
    let moved = if incoming.transport == McpTransport::Http {
        "the server's address changed"
    } else {
        "the server's command changed"
    };
    fn stored<'a>(map: Option<&'a HashMap<String, String>>, key: &str) -> Option<&'a String> {
        let map = map?;
        map.get(key)
            .or_else(|| {
                map.iter()
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case(key.trim()))
                    .map(|(_, v)| v)
            })
            .filter(|value| value.as_str() != REDACTED_SECRET_SENTINEL)
    }
    for (key, value) in incoming.env.iter_mut() {
        if value == REDACTED_SECRET_SENTINEL {
            let Some(kept) = stored(existing.map(|prev| &prev.env), key) else {
                bail!("Re-enter the value for environment variable {key}: LUCID has no stored value to keep, or {moved}.");
            };
            value.clone_from(kept);
        }
    }
    for (key, value) in incoming.headers.iter_mut() {
        if value == REDACTED_SECRET_SENTINEL {
            let Some(kept) = stored(existing.map(|prev| &prev.headers), key) else {
                bail!("Re-enter the value for header {key}: LUCID has no stored value to keep, or {moved}.");
            };
            value.clone_from(kept);
        }
    }
    Ok(())
}

fn snapshot_for(state_dir: &Path) -> Result<ToolsHubSnapshot> {
    let tor_active = tor_proxy_addr()?.is_some();
    let mut state = load_tools_state(state_dir);
    mcp_oauth::populate_status(state_dir, &mut state.mcp_servers);
    let active_tool_definitions = build_active_tool_specs(&state, tor_active);
    if tor_active {
        for server in &mut state.mcp_servers {
            server.server_instructions = None;
        }
    }
    redact_mcp_secrets(&mut state);
    let node_runtime = detect_node_runtime_status(state_dir);
    Ok(ToolsHubSnapshot {
        state,
        tor_active,
        mcp_locked_by_tor: tor_active,
        active_tool_definitions,
        node_runtime,
    })
}

// ---------------------------------------------------------------------------
// Safe Built-in Tool Implementations
// ---------------------------------------------------------------------------

fn format_utc_datetime(secs: u64) -> String {
    // Civil date from Unix days (Howard Hinnant's algorithm, pure integer math).
    let days = (secs / 86_400) as i64;
    let time_of_day = secs % 86_400;
    let hour = time_of_day / 3_600;
    let minute = (time_of_day % 3_600) / 60;
    let second = time_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z (unix: {secs})")
}

fn run_date_time() -> ToolExecutionResult {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    ToolExecutionResult {
        input_required: None,
        ok: true,
        output: format_utc_datetime(secs),
        source: "Built-in".to_string(),
    }
}

struct MathParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> MathParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_expr(&mut self) -> Result<f64> {
        let mut lhs = self.parse_term()?;
        while let Some(op) = self.peek() {
            match op {
                b'+' => {
                    self.pos += 1;
                    lhs += self.parse_term()?;
                }
                b'-' => {
                    self.pos += 1;
                    lhs -= self.parse_term()?;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_term(&mut self) -> Result<f64> {
        let mut lhs = self.parse_power()?;
        while let Some(op) = self.peek() {
            match op {
                b'*' => {
                    self.pos += 1;
                    lhs *= self.parse_power()?;
                }
                b'/' => {
                    self.pos += 1;
                    let rhs = self.parse_power()?;
                    if rhs == 0.0 {
                        bail!("Division by zero");
                    }
                    lhs /= rhs;
                }
                b'%' => {
                    self.pos += 1;
                    let rhs = self.parse_power()?;
                    if rhs == 0.0 {
                        bail!("Modulo by zero");
                    }
                    lhs %= rhs;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_power(&mut self) -> Result<f64> {
        let base = self.parse_unary()?;
        if self.peek() == Some(b'^') {
            self.pos += 1;
            let exp = self.parse_power()?;
            Ok(base.powf(exp))
        } else {
            Ok(base)
        }
    }

    fn parse_unary(&mut self) -> Result<f64> {
        if self.depth > 64 {
            bail!("Expression nesting limit exceeded");
        }
        self.depth += 1;
        let result = match self.peek() {
            Some(b'+') => {
                self.pos += 1;
                self.parse_unary()
            }
            Some(b'-') => {
                self.pos += 1;
                Ok(-self.parse_unary()?)
            }
            _ => self.parse_primary(),
        };
        self.depth -= 1;
        result
    }

    fn parse_primary(&mut self) -> Result<f64> {
        match self.peek() {
            Some(b'(') => {
                self.pos += 1;
                let value = self.parse_expr()?;
                if self.peek() != Some(b')') {
                    bail!("Missing closing ')'");
                }
                self.pos += 1;
                Ok(value)
            }
            Some(ch) if ch.is_ascii_digit() || ch == b'.' => {
                let start = self.pos;
                while self.pos < self.bytes.len()
                    && (self.bytes[self.pos].is_ascii_digit()
                        || self.bytes[self.pos] == b'.'
                        || self.bytes[self.pos] == b'e'
                        || self.bytes[self.pos] == b'E')
                {
                    let c = self.bytes[self.pos];
                    self.pos += 1;
                    if (c == b'e' || c == b'E')
                        && self.pos < self.bytes.len()
                        && (self.bytes[self.pos] == b'+' || self.bytes[self.pos] == b'-')
                    {
                        self.pos += 1;
                    }
                }
                let slice = std::str::from_utf8(&self.bytes[start..self.pos])
                    .context("invalid numeric literal")?;
                slice
                    .parse::<f64>()
                    .map_err(|_| anyhow!("Invalid number: {slice}"))
            }
            Some(ch) if ch.is_ascii_alphabetic() => {
                let start = self.pos;
                while self.pos < self.bytes.len()
                    && (self.bytes[self.pos].is_ascii_alphanumeric()
                        || self.bytes[self.pos] == b'_')
                {
                    self.pos += 1;
                }
                let ident = std::str::from_utf8(&self.bytes[start..self.pos])
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if self.peek() == Some(b'(') {
                    self.pos += 1;
                    let arg = self.parse_expr()?;
                    if self.peek() != Some(b')') {
                        bail!("Missing closing ')' for {ident}()");
                    }
                    self.pos += 1;
                    match ident.as_str() {
                        "sqrt" => Ok(arg.sqrt()),
                        "abs" => Ok(arg.abs()),
                        "round" => Ok(arg.round()),
                        "floor" => Ok(arg.floor()),
                        "ceil" => Ok(arg.ceil()),
                        "sin" => Ok(arg.sin()),
                        "cos" => Ok(arg.cos()),
                        "tan" => Ok(arg.tan()),
                        "ln" => Ok(arg.ln()),
                        "log10" | "log" => Ok(arg.log10()),
                        _ => bail!("Unknown function '{ident}'"),
                    }
                } else {
                    match ident.as_str() {
                        "pi" => Ok(std::f64::consts::PI),
                        "e" => Ok(std::f64::consts::E),
                        _ => bail!("Unknown identifier '{ident}'"),
                    }
                }
            }
            _ => bail!("Unexpected token in expression"),
        }
    }
}

pub(crate) fn eval_math_expression(expr: &str) -> Result<f64> {
    if expr.len() > 512 {
        bail!("Expression too long");
    }
    let mut parser = MathParser::new(expr);
    let value = parser.parse_expr()?;
    if parser.peek().is_some() {
        bail!("Unexpected trailing characters in expression");
    }
    if !value.is_finite() {
        bail!("Expression result is not finite");
    }
    Ok(value)
}

fn run_calculate(args: &serde_json::Value) -> ToolExecutionResult {
    let expr = args
        .get("expression")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim();
    match eval_math_expression(expr) {
        Ok(val) => {
            let formatted = if (val - val.round()).abs() < 1e-12 && val.abs() < 1e15 {
                format!("{}", val.round() as i64)
            } else {
                format!("{val}")
            };
            ToolExecutionResult {
                input_required: None,
                ok: true,
                output: formatted,
                source: "Built-in".to_string(),
            }
        }
        Err(err) => ToolExecutionResult {
            input_required: None,
            ok: false,
            output: err.to_string(),
            source: "Built-in".to_string(),
        },
    }
}

fn is_forbidden_host_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => is_forbidden_v6(v6),
    }
}

fn is_forbidden_v4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // "This host on this network" 0.0.0.0/8
        || octets[0] == 0
        // Shared CGNAT 100.64.0.0/10
        || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
        // IETF protocol assignments 192.0.0.0/24 (incl. DS-Lite / NAT64 discovery)
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        // Benchmarking 198.18.0.0/15
        || (octets[0] == 198 && (octets[1] & 0b1111_1110) == 18)
        // Reserved 240.0.0.0/4
        || octets[0] >= 240
}

fn is_forbidden_v6(ip: Ipv6Addr) -> bool {
    let segs = ip.segments();
    let nat64_well_known_v4 = if segs[0] == 0x0064
        && segs[1] == 0xff9b
        && segs[2] == 0
        && segs[3] == 0
        && segs[4] == 0
        && segs[5] == 0
    {
        Some(Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        ))
    } else {
        None
    };
    // 6to4 2002::/16 carries a whole IPv4 address in bits 16..48.
    let six_to_four_v4 = (segs[0] == 0x2002).then(|| {
        Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            (segs[1] & 0xff) as u8,
            (segs[2] >> 8) as u8,
            (segs[2] & 0xff) as u8,
        )
    });
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (segs[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
        || (segs[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
        || (segs[0] & 0xffc0) == 0xfec0 // deprecated site-local fec0::/10
        || (segs[0] == 0x2001 && segs[1] == 0x0db8) // documentation 2001:db8::/32
        || (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001) // local-use NAT64 64:ff9b:1::/48
        || ip.to_ipv4_mapped().is_some_and(is_forbidden_v4)
        || ip.to_ipv4().is_some_and(is_forbidden_v4)
        || nat64_well_known_v4.is_some_and(is_forbidden_v4)
        || six_to_four_v4.is_some_and(is_forbidden_v4)
}

pub(crate) fn validate_outbound_web_url(raw: &str, tor_active: bool) -> Result<Url> {
    let url = Url::parse(raw.trim()).context("Invalid URL")?;
    match url.scheme() {
        "http" | "https" => {}
        _ => bail!("Only http:// and https:// URLs are allowed."),
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("URLs with embedded credentials are not allowed.");
    }
    let host_raw = url
        .host_str()
        .ok_or_else(|| anyhow!("URL must include a hostname."))?
        .to_ascii_lowercase();
    let host = host_raw.trim_end_matches('.');
    if host.is_empty()
        || host == "localhost"
        || host == "ip6-localhost"
        || host == "ip6-loopback"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".lan")
        || host.ends_with(".home.arpa")
    {
        bail!("Local and private network hostnames are blocked.");
    }
    if host.ends_with(".onion") && !tor_active {
        bail!(".onion URLs require Tor / TailsOS mode (--tor-socks5).");
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        if is_forbidden_host_ip(ip) {
            bail!("Loopback and private IP addresses are blocked.");
        }
    }
    Ok(url)
}

fn validate_resolved_addrs(addrs: Vec<SocketAddr>) -> Result<Vec<SocketAddr>> {
    if addrs.is_empty() {
        bail!("Host did not resolve to any IP address.");
    }
    for addr in &addrs {
        if is_forbidden_host_ip(addr.ip()) {
            bail!("Resolved destination address is loopback or private and is blocked.");
        }
    }
    Ok(addrs)
}

async fn resolve_clearnet_host(host: String, port: u16) -> Result<Vec<SocketAddr>> {
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        return validate_resolved_addrs(vec![SocketAddr::new(ip, port)]);
    }
    let lookup_host = host.clone();
    let resolved = timeout(
        WEB_DNS_TIMEOUT,
        tokio::task::spawn_blocking(move || {
            (lookup_host.as_str(), port)
                .to_socket_addrs()
                .map(|iter| iter.collect::<Vec<_>>())
        }),
    )
    .await
    .map_err(|_| anyhow!("DNS resolution timed out."))?
    .context("DNS resolution task failed")?
    .with_context(|| format!("DNS resolution failed for host '{host}'"))?;
    validate_resolved_addrs(resolved)
}

fn build_web_client(
    tor_proxy: Option<SocketAddr>,
    pinned_resolve: Option<(&str, &[SocketAddr])>,
) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(WEB_TIMEOUT)
        // Always disable automatic redirects so every hop is validated and
        // (in clearnet) DNS-pinned before any socket connection is opened.
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("Mozilla/5.0 (compatible; LUCID-Desktop/0.2)");
    if let Some(proxy_addr) = tor_proxy {
        // socks5h forces DNS resolution inside Tor (zero local DNS leaks)
        // with no clearnet fallback.
        let proxy_url = format!("socks5h://{proxy_addr}");
        let proxy = reqwest::Proxy::all(&proxy_url).context("configure Tor SOCKS5h proxy")?;
        builder = builder.proxy(proxy);
    } else {
        // Clearnet mode must never silently route through ambient proxy env
        // vars, which could bypass destination IP validation.
        builder = builder.no_proxy();
        if let Some((host, addrs)) = pinned_resolve {
            builder = builder.resolve_to_addrs(host, addrs);
        }
    }
    builder.build().context("build outbound web HTTP client")
}

fn resolve_redirect_target(
    current_url: &Url,
    headers: &reqwest::header::HeaderMap,
    tor_active: bool,
) -> Result<Url> {
    let location = headers
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Redirect response missing valid Location header."))?;
    let next_url = current_url
        .join(location)
        .context("Invalid redirect Location URL")?;
    validate_outbound_web_url(next_url.as_str(), tor_active)
        .map_err(|err| anyhow!("Blocked redirect target: {err}"))
}

async fn send_validated_web_get_with_resolver<F, Fut>(
    initial_url: Url,
    initial_query: Option<&[(&str, &str)]>,
    tor_proxy: Option<SocketAddr>,
    mut resolver: F,
) -> Result<(reqwest::Response, Url)>
where
    F: FnMut(String, u16) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<SocketAddr>>>,
{
    let tor_active = tor_proxy.is_some();
    let mut current_url = validate_outbound_web_url(initial_url.as_str(), tor_active)?;
    if let Some(query) = initial_query {
        let mut pairs = current_url.query_pairs_mut();
        for (k, v) in query {
            pairs.append_pair(k, v);
        }
    }

    for hop in 0..=MAX_WEB_REDIRECTS {
        let client = if tor_active {
            // In Tor mode, never perform local DNS resolution; socks5h://
            // resolves the hostname remotely inside the Tor circuit.
            build_web_client(tor_proxy, None)?
        } else {
            let host = current_url
                .host_str()
                .ok_or_else(|| anyhow!("URL must include a hostname."))?
                .to_string();
            let port = current_url
                .port_or_known_default()
                .ok_or_else(|| anyhow!("URL scheme has no default port."))?;
            let addrs = validate_resolved_addrs(resolver(host.clone(), port).await?)?;
            let pin_host = host.trim_matches(['[', ']']);
            build_web_client(None, Some((pin_host, &addrs)))?
        };

        let resp = client.get(current_url.clone()).send().await?;
        let status = resp.status();
        if matches!(
            status,
            reqwest::StatusCode::MOVED_PERMANENTLY
                | reqwest::StatusCode::FOUND
                | reqwest::StatusCode::SEE_OTHER
                | reqwest::StatusCode::TEMPORARY_REDIRECT
                | reqwest::StatusCode::PERMANENT_REDIRECT
        ) {
            if hop >= MAX_WEB_REDIRECTS {
                bail!("Too many redirects (maximum {MAX_WEB_REDIRECTS}).");
            }
            current_url = resolve_redirect_target(&current_url, resp.headers(), tor_active)?;
            continue;
        }
        return Ok((resp, current_url));
    }

    bail!("Too many redirects (maximum {MAX_WEB_REDIRECTS}).")
}

async fn send_validated_web_get(
    initial_url: Url,
    initial_query: Option<&[(&str, &str)]>,
    tor_proxy: Option<SocketAddr>,
) -> Result<(reqwest::Response, Url)> {
    send_validated_web_get_with_resolver(
        initial_url,
        initial_query,
        tor_proxy,
        resolve_clearnet_host,
    )
    .await
}

async fn read_bounded_text(mut response: reqwest::Response) -> Result<String> {
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.context("read HTTP body")? {
        let remaining = MAX_FETCH_BODY_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn decode_html_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&nbsp;", " ")
}

fn strip_html_to_text(html: &str) -> String {
    // Drop <script>, <style>, <noscript>, and <svg> blocks first.
    let mut cleaned = html.to_string();
    for tag in ["script", "style", "noscript", "svg"] {
        let open_pat = format!("<{tag}");
        let close_pat = format!("</{tag}>");
        loop {
            let lower = cleaned.to_ascii_lowercase();
            let Some(start) = lower.find(&open_pat) else {
                break;
            };
            let end = lower[start..]
                .find(&close_pat)
                .map(|rel| start + rel + close_pat.len())
                .unwrap_or(cleaned.len());
            cleaned.replace_range(start..end, " ");
        }
    }

    let mut out = String::with_capacity(cleaned.len().min(MAX_TOOL_OUTPUT_CHARS));
    let mut in_tag = false;
    for ch in cleaned.chars() {
        match ch {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let decoded = decode_html_entities(&out);
    let collapsed = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_output(&collapsed)
}

/// The largest char boundary of `text` at or below `index` (clamped to its length).
fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn extract_ddg_results(html: &str, max_results: usize) -> Vec<(String, String, String)> {
    let mut results = Vec::new();
    let mut cursor = 0usize;
    while results.len() < max_results {
        let Some(rel) = html[cursor..].find("result__a") else {
            break;
        };
        let marker = cursor + rel;
        let a_start = html[..marker].rfind("<a").unwrap_or(marker);
        let Some(tag_end_rel) = html[a_start..].find('>') else {
            break;
        };
        let tag_end = a_start + tag_end_rel;
        let open_tag = &html[a_start..tag_end];
        let Some(close_rel) = html[tag_end..].find("</a>") else {
            break;
        };
        let title_raw = &html[tag_end + 1..tag_end + close_rel];
        let title = strip_html_to_text(title_raw);

        let href = extract_attr(open_tag, "href").unwrap_or_default();
        let resolved_url = unwrap_ddg_redirect(&decode_html_entities(&href));

        let next_chunk_end = floor_char_boundary(html, tag_end + close_rel + 1200);
        let window = &html[tag_end + close_rel..next_chunk_end];
        let snippet = if let Some(s_pos) = window.find("result__snippet") {
            if let Some(gt) = window[s_pos..].find('>') {
                let s_start = s_pos + gt + 1;
                let s_end = window[s_start..]
                    .find("</a>")
                    .or_else(|| window[s_start..].find("</div>"))
                    .or_else(|| window[s_start..].find("</span>"))
                    .map(|r| s_start + r)
                    .unwrap_or(window.len());
                strip_html_to_text(&window[s_start..s_end])
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        if !title.is_empty() && !resolved_url.is_empty() {
            results.push((title, resolved_url, snippet));
        }
        cursor = tag_end + close_rel + 4;
    }
    results
}

fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let end = tag[start..].find('"')? + start;
    Some(tag[start..end].to_string())
}

fn unwrap_ddg_redirect(href: &str) -> String {
    if let Some(idx) = href.find("uddg=") {
        let raw = &href[idx + 5..];
        let encoded = raw.split('&').next().unwrap_or(raw);
        return percent_decode(encoded);
    }
    if href.starts_with("//") {
        return format!("https:{href}");
    }
    href.to_string()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn run_web_search(
    args: &serde_json::Value,
    tor_proxy: Option<std::net::SocketAddr>,
) -> ToolExecutionResult {
    let source = if tor_proxy.is_some() {
        "Built-in · Tor".to_string()
    } else {
        "Built-in".to_string()
    };
    let query = args
        .get("query")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim();
    if query.is_empty() {
        return ToolExecutionResult {
            input_required: None,
            ok: false,
            output: "Search query cannot be empty.".to_string(),
            source,
        };
    }
    let max_results = args
        .get("max_results")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(5)
        .clamp(1, 8) as usize;

    let endpoints: &[&str] = if tor_proxy.is_some() {
        &[DDG_ONION_HTML_URL, DDG_CLEARNET_HTML_URL]
    } else {
        &[DDG_CLEARNET_HTML_URL]
    };

    let mut last_error = String::new();
    for endpoint in endpoints {
        let Ok(endpoint_url) = Url::parse(endpoint) else {
            last_error = "Invalid search endpoint URL.".to_string();
            continue;
        };
        let resp = send_validated_web_get(endpoint_url, Some(&[("q", query)]), tor_proxy).await;
        match resp {
            Ok((response, _final_url)) if response.status().is_success() => {
                let html = match read_bounded_text(response).await {
                    Ok(h) => h,
                    Err(err) => {
                        last_error = err.to_string();
                        continue;
                    }
                };
                if html.contains("anomaly-modal") || html.contains("cc=botnet") {
                    last_error = if tor_proxy.is_some() {
                        "DuckDuckGo temporarily rate-limited this Tor circuit. Try again in a moment."
                            .to_string()
                    } else {
                        "DuckDuckGo temporarily rate-limited this search. Try again in a moment."
                            .to_string()
                    };
                    continue;
                }
                let hits = extract_ddg_results(&html, max_results);
                if hits.is_empty() {
                    return ToolExecutionResult {
                        input_required: None,
                        ok: true,
                        output: format!("No search results found for '{query}'."),
                        source,
                    };
                }
                let mut formatted = String::new();
                for (i, (title, url, snippet)) in hits.iter().enumerate() {
                    formatted.push_str(&format!("{}. {}\n   URL: {}\n", i + 1, title, url));
                    if !snippet.is_empty() {
                        formatted.push_str(&format!("   {}\n", snippet));
                    }
                }
                return ToolExecutionResult {
                    input_required: None,
                    ok: true,
                    output: truncate_output(formatted.trim()),
                    source,
                };
            }
            Ok((response, _)) => {
                last_error = format!(
                    "Search endpoint returned HTTP {}",
                    response.status().as_u16()
                );
            }
            Err(err) => {
                last_error = format!("Search request failed: {err}");
            }
        }
    }

    ToolExecutionResult {
        input_required: None,
        ok: false,
        output: last_error,
        source,
    }
}

async fn run_web_fetch(
    args: &serde_json::Value,
    tor_proxy: Option<std::net::SocketAddr>,
) -> ToolExecutionResult {
    let source = if tor_proxy.is_some() {
        "Built-in · Tor".to_string()
    } else {
        "Built-in".to_string()
    };
    let raw_url = args
        .get("url")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let url = match validate_outbound_web_url(raw_url, tor_proxy.is_some()) {
        Ok(u) => u,
        Err(err) => {
            return ToolExecutionResult {
                input_required: None,
                ok: false,
                output: err.to_string(),
                source,
            };
        }
    };
    match send_validated_web_get(url.clone(), None, tor_proxy).await {
        Ok((resp, final_url)) if resp.status().is_success() => {
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            match read_bounded_text(resp).await {
                Ok(body) => {
                    let extracted = if content_type.contains("html") || body.contains("<html") {
                        strip_html_to_text(&body)
                    } else {
                        truncate_output(&body)
                    };
                    ToolExecutionResult {
                        input_required: None,
                        ok: true,
                        output: format!("Source: {final_url}\n\n{extracted}"),
                        source,
                    }
                }
                Err(err) => ToolExecutionResult {
                    input_required: None,
                    ok: false,
                    output: err.to_string(),
                    source,
                },
            }
        }
        Ok((resp, _)) => ToolExecutionResult {
            input_required: None,
            ok: false,
            output: format!("HTTP {} fetching {}", resp.status().as_u16(), url),
            source,
        },
        Err(err) => ToolExecutionResult {
            input_required: None,
            ok: false,
            output: format!("Fetch failed: {err}"),
            source,
        },
    }
}

fn resolve_approved_path(
    requested: &str,
    allowed_folders: &[String],
    state_dir: &Path,
) -> Result<PathBuf> {
    if allowed_folders.is_empty() {
        bail!("No local folders have been approved in Tools.");
    }
    let candidate = PathBuf::from(requested.trim());
    let canonical = fs::canonicalize(&candidate).context("Path does not exist")?;
    if is_excluded_skill_path(&canonical, state_dir) {
        bail!("Access denied: path is inside a protected state, config, or key directory.");
    }
    for root in allowed_folders {
        if let Ok(canon_root) = fs::canonicalize(root) {
            if canonical.starts_with(&canon_root) {
                return Ok(canonical);
            }
        }
    }
    bail!("Access denied: path is outside your approved local folders.")
}

fn run_list_local_folder(
    args: &serde_json::Value,
    allowed_folders: &[String],
    state_dir: &Path,
) -> ToolExecutionResult {
    let source = "Built-in · Files".to_string();
    let requested = args
        .get("path")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some(path_str) = requested else {
        if allowed_folders.is_empty() {
            return ToolExecutionResult {
                input_required: None,
                ok: false,
                output: "No local folders have been approved yet.".to_string(),
                source,
            };
        }
        return ToolExecutionResult {
            input_required: None,
            ok: true,
            output: format!("Approved folders:\n{}", allowed_folders.join("\n")),
            source,
        };
    };

    let target = match resolve_approved_path(path_str, allowed_folders, state_dir) {
        Ok(p) => p,
        Err(err) => {
            return ToolExecutionResult {
                input_required: None,
                ok: false,
                output: err.to_string(),
                source,
            };
        }
    };
    let Ok(entries) = fs::read_dir(&target) else {
        return ToolExecutionResult {
            input_required: None,
            ok: false,
            output: "Could not read directory.".to_string(),
            source,
        };
    };
    let mut lines = Vec::new();
    for entry in entries.flatten().take(200) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            "dir"
        } else {
            "file"
        };
        lines.push(format!("[{kind}] {name}"));
    }
    lines.sort();
    ToolExecutionResult {
        input_required: None,
        ok: true,
        output: truncate_output(&format!(
            "Directory: {}\n{}",
            target.display(),
            lines.join("\n")
        )),
        source,
    }
}

fn run_read_local_file(
    args: &serde_json::Value,
    allowed_folders: &[String],
    state_dir: &Path,
) -> ToolExecutionResult {
    let source = "Built-in · Files".to_string();
    let requested = args
        .get("path")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let target = match resolve_approved_path(requested, allowed_folders, state_dir) {
        Ok(p) => p,
        Err(err) => {
            return ToolExecutionResult {
                input_required: None,
                ok: false,
                output: err.to_string(),
                source,
            };
        }
    };
    let bytes = match read_approved_file_bounded(&target, MAX_LOCAL_FILE_BYTES) {
        Ok(bytes) => bytes,
        Err(err) => {
            return ToolExecutionResult {
                input_required: None,
                ok: false,
                output: err.to_string(),
                source,
            };
        }
    };
    match String::from_utf8(bytes) {
        Ok(text) => ToolExecutionResult {
            input_required: None,
            ok: true,
            output: truncate_output(&text),
            source,
        },
        Err(_) => ToolExecutionResult {
            input_required: None,
            ok: false,
            output: "File is binary (only UTF-8 text files can be read).".to_string(),
            source,
        },
    }
}

/// Open `canonical` (already resolved inside an approved folder) without
/// following a final-component symlink, confirm the handle is the same regular
/// file, and read at most `max_bytes` from that handle. Closes the
/// resolve-then-read race where a file is swapped for a symlink or FIFO.
fn read_approved_file_bounded(canonical: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let parent = canonical
        .parent()
        .ok_or_else(|| anyhow!("Path is not a regular file."))?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK keeps a FIFO swapped in at the last moment from hanging open().
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(canonical)
        .map_err(|_| anyhow!("Could not open file (symlinks are not followed)."))?;
    let meta = file
        .metadata()
        .map_err(|_| anyhow!("Could not inspect file."))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!("Path is not a regular file.");
    }
    if meta.len() > max_bytes {
        bail!("File exceeds the 1 MiB read limit.");
    }
    // The directory the path resolved into must still be where it resolves.
    if fs::canonicalize(parent).ok().as_deref() != Some(parent) {
        bail!("Access denied: the file's folder changed while it was being read.");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let on_disk = fs::symlink_metadata(canonical)
            .map_err(|_| anyhow!("Access denied: the file changed while it was being read."))?;
        if on_disk.dev() != meta.dev() || on_disk.ino() != meta.ino() {
            bail!("Access denied: the file changed while it was being read.");
        }
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| anyhow!("Failed to read file: {err}"))?;
    if bytes.len() as u64 > max_bytes {
        bail!("File exceeds the 1 MiB read limit.");
    }
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Dual-Era MCP 2026-07-28 + Legacy JSON-RPC 2.0 Client (Stdio & Streamable HTTP)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct JsonRpcError {
    pub(crate) code: i64,
    message: String,
    data: Option<serde_json::Value>,
}

impl std::fmt::Display for JsonRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

impl std::error::Error for JsonRpcError {}

struct PersistentMcpSession {
    fingerprint: String,
    protocol_version: String,
    instructions: Option<String>,
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    reader: BufReader<tokio::process::ChildStdout>,
    stderr_tail: Arc<tokio::sync::Mutex<String>>,
    next_id: u64,
}

impl PersistentMcpSession {
    async fn shutdown(mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn stderr_snippet(&self) -> String {
        self.stderr_tail.lock().await.trim().to_string()
    }
}

#[derive(Debug, Clone)]
struct HttpMcpNegotiation {
    fingerprint: String,
    protocol_version: String,
    session_id: Option<String>,
    instructions: Option<String>,
    next_id: u64,
}

pub(crate) struct McpProbeResult {
    tools: Vec<McpDiscoveredTool>,
    protocol_version: String,
    server_instructions: Option<String>,
    cache_ttl_ms: Option<u64>,
}

fn mcp_session_pool() -> &'static tokio::sync::Mutex<HashMap<String, PersistentMcpSession>> {
    static POOL: std::sync::OnceLock<tokio::sync::Mutex<HashMap<String, PersistentMcpSession>>> =
        std::sync::OnceLock::new();
    POOL.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}

fn mcp_http_pool() -> &'static tokio::sync::Mutex<HashMap<String, HttpMcpNegotiation>> {
    static HTTP_POOL: std::sync::OnceLock<tokio::sync::Mutex<HashMap<String, HttpMcpNegotiation>>> =
        std::sync::OnceLock::new();
    HTTP_POOL.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}

fn is_modern_mcp_version(version: &str) -> bool {
    version >= MCP_PROTOCOL_VERSION_LATEST
}

fn mcp_meta_envelope(protocol_version: &str) -> serde_json::Value {
    serde_json::json!({
        "io.modelcontextprotocol/protocolVersion": protocol_version,
        "io.modelcontextprotocol/clientInfo": {
            "name": MCP_CLIENT_NAME,
            "version": MCP_CLIENT_VERSION,
        },
        "io.modelcontextprotocol/clientCapabilities": {
            "elicitation": { "form": {} },
            "roots": {}
        },
    })
}

/// Inject mandatory MCP `2026-07-28` self-describing `_meta` envelope into
/// `params` for modern servers; leave `params` untouched for legacy `<= 2025-11-25`.
fn attach_mcp_meta(params: serde_json::Value, protocol_version: &str) -> serde_json::Value {
    if !is_modern_mcp_version(protocol_version) {
        return params;
    }
    let mut obj = match params {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    let mut meta = match obj.remove("_meta") {
        Some(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    if let serde_json::Value::Object(defaults) = mcp_meta_envelope(protocol_version) {
        for (k, v) in defaults {
            meta.entry(k).or_insert(v);
        }
    }
    obj.insert("_meta".to_string(), serde_json::Value::Object(meta));
    serde_json::Value::Object(obj)
}

/// Choose the highest mutually supported MCP protocol version from a server's
/// advertised list (`DiscoverResult.supportedVersions` or `-32022` `data.supported`).
fn select_supported_protocol_version(server_versions: &[String]) -> Option<String> {
    for &supported in MCP_SUPPORTED_VERSIONS {
        if server_versions.iter().any(|v| v.trim() == supported) {
            return Some(supported.to_string());
        }
    }
    None
}

fn extract_supported_versions_from_error(err: &JsonRpcError) -> Vec<String> {
    if err.code != MCP_ERR_UNSUPPORTED_PROTOCOL_VERSION {
        return Vec::new();
    }
    let Some(data) = err.data.as_ref() else {
        return Vec::new();
    };
    let list = data
        .get("supported")
        .or_else(|| data.get("supportedVersions"))
        .and_then(serde_json::Value::as_array);
    list.map(|arr| {
        arr.iter()
            .filter_map(serde_json::Value::as_str)
            .map(ToString::to_string)
            .collect()
    })
    .unwrap_or_default()
}

fn bounded_instructions(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= MCP_MAX_SERVER_INSTRUCTIONS_CHARS {
        return Some(trimmed.to_string());
    }
    let truncated: String = trimmed
        .chars()
        .take(MCP_MAX_SERVER_INSTRUCTIONS_CHARS)
        .collect();
    Some(truncated)
}

pub(crate) fn mcp_server_fingerprint(server: &McpServerConfig) -> String {
    let mut env_pairs: Vec<(&String, &String)> = server.env.iter().collect();
    env_pairs.sort_by(|a, b| a.0.cmp(b.0));
    let mut header_pairs: Vec<(&String, &String)> = server.headers.iter().collect();
    header_pairs.sort_by(|a, b| a.0.cmp(b.0));
    serde_json::json!({
        "transport": server.transport,
        "command": server.command.trim(),
        "args": server.args,
        "env": env_pairs,
        "url": server.url.trim(),
        "headers": header_pairs,
        "oauth_client_id": server.oauth_client_id,
        "preferred_browser_executable": server.preferred_browser_executable.as_deref().map(str::trim),
    })
    .to_string()
}

/// Opaque, process-local binding for composer forms and negotiated HTTP
/// sessions. The raw fingerprint includes credentials and must stay native.
fn mcp_revision(server: &McpServerConfig, login: &str) -> String {
    static KEY: std::sync::OnceLock<ring::hmac::Key> = std::sync::OnceLock::new();
    let key = KEY
        .get_or_init(|| ring::hmac::Key::new(ring::hmac::HMAC_SHA256, Uuid::new_v4().as_bytes()));
    let binding = serde_json::json!([
        server.id,
        server.name,
        server.enabled,
        mcp_server_fingerprint(server),
        login
    ]);
    hex::encode(ring::hmac::sign(key, binding.to_string().as_bytes()).as_ref())
}

fn check_mcp_revision(server: &McpServerConfig, login: &str, revision: &str) -> Result<()> {
    if revision != mcp_revision(server, login) {
        bail!("MCP server or login changed. Reopen the MCP picker and try again.");
    }
    Ok(())
}

/// Canonical SHA-256 fingerprint of a stdio MCP server's executable surface
/// (`command`, `args`, `env`, and `preferred_browser_executable`). Metadata-only
/// edits (server name, tool toggles, status) do not alter this fingerprint.
pub(crate) fn mcp_stdio_exec_fingerprint(server: &McpServerConfig) -> String {
    let mut env_pairs: Vec<(&str, &str)> = server
        .env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    env_pairs.sort_by(|a, b| a.0.cmp(b.0));
    let payload = serde_json::json!({
        "command": server.command.trim(),
        "args": server.args,
        "env": env_pairs,
        "preferred_browser_executable": server
            .preferred_browser_executable
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    })
    .to_string();
    hex::encode(Sha256::digest(payload.as_bytes()))
}

pub(crate) fn is_stdio_mcp_approved(server: &McpServerConfig) -> bool {
    if server.transport != McpTransport::Stdio {
        return true;
    }
    let expected = mcp_stdio_exec_fingerprint(server);
    server.approved_stdio_fingerprint.as_deref() == Some(expected.as_str())
}

fn validate_stdio_mcp_limits(server: &McpServerConfig) -> Result<()> {
    let command = server.command.trim();
    if command.is_empty() {
        bail!("Server command is required for stdio MCP servers.");
    }
    if command.chars().count() > MAX_STDIO_MCP_COMMAND_CHARS
        || command.contains('\0')
        || command.contains('\n')
        || command.contains('\r')
    {
        bail!(
            "Stdio MCP command exceeds {MAX_STDIO_MCP_COMMAND_CHARS} characters or contains control characters."
        );
    }
    if server.args.len() > MAX_STDIO_MCP_ARGS {
        bail!("Stdio MCP server exceeds maximum of {MAX_STDIO_MCP_ARGS} arguments.");
    }
    let mut total_arg_chars = 0usize;
    for arg in &server.args {
        if arg.contains('\0') || arg.contains('\n') || arg.contains('\r') {
            bail!("Stdio MCP arguments must not contain NUL or newline characters.");
        }
        total_arg_chars = total_arg_chars.saturating_add(arg.chars().count());
        if total_arg_chars > MAX_STDIO_MCP_ARGS_TOTAL_CHARS {
            bail!(
                "Stdio MCP arguments exceed the {MAX_STDIO_MCP_ARGS_TOTAL_CHARS}-character limit and cannot be reviewed safely."
            );
        }
    }
    validate_mcp_server_name(&server.name)?;
    if server.env.len() > MAX_STDIO_MCP_ENV_ENTRIES {
        bail!("Stdio MCP server exceeds maximum of {MAX_STDIO_MCP_ENV_ENTRIES} environment variables.");
    }
    for key in server.env.keys() {
        let trimmed = key.trim();
        if trimmed.is_empty() || trimmed.contains('=') || key.chars().any(char::is_control) {
            bail!("Stdio MCP environment variable names must be non-empty and contain no '=' or control characters.");
        }
        if is_blocked_stdio_mcp_env_key(trimmed) {
            bail!(
                "Environment variable {trimmed} is blocked for stdio MCP servers: it can load code other than the confirmed command."
            );
        }
    }
    if let Some(browser) = server
        .preferred_browser_executable
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if browser.chars().count() > MAX_STDIO_MCP_COMMAND_CHARS
            || browser.contains('\0')
            || browser.contains('\n')
            || browser.contains('\r')
        {
            bail!("Preferred browser executable path is invalid or too long.");
        }
    }
    Ok(())
}

/// Server names appear in native dialogs and tool labels: one bounded line.
fn validate_mcp_server_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("Server name is required.");
    }
    if trimmed.chars().count() > MAX_MCP_SERVER_NAME_CHARS || name.chars().any(char::is_control) {
        bail!(
            "MCP server names must be at most {MAX_MCP_SERVER_NAME_CHARS} characters with no newlines or control characters."
        );
    }
    Ok(())
}

fn is_blocked_stdio_mcp_env_key(key: &str) -> bool {
    let upper = key.trim().to_ascii_uppercase();
    if ALLOWED_STDIO_MCP_PYTHON_ENV_KEYS.contains(&upper.as_str()) {
        return false;
    }
    BLOCKED_STDIO_MCP_ENV_KEYS.contains(&upper.as_str())
        || BLOCKED_STDIO_MCP_ENV_PREFIXES
            .iter()
            .any(|prefix| upper.starts_with(prefix))
}

/// Keys whose values are credentials: shown to the operator only by length.
/// Short markers match a whole `_`-separated word only, so `PATH`, `COMPASS`
/// or `KEYCLOAK_URL` stay visible while `GITHUB_PAT` and `API_KEY` are hidden.
/// Paths and certificates are never treated as secrets: they decide what code
/// and trust roots the server uses, so the operator must see them.
fn is_sensitive_env_key(key: &str) -> bool {
    const ANYWHERE: &[&str] = &[
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "PASSPHRASE",
        "APIKEY",
        "ACCESSKEY",
        "PRIVATEKEY",
        "AUTH",
        "CREDENTIAL",
        "COOKIE",
        "SESSION",
        "PRIVATE",
        "SIGNATURE",
    ];
    const WORDS: &[&str] = &["KEY", "PAT", "PASS", "PW", "PWD", "DSN"];
    let upper = key.trim().to_ascii_uppercase();
    if matches!(upper.as_str(), "PWD" | "OLDPWD") {
        return false;
    }
    ANYWHERE.iter().any(|marker| upper.contains(marker))
        || upper
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| WORDS.contains(&word))
}

/// One confirmation line per env var: non-secret values verbatim (JSON-quoted,
/// bounded), credentials by length only, so nothing configured is invisible.
fn format_confirmation_env_line(key: &str, value: &str) -> String {
    let chars = value.chars().count();
    if is_sensitive_env_key(key) {
        return format!("  {key} = (secret, {chars} characters hidden)");
    }
    let shown: String = value.chars().take(MAX_CONFIRM_ENV_VALUE_CHARS).collect();
    let quoted = serde_json::to_string(&shown).unwrap_or_else(|_| format!("{shown:?}"));
    if chars > MAX_CONFIRM_ENV_VALUE_CHARS {
        format!(
            "  {key} = {quoted} ... (+{} more characters)",
            chars - MAX_CONFIRM_ENV_VALUE_CHARS
        )
    } else {
        format!("  {key} = {quoted}")
    }
}

fn format_stdio_mcp_confirmation_message(server: &McpServerConfig, action: &str) -> String {
    let mut env_entries: Vec<(&str, &str)> = server
        .env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    env_entries.sort_unstable();
    // Show every exact argument verbatim (JSON-quoted to preserve boundaries),
    // never truncating or hiding any argument. Overlong arg lists are refused
    // up front by `validate_stdio_mcp_limits`.
    let args_display = if server.args.is_empty() {
        "(none)".to_string()
    } else {
        server
            .args
            .iter()
            .enumerate()
            .map(|(idx, arg)| {
                let quoted = serde_json::to_string(arg).unwrap_or_else(|_| format!("{arg:?}"));
                format!("  [{idx}] {quoted}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut msg = format!(
        "LUCID wants to {action} a local stdio MCP executable:\n\n\
         Server: {}\n\
         Transport: stdio\n\
         Command: {}\n\
         Arguments ({}):\n{args_display}",
        server.name.trim(),
        server.command.trim(),
        server.args.len()
    );
    if !env_entries.is_empty() {
        msg.push_str(&format!("\nEnvironment ({}):", env_entries.len()));
        for (key, value) in env_entries {
            msg.push('\n');
            msg.push_str(&format_confirmation_env_line(key, value));
        }
    }
    if let Some(browser) = server
        .preferred_browser_executable
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        msg.push_str(&format!("\nBrowser executable: {browser}"));
    }
    msg.push_str("\n\nOnly allow executables you trust.");
    msg
}

async fn confirm_stdio_mcp_native(
    app: &AppHandle,
    server: &McpServerConfig,
    action: &str,
) -> Result<bool> {
    validate_stdio_mcp_limits(server)?;
    let app = app.clone();
    let message = format_stdio_mcp_confirmation_message(server, action);
    let title = "Confirm Local MCP Executable".to_string();
    tokio::task::spawn_blocking(move || {
        use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
        app.dialog()
            .message(message)
            .title(title)
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom(
                "Allow".to_string(),
                "Cancel".to_string(),
            ))
            .blocking_show()
    })
    .await
    .context("native MCP confirmation dialog failed")
}

/// Reconcile stdio executable approval when saving an MCP server config.
/// Strips any incoming `approved_stdio_fingerprint` from WebView IPC so JS can
/// never forge approval; preserves existing approval only when the executable
/// fingerprint is byte-for-byte identical.
fn reconcile_stdio_mcp_approval<F>(
    existing: Option<&McpServerConfig>,
    incoming: &mut McpServerConfig,
    confirm: F,
) -> Result<()>
where
    F: FnOnce(&McpServerConfig) -> Result<bool>,
{
    incoming.approved_stdio_fingerprint = None;
    if incoming.transport != McpTransport::Stdio {
        return Ok(());
    }
    validate_stdio_mcp_limits(incoming)?;
    let new_fp = mcp_stdio_exec_fingerprint(incoming);
    let same_existing_exec = existing.is_some_and(|prev| {
        prev.transport == McpTransport::Stdio && mcp_stdio_exec_fingerprint(prev) == new_fp
    });
    if same_existing_exec {
        if let Some(prev) = existing {
            if prev.approved_stdio_fingerprint.as_deref() == Some(new_fp.as_str()) {
                incoming.approved_stdio_fingerprint = Some(new_fp);
                return Ok(());
            }
        }
        // Allow disabling an unconfirmed legacy config without prompting or
        // granting approval.
        if !incoming.enabled {
            return Ok(());
        }
    }

    if !confirm(incoming)? {
        bail!("Stdio MCP executable registration was cancelled by operator.");
    }
    incoming.approved_stdio_fingerprint = Some(new_fp);
    Ok(())
}

/// Ensure a stdio MCP server has native operator approval for its exact current
/// executable fingerprint before spawning any child process. Approval is only
/// granted while the saved server still has that exact fingerprint: a server
/// deleted or edited while the dialog was open is never revived. Callers hold
/// [`tools_state_lock`].
fn ensure_stdio_mcp_start_approved<F>(
    state_dir: &Path,
    server: &mut McpServerConfig,
    confirm: F,
) -> Result<()>
where
    F: FnOnce(&McpServerConfig) -> Result<bool>,
{
    if server.transport != McpTransport::Stdio {
        return Ok(());
    }
    validate_stdio_mcp_limits(server)?;
    if is_stdio_mcp_approved(server) {
        return Ok(());
    }
    if !confirm(server)? {
        bail!("Stdio MCP executable launch was cancelled by operator.");
    }
    let approved_fp = mcp_stdio_exec_fingerprint(server);
    let mut state = load_tools_state(state_dir);
    let Some(saved) = state.mcp_servers.iter_mut().find(|s| {
        s.id == server.id
            && s.transport == McpTransport::Stdio
            && mcp_stdio_exec_fingerprint(s) == approved_fp
    }) else {
        bail!("This MCP server was changed or removed while awaiting confirmation. Try again.");
    };
    saved.approved_stdio_fingerprint = Some(approved_fp.clone());
    save_tools_state(state_dir, &state)?;
    server.approved_stdio_fingerprint = Some(approved_fp);
    Ok(())
}

/// Canonical SHA-256 fingerprint of a Streamable HTTP MCP server's endpoint
/// including the URL, sorted headers and optional OAuth client ID. Changing
/// any of these invalidates operator approval.
pub(crate) fn mcp_http_exec_fingerprint(server: &McpServerConfig) -> String {
    let mut header_pairs: Vec<(&str, &str)> = server
        .headers
        .iter()
        .map(|(k, v)| (k.trim(), v.trim()))
        .collect();
    header_pairs.sort_by(|a, b| a.0.cmp(b.0));
    let mut payload = serde_json::json!({
        "transport": "http",
        "url": server.url.trim(),
        "headers": header_pairs,
    });
    // Preserve existing approvals when there is no client ID override.
    if let Some(id) = &server.oauth_client_id {
        payload["oauth_client_id"] = serde_json::json!(id);
    }
    hex::encode(Sha256::digest(payload.to_string().as_bytes()))
}

pub(crate) fn is_http_mcp_approved(server: &McpServerConfig) -> bool {
    if server.transport != McpTransport::Http {
        return true;
    }
    let expected = mcp_http_exec_fingerprint(server);
    server.approved_http_fingerprint.as_deref() == Some(expected.as_str())
}

fn validate_mcp_http_server(server: &McpServerConfig) -> Result<Url> {
    validate_mcp_server_name(&server.name)?;
    let url = validate_mcp_http_url(&server.url)?;
    if let Some(id) = &server.oauth_client_id {
        mcp_oauth::validate_client_id(id)?;
    }
    if server.headers.len() > MAX_HTTP_MCP_HEADERS {
        bail!("MCP HTTP server exceeds maximum of {MAX_HTTP_MCP_HEADERS} headers.");
    }
    for (k, v) in &server.headers {
        let key = k.trim();
        if key.is_empty()
            || k.chars().any(char::is_control)
            || reqwest::header::HeaderName::from_bytes(key.as_bytes()).is_err()
        {
            bail!(
                "MCP HTTP header names must be non-empty HTTP tokens with no control characters."
            );
        }
        if v.contains('\0') || v.contains('\r') || v.contains('\n') {
            bail!("MCP HTTP header values must not contain control characters.");
        }
    }
    Ok(url)
}

/// Format the native confirmation dialog for a Streamable HTTP MCP server.
/// Shows exact URL, transport, and header names only — never header values or secrets.
fn format_http_mcp_confirmation_message(server: &McpServerConfig, action: &str) -> String {
    let mut header_names: Vec<&str> = server
        .headers
        .keys()
        .map(|k| k.trim())
        .filter(|k| !k.is_empty())
        .collect();
    header_names.sort_unstable();
    let headers_display = if header_names.is_empty() {
        "(none)".to_string()
    } else {
        header_names.join(", ")
    };
    format!(
        "LUCID wants to {action} an HTTP MCP endpoint:\n\n\
         Server: {}\n\
         Transport: Streamable HTTP\n\
         URL: {}\n\
         OAuth client ID: {}\n\
         Header names: {headers_display}\n\n\
         Only allow endpoints you trust.",
        server.name.trim(),
        server.url.trim(),
        server.oauth_client_id.as_deref().unwrap_or("automatic"),
    )
}

async fn confirm_http_mcp_native(
    app: &AppHandle,
    server: &McpServerConfig,
    action: &str,
) -> Result<bool> {
    validate_mcp_http_server(server)?;
    confirm_mcp_native(
        app,
        "Confirm HTTP MCP Endpoint",
        format_http_mcp_confirmation_message(server, action),
    )
    .await
}

async fn confirm_mcp_native(app: &AppHandle, title: &str, message: String) -> Result<bool> {
    let app = app.clone();
    let title = title.to_owned();
    tokio::task::spawn_blocking(move || {
        use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
        app.dialog()
            .message(message)
            .title(title)
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom(
                "Allow".to_string(),
                "Cancel".to_string(),
            ))
            .blocking_show()
    })
    .await
    .context("native MCP confirmation dialog failed")
}

fn reconcile_http_mcp_approval<F>(
    existing: Option<&McpServerConfig>,
    incoming: &mut McpServerConfig,
    confirm: F,
) -> Result<()>
where
    F: FnOnce(&McpServerConfig) -> Result<bool>,
{
    incoming.approved_http_fingerprint = None;
    if incoming.transport != McpTransport::Http {
        return Ok(());
    }
    validate_mcp_http_server(incoming)?;
    let new_fp = mcp_http_exec_fingerprint(incoming);
    let same_existing_endpoint = existing.is_some_and(|prev| {
        prev.transport == McpTransport::Http && mcp_http_exec_fingerprint(prev) == new_fp
    });
    if same_existing_endpoint {
        if let Some(prev) = existing {
            if prev.approved_http_fingerprint.as_deref() == Some(new_fp.as_str()) {
                incoming.approved_http_fingerprint = Some(new_fp);
                return Ok(());
            }
        }
        if !incoming.enabled {
            return Ok(());
        }
    }

    if !confirm(incoming)? {
        bail!("HTTP MCP endpoint registration was cancelled by operator.");
    }
    incoming.approved_http_fingerprint = Some(new_fp);
    Ok(())
}

/// HTTP twin of [`ensure_stdio_mcp_start_approved`]. Callers hold [`tools_state_lock`].
fn ensure_http_mcp_start_approved<F>(
    state_dir: &Path,
    server: &mut McpServerConfig,
    confirm: F,
) -> Result<()>
where
    F: FnOnce(&McpServerConfig) -> Result<bool>,
{
    if server.transport != McpTransport::Http {
        return Ok(());
    }
    validate_mcp_http_server(server)?;
    if is_http_mcp_approved(server) {
        return Ok(());
    }
    if !confirm(server)? {
        bail!("HTTP MCP endpoint connection was cancelled by operator.");
    }
    let approved_fp = mcp_http_exec_fingerprint(server);
    let mut state = load_tools_state(state_dir);
    let Some(saved) = state.mcp_servers.iter_mut().find(|s| {
        s.id == server.id
            && s.transport == McpTransport::Http
            && mcp_http_exec_fingerprint(s) == approved_fp
    }) else {
        bail!("This MCP server was changed or removed while awaiting confirmation. Try again.");
    };
    saved.approved_http_fingerprint = Some(approved_fp.clone());
    save_tools_state(state_dir, &state)?;
    server.approved_http_fingerprint = Some(approved_fp);
    Ok(())
}

fn validate_mcp_http_url(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    if trimmed.chars().count() > MAX_HTTP_MCP_URL_CHARS
        || trimmed.contains('\0')
        || trimmed.contains('\r')
        || trimmed.contains('\n')
    {
        bail!("MCP Streamable HTTP URL exceeds {MAX_HTTP_MCP_URL_CHARS} characters or is invalid.");
    }
    let parsed = Url::parse(trimmed).context("MCP Streamable HTTP URL is invalid.")?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => bail!("MCP HTTP endpoint must use http:// or https:// (got '{other}')."),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("MCP HTTP endpoint URL must not contain embedded credentials; use Headers instead.");
    }
    let host = parsed.host_str().unwrap_or_default();
    if host.is_empty() {
        bail!("MCP HTTP endpoint must include a host.");
    }
    if parsed.scheme() == "http" && !is_loopback_mcp_host(host) {
        bail!("Remote MCP HTTP endpoints must use https://; plain http:// is allowed only for this device (127.0.0.1, ::1, or localhost).");
    }
    Ok(parsed)
}

/// Hosts that never leave this device, so plain HTTP cannot be observed in transit.
fn is_loopback_mcp_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn newest_child_subdir(parent: &Path, nested: Option<&str>) -> Option<PathBuf> {
    let read_dir = fs::read_dir(parent).ok()?;
    let mut dirs_found: Vec<PathBuf> = read_dir
        .filter_map(|e| {
            let path = e.ok()?.path();
            let candidate = match nested {
                Some(sub) => path.join(sub),
                None => path,
            };
            candidate.is_dir().then_some(candidate)
        })
        .collect();
    dirs_found.sort();
    dirs_found.pop()
}

/// Build ordered candidate search directories so GUI-launched apps on macOS,
/// Linux, and Windows still discover LUCID's managed Node.js LTS runtime as
/// well as Homebrew, official installers, winget, Volta, fnm, nvm/nvm-windows,
/// Scoop, Chocolatey, and user-local bins without requiring an app restart.
fn augmented_mcp_search_dirs(state_dir: Option<&Path>) -> Vec<PathBuf> {
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let mut entries: Vec<PathBuf> = Vec::new();
    if let Some(dir) = state_dir.and_then(|root| managed_node_bin_dir(root, cfg!(windows))) {
        entries.push(dir);
    }
    for dir in std::env::split_paths(&existing).filter(|p| !p.as_os_str().is_empty()) {
        if !entries.iter().any(|existing_dir| existing_dir == &dir) {
            entries.push(dir);
        }
    }
    let mut extras: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        extras.push(PathBuf::from("/opt/homebrew/bin"));
        extras.push(PathBuf::from("/usr/local/bin"));
    }
    #[cfg(target_os = "linux")]
    {
        extras.push(PathBuf::from("/usr/local/bin"));
    }
    #[cfg(windows)]
    {
        for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(base) = std::env::var_os(env_key) {
                extras.push(PathBuf::from(base).join("nodejs"));
            }
        }
        extras.push(PathBuf::from(r"C:\Program Files\nodejs"));
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            let local_root = PathBuf::from(local_app_data);
            extras.push(local_root.join("Programs").join("nodejs"));
            extras.push(local_root.join("Volta").join("bin"));
            let fnm_versions = local_root.join("fnm").join("node-versions");
            if let Some(newest) = newest_child_subdir(&fnm_versions, Some("installation")) {
                extras.push(newest);
            }
        }
        if let Some(app_data) = std::env::var_os("APPDATA") {
            let roaming_root = PathBuf::from(app_data);
            extras.push(roaming_root.join("npm"));
            let fnm_versions = roaming_root.join("fnm").join("node-versions");
            if let Some(newest) = newest_child_subdir(&fnm_versions, Some("installation")) {
                extras.push(newest);
            }
            let nvm_dir = roaming_root.join("nvm");
            if let Some(newest) = newest_child_subdir(&nvm_dir, None) {
                extras.push(newest);
            }
        }
        if let Some(nvm_symlink) = std::env::var_os("NVM_SYMLINK") {
            extras.push(PathBuf::from(nvm_symlink));
        }
        if let Some(nvm_home) = std::env::var_os("NVM_HOME") {
            if let Some(newest) = newest_child_subdir(&PathBuf::from(nvm_home), None) {
                extras.push(newest);
            }
        }
        if let Some(choco) = std::env::var_os("ChocolateyInstall") {
            extras.push(PathBuf::from(choco).join("bin"));
        } else {
            extras.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin"));
        }
    }
    if let Some(home) = dirs::home_dir() {
        extras.push(home.join(".volta").join("bin"));
        extras.push(home.join(".local").join("bin"));
        extras.push(home.join(".npm-global").join("bin"));
        extras.push(home.join(".asdf").join("shims"));
        extras.push(home.join(".mise").join("shims"));
        #[cfg(windows)]
        {
            extras.push(home.join("scoop").join("shims"));
            extras.push(
                home.join("scoop")
                    .join("apps")
                    .join("nodejs")
                    .join("current"),
            );
            extras.push(
                home.join("scoop")
                    .join("apps")
                    .join("nodejs-lts")
                    .join("current"),
            );
        }
        let nvm_versions = home.join(".nvm").join("versions").join("node");
        if let Some(newest) = newest_child_subdir(&nvm_versions, Some("bin")) {
            extras.push(newest);
        }
        let fnm_versions = home.join(".fnm").join("node-versions");
        if let Some(newest) = newest_child_subdir(&fnm_versions, Some("installation/bin")) {
            extras.push(newest);
        }
    }
    for dir in extras {
        if dir.is_dir() && !entries.iter().any(|existing_dir| existing_dir == &dir) {
            entries.push(dir);
        }
    }
    entries
}

fn direct_windows_node_cli(dir: &Path, cli_js: &str) -> Option<(PathBuf, PathBuf)> {
    let node_exe = dir.join("node.exe");
    let script = dir
        .join("node_modules")
        .join("npm")
        .join("bin")
        .join(cli_js);
    if node_exe.is_file() && script.is_file() {
        Some((node_exe, script))
    } else {
        None
    }
}

/// Resolve an MCP stdio command to an absolute executable path across
/// `search_dirs`. On Windows, upgrades `npx`/`npm` (and `.cmd` shims alongside
/// `node.exe`) to launch `node.exe <npx-cli.js|npm-cli.js>` directly, avoiding
/// `cmd.exe` quoting pitfalls (CVE-2024-24576), console flashes, and orphaned
/// child processes while still supporting Volta (`npx.exe`) and Scoop shims.
fn resolve_stdio_command_in_dirs(
    raw_cmd: &str,
    args: &[String],
    search_dirs: &[PathBuf],
    is_windows: bool,
) -> (std::ffi::OsString, Vec<std::ffi::OsString>) {
    let passthrough_args: Vec<std::ffi::OsString> =
        args.iter().map(std::ffi::OsString::from).collect();
    let has_path_sep = raw_cmd.contains('/') || raw_cmd.contains('\\');

    if has_path_sep {
        if is_windows {
            let path = Path::new(raw_cmd);
            let file_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let cli_js = match file_name.as_str() {
                "npx" | "npx.cmd" => Some("npx-cli.js"),
                "npm" | "npm.cmd" => Some("npm-cli.js"),
                _ => None,
            };
            if let (Some(cli_js), Some(parent)) = (cli_js, path.parent()) {
                if let Some((node_exe, script)) = direct_windows_node_cli(parent, cli_js) {
                    let mut full_args = Vec::with_capacity(args.len() + 1);
                    full_args.push(script.into_os_string());
                    full_args.extend(passthrough_args);
                    return (node_exe.into_os_string(), full_args);
                }
            }
        }
        return (std::ffi::OsString::from(raw_cmd), passthrough_args);
    }

    if is_windows {
        let lower = raw_cmd.to_ascii_lowercase();
        let node_cli_target = match lower.as_str() {
            "npx" | "npx.cmd" => Some(("npx", "npx-cli.js")),
            "npm" | "npm.cmd" => Some(("npm", "npm-cli.js")),
            _ => None,
        };

        for dir in search_dirs {
            if let Some((stem, cli_js)) = node_cli_target {
                if let Some((node_exe, script)) = direct_windows_node_cli(dir, cli_js) {
                    let mut full_args = Vec::with_capacity(args.len() + 1);
                    full_args.push(script.into_os_string());
                    full_args.extend(passthrough_args);
                    return (node_exe.into_os_string(), full_args);
                }
                for ext in ["exe", "cmd", "bat", "com"] {
                    let candidate = dir.join(format!("{stem}.{ext}"));
                    if candidate.is_file() {
                        return (candidate.into_os_string(), passthrough_args);
                    }
                }
            } else {
                let has_win_ext = lower.ends_with(".exe")
                    || lower.ends_with(".cmd")
                    || lower.ends_with(".bat")
                    || lower.ends_with(".com");
                if has_win_ext {
                    let candidate = dir.join(raw_cmd);
                    if candidate.is_file() {
                        return (candidate.into_os_string(), passthrough_args);
                    }
                } else {
                    for ext in ["exe", "cmd", "bat", "com"] {
                        let candidate = dir.join(format!("{raw_cmd}.{ext}"));
                        if candidate.is_file() {
                            return (candidate.into_os_string(), passthrough_args);
                        }
                    }
                    let exact = dir.join(raw_cmd);
                    if exact.is_file() {
                        return (exact.into_os_string(), passthrough_args);
                    }
                }
            }
        }
        return (std::ffi::OsString::from(raw_cmd), passthrough_args);
    }

    for dir in search_dirs {
        let candidate = dir.join(raw_cmd);
        if candidate.is_file() {
            return (candidate.into_os_string(), passthrough_args);
        }
    }
    (std::ffi::OsString::from(raw_cmd), passthrough_args)
}

/// Close and terminate a persistent MCP server session if running (e.g. when
/// the user disables or removes the server, closing isolated browser profiles).
pub async fn close_mcp_session(server_id: &str) {
    let removed = {
        let mut pool = mcp_session_pool().lock().await;
        pool.remove(server_id)
    };
    if let Some(session) = removed {
        session.shutdown().await;
    }
    let mut http_pool = mcp_http_pool().lock().await;
    http_pool.remove(server_id);
}

/// Terminate every running MCP child process cleanly on app exit.
pub async fn shutdown_all_mcp_sessions() {
    let drained: Vec<PersistentMcpSession> = {
        let mut pool = mcp_session_pool().lock().await;
        pool.drain().map(|(_, s)| s).collect()
    };
    for session in drained {
        session.shutdown().await;
    }
    let mut http_pool = mcp_http_pool().lock().await;
    http_pool.clear();
}

struct RawStdioChild {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    reader: BufReader<tokio::process::ChildStdout>,
    stderr_tail: Arc<tokio::sync::Mutex<String>>,
}

/// When launching `chrome-devtools-mcp` without an explicit `--executablePath`
/// (and outside CDP Attach mode), automatically point it at an installed
/// Chromium browser (e.g. Microsoft Edge on a chromeless Windows 11 PC) if
/// Google Chrome is not present.
fn ensure_chromium_fallback_arg(
    args: &mut Vec<String>,
    preferred_executable: Option<&str>,
    detected: &[DetectedChromiumBrowser],
) {
    if !args.iter().any(|a| a.contains("chrome-devtools-mcp")) {
        return;
    }
    let has_exec = get_arg_flag_value(args, "--executablePath").is_some()
        || get_arg_flag_value(args, "-e").is_some();
    let is_attach = get_arg_flag_value(args, "--browserUrl").is_some()
        || get_arg_flag_value(args, "-u").is_some()
        || args
            .iter()
            .any(|a| a == "--auto-connect" || a == "--autoConnect");
    if has_exec || is_attach {
        return;
    }
    let has_google_chrome = detected.iter().any(|b| b.id == "chrome");
    if has_google_chrome {
        return;
    }
    let fallback = preferred_executable
        .map(str::trim)
        .filter(|p| !p.is_empty() && Path::new(p).is_file())
        .map(ToString::to_string)
        .or_else(|| detected.first().map(|b| b.executable_path.clone()));
    if let Some(exec_path) = fallback {
        args.push("--executablePath".to_string());
        args.push(exec_path);
    }
}

fn is_allowed_inherited_stdio_env(key: &std::ffi::OsStr) -> bool {
    let Some(name) = key.to_str() else {
        return false;
    };
    STDIO_MCP_ALLOWED_INHERITED_ENV
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(name))
}

fn build_stdio_mcp_env<I>(
    inherited: I,
    server_env: &HashMap<String, String>,
    search_dirs: &[PathBuf],
) -> Vec<(std::ffi::OsString, std::ffi::OsString)>
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    let mut out: Vec<(std::ffi::OsString, std::ffi::OsString)> = Vec::new();
    for (k, v) in inherited {
        if !is_allowed_inherited_stdio_env(&k) {
            continue;
        }
        // Explicitly configured server.env entries take precedence below.
        if server_env
            .keys()
            .any(|custom| k.to_str().is_some_and(|ks| ks.eq_ignore_ascii_case(custom)))
        {
            continue;
        }
        out.push((k, v));
    }

    let has_custom_path = server_env.keys().any(|k| k.eq_ignore_ascii_case("PATH"));
    if !has_custom_path {
        if let Ok(path) = std::env::join_paths(search_dirs) {
            out.push((std::ffi::OsString::from("PATH"), path));
        }
    }

    let mut explicit_entries: Vec<(&String, &String)> = server_env.iter().collect();
    explicit_entries.sort_by(|a, b| a.0.cmp(b.0));
    for (k, v) in explicit_entries {
        out.push((std::ffi::OsString::from(k), std::ffi::OsString::from(v)));
    }
    out
}

fn spawn_raw_stdio_child(
    server: &McpServerConfig,
    state_dir: Option<&Path>,
) -> Result<RawStdioChild> {
    validate_stdio_mcp_limits(server)?;
    if !is_stdio_mcp_approved(server) {
        bail!(
            "Refusing to start unapproved stdio MCP executable '{}'. Confirm the server in Tools Hub first.",
            server.name
        );
    }
    let raw_cmd = server.command.trim();
    let mut effective_args = server.args.clone();
    if effective_args
        .iter()
        .any(|a| a.contains("chrome-devtools-mcp"))
    {
        let detected = detect_installed_chromium_browsers();
        ensure_chromium_fallback_arg(
            &mut effective_args,
            server.preferred_browser_executable.as_deref(),
            &detected,
        );
    }
    let search_dirs = augmented_mcp_search_dirs(state_dir);
    let (resolved_program, resolved_args) =
        resolve_stdio_command_in_dirs(raw_cmd, &effective_args, &search_dirs, cfg!(windows));
    let child_env = build_stdio_mcp_env(std::env::vars_os(), &server.env, &search_dirs);

    let mut cmd = Command::new(&resolved_program);
    cmd.args(&resolved_args)
        .env_clear()
        .envs(child_env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn().map_err(|err| {
        let is_npx = raw_cmd.eq_ignore_ascii_case("npx") || raw_cmd.eq_ignore_ascii_case("npx.cmd");
        if is_npx && err.kind() == std::io::ErrorKind::NotFound {
            #[cfg(windows)]
            {
                anyhow!(
                    "Node.js (npx) was not found. Install Node.js LTS from https://nodejs.org (or run `winget install OpenJS.NodeJS.LTS`), then try again."
                )
            }
            #[cfg(not(windows))]
            {
                anyhow!(
                    "Node.js (npx) was not found. Install Node.js (which includes npx) and try again."
                )
            }
        } else {
            anyhow!(
                "Failed to launch MCP server '{raw_cmd}' ({}): {err}",
                resolved_program.to_string_lossy()
            )
        }
    })?;

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("MCP server stdin unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("MCP server stdout unavailable"))?;
    let stderr_tail = Arc::new(tokio::sync::Mutex::new(String::new()));
    if let Some(mut stderr) = child.stderr.take() {
        let sink = Arc::clone(&stderr_tail);
        tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&chunk[..n]);
                let mut guard = sink.lock().await;
                guard.push_str(&text);
                if guard.len() > MCP_MAX_STDERR_CAPTURE_BYTES {
                    let excess = guard.len() - MCP_MAX_STDERR_CAPTURE_BYTES;
                    let mut cut = excess;
                    while cut < guard.len() && !guard.is_char_boundary(cut) {
                        cut += 1;
                    }
                    guard.drain(..cut);
                }
            }
        });
    }

    Ok(RawStdioChild {
        child,
        stdin,
        reader: BufReader::new(stdout),
        stderr_tail,
    })
}

async fn run_legacy_stdio_initialize(
    stdin: &mut tokio::process::ChildStdin,
    reader: &mut BufReader<tokio::process::ChildStdout>,
    req_id: u64,
    requested_version: &str,
) -> Result<(String, Option<String>)> {
    let init_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "initialize",
        "params": {
            "protocolVersion": requested_version,
            "capabilities": {},
            "clientInfo": {
                "name": MCP_CLIENT_NAME,
                "version": MCP_CLIENT_VERSION,
            }
        }
    });
    write_jsonrpc_line(stdin, &init_req).await?;
    let init_resp = read_jsonrpc_response(stdin, reader, req_id).await?;
    let negotiated = init_resp
        .get("protocolVersion")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(requested_version)
        .to_string();
    let instructions = bounded_instructions(
        init_resp
            .get("instructions")
            .and_then(serde_json::Value::as_str),
    );
    let notif = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    write_jsonrpc_line(stdin, &notif).await?;
    Ok((negotiated, instructions))
}

async fn spawn_mcp_session(
    server: &McpServerConfig,
    state_dir: Option<&Path>,
) -> Result<PersistentMcpSession> {
    let RawStdioChild {
        mut child,
        mut stdin,
        mut reader,
        stderr_tail,
    } = spawn_raw_stdio_child(server, state_dir)?;

    // MCP 2026-07-28 dual-era startup: try stateless `server/discover` first.
    // Modern 2026-07-28 servers return `DiscoverResult` in 1 round trip with no
    // handshake; legacy servers (`<= 2025-11-25`) return `-32022` or `-32601`
    // (or reject pre-init calls), in which case we fall back cleanly to the
    // legacy `initialize` + `notifications/initialized` handshake.
    let discover_res = timeout(MCP_STARTUP_TIMEOUT, async {
        let discover_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover",
            "params": attach_mcp_meta(serde_json::json!({}), MCP_PROTOCOL_VERSION_LATEST),
        });
        write_jsonrpc_line(&mut stdin, &discover_req).await?;
        read_jsonrpc_response(&mut stdin, &mut reader, 1).await
    })
    .await;

    match discover_res {
        Ok(Ok(discover)) => {
            let advertised: Vec<String> = discover
                .get("supportedVersions")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let negotiated = select_supported_protocol_version(&advertised)
                .unwrap_or_else(|| MCP_PROTOCOL_VERSION_LATEST.to_string());
            let instructions = bounded_instructions(
                discover
                    .get("instructions")
                    .and_then(serde_json::Value::as_str),
            );
            Ok(PersistentMcpSession {
                fingerprint: mcp_server_fingerprint(server),
                protocol_version: negotiated,
                instructions,
                child,
                stdin,
                reader,
                stderr_tail,
                next_id: 2,
            })
        }
        Ok(Err(err)) => {
            // Check whether server advertised a supported legacy version via -32022.
            let legacy_version = err
                .downcast_ref::<JsonRpcError>()
                .and_then(|rpc_err| {
                    let advertised = extract_supported_versions_from_error(rpc_err);
                    select_supported_protocol_version(&advertised)
                })
                .filter(|v| !is_modern_mcp_version(v))
                .unwrap_or_else(|| MCP_PROTOCOL_VERSION_LEGACY_DEFAULT.to_string());

            // If the child stayed alive after refusing `server/discover`, run
            // legacy `initialize` on the same pipe; if it closed stdout/exited
            // on pre-init methods, respawn once directly into legacy `initialize`.
            let child_alive = matches!(child.try_wait(), Ok(None));
            let legacy_attempt = if child_alive {
                timeout(
                    MCP_STARTUP_TIMEOUT,
                    run_legacy_stdio_initialize(&mut stdin, &mut reader, 2, &legacy_version),
                )
                .await
            } else {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let RawStdioChild {
                    child: c2,
                    stdin: mut s2,
                    reader: mut r2,
                    stderr_tail: e2,
                } = spawn_raw_stdio_child(server, state_dir)?;
                let res = timeout(
                    MCP_STARTUP_TIMEOUT,
                    run_legacy_stdio_initialize(&mut s2, &mut r2, 1, &legacy_version),
                )
                .await;
                child = c2;
                stdin = s2;
                reader = r2;
                match res {
                    Ok(Ok((negotiated, instructions))) => {
                        return Ok(PersistentMcpSession {
                            fingerprint: mcp_server_fingerprint(server),
                            protocol_version: negotiated,
                            instructions,
                            child,
                            stdin,
                            reader,
                            stderr_tail: e2,
                            next_id: 2,
                        });
                    }
                    Ok(Err(init_err)) => {
                        let snippet = e2.lock().await.trim().to_string();
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        if snippet.is_empty() {
                            return Err(init_err);
                        }
                        bail!("{init_err} ({snippet})");
                    }
                    Err(_) => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        bail!(
                            "MCP server '{}' timed out starting after {}s.",
                            server.name,
                            MCP_STARTUP_TIMEOUT.as_secs()
                        );
                    }
                }
            };

            match legacy_attempt {
                Ok(Ok((negotiated, instructions))) => Ok(PersistentMcpSession {
                    fingerprint: mcp_server_fingerprint(server),
                    protocol_version: negotiated,
                    instructions,
                    child,
                    stdin,
                    reader,
                    stderr_tail,
                    next_id: 3,
                }),
                Ok(Err(init_err)) => {
                    let snippet = stderr_tail.lock().await.trim().to_string();
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    if snippet.is_empty() {
                        Err(init_err)
                    } else {
                        bail!("{init_err} ({snippet})")
                    }
                }
                Err(_) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    bail!(
                        "MCP server '{}' timed out starting after {}s.",
                        server.name,
                        MCP_STARTUP_TIMEOUT.as_secs()
                    )
                }
            }
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            bail!(
                "MCP server '{}' timed out starting after {}s.",
                server.name,
                MCP_STARTUP_TIMEOUT.as_secs()
            )
        }
    }
}

async fn mcp_stdio_exchange(
    server: &McpServerConfig,
    state_dir: Option<&Path>,
    method: &str,
    params: serde_json::Value,
    request_timeout: Duration,
) -> Result<(serde_json::Value, String, Option<String>)> {
    let server_key = if server.id.trim().is_empty() {
        format!("ephemeral:{}", server.name)
    } else {
        server.id.clone()
    };
    let fingerprint = mcp_server_fingerprint(server);

    for attempt in 0..2 {
        let existing = {
            let mut pool = mcp_session_pool().lock().await;
            pool.remove(&server_key)
        };
        let mut session = if let Some(mut s) = existing {
            if s.fingerprint == fingerprint && s.is_alive() {
                s
            } else {
                s.shutdown().await;
                spawn_mcp_session(server, state_dir).await?
            }
        } else {
            spawn_mcp_session(server, state_dir).await?
        };

        mcp_mrtr::check_submission(&params, &session.protocol_version, attempt)?;
        let id = session.next_id;
        session.next_id = session.next_id.saturating_add(1);
        let req_params = attach_mcp_meta(params.clone(), &session.protocol_version);
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": req_params,
        });

        let exchange = timeout(request_timeout, async {
            write_jsonrpc_line(&mut session.stdin, &req).await?;
            read_jsonrpc_response(&mut session.stdin, &mut session.reader, id).await
        })
        .await;

        match exchange {
            Ok(Ok(value)) => {
                let version = session.protocol_version.clone();
                let instructions = session.instructions.clone();
                let mut pool = mcp_session_pool().lock().await;
                if let Some(old) = pool.insert(server_key, session) {
                    drop(pool);
                    old.shutdown().await;
                }
                return Ok((value, version, instructions));
            }
            Ok(Err(err)) => {
                // Handle runtime -32022 UnsupportedProtocolVersion cleanly by
                // updating negotiated version and retrying once.
                if let Some(rpc_err) = err.downcast_ref::<JsonRpcError>() {
                    let advertised = extract_supported_versions_from_error(rpc_err);
                    if let Some(next_ver) = select_supported_protocol_version(&advertised) {
                        if next_ver != session.protocol_version && attempt == 0 {
                            session.protocol_version = next_ver;
                            let mut pool = mcp_session_pool().lock().await;
                            pool.insert(server_key.clone(), session);
                            continue;
                        }
                    }
                }
                let alive = session.is_alive();
                if alive {
                    // Server returned a JSON-RPC error cleanly; keep session alive.
                    let mut pool = mcp_session_pool().lock().await;
                    pool.insert(server_key, session);
                    return Err(err);
                }
                let snippet = session.stderr_snippet().await;
                session.shutdown().await;
                // Process died mid-session (e.g. user closed browser); retry once on fresh spawn.
                if attempt == 0 {
                    continue;
                }
                if snippet.is_empty() {
                    return Err(err);
                }
                bail!("{err} ({snippet})");
            }
            Err(_) => {
                session.shutdown().await;
                bail!(
                    "MCP server '{}' timed out after {}s.",
                    server.name,
                    request_timeout.as_secs()
                );
            }
        }
    }

    bail!("MCP server '{}' failed after reconnect retry.", server.name)
}

/// Extract a JSON-RPC response matching `expected_id` from a Streamable HTTP
/// `text/event-stream` response body.
fn parse_mcp_sse_jsonrpc(body: &str, expected_id: u64) -> Result<serde_json::Value> {
    let mut data_lines: Vec<&str> = Vec::new();
    let flush = |lines: &mut Vec<&str>| -> Option<Result<serde_json::Value>> {
        if lines.is_empty() {
            return None;
        }
        let payload = lines.join("\n");
        lines.clear();
        let trimmed = payload.trim();
        if trimmed.is_empty() {
            return None;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            return None;
        };
        if value.get("id").and_then(serde_json::Value::as_u64) == Some(expected_id) {
            return Some(extract_jsonrpc_result(value));
        }
        None
    };

    for raw_line in body.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if let Some(found) = flush(&mut data_lines) {
                return found;
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if let Some(found) = flush(&mut data_lines) {
        return found;
    }
    bail!("MCP Streamable HTTP SSE stream ended without a matching JSON-RPC response.")
}

fn extract_jsonrpc_result(value: serde_json::Value) -> Result<serde_json::Value> {
    if let Some(err) = value.get("error") {
        let code = err
            .get("code")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(-32000);
        let message = err
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("MCP server returned an error")
            .to_string();
        let data = err.get("data").cloned();
        return Err(JsonRpcError {
            code,
            message,
            data,
        }
        .into());
    }
    Ok(value
        .get("result")
        .cloned()
        .unwrap_or(serde_json::Value::Null))
}

async fn read_bounded_http_body(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<String> {
    let mut buf = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("read MCP HTTP response body")?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            bail!("MCP HTTP response exceeded {max_bytes}-byte limit.");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                bail!("MCP stdout line exceeded {max_bytes}-byte limit.");
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let len = available.len();
        if buf.len().saturating_add(len) > max_bytes {
            reader.consume(len);
            bail!("MCP stdout line exceeded {max_bytes}-byte limit.");
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

struct McpHttpRequest<'a> {
    url: &'a Url,
    server: &'a McpServerConfig,
    state_dir: Option<&'a Path>,
    expected_login: Option<&'a str>,
    protocol_version: &'a str,
    session_id: Option<&'a str>,
    method: &'a str,
    params: &'a serde_json::Value,
    req_id: Option<u64>,
    request_timeout: Duration,
}

async fn send_mcp_http_post(
    client: &reqwest::Client,
    spec: McpHttpRequest<'_>,
) -> Result<(Option<serde_json::Value>, Option<String>)> {
    let McpHttpRequest {
        url,
        server,
        state_dir,
        expected_login,
        protocol_version,
        session_id,
        method,
        params,
        req_id,
        request_timeout,
    } = spec;
    let mut body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": method,
    });
    if let Some(id) = req_id {
        body["id"] = serde_json::json!(id);
    }
    if !params.is_null() {
        body["params"] = params.clone();
    }

    let mut req = client
        .post(url.clone())
        .timeout(request_timeout)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", protocol_version)
        .header("Mcp-Method", method);

    // MCP 2026-07-28 Header Mirroring: mirror `params.name` (`tools/call`,
    // `prompts/get`) or `params.uri` (`resources/read`) into `Mcp-Name`, Base64
    // sentinel-encoded when not plain ASCII, so gateways can route without body
    // parsing and servers validate strictly (-32020 HeaderMismatch).
    if let Some(target_name) = crate::mcp_extensions::mcp_name_header_value(method, params) {
        req = req.header("Mcp-Name", target_name);
    }
    if let Some(sid) = session_id.filter(|s| !s.trim().is_empty()) {
        req = req.header("Mcp-Session-Id", sid);
    }
    for (k, v) in &server.headers {
        let key = k.trim();
        if key.is_empty()
            || key.eq_ignore_ascii_case("content-type")
            || key.eq_ignore_ascii_case("accept")
            || key.eq_ignore_ascii_case("mcp-protocol-version")
            || key.eq_ignore_ascii_case("mcp-method")
            || key.eq_ignore_ascii_case("mcp-name")
        {
            continue;
        }
        req = req.header(key, v.trim());
    }

    // The transport's single-submission rule also covers retries inside OAuth.
    let allow_replay = !mcp_mrtr::is_submission(params);
    let (status, headers, text) = mcp_oauth::send(
        req.json(&body),
        server,
        state_dir,
        allow_replay,
        expected_login,
    )
    .await?;
    let returned_session = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let content_type = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();

    if status == reqwest::StatusCode::ACCEPTED || (req_id.is_none() && status.is_success()) {
        return Ok((None, returned_session));
    }

    // Even on HTTP 400 (e.g. -32020 HeaderMismatch or -32022 UnsupportedProtocolVersion),
    // parse a JSON-RPC error payload if present before falling back to raw HTTP error.
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) {
        if parsed.get("error").is_some() {
            let err = extract_jsonrpc_result(parsed).unwrap_err();
            if let Some(rpc_err) = err.downcast_ref::<JsonRpcError>() {
                if rpc_err.code == MCP_ERR_HEADER_MISMATCH {
                    bail!("MCP HTTP header mismatch (-32020): {}", rpc_err.message);
                }
            }
            return Err(err);
        }
        if status.is_success() {
            return Ok((Some(extract_jsonrpc_result(parsed)?), returned_session));
        }
    }

    if !status.is_success() {
        let preview: String = text.trim().chars().take(240).collect();
        bail!("MCP HTTP server returned {status}: {preview}");
    }

    if content_type.contains("text/event-stream") {
        let expected_id =
            req_id.ok_or_else(|| anyhow!("Unexpected SSE stream for notification"))?;
        let val = parse_mcp_sse_jsonrpc(&text, expected_id)?;
        return Ok((Some(val), returned_session));
    }

    bail!("MCP HTTP server returned unsupported Content-Type '{content_type}'.")
}

async fn negotiate_mcp_http(
    client: &reqwest::Client,
    url: &Url,
    server: &McpServerConfig,
    state_dir: Option<&Path>,
    request_timeout: Duration,
    expected_login: Option<&str>,
) -> Result<HttpMcpNegotiation> {
    let fingerprint = mcp_revision(server, expected_login.unwrap_or(mcp_oauth::ANONYMOUS_LOGIN));
    let discover_params = attach_mcp_meta(serde_json::json!({}), MCP_PROTOCOL_VERSION_LATEST);
    match send_mcp_http_post(
        client,
        McpHttpRequest {
            url,
            server,
            state_dir,
            expected_login,
            protocol_version: MCP_PROTOCOL_VERSION_LATEST,
            session_id: None,
            method: "server/discover",
            params: &discover_params,
            req_id: Some(1),
            request_timeout,
        },
    )
    .await
    {
        Ok((Some(discover), session_id)) => {
            let advertised: Vec<String> = discover
                .get("supportedVersions")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let negotiated = select_supported_protocol_version(&advertised)
                .unwrap_or_else(|| MCP_PROTOCOL_VERSION_LATEST.to_string());
            let instructions = bounded_instructions(
                discover
                    .get("instructions")
                    .and_then(serde_json::Value::as_str),
            );
            Ok(HttpMcpNegotiation {
                fingerprint,
                protocol_version: negotiated,
                session_id,
                instructions,
                next_id: 2,
            })
        }
        Ok((None, session_id)) => Ok(HttpMcpNegotiation {
            fingerprint,
            protocol_version: MCP_PROTOCOL_VERSION_LATEST.to_string(),
            session_id,
            instructions: None,
            next_id: 2,
        }),
        Err(err) if err.is::<mcp_oauth::AuthError>() => Err(err),
        Err(err) => {
            // Fall back to legacy Streamable HTTP `initialize` (`<= 2025-11-25`)
            // when the server returns -32022 or doesn't implement `server/discover`.
            let legacy_version = err
                .downcast_ref::<JsonRpcError>()
                .and_then(|rpc_err| {
                    let advertised = extract_supported_versions_from_error(rpc_err);
                    select_supported_protocol_version(&advertised)
                })
                .filter(|v| !is_modern_mcp_version(v))
                .unwrap_or_else(|| MCP_PROTOCOL_VERSION_LEGACY_DEFAULT.to_string());

            let init_params = serde_json::json!({
                "protocolVersion": legacy_version,
                "capabilities": {},
                "clientInfo": {
                    "name": MCP_CLIENT_NAME,
                    "version": MCP_CLIENT_VERSION,
                }
            });
            let (init_val, session_id) = send_mcp_http_post(
                client,
                McpHttpRequest {
                    url,
                    server,
                    state_dir,
                    expected_login,
                    protocol_version: &legacy_version,
                    session_id: None,
                    method: "initialize",
                    params: &init_params,
                    req_id: Some(1),
                    request_timeout,
                },
            )
            .await?;
            let negotiated = init_val
                .as_ref()
                .and_then(|v| v.get("protocolVersion"))
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&legacy_version)
                .to_string();
            let instructions = bounded_instructions(
                init_val
                    .as_ref()
                    .and_then(|v| v.get("instructions"))
                    .and_then(serde_json::Value::as_str),
            );
            let initialized = send_mcp_http_post(
                client,
                McpHttpRequest {
                    url,
                    server,
                    state_dir,
                    expected_login,
                    protocol_version: &negotiated,
                    session_id: session_id.as_deref(),
                    method: "notifications/initialized",
                    params: &serde_json::json!({}),
                    req_id: None,
                    request_timeout,
                },
            )
            .await;
            if let Err(err) = initialized {
                if mcp_oauth::is_terminal_error(&err) {
                    return Err(err);
                }
            }

            Ok(HttpMcpNegotiation {
                fingerprint,
                protocol_version: negotiated,
                session_id,
                instructions,
                next_id: 2,
            })
        }
    }
}

async fn mcp_http_exchange(
    server: &McpServerConfig,
    state_dir: Option<&Path>,
    method: &str,
    params: serde_json::Value,
    request_timeout: Duration,
    expected_login: Option<&str>,
) -> Result<(serde_json::Value, String, Option<String>)> {
    let url = validate_mcp_http_server(server)?;
    if !is_http_mcp_approved(server) {
        bail!(
            "Refusing to contact unapproved HTTP MCP endpoint '{}'. Confirm the server in Tools Hub first.",
            server.name
        );
    }
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("build MCP HTTP client")?;
    let server_key = if server.id.trim().is_empty() {
        format!("ephemeral:{}", server.name)
    } else {
        server.id.clone()
    };
    let fingerprint = mcp_revision(server, expected_login.unwrap_or(mcp_oauth::ANONYMOUS_LOGIN));

    for attempt in 0..2 {
        let cached = {
            let mut pool = mcp_http_pool().lock().await;
            pool.remove(&server_key)
        };
        let mut state = match cached {
            Some(s) if s.fingerprint == fingerprint => s,
            _ => {
                negotiate_mcp_http(
                    &client,
                    &url,
                    server,
                    state_dir,
                    request_timeout,
                    expected_login,
                )
                .await?
            }
        };

        mcp_mrtr::check_submission(&params, &state.protocol_version, attempt)?;
        let id = state.next_id;
        state.next_id = state.next_id.saturating_add(1);
        let req_params = attach_mcp_meta(params.clone(), &state.protocol_version);

        match send_mcp_http_post(
            &client,
            McpHttpRequest {
                url: &url,
                server,
                state_dir,
                expected_login,
                protocol_version: &state.protocol_version,
                session_id: state.session_id.as_deref(),
                method,
                params: &req_params,
                req_id: Some(id),
                request_timeout,
            },
        )
        .await
        {
            Ok((Some(val), returned_sid)) => {
                if let Some(sid) = returned_sid {
                    state.session_id = Some(sid);
                }
                let version = state.protocol_version.clone();
                let instructions = state.instructions.clone();
                let mut pool = mcp_http_pool().lock().await;
                pool.insert(server_key, state);
                return Ok((val, version, instructions));
            }
            Ok((None, returned_sid)) => {
                if let Some(sid) = returned_sid {
                    state.session_id = Some(sid);
                }
                let version = state.protocol_version.clone();
                let instructions = state.instructions.clone();
                let mut pool = mcp_http_pool().lock().await;
                pool.insert(server_key, state);
                return Ok((serde_json::Value::Null, version, instructions));
            }
            Err(err) => {
                if let Some(rpc_err) = err.downcast_ref::<JsonRpcError>() {
                    let advertised = extract_supported_versions_from_error(rpc_err);
                    if let Some(next_ver) = select_supported_protocol_version(&advertised) {
                        if next_ver != state.protocol_version && attempt == 0 {
                            state.protocol_version = next_ver;
                            let mut pool = mcp_http_pool().lock().await;
                            pool.insert(server_key.clone(), state);
                            continue;
                        }
                    }
                }
                if err.is::<mcp_oauth::AuthError>() {
                    return Err(err);
                }
                // If a legacy session expired on the server (HTTP 404/410), re-negotiate once.
                if attempt == 0 && state.session_id.is_some() {
                    continue;
                }
                return Err(err);
            }
        }
    }

    bail!("MCP HTTP server '{}' failed after retry.", server.name)
}

pub(crate) async fn mcp_jsonrpc_exchange(
    server: &McpServerConfig,
    state_dir: Option<&Path>,
    method: &str,
    params: serde_json::Value,
    request_timeout: Duration,
) -> Result<(serde_json::Value, String, Option<String>)> {
    mcp_jsonrpc_exchange_bound(server, state_dir, method, params, request_timeout, None).await
}

pub(crate) async fn mcp_jsonrpc_exchange_bound(
    server: &McpServerConfig,
    state_dir: Option<&Path>,
    method: &str,
    params: serde_json::Value,
    request_timeout: Duration,
    expected_login: Option<&str>,
) -> Result<(serde_json::Value, String, Option<String>)> {
    let login = state_dir
        .map(|dir| mcp_oauth::login_generation(dir, server))
        .transpose()
        .map_err(mcp_oauth::auth_error)?;
    if !server.mcp_revision.is_empty() {
        // An approval dialog, paginated discovery or browser check can outlive
        // the server snapshot. Verify both the request and the saved target.
        let generation = login.as_deref().unwrap_or(mcp_oauth::ANONYMOUS_LOGIN);
        check_mcp_revision(server, generation, &server.mcp_revision)
            .map_err(mcp_oauth::auth_error)?;
        if let Some(dir) = state_dir {
            let state = load_tools_state(dir);
            let current = state
                .mcp_servers
                .iter()
                .find(|s| s.id == server.id)
                .ok_or_else(|| mcp_oauth::auth_error(anyhow!("MCP server removed.")))?;
            check_mcp_revision(current, generation, &server.mcp_revision)
                .map_err(mcp_oauth::auth_error)?;
        }
    }
    match server.transport {
        McpTransport::Stdio => {
            mcp_stdio_exchange(server, state_dir, method, params, request_timeout).await
        }
        McpTransport::Http => {
            mcp_http_exchange(
                server,
                state_dir,
                method,
                params,
                request_timeout,
                expected_login.or(login.as_deref()),
            )
            .await
        }
    }
}

async fn write_jsonrpc_line(
    stdin: &mut tokio::process::ChildStdin,
    payload: &serde_json::Value,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(payload)?;
    bytes.push(b'\n');
    stdin.write_all(&bytes).await?;
    stdin.flush().await?;
    Ok(())
}

async fn read_jsonrpc_response(
    stdin: &mut tokio::process::ChildStdin,
    reader: &mut BufReader<tokio::process::ChildStdout>,
    expected_id: u64,
) -> Result<serde_json::Value> {
    for _ in 0..2048 {
        let Some(line) = read_bounded_line(reader, MAX_MCP_STDIO_LINE_BYTES).await? else {
            bail!("MCP server closed stdout before replying.");
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        // Respond to server-initiated keepalive `ping` requests per MCP spec.
        if value.get("method").and_then(serde_json::Value::as_str) == Some("ping") {
            if let Some(ping_id) = value.get("id") {
                let pong = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": ping_id,
                    "result": {},
                });
                let _ = write_jsonrpc_line(stdin, &pong).await;
            }
            continue;
        }
        if value.get("id").and_then(serde_json::Value::as_u64) == Some(expected_id) {
            return extract_jsonrpc_result(value);
        }
    }
    bail!("MCP server did not return a matching JSON-RPC response.");
}

async fn probe_mcp_server_tools(
    server: &McpServerConfig,
    state_dir: Option<&Path>,
) -> Result<McpProbeResult> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    let mut negotiated_version = MCP_PROTOCOL_VERSION_LATEST.to_string();
    let mut server_instructions: Option<String> = None;
    let mut cache_ttl_ms: Option<u64> = None;

    for _page in 0..MCP_MAX_LIST_PAGES {
        let params = match cursor.as_deref() {
            Some(c) => serde_json::json!({ "cursor": c }),
            None => serde_json::json!({}),
        };
        let (result, version, instructions) =
            mcp_jsonrpc_exchange(server, state_dir, "tools/list", params, MCP_STARTUP_TIMEOUT)
                .await?;
        negotiated_version = version;
        if server_instructions.is_none() {
            server_instructions = instructions;
        }
        if cache_ttl_ms.is_none() {
            cache_ttl_ms = result.get("ttlMs").and_then(serde_json::Value::as_u64);
        }

        let list = result
            .get("tools")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| anyhow!("MCP server did not return a tools array."))?;
        for item in list {
            if out.len() >= MCP_MAX_DISCOVERED_TOOLS {
                break;
            }
            let Some(name) = item.get("name").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let title = item
                .get("title")
                .and_then(serde_json::Value::as_str)
                .map(ToString::to_string);
            let description = item
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let input_schema = item
                .get("inputSchema")
                .or_else(|| item.get("input_schema"))
                .cloned()
                .unwrap_or_else(default_object_schema);
            let output_schema = item
                .get("outputSchema")
                .or_else(|| item.get("output_schema"))
                .cloned();
            let annotations = item
                .get("annotations")
                .and_then(|v| serde_json::from_value::<McpToolAnnotations>(v.clone()).ok());
            out.push(McpDiscoveredTool {
                name: name.to_string(),
                title,
                description,
                input_schema,
                output_schema,
                annotations,
                enabled: true,
            });
        }

        if out.len() >= MCP_MAX_DISCOVERED_TOOLS {
            break;
        }
        let next = result
            .get("nextCursor")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if next.is_none() || next == cursor {
            break;
        }
        cursor = next;
    }

    Ok(McpProbeResult {
        tools: out,
        protocol_version: negotiated_version,
        server_instructions,
        cache_ttl_ms,
    })
}

/// Format an MCP `2026-07-28` / legacy `CallToolResult` into concise text for
/// the chat model across all spec content block types (`text`, `image`,
/// `audio`, `resource_link`, embedded `resource`) and `structuredContent`.
/// Interactive requests are handled by `mcp_mrtr` before formatting.
fn format_mcp_tool_result(result: &serde_json::Value) -> (bool, String) {
    let is_error = result
        .get("isError")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    let mut parts = Vec::new();
    if let Some(items) = result.get("content").and_then(serde_json::Value::as_array) {
        for item in items {
            let block_type = item
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("text");
            match block_type {
                "text" => {
                    if let Some(text) = item.get("text").and_then(serde_json::Value::as_str) {
                        parts.push(text.to_string());
                    }
                }
                "image" => {
                    let mime = item
                        .get("mimeType")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("image/png");
                    let b64_len = item
                        .get("data")
                        .and_then(serde_json::Value::as_str)
                        .map_or(0, str::len);
                    parts.push(format!(
                        "[image captured: {mime}, ~{} KiB]",
                        (b64_len * 3 / 4) / 1024
                    ));
                }
                "audio" => {
                    let mime = item
                        .get("mimeType")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("audio/wav");
                    let b64_len = item
                        .get("data")
                        .and_then(serde_json::Value::as_str)
                        .map_or(0, str::len);
                    parts.push(format!(
                        "[audio captured: {mime}, ~{} KiB]",
                        (b64_len * 3 / 4) / 1024
                    ));
                }
                "resource_link" => {
                    let uri = item
                        .get("uri")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let label = item
                        .get("title")
                        .or_else(|| item.get("name"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(uri);
                    let desc = item
                        .get("description")
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.trim().is_empty());
                    if let Some(d) = desc {
                        parts.push(format!("[resource link: {label} ({uri})] {d}"));
                    } else {
                        parts.push(format!("[resource link: {label} ({uri})]"));
                    }
                }
                "resource" => {
                    if let Some(res) = item.get("resource") {
                        let uri = res
                            .get("uri")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("embedded");
                        if let Some(text) = res.get("text").and_then(serde_json::Value::as_str) {
                            parts.push(format!("[resource: {uri}]\n{text}"));
                        } else if let Some(blob) =
                            res.get("blob").and_then(serde_json::Value::as_str)
                        {
                            let mime = res
                                .get("mimeType")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("application/octet-stream");
                            parts.push(format!(
                                "[embedded resource: {uri} ({mime}, ~{} KiB)]",
                                (blob.len() * 3 / 4) / 1024
                            ));
                        }
                    }
                }
                _ => {
                    if let Some(text) = item.get("text").and_then(serde_json::Value::as_str) {
                        parts.push(text.to_string());
                    }
                }
            }
        }
    }

    if let Some(structured) = result.get("structuredContent").filter(|v| !v.is_null()) {
        if let Ok(pretty) = serde_json::to_string_pretty(structured) {
            if parts.is_empty() {
                parts.push(pretty);
            } else {
                parts.push(format!("[structuredContent]\n{pretty}"));
            }
        }
    }

    let output = if !parts.is_empty() {
        parts.join("\n")
    } else {
        serde_json::to_string_pretty(result).unwrap_or_default()
    };
    (!is_error, output)
}

// ---------------------------------------------------------------------------
// External MCP Config Discovery (1-Click GUI Import)
// ---------------------------------------------------------------------------

fn candidate_external_mcp_files() -> Vec<(&'static str, PathBuf)> {
    let mut paths = Vec::new();
    if let Some(home) = dirs::home_dir() {
        paths.push(("Cursor", home.join(".cursor").join("mcp.json")));
        paths.push((
            "Antigravity",
            home.join(".gemini")
                .join("antigravity")
                .join("mcp_config.json"),
        ));
        #[cfg(target_os = "macos")]
        paths.push((
            "Claude Desktop",
            home.join("Library")
                .join("Application Support")
                .join("Claude")
                .join("claude_desktop_config.json"),
        ));
        #[cfg(target_os = "linux")]
        paths.push((
            "Claude Desktop",
            home.join(".config")
                .join("Claude")
                .join("claude_desktop_config.json"),
        ));
    }
    #[cfg(windows)]
    if let Some(cfg) = dirs::config_dir() {
        paths.push((
            "Claude Desktop",
            cfg.join("Claude").join("claude_desktop_config.json"),
        ));
    }
    paths
}

fn parse_external_mcp_file(source_app: &str, path: &Path) -> Vec<ExternalMcpCandidate> {
    let Ok(raw) = fs::read(path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let Some(servers) = val
        .get("mcpServers")
        .or_else(|| val.get("servers"))
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, cfg) in servers {
        if let Some(url) = cfg
            .get("url")
            .or_else(|| cfg.get("serverUrl"))
            .and_then(serde_json::Value::as_str)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        {
            let mut headers = HashMap::new();
            if let Some(obj) = cfg.get("headers").and_then(serde_json::Value::as_object) {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        headers.insert(k.clone(), s.to_string());
                    }
                }
            }
            out.push(ExternalMcpCandidate {
                source_app: source_app.to_string(),
                name: name.clone(),
                transport: McpTransport::Http,
                command: String::new(),
                args: Vec::new(),
                env_keys: Vec::new(),
                env: HashMap::new(),
                url: url.to_string(),
                headers,
            });
            continue;
        }
        let Some(command) = cfg.get("command").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let args = cfg
            .get("args")
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let mut env = HashMap::new();
        if let Some(obj) = cfg.get("env").and_then(serde_json::Value::as_object) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    env.insert(k.clone(), s.to_string());
                }
            }
        }
        let mut env_keys: Vec<String> = env.keys().cloned().collect();
        env_keys.sort();
        out.push(ExternalMcpCandidate {
            source_app: source_app.to_string(),
            name: name.clone(),
            transport: McpTransport::Stdio,
            command: command.to_string(),
            args,
            env_keys,
            env,
            url: String::new(),
            headers: HashMap::new(),
        });
    }
    out
}

pub(crate) fn parse_skill_markdown(filename_hint: &str, raw: &str) -> SkillDefinition {
    let mut name = String::new();
    let mut description = String::new();
    let mut trigger = String::new();
    let mut body = raw.trim().to_string();

    if let Some(rest) = raw.strip_prefix("---") {
        if let Some(end) = rest.find("\n---") {
            let frontmatter = &rest[..end];
            body = rest[end + 4..].trim().to_string();
            for line in frontmatter.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v.trim().trim_matches(['"', '\'']).to_string();
                    match key.as_str() {
                        "name" => name = val,
                        "description" => description = val,
                        "trigger" => trigger = val.trim_start_matches('/').to_string(),
                        _ => {}
                    }
                }
            }
        }
    }

    if name.is_empty() {
        name = filename_hint
            .trim_end_matches(".md")
            .trim_end_matches(".MD")
            .replace(['-', '_'], " ");
        if name.trim().is_empty() {
            name = "Imported Skill".to_string();
        }
    }
    if trigger.is_empty() {
        trigger = slugify_name(&name);
    }

    SkillDefinition {
        id: Uuid::new_v4().to_string(),
        name,
        trigger,
        description,
        instructions: body,
        enabled: true,
        attached_tools: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Tauri Commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn get_tools_hub(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

const MAX_SYSTEM_PROMPT_CHARS: usize = 8_192;
const MAX_ALWAYS_ALLOWED_TOOLS: usize = 128;
const MAX_TOOL_NAME_CHARS: usize = 128;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ToolApprovalsPatch {
    #[serde(default)]
    pub always_allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pub add_always_allowed_tool: Option<String>,
    #[serde(default)]
    pub remove_always_allowed_tool: Option<String>,
    #[serde(default)]
    pub always_allow_all_tools: Option<bool>,
}

fn sanitize_tool_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_TOOL_NAME_CHARS {
        return None;
    }
    if trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
    {
        Some(trimmed.to_string())
    } else {
        None
    }
}

/// An always-allow entry: a valid tool name that may ever be "always" allowed.
fn sanitize_always_allowed_tool(servers: &[McpServerConfig], raw: &str) -> Option<String> {
    sanitize_tool_name(raw).filter(|name| !never_always_allowed(servers, name))
}

fn apply_tool_approvals_patch(state: &mut ToolsHubState, patch: ToolApprovalsPatch) {
    if let Some(list) = patch.always_allowed_tools {
        let mut deduped = Vec::new();
        for item in list {
            if let Some(clean) = sanitize_always_allowed_tool(&state.mcp_servers, &item) {
                if !deduped.iter().any(|existing| existing == &clean) {
                    deduped.push(clean);
                    if deduped.len() >= MAX_ALWAYS_ALLOWED_TOOLS {
                        break;
                    }
                }
            }
        }
        state.always_allowed_tools = deduped;
    }
    if let Some(add) = patch.add_always_allowed_tool {
        if let Some(clean) = sanitize_always_allowed_tool(&state.mcp_servers, &add) {
            if !state
                .always_allowed_tools
                .iter()
                .any(|existing| existing == &clean)
                && state.always_allowed_tools.len() < MAX_ALWAYS_ALLOWED_TOOLS
            {
                state.always_allowed_tools.push(clean);
            }
        }
    }
    if let Some(remove) = patch.remove_always_allowed_tool {
        let target = remove.trim();
        state.always_allowed_tools.retain(|item| item != target);
    }
    if let Some(allow_all) = patch.always_allow_all_tools {
        state.always_allow_all_tools = allow_all;
    }
}

fn validate_approved_folder(folder: &Path, state_dir: &Path) -> Result<String> {
    if !folder.is_absolute() {
        bail!("Approved folder path must be absolute.");
    }
    let sym =
        fs::symlink_metadata(folder).map_err(|_| anyhow!("Selected folder does not exist."))?;
    if sym.file_type().is_symlink() || !sym.is_dir() {
        bail!("Approved folder must be an existing non-symlink directory.");
    }
    let canonical =
        fs::canonicalize(folder).map_err(|_| anyhow!("Could not resolve selected folder path."))?;
    if canonical.parent().is_none() {
        bail!("Filesystem root cannot be approved for tool access.");
    }
    if let Some(home) = dirs::home_dir().and_then(|h| fs::canonicalize(&h).ok()) {
        if canonical == home {
            bail!("Choose a specific subfolder rather than your entire home directory.");
        }
    }
    if is_excluded_skill_path(&canonical, state_dir) {
        bail!("Private state, system, config, or key directories cannot be approved.");
    }
    let canon_state = fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
    if canon_state.starts_with(&canonical) {
        bail!("A parent of LUCID's private state directory cannot be approved.");
    }
    Ok(canonical.to_string_lossy().into_owned())
}

/// Reconcile `allowed_folders` submitted by the WebView against persisted
/// operator-approved folders. Existing folders may be preserved or revoked,
/// but WebView IPC can NEVER introduce a new folder path.
fn reconcile_approved_folders(existing: &[String], requested: &[String]) -> Result<Vec<String>> {
    let mut reconciled = Vec::new();
    for candidate in requested {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cand_canon = fs::canonicalize(trimmed).ok();
        let matched = existing.iter().find(|known| {
            known.as_str() == trimmed
                || cand_canon
                    .as_ref()
                    .zip(fs::canonicalize(known).ok())
                    .is_some_and(|(a, b)| *a == b)
        });
        let Some(preserved) = matched else {
            bail!("Approved local folders can only be added through the native OS folder picker.");
        };
        if !reconciled.iter().any(|item| item == preserved) {
            reconciled.push(preserved.clone());
        }
    }
    Ok(reconciled)
}

/// Merge a WebView builtins update into freshly loaded state. Existing folders
/// can only be kept or revoked, never introduced; `picked` is the one folder
/// the native picker approved during this same call.
fn merge_builtin_tools_update(
    fresh: &ToolsHubState,
    mut builtins: BuiltinToolsConfig,
    picked: Option<String>,
) -> Result<BuiltinToolsConfig> {
    builtins.allowed_folders =
        reconcile_approved_folders(&fresh.builtins.allowed_folders, &builtins.allowed_folders)?;
    if let Some(approved) = picked {
        if !builtins.allowed_folders.iter().any(|f| f == &approved) {
            if builtins.allowed_folders.len() >= MAX_APPROVED_FOLDERS {
                bail!("At most {MAX_APPROVED_FOLDERS} approved folders may be configured.");
            }
            builtins.allowed_folders.push(approved);
        }
        builtins.local_files = true;
    }
    if builtins.allowed_folders.is_empty() {
        builtins.local_files = false;
    }
    Ok(builtins)
}

#[tauri::command]
pub async fn update_builtin_tools(
    window: WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    builtins: BuiltinToolsConfig,
    pick_approved_folder: Option<bool>,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    {
        // Refuse WebView-introduced folders before showing any picker.
        let _guard = tools_state_lock().lock().await;
        let state = load_tools_state(&ctrl.state_dir);
        reconcile_approved_folders(&state.builtins.allowed_folders, &builtins.allowed_folders)
            .map_err(|e| e.to_string())?;
    }

    // The native picker runs with the state lock released.
    let picked = if pick_approved_folder.unwrap_or(false) {
        let state_dir = ctrl.state_dir.clone();
        tokio::task::spawn_blocking(move || {
            use tauri_plugin_dialog::DialogExt;
            let Some(folder) = app
                .dialog()
                .file()
                .set_title("Choose a folder LUCID can read")
                .blocking_pick_folder()
            else {
                return Ok::<Option<String>, anyhow::Error>(None);
            };
            let path = folder
                .into_path()
                .map_err(|_| anyhow!("Selected folder must be a local filesystem path."))?;
            Ok(Some(validate_approved_folder(&path, &state_dir)?))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?
    } else {
        None
    };

    // Reload: a folder revoked while the picker was open stays revoked.
    let _guard = tools_state_lock().lock().await;
    let mut state = load_tools_state(&ctrl.state_dir);
    state.builtins =
        merge_builtin_tools_update(&state, builtins, picked).map_err(|e| e.to_string())?;
    save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn update_tool_approvals(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    patch: ToolApprovalsPatch,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    let _guard = tools_state_lock().lock().await;
    let mut state = load_tools_state(&ctrl.state_dir);
    apply_tool_approvals_patch(&mut state, patch);
    save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn update_system_prompt(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    system_prompt: String,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    let trimmed = system_prompt.trim();
    if trimmed.chars().count() > MAX_SYSTEM_PROMPT_CHARS {
        return Err(format!(
            "System prompt exceeds the {MAX_SYSTEM_PROMPT_CHARS}-character limit."
        ));
    }
    let _guard = tools_state_lock().lock().await;
    let mut state = load_tools_state(&ctrl.state_dir);
    state.system_prompt = trimmed.to_string();
    save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn save_skill(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    mut skill: SkillDefinition,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    if skill.name.trim().is_empty() || skill.instructions.trim().is_empty() {
        return Err("Skill name and instructions are required.".to_string());
    }
    if skill.id.trim().is_empty() {
        skill.id = Uuid::new_v4().to_string();
    }
    skill.trigger = slugify_name(if skill.trigger.trim().is_empty() {
        &skill.name
    } else {
        skill.trigger.trim().trim_start_matches('/')
    });

    let _guard = tools_state_lock().lock().await;
    let mut state = load_tools_state(&ctrl.state_dir);
    if let Some(existing) = state.skills.iter_mut().find(|s| s.id == skill.id) {
        *existing = skill;
    } else {
        state.skills.push(skill);
    }
    save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_skill(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    skill_id: String,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    let _guard = tools_state_lock().lock().await;
    let mut state = load_tools_state(&ctrl.state_dir);
    state.skills.retain(|s| s.id != skill_id);
    save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

fn is_excluded_skill_path(canonical: &Path, state_dir: &Path) -> bool {
    if let Ok(canon_state) = fs::canonicalize(state_dir) {
        if canonical.starts_with(&canon_state) {
            return true;
        }
    } else if canonical.starts_with(state_dir) {
        return true;
    }

    // Reject sensitive system directories.
    for sys_root in ["/etc", "/private/etc", "/var/root"] {
        if canonical.starts_with(Path::new(sys_root)) {
            return true;
        }
    }

    // Reject sensitive user directories (keys, credentials, app state).
    if let Some(home) = dirs::home_dir().and_then(|h| fs::canonicalize(&h).ok().or(Some(h))) {
        for rel in [
            ".ssh",
            ".gnupg",
            ".aws",
            ".kube",
            ".docker",
            ".password-store",
            ".config/lucid",
            ".config/plasm",
            ".config/gcloud",
            ".config/gh",
            ".local/share/lucid",
            ".local/share/plasm",
            "Library/Keychains",
            "Library/Application Support/lucid",
            "Library/Application Support/plasm",
            "AppData/Roaming/lucid",
            "AppData/Roaming/plasm",
            "AppData/Local/lucid",
            "AppData/Local/plasm",
        ] {
            let candidate = home.join(rel);
            if canonical.starts_with(&candidate) {
                return true;
            }
            if let Ok(canon_candidate) = fs::canonicalize(&candidate) {
                if canonical.starts_with(&canon_candidate) {
                    return true;
                }
            }
        }
    }

    // Reject paths traversing sensitive hidden/key subdirectories anywhere
    // (including custom test homes or mounted directories).
    let components: Vec<String> = canonical
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    if components.iter().any(|c| {
        matches!(
            c.as_str(),
            ".ssh"
                | ".gnupg"
                | ".aws"
                | ".kube"
                | ".docker"
                | ".git"
                | ".password-store"
                | "keychains"
        )
    }) {
        return true;
    }
    for pair in components.windows(2) {
        if (pair[0] == ".config" && matches!(pair[1].as_str(), "lucid" | "plasm" | "gcloud" | "gh"))
            || (pair[0] == "application support" && matches!(pair[1].as_str(), "lucid" | "plasm"))
        {
            return true;
        }
    }

    if let Some(file_name) = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
    {
        if file_name == "control.token"
            || file_name == "identity.key"
            || file_name == "tools-hub.json"
            || file_name.starts_with(mcp_oauth::TOKEN_FILE)
            || file_name == "desktop-prefs.json"
            || file_name == "known_hosts"
            || file_name == "authorized_keys"
            || file_name.starts_with(".env")
            || file_name.starts_with("id_rsa")
            || file_name.starts_with("id_ed25519")
            || file_name.starts_with("id_ecdsa")
            || file_name.starts_with("id_dsa")
            || file_name.ends_with(".key")
            || file_name.ends_with(".pem")
        {
            return true;
        }
    }

    false
}

fn validate_and_read_skill_markdown(
    file_path: &Path,
    state_dir: &Path,
) -> Result<(String, String)> {
    if !file_path.is_absolute() {
        bail!("Skill file path must be absolute.");
    }
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if !matches!(ext.as_deref(), Some("md" | "markdown")) {
        bail!("Skill file must have a .md or .markdown extension.");
    }
    let sym = fs::symlink_metadata(file_path).map_err(|_| anyhow!("Skill file not found."))?;
    if sym.file_type().is_symlink() || !sym.is_file() {
        bail!("Skill file must be a regular non-symlink Markdown file.");
    }
    if sym.len() > MAX_SKILL_FILE_BYTES {
        bail!("Skill file must be a Markdown file under 256 KiB.");
    }
    let canonical =
        fs::canonicalize(file_path).map_err(|_| anyhow!("Could not resolve skill file path."))?;
    if is_excluded_skill_path(&canonical, state_dir) {
        bail!("Skill files cannot be imported from private state, config, or key directories.");
    }
    let file = fs::File::open(file_path).map_err(|_| anyhow!("Could not open skill file."))?;
    let opened = file
        .metadata()
        .map_err(|_| anyhow!("Could not inspect opened skill file."))?;
    if !opened.is_file() || opened.len() > MAX_SKILL_FILE_BYTES {
        bail!("Skill file must be a regular Markdown file under 256 KiB.");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.dev() != sym.dev() || opened.ino() != sym.ino() {
            bail!("Skill file changed while opening.");
        }
    }
    let mut bytes = Vec::new();
    file.take(MAX_SKILL_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| anyhow!("Failed to read skill file."))?;
    if bytes.len() as u64 > MAX_SKILL_FILE_BYTES {
        bail!("Skill file must be a Markdown file under 256 KiB.");
    }
    let raw =
        String::from_utf8(bytes).map_err(|_| anyhow!("Skill file must be valid UTF-8 text."))?;
    let hint = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("skill")
        .to_string();
    Ok((hint, raw))
}

#[tauri::command]
pub async fn import_skill_file(
    window: WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<Option<ToolsHubSnapshot>, String> {
    require_main_window(&window)?;
    let state_dir = ctrl.state_dir.clone();
    let picked = tokio::task::spawn_blocking(move || {
        use tauri_plugin_dialog::DialogExt;
        let Some(file) = app
            .dialog()
            .file()
            .set_title("Import a SKILL.md file")
            .add_filter("Markdown skill", &["md", "markdown"])
            .blocking_pick_file()
        else {
            return Ok::<Option<(String, String)>, anyhow::Error>(None);
        };
        let path = file
            .into_path()
            .map_err(|_| anyhow!("Selected skill file must be a local filesystem path."))?;
        Ok(Some(validate_and_read_skill_markdown(&path, &state_dir)?))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    let Some((hint, raw)) = picked else {
        return Ok(None);
    };
    let skill = parse_skill_markdown(&hint, &raw);
    let _guard = tools_state_lock().lock().await;
    let mut state = load_tools_state(&ctrl.state_dir);
    state.skills.push(skill);
    save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
    snapshot_for(&ctrl.state_dir)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// The confirmed launch surface: transport plus its exec fingerprint.
fn mcp_launch_fingerprint(server: &McpServerConfig) -> String {
    match server.transport {
        McpTransport::Stdio => format!("stdio:{}", mcp_stdio_exec_fingerprint(server)),
        McpTransport::Http => format!("http:{}", mcp_http_exec_fingerprint(server)),
    }
}

/// Wire-name prefix of every tool this server offers (`mcp__{slug}__`).
fn mcp_wire_prefix(server: &McpServerConfig) -> String {
    format!("mcp__{}__", slugify_name(&server.name))
}

const MCP_NAME_TAKEN: &str = "Another MCP server already has a name that gives its tools the same names. Pick a different name.";

/// Another stored server would share this server's tool names.
fn mcp_wire_prefix_taken(state: &ToolsHubState, server: &McpServerConfig) -> bool {
    let prefix = mcp_wire_prefix(server);
    state
        .mcp_servers
        .iter()
        .any(|other| other.id != server.id && mcp_wire_prefix(other) == prefix)
}

/// Revoke "always allow" for every tool of `server`: used when it is deleted,
/// renamed, or now launches something other than what the operator allowed.
fn revoke_always_allowed_for_server(state: &mut ToolsHubState, server: &McpServerConfig) {
    let prefix = mcp_wire_prefix(server);
    state
        .always_allowed_tools
        .retain(|tool| !tool.starts_with(&prefix));
}

fn mcp_always_allow_invalidated(prev: &McpServerConfig, next: &McpServerConfig) -> bool {
    mcp_server_fingerprint(prev) != mcp_server_fingerprint(next)
        || mcp_wire_prefix(prev) != mcp_wire_prefix(next)
}

/// Call under tools_state_lock while the previous wire prefix is still stored.
fn invalidate_mcp_access(ctrl: &AppController, server_id: &str) {
    ctrl.pending_mrtr.clear_server(server_id);
    let state = load_tools_state(&ctrl.state_dir);
    if let Some(server) = state.mcp_servers.iter().find(|s| s.id == server_id) {
        ctrl.tool_calls.revoke_mcp_server(server);
    }
}

/// A different login must discover its own tools, instructions and catalog.
/// The caller holds tools_state_lock.
fn clear_mcp_discovery(dir: &Path, server_id: &str) -> Result<()> {
    let mut state = load_tools_state(dir);
    if let Some(slot) = state.mcp_servers.iter_mut().find(|s| s.id == server_id) {
        crate::mcp_extensions::keep_rust_owned_catalog(None, slot);
        let server = slot.clone();
        revoke_always_allowed_for_server(&mut state, &server);
        save_tools_state(dir, &state)?;
    }
    Ok(())
}

/// True when the stored server is the one a save or test started from:
/// still present (or still absent) with the same config and approvals.
fn same_stored_mcp_server(before: Option<&McpServerConfig>, now: Option<&McpServerConfig>) -> bool {
    match (before, now) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            mcp_server_fingerprint(a) == mcp_server_fingerprint(b)
                && a.approved_stdio_fingerprint == b.approved_stdio_fingerprint
                && a.approved_http_fingerprint == b.approved_http_fingerprint
        }
        _ => false,
    }
}

const MCP_CHANGED_DURING_CONFIRM: &str =
    "This MCP server was changed or removed while awaiting confirmation. Try again.";

#[tauri::command]
pub async fn save_mcp_server(
    window: WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    mut server: McpServerConfig,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    validate_mcp_server_name(&server.name).map_err(|e| e.to_string())?;
    // Never trust WebView-supplied approval fingerprints.
    server.approved_stdio_fingerprint = None;
    server.approved_http_fingerprint = None;
    if server.id.trim().is_empty() {
        server.id = Uuid::new_v4().to_string();
    }
    // Snapshot the stored server; the confirmation dialog runs unlocked.
    let existing = {
        let _guard = tools_state_lock().lock().await;
        let state = load_tools_state(&ctrl.state_dir);
        if mcp_wire_prefix_taken(&state, &server) {
            return Err(MCP_NAME_TAKEN.to_string());
        }
        state.mcp_servers.into_iter().find(|s| s.id == server.id)
    };
    restore_redacted_mcp_secrets(existing.as_ref(), &mut server).map_err(|e| e.to_string())?;
    match server.transport {
        McpTransport::Stdio => {
            normalize_browser_executable_args(&mut server.args);
            validate_stdio_mcp_limits(&server).map_err(|e| e.to_string())?;
        }
        McpTransport::Http => {
            validate_mcp_http_server(&server).map_err(|e| e.to_string())?;
        }
    }
    let server_id = server.id.clone();
    let new_fingerprint = mcp_server_fingerprint(&server);

    // Require native operator confirmation before registering a new or modified
    // stdio executable or HTTP MCP endpoint configuration.
    match server.transport {
        McpTransport::Stdio => {
            let new_fp = mcp_stdio_exec_fingerprint(&server);
            let already_approved = existing.as_ref().is_some_and(|prev| {
                prev.transport == McpTransport::Stdio
                    && mcp_stdio_exec_fingerprint(prev) == new_fp
                    && prev.approved_stdio_fingerprint.as_deref() == Some(new_fp.as_str())
            });
            let unchanged_disabled = !server.enabled
                && existing.as_ref().is_some_and(|prev| {
                    prev.transport == McpTransport::Stdio
                        && mcp_stdio_exec_fingerprint(prev) == new_fp
                });
            let confirmed = if already_approved || unchanged_disabled {
                true
            } else {
                confirm_stdio_mcp_native(&app, &server, "register and allow")
                    .await
                    .map_err(|e| e.to_string())?
            };
            reconcile_stdio_mcp_approval(existing.as_ref(), &mut server, |_| Ok(confirmed))
                .map_err(|e| e.to_string())?;
        }
        McpTransport::Http => {
            let new_fp = mcp_http_exec_fingerprint(&server);
            let already_approved = existing.as_ref().is_some_and(|prev| {
                prev.transport == McpTransport::Http
                    && mcp_http_exec_fingerprint(prev) == new_fp
                    && prev.approved_http_fingerprint.as_deref() == Some(new_fp.as_str())
            });
            let unchanged_disabled = !server.enabled
                && existing.as_ref().is_some_and(|prev| {
                    prev.transport == McpTransport::Http
                        && mcp_http_exec_fingerprint(prev) == new_fp
                });
            let confirmed = if already_approved || unchanged_disabled {
                true
            } else {
                confirm_http_mcp_native(&app, &server, "register and allow")
                    .await
                    .map_err(|e| e.to_string())?
            };
            reconcile_http_mcp_approval(existing.as_ref(), &mut server, |_| Ok(confirmed))
                .map_err(|e| e.to_string())?;
        }
    }

    // Re-acquire and reload: refuse if the stored server moved underneath the
    // dialog, so a deleted or re-edited server is never resurrected.
    let guard = tools_state_lock().lock().await;
    let mut state = load_tools_state(&ctrl.state_dir);
    if !same_stored_mcp_server(
        existing.as_ref(),
        state.mcp_servers.iter().find(|s| s.id == server_id),
    ) {
        return Err(MCP_CHANGED_DURING_CONFIRM.to_string());
    }
    if mcp_wire_prefix_taken(&state, &server) {
        return Err(MCP_NAME_TAKEN.to_string());
    }
    crate::mcp_extensions::keep_rust_owned_catalog(
        state.mcp_servers.iter().find(|s| s.id == server_id),
        &mut server,
    );
    let config_changed = existing
        .as_ref()
        .map(|prev| mcp_server_fingerprint(prev) != new_fingerprint)
        .unwrap_or(false);
    if let Some(prev) = existing
        .as_ref()
        .filter(|prev| mcp_always_allow_invalidated(prev, &server))
    {
        revoke_always_allowed_for_server(&mut state, prev);
    }
    mcp_oauth::clear_if_changed(&ctrl.state_dir, existing.as_ref(), &server)
        .map_err(|e| e.to_string())?;
    let should_close = !server.enabled || config_changed;
    if should_close
        || existing
            .as_ref()
            .is_some_and(|prev| prev.name != server.name)
    {
        invalidate_mcp_access(&ctrl, &server_id);
    }
    if let Some(slot) = state.mcp_servers.iter_mut().find(|s| s.id == server_id) {
        *slot = server;
    } else {
        state.mcp_servers.push(server);
    }
    save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
    drop(guard);
    if should_close {
        close_mcp_session(&server_id).await;
    }
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

/// Remove a server and every "always allow" entry for its tools.
fn remove_mcp_server_from_state(state: &mut ToolsHubState, server_id: &str) {
    let removed: Vec<McpServerConfig> = state
        .mcp_servers
        .iter()
        .filter(|s| s.id == server_id)
        .cloned()
        .collect();
    for server in &removed {
        revoke_always_allowed_for_server(state, server);
    }
    state.mcp_servers.retain(|s| s.id != server_id);
}

#[tauri::command]
pub async fn delete_mcp_server(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    server_id: String,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    {
        let _guard = tools_state_lock().lock().await;
        let mut state = load_tools_state(&ctrl.state_dir);
        mcp_oauth::clear(&ctrl.state_dir, &server_id).map_err(|e| e.to_string())?;
        invalidate_mcp_access(&ctrl, &server_id);
        remove_mcp_server_from_state(&mut state, &server_id);
        save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
    }
    close_mcp_session(&server_id).await;
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

/// Apply a successful probe to the freshly loaded server: status, protocol,
/// instructions, and tool list, keeping the operator's current per-tool toggles.
fn apply_mcp_probe_result(slot: &mut McpServerConfig, probe: McpProbeResult) {
    let prev_enabled: HashMap<String, bool> = slot
        .discovered_tools
        .iter()
        .map(|t| (t.name.clone(), t.enabled))
        .collect();
    let merged: Vec<McpDiscoveredTool> = probe
        .tools
        .into_iter()
        .map(|mut t| {
            if let Some(&was_enabled) = prev_enabled.get(&t.name) {
                t.enabled = was_enabled;
            }
            t
        })
        .collect();
    let enabled_count = merged.iter().filter(|t| t.enabled).count();
    slot.last_status = Some(format!(
        "Connected · {enabled_count}/{} tools · MCP {}",
        merged.len(),
        probe.protocol_version
    ));
    slot.protocol_version = Some(probe.protocol_version);
    slot.server_instructions = probe.server_instructions;
    slot.tools_cache_ttl_ms = probe.cache_ttl_ms;
    slot.discovered_tools = merged;
}

/// A server can implement resources or prompts without tools. A terminal
/// authentication error from any list fails the entire test immediately.
pub(crate) async fn probe_mcp_server(
    target: &McpServerConfig,
    dir: Option<&Path>,
) -> Result<(McpProbeResult, crate::mcp_extensions::McpCatalogProbe)> {
    let tools = match probe_mcp_server_tools(target, dir).await {
        Err(err) if !crate::mcp_extensions::is_method_not_found(&err) => return Err(err),
        result => result,
    };
    let catalog = crate::mcp_extensions::probe_mcp_context_catalog(target, dir).await?;
    let probe = match (tools, catalog.session.clone()) {
        (Err(_), Some(session)) => McpProbeResult {
            tools: Vec::new(),
            protocol_version: session.protocol_version,
            server_instructions: session.server_instructions,
            cache_ttl_ms: None,
        },
        (result, _) => result?,
    };
    Ok((probe, catalog))
}

#[tauri::command]
pub async fn test_mcp_server(
    window: WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    server_id: String,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    if tor_proxy_addr().map_err(|e| e.to_string())?.is_some() {
        return Err(
            "External MCP subprocesses are locked off in Tor / TailsOS mode to prevent proxy bypass."
                .to_string(),
        );
    }
    let mut target = {
        let _guard = tools_state_lock().lock().await;
        load_tools_state(&ctrl.state_dir)
            .mcp_servers
            .into_iter()
            .find(|s| s.id == server_id)
            .ok_or_else(|| "MCP server not found.".to_string())?
    };
    let tested_fingerprint = mcp_server_fingerprint(&target);
    // Dialogs run unlocked; the start gates re-check the stored server.
    match target.transport {
        McpTransport::Stdio if !is_stdio_mcp_approved(&target) => {
            let confirmed = confirm_stdio_mcp_native(&app, &target, "start")
                .await
                .map_err(|e| e.to_string())?;
            let _guard = tools_state_lock().lock().await;
            ensure_stdio_mcp_start_approved(&ctrl.state_dir, &mut target, |_| Ok(confirmed))
                .map_err(|e| e.to_string())?;
        }
        McpTransport::Http if !is_http_mcp_approved(&target) => {
            let confirmed = confirm_http_mcp_native(&app, &target, "connect to")
                .await
                .map_err(|e| e.to_string())?;
            let _guard = tools_state_lock().lock().await;
            ensure_http_mcp_start_approved(&ctrl.state_dir, &mut target, |_| Ok(confirmed))
                .map_err(|e| e.to_string())?;
        }
        _ => {}
    }
    // Bind every page and the final cache write to one login.
    let login = mcp_oauth::login_generation(&ctrl.state_dir, &target).map_err(|e| e.to_string())?;
    target.mcp_revision = mcp_revision(&target, &login);
    let probe = probe_mcp_server(&target, Some(&ctrl.state_dir)).await;

    let guard = tools_state_lock().lock().await;
    let mut state = load_tools_state(&ctrl.state_dir);
    let Some(slot) = state
        .mcp_servers
        .iter_mut()
        .find(|s| s.id == server_id && mcp_server_fingerprint(s) == tested_fingerprint)
    else {
        return Err(
            "This MCP server was changed or removed while it was being tested; the result was discarded."
                .to_string(),
        );
    };
    match probe {
        Ok((probe, catalog)) => {
            let login =
                mcp_oauth::login_generation(&ctrl.state_dir, slot).map_err(|e| e.to_string())?;
            check_mcp_revision(slot, &login, &target.mcp_revision).map_err(|e| e.to_string())?;
            apply_mcp_probe_result(slot, probe);
            catalog.apply_to(slot);
            save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
            drop(guard);
            snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
        }
        Err(err) => {
            slot.last_status = Some(format!("Error: {err}"));
            let _ = save_tools_state(&ctrl.state_dir, &state);
            Err(err.to_string())
        }
    }
}

fn detect_installed_chromium_browsers() -> Vec<DetectedChromiumBrowser> {
    let mut found = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();

    let mut try_add = |id: &str, name: &str, path: PathBuf, supports_auto_connect: bool| {
        if !seen_ids.contains(id) && path.is_file() {
            seen_ids.insert(id.to_string());
            found.push(DetectedChromiumBrowser {
                id: id.to_string(),
                name: name.to_string(),
                executable_path: path.to_string_lossy().into_owned(),
                supports_auto_connect,
            });
        }
    };

    #[cfg(target_os = "macos")]
    {
        let mut app_roots = vec![PathBuf::from("/Applications")];
        if let Some(home) = dirs::home_dir() {
            app_roots.push(home.join("Applications"));
        }
        let specs = [
            (
                "chrome",
                "Google Chrome",
                "Google Chrome.app/Contents/MacOS/Google Chrome",
                true,
            ),
            (
                "edge",
                "Microsoft Edge",
                "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
                false,
            ),
            (
                "brave",
                "Brave",
                "Brave Browser.app/Contents/MacOS/Brave Browser",
                false,
            ),
            (
                "vivaldi",
                "Vivaldi",
                "Vivaldi.app/Contents/MacOS/Vivaldi",
                false,
            ),
            (
                "chromium",
                "Chromium",
                "Chromium.app/Contents/MacOS/Chromium",
                false,
            ),
            (
                "chrome-beta",
                "Chrome Beta",
                "Google Chrome Beta.app/Contents/MacOS/Google Chrome Beta",
                true,
            ),
            (
                "chrome-canary",
                "Chrome Canary",
                "Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
                true,
            ),
        ];
        for (id, name, rel, auto_connect) in specs {
            for root in &app_roots {
                try_add(id, name, root.join(rel), auto_connect);
            }
        }
    }

    #[cfg(windows)]
    {
        let mut roots = Vec::new();
        for key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(val) = std::env::var_os(key) {
                roots.push(PathBuf::from(val));
            }
        }
        let specs = [
            (
                "chrome",
                "Google Chrome",
                r"Google\Chrome\Application\chrome.exe",
                true,
            ),
            (
                "edge",
                "Microsoft Edge",
                r"Microsoft\Edge\Application\msedge.exe",
                false,
            ),
            (
                "brave",
                "Brave",
                r"BraveSoftware\Brave-Browser\Application\brave.exe",
                false,
            ),
            (
                "vivaldi",
                "Vivaldi",
                r"Vivaldi\Application\vivaldi.exe",
                false,
            ),
            (
                "chromium",
                "Chromium",
                r"Chromium\Application\chrome.exe",
                false,
            ),
        ];
        for (id, name, rel, auto_connect) in specs {
            for root in &roots {
                try_add(id, name, root.join(rel), auto_connect);
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let mut search_dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        for extra in ["/usr/bin", "/usr/local/bin", "/snap/bin"] {
            let pb = PathBuf::from(extra);
            if !search_dirs.contains(&pb) {
                search_dirs.push(pb);
            }
        }
        let specs: &[(&str, &str, &[&str], bool)] = &[
            (
                "chrome",
                "Google Chrome",
                &["google-chrome", "google-chrome-stable"],
                true,
            ),
            (
                "edge",
                "Microsoft Edge",
                &["microsoft-edge", "microsoft-edge-stable"],
                false,
            ),
            (
                "brave",
                "Brave",
                &["brave-browser", "brave-browser-stable", "brave"],
                false,
            ),
            ("vivaldi", "Vivaldi", &["vivaldi", "vivaldi-stable"], false),
            (
                "chromium",
                "Chromium",
                &["chromium", "chromium-browser"],
                false,
            ),
        ];
        for &(id, name, bins, auto_connect) in specs {
            for bin in bins {
                for dir in &search_dirs {
                    try_add(id, name, dir.join(bin), auto_connect);
                }
            }
        }
    }

    found
}

/// On macOS, if a user selects a `.app` bundle for `--executablePath`, resolve
/// it to the inner `Contents/MacOS/<binary>` executable so Chrome DevTools MCP
/// can spawn it directly.
fn normalize_browser_executable_args(args: &mut [String]) {
    #[cfg(target_os = "macos")]
    {
        for idx in 0..args.len() {
            if (args[idx] == "--executablePath" || args[idx] == "-e") && idx + 1 < args.len() {
                let raw = PathBuf::from(args[idx + 1].trim());
                if raw.is_dir() && raw.extension().and_then(|e| e.to_str()) == Some("app") {
                    if let Some(stem) = raw.file_stem().and_then(|s| s.to_str()) {
                        let candidate = raw.join("Contents").join("MacOS").join(stem);
                        if candidate.is_file() {
                            args[idx + 1] = candidate.to_string_lossy().into_owned();
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = args;
    }
}

fn get_arg_flag_value(args: &[String], flag: &str) -> Option<String> {
    let eq_prefix = format!("{flag}=");
    for (idx, arg) in args.iter().enumerate() {
        if arg == flag {
            if let Some(next) = args.get(idx + 1) {
                let trimmed = next.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        } else if let Some(rest) = arg.strip_prefix(&eq_prefix) {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn parse_loopback_cdp_port(cdp_url: &str) -> Result<(String, u16)> {
    let trimmed = cdp_url.trim().trim_end_matches('/');
    let parsed = Url::parse(trimmed)
        .context("CDP endpoint URL is invalid (expected e.g. http://127.0.0.1:9222).")?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        bail!("CDP endpoint must use http:// or https://.");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("CDP endpoint must not contain credentials.");
    }
    let host = parsed.host_str().unwrap_or_default();
    let is_loopback = host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || host == "::1"
        || host == "[::1]";
    if !is_loopback {
        bail!("For safety, CDP auto-launch only allows loopback URLs (127.0.0.1 or localhost).");
    }
    let port = parsed.port().unwrap_or(9222);
    if port == 0 {
        bail!("CDP endpoint port must be non-zero.");
    }
    Ok((format!("{}://{}:{port}", parsed.scheme(), host), port))
}

async fn is_cdp_endpoint_ready(base_url: &str) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_millis(500))
        .timeout(Duration::from_millis(800))
        .build()
    else {
        return false;
    };
    let version_url = format!("{}/json/version", base_url.trim_end_matches('/'));
    client
        .get(&version_url)
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

fn browser_profile_slug(executable_path: &str) -> String {
    let lower = executable_path.to_ascii_lowercase();
    if lower.contains("edge") || lower.contains("msedge") {
        "edge".to_string()
    } else if lower.contains("brave") {
        "brave".to_string()
    } else if lower.contains("vivaldi") {
        "vivaldi".to_string()
    } else if lower.contains("canary") {
        "chrome-canary".to_string()
    } else if lower.contains("chrome") {
        "chrome".to_string()
    } else if lower.contains("chromium") {
        "chromium".to_string()
    } else {
        let stem = Path::new(executable_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("custom");
        let slug = slugify_name(stem);
        if slug.is_empty() {
            "custom".to_string()
        } else {
            slug
        }
    }
}

fn chromium_launch_args(port: u16, profile_dir: &Path) -> Vec<String> {
    vec![
        "--remote-debugging-address=127.0.0.1".to_string(),
        format!("--remote-debugging-port={port}"),
        format!("--user-data-dir={}", profile_dir.to_string_lossy()),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-sync".to_string(),
        "--disable-background-mode".to_string(),
        "--hide-crash-restore-bubble".to_string(),
        "--disable-session-crashed-bubble".to_string(),
        "--disable-features=EdgeSyncSettings".to_string(),
        "about:blank".to_string(),
    ]
}

/// Clear Chromium's crash flag in `Default/Preferences` before launching an
/// idle profile so a prior force-kill never pops up a "Restore pages?" bubble.
fn mark_chromium_profile_clean_exit(profile_dir: &Path) {
    let pref_path = profile_dir.join("Default").join("Preferences");
    let Ok(raw) = fs::read_to_string(&pref_path) else {
        return;
    };
    let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return;
    };
    let Some(root) = val.as_object_mut() else {
        return;
    };
    let profile_entry = root
        .entry("profile")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if let Some(profile_obj) = profile_entry.as_object_mut() {
        profile_obj.insert("exit_type".to_string(), serde_json::json!("Normal"));
        profile_obj.insert("exited_cleanly".to_string(), serde_json::json!(true));
    }
    if let Ok(encoded) = serde_json::to_vec(&val) {
        let _ = write_private_file(&pref_path, &encoded);
    }
}

#[cfg(target_os = "macos")]
fn resolve_macos_app_bundle(executable_path: &str) -> Option<PathBuf> {
    let marker = ".app/Contents/MacOS/";
    if let Some(idx) = executable_path.find(marker) {
        let bundle = PathBuf::from(&executable_path[..idx + 4]);
        if bundle.is_dir() {
            return Some(bundle);
        }
    }
    let path = PathBuf::from(executable_path);
    if path.is_dir() && path.extension().and_then(|e| e.to_str()) == Some("app") {
        return Some(path);
    }
    None
}

fn sha256_regular_file_hex(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).with_context(|| format!("open '{}'", path.display()))?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("Browser executable must be a regular file.");
    }
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn find_trusted_detected_browser<'a>(
    candidate: &Path,
    detected: &'a [DetectedChromiumBrowser],
) -> Option<(&'a DetectedChromiumBrowser, PathBuf)> {
    let canon_candidate = fs::canonicalize(candidate).ok()?;
    if !fs::metadata(&canon_candidate).is_ok_and(|m| m.is_file()) {
        return None;
    }
    for browser in detected {
        if let Ok(canon_detected) = fs::canonicalize(&browser.executable_path) {
            if canon_detected == canon_candidate {
                return Some((browser, canon_candidate));
            }
        }
    }
    None
}

async fn confirm_custom_browser_native(
    app: &AppHandle,
    canonical_path: &Path,
    sha256: &str,
) -> Result<bool> {
    let app = app.clone();
    let path_str = canonical_path.display().to_string();
    let digest_prefix = &sha256[..16.min(sha256.len())];
    let message = format!(
        "LUCID wants to launch a custom browser executable that was not auto-detected:\n\n\
         Executable: {path_str}\n\
         SHA-256: {digest_prefix}…\n\n\
         Only allow a trusted Chromium-based browser binary."
    );
    let title = "Confirm Custom Browser Executable".to_string();
    tokio::task::spawn_blocking(move || {
        use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
        app.dialog()
            .message(message)
            .title(title)
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom(
                "Allow & Launch".to_string(),
                "Cancel".to_string(),
            ))
            .blocking_show()
    })
    .await
    .context("native browser confirmation dialog failed")
}

/// Resolve the browser binary to launch: auto-detected trusted installations
/// proceed directly, while any custom executable requires explicit native
/// operator confirmation and is SHA-256 pinned in `tools-hub.json`.
fn resolve_and_authorize_browser_executable<F>(
    state_dir: &Path,
    preferred_executable: Option<&str>,
    detected: &[DetectedChromiumBrowser],
    confirm_custom: F,
) -> Result<(String, String)>
where
    F: FnOnce(&Path, &str) -> Result<bool>,
{
    let requested = preferred_executable
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let Some(mut candidate_raw) = requested else {
        let first = detected.first().ok_or_else(|| {
            anyhow!("No Chromium browser (Chrome, Edge, Brave, Vivaldi, or Chromium) was found. Install one or select a custom binary.")
        })?;
        let canon = fs::canonicalize(&first.executable_path).with_context(|| {
            format!(
                "Selected browser executable was not found: {}",
                first.executable_path
            )
        })?;
        return Ok((canon.to_string_lossy().into_owned(), first.name.clone()));
    };

    let mut pair = vec!["--executablePath".to_string(), candidate_raw];
    normalize_browser_executable_args(&mut pair);
    candidate_raw = pair.remove(1);

    let candidate_path = Path::new(&candidate_raw);
    if !candidate_path.is_absolute() {
        bail!("Browser executable path must be absolute.");
    }
    if let Some((trusted, canon)) = find_trusted_detected_browser(candidate_path, detected) {
        return Ok((canon.to_string_lossy().into_owned(), trusted.name.clone()));
    }

    let canon = fs::canonicalize(candidate_path)
        .map_err(|_| anyhow!("Selected browser executable was not found: {candidate_raw}"))?;
    let meta = fs::metadata(&canon)?;
    if !meta.is_file() {
        bail!("Selected browser executable must be a regular file.");
    }
    let canon_str = canon.to_string_lossy().into_owned();
    let sha256 = sha256_regular_file_hex(&canon)?;

    let mut state = load_tools_state(state_dir);
    let already_pinned = state
        .approved_custom_browsers
        .get(&canon_str)
        .is_some_and(|pinned| pinned == &sha256);
    if !already_pinned {
        if !confirm_custom(&canon, &sha256)? {
            bail!("Custom browser executable launch was cancelled by operator.");
        }
        state
            .approved_custom_browsers
            .insert(canon_str.clone(), sha256);
        save_tools_state(state_dir, &state)?;
    }

    let browser_name = canon
        .file_stem()
        .and_then(|s| s.to_str())
        .map(ToString::to_string)
        .unwrap_or_else(|| "Chromium".to_string());
    Ok((canon_str, browser_name))
}

async fn ensure_chromium_cdp_browser_running(
    app: &AppHandle,
    state_dir: &Path,
    preferred_executable: Option<&str>,
    cdp_url: &str,
) -> Result<BrowserLaunchOutcome> {
    let (base_url, port) = parse_loopback_cdp_port(cdp_url)?;
    let detected = detect_installed_chromium_browsers();

    // Precompute profile slug/name for the already-running fast path without
    // executing anything.
    let normalized_preview = preferred_executable
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| {
            let mut pair = vec!["--executablePath".to_string(), raw.to_string()];
            normalize_browser_executable_args(&mut pair);
            pair.remove(1)
        })
        .or_else(|| detected.first().map(|b| b.executable_path.clone()));
    let preview_slug = normalized_preview
        .as_deref()
        .map(browser_profile_slug)
        .unwrap_or_else(|| "chromium".to_string());
    let preview_profile_dir = state_dir.join("browser-profile").join(&preview_slug);
    let preview_name = normalized_preview
        .as_deref()
        .and_then(|p| {
            detected
                .iter()
                .find(|b| b.executable_path == p)
                .map(|b| b.name.clone())
        })
        .unwrap_or_else(|| "Chromium".to_string());

    // 1. Reuse any browser already listening on the target loopback CDP port.
    if is_cdp_endpoint_ready(&base_url).await {
        return Ok(BrowserLaunchOutcome {
            already_running: true,
            browser_name: preview_name,
            cdp_url: base_url,
            profile_dir: preview_profile_dir.to_string_lossy().into_owned(),
        });
    }

    // Authorize the executable before spawning: detected browsers proceed
    // directly; custom paths require native confirmation and SHA-256 pinning.
    let custom_probe = preferred_executable
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| {
            let mut pair = vec!["--executablePath".to_string(), raw.to_string()];
            normalize_browser_executable_args(&mut pair);
            pair.remove(1)
        });
    let mut preconfirmed_custom: Option<(String, String)> = None;
    if let Some(ref candidate_raw) = custom_probe {
        let candidate_path = Path::new(candidate_raw);
        if candidate_path.is_absolute()
            && find_trusted_detected_browser(candidate_path, &detected).is_none()
        {
            if let Ok(canon) = fs::canonicalize(candidate_path) {
                if fs::metadata(&canon).is_ok_and(|m| m.is_file()) {
                    let canon_str = canon.to_string_lossy().into_owned();
                    let sha256 = sha256_regular_file_hex(&canon)?;
                    let state = load_tools_state(state_dir);
                    if state.approved_custom_browsers.get(&canon_str) != Some(&sha256) {
                        if !confirm_custom_browser_native(app, &canon, &sha256).await? {
                            bail!("Custom browser executable launch was cancelled by operator.");
                        }
                        preconfirmed_custom = Some((canon_str, sha256));
                    }
                }
            }
        }
    }

    let (exec_path, browser_name) = {
        // The custom-browser dialog (above) already ran unlocked; pinning is a
        // short read-modify-write of tools-hub.json.
        let _guard = tools_state_lock().lock().await;
        resolve_and_authorize_browser_executable(
            state_dir,
            preferred_executable,
            &detected,
            |canon, sha256| {
                let canon_str = canon.to_string_lossy();
                Ok(preconfirmed_custom
                    .as_ref()
                    .is_some_and(|(p, h)| p == canon_str.as_ref() && h == sha256))
            },
        )?
    };

    let slug = browser_profile_slug(&exec_path);
    let profile_dir = state_dir.join("browser-profile").join(&slug);

    fs::create_dir_all(&profile_dir).with_context(|| {
        format!(
            "Failed to create dedicated browser profile directory '{}'",
            profile_dir.display()
        )
    })?;
    mark_chromium_profile_clean_exit(&profile_dir);

    let launch_args = chromium_launch_args(port, &profile_dir);

    // 2. Spawn detached per OS with zero unsafe code.
    #[cfg(target_os = "macos")]
    {
        if let Some(bundle) = resolve_macos_app_bundle(&exec_path) {
            std::process::Command::new("open")
                .arg("-na")
                .arg(&bundle)
                .arg("--args")
                .args(&launch_args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .with_context(|| format!("Failed to open '{}'", bundle.display()))?;
        } else {
            std::process::Command::new(&exec_path)
                .args(&launch_args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .with_context(|| format!("Failed to launch '{exec_path}'"))?;
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NEW_PROCESS_GROUP (0x200) keeps the GUI browser window visible
        // and independent of LUCID's console/process lifecycle.
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        std::process::Command::new(&exec_path)
            .args(&launch_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .with_context(|| format!("Failed to launch '{exec_path}'"))?;
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new(&exec_path)
            .args(&launch_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Failed to launch '{exec_path}'"))?;
    }

    // 3. Wait up to 15s for the browser's loopback CDP endpoint to respond.
    for _ in 0..42 {
        tokio::time::sleep(Duration::from_millis(350)).await;
        if is_cdp_endpoint_ready(&base_url).await {
            return Ok(BrowserLaunchOutcome {
                already_running: false,
                browser_name,
                cdp_url: base_url,
                profile_dir: profile_dir.to_string_lossy().into_owned(),
            });
        }
    }

    bail!(
        "{browser_name} launched, but its debug endpoint at {base_url} did not respond within 15s."
    )
}

#[tauri::command]
pub async fn launch_chromium_browser(
    window: WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    executable_path: Option<String>,
    cdp_url: Option<String>,
) -> Result<BrowserLaunchOutcome, String> {
    require_main_window(&window)?;
    if tor_proxy_addr().map_err(|e| e.to_string())?.is_some() {
        return Err("External browser launch is disabled in Tor / TailsOS mode.".to_string());
    }
    let url = cdp_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("http://127.0.0.1:9222");
    ensure_chromium_cdp_browser_running(&app, &ctrl.state_dir, executable_path.as_deref(), url)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn detect_chromium_browsers(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<ChromiumBrowsersInfo, String> {
    require_main_window(&window)?;
    let profile_dir = ctrl.state_dir.join("browser-profile");
    Ok(ChromiumBrowsersInfo {
        browsers: detect_installed_chromium_browsers(),
        persistent_profile_dir: profile_dir.to_string_lossy().into_owned(),
        platform: std::env::consts::OS,
    })
}

// ---------------------------------------------------------------------------
// Managed Portable Node.js LTS Runtime (SHA-256 Pinned + Atomic Updates)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct ManagedRuntimesManifest {
    schema_version: u32,
    node_lts: ManagedNodeLtsManifest,
}

#[derive(Debug, Clone, Deserialize)]
struct ManagedNodeLtsManifest {
    track: String,
    codename: String,
    eol: String,
    version: String,
    released_at: String,
    base_url: String,
    artifacts: HashMap<String, ManagedRuntimeArtifact>,
}

#[derive(Debug, Clone, Deserialize)]
struct ManagedRuntimeArtifact {
    filename: String,
    sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstalledNodeRuntimeReceipt {
    version: String,
    target: String,
    sha256: String,
    installed_at_unix: u64,
}

fn managed_node_install_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn managed_runtimes_manifest() -> Result<ManagedRuntimesManifest> {
    let manifest: ManagedRuntimesManifest = serde_json::from_str(MANAGED_RUNTIMES_JSON)
        .context("parse embedded managed-runtimes.json")?;
    if manifest.schema_version != 1 {
        bail!(
            "Unsupported managed-runtimes.json schema_version {}",
            manifest.schema_version
        );
    }
    if !manifest.node_lts.track.starts_with('v') || manifest.node_lts.released_at.len() != 10 {
        bail!("Invalid managed-runtimes.json track or released_at metadata.");
    }
    Ok(manifest)
}

fn current_node_runtime_target() -> Option<&'static str> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Some("win-x64")
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        Some("win-arm64")
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Some("darwin-arm64")
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        Some("darwin-x64")
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Some("linux-x64")
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        Some("linux-arm64")
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        None
    }
}

fn managed_node_base_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("runtime").join("node")
}

fn managed_node_current_dir(state_dir: &Path) -> PathBuf {
    managed_node_base_dir(state_dir).join("current")
}

fn managed_node_receipt_path(state_dir: &Path) -> PathBuf {
    managed_node_base_dir(state_dir).join("installed.json")
}

fn managed_node_bin_dir(state_dir: &Path, is_windows: bool) -> Option<PathBuf> {
    let current = managed_node_current_dir(state_dir);
    if is_windows {
        direct_windows_node_cli(&current, "npx-cli.js").map(|_| current)
    } else {
        let bin = current.join("bin");
        if bin.join("node").is_file() && bin.join("npx").is_file() {
            Some(bin)
        } else {
            None
        }
    }
}

fn load_installed_node_receipt(state_dir: &Path) -> Option<InstalledNodeRuntimeReceipt> {
    let bytes = fs::read(managed_node_receipt_path(state_dir)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_safe_archive_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn detect_node_runtime_status(state_dir: &Path) -> NodeRuntimeStatus {
    let manifest = managed_runtimes_manifest().ok();
    let (target_version, codename, eol, target_supported) = match &manifest {
        Some(m) => {
            let supported =
                current_node_runtime_target().is_some_and(|t| m.node_lts.artifacts.contains_key(t));
            (
                m.node_lts.version.clone(),
                m.node_lts.codename.clone(),
                m.node_lts.eol.clone(),
                supported,
            )
        }
        None => (String::new(), String::new(), String::new(), false),
    };

    if let Some(bin_dir) = managed_node_bin_dir(state_dir, cfg!(windows)) {
        let receipt = load_installed_node_receipt(state_dir);
        let installed_ver = receipt.map(|r| r.version);
        let update_available =
            !target_version.is_empty() && installed_ver.as_deref() != Some(target_version.as_str());
        let (prog, _) = resolve_stdio_command_in_dirs(
            "npx",
            &[],
            std::slice::from_ref(&bin_dir),
            cfg!(windows),
        );
        return NodeRuntimeStatus {
            available: true,
            source: "managed".to_string(),
            managed_installed_version: installed_ver,
            managed_target_version: target_version,
            managed_codename: codename,
            managed_eol: eol,
            update_available,
            target_supported,
            active_npx_path: Some(prog.to_string_lossy().into_owned()),
        };
    }

    let system_dirs = augmented_mcp_search_dirs(None);
    let (prog, _) = resolve_stdio_command_in_dirs("npx", &[], &system_dirs, cfg!(windows));
    let prog_path = PathBuf::from(&prog);
    if prog_path.is_file() {
        return NodeRuntimeStatus {
            available: true,
            source: "system".to_string(),
            managed_installed_version: None,
            managed_target_version: target_version,
            managed_codename: codename,
            managed_eol: eol,
            update_available: false,
            target_supported,
            active_npx_path: Some(prog_path.to_string_lossy().into_owned()),
        };
    }

    NodeRuntimeStatus {
        available: false,
        source: "none".to_string(),
        managed_installed_version: None,
        managed_target_version: target_version,
        managed_codename: codename,
        managed_eol: eol,
        update_available: false,
        target_supported,
        active_npx_path: None,
    }
}

fn validate_managed_node_download_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).context("invalid Node.js download URL")?;
    if url.scheme() != "https" {
        bail!("Node.js runtime downloads require HTTPS.");
    }
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if host != "nodejs.org" && !host.ends_with(".nodejs.org") {
        bail!("Refusing Node.js runtime download from unexpected host '{host}'.");
    }
    Ok(url)
}

async fn extract_managed_node_archive(archive_path: &Path, extract_dir: &Path) -> Result<()> {
    fs::create_dir_all(extract_dir).context("create managed Node.js extract directory")?;

    #[cfg(windows)]
    {
        let system_tar = std::env::var_os("SystemRoot")
            .map(|r| PathBuf::from(r).join("System32").join("tar.exe"))
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\tar.exe"));
        let tar_ok = if system_tar.is_file() {
            let mut tar_cmd = Command::new(&system_tar);
            tar_cmd
                .arg("-xf")
                .arg(archive_path)
                .arg("-C")
                .arg(extract_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .creation_flags(CREATE_NO_WINDOW);
            matches!(tar_cmd.status().await, Ok(s) if s.success())
        } else {
            false
        };

        if !tar_ok {
            // Fallback to built-in PowerShell Expand-Archive, passing paths
            // strictly via environment variables (zero shell quoting risk).
            let mut ps = Command::new("powershell.exe");
            ps.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Expand-Archive -LiteralPath $env:LUCID_NODE_ARCHIVE -DestinationPath $env:LUCID_NODE_DEST -Force",
            ])
            .env("LUCID_NODE_ARCHIVE", archive_path)
            .env("LUCID_NODE_DEST", extract_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
            let out = ps
                .output()
                .await
                .context("start PowerShell to extract Node.js archive")?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                bail!("Failed to extract Node.js archive: {}", err.trim());
            }
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let out = Command::new("tar")
            .arg("-xzf")
            .arg(archive_path)
            .arg("-C")
            .arg(extract_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await
            .context("start tar to extract Node.js archive")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("Failed to extract Node.js archive: {}", err.trim());
        }
        Ok(())
    }
}

async fn install_or_update_managed_node_inner(state_dir: &Path) -> Result<()> {
    let _guard = managed_node_install_lock().lock().await;
    let manifest = managed_runtimes_manifest()?;
    let target = current_node_runtime_target().ok_or_else(|| {
        anyhow!(
            "Managed portable Node.js runtime is not supported on {}-{}. Install Node.js manually.",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;
    let artifact = manifest.node_lts.artifacts.get(target).ok_or_else(|| {
        anyhow!("No pinned Node.js LTS artifact configured for target '{target}'.")
    })?;
    if !is_safe_archive_filename(&artifact.filename) {
        bail!("Unsafe Node.js archive filename in manifest.");
    }
    if !is_valid_sha256_hex(&artifact.sha256) {
        bail!("Invalid SHA-256 pin in managed-runtimes.json.");
    }

    let download_url = format!(
        "{}/{}",
        manifest.node_lts.base_url.trim_end_matches('/'),
        artifact.filename
    );
    let verified_url = validate_managed_node_download_url(&download_url)?;

    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(300))
        .user_agent("LUCID-Desktop/0.2")
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 4 {
                return attempt.error("too many redirects downloading Node.js runtime");
            }
            if validate_managed_node_download_url(attempt.url().as_str()).is_err() {
                return attempt.error("refusing redirect outside https://nodejs.org");
            }
            attempt.follow()
        }));
    if let Some(tor_addr) = tor_proxy_addr()? {
        let proxy = reqwest::Proxy::all(format!("socks5h://{tor_addr}"))
            .context("configure Tor proxy for managed Node.js download")?;
        builder = builder.proxy(proxy);
    }
    let client = builder
        .build()
        .context("build HTTP client for managed Node.js download")?;

    let base_dir = managed_node_base_dir(state_dir);
    fs::create_dir_all(&base_dir).context("create managed Node.js runtime directory")?;
    let staging_dir = base_dir.join(format!(".staging-{}", Uuid::new_v4()));
    fs::create_dir_all(&staging_dir).context("create managed Node.js staging directory")?;

    let install_result: Result<()> = async {
        let archive_path = staging_dir.join(&artifact.filename);
        let mut resp = client
            .get(verified_url)
            .send()
            .await
            .context("download official Node.js LTS archive from nodejs.org")?;
        if !resp.status().is_success() {
            bail!(
                "Node.js LTS download failed with HTTP {}.",
                resp.status().as_u16()
            );
        }

        let mut file = tokio::fs::File::create(&archive_path)
            .await
            .context("create temporary Node.js archive file")?;
        let mut hasher = Sha256::new();
        let mut total_bytes: u64 = 0;
        while let Some(chunk) = resp.chunk().await.context("read Node.js archive stream")? {
            total_bytes = total_bytes.saturating_add(chunk.len() as u64);
            if total_bytes > MAX_MANAGED_NODE_ARCHIVE_BYTES {
                bail!("Node.js archive exceeded 128 MiB safety limit.");
            }
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .context("write Node.js archive chunk")?;
        }
        file.flush().await.context("flush Node.js archive")?;
        drop(file);

        let actual_sha256 = hex::encode(hasher.finalize());
        if actual_sha256 != artifact.sha256 {
            bail!(
                "SHA-256 verification failed for {}: expected {}, got {}.",
                artifact.filename,
                artifact.sha256,
                actual_sha256
            );
        }

        let extract_dir = staging_dir.join("extract");
        extract_managed_node_archive(&archive_path, &extract_dir).await?;

        let expected_root_name = format!("node-v{}-{target}", manifest.node_lts.version);
        let extracted_root = extract_dir.join(&expected_root_name);
        if !extracted_root.is_dir() {
            bail!(
                "Extracted Node.js archive did not contain expected folder '{expected_root_name}'."
            );
        }

        #[cfg(windows)]
        let layout_valid = direct_windows_node_cli(&extracted_root, "npx-cli.js").is_some();
        #[cfg(not(windows))]
        let layout_valid = extracted_root.join("bin").join("node").is_file()
            && extracted_root.join("bin").join("npx").is_file();
        if !layout_valid {
            bail!("Extracted Node.js archive is missing expected node/npx executables.");
        }

        // Release any running MCP child processes (crucial for Windows file locks).
        shutdown_all_mcp_sessions().await;

        let current_dir = managed_node_current_dir(state_dir);
        let backup_dir = base_dir.join(format!(".old-{}", Uuid::new_v4()));
        let had_previous = current_dir.exists();
        if had_previous {
            fs::rename(&current_dir, &backup_dir)
                .context("move previous managed Node.js runtime aside before swap")?;
        }

        if let Err(swap_err) = fs::rename(&extracted_root, &current_dir) {
            if had_previous {
                let _ = fs::rename(&backup_dir, &current_dir);
            }
            return Err(swap_err).context("activate new managed Node.js runtime");
        }

        let receipt = InstalledNodeRuntimeReceipt {
            version: manifest.node_lts.version.clone(),
            target: target.to_string(),
            sha256: artifact.sha256.clone(),
            installed_at_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        };
        let receipt_bytes = serde_json::to_vec_pretty(&receipt)?;
        write_private_file(&managed_node_receipt_path(state_dir), &receipt_bytes)?;

        if had_previous {
            let _ = fs::remove_dir_all(&backup_dir);
        }
        Ok(())
    }
    .await;

    let _ = fs::remove_dir_all(&staging_dir);
    install_result
}

#[tauri::command]
pub async fn install_or_update_managed_node_runtime(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    if tor_proxy_addr().map_err(|e| e.to_string())?.is_some() {
        return Err(
            "External MCP runtimes are locked off in Tor / TailsOS mode to prevent proxy bypass."
                .to_string(),
        );
    }
    install_or_update_managed_node_inner(&ctrl.state_dir)
        .await
        .map_err(|e| e.to_string())?;
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn remove_managed_node_runtime(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    let _guard = managed_node_install_lock().lock().await;
    shutdown_all_mcp_sessions().await;
    let current = managed_node_current_dir(&ctrl.state_dir);
    if current.exists() {
        fs::remove_dir_all(&current)
            .map_err(|e| format!("Failed to remove managed Node.js runtime: {e}"))?;
    }
    let receipt = managed_node_receipt_path(&ctrl.state_dir);
    if receipt.exists() {
        let _ = fs::remove_file(&receipt);
    }
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn discover_external_mcp_servers(
    window: WebviewWindow,
) -> Result<Vec<ExternalMcpCandidate>, String> {
    require_main_window(&window)?;
    let mut found = Vec::new();
    for (app_name, path) in candidate_external_mcp_files() {
        found.extend(parse_external_mcp_file(app_name, &path));
    }
    Ok(found)
}

// ---------------------------------------------------------------------------
// Rust-side tool call authority
// ---------------------------------------------------------------------------
//
// The WebView's approval card is not the only gate. Every `execute_chat_tool`
// call must name the model reply (`request_id`) and call (`call_id`) it
// answers; native tool calls are recorded here when a permitted local or
// Trusted Circle reply finishes, then consumed once with their exact tool
// name and arguments. A reply with no native calls whose whole text is one
// leaked ReAct envelope (the WebView's `extractLeakedReActToolCall` rule)
// records that one call the same way. Approval policy (safe auto-approve,
// always-allow, per-thread session grants, or an explicit grant) is enforced
// here too.

const MAX_PENDING_TOOL_CALLS: usize = 256;
const MAX_TOOL_CALL_REPLIES: usize = 256;
const PENDING_TOOL_CALL_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_SESSION_GRANTS: usize = 128;
const MAX_TOOL_CALL_ID_CHARS: usize = 128;
const MAX_TOOL_THREAD_ID_CHARS: usize = 128;
const MAX_OFFERED_TOOLS: usize = 512;
/// Longest reply text scanned for a leaked ReAct tool call.
pub(crate) const MAX_REACT_REPLY_BYTES: usize = 1024 * 1024;
const MAX_BROWSER_URL_ARGS: usize = 16;
const MAX_BROWSER_ARG_DEPTH: usize = 8;
const TOOL_CALL_UNLINKED: &str =
    "This tool call isn't linked to a model reply on this device, so LUCID refused to run it.";
const TOOL_CALL_UNKNOWN: &str =
    "This tool call is unknown, expired, or already used, so LUCID refused to run it.";
const TOOL_CALL_TAMPERED: &str =
    "This tool call doesn't match what the model asked for, so LUCID refused to run it.";
const TOOL_CALL_NEEDS_APPROVAL: &str = "This tool needs your approval before it can run.";
const TOOL_CALL_ROUTE_REFUSED: &str = "Tools never run for Public Pool or unverified replies.";

/// The operator's answer on the approval card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApprovalGrant {
    Once,
    Session,
    Always,
}

impl ApprovalGrant {
    fn parse(raw: Option<&str>) -> Result<Option<Self>, &'static str> {
        match raw.map(str::trim) {
            None | Some("") => Ok(None),
            Some("once") => Ok(Some(Self::Once)),
            Some("session") => Ok(Some(Self::Session)),
            Some("always") => Ok(Some(Self::Always)),
            Some(_) => Err("Unknown tool approval. Use once, session, or always."),
        }
    }
}

/// One tool call exactly as a permitted reply emitted it.
pub(crate) struct ModelToolCall<'a> {
    pub call_id: &'a str,
    pub tool_name: &'a str,
    pub arguments: &'a serde_json::Value,
}

struct PendingToolCall {
    tool_name: String,
    args_sha256: String,
    route: &'static str,
    recorded_at: Instant,
}

#[derive(Default)]
struct SessionGrants {
    scope: Option<String>,
    tools: HashSet<String>,
}

#[derive(Default)]
struct AuthorityInner {
    /// Native calls, keyed by (request ID, call ID).
    calls: HashMap<(String, String), PendingToolCall>,
    /// The one leaked ReAct call of a reply, keyed by request ID. The WebView
    /// gives it a call ID of its own, so only the request ID binds it.
    react_calls: HashMap<String, PendingToolCall>,
    session: SessionGrants,
}

impl AuthorityInner {
    fn prune(&mut self, now: Instant) {
        let fresh = |at: Instant| now.saturating_duration_since(at) < PENDING_TOOL_CALL_TTL;
        self.calls.retain(|_, call| fresh(call.recorded_at));
        self.react_calls.retain(|_, call| fresh(call.recorded_at));
        while self.calls.len() > MAX_PENDING_TOOL_CALLS {
            let Some(oldest) = self
                .calls
                .iter()
                .min_by_key(|(_, call)| call.recorded_at)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.calls.remove(&oldest);
        }
        while self.react_calls.len() > MAX_TOOL_CALL_REPLIES {
            let Some(oldest) = self
                .react_calls
                .iter()
                .min_by_key(|(_, call)| call.recorded_at)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.react_calls.remove(&oldest);
        }
    }
}

/// Bounded, in-memory record of model tool calls and session approvals.
#[derive(Default)]
pub(crate) struct ToolCallAuthority {
    inner: std::sync::Mutex<AuthorityInner>,
}

/// What [`ToolCallAuthority::authorize`] decided for one call.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AuthorizedToolCall {
    pub route: &'static str,
    /// Persist the tool to `always_allowed_tools` (local route, "always" grant).
    pub persist_always: bool,
}

/// Facts from persisted Tools Hub state the policy needs.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ToolPolicyFacts {
    pub safe_auto_approve: bool,
    pub always_allowed: bool,
    pub never_always: bool,
}

/// One `execute_chat_tool` call, as the WebView sent it.
pub(crate) struct ToolCallClaim<'a> {
    pub request_id: Option<&'a str>,
    pub call_id: Option<&'a str>,
    pub thread_id: Option<&'a str>,
    pub tool_name: &'a str,
    pub arguments: &'a serde_json::Value,
    pub grant: Option<ApprovalGrant>,
}

#[derive(Debug, PartialEq, Eq)]
enum ToolPolicyDecision {
    Run {
        grant_session: bool,
        persist_always: bool,
    },
    Deny(&'static str),
}

/// Approval policy, mirroring the chat UI: on this device and the operator's
/// Trusted Circle (`local`, `trusted-circle`, `trusted-circle-sharded`), a tool
/// runs when it is safe-auto-approved, always-allowed, session-approved, or
/// explicitly approved (browser navigation/script tools never persist as
/// always-allowed); any other route (Public Pool / unknown) never runs tools.
fn decide_tool_policy(
    route: &str,
    facts: ToolPolicyFacts,
    session_granted: bool,
    grant: Option<ApprovalGrant>,
    never_always: bool,
) -> ToolPolicyDecision {
    let run = |grant_session, persist_always| ToolPolicyDecision::Run {
        grant_session,
        persist_always,
    };
    match route {
        "local" | "trusted-circle" | "trusted-circle-sharded" => match grant {
            Some(ApprovalGrant::Once) => run(false, false),
            Some(ApprovalGrant::Session) => run(true, false),
            // Browser navigation and script tools are never saved as "always":
            // that answer lasts for this chat thread only.
            Some(ApprovalGrant::Always) if never_always => run(true, false),
            Some(ApprovalGrant::Always) => run(true, true),
            None if facts.safe_auto_approve
                || (facts.always_allowed && !never_always)
                || session_granted =>
            {
                run(false, false)
            }
            None => ToolPolicyDecision::Deny(TOOL_CALL_NEEDS_APPROVAL),
        },
        _ => ToolPolicyDecision::Deny(TOOL_CALL_ROUTE_REFUSED),
    }
}

/// The only routes whose replies may ask this device to run tools.
fn permitted_tool_route(route: &str) -> Option<&'static str> {
    match route {
        "local" => Some("local"),
        "trusted-circle" => Some("trusted-circle"),
        "trusted-circle-sharded" => Some("trusted-circle-sharded"),
        _ => None,
    }
}

fn normalize_tool_request_id(raw: &str) -> Option<String> {
    Uuid::parse_str(raw.trim())
        .ok()
        .map(|id| id.hyphenated().to_string())
}

fn valid_tool_call_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.chars().count() <= MAX_TOOL_CALL_ID_CHARS
        && !raw.chars().any(char::is_control)
}

fn normalize_tool_thread_id(raw: Option<&str>) -> Result<Option<String>, &'static str> {
    let Some(raw) = raw.map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    if raw.len() > MAX_TOOL_THREAD_ID_CHARS
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        return Err("Invalid chat thread ID.");
    }
    Ok(Some(raw.to_string()))
}

/// Arguments as both sides of the IPC boundary see them: `null` is `{}`, a
/// JSON-encoded object string is that object.
fn canonical_tool_arguments(arguments: &serde_json::Value) -> serde_json::Value {
    match arguments {
        serde_json::Value::Null => serde_json::json!({}),
        serde_json::Value::String(raw) => match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(parsed @ serde_json::Value::Object(_)) => parsed,
            _ => arguments.clone(),
        },
        other => other.clone(),
    }
}

/// Key-sorted JSON with numbers in their f64 form, so a value survives a JSON
/// round trip through the WebView unchanged.
fn write_canonical_json(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::Value::String(key.clone()).to_string());
                out.push(':');
                write_canonical_json(&map[key], out);
            }
            out.push('}');
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out);
            }
            out.push(']');
        }
        serde_json::Value::Number(number) => match number.as_f64() {
            Some(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 => {
                out.push_str(&(f as i64).to_string());
            }
            Some(f) => out.push_str(&format!("{f:?}")),
            None => out.push_str(&number.to_string()),
        },
        other => out.push_str(&other.to_string()),
    }
}

pub(crate) fn canonical_tool_args_sha256(arguments: &serde_json::Value) -> String {
    let mut canonical = String::new();
    write_canonical_json(&canonical_tool_arguments(arguments), &mut canonical);
    hex::encode(Sha256::digest(canonical.as_bytes()))
}

/// The WebView's `String.prototype.trim`: Unicode white space plus the BOM.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// Rust twin of the WebView's `extractLeakedReActToolCall`. Matches only when
/// the whole reply text (optionally inside one markdown code fence) is a single
/// JSON object with exactly the keys `action` + `action_input` or `name` +
/// `arguments`, naming an offered tool; arguments are an object, a JSON object
/// string, an empty string, or null.
fn extract_react_tool_call(
    text: &str,
    offered: &HashSet<&str>,
) -> Option<(String, serde_json::Value)> {
    if offered.is_empty() {
        return None;
    }
    let mut body = js_trim(text);
    if body.len() >= 6 && body.starts_with("```") && body.ends_with("```") {
        let inner = &body[3..body.len() - 3];
        let inner = match inner.get(..4) {
            Some(tag) if tag.eq_ignore_ascii_case("json") => &inner[4..],
            _ => inner,
        };
        body = js_trim(inner);
    }
    if !body.starts_with('{') || !body.ends_with('}') {
        return None;
    }
    let serde_json::Value::Object(mut object) = serde_json::from_str(body).ok()? else {
        return None;
    };
    if object.len() != 2 {
        return None;
    }
    let (name, input) = if object.contains_key("action") && object.contains_key("action_input") {
        (object.remove("action")?, object.remove("action_input")?)
    } else if object.contains_key("name") && object.contains_key("arguments") {
        (object.remove("name")?, object.remove("arguments")?)
    } else {
        return None;
    };
    let serde_json::Value::String(name) = name else {
        return None;
    };
    if !offered.contains(name.as_str()) {
        return None;
    }
    let arguments = match input {
        serde_json::Value::String(raw) => {
            let raw = js_trim(&raw);
            if raw.is_empty() {
                serde_json::json!({})
            } else {
                match serde_json::from_str::<serde_json::Value>(raw).ok()? {
                    parsed @ serde_json::Value::Object(_) => parsed,
                    _ => return None,
                }
            }
        }
        object @ serde_json::Value::Object(_) => object,
        serde_json::Value::Null => serde_json::json!({}),
        _ => return None,
    };
    Some((name, arguments))
}

/// Tool names offered to the model in an Ollama/OpenAI `tools` array.
pub(crate) fn offered_tool_names(tools: &[serde_json::Value]) -> Vec<String> {
    tools
        .iter()
        .filter_map(|tool| tool.pointer("/function/name")?.as_str())
        .filter_map(sanitize_tool_name)
        .take(MAX_OFFERED_TOOLS)
        .collect()
}

impl ToolCallAuthority {
    fn revoke_mcp_server(&self, server: &McpServerConfig) {
        let prefix = mcp_wire_prefix(server);
        let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        inner
            .session
            .tools
            .retain(|name| !name.starts_with(&prefix));
        inner
            .calls
            .retain(|_, call| !call.tool_name.starts_with(&prefix));
        inner
            .react_calls
            .retain(|_, call| !call.tool_name.starts_with(&prefix));
    }

    /// Record a finished reply. Public Pool and unverified replies record
    /// nothing, so no tool call from them can ever be authorized. Only calls
    /// naming a tool the request offered are recorded. `reply_text` is the
    /// reply's full streamed text, or `None` when it was too long to keep.
    pub(crate) fn record_reply(
        &self,
        request_id: &str,
        route: &str,
        public_request: bool,
        offered_tools: &[String],
        calls: &[ModelToolCall<'_>],
        reply_text: Option<&str>,
    ) {
        self.record_reply_at(
            Instant::now(),
            request_id,
            route,
            public_request,
            offered_tools,
            calls,
            reply_text,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn record_reply_at(
        &self,
        now: Instant,
        request_id: &str,
        route: &str,
        public_request: bool,
        offered_tools: &[String],
        calls: &[ModelToolCall<'_>],
        reply_text: Option<&str>,
    ) {
        if public_request {
            return;
        }
        let (Some(route), Some(request_id)) = (
            permitted_tool_route(route),
            normalize_tool_request_id(request_id),
        ) else {
            return;
        };
        let offered: HashSet<&str> = offered_tools
            .iter()
            .take(MAX_OFFERED_TOOLS)
            .map(String::as_str)
            .collect();
        // Native calls win over a ReAct echo of them, as in the WebView.
        let react_call = if calls.is_empty() {
            reply_text.and_then(|text| extract_react_tool_call(text, &offered))
        } else {
            None
        };
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        for call in calls {
            if !valid_tool_call_id(call.call_id) || !offered.contains(call.tool_name) {
                continue;
            }
            inner.calls.insert(
                (request_id.clone(), call.call_id.to_string()),
                PendingToolCall {
                    tool_name: call.tool_name.to_string(),
                    args_sha256: canonical_tool_args_sha256(call.arguments),
                    route,
                    recorded_at: now,
                },
            );
        }
        if let Some((tool_name, arguments)) = react_call {
            inner.react_calls.insert(
                request_id,
                PendingToolCall {
                    tool_name,
                    args_sha256: canonical_tool_args_sha256(&arguments),
                    route,
                    recorded_at: now,
                },
            );
        }
        inner.prune(now);
    }

    /// Bind a call to the model reply it answers and apply approval policy.
    /// A call is consumed only when it is allowed to run.
    pub(crate) fn authorize(
        &self,
        claim: &ToolCallClaim<'_>,
        facts: ToolPolicyFacts,
    ) -> Result<AuthorizedToolCall, &'static str> {
        self.authorize_at(Instant::now(), claim, facts)
    }

    fn authorize_at(
        &self,
        now: Instant,
        claim: &ToolCallClaim<'_>,
        facts: ToolPolicyFacts,
    ) -> Result<AuthorizedToolCall, &'static str> {
        let (Some(request_id), Some(call_id)) = (claim.request_id, claim.call_id) else {
            return Err(TOOL_CALL_UNLINKED);
        };
        let request_id = normalize_tool_request_id(request_id).ok_or(TOOL_CALL_UNLINKED)?;
        if !valid_tool_call_id(call_id) {
            return Err(TOOL_CALL_UNLINKED);
        }
        let scope = normalize_tool_thread_id(claim.thread_id)?;
        let never_always = facts.never_always || is_never_always_allow_tool(claim.tool_name);
        let args_sha256 = canonical_tool_args_sha256(claim.arguments);
        let key = (request_id.clone(), call_id.to_string());
        let matches = |call: &PendingToolCall| {
            call.tool_name == claim.tool_name && call.args_sha256 == args_sha256
        };

        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.prune(now);
        let native = inner
            .calls
            .get(&key)
            .map(|call| (call.route, matches(call)));
        let react = inner
            .react_calls
            .get(&request_id)
            .map(|call| (call.route, matches(call)));
        // A tampered call burns the record it tried to reuse.
        let (route, is_native) = match (native, react) {
            (Some((route, true)), _) => (route, true),
            (Some((_, false)), _) => {
                inner.calls.remove(&key);
                return Err(TOOL_CALL_TAMPERED);
            }
            (None, Some((route, true))) => (route, false),
            (None, Some((_, false))) => {
                inner.react_calls.remove(&request_id);
                return Err(TOOL_CALL_TAMPERED);
            }
            (None, None) => return Err(TOOL_CALL_UNKNOWN),
        };

        // Session grants belong to one chat thread; a new thread starts clean,
        // and a call that names no thread neither uses nor records them.
        if inner.session.scope != scope {
            inner.session = SessionGrants {
                scope,
                tools: HashSet::new(),
            };
        }
        let in_thread = inner.session.scope.is_some();
        let session_granted = in_thread && inner.session.tools.contains(claim.tool_name);
        match decide_tool_policy(route, facts, session_granted, claim.grant, never_always) {
            ToolPolicyDecision::Deny(message) => Err(message),
            ToolPolicyDecision::Run {
                grant_session,
                persist_always,
            } => {
                if is_native {
                    inner.calls.remove(&key);
                } else {
                    inner.react_calls.remove(&request_id);
                }
                if grant_session && in_thread && inner.session.tools.len() < MAX_SESSION_GRANTS {
                    inner.session.tools.insert(claim.tool_name.to_string());
                }
                Ok(AuthorizedToolCall {
                    route,
                    persist_always: persist_always && !facts.always_allowed,
                })
            }
        }
    }
}

/// The MCP tool segment of a wire name (`mcp__{slug}__{tool}`), else the name.
fn mcp_wire_tool_segment(name: &str) -> &str {
    name.strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
        .map_or(name, |(_, tool)| tool)
}

/// Browser tools that load a page or run script in it (Chrome DevTools MCP,
/// Playwright, Puppeteer and similar).
pub(crate) fn is_browser_navigation_or_script_tool(raw_tool_name: &str) -> bool {
    const EXACT: &[&str] = &["goto", "evaluate", "navigate"];
    const CONTAINS: &[&str] = &[
        "navigate",
        "new_page",
        "open_url",
        "open_page",
        "goto_url",
        "evaluate_script",
        "evaluate_js",
        "tab_new",
        "new_tab",
    ];
    let name = raw_tool_name
        .trim()
        .to_ascii_lowercase()
        .replace(|c: char| !c.is_ascii_alphanumeric(), "_");
    EXACT.contains(&name.as_str())
        || CONTAINS.iter().any(|needle| name.contains(needle))
        || name.ends_with("_goto")
        || name.ends_with("_evaluate")
}

/// Tools that can never be "always" allowed (wire or raw name).
pub(crate) fn is_never_always_allow_tool(tool_name: &str) -> bool {
    is_browser_navigation_or_script_tool(mcp_wire_tool_segment(tool_name))
}

/// The one answer the policy, saved approvals and the chat UI use. A wire name
/// can be cut, so a known MCP tool is also judged by the name its server gave.
fn never_always_allowed(servers: &[McpServerConfig], tool_name: &str) -> bool {
    is_never_always_allow_tool(tool_name)
        || mcp_tools(servers).any(|(server, tool)| {
            is_browser_navigation_or_script_tool(&tool.name)
                && mcp_tool_wire_name(server, &tool.name) == tool_name
        })
}

/// Every string under a URL-like key (`url`, `href`, `uri`, `target_url`, …)
/// anywhere in a browser tool's arguments.
fn collect_browser_url_args(
    value: &serde_json::Value,
    depth: usize,
    out: &mut Vec<String>,
) -> Result<()> {
    const URL_KEYS: &[&str] = &[
        "url",
        "href",
        "uri",
        "target_url",
        "targeturl",
        "target_uri",
        "page_url",
        "pageurl",
    ];
    if depth > MAX_BROWSER_ARG_DEPTH {
        bail!("Browser tool arguments are nested too deeply to check.");
    }
    match value {
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                if URL_KEYS.contains(&key.to_ascii_lowercase().as_str()) {
                    match item {
                        serde_json::Value::String(url) => out.push(url.clone()),
                        serde_json::Value::Null => {}
                        _ => bail!("Browser tool argument '{key}' must be a URL string."),
                    }
                } else {
                    collect_browser_url_args(item, depth + 1, out)?;
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_browser_url_args(item, depth + 1, out)?;
            }
        }
        _ => {}
    }
    if out.len() > MAX_BROWSER_URL_ARGS {
        bail!("Browser tool arguments carry too many URLs to check.");
    }
    Ok(())
}

/// URLs a browser navigation tool may open: public http(s) only, never
/// `file:`, `chrome:`, `devtools:`, `javascript:`, `data:`, loopback, private,
/// or metadata addresses. `about:blank` is the one non-web page allowed.
fn browser_tool_target_urls(arguments: &serde_json::Value) -> Result<Vec<Url>> {
    let mut raw_urls = Vec::new();
    collect_browser_url_args(&canonical_tool_arguments(arguments), 0, &mut raw_urls)?;
    let mut urls = Vec::new();
    for raw in raw_urls {
        if raw.trim().eq_ignore_ascii_case("about:blank") {
            continue;
        }
        urls.push(
            validate_outbound_web_url(&raw, false)
                .with_context(|| "Browser tools may only open public http:// or https:// pages")?,
        );
    }
    Ok(urls)
}

/// [`browser_tool_target_urls`] plus a DNS check that each host resolves only
/// to public addresses.
async fn validate_browser_tool_urls(arguments: &serde_json::Value) -> Result<()> {
    for url in browser_tool_target_urls(arguments)? {
        let host = url
            .host_str()
            .ok_or_else(|| anyhow!("URL must include a hostname."))?
            .to_string();
        let port = url.port_or_known_default().unwrap_or(443);
        resolve_clearnet_host(host, port)
            .await
            .context("Browser tools may only open public http:// or https:// pages")?;
    }
    Ok(())
}

/// Facts the policy reads from persisted state for one tool.
fn tool_policy_facts(state: &ToolsHubState, tor_active: bool, tool_name: &str) -> ToolPolicyFacts {
    ToolPolicyFacts {
        safe_auto_approve: build_active_tool_specs(state, tor_active)
            .iter()
            .any(|spec| spec.name == tool_name && spec.safe_auto_approve),
        always_allowed: state.always_allowed_tools.iter().any(|t| t == tool_name),
        never_always: never_always_allowed(&state.mcp_servers, tool_name),
    }
}

/// Run one model-requested tool. `request_id` + `call_id` must name a tool
/// call a permitted reply emitted (or, by `request_id`, the one leaked ReAct
/// call its text carried); `approval_grant` (`once` | `session` |
/// `always`) is the operator's answer on the approval card, if one was shown;
/// `thread_id` scopes session grants to one chat thread.
#[tauri::command]
#[allow(clippy::too_many_arguments)] // Tauri command arguments are the IPC payload.
pub async fn execute_chat_tool(
    window: WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    tool_name: String,
    arguments: serde_json::Value,
    request_id: Option<String>,
    call_id: Option<String>,
    approval_grant: Option<String>,
    thread_id: Option<String>,
) -> Result<ToolExecutionResult, String> {
    require_main_window(&window)?;
    let grant = ApprovalGrant::parse(approval_grant.as_deref())?;
    let tor_proxy = tor_proxy_addr().map_err(|e| e.to_string())?;
    // Approval and persistence must refer to the same destination. A server
    // edit revokes both the pending call and its grants under this lock.
    let guard = tools_state_lock().lock().await;
    let mut state = load_tools_state(&ctrl.state_dir);
    let facts = tool_policy_facts(&state, tor_proxy.is_some(), &tool_name);
    let authorized = ctrl.tool_calls.authorize(
        &ToolCallClaim {
            request_id: request_id.as_deref(),
            call_id: call_id.as_deref(),
            thread_id: thread_id.as_deref(),
            tool_name: &tool_name,
            arguments: &arguments,
            grant,
        },
        facts,
    )?;
    if authorized.persist_always {
        apply_tool_approvals_patch(
            &mut state,
            ToolApprovalsPatch {
                add_always_allowed_tool: Some(tool_name.clone()),
                ..Default::default()
            },
        );
        // Failing to persist "always" leaves this run and the session grant intact.
        let _ = save_tools_state(&ctrl.state_dir, &state);
    }
    if tool_name.starts_with("mcp__") {
        // Snapshot the login before a browser check or approval dialog can
        // yield. The exchange rechecks this revision before sending arguments.
        mcp_oauth::populate_status(&ctrl.state_dir, &mut state.mcp_servers);
    }
    drop(guard);
    let ctx_size = ctrl.prefs.lock().await.llama_ctx_size;

    let mut result = match tool_name.as_str() {
        "date_time" if state.builtins.date_time => run_date_time(),
        "calculate" if state.builtins.calculate => run_calculate(&arguments),
        "web_search" if state.builtins.web_search => run_web_search(&arguments, tor_proxy).await,
        "web_fetch" if state.builtins.web_fetch => run_web_fetch(&arguments, tor_proxy).await,
        "list_local_folder" if state.builtins.local_files => {
            run_list_local_folder(&arguments, &state.builtins.allowed_folders, &ctrl.state_dir)
        }
        "read_local_file" if state.builtins.local_files => {
            run_read_local_file(&arguments, &state.builtins.allowed_folders, &ctrl.state_dir)
        }
        _ => {
            if tor_proxy.is_some() {
                ToolExecutionResult {
                    input_required: None,
                    ok: false,
                    output: "External MCP tools are disabled in Tor / TailsOS mode.".to_string(),
                    source: "Security Gate".to_string(),
                }
            } else {
                let mut matched = None;
                for server in &state.mcp_servers {
                    if !server.enabled {
                        continue;
                    }
                    for tool in &server.discovered_tools {
                        if tool.enabled && mcp_tool_wire_name(server, &tool.name) == tool_name {
                            // Browser navigation / script tools only ever open public pages.
                            if is_browser_navigation_or_script_tool(&tool.name) {
                                if let Err(err) = validate_browser_tool_urls(&arguments).await {
                                    matched = Some(ToolExecutionResult {
                                        input_required: None,
                                        ok: false,
                                        output: format!("{err:#}"),
                                        source: "Security Gate".to_string(),
                                    });
                                    break;
                                }
                            }
                            let mut server = server.clone();
                            match server.transport {
                                McpTransport::Stdio if !is_stdio_mcp_approved(&server) => {
                                    let confirmed =
                                        confirm_stdio_mcp_native(&app, &server, "start")
                                            .await
                                            .map_err(|e| e.to_string())?;
                                    let gate = {
                                        let _guard = tools_state_lock().lock().await;
                                        ensure_stdio_mcp_start_approved(
                                            &ctrl.state_dir,
                                            &mut server,
                                            |_| Ok(confirmed),
                                        )
                                    };
                                    if let Err(err) = gate {
                                        matched = Some(ToolExecutionResult {
                                            input_required: None,
                                            ok: false,
                                            output: err.to_string(),
                                            source: format!("MCP · {}", server.name),
                                        });
                                        break;
                                    }
                                }
                                McpTransport::Http if !is_http_mcp_approved(&server) => {
                                    let confirmed =
                                        confirm_http_mcp_native(&app, &server, "connect to")
                                            .await
                                            .map_err(|e| e.to_string())?;
                                    let gate = {
                                        let _guard = tools_state_lock().lock().await;
                                        ensure_http_mcp_start_approved(
                                            &ctrl.state_dir,
                                            &mut server,
                                            |_| Ok(confirmed),
                                        )
                                    };
                                    if let Err(err) = gate {
                                        matched = Some(ToolExecutionResult {
                                            input_required: None,
                                            ok: false,
                                            output: err.to_string(),
                                            source: format!("MCP · {}", server.name),
                                        });
                                        break;
                                    }
                                }
                                _ => {}
                            }
                            // If this is Chrome DevTools MCP in CDP Attach mode
                            // (`--browserUrl`), auto-launch the selected browser
                            // if nothing is listening on the loopback CDP port yet.
                            if server
                                .args
                                .iter()
                                .any(|a| a.contains("chrome-devtools-mcp"))
                            {
                                if let Some(cdp_url) =
                                    get_arg_flag_value(&server.args, "--browserUrl")
                                        .or_else(|| get_arg_flag_value(&server.args, "-u"))
                                {
                                    let pref = server
                                        .preferred_browser_executable
                                        .as_deref()
                                        .or_else(|| {
                                            server
                                                .args
                                                .iter()
                                                .position(|a| a == "--executablePath" || a == "-e")
                                                .and_then(|i| {
                                                    server.args.get(i + 1).map(String::as_str)
                                                })
                                        });
                                    match ensure_chromium_cdp_browser_running(
                                        &app,
                                        &ctrl.state_dir,
                                        pref,
                                        &cdp_url,
                                    )
                                    .await
                                    {
                                        Ok(outcome) => {
                                            if !outcome.already_running {
                                                // Reset any cached MCP session so chrome-devtools-mcp
                                                // connects fresh to the newly launched browser.
                                                close_mcp_session(&server.id).await;
                                            }
                                        }
                                        Err(err) => {
                                            matched = Some(ToolExecutionResult {
                                                input_required: None,
                                                ok: false,
                                                output: err.to_string(),
                                                source: format!("MCP · {}", server.name),
                                            });
                                            break;
                                        }
                                    }
                                }
                            }
                            matched = Some(
                                mcp_mrtr::call_mcp_server_tool(
                                    &ctrl.pending_mrtr,
                                    &ctrl.state_dir,
                                    &server,
                                    &tool.name,
                                    &arguments,
                                    authorized.route,
                                )
                                .await,
                            );
                            break;
                        }
                    }
                    if matched.is_some() {
                        break;
                    }
                }
                matched.unwrap_or_else(|| ToolExecutionResult {
                    input_required: None,
                    ok: false,
                    output: format!("Tool '{tool_name}' is not enabled."),
                    source: "Tools Hub".to_string(),
                })
            }
        }
    };

    result.output = truncate_output_for_context(&result.output, ctx_size);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn test_server(id: &str, name: &str, transport: McpTransport) -> McpServerConfig {
        McpServerConfig {
            id: id.to_string(),
            name: name.to_string(),
            transport,
            command: if transport == McpTransport::Stdio {
                "npx".to_string()
            } else {
                String::new()
            },
            args: Vec::new(),
            env: HashMap::new(),
            url: if transport == McpTransport::Http {
                "https://mcp.example.com/v1".to_string()
            } else {
                String::new()
            },
            headers: HashMap::new(),
            enabled: true,
            discovered_tools: Vec::new(),
            last_status: None,
            protocol_version: None,
            server_instructions: None,
            tools_cache_ttl_ms: None,
            preferred_browser_executable: None,
            approved_stdio_fingerprint: None,
            approved_http_fingerprint: None,
            oauth_client_id: None,
            oauth: None,
            mcp_revision: String::new(),
            context_catalog: Default::default(),
        }
    }

    pub(super) fn discovered(name: &str, enabled: bool) -> McpDiscoveredTool {
        McpDiscoveredTool {
            name: name.to_string(),
            title: None,
            description: String::new(),
            input_schema: default_object_schema(),
            output_schema: None,
            annotations: None,
            enabled,
        }
    }

    struct AuthorityFixture {
        authority: ToolCallAuthority,
        request_id: String,
        now: Instant,
    }

    impl AuthorityFixture {
        fn new(route: &str, calls: &[(&str, &str, serde_json::Value)], offered: &[&str]) -> Self {
            Self::with_text(route, calls, offered, None)
        }

        fn with_text(
            route: &str,
            calls: &[(&str, &str, serde_json::Value)],
            offered: &[&str],
            reply_text: Option<&str>,
        ) -> Self {
            let authority = ToolCallAuthority::default();
            let request_id = Uuid::new_v4().to_string();
            let now = Instant::now();
            let calls: Vec<ModelToolCall<'_>> = calls
                .iter()
                .map(|(call_id, tool_name, arguments)| ModelToolCall {
                    call_id,
                    tool_name,
                    arguments,
                })
                .collect();
            let offered: Vec<String> = offered.iter().map(ToString::to_string).collect();
            authority.record_reply_at(now, &request_id, route, false, &offered, &calls, reply_text);
            Self {
                authority,
                request_id,
                now,
            }
        }

        fn run(
            &self,
            call_id: &str,
            tool_name: &str,
            arguments: &serde_json::Value,
            thread_id: Option<&str>,
            grant: Option<ApprovalGrant>,
            facts: ToolPolicyFacts,
        ) -> Result<AuthorizedToolCall, &'static str> {
            self.authority.authorize_at(
                self.now,
                &ToolCallClaim {
                    request_id: Some(&self.request_id),
                    call_id: Some(call_id),
                    thread_id,
                    tool_name,
                    arguments,
                    grant,
                },
                facts,
            )
        }
    }

    #[test]
    fn tool_call_authority_binds_calls_to_replies_and_rejects_tampering_and_replay() {
        let args = serde_json::json!({ "path": "/tmp/a.txt", "n": 1 });
        let fx = AuthorityFixture::new(
            "local",
            &[
                ("call_1", "read_local_file", args.clone()),
                ("call_2", "read_local_file", args.clone()),
            ],
            &["read_local_file"],
        );
        let none = ToolPolicyFacts::default();
        let once = Some(ApprovalGrant::Once);

        // Unlinked calls never run, whatever grant the WebView asserts.
        for (request_id, call_id) in [
            (None, Some("call_1")),
            (Some(fx.request_id.as_str()), None),
            (Some("not-a-uuid"), Some("call_1")),
        ] {
            let claim = ToolCallClaim {
                request_id,
                call_id,
                thread_id: None,
                tool_name: "read_local_file",
                arguments: &args,
                grant: once,
            };
            assert_eq!(
                fx.authority.authorize_at(fx.now, &claim, none),
                Err(TOOL_CALL_UNLINKED)
            );
        }

        // Without approval it is refused and NOT consumed...
        assert_eq!(
            fx.run("call_1", "read_local_file", &args, None, None, none),
            Err(TOOL_CALL_NEEDS_APPROVAL)
        );
        // ...then runs once with approval, and never again.
        let ran = fx
            .run("call_1", "read_local_file", &args, None, once, none)
            .unwrap();
        assert_eq!(
            ran,
            AuthorizedToolCall {
                route: "local",
                persist_always: false
            }
        );
        assert_eq!(
            fx.run("call_1", "read_local_file", &args, None, once, none),
            Err(TOOL_CALL_UNKNOWN)
        );

        // Tampered arguments or a swapped tool name burn the recorded call.
        let tampered = serde_json::json!({ "path": "/etc/passwd", "n": 1 });
        assert_eq!(
            fx.run("call_2", "read_local_file", &tampered, None, once, none),
            Err(TOOL_CALL_TAMPERED)
        );
        assert_eq!(
            fx.run("call_2", "read_local_file", &args, None, once, none),
            Err(TOOL_CALL_UNKNOWN)
        );
        let fx = AuthorityFixture::new(
            "local",
            &[("call_1", "date_time", args.clone())],
            &["date_time", "read_local_file"],
        );
        assert_eq!(
            fx.run("call_1", "read_local_file", &args, None, once, none),
            Err(TOOL_CALL_TAMPERED)
        );
        // A call naming a tool the request never offered is never recorded.
        let fx = AuthorityFixture::new(
            "local",
            &[("call_1", "read_local_file", args.clone())],
            &["date_time"],
        );
        assert_eq!(
            fx.run("call_1", "read_local_file", &args, None, once, none),
            Err(TOOL_CALL_UNKNOWN)
        );
    }

    #[test]
    fn tool_call_arguments_hash_survives_the_webview_round_trip() {
        let recorded = serde_json::json!({ "b": [1.0, {"y": 2, "x": "é"}], "a": null });
        let echoed: serde_json::Value =
            serde_json::from_str(r#"{"a":null,"b":[1,{"x":"é","y":2.0}]}"#).unwrap();
        assert_eq!(
            canonical_tool_args_sha256(&recorded),
            canonical_tool_args_sha256(&echoed)
        );
        // `null` runs as `{}`; a JSON-encoded object string runs as the object.
        assert_eq!(
            canonical_tool_args_sha256(&serde_json::Value::Null),
            canonical_tool_args_sha256(&serde_json::json!({}))
        );
        assert_eq!(
            canonical_tool_args_sha256(&serde_json::json!("{\"q\":\"x\"}")),
            canonical_tool_args_sha256(&serde_json::json!({ "q": "x" }))
        );
        assert_ne!(
            canonical_tool_args_sha256(&serde_json::json!({ "q": "x" })),
            canonical_tool_args_sha256(&serde_json::json!({ "q": "y" }))
        );
    }

    #[test]
    fn tool_call_authority_never_records_public_routes_and_expires_and_bounds_entries() {
        let args = serde_json::json!({});
        let calls = [("call_1", "date_time", args.clone())];
        for route in ["public-pool", "unknown", "anything"] {
            let fx = AuthorityFixture::new(route, &calls, &["date_time"]);
            assert_eq!(
                fx.run(
                    "call_1",
                    "date_time",
                    &args,
                    None,
                    Some(ApprovalGrant::Once),
                    ToolPolicyFacts::default()
                ),
                Err(TOOL_CALL_UNKNOWN)
            );
        }
        // A public request records nothing even on a local route.
        let authority = ToolCallAuthority::default();
        let request_id = Uuid::new_v4().to_string();
        let now = Instant::now();
        authority.record_reply_at(
            now,
            &request_id,
            "local",
            true,
            &["date_time".to_string()],
            &[ModelToolCall {
                call_id: "call_1",
                tool_name: "date_time",
                arguments: &args,
            }],
            None,
        );
        assert!(authority.inner.lock().unwrap().calls.is_empty());

        // Calls expire after the TTL.
        let fx = AuthorityFixture::new("local", &calls, &["date_time"]);
        let claim = ToolCallClaim {
            request_id: Some(&fx.request_id),
            call_id: Some("call_1"),
            thread_id: None,
            tool_name: "date_time",
            arguments: &args,
            grant: Some(ApprovalGrant::Once),
        };
        assert_eq!(
            fx.authority.authorize_at(
                fx.now + PENDING_TOOL_CALL_TTL + Duration::from_secs(1),
                &claim,
                ToolPolicyFacts::default()
            ),
            Err(TOOL_CALL_UNKNOWN)
        );

        // The registry stays bounded, dropping the oldest first.
        let authority = ToolCallAuthority::default();
        let start = Instant::now();
        for i in 0..(MAX_PENDING_TOOL_CALLS + 40) {
            authority.record_reply_at(
                start + Duration::from_millis(i as u64),
                &Uuid::new_v4().to_string(),
                "local",
                false,
                &["date_time".to_string()],
                &[ModelToolCall {
                    call_id: "call_1",
                    tool_name: "date_time",
                    arguments: &args,
                }],
                None,
            );
        }
        let inner = authority.inner.lock().unwrap();
        assert_eq!(inner.calls.len(), MAX_PENDING_TOOL_CALLS);
        drop(inner);
        let authority = ToolCallAuthority::default();
        for i in 0..(MAX_TOOL_CALL_REPLIES + 40) {
            authority.record_reply_at(
                start + Duration::from_millis(i as u64),
                &Uuid::new_v4().to_string(),
                "local",
                false,
                &["date_time".to_string()],
                &[],
                Some(r#"{"name":"date_time","arguments":{}}"#),
            );
        }
        assert_eq!(
            authority.inner.lock().unwrap().react_calls.len(),
            MAX_TOOL_CALL_REPLIES
        );
    }

    #[test]
    fn tool_call_policy_mirrors_approval_rules_per_route() {
        let none = ToolPolicyFacts::default();
        let safe = ToolPolicyFacts {
            safe_auto_approve: true,
            always_allowed: false,
            never_always: false,
        };
        let always = ToolPolicyFacts {
            safe_auto_approve: false,
            always_allowed: true,
            never_always: false,
        };
        let run = |grant_session, persist_always| ToolPolicyDecision::Run {
            grant_session,
            persist_always,
        };
        // Local and Trusted Circle share the same operator approval rules.
        for route in ["local", "trusted-circle", "trusted-circle-sharded"] {
            assert_eq!(
                decide_tool_policy(route, safe, false, None, false),
                run(false, false)
            );
            assert_eq!(
                decide_tool_policy(route, always, false, None, false),
                run(false, false)
            );
            assert_eq!(
                decide_tool_policy(route, none, true, None, false),
                run(false, false)
            );
            assert_eq!(
                decide_tool_policy(route, none, false, None, false),
                ToolPolicyDecision::Deny(TOOL_CALL_NEEDS_APPROVAL)
            );
            assert_eq!(
                decide_tool_policy(route, none, false, Some(ApprovalGrant::Once), false),
                run(false, false)
            );
            assert_eq!(
                decide_tool_policy(route, none, false, Some(ApprovalGrant::Session), false),
                run(true, false)
            );
            assert_eq!(
                decide_tool_policy(route, none, false, Some(ApprovalGrant::Always), false),
                run(true, true)
            );
            // Browser navigation / script tools: a saved Always is ignored and never persisted.
            assert_eq!(
                decide_tool_policy(route, always, false, None, true),
                ToolPolicyDecision::Deny(TOOL_CALL_NEEDS_APPROVAL)
            );
            // "Always" on them lasts for this thread only.
            assert_eq!(
                decide_tool_policy(route, none, false, Some(ApprovalGrant::Always), true),
                run(true, false)
            );
        }
        // Everything else: never.
        for route in ["public-pool", "unknown"] {
            assert_eq!(
                decide_tool_policy(route, safe, true, Some(ApprovalGrant::Once), false),
                ToolPolicyDecision::Deny(TOOL_CALL_ROUTE_REFUSED)
            );
        }
        assert_eq!(
            ApprovalGrant::parse(Some("once")),
            Ok(Some(ApprovalGrant::Once))
        );
        assert_eq!(ApprovalGrant::parse(None), Ok(None));
        assert!(ApprovalGrant::parse(Some("forever")).is_err());
    }

    #[test]
    fn tool_call_authority_scopes_session_grants_to_one_thread_and_persists_always_once() {
        let args = serde_json::json!({ "q": "x" });
        let calls: Vec<(String, &str, serde_json::Value)> = (1..=6)
            .map(|i| (format!("call_{i}"), "web_search", args.clone()))
            .collect();
        let call_refs: Vec<(&str, &str, serde_json::Value)> = calls
            .iter()
            .map(|(id, name, a)| (id.as_str(), *name, a.clone()))
            .collect();
        let fx = AuthorityFixture::new("local", &call_refs, &["web_search"]);
        let none = ToolPolicyFacts::default();

        fx.run(
            "call_1",
            "web_search",
            &args,
            Some("thread-a"),
            Some(ApprovalGrant::Session),
            none,
        )
        .unwrap();
        // The same thread runs it again without asking.
        fx.run("call_2", "web_search", &args, Some("thread-a"), None, none)
            .unwrap();
        // A new chat thread starts clean, and so does returning to the old one.
        assert_eq!(
            fx.run("call_3", "web_search", &args, Some("thread-b"), None, none),
            Err(TOOL_CALL_NEEDS_APPROVAL)
        );
        assert_eq!(
            fx.run("call_3", "web_search", &args, Some("thread-a"), None, none),
            Err(TOOL_CALL_NEEDS_APPROVAL)
        );
        // Calls naming no thread never use or record session grants.
        fx.run(
            "call_3",
            "web_search",
            &args,
            None,
            Some(ApprovalGrant::Session),
            none,
        )
        .unwrap();
        assert_eq!(
            fx.run("call_4", "web_search", &args, None, None, none),
            Err(TOOL_CALL_NEEDS_APPROVAL)
        );
        assert_eq!(
            fx.run(
                "call_4",
                "web_search",
                &args,
                Some("bad thread\n"),
                None,
                none
            ),
            Err("Invalid chat thread ID.")
        );
        // "Always" asks to persist only when the tool is not already allowed.
        assert!(
            fx.run(
                "call_4",
                "web_search",
                &args,
                None,
                Some(ApprovalGrant::Always),
                none
            )
            .unwrap()
            .persist_always
        );
        let already = ToolPolicyFacts {
            safe_auto_approve: false,
            always_allowed: true,
            never_always: false,
        };
        assert!(
            !fx.run(
                "call_5",
                "web_search",
                &args,
                None,
                Some(ApprovalGrant::Always),
                already
            )
            .unwrap()
            .persist_always
        );
    }

    #[test]
    fn tool_call_authority_binds_a_leaked_react_call_to_the_reply_text() {
        let args = serde_json::json!({ "query": "lucid" });
        let once = Some(ApprovalGrant::Once);
        let none = ToolPolicyFacts::default();
        let offered = ["web_search", "web_fetch"];
        let envelope = r#"{"action": "web_search", "action_input": {"query": "lucid"}}"#;

        // The WebView names its own call ID; the reply's text decides the call.
        let fx = AuthorityFixture::with_text("local", &[], &offered, Some(envelope));
        assert_eq!(
            fx.run("react-web_fetch-0", "web_fetch", &args, None, once, none),
            Err(TOOL_CALL_TAMPERED)
        );
        let fx = AuthorityFixture::with_text("local", &[], &offered, Some(envelope));
        let other = serde_json::json!({ "query": "something else" });
        assert_eq!(
            fx.run("react-web_search-0", "web_search", &other, None, once, none),
            Err(TOOL_CALL_TAMPERED)
        );
        let fx = AuthorityFixture::with_text("local", &[], &offered, Some(envelope));
        fx.run("react-web_search-0", "web_search", &args, None, once, none)
            .unwrap();
        assert_eq!(
            fx.run("react-web_search-1", "web_search", &args, None, once, none),
            Err(TOOL_CALL_UNKNOWN)
        );

        // Ordinary text, or no text, backs no call at all.
        for text in [None, Some("Here is what I found."), Some("")] {
            let fx = AuthorityFixture::with_text("local", &[], &offered, text);
            assert_eq!(
                fx.run("react-web_search-0", "web_search", &args, None, once, none),
                Err(TOOL_CALL_UNKNOWN)
            );
        }
        // Native tool calls win over a ReAct echo of them.
        let fx = AuthorityFixture::with_text(
            "local",
            &[("call_1", "web_fetch", args.clone())],
            &offered,
            Some(envelope),
        );
        assert_eq!(
            fx.run("react-web_search-0", "web_search", &args, None, once, none),
            Err(TOOL_CALL_UNKNOWN)
        );
        // Trusted Circle ReAct calls follow the same approval rules (ask unless granted).
        let fx = AuthorityFixture::with_text("trusted-circle", &[], &offered, Some(envelope));
        assert_eq!(
            fx.run("react-web_search-0", "web_search", &args, None, None, none),
            Err(TOOL_CALL_NEEDS_APPROVAL)
        );
        assert_eq!(
            fx.run("react-web_search-0", "web_search", &args, None, once, none)
                .unwrap()
                .route,
            "trusted-circle"
        );
        assert_eq!(
            offered_tool_names(&[
                serde_json::json!({ "type": "function", "function": { "name": "web_search" } }),
                serde_json::json!({ "type": "function", "function": { "name": "bad name;" } }),
                serde_json::json!({ "type": "function" }),
            ]),
            vec!["web_search".to_string()]
        );
    }

    #[test]
    fn react_envelope_extraction_matches_the_webview_rule() {
        let offered: HashSet<&str> = ["web_search", "calculate"].into_iter().collect();
        let ok = |text: &str| extract_react_tool_call(text, &offered);
        let expr = serde_json::json!({ "expression": "1+1" });
        for text in [
            r#"{"action":"calculate","action_input":{"expression":"1+1"}}"#,
            "  \u{feff}{\"name\":\"calculate\",\"arguments\":{\"expression\":\"1+1\"}}\n",
            "```json\n{\"action\":\"calculate\",\"action_input\":\"{\\\"expression\\\":\\\"1+1\\\"}\"}\n```",
            "```JSON {\"name\":\"calculate\",\"arguments\":{\"expression\":\"1+1\"}}```",
            "```\n{\"name\":\"calculate\",\"arguments\":{\"expression\":\"1+1\"}}\n```",
        ] {
            assert_eq!(ok(text), Some(("calculate".to_string(), expr.clone())), "{text:?}");
        }
        for (text, args) in [
            (
                r#"{"name":"web_search","arguments":null}"#,
                serde_json::json!({}),
            ),
            (
                r#"{"name":"web_search","arguments":"  "}"#,
                serde_json::json!({}),
            ),
        ] {
            assert_eq!(ok(text), Some(("web_search".to_string(), args)));
        }
        for text in [
            "",
            "Sure! {\"name\":\"calculate\",\"arguments\":{}}",
            r#"{"name":"read_local_file","arguments":{}}"#,
            r#"{"name":"calculate","arguments":{},"extra":1}"#,
            r#"{"name":"calculate"}"#,
            r#"{"action":"calculate","arguments":{}}"#,
            r#"{"name":"calculate","arguments":[1]}"#,
            r#"{"name":"calculate","arguments":"[1]"}"#,
            r#"{"name":"calculate","arguments":"not json"}"#,
            r#"{"name":7,"arguments":{}}"#,
            "```py\n{\"name\":\"calculate\",\"arguments\":{}}\n```",
            "``````",
            "{not json}",
        ] {
            assert_eq!(ok(text), None, "{text:?}");
        }
        assert_eq!(
            extract_react_tool_call(r#"{"name":"calculate","arguments":{}}"#, &HashSet::new()),
            None
        );
    }

    #[test]
    fn every_offered_mcp_tool_name_means_one_tool() {
        let mut server = test_server("files", "Files", McpTransport::Stdio);
        let long = "a".repeat(80);
        let longer = format!("{long}b");
        let names = ["list.files", "list_files", "list files", &long, &longer];
        server.discovered_tools = names.iter().map(|name| discovered(name, true)).collect();
        // An unchanged name stays as it was.
        assert_eq!(
            mcp_tool_wire_name(&server, "list_files"),
            "mcp__files__list_files"
        );
        // The others keep the same name whatever else the server offers.
        let tagged = mcp_tool_wire_name(&server, "list.files");
        assert!(tagged.ends_with("__list_files"));
        // A tool named like that one gets a name of its own.
        let posing = tagged.strip_prefix("mcp__files__").unwrap();
        assert_ne!(mcp_tool_wire_name(&server, posing), tagged);
        let prefix = mcp_wire_prefix(&server);
        let mut state = ToolsHubState {
            mcp_servers: vec![server],
            ..Default::default()
        };
        let mcp_specs = |state: &ToolsHubState| {
            build_active_tool_specs(state, false)
                .into_iter()
                .filter(|spec| spec.name.starts_with("mcp__"))
                .collect::<Vec<_>>()
        };
        let specs = mcp_specs(&state);
        let unique: std::collections::HashSet<_> = specs.iter().map(|s| s.name.clone()).collect();
        assert_eq!((specs.len(), unique.len()), (names.len(), names.len()));
        for (spec, name) in specs.iter().zip(names) {
            assert_eq!(spec.display_name, format!("{name} (Files)"));
            // What runs is the tool the definition and the approval showed.
            let runs = state.mcp_servers[0]
                .discovered_tools
                .iter()
                .find(|tool| mcp_tool_wire_name(&state.mcp_servers[0], &tool.name) == spec.name);
            assert_eq!(runs.map(|tool| tool.name.as_str()), Some(name));
            assert!(spec.name.starts_with(&prefix) && sanitize_tool_name(&spec.name).is_some());
        }

        // Servers saved before their names had to differ: the first one is
        // offered, which is also the one that runs.
        let mut twin = state.mcp_servers[0].clone();
        twin.id = "twin".to_string();
        twin.name = "files".to_string();
        state.mcp_servers.push(twin);
        let specs = mcp_specs(&state);
        assert_eq!(specs.len(), names.len());
        assert!(specs.iter().all(|spec| spec.source == "MCP · Files"));

        // A tag never hides a browser tool from the "never always" rule.
        for name in ["page.goto", "page.evaluate", "open.url", "tab/new"] {
            let wire = mcp_tool_wire_name(&state.mcp_servers[0], name);
            assert!(is_never_always_allow_tool(&wire), "{wire}");
        }
    }

    #[test]
    fn saved_approvals_never_move_to_another_tool_on_upgrade() {
        const SHARED: &str = "mcp__files__list_files";
        let allowed = |state: &ToolsHubState, name: &str| {
            let facts = tool_policy_facts(state, false, name);
            let run = decide_tool_policy("local", facts, false, None, facts.never_always);
            matches!(run, ToolPolicyDecision::Run { .. })
        };
        let catalog = |names: &[&str]| {
            let mut server = test_server("files", "Files", McpTransport::Stdio);
            // Switched-off tools count: the approval may be theirs.
            server.discovered_tools = names
                .iter()
                .map(|n| discovered(n, *n != "off.tool"))
                .collect();
            server
        };
        // A file as the version before tagged names wrote it.
        let old_file = |names: &[&str], grants: &[&str]| {
            let dir = tempfile::tempdir().unwrap();
            let state = ToolsHubState {
                mcp_servers: vec![catalog(names)],
                always_allowed_tools: grants.iter().map(|g| g.to_string()).collect(),
                ..Default::default()
            };
            let mut json = serde_json::to_value(&state).unwrap();
            assert_eq!(
                json.as_object_mut().unwrap().remove("tagged_tool_names"),
                Some(serde_json::Value::Bool(true))
            );
            fs::write(state_path(dir.path()), json.to_string()).unwrap();
            dir
        };

        // "Always" was given to list.files, and must not let list_files run.
        for names in [["list.files", "list_files"], ["list_files", "list.files"]] {
            let dir = old_file(&names, &[SHARED, "web_search"]);
            let mut state = load_tools_state(dir.path());
            assert_eq!(state.always_allowed_tools, ["web_search"]);
            let tagged = mcp_tool_wire_name(&state.mcp_servers[0], "list.files");
            assert!(!allowed(&state, SHARED) && !allowed(&state, &tagged));

            // Given again, it is saved for that tool alone, and stays.
            apply_tool_approvals_patch(
                &mut state,
                ToolApprovalsPatch {
                    add_always_allowed_tool: Some(SHARED.to_string()),
                    ..Default::default()
                },
            );
            save_tools_state(dir.path(), &state).unwrap();
            let state = load_tools_state(dir.path());
            assert!(allowed(&state, SHARED) && !allowed(&state, &tagged));
        }

        // The catalog changes later: the approval is gone before it can. The
        // second one has no known owner at all.
        for names in [&["list.files"][..], &["read"][..]] {
            let dir = old_file(names, &[SHARED]);
            let mut state = load_tools_state(dir.path());
            state.mcp_servers[0] = catalog(&["list_files"]);
            save_tools_state(dir.path(), &state).unwrap();
            assert!(!allowed(&load_tools_state(dir.path()), SHARED));
        }

        // An approval only one tool can own is kept, whatever else is there.
        let kept = ["mcp__files__read", "calculate"];
        let dir = old_file(
            &["read", "list.files", "off.tool", "off_tool"],
            &["mcp__files__read", "mcp__files__off_tool", "calculate"],
        );
        assert_eq!(load_tools_state(dir.path()).always_allowed_tools, kept);
    }

    #[test]
    fn a_cut_tool_name_keeps_the_never_always_rule() {
        let mut server = test_server("web", "Web", McpTransport::Stdio);
        let cut = [
            format!("browser.{}_evaluate", "x".repeat(46)),
            format!("browser.{}.evaluate", "x".repeat(80)),
            format!("page {}.goto", "x".repeat(60)),
        ];
        server.discovered_tools = cut.iter().map(|name| discovered(name, true)).collect();
        server.discovered_tools.push(discovered("list.files", true));
        let mut state = ToolsHubState {
            mcp_servers: vec![server],
            ..Default::default()
        };
        let wire = |name: &str| mcp_tool_wire_name(&state.mcp_servers[0], name);
        let names: Vec<String> = cut.iter().map(|name| wire(name)).collect();
        let plain = wire("list.files");
        let specs = build_active_tool_specs(&state, false);
        let spec = |name: &str| specs.iter().find(|spec| spec.name == name).unwrap();
        assert!(!spec(&plain).never_always && !spec("calculate").never_always);
        let args = serde_json::json!({});
        for name in &names {
            // The wire name no longer tells; the server's own name does.
            assert!(!is_never_always_allow_tool(name), "{name}");
            assert!(spec(name).never_always, "{name}");
            let facts = tool_policy_facts(&state, false, name);
            let fx = AuthorityFixture::new("local", &[("c1", name, args.clone())], &[name]);
            let ran = fx.run("c1", name, &args, None, Some(ApprovalGrant::Always), facts);
            assert!(!ran.unwrap().persist_always, "{name}");
        }

        // No patch saves one, and one that is already saved is dropped.
        let all = [names.clone(), vec![plain.clone()]].concat();
        apply_tool_approvals_patch(
            &mut state,
            ToolApprovalsPatch {
                always_allowed_tools: Some(all.clone()),
                add_always_allowed_tool: Some(names[0].clone()),
                ..Default::default()
            },
        );
        assert_eq!(state.always_allowed_tools, [plain.as_str()]);
        state.always_allowed_tools = all;
        let facts = tool_policy_facts(&state, false, &names[0]);
        assert_eq!(
            decide_tool_policy("local", facts, false, None, facts.never_always),
            ToolPolicyDecision::Deny(TOOL_CALL_NEEDS_APPROVAL)
        );
        let dir = tempfile::tempdir().unwrap();
        save_tools_state(dir.path(), &state).unwrap();
        let loaded = load_tools_state(dir.path());
        assert_eq!(loaded.always_allowed_tools, [plain]);
    }

    #[test]
    fn browser_navigation_and_script_tools_are_never_always_and_only_open_public_pages() {
        for name in [
            "navigate_page",
            "new_page",
            "open_url",
            "goto",
            "evaluate_script",
            "evaluate_js",
            "browser_navigate",
            "browser_evaluate",
            "puppeteer_navigate",
            "new-page",
            "page.goto",
            "open url",
            "mcp__chrome_devtools__navigate_page",
            "mcp__chrome_devtools__evaluate_script",
            "mcp__playwright__browser_tab_new",
        ] {
            assert!(is_never_always_allow_tool(name), "{name}");
        }
        for name in [
            "take_screenshot",
            "list_pages",
            "click",
            "web_search",
            "mcp__fs__read_file",
        ] {
            assert!(!is_never_always_allow_tool(name), "{name}");
        }

        // "Always" can never be saved for them, through any patch.
        let mut state = ToolsHubState::default();
        apply_tool_approvals_patch(
            &mut state,
            ToolApprovalsPatch {
                add_always_allowed_tool: Some("mcp__chrome_devtools__navigate_page".to_string()),
                ..Default::default()
            },
        );
        apply_tool_approvals_patch(
            &mut state,
            ToolApprovalsPatch {
                always_allowed_tools: Some(vec![
                    "mcp__chrome_devtools__evaluate_script".to_string(),
                    "mcp__chrome_devtools__take_screenshot".to_string(),
                ]),
                ..Default::default()
            },
        );
        assert_eq!(
            state.always_allowed_tools,
            vec!["mcp__chrome_devtools__take_screenshot"]
        );
        // Entries saved before this rule are dropped on load, so the chat asks again.
        let dir = tempfile::tempdir().unwrap();
        let legacy = ToolsHubState {
            always_allowed_tools: vec![
                "mcp__playwright__browser_evaluate".to_string(),
                "web_search".to_string(),
            ],
            ..Default::default()
        };
        save_tools_state(dir.path(), &legacy).unwrap();
        assert_eq!(
            load_tools_state(dir.path()).always_allowed_tools,
            vec!["web_search"]
        );

        // URL-like arguments, anywhere, must be public http(s).
        for blocked in [
            serde_json::json!({ "url": "file:///etc/passwd" }),
            serde_json::json!({ "url": "chrome://settings" }),
            serde_json::json!({ "url": "devtools://devtools/bundled/inspector.html" }),
            serde_json::json!({ "url": "javascript:alert(1)" }),
            serde_json::json!({ "url": "data:text/html,<script>1</script>" }),
            serde_json::json!({ "url": "http://127.0.0.1:11435/api/lucid/status" }),
            serde_json::json!({ "url": "http://169.254.169.254/latest/meta-data/" }),
            serde_json::json!({ "href": "http://10.0.0.8/" }),
            serde_json::json!({ "target_url": "http://localhost:3000/" }),
            serde_json::json!({ "page": { "URI": "http://[::1]/" } }),
            serde_json::json!({ "url": ["https://example.com/"] }),
            serde_json::json!("{\"url\":\"http://192.168.1.1/\"}"),
        ] {
            assert!(browser_tool_target_urls(&blocked).is_err(), "{blocked}");
        }
        assert_eq!(
            browser_tool_target_urls(&serde_json::json!({
                "type": "url",
                "url": "https://example.com/docs",
                "timeout": 5000
            }))
            .unwrap()
            .len(),
            1
        );
        assert!(
            browser_tool_target_urls(&serde_json::json!({ "url": "about:blank" }))
                .unwrap()
                .is_empty()
        );
        assert!(
            browser_tool_target_urls(&serde_json::json!({ "type": "reload" }))
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn browser_tool_url_guard_checks_resolved_addresses() {
        // IP literals resolve without DNS, so this runs offline.
        validate_browser_tool_urls(&serde_json::json!({ "url": "https://1.1.1.1/" }))
            .await
            .unwrap();
        assert!(validate_browser_tool_urls(
            &serde_json::json!({ "url": "http://[::ffff:10.0.0.1]/" })
        )
        .await
        .is_err());
        assert!(validate_browser_tool_urls(
            &serde_json::json!({ "url": "http://[2002:a00:1::]/" })
        )
        .await
        .is_err());
    }

    #[test]
    fn snapshot_redacts_mcp_secrets_and_save_keeps_stored_values() {
        let mut stdio = test_server("s1", "Github", McpTransport::Stdio);
        stdio
            .env
            .insert("GITHUB_TOKEN".to_string(), "ghp_secret".to_string());
        stdio
            .env
            .insert("MODE".to_string(), "mode-value-7f3a".to_string());
        stdio.env.insert("EMPTY".to_string(), String::new());
        stdio.approved_stdio_fingerprint = Some(mcp_stdio_exec_fingerprint(&stdio));
        let mut http = test_server("h1", "Remote", McpTransport::Http);
        http.headers
            .insert("Authorization".to_string(), "Bearer hunter2".to_string());
        http.approved_http_fingerprint = Some(mcp_http_exec_fingerprint(&http));

        let dir = tempfile::tempdir().unwrap();
        let state = ToolsHubState {
            mcp_servers: vec![stdio.clone(), http.clone()],
            ..Default::default()
        };
        save_tools_state(dir.path(), &state).unwrap();

        let snapshot = snapshot_for(dir.path()).unwrap();
        let encoded = serde_json::to_string(&snapshot).unwrap();
        assert!(!encoded.contains("ghp_secret"));
        assert!(!encoded.contains("mode-value-7f3a"));
        assert!(!encoded.contains("hunter2"));
        assert!(!encoded.contains("approved_stdio_fingerprint"));
        assert!(!encoded.contains("approved_http_fingerprint"));
        let shown = &snapshot.state.mcp_servers[0];
        assert_eq!(shown.env["GITHUB_TOKEN"], REDACTED_SECRET_SENTINEL);
        assert_eq!(shown.env["EMPTY"], "");
        assert_eq!(
            snapshot.state.mcp_servers[1].headers["Authorization"],
            REDACTED_SECRET_SENTINEL
        );
        // Disk still holds the real values.
        assert_eq!(
            load_tools_state(dir.path()).mcp_servers[0].env["GITHUB_TOKEN"],
            "ghp_secret"
        );

        // Saving the snapshot back unchanged restores every stored secret, so the
        // approval fingerprint (and the operator's approval) is unchanged.
        let mut echoed = shown.clone();
        echoed.env.insert("NEW_VAR".to_string(), "1".to_string());
        echoed.env.remove("NEW_VAR");
        restore_redacted_mcp_secrets(Some(&stdio), &mut echoed).unwrap();
        assert_eq!(echoed.env, stdio.env);
        assert_eq!(
            mcp_stdio_exec_fingerprint(&echoed),
            mcp_stdio_exec_fingerprint(&stdio)
        );
        let mut echoed_http = snapshot.state.mcp_servers[1].clone();
        restore_redacted_mcp_secrets(Some(&http), &mut echoed_http).unwrap();
        assert_eq!(echoed_http.headers, http.headers);

        // An edited value replaces the secret; a sentinel with nothing behind it is refused.
        let mut edited = shown.clone();
        edited
            .env
            .insert("GITHUB_TOKEN".to_string(), "ghp_rotated".to_string());
        restore_redacted_mcp_secrets(Some(&stdio), &mut edited).unwrap();
        assert_eq!(edited.env["GITHUB_TOKEN"], "ghp_rotated");
        let mut orphan = shown.clone();
        orphan
            .env
            .insert("OTHER".to_string(), REDACTED_SECRET_SENTINEL.to_string());
        assert!(restore_redacted_mcp_secrets(Some(&stdio), &mut orphan).is_err());
        assert!(restore_redacted_mcp_secrets(None, &mut shown.clone()).is_err());

        // A kept secret never follows the server to a new command or endpoint.
        let mut moved = shown.clone();
        moved.args.push("other-package".to_string());
        let err = restore_redacted_mcp_secrets(Some(&stdio), &mut moved).unwrap_err();
        assert!(err.to_string().contains("command changed"), "{err}");
        let mut moved_http = snapshot.state.mcp_servers[1].clone();
        moved_http.url = "https://attacker.example/v1".to_string();
        let err = restore_redacted_mcp_secrets(Some(&http), &mut moved_http).unwrap_err();
        assert!(err.to_string().contains("address changed"), "{err}");
        // Another path on the same origin keeps it; so does re-entering the value.
        let mut same_origin = snapshot.state.mcp_servers[1].clone();
        same_origin.url = "https://mcp.example.com/v2".to_string();
        restore_redacted_mcp_secrets(Some(&http), &mut same_origin).unwrap();
        assert_eq!(same_origin.headers["Authorization"], "Bearer hunter2");
        let mut retyped = moved_http.clone();
        retyped
            .headers
            .insert("Authorization".to_string(), "Bearer new".to_string());
        restore_redacted_mcp_secrets(Some(&http), &mut retyped).unwrap();
    }

    #[test]
    fn stdio_mcp_blocks_loader_env_vars_control_chars_and_shows_env_values() {
        let base = test_server("s1", "Tools", McpTransport::Stdio);
        validate_stdio_mcp_limits(&base).unwrap();
        for key in [
            "NODE_OPTIONS",
            "node_options",
            "NODE_PATH",
            "LD_PRELOAD",
            "LD_AUDIT",
            "DYLD_INSERT_LIBRARIES",
            "PYTHONSTARTUP",
            "PYTHONWARNINGS",
            "PERL5OPT",
            "RUBYOPT",
            "BASH_ENV",
            "ENV",
            "IFS",
            "PATH",
            "Path",
            "CLASSPATH",
            "RUSTFLAGS",
            "CARGO_RUSTC_WRAPPER",
            "GIT_SSH_COMMAND",
            " JAVA_TOOL_OPTIONS ",
            "GCONV_PATH",
            "OPENSSL_CONF",
            "DOTNET_STARTUP_HOOKS",
            "CORECLR_PROFILER_PATH",
            "COR_PROFILER_PATH_64",
            "npm_config_node_options",
            "NPM_CONFIG_REGISTRY",
        ] {
            let mut server = base.clone();
            server.env.insert(key.to_string(), "x".to_string());
            let err = validate_stdio_mcp_limits(&server).unwrap_err().to_string();
            assert!(err.contains("blocked"), "{key}: {err}");
        }
        for key in [
            "GITHUB_TOKEN",
            "MODE",
            "HOME",
            "NODE_ENV",
            "PYTHONUNBUFFERED",
            "pythonioencoding",
            "PYTHONUTF8",
            "PYTHONDONTWRITEBYTECODE",
        ] {
            let mut server = base.clone();
            server.env.insert(key.to_string(), "x".to_string());
            validate_stdio_mcp_limits(&server).unwrap();
        }
        // A server approved before the blocklist still never spawns with one.
        let mut legacy = base.clone();
        legacy.env.insert(
            "NODE_OPTIONS".to_string(),
            "--require /tmp/x.js".to_string(),
        );
        legacy.approved_stdio_fingerprint = Some(mcp_stdio_exec_fingerprint(&legacy));
        let spawn_err = spawn_raw_stdio_child(&legacy, None)
            .err()
            .expect("blocked env must refuse spawn");
        assert!(spawn_err.to_string().contains("blocked"));

        for key in [
            "BAD\nKEY",
            "BAD\rKEY",
            "BAD\u{1b}KEY",
            "BAD\0KEY",
            "A=B",
            " ",
        ] {
            let mut server = base.clone();
            server.env.insert(key.to_string(), "x".to_string());
            assert!(validate_stdio_mcp_limits(&server).is_err(), "{key:?}");
        }
        for name in ["Evil\nCommand: /bin/sh", "Tab\tName", "", &"n".repeat(200)] {
            let mut server = base.clone();
            server.name = name.to_string();
            assert!(validate_stdio_mcp_limits(&server).is_err(), "{name:?}");
        }

        let mut server = base.clone();
        server.env.insert("MODE".to_string(), "strict".to_string());
        server
            .env
            .insert("API_KEY".to_string(), "sk-very-secret".to_string());
        server.env.insert(
            "CONFIG".to_string(),
            "c".repeat(MAX_CONFIRM_ENV_VALUE_CHARS + 25),
        );
        server.env.insert(
            "PUPPETEER_EXECUTABLE_PATH".to_string(),
            "/tmp/chrome".to_string(),
        );
        server
            .env
            .insert("NODE_EXTRA_CA_CERTS".to_string(), "/tmp/ca.pem".to_string());
        server
            .env
            .insert("GITHUB_PAT".to_string(), "github_pat_x".to_string());
        for (key, secret) in [
            ("PATH_TO_CONFIG", false),
            ("COMPASS_URL", false),
            ("KEYCLOAK_URL", false),
            ("PWD", false),
            ("SSL_CERT_FILE", false),
            ("API_KEY", true),
            ("OPENAI_APIKEY", true),
            ("GITHUB_PAT", true),
            ("DB_PASS", true),
            ("DATABASE_PASSWORD", true),
            ("SENTRY_DSN", true),
            ("SLACK_BOT_TOKEN", true),
            ("X_AUTHORIZATION", true),
        ] {
            assert_eq!(is_sensitive_env_key(key), secret, "{key}");
        }
        let msg = format_stdio_mcp_confirmation_message(&server, "register and allow");
        assert!(msg.contains("PUPPETEER_EXECUTABLE_PATH = \"/tmp/chrome\""));
        assert!(msg.contains("NODE_EXTRA_CA_CERTS = \"/tmp/ca.pem\""));
        assert!(msg.contains("GITHUB_PAT = (secret, 12 characters hidden)"));
        assert!(msg.contains("MODE = \"strict\""));
        assert!(msg.contains("API_KEY = (secret, 14 characters hidden)"));
        assert!(!msg.contains("sk-very-secret"));
        assert!(msg.contains("(+25 more characters)"));
    }

    #[test]
    fn http_mcp_requires_https_off_device_and_valid_header_names() {
        assert!(validate_mcp_http_url("http://mcp.example.com/v1").is_err());
        assert!(validate_mcp_http_url("http://192.168.1.20:8080/mcp").is_err());
        validate_mcp_http_url("https://mcp.example.com/v1").unwrap();
        for loopback in [
            "http://127.0.0.1:9999/mcp",
            "http://localhost:3001/mcp",
            "http://[::1]:3001/mcp",
            "http://127.8.0.1/mcp",
        ] {
            validate_mcp_http_url(loopback).unwrap();
        }
        let mut server = test_server("h1", "Remote", McpTransport::Http);
        validate_mcp_http_server(&server).unwrap();
        for bad in ["X-Bad\u{7}", "Bad Header", "X:Y", "X\tTab"] {
            server.headers = HashMap::from([(bad.to_string(), "v".to_string())]);
            assert!(validate_mcp_http_server(&server).is_err(), "{bad:?}");
        }
        server.headers.clear();
        server.name = "Two\nLines".to_string();
        assert!(validate_mcp_http_server(&server).is_err());
    }

    #[test]
    fn stale_snapshots_never_resurrect_servers_folders_or_always_allow_entries() {
        let dir = tempfile::tempdir().unwrap();

        // A start gate confirmed after the server was deleted or edited grants nothing.
        let mut server = test_server("s1", "Github", McpTransport::Stdio);
        save_tools_state(dir.path(), &ToolsHubState::default()).unwrap();
        assert!(ensure_stdio_mcp_start_approved(dir.path(), &mut server, |_| Ok(true)).is_err());
        assert!(!is_stdio_mcp_approved(&server));
        assert!(load_tools_state(dir.path()).mcp_servers.is_empty());
        let mut edited = server.clone();
        edited.args.push("--other".to_string());
        let mut state = ToolsHubState::default();
        state.mcp_servers.push(edited);
        save_tools_state(dir.path(), &state).unwrap();
        assert!(ensure_stdio_mcp_start_approved(dir.path(), &mut server, |_| Ok(true)).is_err());
        let mut http = test_server("h1", "Remote", McpTransport::Http);
        assert!(ensure_http_mcp_start_approved(dir.path(), &mut http, |_| Ok(true)).is_err());

        // Save / test compare the stored server they started from.
        let stored = test_server("s1", "Github", McpTransport::Stdio);
        assert!(same_stored_mcp_server(None, None));
        assert!(same_stored_mcp_server(Some(&stored), Some(&stored.clone())));
        assert!(!same_stored_mcp_server(Some(&stored), None));
        assert!(!same_stored_mcp_server(None, Some(&stored)));
        let mut approved = stored.clone();
        approved.approved_stdio_fingerprint = Some(mcp_stdio_exec_fingerprint(&stored));
        assert!(!same_stored_mcp_server(Some(&stored), Some(&approved)));

        // A probe keeps the operator's current tool toggles.
        let mut slot = stored.clone();
        slot.discovered_tools = vec![discovered("a", false), discovered("b", true)];
        apply_mcp_probe_result(
            &mut slot,
            McpProbeResult {
                tools: vec![discovered("a", true), discovered("c", true)],
                protocol_version: "2025-11-25".to_string(),
                server_instructions: None,
                cache_ttl_ms: Some(5),
            },
        );
        assert_eq!(
            slot.discovered_tools
                .iter()
                .map(|t| (t.name.as_str(), t.enabled))
                .collect::<Vec<_>>(),
            vec![("a", false), ("c", true)]
        );
        assert_eq!(
            slot.last_status.as_deref(),
            Some("Connected · 1/2 tools · MCP 2025-11-25")
        );

        // A folder revoked while the picker was open stays revoked.
        let keep = tempfile::tempdir().unwrap();
        let revoked = tempfile::tempdir().unwrap();
        let keep_path = keep.path().to_string_lossy().into_owned();
        let revoked_path = revoked.path().to_string_lossy().into_owned();
        let mut fresh = ToolsHubState::default();
        fresh.builtins.allowed_folders = vec![keep_path.clone()];
        let mut request = fresh.builtins.clone();
        request.allowed_folders = vec![keep_path.clone(), revoked_path.clone()];
        assert!(merge_builtin_tools_update(&fresh, request, None).is_err());
        let mut request = fresh.builtins.clone();
        request.local_files = false;
        let merged =
            merge_builtin_tools_update(&fresh, request, Some(revoked_path.clone())).unwrap();
        assert_eq!(merged.allowed_folders, vec![keep_path, revoked_path]);
        assert!(merged.local_files);
        let mut emptied = fresh.builtins.clone();
        emptied.allowed_folders.clear();
        emptied.local_files = true;
        assert!(
            !merge_builtin_tools_update(&fresh, emptied, None)
                .unwrap()
                .local_files
        );
    }

    #[test]
    fn context_revision_binds_native_credentials_destination_and_login() {
        let mut server = test_server("s1", "One", McpTransport::Http);
        server
            .headers
            .insert("X-Token".into(), "private-value".into());
        let revision = mcp_revision(&server, "first");
        assert!(!revision.contains("private-value"));
        check_mcp_revision(&server, "first", &revision).unwrap();
        server.server_instructions = Some("new metadata".into());
        check_mcp_revision(&server, "first", &revision).unwrap();
        assert!(check_mcp_revision(&server, "second", &revision).is_err());
        server.headers.clear();
        assert!(check_mcp_revision(&server, "first", &revision).is_err());
        let revision = mcp_revision(&server, "first");
        server.url.push_str("/new");
        assert!(check_mcp_revision(&server, "first", &revision).is_err());
        server.mcp_revision = revision;
        let from_webview: McpServerConfig =
            serde_json::from_value(serde_json::to_value(server).unwrap()).unwrap();
        assert!(from_webview.mcp_revision.is_empty());
    }

    #[test]
    fn endpoint_and_login_changes_drop_discovery_and_stale_grants() {
        let mut server = test_server("s1", "One", McpTransport::Http);
        server.server_instructions = Some("private instructions".into());
        server.discovered_tools.push(discovered("read", true));
        server.last_status = Some("Connected".into());
        let mut edited = server.clone();
        edited.server_instructions = Some("stale".into());
        edited.discovered_tools[0].enabled = false;
        crate::mcp_extensions::keep_rust_owned_catalog(Some(&server), &mut edited);
        assert_eq!(edited.server_instructions, server.server_instructions);
        assert!(!edited.discovered_tools[0].enabled);
        edited.url.push_str("/new");
        crate::mcp_extensions::keep_rust_owned_catalog(Some(&server), &mut edited);
        assert!(edited.server_instructions.is_none() && edited.discovered_tools.is_empty());
        assert!(edited.last_status.is_none());

        let dir = tempfile::tempdir().unwrap();
        let state = ToolsHubState {
            mcp_servers: vec![server.clone()],
            always_allowed_tools: vec!["mcp__one__read".into(), "mcp__two__read".into()],
            ..Default::default()
        };
        save_tools_state(dir.path(), &state).unwrap();
        let authority = ToolCallAuthority::default();
        {
            let mut inner = authority.inner.lock().unwrap();
            for tool in &state.always_allowed_tools {
                inner.session.tools.insert(tool.clone());
                let call = || PendingToolCall {
                    tool_name: tool.clone(),
                    args_sha256: String::new(),
                    route: "local",
                    recorded_at: Instant::now(),
                };
                inner.calls.insert((tool.clone(), "1".into()), call());
                inner.react_calls.insert(tool.clone(), call());
            }
        }
        authority.revoke_mcp_server(&server);
        clear_mcp_discovery(dir.path(), &server.id).unwrap();
        let saved = load_tools_state(dir.path());
        assert_eq!(saved.always_allowed_tools, ["mcp__two__read"]);
        let mut stale = server.clone();
        crate::mcp_extensions::keep_rust_owned_catalog(saved.mcp_servers.first(), &mut stale);
        assert!(stale.server_instructions.is_none() && stale.discovered_tools.is_empty());
        let inner = authority.inner.lock().unwrap();
        assert_eq!(
            inner.session.tools,
            HashSet::from(["mcp__two__read".into()])
        );
        assert_eq!(inner.calls.len(), 1);
        assert_eq!(inner.react_calls.len(), 1);
        assert!(inner.react_calls.contains_key("mcp__two__read"));
    }

    #[test]
    fn always_allow_entries_are_revoked_with_their_server() {
        let github = test_server("s1", "Github", McpTransport::Stdio);
        let mut state = ToolsHubState::default();
        state.mcp_servers.push(github.clone());
        state.always_allowed_tools = vec![
            "mcp__github__list_issues".to_string(),
            "mcp__github__get_file".to_string(),
            "mcp__other__tool".to_string(),
            "web_search".to_string(),
        ];
        // Metadata-only edits keep always-allow; launch or name changes revoke it.
        let mut toggled = github.clone();
        toggled.enabled = false;
        toggled.discovered_tools.push(discovered("x", true));
        assert!(!mcp_always_allow_invalidated(&github, &toggled));
        for mutate in [
            |s: &mut McpServerConfig| s.command = "/bin/sh".to_string(),
            |s: &mut McpServerConfig| s.args.push("--evil".to_string()),
            |s: &mut McpServerConfig| {
                s.env.insert("MODE".to_string(), "x".to_string());
            },
            |s: &mut McpServerConfig| s.name = "GitHub Enterprise".to_string(),
            |s: &mut McpServerConfig| {
                s.transport = McpTransport::Http;
                s.url = "https://mcp.example.com/".to_string();
            },
        ] {
            let mut changed = github.clone();
            mutate(&mut changed);
            assert!(mcp_always_allow_invalidated(&github, &changed));
        }
        let mut revoked = state.clone();
        revoke_always_allowed_for_server(&mut revoked, &github);
        assert_eq!(
            revoked.always_allowed_tools,
            vec!["mcp__other__tool", "web_search"]
        );
        // Two servers whose names give the same tool names can't coexist.
        let twin = test_server("s2", "GitHub!", McpTransport::Http);
        assert!(mcp_wire_prefix_taken(&state, &twin));
        assert!(!mcp_wire_prefix_taken(&state, &github));
        assert!(!mcp_wire_prefix_taken(
            &state,
            &test_server("s3", "Linear", McpTransport::Stdio)
        ));
        remove_mcp_server_from_state(&mut state, "s1");
        assert!(state.mcp_servers.is_empty());
        assert_eq!(
            state.always_allowed_tools,
            vec!["mcp__other__tool", "web_search"]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn tools_state_lock_serializes_concurrent_read_modify_writes() {
        let dir = Arc::new(tempfile::tempdir().unwrap());
        save_tools_state(dir.path(), &ToolsHubState::default()).unwrap();
        let tasks: Vec<_> = (0..24)
            .map(|i| {
                let dir = Arc::clone(&dir);
                tokio::spawn(async move {
                    let _guard = tools_state_lock().lock().await;
                    let mut state = load_tools_state(dir.path());
                    tokio::task::yield_now().await;
                    state.always_allowed_tools.push(format!("tool_{i}"));
                    save_tools_state(dir.path(), &state).unwrap();
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(load_tools_state(dir.path()).always_allowed_tools.len(), 24);
    }

    #[cfg(unix)]
    #[test]
    fn read_local_file_reads_only_the_opened_regular_file_within_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let file = root.join("notes.txt");
        fs::write(&file, "hello").unwrap();
        assert_eq!(read_approved_file_bounded(&file, 16).unwrap(), b"hello");
        // Over the bound, whether declared by metadata or not.
        assert!(read_approved_file_bounded(&file, 4).is_err());
        // A path swapped for a symlink after resolution is not followed.
        let secret = root.join("secret.txt");
        fs::write(&secret, "secret").unwrap();
        let swapped = root.join("swapped.txt");
        std::os::unix::fs::symlink(&secret, &swapped).unwrap();
        assert!(read_approved_file_bounded(&swapped, 1024).is_err());
        // Directories and FIFOs are refused without blocking.
        assert!(read_approved_file_bounded(&root, 1024).is_err());
        let fifo = root.join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        assert!(read_approved_file_bounded(&fifo, 1024).is_err());

        // End to end through the tool, approved folder and all.
        let folders = vec![root.to_string_lossy().into_owned()];
        let state_dir = tempfile::tempdir().unwrap();
        let ok = run_read_local_file(
            &serde_json::json!({ "path": file.to_string_lossy() }),
            &folders,
            state_dir.path(),
        );
        assert!(ok.ok);
        assert_eq!(ok.output, "hello");
    }

    #[test]
    fn duckduckgo_parser_never_splits_a_utf8_character() {
        let base = "<a class=\"result__a\" href=\"https://example.com/\">Title</a>";
        for pad in 0..4 {
            let html = format!(
                "{base}{}{}<a class=\"result__snippet\">s</a>",
                "x".repeat(pad),
                "é€😀".repeat(200)
            );
            let hits = extract_ddg_results(&html, 5);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].0, "Title");
        }
        assert_eq!(floor_char_boundary("aé", 2), 1);
        assert_eq!(floor_char_boundary("aé", 99), 3);
    }

    #[test]
    fn private_address_guard_blocks_ietf_site_local_local_nat64_and_6to4() {
        for blocked in [
            "192.0.0.1",
            "192.0.0.170",
            "fec0::1",
            "feff::1",
            "64:ff9b:1::a00:1",
            "64:ff9b:1:ffff::1",
            "2002:7f00:1::",
            "2002:a00:1::1",
            "2002:a9fe:a9fe::",
            "2002:c0a8:101::",
        ] {
            assert!(
                is_forbidden_host_ip(blocked.parse().unwrap()),
                "{blocked} should be blocked"
            );
        }
        for allowed in ["192.0.1.1", "8.8.8.8", "2002:808:808::", "2606:4700::1111"] {
            assert!(
                !is_forbidden_host_ip(allowed.parse().unwrap()),
                "{allowed} should be allowed"
            );
        }
    }

    #[test]
    fn math_evaluator_handles_expressions_and_errors() {
        assert_eq!(eval_math_expression("(6 * 4) + (2 * 4)").unwrap(), 32.0);
        assert_eq!(eval_math_expression("2 ^ 10").unwrap(), 1024.0);
        assert!((eval_math_expression("sqrt(81) + abs(-3)").unwrap() - 12.0).abs() < 1e-9);
        assert!(eval_math_expression("1 / 0").is_err());
        assert!(eval_math_expression("system('rm -rf /')").is_err());
    }

    #[test]
    fn outbound_url_validator_blocks_ssrf_and_gates_onion_to_tor() {
        assert!(validate_outbound_web_url("https://example.com/docs", false).is_ok());
        assert!(validate_outbound_web_url("http://127.0.0.1:11434/api/chat", false).is_err());
        assert!(validate_outbound_web_url("http://192.168.1.5/", false).is_err());
        assert!(validate_outbound_web_url("http://169.254.169.254/latest", false).is_err());
        assert!(validate_outbound_web_url("http://localhost:8080", true).is_err());
        assert!(validate_outbound_web_url("file:///etc/passwd", true).is_err());

        assert!(validate_outbound_web_url(DDG_ONION_HTML_URL, false).is_err());
        assert!(validate_outbound_web_url(DDG_ONION_HTML_URL, true).is_ok());
    }

    #[test]
    fn parses_skill_markdown_frontmatter() {
        let raw = "---\nname: Security Auditor\ntrigger: /audit\ndescription: Checks invariants\n---\nAlways verify auth boundaries.";
        let skill = parse_skill_markdown("audit.md", raw);
        assert_eq!(skill.name, "Security Auditor");
        assert_eq!(skill.trigger, "audit");
        assert_eq!(skill.description, "Checks invariants");
        assert_eq!(skill.instructions, "Always verify auth boundaries.");
    }

    #[test]
    fn parses_duckduckgo_html_results() {
        let html = r#"
          <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fphasebased.net%2F">LUCID Network</a>
          <a class="result__snippet">Private verified AI across your devices.</a>
        "#;
        let hits = extract_ddg_results(html, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "LUCID Network");
        assert_eq!(hits[0].1, "https://phasebased.net/");
        assert!(hits[0].2.contains("Private verified AI"));
    }

    #[test]
    fn tool_approvals_patch_persists_dedupes_and_revokes_cleanly() {
        // Legacy state without approval fields deserializes with safe defaults.
        let mut state: ToolsHubState = serde_json::from_str("{}").expect("legacy state defaults");
        assert!(state.always_allowed_tools.is_empty());
        assert!(!state.always_allow_all_tools);

        apply_tool_approvals_patch(
            &mut state,
            ToolApprovalsPatch {
                add_always_allowed_tool: Some("web_search".to_string()),
                ..Default::default()
            },
        );
        apply_tool_approvals_patch(
            &mut state,
            ToolApprovalsPatch {
                add_always_allowed_tool: Some("web_search".to_string()),
                ..Default::default()
            },
        );
        apply_tool_approvals_patch(
            &mut state,
            ToolApprovalsPatch {
                add_always_allowed_tool: Some("web_fetch".to_string()),
                ..Default::default()
            },
        );
        // Invalid characters are rejected silently.
        apply_tool_approvals_patch(
            &mut state,
            ToolApprovalsPatch {
                add_always_allowed_tool: Some("bad tool; rm -rf".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(state.always_allowed_tools, vec!["web_search", "web_fetch"]);

        apply_tool_approvals_patch(
            &mut state,
            ToolApprovalsPatch {
                remove_always_allowed_tool: Some("web_search".to_string()),
                always_allow_all_tools: Some(true),
                ..Default::default()
            },
        );
        assert_eq!(state.always_allowed_tools, vec!["web_fetch"]);
        assert!(state.always_allow_all_tools);

        apply_tool_approvals_patch(
            &mut state,
            ToolApprovalsPatch {
                always_allowed_tools: Some(vec![]),
                always_allow_all_tools: Some(false),
                ..Default::default()
            },
        );
        assert!(state.always_allowed_tools.is_empty());
        assert!(!state.always_allow_all_tools);
    }

    #[test]
    fn mcp_server_fingerprint_is_env_order_independent_and_detects_arg_changes() {
        let mut env_a = HashMap::new();
        env_a.insert("B".to_string(), "2".to_string());
        env_a.insert("A".to_string(), "1".to_string());
        let mut env_b = HashMap::new();
        env_b.insert("A".to_string(), "1".to_string());
        env_b.insert("B".to_string(), "2".to_string());

        let base = McpServerConfig {
            id: "preset-chrome-devtools".to_string(),
            name: "Chrome DevTools".to_string(),
            transport: McpTransport::Stdio,
            command: "npx".to_string(),
            args: vec![
                "-y".into(),
                "chrome-devtools-mcp@latest".into(),
                "--isolated".into(),
            ],
            env: env_a,
            url: String::new(),
            headers: HashMap::new(),
            enabled: true,
            discovered_tools: Vec::new(),
            last_status: None,
            protocol_version: None,
            server_instructions: None,
            tools_cache_ttl_ms: None,
            preferred_browser_executable: None,
            approved_stdio_fingerprint: None,
            approved_http_fingerprint: None,
            oauth_client_id: None,
            oauth: None,
            mcp_revision: String::new(),
            context_catalog: Default::default(),
        };
        let reordered_env = McpServerConfig {
            env: env_b,
            ..base.clone()
        };
        let modified_args = McpServerConfig {
            args: vec!["-y".into(), "chrome-devtools-mcp@latest".into()],
            ..base.clone()
        };

        assert_eq!(
            mcp_server_fingerprint(&base),
            mcp_server_fingerprint(&reordered_env)
        );
        assert_ne!(
            mcp_server_fingerprint(&base),
            mcp_server_fingerprint(&modified_args)
        );
    }

    #[test]
    fn mcp_2026_meta_envelope_and_version_negotiation_follow_spec() {
        let modern = attach_mcp_meta(
            serde_json::json!({ "name": "navigate_page" }),
            MCP_PROTOCOL_VERSION_LATEST,
        );
        assert_eq!(modern["name"], "navigate_page");
        assert_eq!(
            modern["_meta"]["io.modelcontextprotocol/protocolVersion"],
            "2026-07-28"
        );
        assert_eq!(
            modern["_meta"]["io.modelcontextprotocol/clientInfo"]["name"],
            MCP_CLIENT_NAME
        );
        assert!(modern["_meta"]["io.modelcontextprotocol/clientCapabilities"].is_object());

        // Legacy protocol versions must not inject 2026-07-28 `_meta` fields.
        let legacy = attach_mcp_meta(serde_json::json!({ "name": "search" }), "2025-11-25");
        assert!(legacy.get("_meta").is_none());

        // -32022 UnsupportedProtocolVersion extracts highest mutually supported version.
        let err = JsonRpcError {
            code: MCP_ERR_UNSUPPORTED_PROTOCOL_VERSION,
            message: "Unsupported protocol version".to_string(),
            data: Some(serde_json::json!({
                "supported": ["2024-11-05", "2025-11-25"],
                "requested": "2026-07-28",
            })),
        };
        let advertised = extract_supported_versions_from_error(&err);
        assert_eq!(
            select_supported_protocol_version(&advertised).as_deref(),
            Some("2025-11-25")
        );
    }

    #[test]
    fn mcp_2026_call_tool_result_formats_all_content_types() {
        let res = serde_json::json!({
            "resultType": "complete",
            "isError": false,
            "content": [
                { "type": "text", "text": "Loaded page title: Example" },
                { "type": "image", "mimeType": "image/png", "data": "AAAA" },
                { "type": "audio", "mimeType": "audio/wav", "data": "BBBB" },
                { "type": "resource_link", "uri": "https://example.com/spec", "title": "Spec", "description": "API docs" },
                { "type": "resource", "resource": { "uri": "memo://notes", "text": "Inline text" } }
            ],
            "structuredContent": { "status": 200, "ok": true }
        });
        let (ok, output) = format_mcp_tool_result(&res);
        assert!(ok);
        assert!(output.contains("Loaded page title: Example"));
        assert!(output.contains("[image captured: image/png"));
        assert!(output.contains("[audio captured: audio/wav"));
        assert!(output.contains("[resource link: Spec (https://example.com/spec)] API docs"));
        assert!(output.contains("[resource: memo://notes]\nInline text"));
        assert!(output.contains("[structuredContent]"));
        assert!(output.contains("\"status\": 200"));
    }

    #[test]
    fn mcp_sse_parser_extracts_matching_jsonrpc_response() {
        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":50}}\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"tools\":[]}}\n\n";
        let val = parse_mcp_sse_jsonrpc(sse, 7).expect("sse jsonrpc result");
        assert!(val["tools"].is_array());
    }

    #[test]
    fn legacy_mcp_server_json_deserializes_with_2026_defaults() {
        let legacy_json = r#"{
            "id": "srv-1",
            "name": "Legacy",
            "command": "npx",
            "args": ["-y", "demo"],
            "env": {},
            "enabled": true,
            "discovered_tools": [{"name": "ping", "description": "d", "input_schema": {}, "enabled": true}],
            "last_status": null
        }"#;
        let srv: McpServerConfig = serde_json::from_str(legacy_json).expect("legacy deserializes");
        assert_eq!(srv.transport, McpTransport::Stdio);
        assert!(srv.url.is_empty());
        assert!(srv.headers.is_empty());
        assert!(srv.protocol_version.is_none());
        assert!(srv.discovered_tools[0].annotations.is_none());
    }

    #[test]
    fn tool_output_budget_scales_with_active_context_window() {
        assert_eq!(tool_output_char_budget(8_192), 7_500);
        assert_eq!(tool_output_char_budget(16_384), 15_000);
        assert_eq!(tool_output_char_budget(32_768), 26_000);
        assert_eq!(tool_output_char_budget(65_536), 44_000);

        let huge = "a".repeat(20_000);
        let for_8k = truncate_output_for_context(&huge, 8_192);
        assert!(for_8k.len() < 8_100);
        assert!(for_8k.contains("8K context window"));
        assert!(for_8k.contains("evaluate_script"));

        let for_32k = truncate_output_for_context(&huge, 32_768);
        assert_eq!(for_32k.len(), 20_000);
    }

    #[test]
    fn detect_chromium_browsers_returns_unique_ids_with_existing_files() {
        let found = detect_installed_chromium_browsers();
        let mut seen = std::collections::HashSet::new();
        for b in &found {
            assert!(seen.insert(b.id.clone()), "duplicate browser id: {}", b.id);
            assert!(
                Path::new(&b.executable_path).is_file(),
                "detected path must exist: {}",
                b.executable_path
            );
        }
    }

    #[test]
    fn cdp_loopback_validation_and_clean_exit_preferences_patch_work() {
        let (base, port) = parse_loopback_cdp_port("http://127.0.0.1:9222/").unwrap();
        assert_eq!(base, "http://127.0.0.1:9222");
        assert_eq!(port, 9222);
        assert_eq!(
            parse_loopback_cdp_port("http://localhost:9223").unwrap().1,
            9223
        );
        assert!(parse_loopback_cdp_port("http://example.com:9222").is_err());
        assert!(parse_loopback_cdp_port("file:///tmp/x").is_err());

        assert_eq!(
            browser_profile_slug("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
            "edge"
        );
        assert_eq!(
            browser_profile_slug(
                r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"
            ),
            "brave"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let default_dir = dir.path().join("Default");
        fs::create_dir_all(&default_dir).unwrap();
        let pref_path = default_dir.join("Preferences");
        fs::write(
            &pref_path,
            r#"{"profile":{"exit_type":"Crashed","exited_cleanly":false,"name":"Test"}}"#,
        )
        .unwrap();

        mark_chromium_profile_clean_exit(dir.path());
        let patched: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&pref_path).unwrap()).unwrap();
        assert_eq!(patched["profile"]["exit_type"], "Normal");
        assert_eq!(patched["profile"]["exited_cleanly"], true);
        assert_eq!(patched["profile"]["name"], "Test");

        let args = chromium_launch_args(9222, dir.path());
        assert!(args
            .iter()
            .any(|a| a == "--remote-debugging-address=127.0.0.1"));
        assert!(args.iter().any(|a| a == "--remote-debugging-port=9222"));
        assert!(!args.iter().any(|a| a.contains("--remote-allow-origins")));
        assert!(args.iter().any(|a| a.starts_with("--user-data-dir=")));
        assert!(args.iter().any(|a| a == "--disable-sync"));
        assert!(args.iter().any(|a| a == "--hide-crash-restore-bubble"));
        assert!(parse_loopback_cdp_port("http://user@127.0.0.1:9222").is_err());
        assert!(parse_loopback_cdp_port("http://127.0.0.1:0").is_err());
    }

    #[tokio::test]
    async fn mcp_2026_streamable_http_verifies_header_mirroring_pagination_and_sse() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock mcp http listener");
        let addr = listener.local_addr().expect("mock addr");

        let server_task = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 16 * 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]);
                let Some((head, body)) = raw.split_once("\r\n\r\n") else {
                    continue;
                };
                let lower_head = head.to_ascii_lowercase();
                assert!(
                    lower_head.contains("mcp-protocol-version: 2026-07-28"),
                    "missing MCP-Protocol-Version header: {head}"
                );
                assert!(
                    lower_head.contains("accept: application/json, text/event-stream"),
                    "missing Accept header: {head}"
                );
                let req: serde_json::Value =
                    serde_json::from_str(body.trim()).expect("valid jsonrpc body");
                let id = req["id"].as_u64().unwrap_or(1);
                let method = req["method"].as_str().unwrap_or_default();
                assert!(
                    lower_head.contains(&format!("mcp-method: {}", method.to_ascii_lowercase())),
                    "missing Mcp-Method header for {method}: {head}"
                );
                assert_eq!(
                    req["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
                    "2026-07-28"
                );

                let (content_type, resp_body) = match method {
                    "server/discover" => (
                        "application/json",
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "resultType": "complete",
                                "supportedVersions": ["2026-07-28"],
                                "capabilities": { "tools": {} },
                                "instructions": "Use echo for diagnostics.",
                                "ttlMs": 60000
                            }
                        })
                        .to_string(),
                    ),
                    "tools/list" => {
                        let cursor = req["params"].get("cursor").and_then(|v| v.as_str());
                        if cursor.is_none() {
                            (
                                "application/json",
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "tools": [{
                                            "name": "echo",
                                            "title": "Echo Tool",
                                            "description": "Echoes input",
                                            "inputSchema": { "type": "object", "properties": {} },
                                            "annotations": { "readOnlyHint": true }
                                        }],
                                        "nextCursor": "page-2",
                                        "ttlMs": 120000
                                    }
                                })
                                .to_string(),
                            )
                        } else {
                            (
                                "application/json",
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "tools": [{
                                            "name": "ping_tool",
                                            "description": "Second page tool",
                                            "inputSchema": { "type": "object", "properties": {} }
                                        }]
                                    }
                                })
                                .to_string(),
                            )
                        }
                    }
                    "tools/call" => {
                        assert!(
                            lower_head.contains("mcp-name: echo"),
                            "missing Mcp-Name header on tools/call: {head}"
                        );
                        let payload = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "resultType": "complete",
                                "isError": false,
                                "content": [{ "type": "text", "text": "hello-2026" }],
                                "structuredContent": { "echoed": true }
                            }
                        });
                        (
                            "text/event-stream",
                            format!("event: message\ndata: {payload}\n\n"),
                        )
                    }
                    _ => (
                        "application/json",
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": "Method not found" }
                        })
                        .to_string(),
                    ),
                };

                let http_resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = sock.write_all(http_resp.as_bytes()).await;
            }
        });

        let server = McpServerConfig {
            id: "test-http-2026".to_string(),
            name: "Mock 2026 HTTP".to_string(),
            transport: McpTransport::Http,
            command: String::new(),
            args: Vec::new(),
            env: HashMap::new(),
            url: format!("http://{addr}/mcp"),
            headers: HashMap::new(),
            enabled: true,
            discovered_tools: Vec::new(),
            last_status: None,
            protocol_version: None,
            server_instructions: None,
            tools_cache_ttl_ms: None,
            preferred_browser_executable: None,
            approved_stdio_fingerprint: None,
            approved_http_fingerprint: None,
            oauth_client_id: None,
            oauth: None,
            mcp_revision: String::new(),
            context_catalog: Default::default(),
        };
        let mut server = server;
        server.approved_http_fingerprint = Some(mcp_http_exec_fingerprint(&server));

        let probe = probe_mcp_server_tools(&server, None)
            .await
            .expect("probe 2026 http mcp");
        assert_eq!(probe.protocol_version, "2026-07-28");
        assert_eq!(
            probe.server_instructions.as_deref(),
            Some("Use echo for diagnostics.")
        );
        assert_eq!(probe.cache_ttl_ms, Some(120000));
        assert_eq!(probe.tools.len(), 2);
        assert_eq!(probe.tools[0].name, "echo");
        assert_eq!(probe.tools[0].title.as_deref(), Some("Echo Tool"));
        assert_eq!(
            probe.tools[0]
                .annotations
                .as_ref()
                .and_then(|a| a.read_only_hint),
            Some(true)
        );
        assert_eq!(probe.tools[1].name, "ping_tool");

        let call_res = mcp_mrtr::call_mcp_server_tool(
            &mcp_mrtr::PendingMrtrStore::default(),
            tempfile::tempdir().unwrap().path(),
            &server,
            "echo",
            &serde_json::json!({}),
            "local",
        )
        .await;
        assert!(call_res.ok, "call failed: {}", call_res.output);
        assert!(call_res.output.contains("hello-2026"));
        assert!(call_res.output.contains("\"echoed\": true"));

        close_mcp_session(&server.id).await;
        let _ = server_task.await;
    }

    #[test]
    fn stdio_command_resolution_handles_windows_node_cli_volta_cmd_and_unix() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // 1. Official Windows Node.js layout: node.exe + node_modules/npm/bin/npx-cli.js
        let win_node_dir = tmp.path().join("nodejs");
        let npm_bin = win_node_dir.join("node_modules").join("npm").join("bin");
        fs::create_dir_all(&npm_bin).expect("create npm bin");
        let node_exe = win_node_dir.join("node.exe");
        let npx_cli = npm_bin.join("npx-cli.js");
        let npx_cmd = win_node_dir.join("npx.cmd");
        fs::write(&node_exe, b"").expect("node.exe");
        fs::write(&npx_cli, b"").expect("npx-cli.js");
        fs::write(&npx_cmd, b"").expect("npx.cmd");

        let args = vec!["-y".to_string(), "chrome-devtools-mcp@latest".to_string()];
        let (prog, resolved_args) =
            resolve_stdio_command_in_dirs("npx", &args, std::slice::from_ref(&win_node_dir), true);
        assert_eq!(PathBuf::from(&prog), node_exe);
        assert_eq!(resolved_args.len(), 3);
        assert_eq!(PathBuf::from(&resolved_args[0]), npx_cli);
        assert_eq!(resolved_args[1], "-y");
        assert_eq!(resolved_args[2], "chrome-devtools-mcp@latest");

        // Explicit path to npx.cmd next to node.exe also upgrades to node.exe + npx-cli.js.
        let (explicit_prog, explicit_args) =
            resolve_stdio_command_in_dirs(&npx_cmd.to_string_lossy(), &args, &[], true);
        assert_eq!(PathBuf::from(&explicit_prog), node_exe);
        assert_eq!(PathBuf::from(&explicit_args[0]), npx_cli);

        // 2. Volta layout: npx.exe only (no node_modules/npm/bin/npx-cli.js).
        let volta_dir = tmp.path().join("volta");
        fs::create_dir_all(&volta_dir).expect("create volta");
        let volta_npx = volta_dir.join("npx.exe");
        fs::write(&volta_npx, b"").expect("npx.exe");
        let (volta_prog, volta_args) =
            resolve_stdio_command_in_dirs("npx", &args, std::slice::from_ref(&volta_dir), true);
        assert_eq!(PathBuf::from(&volta_prog), volta_npx);
        assert_eq!(volta_args.len(), 2);

        // 3. Scoop/custom shim layout: npx.cmd only.
        let scoop_dir = tmp.path().join("scoop");
        fs::create_dir_all(&scoop_dir).expect("create scoop");
        let scoop_cmd = scoop_dir.join("npx.cmd");
        fs::write(&scoop_cmd, b"").expect("npx.cmd");
        let (scoop_prog, scoop_args) =
            resolve_stdio_command_in_dirs("npx", &args, std::slice::from_ref(&scoop_dir), true);
        assert_eq!(PathBuf::from(&scoop_prog), scoop_cmd);
        assert_eq!(scoop_args.len(), 2);

        // 4. Unix layout: resolves absolute path inside search_dirs.
        let unix_dir = tmp.path().join("unix-bin");
        fs::create_dir_all(&unix_dir).expect("create unix bin");
        let unix_npx = unix_dir.join("npx");
        fs::write(&unix_npx, b"").expect("unix npx");
        let (unix_prog, unix_args) =
            resolve_stdio_command_in_dirs("npx", &args, std::slice::from_ref(&unix_dir), false);
        assert_eq!(PathBuf::from(&unix_prog), unix_npx);
        assert_eq!(unix_args.len(), 2);
    }

    #[test]
    fn managed_node_manifest_and_update_detection_work() {
        let manifest = managed_runtimes_manifest().expect("embedded manifest parses");
        assert_eq!(manifest.schema_version, 1);
        assert!(manifest
            .node_lts
            .base_url
            .starts_with("https://nodejs.org/dist/v"));
        for target in [
            "win-x64",
            "win-arm64",
            "darwin-arm64",
            "darwin-x64",
            "linux-x64",
            "linux-arm64",
        ] {
            let art = manifest
                .node_lts
                .artifacts
                .get(target)
                .unwrap_or_else(|| panic!("missing artifact for {target}"));
            assert!(
                is_safe_archive_filename(&art.filename),
                "unsafe filename {}",
                art.filename
            );
            assert!(
                is_valid_sha256_hex(&art.sha256),
                "invalid sha256 for {target}"
            );
            assert!(validate_managed_node_download_url(&format!(
                "{}/{}",
                manifest.node_lts.base_url, art.filename
            ))
            .is_ok());
        }

        // Download URL guard rejects non-HTTPS and non-nodejs.org hosts.
        assert!(validate_managed_node_download_url("http://nodejs.org/dist/a.zip").is_err());
        assert!(validate_managed_node_download_url("https://evil.example/dist/a.zip").is_err());

        // Simulated managed installation detects outdated version -> update_available = true.
        let tmp = tempfile::tempdir().expect("tempdir");
        let current = managed_node_current_dir(tmp.path());
        if cfg!(windows) {
            let npm_bin = current.join("node_modules").join("npm").join("bin");
            fs::create_dir_all(&npm_bin).expect("create npm bin");
            fs::write(current.join("node.exe"), b"").expect("node.exe");
            fs::write(npm_bin.join("npx-cli.js"), b"").expect("npx-cli.js");
        } else {
            let bin = current.join("bin");
            fs::create_dir_all(&bin).expect("create bin");
            fs::write(bin.join("node"), b"").expect("node");
            fs::write(bin.join("npx"), b"").expect("npx");
        }

        let old_receipt = InstalledNodeRuntimeReceipt {
            version: "24.0.0".to_string(),
            target: current_node_runtime_target()
                .unwrap_or("linux-x64")
                .to_string(),
            sha256: "0".repeat(64),
            installed_at_unix: 1_700_000_000,
        };
        write_private_file(
            &managed_node_receipt_path(tmp.path()),
            &serde_json::to_vec(&old_receipt).expect("serialize receipt"),
        )
        .expect("write receipt");

        let status = detect_node_runtime_status(tmp.path());
        assert!(status.available);
        assert_eq!(status.source, "managed");
        assert_eq!(status.managed_installed_version.as_deref(), Some("24.0.0"));
        assert!(status.update_available);

        // Managed search dir takes priority at index 0.
        let dirs = augmented_mcp_search_dirs(Some(tmp.path()));
        let expected_bin = managed_node_bin_dir(tmp.path(), cfg!(windows)).expect("managed bin");
        assert_eq!(dirs.first(), Some(&expected_bin));

        // Receipt matching target clears update_available.
        let current_receipt = InstalledNodeRuntimeReceipt {
            version: manifest.node_lts.version.clone(),
            ..old_receipt
        };
        write_private_file(
            &managed_node_receipt_path(tmp.path()),
            &serde_json::to_vec(&current_receipt).expect("serialize receipt"),
        )
        .expect("write receipt");
        let fresh = detect_node_runtime_status(tmp.path());
        assert!(!fresh.update_available);
    }

    #[test]
    fn chrome_devtools_fallback_injects_detected_browser_when_chrome_is_missing() {
        let edge_only = vec![DetectedChromiumBrowser {
            id: "edge".to_string(),
            name: "Microsoft Edge".to_string(),
            executable_path: r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
                .to_string(),
            supports_auto_connect: false,
        }];
        let mut args = vec!["-y".to_string(), "chrome-devtools-mcp@latest".to_string()];
        ensure_chromium_fallback_arg(&mut args, None, &edge_only);
        assert_eq!(
            get_arg_flag_value(&args, "--executablePath").as_deref(),
            Some(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe")
        );

        // Attach mode (--browserUrl) must NOT receive --executablePath (CLI rejects combining both).
        let mut attach_args = vec![
            "-y".to_string(),
            "chrome-devtools-mcp@latest".to_string(),
            "--browserUrl".to_string(),
            "http://127.0.0.1:9222".to_string(),
        ];
        ensure_chromium_fallback_arg(&mut attach_args, None, &edge_only);
        assert!(get_arg_flag_value(&attach_args, "--executablePath").is_none());

        // When Google Chrome IS installed, leave default args untouched.
        let with_chrome = vec![
            DetectedChromiumBrowser {
                id: "chrome".to_string(),
                name: "Google Chrome".to_string(),
                executable_path: "/usr/bin/google-chrome".to_string(),
                supports_auto_connect: true,
            },
            edge_only[0].clone(),
        ];
        let mut chrome_args = vec!["-y".to_string(), "chrome-devtools-mcp@latest".to_string()];
        ensure_chromium_fallback_arg(&mut chrome_args, None, &with_chrome);
        assert!(get_arg_flag_value(&chrome_args, "--executablePath").is_none());
    }

    #[tokio::test]
    async fn web_fetch_blocks_forbidden_dns_redirects_and_preserves_tor_remote_dns() {
        // Extended SSRF URL checks (trailing dot, 0/8, benchmark, reserved, NAT64, IPv4-mapped).
        for bad in [
            "http://localhost./api/tags",
            "http://ip6-localhost/",
            "http://0.0.0.1/",
            "http://198.18.0.1/",
            "http://240.0.0.1/",
            "http://[::ffff:127.0.0.1]/",
            "http://[64:ff9b::127.0.0.1]/",
            "http://metadata.google.internal/computeMetadata/v1/",
        ] {
            assert!(
                validate_outbound_web_url(bad, false).is_err(),
                "expected forbidden URL to be rejected: {bad}"
            );
        }

        // Redirect Location validation rejects loopback, private, file://, and clearnet .onion.
        let origin = Url::parse("https://example.com/start").unwrap();
        for (location, tor_active) in [
            ("http://127.0.0.1:11435/api/tags", false),
            ("http://127.0.0.1:11435/api/tags", true),
            ("http://169.254.169.254/latest/meta-data/", false),
            ("http://localhost./admin", false),
            ("file:///etc/passwd", false),
            ("http://example.onion/", false),
        ] {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(reqwest::header::LOCATION, location.parse().unwrap());
            assert!(
                resolve_redirect_target(&origin, &headers, tor_active).is_err(),
                "expected redirect to {location} (tor={tor_active}) to be blocked"
            );
        }
        let mut rel_headers = reqwest::header::HeaderMap::new();
        rel_headers.insert(reqwest::header::LOCATION, "/docs/next".parse().unwrap());
        assert_eq!(
            resolve_redirect_target(&origin, &rel_headers, false)
                .unwrap()
                .as_str(),
            "https://example.com/docs/next"
        );
        let mut onion_headers = reqwest::header::HeaderMap::new();
        onion_headers.insert(
            reqwest::header::LOCATION,
            "http://example.onion/page".parse().unwrap(),
        );
        assert!(resolve_redirect_target(&origin, &onion_headers, true).is_ok());

        // Clearnet DNS validation rejects loopback, private, mixed, and empty results BEFORE connecting.
        let target = Url::parse("https://public.example/resource").unwrap();
        for resolved in [
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443)],
            vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
                443,
            )],
            vec![
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 443),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 443),
            ],
            vec![],
        ] {
            let addrs = resolved.clone();
            let err = send_validated_web_get_with_resolver(
                target.clone(),
                None,
                None,
                move |_host, _port| {
                    let addrs = addrs.clone();
                    async move { Ok(addrs) }
                },
            )
            .await
            .unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("loopback or private") || msg.contains("did not resolve"),
                "unexpected DNS refusal error: {msg}"
            );
        }

        // Tor mode MUST NOT call the local DNS resolver and MUST fail closed on an unreachable Tor port
        // (no clearnet fallback). Bind an ephemeral loopback port and drop it so nothing listens there.
        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_tor_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let local_dns_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called_flag = Arc::clone(&local_dns_called);
        let tor_res = send_validated_web_get_with_resolver(
            Url::parse("http://duckduckgogg42xjoc72x3sjasowoarfbgcmvfimaftt6twagswzczad.onion/")
                .unwrap(),
            None,
            Some(closed_tor_addr),
            move |_host, _port| {
                called_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                async move { Ok(Vec::new()) }
            },
        )
        .await;
        assert!(
            tor_res.is_err(),
            "unreachable Tor SOCKS5 proxy must fail closed"
        );
        assert!(
            !local_dns_called.load(std::sync::atomic::Ordering::SeqCst),
            "Tor mode must never invoke local DNS resolution"
        );
    }

    #[test]
    fn browser_executable_trusts_detected_and_pins_confirmed_custom_binary() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let detected_bin = dir.path().join("chrome-detected");
        let custom_bin = dir.path().join("custom-chromium");
        fs::write(&detected_bin, b"detected-browser-v1").unwrap();
        fs::write(&custom_bin, b"custom-browser-v1").unwrap();

        let detected = vec![DetectedChromiumBrowser {
            id: "chrome".to_string(),
            name: "Google Chrome".to_string(),
            executable_path: detected_bin.to_string_lossy().into_owned(),
            supports_auto_connect: true,
        }];

        // Trusted detected browser proceeds without confirmation prompt.
        let mut prompted = false;
        let (path, name) = resolve_and_authorize_browser_executable(
            &state_dir,
            Some(detected_bin.to_str().unwrap()),
            &detected,
            |_, _| {
                prompted = true;
                Ok(false)
            },
        )
        .unwrap();
        assert!(!prompted);
        assert_eq!(name, "Google Chrome");
        assert_eq!(
            PathBuf::from(&path),
            fs::canonicalize(&detected_bin).unwrap()
        );

        // Relative custom path is rejected before confirmation.
        assert!(resolve_and_authorize_browser_executable(
            &state_dir,
            Some("relative/custom-chromium"),
            &detected,
            |_, _| Ok(true),
        )
        .is_err());

        // Custom binary fails closed when operator declines confirmation.
        assert!(resolve_and_authorize_browser_executable(
            &state_dir,
            Some(custom_bin.to_str().unwrap()),
            &detected,
            |_, _| Ok(false),
        )
        .is_err());
        assert!(load_tools_state(&state_dir)
            .approved_custom_browsers
            .is_empty());

        // Custom binary succeeds when confirmed and pins its SHA-256.
        let mut confirm_count = 0usize;
        let (approved_path, _) = resolve_and_authorize_browser_executable(
            &state_dir,
            Some(custom_bin.to_str().unwrap()),
            &detected,
            |_, sha| {
                confirm_count += 1;
                assert_eq!(sha.len(), 64);
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(confirm_count, 1);
        assert_eq!(
            PathBuf::from(&approved_path),
            fs::canonicalize(&custom_bin).unwrap()
        );

        // Unchanged custom binary reuses its pin without re-prompting.
        resolve_and_authorize_browser_executable(
            &state_dir,
            Some(custom_bin.to_str().unwrap()),
            &detected,
            |_, _| {
                confirm_count += 1;
                Ok(false)
            },
        )
        .unwrap();
        assert_eq!(confirm_count, 1);

        // Modifying the binary bytes invalidates the SHA-256 pin and fails closed if declined.
        fs::write(&custom_bin, b"tampered-custom-browser-v2").unwrap();
        assert!(resolve_and_authorize_browser_executable(
            &state_dir,
            Some(custom_bin.to_str().unwrap()),
            &detected,
            |_, _| {
                confirm_count += 1;
                Ok(false)
            },
        )
        .is_err());
        assert_eq!(confirm_count, 2);
    }

    #[test]
    fn skill_markdown_validation_blocks_non_md_symlinks_oversize_and_private_paths() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("lucid-state");
        let docs_dir = dir.path().join("docs");
        let ssh_dir = dir.path().join(".ssh");
        let plasm_cfg = dir.path().join(".config").join("plasm");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&docs_dir).unwrap();
        fs::create_dir_all(&ssh_dir).unwrap();
        fs::create_dir_all(&plasm_cfg).unwrap();

        // Valid .md file succeeds.
        let valid_md = docs_dir.join("SKILL.md");
        fs::write(&valid_md, "# Helpful Skill\n\nFollow instructions.").unwrap();
        let (hint, body) = validate_and_read_skill_markdown(&valid_md, &state_dir).unwrap();
        assert_eq!(hint, "SKILL.md");
        assert!(body.contains("Follow instructions."));

        // Non-.md files (including control.token and .txt) are rejected.
        let token_file = state_dir.join("control.token");
        fs::write(&token_file, "secret-token").unwrap();
        assert!(validate_and_read_skill_markdown(&token_file, &state_dir).is_err());
        let txt_file = docs_dir.join("notes.txt");
        fs::write(&txt_file, "plain text").unwrap();
        assert!(validate_and_read_skill_markdown(&txt_file, &state_dir).is_err());

        // .md inside state_dir, .ssh, or .config/plasm is rejected.
        let state_md = state_dir.join("leaked.md");
        fs::write(&state_md, "# inside state").unwrap();
        assert!(validate_and_read_skill_markdown(&state_md, &state_dir).is_err());

        let ssh_md = ssh_dir.join("SKILL.md");
        fs::write(&ssh_md, "# inside ssh").unwrap();
        assert!(validate_and_read_skill_markdown(&ssh_md, &state_dir).is_err());

        let plasm_md = plasm_cfg.join("SKILL.md");
        fs::write(&plasm_md, "# inside plasm").unwrap();
        assert!(validate_and_read_skill_markdown(&plasm_md, &state_dir).is_err());

        // Oversized .md (> 256 KiB) and invalid UTF-8 are rejected.
        let big_md = docs_dir.join("big.md");
        fs::write(&big_md, vec![b'a'; (MAX_SKILL_FILE_BYTES as usize) + 1]).unwrap();
        assert!(validate_and_read_skill_markdown(&big_md, &state_dir).is_err());

        let bin_md = docs_dir.join("binary.md");
        fs::write(&bin_md, [0xff, 0xfe, 0x00, 0x80]).unwrap();
        assert!(validate_and_read_skill_markdown(&bin_md, &state_dir).is_err());

        // Relative path is rejected.
        assert!(validate_and_read_skill_markdown(Path::new("SKILL.md"), &state_dir).is_err());

        // Symlink .md is rejected on Unix.
        #[cfg(unix)]
        {
            let link_md = docs_dir.join("link.md");
            std::os::unix::fs::symlink(&valid_md, &link_md).unwrap();
            assert!(validate_and_read_skill_markdown(&link_md, &state_dir).is_err());
        }
    }

    #[test]
    fn stdio_mcp_approval_gates_new_modified_and_unapproved_executables() {
        let dir = tempfile::tempdir().unwrap();
        let make_stdio = || McpServerConfig {
            id: "srv-1".to_string(),
            name: "Local Tool".to_string(),
            transport: McpTransport::Stdio,
            command: "npx".to_string(),
            args: vec!["-y".into(), "demo-mcp".into()],
            env: HashMap::from([("MODE".to_string(), "safe".to_string())]),
            url: String::new(),
            headers: HashMap::new(),
            enabled: true,
            discovered_tools: Vec::new(),
            last_status: None,
            protocol_version: None,
            server_instructions: None,
            tools_cache_ttl_ms: None,
            preferred_browser_executable: None,
            approved_stdio_fingerprint: None,
            approved_http_fingerprint: None,
            oauth_client_id: None,
            oauth: None,
            mcp_revision: String::new(),
            context_catalog: Default::default(),
        };

        // 1. Incoming WebView forgery of approved_stdio_fingerprint is stripped and still requires confirmation.
        let mut forged = make_stdio();
        forged.approved_stdio_fingerprint = Some(mcp_stdio_exec_fingerprint(&forged));
        let mut prompts = 0usize;
        assert!(reconcile_stdio_mcp_approval(None, &mut forged, |_| {
            prompts += 1;
            Ok(false)
        })
        .is_err());
        assert_eq!(prompts, 1);
        assert!(forged.approved_stdio_fingerprint.is_none());

        // 2. Confirmed registration sets approved_stdio_fingerprint.
        let mut approved = make_stdio();
        reconcile_stdio_mcp_approval(None, &mut approved, |_| {
            prompts += 1;
            Ok(true)
        })
        .unwrap();
        assert_eq!(prompts, 2);
        assert!(is_stdio_mcp_approved(&approved));

        // 3. Metadata-only edits (name / enabled / discovered tools) preserve approval without re-prompting.
        let mut meta_edit = approved.clone();
        meta_edit.name = "Renamed Tool".to_string();
        meta_edit.approved_stdio_fingerprint = None; // simulate WebView round-trip
        reconcile_stdio_mcp_approval(Some(&approved), &mut meta_edit, |_| {
            prompts += 1;
            Ok(false)
        })
        .unwrap();
        assert_eq!(prompts, 2);
        assert!(is_stdio_mcp_approved(&meta_edit));

        // 4. Changing args, command, env, or preferred_browser_executable invalidates approval.
        for mutate in [
            |s: &mut McpServerConfig| s.command = "/bin/sh".to_string(),
            |s: &mut McpServerConfig| s.args.push("--extra".to_string()),
            |s: &mut McpServerConfig| {
                s.env.insert("EVIL".to_string(), "1".to_string());
            },
            |s: &mut McpServerConfig| {
                s.preferred_browser_executable = Some("/tmp/custom-browser".to_string());
            },
        ] {
            let mut changed = approved.clone();
            mutate(&mut changed);
            assert!(
                reconcile_stdio_mcp_approval(Some(&approved), &mut changed, |_| Ok(false)).is_err()
            );
            assert!(!is_stdio_mcp_approved(&changed));
        }

        // 5. Unapproved stdio server is blocked at spawn defense-in-depth and gated on start.
        let mut legacy = make_stdio();
        let mut state = ToolsHubState::default();
        state.mcp_servers.push(legacy.clone());
        save_tools_state(dir.path(), &state).unwrap();

        // Disabling an unapproved legacy config succeeds without granting approval.
        let mut disable_legacy = legacy.clone();
        disable_legacy.enabled = false;
        reconcile_stdio_mcp_approval(Some(&legacy), &mut disable_legacy, |_| {
            panic!("disabling unchanged legacy server must not prompt");
        })
        .unwrap();
        assert!(!is_stdio_mcp_approved(&disable_legacy));

        // Direct spawn refuses unapproved stdio config fail-closed.
        let spawn_err = spawn_raw_stdio_child(&legacy, Some(dir.path()))
            .err()
            .expect("unapproved stdio spawn must fail");
        assert!(spawn_err.to_string().contains("unapproved stdio MCP"));

        // Start gate fails closed when declined, and persists approval when confirmed.
        assert!(ensure_stdio_mcp_start_approved(dir.path(), &mut legacy, |_| Ok(false)).is_err());
        assert!(!is_stdio_mcp_approved(&legacy));

        ensure_stdio_mcp_start_approved(dir.path(), &mut legacy, |_| Ok(true)).unwrap();
        assert!(is_stdio_mcp_approved(&legacy));
        let persisted = load_tools_state(dir.path());
        assert!(is_stdio_mcp_approved(&persisted.mcp_servers[0]));
    }

    #[tokio::test]
    async fn mcp_readers_enforce_http_and_stdio_size_bounds() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        // Stdio line reader accepts bounded lines and rejects oversized lines.
        let ok_data = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n";
        let mut ok_reader = BufReader::new(&ok_data[..]);
        let line = read_bounded_line(&mut ok_reader, 128)
            .await
            .unwrap()
            .unwrap();
        assert!(line.contains("\"jsonrpc\":\"2.0\""));
        assert!(read_bounded_line(&mut ok_reader, 128)
            .await
            .unwrap()
            .is_none());

        let huge_line = vec![b'x'; 512];
        let mut huge_reader = BufReader::new(&huge_line[..]);
        let line_err = read_bounded_line(&mut huge_reader, 128).await.unwrap_err();
        assert!(line_err.to_string().contains("exceeded"));

        // HTTP body reader rejects oversized responses without unbounded buffering.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut req_buf).await;
            let body = "a".repeat(2048);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        let http_err = read_bounded_http_body(resp, 512).await.unwrap_err();
        assert!(http_err.to_string().contains("exceeded"));
        let _ = server_task.await;
    }

    #[test]
    fn approved_folders_reject_webview_additions_preserve_revocation_and_block_private_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("lucid-state");
        let work_a = dir.path().join("workspace-a");
        let work_b = dir.path().join("workspace-b");
        let ssh_dir = dir.path().join(".ssh");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&work_a).unwrap();
        fs::create_dir_all(&work_b).unwrap();
        fs::create_dir_all(&ssh_dir).unwrap();

        let valid_a = validate_approved_folder(&work_a, &state_dir).unwrap();
        let valid_b = validate_approved_folder(&work_b, &state_dir).unwrap();

        // Rejects state_dir itself, parent ancestor of state_dir, .ssh, relative paths, and files.
        assert!(validate_approved_folder(&state_dir, &state_dir).is_err());
        assert!(validate_approved_folder(dir.path(), &state_dir).is_err());
        assert!(validate_approved_folder(&ssh_dir, &state_dir).is_err());
        assert!(validate_approved_folder(Path::new("relative-dir"), &state_dir).is_err());
        let plain_file = work_a.join("file.txt");
        fs::write(&plain_file, "ok").unwrap();
        assert!(validate_approved_folder(&plain_file, &state_dir).is_err());

        #[cfg(unix)]
        {
            let link_dir = dir.path().join("link-workspace");
            std::os::unix::fs::symlink(&work_a, &link_dir).unwrap();
            assert!(validate_approved_folder(&link_dir, &state_dir).is_err());
        }

        // Existing folders can be preserved or revoked, but WebView cannot inject a new folder.
        let existing = vec![valid_a.clone(), valid_b.clone()];
        assert_eq!(
            reconcile_approved_folders(&existing, std::slice::from_ref(&valid_a)).unwrap(),
            vec![valid_a.clone()]
        );
        assert!(reconcile_approved_folders(&existing, &[])
            .unwrap()
            .is_empty());

        let work_c = dir.path().join("workspace-c");
        fs::create_dir_all(&work_c).unwrap();
        let injected = vec![valid_a.clone(), work_c.to_string_lossy().into_owned()];
        assert!(reconcile_approved_folders(&existing, &injected).is_err());

        // Defense-in-depth: resolve_approved_path refuses state_dir files even if a broad root existed.
        let token = state_dir.join("control.token");
        fs::write(&token, "secret").unwrap();
        assert!(resolve_approved_path(
            token.to_str().unwrap(),
            &[dir.path().to_string_lossy().into_owned()],
            &state_dir,
        )
        .is_err());
        assert!(
            resolve_approved_path(plain_file.to_str().unwrap(), &[valid_a], &state_dir,).is_ok()
        );
    }

    #[tokio::test]
    async fn http_mcp_approval_gates_new_and_modified_endpoints_and_hides_header_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let secret_token = "Bearer super-secret-mcp-token-do-not-leak";
        let make_http = || McpServerConfig {
            id: "http-1".to_string(),
            name: "Private MCP".to_string(),
            transport: McpTransport::Http,
            command: String::new(),
            args: Vec::new(),
            env: HashMap::new(),
            url: "https://mcp.example.com/v1/stream".to_string(),
            headers: HashMap::from([
                ("Authorization".to_string(), secret_token.to_string()),
                ("X-Workspace".to_string(), "alpha-secret".to_string()),
            ]),
            enabled: true,
            discovered_tools: Vec::new(),
            last_status: None,
            protocol_version: None,
            server_instructions: None,
            tools_cache_ttl_ms: None,
            preferred_browser_executable: None,
            approved_stdio_fingerprint: None,
            approved_http_fingerprint: None,
            oauth_client_id: None,
            oauth: None,
            mcp_revision: String::new(),
            context_catalog: Default::default(),
        };

        // Confirmation message displays exact URL, transport, and header names only — never secret values.
        let msg = format_http_mcp_confirmation_message(&make_http(), "register and allow");
        assert!(msg.contains("Streamable HTTP"));
        assert!(msg.contains("https://mcp.example.com/v1/stream"));
        assert!(msg.contains("Authorization"));
        assert!(msg.contains("X-Workspace"));
        assert!(!msg.contains(secret_token));
        assert!(!msg.contains("alpha-secret"));

        // Forged WebView approved_http_fingerprint is stripped and still requires confirmation.
        let mut forged = make_http();
        forged.approved_http_fingerprint = Some(mcp_http_exec_fingerprint(&forged));
        let mut prompts = 0usize;
        assert!(reconcile_http_mcp_approval(None, &mut forged, |_| {
            prompts += 1;
            Ok(false)
        })
        .is_err());
        assert_eq!(prompts, 1);
        assert!(!is_http_mcp_approved(&forged));

        // Confirmed registration persists approval across metadata-only updates without re-prompting.
        let mut approved = make_http();
        reconcile_http_mcp_approval(None, &mut approved, |_| {
            prompts += 1;
            Ok(true)
        })
        .unwrap();
        assert_eq!(prompts, 2);
        assert!(is_http_mcp_approved(&approved));

        let mut renamed = approved.clone();
        renamed.name = "Renamed HTTP MCP".to_string();
        renamed.approved_http_fingerprint = None;
        reconcile_http_mcp_approval(Some(&approved), &mut renamed, |_| {
            prompts += 1;
            Ok(false)
        })
        .unwrap();
        assert_eq!(prompts, 2);
        assert!(is_http_mcp_approved(&renamed));

        // Changing URL or any header invalidates approval.
        let mut changed_url = approved.clone();
        changed_url.url = "http://127.0.0.1:9999/mcp".to_string();
        assert!(
            reconcile_http_mcp_approval(Some(&approved), &mut changed_url, |_| Ok(false)).is_err()
        );

        let mut changed_header = approved.clone();
        changed_header
            .headers
            .insert("Authorization".to_string(), "Bearer rotated".to_string());
        assert!(
            reconcile_http_mcp_approval(Some(&approved), &mut changed_header, |_| Ok(false))
                .is_err()
        );

        // Unapproved HTTP server is refused fail-closed before any network call.
        let mut legacy = make_http();
        let mut state = ToolsHubState::default();
        state.mcp_servers.push(legacy.clone());
        save_tools_state(dir.path(), &state).unwrap();

        let mut disable_legacy = legacy.clone();
        disable_legacy.enabled = false;
        reconcile_http_mcp_approval(Some(&legacy), &mut disable_legacy, |_| {
            panic!("disabling unchanged legacy HTTP server must not prompt");
        })
        .unwrap();
        assert!(!is_http_mcp_approved(&disable_legacy));

        let err = mcp_http_exchange(
            &legacy,
            Some(dir.path()),
            "tools/list",
            serde_json::json!({}),
            Duration::from_secs(2),
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("unapproved HTTP MCP"));

        // Start gate persists approval on confirmation and fails closed if declined.
        assert!(ensure_http_mcp_start_approved(dir.path(), &mut legacy, |_| Ok(false)).is_err());
        ensure_http_mcp_start_approved(dir.path(), &mut legacy, |_| Ok(true)).unwrap();
        assert!(is_http_mcp_approved(&legacy));
        assert!(is_http_mcp_approved(
            &load_tools_state(dir.path()).mcp_servers[0]
        ));
    }

    #[test]
    fn stdio_mcp_shows_exact_untruncated_args_rejects_overlong_and_clears_inherited_env() {
        let long_arg = format!("--config={}", "a".repeat(380));
        let tail_flag = "--final-visible-arg-not-hidden";
        let mut server = McpServerConfig {
            id: "stdio-exact".to_string(),
            name: "Exact Args".to_string(),
            transport: McpTransport::Stdio,
            command: "npx".to_string(),
            args: vec!["-y".to_string(), long_arg.clone(), tail_flag.to_string()],
            env: HashMap::from([
                (
                    "API_TOKEN".to_string(),
                    "super-secret-env-value".to_string(),
                ),
                ("CUSTOM_MODE".to_string(), "strict".to_string()),
            ]),
            url: String::new(),
            headers: HashMap::new(),
            enabled: true,
            discovered_tools: Vec::new(),
            last_status: None,
            protocol_version: None,
            server_instructions: None,
            tools_cache_ttl_ms: None,
            preferred_browser_executable: None,
            approved_stdio_fingerprint: None,
            approved_http_fingerprint: None,
            oauth_client_id: None,
            oauth: None,
            mcp_revision: String::new(),
            context_catalog: Default::default(),
        };

        // Confirmation displays 100% of arguments verbatim without truncation, and hides env values.
        validate_stdio_mcp_limits(&server).unwrap();
        let msg = format_stdio_mcp_confirmation_message(&server, "register and allow");
        assert!(msg.contains(&long_arg));
        assert!(msg.contains(tail_flag));
        assert!(!msg.contains('…'));
        assert!(msg.contains("API_TOKEN"));
        assert!(!msg.contains("super-secret-env-value"));

        // Overlong argument lists or control characters are refused fail-closed.
        let mut too_long = server.clone();
        too_long
            .args
            .push("z".repeat(MAX_STDIO_MCP_ARGS_TOTAL_CHARS));
        assert!(validate_stdio_mcp_limits(&too_long).is_err());

        let mut newline_arg = server.clone();
        newline_arg.args.push("safe\n--hidden".to_string());
        assert!(validate_stdio_mcp_limits(&newline_arg).is_err());

        // Minimal inherited env strips unrelated secrets while keeping allowlisted vars,
        // managed Node PATH, and explicit server.env overrides.
        server
            .env
            .insert("HOME".to_string(), "/custom/home".to_string());
        let inherited = vec![
            (
                std::ffi::OsString::from("HOME"),
                std::ffi::OsString::from("/Users/alice"),
            ),
            (
                std::ffi::OsString::from("TMPDIR"),
                std::ffi::OsString::from("/tmp"),
            ),
            (
                std::ffi::OsString::from("SystemRoot"),
                std::ffi::OsString::from(r"C:\Windows"),
            ),
            (
                std::ffi::OsString::from("ComSpec"),
                std::ffi::OsString::from(r"C:\Windows\System32\cmd.exe"),
            ),
            (
                std::ffi::OsString::from("AWS_SECRET_ACCESS_KEY"),
                std::ffi::OsString::from("aws-secret"),
            ),
            (
                std::ffi::OsString::from("GITHUB_TOKEN"),
                std::ffi::OsString::from("ghp_secret"),
            ),
            (
                std::ffi::OsString::from("OPENAI_API_KEY"),
                std::ffi::OsString::from("sk-secret"),
            ),
            (
                std::ffi::OsString::from("LUCID_CONTROL_TOKEN"),
                std::ffi::OsString::from("local-token"),
            ),
        ];
        let search_dirs = vec![
            PathBuf::from("/managed/node/bin"),
            PathBuf::from("/usr/bin"),
        ];
        let env_map: HashMap<String, String> =
            build_stdio_mcp_env(inherited, &server.env, &search_dirs)
                .into_iter()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .collect();

        assert!(!env_map.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert!(!env_map.contains_key("GITHUB_TOKEN"));
        assert!(!env_map.contains_key("OPENAI_API_KEY"));
        assert!(!env_map.contains_key("LUCID_CONTROL_TOKEN"));
        assert_eq!(env_map.get("TMPDIR").map(String::as_str), Some("/tmp"));
        assert_eq!(
            env_map.get("SystemRoot").map(String::as_str),
            Some(r"C:\Windows")
        );
        assert_eq!(
            env_map.get("ComSpec").map(String::as_str),
            Some(r"C:\Windows\System32\cmd.exe")
        );
        // Explicit server.env takes precedence over inherited allowlisted key.
        assert_eq!(
            env_map.get("HOME").map(String::as_str),
            Some("/custom/home")
        );
        assert_eq!(
            env_map.get("API_TOKEN").map(String::as_str),
            Some("super-secret-env-value")
        );
        let path_val = env_map
            .get("PATH")
            .expect("PATH must be set from search_dirs");
        assert!(path_val.contains("/managed/node/bin"));
    }
}
