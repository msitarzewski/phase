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
const MAX_TOOL_OUTPUT_CHARS: usize = 20_000;
const MAX_FETCH_BODY_BYTES: usize = 256 * 1024;
const MAX_LOCAL_FILE_BYTES: u64 = 1024 * 1024;
const MCP_TIMEOUT: Duration = Duration::from_secs(20);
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpDiscoveredTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_object_schema")]
    pub input_schema: serde_json::Value,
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
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub discovered_tools: Vec<McpDiscoveredTool>,
    #[serde(default)]
    pub last_status: Option<String>,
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
pub struct ToolsHubSnapshot {
    pub state: ToolsHubState,
    pub tor_active: bool,
    pub mcp_locked_by_tor: bool,
    pub active_tool_definitions: Vec<ActiveToolSpec>,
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
    pub command: String,
    pub args: Vec<String>,
    pub env_keys: Vec<String>,
    pub env: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolExecutionResult {
    pub ok: bool,
    pub output: String,
    pub source: String,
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

fn truncate_output(text: &str) -> String {
    if text.chars().count() <= MAX_TOOL_OUTPUT_CHARS {
        return text.to_string();
    }
    let mut out: String = text.chars().take(MAX_TOOL_OUTPUT_CHARS).collect();
    out.push_str("\n\n[Output truncated to fit context budget]");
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
                tools.push(ActiveToolSpec {
                    name: wire_name.clone(),
                    display_name: format!("{} ({})", tool.name, server.name),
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
    Ok(ToolsHubSnapshot {
        state,
        tor_active,
        mcp_locked_by_tor: tor_active,
        active_tool_definitions,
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
// Stdio MCP JSON-RPC 2.0 Client (zero external MCP dependencies)
// ---------------------------------------------------------------------------

async fn mcp_jsonrpc_exchange(
    server: &McpServerConfig,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value> {
    if server.command.trim().is_empty() {
        bail!("MCP server command is empty.");
    }
    let mut cmd = Command::new(server.command.trim());
    cmd.args(&server.args)
        .envs(&server.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("Failed to launch MCP server '{}'", server.command))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("MCP server stdin unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("MCP server stdout unavailable"))?;
    let mut reader = BufReader::new(stdout);

    let result = timeout(MCP_TIMEOUT, async {
        // 1. Initialize handshake
        let init_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "LUCID Desktop", "version": "0.2.0" }
            }
        });
        write_jsonrpc_line(&mut stdin, &init_req).await?;
        let _init_resp = read_jsonrpc_response(&mut reader, 1).await?;

        // 2. Initialized notification
        let notif = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        write_jsonrpc_line(&mut stdin, &notif).await?;

        // 3. Actual request (tools/list or tools/call)
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": method,
            "params": params
        });
        write_jsonrpc_line(&mut stdin, &req).await?;
        read_jsonrpc_response(&mut reader, 2).await
    })
    .await;

    let _ = child.kill().await;
    let _ = child.wait().await;

    match result {
        Ok(inner) => inner,
        Err(_) => bail!("MCP server '{}' timed out after 20s.", server.name),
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
    reader: &mut BufReader<tokio::process::ChildStdout>,
    expected_id: u64,
) -> Result<serde_json::Value> {
    let mut line = String::new();
    for _ in 0..128 {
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
        if value.get("id").and_then(serde_json::Value::as_u64) == Some(expected_id) {
            if let Some(err) = value.get("error") {
                let msg = err
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("MCP server returned an error");
                bail!("{msg}");
            }
            return Ok(value
                .get("result")
                .cloned()
                .unwrap_or(serde_json::Value::Null));
        }
    }
    bail!("MCP server did not return a matching JSON-RPC response.");
}

async fn probe_mcp_server_tools(server: &McpServerConfig) -> Result<Vec<McpDiscoveredTool>> {
    let result = mcp_jsonrpc_exchange(server, "tools/list", serde_json::json!({})).await?;
    let list = result
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow!("MCP server did not return a tools array."))?;
    let mut out = Vec::new();
    for item in list.iter().take(64) {
        let Some(name) = item.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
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
        out.push(McpDiscoveredTool {
            name: name.to_string(),
            description,
            input_schema,
            enabled: true,
        });
    }
    Ok(out)
}

async fn call_mcp_server_tool(
    server: &McpServerConfig,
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
    match mcp_jsonrpc_exchange(server, "tools/call", params).await {
        Ok(result) => {
            let is_error = result
                .get("isError")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let mut text_parts = Vec::new();
            if let Some(items) = result.get("content").and_then(serde_json::Value::as_array) {
                for item in items {
                    if let Some(text) = item.get("text").and_then(serde_json::Value::as_str) {
                        text_parts.push(text.to_string());
                    }
                }
            }
            let output = if !text_parts.is_empty() {
                text_parts.join("\n")
            } else {
                serde_json::to_string_pretty(&result).unwrap_or_default()
            };
            ToolExecutionResult {
                ok: !is_error,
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
            command: command.to_string(),
            args,
            env_keys,
            env,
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
    if server.name.trim().is_empty() || server.command.trim().is_empty() {
        return Err("Server name and command are required.".to_string());
    }
    if server.id.trim().is_empty() {
        server.id = Uuid::new_v4().to_string();
    }
    let mut state = load_tools_state(&ctrl.state_dir);
    if let Some(existing) = state.mcp_servers.iter_mut().find(|s| s.id == server.id) {
        *existing = server;
    } else {
        state.mcp_servers.push(server);
    }
    save_tools_state(&ctrl.state_dir, &state).map_err(|e| e.to_string())?;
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
    match probe_mcp_server_tools(&target).await {
        Ok(tools) => {
            let prev_disabled: HashMap<String, bool> = target
                .discovered_tools
                .iter()
                .map(|t| (t.name.clone(), t.enabled))
                .collect();
            let merged: Vec<McpDiscoveredTool> = tools
                .into_iter()
                .map(|mut t| {
                    if let Some(&was_enabled) = prev_disabled.get(&t.name) {
                        t.enabled = was_enabled;
                    }
                    t
                })
                .collect();
            state.mcp_servers[idx].last_status =
                Some(format!("Connected · {} tools", merged.len()));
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

    match tool_name.as_str() {
        "date_time" if state.builtins.date_time => Ok(run_date_time()),
        "calculate" if state.builtins.calculate => Ok(run_calculate(&arguments)),
        "web_search" if state.builtins.web_search => {
            Ok(run_web_search(&arguments, tor_proxy).await)
        }
        "web_fetch" if state.builtins.web_fetch => Ok(run_web_fetch(&arguments, tor_proxy).await),
        "list_local_folder" if state.builtins.local_files => Ok(run_list_local_folder(
            &arguments,
            &state.builtins.allowed_folders,
        )),
        "read_local_file" if state.builtins.local_files => Ok(run_read_local_file(
            &arguments,
            &state.builtins.allowed_folders,
        )),
        _ => {
            if tor_proxy.is_some() {
                return Ok(ToolExecutionResult {
                    ok: false,
                    output: "External MCP tools are disabled in Tor / TailsOS mode.".to_string(),
                    source: "Security Gate".to_string(),
                });
            }
            for server in &state.mcp_servers {
                if !server.enabled {
                    continue;
                }
                for tool in &server.discovered_tools {
                    if tool.enabled && mcp_tool_wire_name(server, &tool.name) == tool_name {
                        return Ok(call_mcp_server_tool(server, &tool.name, &arguments).await);
                    }
                }
            }
            Ok(ToolExecutionResult {
                ok: false,
                output: format!("Tool '{tool_name}' is not enabled."),
                source: "Tools Hub".to_string(),
            })
        }
    }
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
}
