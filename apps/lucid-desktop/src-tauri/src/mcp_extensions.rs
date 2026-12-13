// SPDX-License-Identifier: AGPL-3.0-or-later

//! MCP `2026-07-28` Resources and Prompts for LUCID Desktop.
//!
//! Discovery (`resources/list`, `resources/templates/list`, `prompts/list`)
//! runs right after `tools/list` whenever an MCP server is tested in Tools
//! Hub. It reuses the same transport exchange as tools (stdio or Streamable
//! HTTP, with the `_meta` envelope and `Mcp-Method` / `Mcp-Name` header
//! mirroring), skips methods a tools-only server answers with `-32601`, and
//! caches bounded summaries on [`McpServerConfig`]. The cache is Rust-owned:
//! a WebView save never replaces it.
//!
//! Reads (`resources/read`, `prompts/get`) are explicit operator actions from
//! the chat composer. Each one is gated here before anything leaves:
//! - Tor / TailsOS mode refuses every MCP server, exactly like MCP tools.
//! - The server must be enabled and still natively approved (stdio executable
//!   or HTTP endpoint fingerprint).
//! - URIs, prompt names and arguments are validated and bounded.
//! - Results are flattened to text: binary blobs are summarized and never
//!   passed on, and the text is capped at [`MCP_MAX_CONTEXT_TEXT_BYTES`].
//!
//! The WebView keeps MCP context out of Public Pool chats (`mcpContext.ts`).

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{State, WebviewWindow};

use crate::tools_hub::{
    is_http_mcp_approved, is_stdio_mcp_approved, load_tools_state, mcp_jsonrpc_exchange,
    mcp_server_fingerprint, tor_proxy_addr, JsonRpcError, McpServerConfig, McpTransport,
    ToolsHubState, MCP_CALL_TIMEOUT, MCP_MAX_LIST_PAGES,
};
use crate::{require_main_window, AppController};

const MCP_ERR_METHOD_NOT_FOUND: i64 = -32601;
/// Largest formatted text one resource read or prompt hands to the chat.
pub(crate) const MCP_MAX_CONTEXT_TEXT_BYTES: usize = 64 * 1024;
const MCP_MAX_DISCOVERED_RESOURCES: usize = 256;
const MCP_MAX_DISCOVERED_RESOURCE_TEMPLATES: usize = 64;
const MCP_MAX_DISCOVERED_PROMPTS: usize = 128;
const MCP_MAX_PROMPT_ARGUMENTS: usize = 16;
const MCP_MAX_URI_BYTES: usize = 2_048;
const MCP_MAX_NAME_BYTES: usize = 256;
const MCP_MAX_ARGUMENT_VALUE_BYTES: usize = 8 * 1024;
const MCP_MAX_LABEL_CHARS: usize = 200;
const MCP_MAX_DESCRIPTION_CHARS: usize = 1_000;
const MCP_MAX_MIME_CHARS: usize = 128;
const MCP_MAX_CURSOR_BYTES: usize = 4_096;
const MCP_MAX_CONTENT_ITEMS: usize = 64;
/// Room kept under the cap for the truncation notice.
const MCP_TRUNCATION_NOTICE_RESERVE: usize = 160;
/// Discovery follows `tools/list`, so the server is already up.
const MCP_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
const MCP_HEADER_BASE64_PREFIX: &str = "=?base64?";
const MCP_HEADER_BASE64_SUFFIX: &str = "?=";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResourceSummary {
    pub uri: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResourceTemplateSummary {
    pub uri_template: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptArgument {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptSummary {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub arguments: Vec<McpPromptArgument>,
}

/// Resources, resource templates and prompts a server offered at its last
/// successful Test & Discover. Flattened into [`McpServerConfig`], so stored
/// state and the WebView see `discovered_resources`,
/// `discovered_resource_templates` and `discovered_prompts` beside
/// `discovered_tools`; older state files without them load as empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpContextCatalog {
    #[serde(default)]
    pub discovered_resources: Vec<McpResourceSummary>,
    #[serde(default)]
    pub discovered_resource_templates: Vec<McpResourceTemplateSummary>,
    #[serde(default)]
    pub discovered_prompts: Vec<McpPromptSummary>,
}

/// One discovery pass. `None` means that list failed for a reason other than
/// `-32601`, so the previously cached list is kept.
#[derive(Debug, Default)]
pub(crate) struct McpCatalogProbe {
    resources: Option<Vec<McpResourceSummary>>,
    templates: Option<Vec<McpResourceTemplateSummary>>,
    prompts: Option<Vec<McpPromptSummary>>,
    /// Set when any list call was answered. Test & Discover uses it to accept
    /// a server that offers resources or prompts but no tools.
    pub(crate) session: Option<McpListSession>,
}

/// What a server reported about its session while answering a list call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpListSession {
    pub(crate) protocol_version: String,
    pub(crate) server_instructions: Option<String>,
}

impl McpCatalogProbe {
    pub(crate) fn apply_to(self, server: &mut McpServerConfig) {
        let catalog = &mut server.context_catalog;
        if let Some(resources) = self.resources {
            catalog.discovered_resources = resources;
        }
        if let Some(templates) = self.templates {
            catalog.discovered_resource_templates = templates;
        }
        if let Some(prompts) = self.prompts {
            catalog.discovered_prompts = prompts;
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct McpResourceReadResult {
    pub server_id: String,
    pub server_name: String,
    pub uri: String,
    /// Title or name from discovery, else the URI.
    pub label: String,
    pub mime_type: Option<String>,
    /// Formatted text for the model, at most [`MCP_MAX_CONTEXT_TEXT_BYTES`].
    pub text: String,
    pub byte_len: usize,
    /// Size of the formatted text before the cap.
    pub original_byte_len: usize,
    pub truncated: bool,
    /// Binary content items summarized instead of passed on.
    pub omitted_binary: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpPromptGetResult {
    pub server_id: String,
    pub server_name: String,
    pub name: String,
    /// Title from discovery, else the prompt name.
    pub label: String,
    pub description: Option<String>,
    /// Formatted text for the model, at most [`MCP_MAX_CONTEXT_TEXT_BYTES`].
    pub text: String,
    pub byte_len: usize,
    pub original_byte_len: usize,
    pub truncated: bool,
    pub omitted_binary: usize,
    pub message_count: usize,
}

struct FormattedContext {
    text: String,
    original_byte_len: usize,
    truncated: bool,
    omitted_binary: usize,
}

// ---------------------------------------------------------------------------
// Header mirroring (Streamable HTTP)
// ---------------------------------------------------------------------------

/// The `Mcp-Name` header value for a request: `params.name` on `tools/call`
/// and `prompts/get`, `params.uri` on `resources/read`, and none otherwise.
pub(crate) fn mcp_name_header_value(method: &str, params: &Value) -> Option<String> {
    let field = match method {
        "tools/call" | "prompts/get" => "name",
        "resources/read" => "uri",
        _ => return None,
    };
    params
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(encode_mcp_header_value)
}

/// A value that is not plain printable ASCII, has leading or trailing
/// whitespace, or already looks like the sentinel is sent as
/// `=?base64?{standard Base64 of its UTF-8}?=`, per the 2026-07-28 transport.
pub(crate) fn encode_mcp_header_value(raw: &str) -> String {
    let plain = raw.bytes().all(|b| (0x20..0x7f).contains(&b))
        && !raw.starts_with([' ', '\t'])
        && !raw.ends_with([' ', '\t']);
    let looks_encoded =
        raw.starts_with(MCP_HEADER_BASE64_PREFIX) && raw.ends_with(MCP_HEADER_BASE64_SUFFIX);
    if plain && !looks_encoded {
        raw.to_string()
    } else {
        format!(
            "{MCP_HEADER_BASE64_PREFIX}{}{MCP_HEADER_BASE64_SUFFIX}",
            STANDARD.encode(raw.as_bytes())
        )
    }
}

// ---------------------------------------------------------------------------
// Validation and display hygiene
// ---------------------------------------------------------------------------

/// Bidi overrides, zero-width, tag and other invisible format characters.
fn is_invisible_format_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x00ad
            | 0x061c
            | 0x180e
            | 0x200b..=0x200f
            | 0x2028..=0x202e
            | 0x2060..=0x206f
            | 0xfeff
            | 0xfff9..=0xfffb
            | 0xe0000..=0xe007f
    )
}

fn has_hidden_chars(value: &str) -> bool {
    value
        .chars()
        .any(|c| c.is_control() || is_invisible_format_char(c))
}

/// Display text from a server: one line, no control or invisible characters,
/// whitespace collapsed, bounded.
pub(crate) fn clean_label(raw: &str, max_chars: usize) -> String {
    let visible: String = raw
        .chars()
        .filter(|c| !is_invisible_format_char(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    visible
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect()
}

fn optional_label(item: &Value, key: &str, max_chars: usize) -> Option<String> {
    item.get(key)
        .and_then(Value::as_str)
        .map(|s| clean_label(s, max_chars))
        .filter(|s| !s.is_empty())
}

fn optional_mime(item: &Value) -> Option<String> {
    item.get("mimeType")
        .or_else(|| item.get("mime_type"))
        .and_then(Value::as_str)
        .map(|s| clean_label(s, MCP_MAX_MIME_CHARS))
        .filter(|s| !s.is_empty())
}

/// A resource URI LUCID will request: a scheme, bounded, single line.
pub(crate) fn validate_mcp_resource_uri(uri: &str) -> Result<()> {
    if uri.is_empty() {
        bail!("Choose an MCP resource to read.");
    }
    if uri.len() > MCP_MAX_URI_BYTES {
        bail!("The MCP resource URI is longer than {MCP_MAX_URI_BYTES} bytes.");
    }
    if has_hidden_chars(uri) {
        bail!("The MCP resource URI contains control or invisible characters.");
    }
    if uri.trim() != uri {
        bail!("The MCP resource URI starts or ends with whitespace.");
    }
    let scheme = uri.split_once(':').map_or("", |(scheme, _)| scheme);
    let scheme_ok = scheme
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !scheme_ok {
        bail!("The MCP resource URI has no scheme (such as file:// or https://).");
    }
    Ok(())
}

pub(crate) fn validate_mcp_prompt_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        bail!("Choose an MCP prompt.");
    }
    if name.len() > MCP_MAX_NAME_BYTES {
        bail!("The MCP prompt name is longer than {MCP_MAX_NAME_BYTES} bytes.");
    }
    if has_hidden_chars(name) {
        bail!("The MCP prompt name contains control or invisible characters.");
    }
    Ok(())
}

fn validate_mcp_prompt_arguments(arguments: &BTreeMap<String, String>) -> Result<()> {
    if arguments.len() > MCP_MAX_PROMPT_ARGUMENTS {
        bail!("An MCP prompt takes at most {MCP_MAX_PROMPT_ARGUMENTS} arguments.");
    }
    for (key, value) in arguments {
        if key.trim().is_empty() || key.len() > MCP_MAX_NAME_BYTES || has_hidden_chars(key) {
            bail!("An MCP prompt argument has an invalid name.");
        }
        if value.len() > MCP_MAX_ARGUMENT_VALUE_BYTES {
            bail!(
                "The value for “{key}” is longer than {} KiB.",
                MCP_MAX_ARGUMENT_VALUE_BYTES / 1024
            );
        }
        if value
            .chars()
            .any(|c| (c.is_control() && !matches!(c, '\n' | '\t')) || is_invisible_format_char(c))
        {
            bail!("The value for “{key}” contains control or invisible characters.");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

pub(crate) fn is_method_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<JsonRpcError>()
            .is_some_and(|rpc| rpc.code == MCP_ERR_METHOD_NOT_FOUND)
    })
}

fn parse_resource(item: &Value) -> Option<McpResourceSummary> {
    let uri = item.get("uri")?.as_str()?;
    validate_mcp_resource_uri(uri).ok()?;
    let name = optional_label(item, "name", MCP_MAX_LABEL_CHARS)
        .unwrap_or_else(|| clean_label(uri, MCP_MAX_LABEL_CHARS));
    Some(McpResourceSummary {
        uri: uri.to_string(),
        name,
        title: optional_label(item, "title", MCP_MAX_LABEL_CHARS),
        description: optional_label(item, "description", MCP_MAX_DESCRIPTION_CHARS),
        mime_type: optional_mime(item),
    })
}

fn parse_resource_template(item: &Value) -> Option<McpResourceTemplateSummary> {
    let template = item
        .get("uriTemplate")
        .or_else(|| item.get("uri_template"))?
        .as_str()?;
    if template.is_empty()
        || template.len() > MCP_MAX_URI_BYTES
        || has_hidden_chars(template)
        || template.trim() != template
    {
        return None;
    }
    let name = optional_label(item, "name", MCP_MAX_LABEL_CHARS)
        .unwrap_or_else(|| clean_label(template, MCP_MAX_LABEL_CHARS));
    Some(McpResourceTemplateSummary {
        uri_template: template.to_string(),
        name,
        title: optional_label(item, "title", MCP_MAX_LABEL_CHARS),
        description: optional_label(item, "description", MCP_MAX_DESCRIPTION_CHARS),
        mime_type: optional_mime(item),
    })
}

fn parse_prompt(item: &Value) -> Option<McpPromptSummary> {
    let name = item.get("name")?.as_str()?;
    validate_mcp_prompt_name(name).ok()?;
    let mut seen = HashSet::new();
    let arguments = item
        .get("arguments")
        .and_then(Value::as_array)
        .map(|args| {
            args.iter()
                .filter_map(|arg| {
                    let arg_name = arg.get("name")?.as_str()?;
                    if arg_name.trim().is_empty()
                        || arg_name.len() > MCP_MAX_NAME_BYTES
                        || has_hidden_chars(arg_name)
                        || !seen.insert(arg_name.to_string())
                    {
                        return None;
                    }
                    Some(McpPromptArgument {
                        name: arg_name.to_string(),
                        title: optional_label(arg, "title", MCP_MAX_LABEL_CHARS),
                        description: optional_label(arg, "description", MCP_MAX_DESCRIPTION_CHARS),
                        required: arg.get("required").and_then(Value::as_bool) == Some(true),
                    })
                })
                .take(MCP_MAX_PROMPT_ARGUMENTS)
                .collect()
        })
        .unwrap_or_default();
    Some(McpPromptSummary {
        name: name.to_string(),
        title: optional_label(item, "title", MCP_MAX_LABEL_CHARS),
        description: optional_label(item, "description", MCP_MAX_DESCRIPTION_CHARS),
        arguments,
    })
}

/// How one discovered list is read from the wire.
struct CatalogList<T> {
    method: &'static str,
    array_key: &'static str,
    max_items: usize,
    parse: fn(&Value) -> Option<T>,
    key: fn(&T) -> &str,
}

/// Bounded, de-duplicated, paginated list. A server that does not implement
/// the method (`-32601`) has an empty list.
async fn list_catalog_items<T>(
    server: &McpServerConfig,
    state_dir: Option<&Path>,
    spec: CatalogList<T>,
    session: &mut Option<McpListSession>,
) -> Result<Option<Vec<T>>> {
    let mut out: Vec<T> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut cursor: Option<String> = None;
    for _page in 0..MCP_MAX_LIST_PAGES {
        let params = match cursor.as_deref() {
            Some(c) => serde_json::json!({ "cursor": c }),
            None => serde_json::json!({}),
        };
        let (result, protocol_version, server_instructions) = match mcp_jsonrpc_exchange(
            server,
            state_dir,
            spec.method,
            params,
            MCP_DISCOVERY_TIMEOUT,
        )
        .await
        {
            Ok(reply) => reply,
            Err(err) if is_method_not_found(&err) => break,
            Err(err) if crate::tools_hub::mcp_oauth::is_terminal_error(&err) => return Err(err),
            // An optional capability can fail independently. Keep its cache.
            Err(_) => return Ok(None),
        };
        let Some(items) = result.get(spec.array_key).and_then(Value::as_array) else {
            return Ok(None);
        };
        session.get_or_insert(McpListSession {
            protocol_version,
            server_instructions,
        });
        for item in items {
            if out.len() >= spec.max_items {
                break;
            }
            if let Some(parsed) = (spec.parse)(item) {
                if seen.insert((spec.key)(&parsed).to_string()) {
                    out.push(parsed);
                }
            }
        }
        if out.len() >= spec.max_items {
            break;
        }
        let next = result
            .get("nextCursor")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty() && c.len() <= MCP_MAX_CURSOR_BYTES)
            .map(ToString::to_string);
        if next.is_none() || next == cursor {
            break;
        }
        cursor = next;
    }
    Ok(Some(out))
}

/// Discover resources, resource templates and prompts, one list after
/// another (a stdio session serves one request at a time).
pub(crate) async fn probe_mcp_context_catalog(
    server: &McpServerConfig,
    state_dir: Option<&Path>,
) -> Result<McpCatalogProbe> {
    let mut session = None;
    let resources = list_catalog_items(
        server,
        state_dir,
        CatalogList {
            method: "resources/list",
            array_key: "resources",
            max_items: MCP_MAX_DISCOVERED_RESOURCES,
            parse: parse_resource,
            key: |r| r.uri.as_str(),
        },
        &mut session,
    )
    .await?;
    let templates = list_catalog_items(
        server,
        state_dir,
        CatalogList {
            method: "resources/templates/list",
            array_key: "resourceTemplates",
            max_items: MCP_MAX_DISCOVERED_RESOURCE_TEMPLATES,
            parse: parse_resource_template,
            key: |t| t.uri_template.as_str(),
        },
        &mut session,
    )
    .await?;
    let prompts = list_catalog_items(
        server,
        state_dir,
        CatalogList {
            method: "prompts/list",
            array_key: "prompts",
            max_items: MCP_MAX_DISCOVERED_PROMPTS,
            parse: parse_prompt,
            key: |p| p.name.as_str(),
        },
        &mut session,
    )
    .await?;
    Ok(McpCatalogProbe {
        resources,
        templates,
        prompts,
        session,
    })
}

/// The discovered catalog is Rust-owned: a save keeps the stored server's
/// catalog while its connection settings are unchanged, and clears it when
/// they change (the old server's resources no longer apply). Whatever the
/// WebView sent is ignored.
pub(crate) fn keep_rust_owned_catalog(
    stored: Option<&McpServerConfig>,
    incoming: &mut McpServerConfig,
) {
    let current =
        stored.filter(|prev| mcp_server_fingerprint(prev) == mcp_server_fingerprint(incoming));
    incoming.context_catalog = current
        .map(|s| s.context_catalog.clone())
        .unwrap_or_default();
    incoming.server_instructions = current.and_then(|s| s.server_instructions.clone());
    incoming.last_status = current.and_then(|s| s.last_status.clone());
    incoming.protocol_version = current.and_then(|s| s.protocol_version.clone());
    incoming.tools_cache_ttl_ms = current.and_then(|s| s.tools_cache_ttl_ms);
    // Only operator toggles are editable. In particular a stale modal cannot
    // restore tools and instructions cleared by a concurrent sign-out.
    let mut tools = current
        .map(|s| s.discovered_tools.clone())
        .unwrap_or_default();
    for tool in &mut tools {
        if let Some(toggle) = incoming
            .discovered_tools
            .iter()
            .find(|t| t.name == tool.name)
        {
            tool.enabled = toggle.enabled;
        }
    }
    incoming.discovered_tools = tools;
}

// ---------------------------------------------------------------------------
// Formatting results as bounded text
// ---------------------------------------------------------------------------

/// Characters that hide or reorder text and mean nothing to a model reading
/// it: Unicode tag characters (invisible ASCII), bidi embeddings, overrides
/// and isolates, and interlinear annotation marks. Joiners and directional
/// marks stay, since emoji and several scripts need them.
fn is_smuggling_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x202a..=0x202e | 0x2066..=0x2069 | 0xfff9..=0xfffb | 0xe0000..=0xe007f
    )
}

/// Keeps newlines and tabs; drops every other control character and the
/// characters [`is_smuggling_char`] names.
pub(crate) fn sanitize_context_text(raw: &str) -> String {
    raw.chars()
        .filter(|&c| (matches!(c, '\n' | '\t') || !c.is_control()) && !is_smuggling_char(c))
        .collect()
}

fn binary_omitted_note(
    kind: &str,
    uri: Option<&str>,
    mime: Option<&str>,
    base64_len: usize,
) -> String {
    let kib = (base64_len * 3 / 4).div_ceil(1024);
    let mime = mime.unwrap_or("application/octet-stream");
    match uri {
        Some(uri) => format!(
            "[{kind} omitted: {} ({mime}, ~{kib} KiB)]",
            clean_label(uri, MCP_MAX_URI_BYTES)
        ),
        None => format!("[{kind} omitted: {mime}, ~{kib} KiB]"),
    }
}

/// Caps `text` at [`MCP_MAX_CONTEXT_TEXT_BYTES`] on a character boundary,
/// with a notice that says how much was kept.
fn finish_context(text: String, omitted_binary: usize) -> FormattedContext {
    let original_byte_len = text.len();
    if original_byte_len <= MCP_MAX_CONTEXT_TEXT_BYTES {
        return FormattedContext {
            text,
            original_byte_len,
            truncated: false,
            omitted_binary,
        };
    }
    let mut cut = MCP_MAX_CONTEXT_TEXT_BYTES - MCP_TRUNCATION_NOTICE_RESERVE;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut capped = text[..cut].to_string();
    capped.push_str(&format!(
        "\n\n[Truncated by LUCID: kept {cut} of {original_byte_len} bytes.]"
    ));
    FormattedContext {
        text: capped,
        original_byte_len,
        truncated: true,
        omitted_binary,
    }
}

fn format_resource_contents(
    requested_uri: &str,
    result: &Value,
) -> Result<(FormattedContext, Option<String>)> {
    let items = result
        .get("contents")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("The MCP server returned no contents for this resource."))?;
    let several = items.len() > 1;
    let mut parts = Vec::new();
    let mut text_items = 0usize;
    let mut omitted = 0usize;
    // The type of the first text item; the first blob's type explains a refusal.
    let mut mime_type: Option<String> = None;
    let mut blob_mime: Option<String> = None;
    for item in items.iter().take(MCP_MAX_CONTENT_ITEMS) {
        let item_uri = item
            .get("uri")
            .and_then(Value::as_str)
            .unwrap_or(requested_uri);
        let item_mime = optional_mime(item);
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            if text_items == 0 {
                mime_type.clone_from(&item_mime);
            }
            text_items += 1;
            let body = sanitize_context_text(text);
            if several || item_uri != requested_uri {
                parts.push(format!(
                    "[{}]\n{body}",
                    clean_label(item_uri, MCP_MAX_URI_BYTES)
                ));
            } else {
                parts.push(body);
            }
        } else if let Some(blob) = item.get("blob").and_then(Value::as_str) {
            omitted += 1;
            if blob_mime.is_none() {
                blob_mime.clone_from(&item_mime);
            }
            parts.push(binary_omitted_note(
                "binary content",
                Some(item_uri),
                item_mime.as_deref(),
                blob.len(),
            ));
        }
    }
    if text_items == 0 {
        if omitted > 0 {
            bail!(
                "This MCP resource is binary ({}). LUCID attaches text resources only.",
                blob_mime.as_deref().unwrap_or("unknown type")
            );
        }
        bail!("The MCP server returned no readable text for this resource.");
    }
    Ok((finish_context(parts.join("\n\n"), omitted), mime_type))
}

fn format_prompt_block(block: &Value, omitted: &mut usize) -> Option<String> {
    let kind = block.get("type").and_then(Value::as_str).unwrap_or("text");
    match kind {
        "image" | "audio" => {
            *omitted += 1;
            let len = block
                .get("data")
                .and_then(Value::as_str)
                .map_or(0, str::len);
            Some(binary_omitted_note(
                kind,
                None,
                optional_mime(block).as_deref(),
                len,
            ))
        }
        "resource" => {
            let res = block.get("resource")?;
            let uri = res.get("uri").and_then(Value::as_str).unwrap_or("embedded");
            if let Some(text) = res.get("text").and_then(Value::as_str) {
                Some(format!(
                    "[resource: {}]\n{}",
                    clean_label(uri, MCP_MAX_URI_BYTES),
                    sanitize_context_text(text)
                ))
            } else {
                let blob = res.get("blob").and_then(Value::as_str)?;
                *omitted += 1;
                Some(binary_omitted_note(
                    "embedded binary resource",
                    Some(uri),
                    optional_mime(res).as_deref(),
                    blob.len(),
                ))
            }
        }
        "resource_link" => {
            let uri = block.get("uri").and_then(Value::as_str).unwrap_or_default();
            let label = optional_label(block, "title", MCP_MAX_LABEL_CHARS)
                .or_else(|| optional_label(block, "name", MCP_MAX_LABEL_CHARS))
                .unwrap_or_else(|| clean_label(uri, MCP_MAX_LABEL_CHARS));
            Some(format!(
                "[resource link: {label} ({})]",
                clean_label(uri, MCP_MAX_URI_BYTES)
            ))
        }
        _ => block
            .get("text")
            .and_then(Value::as_str)
            .map(sanitize_context_text),
    }
}

/// Flattens `prompts/get` messages to text. A prompt of user messages only
/// reads as one message; a prompt with assistant turns labels each turn.
fn format_prompt_messages(result: &Value) -> Result<(FormattedContext, usize)> {
    let messages = result
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("The MCP prompt returned no messages."))?;
    let mut omitted = 0usize;
    let mut rendered: Vec<(bool, String)> = Vec::new();
    for message in messages.iter().take(MCP_MAX_CONTENT_ITEMS) {
        let assistant = message.get("role").and_then(Value::as_str) == Some("assistant");
        let blocks: Vec<&Value> = match message.get("content") {
            Some(Value::Array(list)) => list.iter().collect(),
            Some(block) => vec![block],
            None => Vec::new(),
        };
        let pieces: Vec<String> = blocks
            .into_iter()
            .take(MCP_MAX_CONTENT_ITEMS)
            .filter_map(|block| format_prompt_block(block, &mut omitted))
            .filter(|piece| !piece.trim().is_empty())
            .collect();
        if !pieces.is_empty() {
            rendered.push((assistant, pieces.join("\n\n")));
        }
    }
    if rendered.is_empty() {
        bail!("The MCP prompt returned no text.");
    }
    let count = rendered.len();
    let text = if rendered.iter().all(|(assistant, _)| !assistant) {
        rendered
            .into_iter()
            .map(|(_, text)| text)
            .collect::<Vec<_>>()
            .join("\n\n")
    } else {
        rendered
            .into_iter()
            .map(|(assistant, text)| {
                format!("[{}]\n{text}", if assistant { "Assistant" } else { "User" })
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    Ok((finish_context(text, omitted), count))
}

// ---------------------------------------------------------------------------
// Gated reads
// ---------------------------------------------------------------------------

/// The server a read may go to: not in Tor mode, known, enabled, and still
/// natively approved for its current command or endpoint.
fn gated_context_server<'a>(
    state: &'a ToolsHubState,
    server_id: &str,
    tor_active: bool,
) -> Result<&'a McpServerConfig> {
    if tor_active {
        bail!("MCP resources and prompts are disabled in Tor / TailsOS mode.");
    }
    let server = state
        .mcp_servers
        .iter()
        .find(|s| s.id == server_id)
        .ok_or_else(|| anyhow!("MCP server not found."))?;
    if !server.enabled {
        bail!(
            "MCP server '{}' is turned off. Turn it on in Tools Hub first.",
            server.name
        );
    }
    let approved = match server.transport {
        McpTransport::Stdio => is_stdio_mcp_approved(server),
        McpTransport::Http => is_http_mcp_approved(server),
    };
    if !approved {
        bail!(
            "MCP server '{}' is not approved for its current settings. Use Test & Discover in Tools Hub to confirm it first.",
            server.name
        );
    }
    Ok(server)
}

pub(crate) async fn read_mcp_resource_from_state(
    state: &ToolsHubState,
    state_dir: Option<&Path>,
    tor_active: bool,
    server_id: &str,
    uri: &str,
) -> Result<McpResourceReadResult> {
    let server = gated_context_server(state, server_id, tor_active)?;
    validate_mcp_resource_uri(uri)?;
    let (result, _, _) = mcp_jsonrpc_exchange(
        server,
        state_dir,
        "resources/read",
        serde_json::json!({ "uri": uri }),
        MCP_CALL_TIMEOUT,
    )
    .await?;
    let (formatted, read_mime) = format_resource_contents(uri, &result)?;
    let known = server
        .context_catalog
        .discovered_resources
        .iter()
        .find(|r| r.uri == uri);
    let label = known
        .map(|r| r.title.clone().unwrap_or_else(|| r.name.clone()))
        .unwrap_or_else(|| clean_label(uri, MCP_MAX_LABEL_CHARS));
    Ok(McpResourceReadResult {
        server_id: server.id.clone(),
        server_name: server.name.clone(),
        uri: uri.to_string(),
        label,
        mime_type: read_mime.or_else(|| known.and_then(|r| r.mime_type.clone())),
        byte_len: formatted.text.len(),
        text: formatted.text,
        original_byte_len: formatted.original_byte_len,
        truncated: formatted.truncated,
        omitted_binary: formatted.omitted_binary,
    })
}

pub(crate) async fn get_mcp_prompt_from_state(
    state: &ToolsHubState,
    state_dir: Option<&Path>,
    tor_active: bool,
    server_id: &str,
    name: &str,
    arguments: &BTreeMap<String, String>,
) -> Result<McpPromptGetResult> {
    let server = gated_context_server(state, server_id, tor_active)?;
    validate_mcp_prompt_name(name)?;
    validate_mcp_prompt_arguments(arguments)?;
    let known = server
        .context_catalog
        .discovered_prompts
        .iter()
        .find(|p| p.name == name);
    if let Some(prompt) = known {
        if let Some(missing) = prompt.arguments.iter().find(|arg| {
            arg.required
                && arguments
                    .get(&arg.name)
                    .is_none_or(|value| value.trim().is_empty())
        }) {
            bail!(
                "Fill in “{}” to use the MCP prompt “{}”.",
                missing.title.as_deref().unwrap_or(&missing.name),
                prompt.title.as_deref().unwrap_or(&prompt.name)
            );
        }
    }
    let mut params = serde_json::json!({ "name": name });
    if !arguments.is_empty() {
        params["arguments"] = serde_json::json!(arguments);
    }
    let (result, _, _) =
        mcp_jsonrpc_exchange(server, state_dir, "prompts/get", params, MCP_CALL_TIMEOUT).await?;
    let (formatted, message_count) = format_prompt_messages(&result)?;
    Ok(McpPromptGetResult {
        server_id: server.id.clone(),
        server_name: server.name.clone(),
        name: name.to_string(),
        label: known
            .and_then(|p| p.title.clone())
            .unwrap_or_else(|| clean_label(name, MCP_MAX_LABEL_CHARS)),
        description: optional_label(&result, "description", MCP_MAX_DESCRIPTION_CHARS)
            .or_else(|| known.and_then(|p| p.description.clone())),
        byte_len: formatted.text.len(),
        text: formatted.text,
        original_byte_len: formatted.original_byte_len,
        truncated: formatted.truncated,
        omitted_binary: formatted.omitted_binary,
        message_count,
    })
}

/// Bind the WebView's selection to this exchange only. The transport checks
/// it against native settings and the current login before dispatch.
fn context_state_for_revision(
    dir: &Path,
    server_id: &str,
    revision: String,
) -> Result<ToolsHubState> {
    let mut state = load_tools_state(dir);
    let server = state
        .mcp_servers
        .iter_mut()
        .find(|s| s.id == server_id)
        .ok_or_else(|| anyhow!("MCP server not found."))?;
    if revision.is_empty() {
        bail!("MCP server unavailable. Reopen Tools Hub and check its sign-in status.");
    }
    server.mcp_revision = revision;
    Ok(state)
}

#[tauri::command]
pub async fn read_mcp_resource(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    server_id: String,
    revision: String,
    uri: String,
) -> Result<McpResourceReadResult, String> {
    require_main_window(&window)?;
    let tor_active = tor_proxy_addr().map_err(|e| e.to_string())?.is_some();
    let state = context_state_for_revision(&ctrl.state_dir, &server_id, revision)
        .map_err(|e| e.to_string())?;
    read_mcp_resource_from_state(&state, Some(&ctrl.state_dir), tor_active, &server_id, &uri)
        .await
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn get_mcp_prompt(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    server_id: String,
    revision: String,
    name: String,
    arguments: Option<BTreeMap<String, String>>,
) -> Result<McpPromptGetResult, String> {
    require_main_window(&window)?;
    let tor_active = tor_proxy_addr().map_err(|e| e.to_string())?.is_some();
    let state = context_state_for_revision(&ctrl.state_dir, &server_id, revision)
        .map_err(|e| e.to_string())?;
    get_mcp_prompt_from_state(
        &state,
        Some(&ctrl.state_dir),
        tor_active,
        &server_id,
        &name,
        &arguments.unwrap_or_default(),
    )
    .await
    .map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools_hub::{mcp_http_exec_fingerprint, mcp_stdio_exec_fingerprint};
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// Builds a string from code points so no hidden character sits raw in
    /// this file.
    fn cp(code: u32) -> char {
        char::from_u32(code).expect("valid code point")
    }

    #[derive(Debug, Clone)]
    struct Recorded {
        method: String,
        mcp_method: Option<String>,
        mcp_name: Option<String>,
        params: Value,
    }

    type Handler = Arc<dyn Fn(&str, &Value) -> Value + Send + Sync>;
    type RequestLog = Arc<Mutex<Vec<Recorded>>>;

    fn header(head: &str, name: &str) -> Option<String> {
        head.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    }

    async fn read_request(sock: &mut TcpStream) -> Option<(String, Value)> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            let Some(split) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&buf[..split]).to_string();
            let body_len = header(&head, "content-length")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            while buf.len() < split + 4 + body_len {
                let n = sock.read(&mut chunk).await.ok()?;
                if n == 0 {
                    return None;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let body = serde_json::from_slice(&buf[split + 4..split + 4 + body_len]).ok()?;
            return Some((head, body));
        }
    }

    /// A Streamable HTTP MCP `2026-07-28` server that answers `server/discover`
    /// itself, sends everything else to `handler` (which returns a JSON-RPC
    /// `result` or `error` member), and records every request's headers.
    async fn spawn_mock_mcp(handler: Handler) -> (String, RequestLog) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock MCP listener");
        let addr = listener.local_addr().expect("mock addr");
        let log: RequestLog = Arc::new(Mutex::new(Vec::new()));
        let server_log = Arc::clone(&log);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let Some((head, body)) = read_request(&mut sock).await else {
                    continue;
                };
                let method = body["method"].as_str().unwrap_or_default().to_string();
                let params = body.get("params").cloned().unwrap_or(Value::Null);
                server_log.lock().unwrap().push(Recorded {
                    method: method.clone(),
                    mcp_method: header(&head, "mcp-method"),
                    mcp_name: header(&head, "mcp-name"),
                    params: params.clone(),
                });
                let mut reply = if method == "server/discover" {
                    serde_json::json!({ "result": {
                        "resultType": "complete",
                        "supportedVersions": ["2026-07-28"],
                        "capabilities": { "tools": {}, "resources": {}, "prompts": {} }
                    }})
                } else {
                    handler(&method, &params)
                };
                reply["jsonrpc"] = serde_json::json!("2.0");
                reply["id"] = body.get("id").cloned().unwrap_or(Value::Null);
                let status = reply
                    .get("httpStatus")
                    .and_then(Value::as_u64)
                    .unwrap_or(200);
                let payload = reply.to_string();
                let response = format!(
                    "HTTP/1.1 {status} Reply\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = sock.write_all(response.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}/mcp"), log)
    }

    fn method_not_found() -> Value {
        serde_json::json!({ "error": { "code": -32601, "message": "Method not found" } })
    }

    /// An enabled, natively approved HTTP server, built from JSON so it also
    /// exercises the serde defaults of every other field.
    fn approved_http_server(id: &str, url: &str) -> McpServerConfig {
        let mut server: McpServerConfig = serde_json::from_value(serde_json::json!({
            "id": id,
            "name": format!("Mock {id}"),
            "transport": "http",
            "url": url,
        }))
        .expect("server json");
        server.approved_http_fingerprint = Some(mcp_http_exec_fingerprint(&server));
        server
    }

    fn state_with(servers: Vec<McpServerConfig>) -> ToolsHubState {
        ToolsHubState {
            mcp_servers: servers,
            ..ToolsHubState::default()
        }
    }

    fn requests(log: &RequestLog) -> Vec<Recorded> {
        log.lock().unwrap().clone()
    }

    fn rich_handler() -> Handler {
        let big = "x".repeat(100 * 1024);
        let nul = cp(0);
        let rlo = cp(0x202e);
        Arc::new(move |method, params| match method {
            "resources/list" if params.get("cursor").is_none() => serde_json::json!({ "result": {
                "resources": [
                    {
                        "uri": "file:///notes/todo.md",
                        "name": "todo.md",
                        "title": format!("Todo{rlo} list"),
                        "description": "Line one\nline two",
                        "mimeType": "text/markdown"
                    },
                    { "uri": "file:///notes/todo.md", "name": "duplicate" },
                    { "uri": "no-scheme-here", "name": "invalid" },
                    { "uri": "file:///notes/big.txt", "name": "big.txt" }
                ],
                "nextCursor": "page-2"
            }}),
            "resources/list" => serde_json::json!({ "result": { "resources": [
                { "uri": "file:///notes/Résumé.txt", "name": "Résumé" },
                { "uri": "file:///img/logo.png", "name": "logo", "mimeType": "image/png" }
            ]}}),
            "resources/templates/list" => serde_json::json!({ "result": { "resourceTemplates": [
                { "uriTemplate": "file:///notes/{name}", "name": "Note by name", "mimeType": "text/plain" }
            ]}}),
            "prompts/list" => serde_json::json!({ "result": { "prompts": [{
                "name": "review",
                "title": "Code review",
                "description": "Review some code",
                "arguments": [
                    { "name": "lang", "required": true },
                    { "name": "focus", "description": "What to focus on" },
                    { "name": "lang" }
                ]
            }]}}),
            "resources/read" => {
                let uri = params["uri"].as_str().unwrap_or_default();
                match uri {
                    "file:///notes/todo.md" => serde_json::json!({ "result": { "contents": [{
                        "uri": uri,
                        "mimeType": "text/markdown",
                        "text": format!("- buy milk{nul}\r\n- ship MCP")
                    }]}}),
                    "file:///notes/big.txt" => serde_json::json!({ "result": { "contents": [{
                        "uri": uri, "mimeType": "text/plain", "text": big.clone()
                    }]}}),
                    "file:///img/logo.png" => serde_json::json!({ "result": { "contents": [{
                        "uri": uri, "mimeType": "image/png", "blob": "iVBORw0KGgo="
                    }]}}),
                    _ => {
                        serde_json::json!({ "result": { "contents": [{ "uri": uri, "text": "accents ok" }]}})
                    }
                }
            }
            "prompts/get" => {
                let lang = params["arguments"]["lang"].as_str().unwrap_or("?");
                serde_json::json!({ "result": {
                    "description": "Review prompt",
                    "messages": [
                        { "role": "user", "content": { "type": "text", "text": format!("Review this {lang} code.") } },
                        { "role": "assistant", "content": { "type": "text", "text": "Sure, paste it." } },
                        { "role": "user", "content": { "type": "image", "mimeType": "image/png", "data": "AAAA" } }
                    ]
                }})
            }
            _ => method_not_found(),
        })
    }

    #[tokio::test]
    async fn discovers_and_reads_resources_and_prompts_over_streamable_http_with_mcp_name_mirroring(
    ) {
        let (url, log) = spawn_mock_mcp(rich_handler()).await;
        let mut server = approved_http_server("mcp-ext-rich", &url);

        // Discovery: paginated, de-duplicated, invalid entries dropped.
        probe_mcp_context_catalog(&server, None)
            .await
            .unwrap()
            .apply_to(&mut server);
        let catalog = &server.context_catalog;
        let uris: Vec<&str> = catalog
            .discovered_resources
            .iter()
            .map(|r| r.uri.as_str())
            .collect();
        assert_eq!(
            uris,
            [
                "file:///notes/todo.md",
                "file:///notes/big.txt",
                "file:///notes/Résumé.txt",
                "file:///img/logo.png"
            ]
        );
        let todo = &catalog.discovered_resources[0];
        assert_eq!(todo.title.as_deref(), Some("Todo list"));
        assert_eq!(todo.description.as_deref(), Some("Line one line two"));
        assert_eq!(todo.mime_type.as_deref(), Some("text/markdown"));
        assert_eq!(catalog.discovered_resource_templates.len(), 1);
        assert_eq!(
            catalog.discovered_resource_templates[0].uri_template,
            "file:///notes/{name}"
        );
        assert_eq!(catalog.discovered_prompts.len(), 1);
        let review = &catalog.discovered_prompts[0];
        assert_eq!(review.title.as_deref(), Some("Code review"));
        assert_eq!(review.arguments.len(), 2, "duplicate argument dropped");
        assert!(review.arguments[0].required);
        assert!(!review.arguments[1].required);

        let discovery = requests(&log);
        let list_calls: Vec<&Recorded> = discovery
            .iter()
            .filter(|r| r.method == "resources/list")
            .collect();
        assert_eq!(list_calls.len(), 2);
        assert_eq!(list_calls[1].params["cursor"], "page-2");
        for request in &discovery {
            assert_eq!(request.mcp_method.as_deref(), Some(request.method.as_str()));
            assert_eq!(
                request.params["_meta"]["io.modelcontextprotocol/protocolVersion"],
                "2026-07-28"
            );
            assert!(
                request.mcp_name.is_none(),
                "{} must not carry Mcp-Name",
                request.method
            );
        }

        let state = state_with(vec![server]);

        // A text resource: control characters dropped, label from discovery.
        let read = read_mcp_resource_from_state(
            &state,
            None,
            false,
            "mcp-ext-rich",
            "file:///notes/todo.md",
        )
        .await
        .expect("read todo");
        assert_eq!(read.text, "- buy milk\n- ship MCP");
        assert_eq!(read.label, "Todo list");
        assert_eq!(read.mime_type.as_deref(), Some("text/markdown"));
        assert!(!read.truncated);
        assert_eq!(read.byte_len, read.text.len());
        let last = requests(&log).pop().unwrap();
        assert_eq!(last.method, "resources/read");
        assert_eq!(last.mcp_method.as_deref(), Some("resources/read"));
        assert_eq!(last.mcp_name.as_deref(), Some("file:///notes/todo.md"));
        assert_eq!(last.params["uri"], "file:///notes/todo.md");

        // An oversized resource is capped at 64 KiB with a notice.
        let big = read_mcp_resource_from_state(
            &state,
            None,
            false,
            "mcp-ext-rich",
            "file:///notes/big.txt",
        )
        .await
        .expect("read big");
        assert!(big.truncated);
        assert!(big.byte_len <= MCP_MAX_CONTEXT_TEXT_BYTES);
        assert_eq!(big.original_byte_len, 100 * 1024);
        assert!(big.text.ends_with(&format!(
            "[Truncated by LUCID: kept {} of {} bytes.]",
            MCP_MAX_CONTEXT_TEXT_BYTES - MCP_TRUNCATION_NOTICE_RESERVE,
            100 * 1024
        )));

        // A non-ASCII URI is mirrored with the Base64 sentinel.
        let accented = "file:///notes/Résumé.txt";
        read_mcp_resource_from_state(&state, None, false, "mcp-ext-rich", accented)
            .await
            .expect("read accented");
        let last = requests(&log).pop().unwrap();
        assert_eq!(
            last.mcp_name,
            Some(format!("=?base64?{}?=", STANDARD.encode(accented)))
        );

        // A binary-only resource is never passed on.
        let err = read_mcp_resource_from_state(
            &state,
            None,
            false,
            "mcp-ext-rich",
            "file:///img/logo.png",
        )
        .await
        .expect_err("binary refused");
        assert!(err.to_string().contains("binary (image/png)"), "{err}");

        // Prompts: arguments forwarded, roles labeled, image summarized.
        let args = BTreeMap::from([("lang".to_string(), "rust".to_string())]);
        let prompt =
            get_mcp_prompt_from_state(&state, None, false, "mcp-ext-rich", "review", &args)
                .await
                .expect("get prompt");
        assert_eq!(prompt.label, "Code review");
        assert_eq!(prompt.description.as_deref(), Some("Review prompt"));
        assert_eq!(prompt.message_count, 3);
        assert_eq!(prompt.omitted_binary, 1);
        assert!(prompt
            .text
            .starts_with("[User]\nReview this rust code.\n\n[Assistant]\nSure, paste it."));
        assert!(prompt.text.contains("[image omitted: image/png, ~1 KiB]"));
        let last = requests(&log).pop().unwrap();
        assert_eq!(last.method, "prompts/get");
        assert_eq!(last.mcp_name.as_deref(), Some("review"));
        assert_eq!(last.params["name"], "review");
        assert_eq!(last.params["arguments"]["lang"], "rust");

        // A missing required argument is refused before anything is sent.
        let before = requests(&log).len();
        let err = get_mcp_prompt_from_state(
            &state,
            None,
            false,
            "mcp-ext-rich",
            "review",
            &BTreeMap::from([("lang".to_string(), "  ".to_string())]),
        )
        .await
        .expect_err("required argument");
        assert!(err.to_string().contains("Fill in “lang”"), "{err}");
        assert_eq!(requests(&log).len(), before);
    }

    #[tokio::test]
    async fn discovery_stops_on_auth_failure_at_every_list_including_tools_free_servers() {
        let methods = [
            "tools/list",
            "resources/list",
            "resources/templates/list",
            "prompts/list",
        ];
        for (index, &failed) in methods.iter().enumerate() {
            for status in [401, 403] {
                let (url, log) = spawn_mock_mcp(Arc::new(move |method, _| {
                    if method == failed {
                        return serde_json::json!({"httpStatus":status});
                    }
                    match method {
                        "tools/list" if status == 403 => method_not_found(),
                        "tools/list" => serde_json::json!({"result":{"tools":[]}}),
                        "resources/list" => serde_json::json!({"result":{"resources":[]}}),
                        "resources/templates/list" => {
                            serde_json::json!({"result":{"resourceTemplates":[]}})
                        }
                        _ => method_not_found(),
                    }
                }))
                .await;
                let server = approved_http_server(&format!("auth-{index}-{status}"), &url);
                let dir = tempfile::tempdir().unwrap();
                crate::tools_hub::save_tools_state(dir.path(), &state_with(vec![server.clone()]))
                    .unwrap();
                let err = crate::tools_hub::probe_mcp_server(&server, Some(dir.path()))
                    .await
                    .err()
                    .expect("auth must fail the entire probe");
                assert!(
                    crate::tools_hub::mcp_oauth::is_terminal_error(&err),
                    "{err:#}"
                );
                assert!(err.to_string().contains(&status.to_string()), "{err:#}");
                let lists: Vec<_> = requests(&log)
                    .into_iter()
                    .map(|r| r.method)
                    .filter(|m| m.ends_with("/list"))
                    .collect();
                assert_eq!(lists, methods[..=index]);
            }
        }
    }

    #[tokio::test]
    async fn stale_context_selection_fails_before_resource_or_prompt_dispatch() {
        let (url, log) = spawn_mock_mcp(rich_handler()).await;
        let server = approved_http_server("stale-selection", &url);
        let dir = tempfile::tempdir().unwrap();
        crate::tools_hub::save_tools_state(dir.path(), &state_with(vec![server])).unwrap();
        assert!(context_state_for_revision(dir.path(), "stale-selection", String::new()).is_err());
        let state =
            context_state_for_revision(dir.path(), "stale-selection", "old-login".into()).unwrap();
        let read = read_mcp_resource_from_state(
            &state,
            Some(dir.path()),
            false,
            "stale-selection",
            "file:///notes",
        )
        .await
        .unwrap_err();
        let prompt = get_mcp_prompt_from_state(
            &state,
            Some(dir.path()),
            false,
            "stale-selection",
            "review",
            &BTreeMap::new(),
        )
        .await
        .unwrap_err();
        for err in [read, prompt] {
            assert!(err.to_string().contains("login changed"), "{err:#}");
        }
        // Even a once-valid selection must fail if the destination changed
        // while the renderer or native caller was waiting to dispatch.
        let mut original = load_tools_state(dir.path());
        crate::tools_hub::mcp_oauth::populate_status(dir.path(), &mut original.mcp_servers);
        let replacement = approved_http_server("stale-selection", &format!("{url}/other"));
        crate::tools_hub::save_tools_state(dir.path(), &state_with(vec![replacement])).unwrap();
        let stale = read_mcp_resource_from_state(
            &original,
            Some(dir.path()),
            false,
            "stale-selection",
            "file:///notes",
        )
        .await
        .unwrap_err();
        assert!(stale.to_string().contains("login changed"));
        assert!(requests(&log).is_empty());
    }

    #[tokio::test]
    async fn discovery_skips_method_not_found_and_keeps_lists_that_failed_otherwise() {
        let (url, log) = spawn_mock_mcp(Arc::new(|_, _| method_not_found())).await;
        let mut tools_only = approved_http_server("mcp-ext-tools-only", &url);
        tools_only.context_catalog.discovered_prompts = vec![McpPromptSummary {
            name: "stale".to_string(),
            ..McpPromptSummary::default()
        }];
        let probe = probe_mcp_context_catalog(&tools_only, None).await.unwrap();
        assert_eq!(probe.session, None);
        assert_eq!(probe.resources.as_deref(), Some(&[][..]));
        assert_eq!(probe.templates.as_deref(), Some(&[][..]));
        assert_eq!(probe.prompts.as_deref(), Some(&[][..]));
        probe.apply_to(&mut tools_only);
        assert_eq!(tools_only.context_catalog, McpContextCatalog::default());
        let methods: Vec<String> = requests(&log)
            .into_iter()
            .map(|r| r.method)
            .filter(|m| m != "server/discover")
            .collect();
        assert_eq!(
            methods,
            ["resources/list", "resources/templates/list", "prompts/list"]
        );

        // Any other failure keeps what was cached before.
        let (url, _log) = spawn_mock_mcp(Arc::new(|method, _| match method {
            "resources/list" => {
                serde_json::json!({ "error": { "code": -32603, "message": "backend down" } })
            }
            "prompts/list" => serde_json::json!({ "result": { "prompts": [{ "name": "fresh" }] } }),
            _ => method_not_found(),
        }))
        .await;
        let mut flaky = approved_http_server("mcp-ext-flaky", &url);
        flaky.context_catalog.discovered_resources = vec![McpResourceSummary {
            uri: "file:///kept".to_string(),
            name: "kept".to_string(),
            ..McpResourceSummary::default()
        }];
        let probe = probe_mcp_context_catalog(&flaky, None).await.unwrap();
        assert!(probe.resources.is_none());
        probe.apply_to(&mut flaky);
        assert_eq!(
            flaky.context_catalog.discovered_resources[0].uri,
            "file:///kept"
        );
        assert_eq!(flaky.context_catalog.discovered_prompts[0].name, "fresh");
        assert!(flaky
            .context_catalog
            .discovered_resource_templates
            .is_empty());
    }

    #[tokio::test]
    async fn a_server_without_tools_still_reports_its_session_through_the_catalog() {
        // Prompts only: `tools/list` is -32601, which Test & Discover accepts
        // when a catalog list was answered (see `test_mcp_server`).
        let (url, _log) = spawn_mock_mcp(Arc::new(|method, _| match method {
            "prompts/list" => serde_json::json!({ "result": { "prompts": [{ "name": "brief" }] } }),
            "tools/call" => {
                serde_json::json!({ "error": { "code": -32603, "message": "backend down" } })
            }
            _ => method_not_found(),
        }))
        .await;
        let server = approved_http_server("mcp-ext-prompts-only", &url);
        assert!(crate::tools_hub::probe_mcp_server(&server, None)
            .await
            .is_ok());
        let tools = mcp_jsonrpc_exchange(
            &server,
            None,
            "tools/list",
            serde_json::json!({}),
            MCP_CALL_TIMEOUT,
        )
        .await
        .expect_err("a server without tools answers tools/list with -32601");
        assert!(is_method_not_found(&tools));

        let probe = probe_mcp_context_catalog(&server, None).await.unwrap();
        let session = probe.session.clone().expect("prompts/list was answered");
        assert_eq!(session.protocol_version, "2026-07-28");
        assert_eq!(probe.prompts.as_ref().map(Vec::len), Some(1));
        assert_eq!(probe.resources.as_deref(), Some(&[][..]));

        // Any other JSON-RPC error is not "no tools".
        let backend_down = mcp_jsonrpc_exchange(
            &server,
            None,
            "tools/call",
            serde_json::json!({ "name": "x", "arguments": {} }),
            MCP_CALL_TIMEOUT,
        )
        .await
        .expect_err("the mock fails tools/call");
        assert!(!is_method_not_found(&backend_down));
    }

    #[tokio::test]
    async fn reads_refuse_unapproved_disabled_unknown_and_tor_before_any_request() {
        let (url, log) = spawn_mock_mcp(rich_handler()).await;
        let no_args = BTreeMap::new();

        // Never approved.
        let mut unapproved = approved_http_server("mcp-ext-unapproved", &url);
        unapproved.approved_http_fingerprint = None;
        // Approved for a different endpoint than the one now configured.
        let mut moved = approved_http_server("mcp-ext-moved", "https://mcp.example.com/a");
        moved.url = url.clone();
        // A stdio server that was never confirmed is not spawned.
        let mut stdio: McpServerConfig = serde_json::from_value(serde_json::json!({
            "id": "mcp-ext-stdio", "name": "Stdio", "transport": "stdio",
            "command": "definitely-not-a-real-mcp-binary"
        }))
        .unwrap();
        stdio.approved_stdio_fingerprint = Some("stale".to_string());
        assert_ne!(
            stdio.approved_stdio_fingerprint.as_deref(),
            Some(mcp_stdio_exec_fingerprint(&stdio).as_str())
        );
        let mut disabled = approved_http_server("mcp-ext-disabled", &url);
        disabled.enabled = false;
        let approved = approved_http_server("mcp-ext-approved", &url);
        let state = state_with(vec![unapproved, moved, stdio, disabled, approved]);

        for (id, expected) in [
            ("mcp-ext-unapproved", "not approved"),
            ("mcp-ext-moved", "not approved"),
            ("mcp-ext-stdio", "not approved"),
            ("mcp-ext-disabled", "turned off"),
            ("mcp-ext-missing", "not found"),
        ] {
            let err =
                read_mcp_resource_from_state(&state, None, false, id, "file:///notes/todo.md")
                    .await
                    .expect_err(id);
            assert!(err.to_string().contains(expected), "{id}: {err}");
            let err = get_mcp_prompt_from_state(&state, None, false, id, "review", &no_args)
                .await
                .expect_err(id);
            assert!(err.to_string().contains(expected), "{id}: {err}");
        }

        // Tor / TailsOS mode refuses even an approved server.
        let err = read_mcp_resource_from_state(
            &state,
            None,
            true,
            "mcp-ext-approved",
            "file:///notes/todo.md",
        )
        .await
        .expect_err("tor");
        assert!(err.to_string().contains("Tor"), "{err}");
        let err =
            get_mcp_prompt_from_state(&state, None, true, "mcp-ext-approved", "review", &no_args)
                .await
                .expect_err("tor");
        assert!(err.to_string().contains("Tor"), "{err}");

        // Invalid input is refused before contacting an approved server.
        let err = read_mcp_resource_from_state(
            &state,
            None,
            false,
            "mcp-ext-approved",
            &format!("file:///a{}b", cp(0x0a)),
        )
        .await
        .expect_err("control char");
        assert!(err.to_string().contains("control"), "{err}");

        assert!(
            requests(&log).is_empty(),
            "no request may reach the server: {:?}",
            requests(&log)
        );
    }

    #[test]
    fn resource_uris_prompt_names_and_arguments_are_validated() {
        for ok in [
            "file:///notes/a b.md",
            "https://example.com/x?y=1",
            "custom+scheme.v2-x://thing",
            "urn:isbn:0451450523",
        ] {
            validate_mcp_resource_uri(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        let too_long = format!("file:///{}", "a".repeat(MCP_MAX_URI_BYTES));
        for bad in [
            String::new(),
            "no-scheme".to_string(),
            "1abc:x".to_string(),
            ":empty-scheme".to_string(),
            " file:///lead".to_string(),
            "file:///trail ".to_string(),
            format!("file:///a{}b", cp(0x0a)),
            format!("file:///a{}b", cp(0x200b)),
            format!("file:///a{}b", cp(0x202e)),
            too_long,
        ] {
            assert!(validate_mcp_resource_uri(&bad).is_err(), "{bad:?}");
        }

        validate_mcp_prompt_name("code-review").unwrap();
        for bad in [
            String::new(),
            "   ".to_string(),
            format!("a{}b", cp(0x07)),
            "n".repeat(MCP_MAX_NAME_BYTES + 1),
        ] {
            assert!(validate_mcp_prompt_name(&bad).is_err(), "{bad:?}");
        }

        let ok = BTreeMap::from([("code".to_string(), "fn main() {\n\tok\n}".to_string())]);
        validate_mcp_prompt_arguments(&ok).unwrap();
        let many: BTreeMap<String, String> = (0..=MCP_MAX_PROMPT_ARGUMENTS)
            .map(|i| (format!("a{i}"), String::new()))
            .collect();
        assert!(validate_mcp_prompt_arguments(&many).is_err());
        for bad in [
            BTreeMap::from([(" ".to_string(), "v".to_string())]),
            BTreeMap::from([(format!("k{}", cp(0x1b)), "v".to_string())]),
            BTreeMap::from([(
                "k".to_string(),
                "v".repeat(MCP_MAX_ARGUMENT_VALUE_BYTES + 1),
            )]),
            BTreeMap::from([("k".to_string(), format!("a{}b", cp(0x0d)))]),
            BTreeMap::from([("k".to_string(), format!("a{}b", cp(0x2066)))]),
        ] {
            assert!(validate_mcp_prompt_arguments(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn mcp_name_header_mirrors_the_spec_fields_and_base64_encodes_unsafe_values() {
        assert_eq!(encode_mcp_header_value("echo"), "echo");
        // The 2026-07-28 transport's own example.
        assert_eq!(
            encode_mcp_header_value("Hello, 世界"),
            "=?base64?SGVsbG8sIOS4lueVjA==?="
        );
        assert_eq!(
            encode_mcp_header_value(" lead"),
            format!("=?base64?{}?=", STANDARD.encode(" lead"))
        );
        assert_eq!(
            encode_mcp_header_value("trail\t"),
            format!("=?base64?{}?=", STANDARD.encode("trail\t"))
        );
        // A plain value that looks like the sentinel is encoded too.
        assert_eq!(
            encode_mcp_header_value("=?base64?abc?="),
            format!("=?base64?{}?=", STANDARD.encode("=?base64?abc?="))
        );

        let params = serde_json::json!({ "name": "review", "uri": "file:///x" });
        assert_eq!(
            mcp_name_header_value("tools/call", &params).as_deref(),
            Some("review")
        );
        assert_eq!(
            mcp_name_header_value("prompts/get", &params).as_deref(),
            Some("review")
        );
        assert_eq!(
            mcp_name_header_value("resources/read", &params).as_deref(),
            Some("file:///x")
        );
        assert_eq!(mcp_name_header_value("tools/list", &params), None);
        assert_eq!(mcp_name_header_value("server/discover", &params), None);
        assert_eq!(
            mcp_name_header_value("resources/read", &serde_json::json!({ "name": "x" })),
            None
        );
    }

    #[test]
    fn catalog_is_flattened_backward_compatible_and_rust_owned() {
        // State written before resources and prompts existed still loads.
        let legacy: McpServerConfig = serde_json::from_value(serde_json::json!({
            "id": "legacy", "name": "Legacy", "command": "npx",
            "discovered_tools": [{ "name": "ping", "input_schema": {} }]
        }))
        .unwrap();
        assert_eq!(legacy.context_catalog, McpContextCatalog::default());
        assert_eq!(legacy.discovered_tools.len(), 1);

        let mut server = approved_http_server("mcp-ext-serde", "https://mcp.example.com/v1");
        server.context_catalog = McpContextCatalog {
            discovered_resources: vec![McpResourceSummary {
                uri: "file:///a".to_string(),
                name: "a".to_string(),
                mime_type: Some("text/plain".to_string()),
                ..McpResourceSummary::default()
            }],
            discovered_resource_templates: vec![McpResourceTemplateSummary {
                uri_template: "file:///{p}".to_string(),
                name: "p".to_string(),
                ..McpResourceTemplateSummary::default()
            }],
            discovered_prompts: vec![McpPromptSummary {
                name: "review".to_string(),
                arguments: vec![McpPromptArgument {
                    name: "lang".to_string(),
                    required: true,
                    ..McpPromptArgument::default()
                }],
                ..McpPromptSummary::default()
            }],
        };
        let wire = serde_json::to_value(&server).unwrap();
        assert!(wire.get("context_catalog").is_none());
        assert_eq!(wire["discovered_resources"][0]["mime_type"], "text/plain");
        assert_eq!(
            wire["discovered_resource_templates"][0]["uri_template"],
            "file:///{p}"
        );
        assert_eq!(
            wire["discovered_prompts"][0]["arguments"][0]["required"],
            true
        );
        let back: McpServerConfig = serde_json::from_value(wire).unwrap();
        assert_eq!(back.context_catalog, server.context_catalog);

        // A WebView save cannot plant entries, keeps the stored catalog while
        // the endpoint is unchanged, and clears it when the endpoint moves.
        let mut incoming = server.clone();
        incoming.name = "Renamed".to_string();
        incoming.context_catalog.discovered_resources[0].uri = "file:///planted".to_string();
        keep_rust_owned_catalog(Some(&server), &mut incoming);
        assert_eq!(incoming.context_catalog, server.context_catalog);

        let mut moved = server.clone();
        moved.url = "https://other.example.com/v1".to_string();
        keep_rust_owned_catalog(Some(&server), &mut moved);
        assert_eq!(moved.context_catalog, McpContextCatalog::default());

        let mut fresh = server.clone();
        keep_rust_owned_catalog(None, &mut fresh);
        assert_eq!(fresh.context_catalog, McpContextCatalog::default());
    }

    #[test]
    fn formatting_caps_on_char_boundaries_and_flattens_every_block_type() {
        // Hidden ASCII (tag characters), bidi overrides and isolates and
        // controls are dropped; joiners, directional marks, \n and \t stay.
        let smuggled: String = [
            "ok",
            &cp(0xe0049).to_string(),
            &cp(0xe0047).to_string(),
            &cp(0x202e).to_string(),
            "x",
            &cp(0x2066).to_string(),
            &cp(0xfff9).to_string(),
            &cp(0x7).to_string(),
            "\n\t",
            &cp(0x200d).to_string(),
            &cp(0x200f).to_string(),
            "y",
        ]
        .concat();
        assert_eq!(
            sanitize_context_text(&smuggled),
            format!("okx\n\t{}{}y", cp(0x200d), cp(0x200f))
        );

        let wide = "é".repeat(MCP_MAX_CONTEXT_TEXT_BYTES);
        let capped = finish_context(wide.clone(), 0);
        assert!(capped.truncated);
        assert!(capped.text.len() <= MCP_MAX_CONTEXT_TEXT_BYTES);
        assert_eq!(capped.original_byte_len, wide.len());
        let exact = "a".repeat(MCP_MAX_CONTEXT_TEXT_BYTES);
        assert!(!finish_context(exact, 0).truncated);

        let user_only = serde_json::json!({ "messages": [
            { "role": "user", "content": { "type": "text", "text": "First" } },
            { "role": "user", "content": { "type": "resource", "resource": {
                "uri": "file:///doc.md", "text": "Doc body"
            }}},
            { "role": "user", "content": { "type": "resource", "resource": {
                "uri": "file:///bin", "mimeType": "application/zip", "blob": "AAAAAAAA"
            }}},
            { "role": "user", "content": { "type": "resource_link",
                "uri": "file:///linked", "name": "linked" } },
            { "role": "user", "content": [
                { "type": "text", "text": "  " },
                { "type": "audio", "mimeType": "audio/wav", "data": "AAAA" }
            ]}
        ]});
        let (formatted, count) = format_prompt_messages(&user_only).unwrap();
        assert_eq!(count, 5);
        assert_eq!(formatted.omitted_binary, 2);
        assert_eq!(
            formatted.text,
            "First\n\n[resource: file:///doc.md]\nDoc body\n\n\
             [embedded binary resource omitted: file:///bin (application/zip, ~1 KiB)]\n\n\
             [resource link: linked (file:///linked)]\n\n\
             [audio omitted: audio/wav, ~1 KiB]"
        );

        assert!(format_prompt_messages(&serde_json::json!({ "messages": [] })).is_err());
        assert!(format_prompt_messages(&serde_json::json!({})).is_err());

        let several = serde_json::json!({ "contents": [
            { "uri": "file:///a", "text": "A" },
            { "uri": "file:///b", "mimeType": "image/png", "blob": "AAAA" }
        ]});
        let (formatted, mime) = format_resource_contents("file:///a", &several).unwrap();
        assert_eq!(mime, None);
        assert_eq!(formatted.omitted_binary, 1);
        assert_eq!(
            formatted.text,
            "[file:///a]\nA\n\n[binary content omitted: file:///b (image/png, ~1 KiB)]"
        );
        assert!(
            format_resource_contents("file:///a", &serde_json::json!({ "contents": [] })).is_err()
        );
    }
}
