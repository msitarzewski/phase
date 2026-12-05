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

use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{State, WebviewWindow};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::timeout;
use url::Url;
use uuid::Uuid;

#[cfg(windows)]
use super::CREATE_NO_WINDOW;
use super::{configured_tor_socks5_proxy, require_main_window, write_private_file, AppController};

const TOOLS_STATE_FILE: &str = "tools-hub.json";
const MANAGED_RUNTIMES_JSON: &str = include_str!("../managed-runtimes.json");
const MAX_MANAGED_NODE_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_TOOL_OUTPUT_CHARS: usize = 48_000;
const MAX_FETCH_BODY_BYTES: usize = 256 * 1024;
const MAX_LOCAL_FILE_BYTES: u64 = 1024 * 1024;
/// Startup / `tools/list` timeout allows cold `npx -y` package download on
/// first enable (e.g. Google's `chrome-devtools-mcp`).
const MCP_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const MCP_CALL_TIMEOUT: Duration = Duration::from_secs(30);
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
const MCP_MAX_LIST_PAGES: usize = 16;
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

pub(crate) fn load_tools_state(state_dir: &Path) -> ToolsHubState {
    let path = state_path(state_dir);
    fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<ToolsHubState>(&bytes).ok())
        .unwrap_or_default()
}

pub(crate) fn save_tools_state(state_dir: &Path, state: &ToolsHubState) -> Result<()> {
    let encoded = serde_json::to_vec_pretty(state).context("serialize tools hub state")?;
    write_private_file(&state_path(state_dir), &encoded)
}

fn tor_proxy_addr() -> Result<Option<std::net::SocketAddr>> {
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

fn mcp_tool_wire_name(server: &McpServerConfig, tool_name: &str) -> String {
    let server_slug = slugify_name(&server.name);
    let clean_tool: String = tool_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    format!("mcp__{server_slug}__{clean_tool}")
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

fn snapshot_for(state_dir: &Path) -> Result<ToolsHubSnapshot> {
    let tor_active = tor_proxy_addr()?.is_some();
    let state = load_tools_state(state_dir);
    let active_tool_definitions = build_active_tool_specs(&state, tor_active);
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
                ok: true,
                output: formatted,
                source: "Built-in".to_string(),
            }
        }
        Err(err) => ToolExecutionResult {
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
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Shared CGNAT 100.64.0.0/10
        || (ip.octets()[0] == 100 && (ip.octets()[1] & 0b1100_0000) == 64)
}

fn is_forbidden_v6(ip: Ipv6Addr) -> bool {
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (ip.segments()[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
        || (ip.segments()[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
        || ip.to_ipv4_mapped().is_some_and(is_forbidden_v4)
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
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("URL must include a hostname."))?
        .to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".lan")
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

fn build_web_client(tor_proxy: Option<std::net::SocketAddr>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(WEB_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(4))
        .user_agent("Mozilla/5.0 (compatible; LUCID-Desktop/0.2)");
    if let Some(proxy_addr) = tor_proxy {
        // socks5h forces DNS resolution inside Tor (zero local DNS leaks).
        let proxy_url = format!("socks5h://{proxy_addr}");
        let proxy = reqwest::Proxy::all(&proxy_url).context("configure Tor SOCKS5h proxy")?;
        builder = builder.proxy(proxy);
    }
    builder.build().context("build outbound web HTTP client")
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

        let next_chunk_end = (tag_end + close_rel + 1200).min(html.len());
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

    let client = match build_web_client(tor_proxy) {
        Ok(c) => c,
        Err(err) => {
            return ToolExecutionResult {
                ok: false,
                output: err.to_string(),
                source,
            };
        }
    };

    let endpoints: &[&str] = if tor_proxy.is_some() {
        &[DDG_ONION_HTML_URL, DDG_CLEARNET_HTML_URL]
    } else {
        &[DDG_CLEARNET_HTML_URL]
    };

    let mut last_error = String::new();
    for endpoint in endpoints {
        let resp = client.get(*endpoint).query(&[("q", query)]).send().await;
        match resp {
            Ok(response) if response.status().is_success() => {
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
                    ok: true,
                    output: truncate_output(formatted.trim()),
                    source,
                };
            }
            Ok(response) => {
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
                ok: false,
                output: err.to_string(),
                source,
            };
        }
    };
    let client = match build_web_client(tor_proxy) {
        Ok(c) => c,
        Err(err) => {
            return ToolExecutionResult {
                ok: false,
                output: err.to_string(),
                source,
            };
        }
    };
    match client.get(url.clone()).send().await {
        Ok(resp) if resp.status().is_success() => {
            let final_url = resp.url().clone();
            if let Err(err) = validate_outbound_web_url(final_url.as_str(), tor_proxy.is_some()) {
                return ToolExecutionResult {
                    ok: false,
                    output: format!("Blocked redirect target: {err}"),
                    source,
                };
            }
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
                        ok: true,
                        output: format!("Source: {final_url}\n\n{extracted}"),
                        source,
                    }
                }
                Err(err) => ToolExecutionResult {
                    ok: false,
                    output: err.to_string(),
                    source,
                },
            }
        }
        Ok(resp) => ToolExecutionResult {
            ok: false,
            output: format!("HTTP {} fetching {}", resp.status().as_u16(), url),
            source,
        },
        Err(err) => ToolExecutionResult {
            ok: false,
            output: format!("Fetch failed: {err}"),
            source,
        },
    }
}

fn resolve_approved_path(requested: &str, allowed_folders: &[String]) -> Result<PathBuf> {
    if allowed_folders.is_empty() {
        bail!("No local folders have been approved in Tools.");
    }
    let candidate = PathBuf::from(requested.trim());
    let canonical = fs::canonicalize(&candidate).context("Path does not exist")?;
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
                ok: false,
                output: "No local folders have been approved yet.".to_string(),
                source,
            };
        }
        return ToolExecutionResult {
            ok: true,
            output: format!("Approved folders:\n{}", allowed_folders.join("\n")),
            source,
        };
    };

    let target = match resolve_approved_path(path_str, allowed_folders) {
        Ok(p) => p,
        Err(err) => {
            return ToolExecutionResult {
                ok: false,
                output: err.to_string(),
                source,
            };
        }
    };
    let Ok(entries) = fs::read_dir(&target) else {
        return ToolExecutionResult {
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
) -> ToolExecutionResult {
    let source = "Built-in · Files".to_string();
    let requested = args
        .get("path")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let target = match resolve_approved_path(requested, allowed_folders) {
        Ok(p) => p,
        Err(err) => {
            return ToolExecutionResult {
                ok: false,
                output: err.to_string(),
                source,
            };
        }
    };
    let Ok(meta) = fs::metadata(&target) else {
        return ToolExecutionResult {
            ok: false,
            output: "Could not inspect file.".to_string(),
            source,
        };
    };
    if !meta.is_file() {
        return ToolExecutionResult {
            ok: false,
            output: "Path is not a regular file.".to_string(),
            source,
        };
    }
    if meta.len() > MAX_LOCAL_FILE_BYTES {
        return ToolExecutionResult {
            ok: false,
            output: "File exceeds the 1 MiB read limit.".to_string(),
            source,
        };
    }
    match fs::read(&target) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => ToolExecutionResult {
                ok: true,
                output: truncate_output(&text),
                source,
            },
            Err(_) => ToolExecutionResult {
                ok: false,
                output: "File is binary (only UTF-8 text files can be read).".to_string(),
                source,
            },
        },
        Err(err) => ToolExecutionResult {
            ok: false,
            output: format!("Failed to read file: {err}"),
            source,
        },
    }
}

// ---------------------------------------------------------------------------
// Dual-Era MCP 2026-07-28 + Legacy JSON-RPC 2.0 Client (Stdio & Streamable HTTP)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct JsonRpcError {
    code: i64,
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

struct McpProbeResult {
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
        "io.modelcontextprotocol/clientCapabilities": {},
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

fn mcp_server_fingerprint(server: &McpServerConfig) -> String {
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
    })
    .to_string()
}

fn validate_mcp_http_url(raw: &str) -> Result<Url> {
    let parsed = Url::parse(raw.trim()).context("MCP Streamable HTTP URL is invalid.")?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => bail!("MCP HTTP endpoint must use http:// or https:// (got '{other}')."),
    }
    if parsed.host_str().unwrap_or_default().is_empty() {
        bail!("MCP HTTP endpoint must include a host.");
    }
    Ok(parsed)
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

fn spawn_raw_stdio_child(
    server: &McpServerConfig,
    state_dir: Option<&Path>,
) -> Result<RawStdioChild> {
    let raw_cmd = server.command.trim();
    if raw_cmd.is_empty() {
        bail!("MCP server command is empty.");
    }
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

    let mut cmd = Command::new(&resolved_program);
    cmd.args(&resolved_args)
        .envs(&server.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let has_custom_path = server.env.keys().any(|k| k.eq_ignore_ascii_case("PATH"));
    if !has_custom_path {
        if let Ok(path) = std::env::join_paths(&search_dirs) {
            cmd.env("PATH", path);
        }
    }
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
    if let Some(stderr) = child.stderr.take() {
        let sink = Arc::clone(&stderr_tail);
        tokio::spawn(async move {
            let mut err_reader = BufReader::new(stderr);
            let mut line = String::new();
            while let Ok(n) = err_reader.read_line(&mut line).await {
                if n == 0 {
                    break;
                }
                let mut guard = sink.lock().await;
                guard.push_str(&line);
                if guard.len() > MCP_MAX_STDERR_CAPTURE_BYTES {
                    let excess = guard.len() - MCP_MAX_STDERR_CAPTURE_BYTES;
                    let mut cut = excess;
                    while cut < guard.len() && !guard.is_char_boundary(cut) {
                        cut += 1;
                    }
                    guard.drain(..cut);
                }
                line.clear();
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

struct McpHttpRequest<'a> {
    url: &'a Url,
    server_headers: &'a HashMap<String, String>,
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
        server_headers,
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

    // MCP 2026-07-28 Header Mirroring: mirror `params.name` into `Mcp-Name`
    // whenever present (e.g. `tools/call`, `prompts/get`) so gateways can route
    // without body parsing and servers validate strictly (-32020 HeaderMismatch).
    if let Some(target_name) = params
        .get("name")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        req = req.header("Mcp-Name", target_name);
    }
    if let Some(sid) = session_id.filter(|s| !s.trim().is_empty()) {
        req = req.header("Mcp-Session-Id", sid);
    }
    for (k, v) in server_headers {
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

    let resp = req.json(&body).send().await.with_context(|| {
        format!(
            "Failed to reach MCP Streamable HTTP endpoint '{}'",
            url.as_str()
        )
    })?;

    let status = resp.status();
    let returned_session = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let www_auth = resp
        .headers()
        .get(reqwest::header::WWW_AUTHENTICATE)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);

    let text = resp.text().await.unwrap_or_default();

    if status == reqwest::StatusCode::ACCEPTED || (req_id.is_none() && status.is_success()) {
        return Ok((None, returned_session));
    }

    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        let hint = www_auth.map(|h| format!(" ({h})")).unwrap_or_default();
        bail!(
            "MCP HTTP server returned {} — add an Authorization header in server settings{hint}.",
            status
        );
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
    request_timeout: Duration,
) -> Result<HttpMcpNegotiation> {
    let fingerprint = mcp_server_fingerprint(server);
    let discover_params = attach_mcp_meta(serde_json::json!({}), MCP_PROTOCOL_VERSION_LATEST);
    match send_mcp_http_post(
        client,
        McpHttpRequest {
            url,
            server_headers: &server.headers,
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
                    server_headers: &server.headers,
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
            let _ = send_mcp_http_post(
                client,
                McpHttpRequest {
                    url,
                    server_headers: &server.headers,
                    protocol_version: &negotiated,
                    session_id: session_id.as_deref(),
                    method: "notifications/initialized",
                    params: &serde_json::json!({}),
                    req_id: None,
                    request_timeout,
                },
            )
            .await;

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
    method: &str,
    params: serde_json::Value,
    request_timeout: Duration,
) -> Result<(serde_json::Value, String, Option<String>)> {
    let url = validate_mcp_http_url(&server.url)?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()
        .context("build MCP HTTP client")?;
    let server_key = if server.id.trim().is_empty() {
        format!("ephemeral:{}", server.name)
    } else {
        server.id.clone()
    };
    let fingerprint = mcp_server_fingerprint(server);

    for attempt in 0..2 {
        let cached = {
            let mut pool = mcp_http_pool().lock().await;
            pool.remove(&server_key)
        };
        let mut state = match cached {
            Some(s) if s.fingerprint == fingerprint => s,
            _ => negotiate_mcp_http(&client, &url, server, request_timeout).await?,
        };

        let id = state.next_id;
        state.next_id = state.next_id.saturating_add(1);
        let req_params = attach_mcp_meta(params.clone(), &state.protocol_version);

        match send_mcp_http_post(
            &client,
            McpHttpRequest {
                url: &url,
                server_headers: &server.headers,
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

async fn mcp_jsonrpc_exchange(
    server: &McpServerConfig,
    state_dir: Option<&Path>,
    method: &str,
    params: serde_json::Value,
    request_timeout: Duration,
) -> Result<(serde_json::Value, String, Option<String>)> {
    match server.transport {
        McpTransport::Stdio => {
            mcp_stdio_exchange(server, state_dir, method, params, request_timeout).await
        }
        McpTransport::Http => mcp_http_exchange(server, method, params, request_timeout).await,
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
    let mut line = String::new();
    for _ in 0..2048 {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            bail!("MCP server closed stdout before replying.");
        }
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
/// `audio`, `resource_link`, embedded `resource`), `structuredContent`, and
/// `2026-07-28` MRTR `resultType: "input_required"`.
fn format_mcp_tool_result(result: &serde_json::Value) -> (bool, String) {
    let is_error = result
        .get("isError")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    if result.get("resultType").and_then(serde_json::Value::as_str) == Some("input_required") {
        let reqs = result
            .get("inputRequests")
            .map(|v| serde_json::to_string_pretty(v).unwrap_or_default())
            .unwrap_or_else(|| "{}".to_string());
        return (
            false,
            format!("[MCP server requested additional user input (input_required)]\n{reqs}"),
        );
    }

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

async fn call_mcp_server_tool(
    server: &McpServerConfig,
    state_dir: Option<&Path>,
    tool_name: &str,
    arguments: &serde_json::Value,
) -> ToolExecutionResult {
    let source = format!("MCP · {}", server.name);
    let params = serde_json::json!({
        "name": tool_name,
        "arguments": if arguments.is_object() {
            arguments.clone()
        } else {
            serde_json::json!({})
        }
    });
    match mcp_jsonrpc_exchange(server, state_dir, "tools/call", params, MCP_CALL_TIMEOUT).await {
        Ok((result, _, _)) => {
            let (ok, output) = format_mcp_tool_result(&result);
            ToolExecutionResult {
                ok,
                output: truncate_output(&output),
                source,
            }
        }
        Err(err) => ToolExecutionResult {
            ok: false,
            output: err.to_string(),
            source,
        },
    }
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

fn apply_tool_approvals_patch(state: &mut ToolsHubState, patch: ToolApprovalsPatch) {
    if let Some(list) = patch.always_allowed_tools {
        let mut deduped = Vec::new();
        for item in list {
            if let Some(clean) = sanitize_tool_name(&item) {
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
        if let Some(clean) = sanitize_tool_name(&add) {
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

#[tauri::command]
pub async fn update_builtin_tools(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    builtins: BuiltinToolsConfig,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    let mut state = load_tools_state(&ctrl.state_dir);
    state.builtins = builtins;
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
    let mut state = load_tools_state(&ctrl.state_dir);
    state.skills.retain(|s| s.id != skill_id);
    save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn import_skill_file(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    path: String,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    let file_path = PathBuf::from(path.trim());
    let meta = fs::metadata(&file_path).map_err(|_| "Skill file not found.".to_string())?;
    if !meta.is_file() || meta.len() > 256 * 1024 {
        return Err("Skill file must be a Markdown file under 256 KiB.".to_string());
    }
    let raw = fs::read_to_string(&file_path)
        .map_err(|_| "Skill file must be valid UTF-8 text.".to_string())?;
    let hint = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("skill");
    let skill = parse_skill_markdown(hint, &raw);
    let mut state = load_tools_state(&ctrl.state_dir);
    state.skills.push(skill);
    save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn save_mcp_server(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    mut server: McpServerConfig,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    if server.name.trim().is_empty() {
        return Err("Server name is required.".to_string());
    }
    match server.transport {
        McpTransport::Stdio => {
            if server.command.trim().is_empty() {
                return Err("Server command is required for stdio MCP servers.".to_string());
            }
            normalize_browser_executable_args(&mut server.args);
        }
        McpTransport::Http => {
            validate_mcp_http_url(&server.url).map_err(|e| e.to_string())?;
        }
    }
    if server.id.trim().is_empty() {
        server.id = Uuid::new_v4().to_string();
    }
    let server_id = server.id.clone();
    let new_fingerprint = mcp_server_fingerprint(&server);
    let mut state = load_tools_state(&ctrl.state_dir);
    let config_changed = state
        .mcp_servers
        .iter()
        .find(|s| s.id == server.id)
        .map(|existing| mcp_server_fingerprint(existing) != new_fingerprint)
        .unwrap_or(false);
    let should_close = !server.enabled || config_changed;
    if let Some(existing) = state.mcp_servers.iter_mut().find(|s| s.id == server.id) {
        *existing = server;
    } else {
        state.mcp_servers.push(server);
    }
    save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
    if should_close {
        close_mcp_session(&server_id).await;
    }
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_mcp_server(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    server_id: String,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    let mut state = load_tools_state(&ctrl.state_dir);
    state.mcp_servers.retain(|s| s.id != server_id);
    save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
    close_mcp_session(&server_id).await;
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn test_mcp_server(
    window: WebviewWindow,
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
    let mut state = load_tools_state(&ctrl.state_dir);
    let idx = state
        .mcp_servers
        .iter()
        .position(|s| s.id == server_id)
        .ok_or_else(|| "MCP server not found.".to_string())?;
    let target = state.mcp_servers[idx].clone();
    match probe_mcp_server_tools(&target, Some(&ctrl.state_dir)).await {
        Ok(probe) => {
            let prev_disabled: HashMap<String, bool> = target
                .discovered_tools
                .iter()
                .map(|t| (t.name.clone(), t.enabled))
                .collect();
            let merged: Vec<McpDiscoveredTool> = probe
                .tools
                .into_iter()
                .map(|mut t| {
                    if let Some(&was_enabled) = prev_disabled.get(&t.name) {
                        t.enabled = was_enabled;
                    }
                    t
                })
                .collect();
            let enabled_count = merged.iter().filter(|t| t.enabled).count();
            state.mcp_servers[idx].last_status = Some(format!(
                "Connected · {enabled_count}/{} tools · MCP {}",
                merged.len(),
                probe.protocol_version
            ));
            state.mcp_servers[idx].protocol_version = Some(probe.protocol_version);
            state.mcp_servers[idx].server_instructions = probe.server_instructions;
            state.mcp_servers[idx].tools_cache_ttl_ms = probe.cache_ttl_ms;
            state.mcp_servers[idx].discovered_tools = merged;
            save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
            snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
        }
        Err(err) => {
            state.mcp_servers[idx].last_status = Some(format!("Error: {err}"));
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
    let host = parsed.host_str().unwrap_or_default();
    let is_loopback = host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || host == "::1"
        || host == "[::1]";
    if !is_loopback {
        bail!("For safety, CDP auto-launch only allows loopback URLs (127.0.0.1 or localhost).");
    }
    let port = parsed.port().unwrap_or(9222);
    Ok((format!("{}://{}:{port}", parsed.scheme(), host), port))
}

async fn is_cdp_endpoint_ready(base_url: &str) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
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
        format!("--remote-debugging-port={port}"),
        format!("--user-data-dir={}", profile_dir.to_string_lossy()),
        "--remote-allow-origins=*".to_string(),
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

async fn ensure_chromium_cdp_browser_running(
    state_dir: &Path,
    preferred_executable: Option<&str>,
    cdp_url: &str,
) -> Result<BrowserLaunchOutcome> {
    let (base_url, port) = parse_loopback_cdp_port(cdp_url)?;
    let detected = detect_installed_chromium_browsers();

    let requested_exec = preferred_executable
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let mut effective_exec = requested_exec
        .clone()
        .or_else(|| detected.first().map(|b| b.executable_path.clone()));

    if let Some(ref mut path) = effective_exec {
        let mut pair = vec!["--executablePath".to_string(), path.clone()];
        normalize_browser_executable_args(&mut pair);
        *path = pair.remove(1);
    }

    let browser_name = effective_exec
        .as_deref()
        .and_then(|p| {
            detected
                .iter()
                .find(|b| b.executable_path == p)
                .map(|b| b.name.clone())
        })
        .or_else(|| {
            effective_exec.as_deref().and_then(|p| {
                Path::new(p)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(ToString::to_string)
            })
        })
        .unwrap_or_else(|| "Chromium".to_string());

    let slug = effective_exec
        .as_deref()
        .map(browser_profile_slug)
        .unwrap_or_else(|| "chromium".to_string());
    let profile_dir = state_dir.join("browser-profile").join(&slug);

    // 1. Reuse any browser already listening on the target loopback CDP port.
    if is_cdp_endpoint_ready(&base_url).await {
        return Ok(BrowserLaunchOutcome {
            already_running: true,
            browser_name,
            cdp_url: base_url,
            profile_dir: profile_dir.to_string_lossy().into_owned(),
        });
    }

    let exec_path = effective_exec.ok_or_else(|| {
        anyhow!("No Chromium browser (Chrome, Edge, Brave, Vivaldi, or Chromium) was found. Install one or select a custom binary.")
    })?;
    if !Path::new(&exec_path).exists() {
        bail!("Selected browser executable was not found: {exec_path}");
    }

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
    ensure_chromium_cdp_browser_running(&ctrl.state_dir, executable_path.as_deref(), url)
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

#[tauri::command]
pub async fn execute_chat_tool(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    tool_name: String,
    arguments: serde_json::Value,
) -> Result<ToolExecutionResult, String> {
    require_main_window(&window)?;
    let tor_proxy = tor_proxy_addr().map_err(|e| e.to_string())?;
    let state = load_tools_state(&ctrl.state_dir);
    let ctx_size = ctrl.prefs.lock().await.llama_ctx_size;

    let mut result = match tool_name.as_str() {
        "date_time" if state.builtins.date_time => run_date_time(),
        "calculate" if state.builtins.calculate => run_calculate(&arguments),
        "web_search" if state.builtins.web_search => run_web_search(&arguments, tor_proxy).await,
        "web_fetch" if state.builtins.web_fetch => run_web_fetch(&arguments, tor_proxy).await,
        "list_local_folder" if state.builtins.local_files => {
            run_list_local_folder(&arguments, &state.builtins.allowed_folders)
        }
        "read_local_file" if state.builtins.local_files => {
            run_read_local_file(&arguments, &state.builtins.allowed_folders)
        }
        _ => {
            if tor_proxy.is_some() {
                ToolExecutionResult {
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
                                call_mcp_server_tool(
                                    server,
                                    Some(&ctrl.state_dir),
                                    &tool.name,
                                    &arguments,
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
    fn mcp_2026_call_tool_result_formats_all_content_types_and_mrtr() {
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

        let mrtr = serde_json::json!({
            "resultType": "input_required",
            "inputRequests": { "confirm": { "type": "boolean" } }
        });
        let (mrtr_ok, mrtr_out) = format_mcp_tool_result(&mrtr);
        assert!(!mrtr_ok);
        assert!(mrtr_out.contains("input_required"));
        assert!(mrtr_out.contains("confirm"));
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
        assert!(args.iter().any(|a| a == "--remote-debugging-port=9222"));
        assert!(args.iter().any(|a| a.starts_with("--user-data-dir=")));
        assert!(args.iter().any(|a| a == "--disable-sync"));
        assert!(args.iter().any(|a| a == "--hide-crash-restore-bubble"));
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
        };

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

        let call_res = call_mcp_server_tool(&server, None, "echo", &serde_json::json!({})).await;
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
}
