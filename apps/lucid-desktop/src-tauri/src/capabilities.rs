// SPDX-License-Identifier: AGPL-3.0-or-later

//! Thin native client for lucidd's capability mesh API
//! (`GET /api/lucid/capabilities`, `POST /api/lucid/capabilities/invoke`).
//!
//! The control token stays here; the WebView only sees validated data.
//! Catalog entries are allowlisted (route, source, identifiers, bounded
//! display text). Every artifact is re-checked before it reaches the
//! WebView or a file: the SHA-256 digest covers the decoded bytes, the MIME
//! must be renderable, and its magic bytes must match. A private chat never
//! accepts a Public Pool result unless the user explicitly allowed it.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::collections::VecDeque;

const CAPABILITIES_PATH: &str = "/api/lucid/capabilities";
const INVOKE_PATH: &str = "/api/lucid/capabilities/invoke";
const NO_PUBLIC_FALLBACK: &str = "X-Lucid-No-Public-Fallback";
const LOCAL_ONLY: &str = "X-Lucid-Local-Only";
/// lucidd repeats a result's route and verification in these headers.
const ROUTE_HEADER: &str = "x-lucid-route";
const VERIFICATION_HEADER: &str = "x-lucid-verification";
const MAX_CATALOG_BYTES: usize = 1024 * 1024;
const MAX_CAPABILITIES: usize = 256;
const MAX_BRIDGED_PROVIDERS: usize = 32;
const MAX_INPUT_MIMES: usize = 8;
const MAX_INPUT_BYTES: usize = 25 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_OUTPUT_TEXT_BYTES: usize = 4 * 1024 * 1024;
const MAX_PARAMS_BYTES: usize = 64 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = MAX_OUTPUT_BYTES.div_ceil(3) * 4 + 64 * 1024;
const MAX_DISPLAY_CHARS: usize = 80;
const INVOKE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const CANCELLED: &str = "Capability request cancelled";
const MAX_EARLY_CANCELS: usize = 16;

/// Most private first: a catalog over `MAX_CAPABILITIES` keeps this order.
const ROUTES: [&str; 3] = ["local", "trusted-circle", "public-pool"];
const SOURCES: [&str; 3] = ["native", "bridge", "peer"];
const VERIFICATIONS: [&str; 3] = ["local", "receipt-verified", "canary-qualified"];
const SHARE_SCOPES: [&str; 3] = ["local_only", "trusted_circle", "public_pool"];

/// Inputs Desktop may send: the types lucidd can route today
/// (`phase-protocol` `known_mime`). Each is magic-byte checked before it leaves.
const INPUT_MIMES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "audio/wav",
    "audio/x-wav",
    "application/pdf",
];

/// Outputs lucidd can route today (`phase-protocol` `known_mime`; PDF is an
/// input only). Only these are offered as tools or accepted as results.
const ROUTABLE_OUTPUT_MIMES: [&str; 9] = [
    "image/png",
    "image/jpeg",
    "audio/wav",
    "audio/x-wav",
    "video/mp4",
    "model/gltf-binary",
    "text/plain",
    "text/markdown",
    "application/json",
];

/// Outputs Desktop can verify and render inline (SVG only as an image in a
/// sandboxed, network-less frame). A superset of the routable types.
const OUTPUT_MIMES: [&str; 16] = [
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/svg+xml",
    "audio/wav",
    "audio/x-wav",
    "audio/mpeg",
    "audio/ogg",
    "audio/flac",
    "video/mp4",
    "video/webm",
    "model/gltf-binary",
    "text/plain",
    "text/markdown",
    "application/json",
    "text/csv",
];

fn available(window: &tauri::WebviewWindow) -> Result<(), String> {
    require_main_window(window)?;
    if configured_tor_socks5_proxy()
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Err("The capability mesh is not yet qualified for Tor mode".into());
    }
    Ok(())
}

fn allowlisted(value: &str, allowed: &[&'static str]) -> Option<&'static str> {
    allowed
        .iter()
        .copied()
        .find(|candidate| *candidate == value)
}

/// `image.generate`, `audio.transcribe`, `mesh3d.generate`, ...
fn valid_capability_id(id: &str) -> bool {
    id.len() <= 64
        && id.contains('.')
        && id.split('.').all(|part| {
            part.as_bytes()
                .first()
                .is_some_and(|first| first.is_ascii_lowercase())
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// Same character set lucidd accepts for model and provider identifiers.
fn valid_identifier(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

fn valid_mime(mime: &str) -> bool {
    let Some((kind, subtype)) = mime.split_once('/') else {
        return false;
    };
    let token = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".+-".contains(&b))
    };
    mime.len() <= 64 && token(kind) && token(subtype)
}

/// Provider and capability names are shown next to trust labels, so they
/// may not carry control or bidirectional-override characters that could
/// disguise them.
fn valid_display_text(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && trimmed.len() == value.len()
        && value.chars().count() <= MAX_DISPLAY_CHARS
        && !value.chars().any(|ch| {
            ch.is_control()
                || matches!(ch, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
        })
}

fn text_mime(mime: &str) -> bool {
    matches!(
        mime,
        "text/plain" | "text/markdown" | "application/json" | "text/csv"
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub(crate) struct CapabilityEntry {
    capability_id: String,
    model_id: String,
    display_name: String,
    input_mimes: Vec<String>,
    output_mime: String,
    max_input_bytes: u64,
    max_output_bytes: u64,
    estimated_memory_mib: u32,
    public_share_eligible: bool,
    share_scope: &'static str,
    route: &'static str,
    provider_name: String,
    source: &'static str,
}

/// The provider's declared scope must allow the route it was reached by
/// (lucidd's `scope_allows`).
fn scope_allows_route(scope: &str, route: &str, public_share_eligible: bool) -> bool {
    match route {
        "local" => true,
        "trusted-circle" => scope != "local_only",
        "public-pool" => scope == "public_pool" && public_share_eligible,
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct BridgedProvider {
    provider_id: String,
    provider_name: String,
    capability_count: u32,
    last_heartbeat_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct CapabilityCatalog {
    capabilities: Vec<CapabilityEntry>,
    bridged_providers: Vec<BridgedProvider>,
}

fn str_field<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(serde_json::Value::as_str)
}

fn parse_entry(value: &serde_json::Value) -> Option<CapabilityEntry> {
    let capability_id = str_field(value, "capability_id").filter(|id| valid_capability_id(id))?;
    let model_id = str_field(value, "model_id").filter(|id| valid_identifier(id, 192))?;
    let display_name = str_field(value, "display_name").filter(|name| valid_display_text(name))?;
    let provider_name =
        str_field(value, "provider_name").filter(|name| valid_display_text(name))?;
    let output_mime = str_field(value, "output_mime")
        .and_then(|mime| allowlisted(mime, &ROUTABLE_OUTPUT_MIMES))?;
    let input_mimes = value.get("input_mimes")?.as_array()?;
    if input_mimes.len() > MAX_INPUT_MIMES {
        return None;
    }
    // Malformed types drop the entry; types lucidd can't route are skipped.
    let input_mimes = input_mimes
        .iter()
        .map(|mime| mime.as_str().filter(|mime| valid_mime(mime)))
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .filter(|mime| INPUT_MIMES.contains(mime))
        .map(str::to_owned)
        .collect();
    let max_input_bytes = value
        .get("max_input_bytes")
        .and_then(serde_json::Value::as_u64)
        .filter(|bytes| *bytes <= MAX_INPUT_BYTES as u64)?;
    let max_output_bytes = value
        .get("max_output_bytes")
        .and_then(serde_json::Value::as_u64)
        .filter(|bytes| (1..=MAX_OUTPUT_BYTES as u64).contains(bytes))?;
    let share_scope =
        str_field(value, "share_scope").and_then(|scope| allowlisted(scope, &SHARE_SCOPES))?;
    let estimated_memory_mib = value
        .get("estimated_memory_mib")
        .and_then(serde_json::Value::as_u64)
        .and_then(|mib| u32::try_from(mib).ok())?;
    let public_share_eligible = value.get("public_share_eligible")?.as_bool()?;
    let route = str_field(value, "route").and_then(|route| allowlisted(route, &ROUTES))?;
    let source = str_field(value, "source").and_then(|source| allowlisted(source, &SOURCES))?;
    // A peer is never this device, restricted weights never reach the pool,
    // and no route goes further than the provider's declared scope.
    if (source == "peer" && route == "local")
        || (share_scope == "public_pool" && !public_share_eligible)
        || !scope_allows_route(share_scope, route, public_share_eligible)
    {
        return None;
    }
    Some(CapabilityEntry {
        capability_id: capability_id.to_owned(),
        model_id: model_id.to_owned(),
        display_name: display_name.to_owned(),
        input_mimes,
        output_mime: output_mime.to_owned(),
        max_input_bytes,
        max_output_bytes,
        estimated_memory_mib,
        public_share_eligible,
        share_scope,
        route,
        provider_name: provider_name.to_owned(),
        source,
    })
}

fn parse_bridged_provider(value: &serde_json::Value) -> Option<BridgedProvider> {
    Some(BridgedProvider {
        provider_id: str_field(value, "provider_id")
            .filter(|id| valid_identifier(id, 128))?
            .to_owned(),
        provider_name: str_field(value, "provider_name")
            .filter(|name| valid_display_text(name))?
            .to_owned(),
        capability_count: value
            .get("capability_count")
            .and_then(serde_json::Value::as_u64)
            .and_then(|count| u32::try_from(count).ok())
            .filter(|count| *count as usize <= MAX_CAPABILITIES)?,
        last_heartbeat_ms: value.get("last_heartbeat_ms")?.as_u64()?,
    })
}

/// Most private route first; anything unknown sorts last.
fn route_rank(route: &str) -> usize {
    ROUTES
        .iter()
        .position(|known| *known == route)
        .unwrap_or(ROUTES.len())
}

/// Invalid entries are dropped one by one: a malformed bridged studio must
/// not hide valid local capabilities, and must never be shown as one. A
/// catalog over the limit is cut, never refused whole, so many Public Pool
/// offers cannot hide this device's or the Trusted Circle's: valid entries
/// are ordered this device, Trusted Circle, Public Pool (lucidd's own order
/// within each) before the cut. The body is already bounded in bytes.
fn parse_catalog(body: &serde_json::Value) -> Result<CapabilityCatalog> {
    if body.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        bail!("LUCID did not return a capability catalog");
    }
    let list = |key: &str| -> Result<&[serde_json::Value]> {
        match body.get(key) {
            None | Some(serde_json::Value::Null) => Ok(&[][..]),
            Some(value) => value
                .as_array()
                .map(Vec::as_slice)
                .context("Invalid capability catalog"),
        }
    };
    let mut seen = std::collections::HashSet::new();
    let mut capabilities: Vec<CapabilityEntry> = list("capabilities")?
        .iter()
        .filter_map(parse_entry)
        .filter(|entry| seen.insert(entry.clone()))
        .collect();
    // Stable: lucidd's ranking survives within each route.
    capabilities.sort_by_key(|entry| route_rank(entry.route));
    capabilities.truncate(MAX_CAPABILITIES);
    let mut bridged_providers: Vec<BridgedProvider> = Vec::new();
    for provider in list("bridged_providers")?
        .iter()
        .filter_map(parse_bridged_provider)
    {
        if bridged_providers.len() == MAX_BRIDGED_PROVIDERS {
            break;
        }
        if !bridged_providers
            .iter()
            .any(|known| known.provider_id == provider.provider_id)
        {
            bridged_providers.push(provider);
        }
    }
    Ok(CapabilityCatalog {
        capabilities,
        bridged_providers,
    })
}

#[tauri::command]
pub(crate) async fn list_capabilities(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<CapabilityCatalog, String> {
    available(&window)?;
    let (port, token) = ctrl.ensure_started(&app).await.map_err(|e| e.to_string())?;
    let response = ctrl
        .http
        .get(format!("http://127.0.0.1:{port}{CAPABILITIES_PATH}"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|_| "Couldn’t reach the local LUCID capability catalog.".to_string())?;
    let status = response.status();
    let bytes = read_bounded_reqwest_bytes(response, MAX_CATALOG_BYTES)
        .await
        .map_err(|_| "The capability catalog exceeded its size limit.".to_string())?;
    if status == reqwest::StatusCode::NOT_FOUND {
        // A daemon without the capability mesh simply offers none.
        return Ok(CapabilityCatalog::default());
    }
    if !status.is_success() {
        return Err(error_message(
            &bytes,
            "LUCID refused the capability catalog request",
        ));
    }
    let body: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|_| "LUCID returned an invalid capability catalog.".to_string())?;
    parse_catalog(&body).map_err(|e| e.to_string())
}

/// What the WebView asks for. `allow_public_pool` is set only after the user
/// clicked Allow on the inline Public Pool approval card for this call.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InvokeCapabilityRequest {
    capability_id: String,
    #[serde(default)]
    model_id: Option<String>,
    params: serde_json::Value,
    #[serde(default)]
    input_mime: Option<String>,
    #[serde(default)]
    input_base64: Option<String>,
    #[serde(default)]
    allow_public_pool: bool,
    /// The chat is in Local Only mode: nothing may leave this device.
    #[serde(default)]
    local_only: bool,
}

/// The exact body lucidd's `CapabilityRequest` accepts (it denies unknown fields).
#[derive(Debug, Serialize)]
struct WireInvoke<'a> {
    capability_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_id: Option<&'a str>,
    params: &'a serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_mime: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_base64: Option<&'a str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    allow_public_pool: bool,
}

impl InvokeCapabilityRequest {
    fn validate(&self) -> Result<()> {
        if !valid_capability_id(&self.capability_id) {
            bail!("Invalid capability");
        }
        if self
            .model_id
            .as_deref()
            .is_some_and(|id| !valid_identifier(id, 192))
        {
            bail!("Invalid capability model");
        }
        let params = self
            .params
            .as_object()
            .context("Capability parameters must be an object")?;
        if serde_json::to_vec(params)?.len() > MAX_PARAMS_BYTES {
            bail!("Capability parameters exceed the size limit");
        }
        match (self.input_mime.as_deref(), self.input_base64.as_deref()) {
            (None, None) => {}
            (Some(mime), Some(data)) => {
                if !INPUT_MIMES.contains(&mime) {
                    bail!("This input type can’t be sent to a capability");
                }
                let bytes = decode_bounded(data, MAX_INPUT_BYTES)?;
                validate_media_bytes(mime, &bytes)?;
            }
            _ => bail!("A capability input needs both its type and its data"),
        }
        if self.local_only && self.allow_public_pool {
            bail!("Local Only chats never run capabilities on the Public Pool");
        }
        Ok(())
    }

    fn wire(&self) -> WireInvoke<'_> {
        WireInvoke {
            capability_id: &self.capability_id,
            model_id: self.model_id.as_deref(),
            params: &self.params,
            input_mime: self.input_mime.as_deref(),
            input_base64: self.input_base64.as_deref(),
            allow_public_pool: self.allow_public_pool,
        }
    }

    /// Private chats always forbid public fallback; only an explicit
    /// per-call approval lifts that, and never in Local Only mode.
    fn privacy_headers(&self) -> Vec<(&'static str, &'static str)> {
        if self.local_only {
            vec![(LOCAL_ONLY, "true"), (NO_PUBLIC_FALLBACK, "true")]
        } else if self.allow_public_pool {
            Vec::new()
        } else {
            vec![(NO_PUBLIC_FALLBACK, "true")]
        }
    }
}

/// A verified artifact, ready to render.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct CapabilityArtifact {
    capability_id: String,
    model_id: String,
    output_mime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_base64: Option<String>,
    artifact_sha256: String,
    byte_len: u64,
    route: &'static str,
    verification: &'static str,
    provider_name: String,
    latency_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum InvokeOutcome {
    Ok {
        artifact: CapabilityArtifact,
    },
    /// HTTP 428: no Local or Trusted Circle provider, but the Public Pool has
    /// one. The WebView asks the user before anything is sent there.
    PublicApprovalRequired {
        capability_id: String,
        provider_count: u32,
        public_fallback_available: bool,
    },
}

fn decode_bounded(data: &str, cap: usize) -> Result<Vec<u8>> {
    if data.is_empty() || data.len() > cap.div_ceil(3) * 4 {
        bail!("Capability data exceeds the size limit");
    }
    let bytes = STANDARD
        .decode(data)
        .map_err(|_| anyhow!("Capability data is not valid Base64"))?;
    if bytes.is_empty() || bytes.len() > cap {
        bail!("Capability data exceeds the size limit");
    }
    Ok(bytes)
}

fn u32_le(bytes: &[u8], at: usize) -> Option<u32> {
    bytes
        .get(at..at + 4)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_le_bytes)
}

/// glTF 2.0 binary: `glTF` magic, version 2, a declared length equal to the
/// byte length, then a JSON chunk that fits.
fn valid_glb(bytes: &[u8]) -> bool {
    const JSON_CHUNK: u32 = 0x4E4F_534A;
    bytes.starts_with(b"glTF")
        && u32_le(bytes, 4) == Some(2)
        && u32_le(bytes, 8).and_then(|len| usize::try_from(len).ok()) == Some(bytes.len())
        && u32_le(bytes, 16) == Some(JSON_CHUNK)
        && u32_le(bytes, 12)
            .and_then(|len| usize::try_from(len).ok())
            .is_some_and(|len| len > 0 && len.checked_add(20).is_some_and(|end| end <= bytes.len()))
}

/// An SVG document: UTF-8 whose root element is `<svg`, after an optional
/// byte-order mark, XML declaration, comments and doctype. It is rendered
/// only as an image inside a sandboxed, network-less frame.
fn valid_svg(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut rest = text.trim_start_matches('\u{FEFF}').trim_start();
    loop {
        if let Some(tail) = rest.strip_prefix("<?xml") {
            let Some(end) = tail.find("?>") else {
                return false;
            };
            rest = tail[end + 2..].trim_start();
        } else if let Some(tail) = rest.strip_prefix("<!--") {
            let Some(end) = tail.find("-->") else {
                return false;
            };
            rest = tail[end + 3..].trim_start();
        } else if let Some(tail) = rest.strip_prefix("<!DOCTYPE") {
            // An internal subset could declare entities: refuse it.
            let Some(end) = tail.find('>') else {
                return false;
            };
            if tail[..end].contains('[') {
                return false;
            }
            rest = tail[end + 1..].trim_start();
        } else {
            break;
        }
    }
    rest.strip_prefix("<svg")
        .and_then(|tail| tail.chars().next())
        .is_some_and(|next| next.is_whitespace() || next == '>' || next == '/')
}

/// Reject content whose bytes do not match its label.
fn validate_media_bytes(mime: &str, bytes: &[u8]) -> Result<()> {
    let riff = |form: &[u8]| bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(form);
    let valid = match mime {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "image/webp" => riff(b"WEBP"),
        "image/svg+xml" => valid_svg(bytes),
        "audio/wav" | "audio/x-wav" => riff(b"WAVE"),
        "audio/mpeg" => {
            bytes.starts_with(b"ID3")
                || (bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] & 0xE0 == 0xE0)
        }
        "audio/ogg" => bytes.starts_with(b"OggS"),
        "audio/flac" => bytes.starts_with(b"fLaC"),
        "video/mp4" => bytes.get(4..8) == Some(b"ftyp"),
        "video/webm" => bytes.starts_with(b"\x1a\x45\xdf\xa3"),
        "model/gltf-binary" => valid_glb(bytes),
        "application/pdf" => bytes.starts_with(b"%PDF-"),
        "application/json" => serde_json::from_slice::<serde_json::Value>(bytes).is_ok(),
        "text/plain" | "text/markdown" | "text/csv" => std::str::from_utf8(bytes).is_ok(),
        _ => false,
    };
    if !valid {
        bail!("Capability data does not match its declared type");
    }
    Ok(())
}

/// The decoded artifact bytes, checked against type, size and digest.
fn verified_artifact_bytes(
    mime: &str,
    text: Option<&str>,
    base64: Option<&str>,
    sha256: &str,
) -> Result<Vec<u8>> {
    if !OUTPUT_MIMES.contains(&mime) {
        bail!("LUCID can’t display this artifact type");
    }
    let bytes = match (text, base64) {
        (Some(text), None) if text_mime(mime) => {
            if text.is_empty() || text.len() > MAX_OUTPUT_TEXT_BYTES {
                bail!("Capability text is empty or exceeds the size limit");
            }
            text.as_bytes().to_vec()
        }
        (None, Some(data)) if !text_mime(mime) => decode_bounded(data, MAX_OUTPUT_BYTES)?,
        _ => bail!("Capability artifact has an invalid payload"),
    };
    validate_media_bytes(mime, &bytes)?;
    if sha256.len() != 64
        || !sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || hex::encode(Sha256::digest(&bytes)) != sha256
    {
        bail!("Capability artifact integrity check failed");
    }
    Ok(bytes)
}

/// Verification never claims more than the route could earn.
fn earned_verification(route: &str, verification: &str) -> bool {
    match verification {
        "local" => route == "local",
        "receipt-verified" => matches!(route, "trusted-circle" | "public-pool"),
        "canary-qualified" => route == "public-pool",
        _ => false,
    }
}

fn parse_success(
    request: &InvokeCapabilityRequest,
    body: &serde_json::Value,
) -> Result<CapabilityArtifact> {
    if body.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        bail!("LUCID did not return a capability result");
    }
    if str_field(body, "capability_id") != Some(request.capability_id.as_str()) {
        bail!("Capability result does not match the request");
    }
    let model_id = str_field(body, "model_id")
        .filter(|id| valid_identifier(id, 192))
        .context("Capability result has an invalid model")?;
    if request.model_id.as_deref().is_some_and(|id| id != model_id) {
        bail!("Capability result came from a different model");
    }
    let route = str_field(body, "route")
        .and_then(|route| allowlisted(route, &ROUTES))
        .context("Capability result has an unknown route")?;
    let verification = str_field(body, "verification")
        .and_then(|state| allowlisted(state, &VERIFICATIONS))
        .filter(|state| earned_verification(route, state))
        .context("Capability result has unearned verification")?;
    if request.local_only && route != "local" {
        bail!("LUCID refused a capability result from another device in Local Only mode");
    }
    if route == "public-pool" && !request.allow_public_pool {
        bail!("LUCID refused a Public Pool capability result for a private chat");
    }
    let provider_name = str_field(body, "provider_name")
        .filter(|name| valid_display_text(name))
        .context("Capability result has an invalid provider name")?;
    let latency_ms = body
        .get("latency_ms")
        .and_then(serde_json::Value::as_u64)
        .context("Capability result has no latency")?;
    let output_mime = str_field(body, "output_mime").context("Capability result has no type")?;
    if !ROUTABLE_OUTPUT_MIMES.contains(&output_mime) {
        bail!("LUCID can’t display this artifact type");
    }
    let output_text = match body.get("output_text") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(value.as_str().context("Invalid capability text")?),
    };
    let output_base64 = match body.get("output_base64") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(value.as_str().context("Invalid capability data")?),
    };
    let artifact_sha256 = str_field(body, "artifact_sha256").unwrap_or_default();
    let bytes = verified_artifact_bytes(output_mime, output_text, output_base64, artifact_sha256)?;
    Ok(CapabilityArtifact {
        capability_id: request.capability_id.clone(),
        model_id: model_id.to_owned(),
        output_mime: output_mime.to_owned(),
        output_text: output_text.map(str::to_owned),
        output_base64: output_base64.map(str::to_owned),
        artifact_sha256: artifact_sha256.to_owned(),
        byte_len: bytes.len() as u64,
        route,
        verification,
        provider_name: provider_name.to_owned(),
        latency_ms,
    })
}

/// HTTP 428 from a private chat: the Public Pool could run this, but only
/// after the user says so. Anything else about a 428 is an error.
fn parse_public_approval(
    request: &InvokeCapabilityRequest,
    body: &serde_json::Value,
) -> Result<InvokeOutcome> {
    if request.local_only {
        bail!("No provider on this device offers this capability. Turn off Local Only to use your Trusted Circle.");
    }
    if request.allow_public_pool {
        bail!("The Public Pool could not run this capability");
    }
    if body.get("ok").and_then(serde_json::Value::as_bool) != Some(false)
        || str_field(body, "error") != Some("public_pool_approval_required")
        || body
            .get("public_fallback_available")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        || str_field(body, "capability_id") != Some(request.capability_id.as_str())
    {
        bail!("No provider is available for this capability");
    }
    let provider_count = body
        .get("provider_count")
        .and_then(serde_json::Value::as_u64)
        .map(|count| u32::try_from(count).unwrap_or(u32::MAX))
        .unwrap_or(0);
    Ok(InvokeOutcome::PublicApprovalRequired {
        capability_id: request.capability_id.clone(),
        provider_count,
        public_fallback_available: true,
    })
}

/// When lucidd repeats the route or verification in a header, the header
/// must say exactly what the validated body says: a single value, no other.
/// Absent headers are fine; a disagreement fails closed.
fn check_provenance_headers(
    headers: &reqwest::header::HeaderMap,
    artifact: &CapabilityArtifact,
) -> Result<()> {
    for (name, expected) in [
        (ROUTE_HEADER, artifact.route),
        (VERIFICATION_HEADER, artifact.verification),
    ] {
        let mut values = headers.get_all(name).iter();
        if let Some(first) = values.next() {
            if values.next().is_some() || first.to_str().ok() != Some(expected) {
                bail!("LUCID returned conflicting provenance for this capability result");
            }
        }
    }
    Ok(())
}

/// A short, printable message from an error body; never raw bytes.
fn error_message(bytes: &[u8], fallback: &str) -> String {
    let message = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|body| {
            body.get("error")
                .and_then(|e| e.as_str())
                .map(str::to_owned)
        })
        .map(|message| {
            message
                .chars()
                .filter(|ch| !ch.is_control())
                .take(300)
                .collect::<String>()
        })
        .filter(|message| !message.trim().is_empty());
    message.unwrap_or_else(|| fallback.to_string())
}

async fn post_invoke(
    client: &reqwest::Client,
    port: u16,
    token: &str,
    request: &InvokeCapabilityRequest,
) -> Result<InvokeOutcome, String> {
    let mut builder = client
        .post(format!("http://127.0.0.1:{port}{INVOKE_PATH}"))
        .bearer_auth(token)
        .timeout(INVOKE_TIMEOUT)
        .json(&request.wire());
    for (name, value) in request.privacy_headers() {
        builder = builder.header(name, value);
    }
    let response = builder.send().await.map_err(|error| {
        if error.is_timeout() {
            "The capability provider did not answer in time.".to_string()
        } else {
            "Couldn’t reach the local LUCID service. Try again.".to_string()
        }
    })?;
    let status = response.status();
    if status.is_success() {
        let headers = response.headers().clone();
        let bytes = read_bounded_reqwest_bytes(response, MAX_RESPONSE_BYTES)
            .await
            .map_err(|_| "The capability artifact exceeded its size limit.".to_string())?;
        let body: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|_| "LUCID returned an invalid capability result.".to_string())?;
        let artifact = parse_success(request, &body).map_err(|e| e.to_string())?;
        check_provenance_headers(&headers, &artifact).map_err(|e| e.to_string())?;
        return Ok(InvokeOutcome::Ok { artifact });
    }
    let bytes = read_bounded_reqwest_bytes(response, MAX_ERROR_BODY_BYTES)
        .await
        .unwrap_or_default();
    if status == reqwest::StatusCode::PRECONDITION_REQUIRED {
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        return parse_public_approval(request, &body).map_err(|e| e.to_string());
    }
    Err(error_message(&bytes, "The capability request failed"))
}

/// Stop can reach the native side before `invoke_capability` has reserved
/// its job (arguments are still being decoded and checked). The ids of such
/// early cancels are kept, bounded, so the request still stops: a cancel
/// records the id before signalling the slot, and an invoke checks for it
/// after reserving, so whichever runs second sees the other.
#[derive(Default)]
pub(crate) struct EarlyCancels(std::sync::Mutex<VecDeque<String>>);

impl EarlyCancels {
    fn record(&self, request_id: &str) -> Result<(), String> {
        let mut ids = self.0.lock().map_err(|_| "Job lock unavailable")?;
        if !ids.iter().any(|id| id == request_id) {
            if ids.len() == MAX_EARLY_CANCELS {
                ids.pop_front();
            }
            ids.push_back(request_id.to_string());
        }
        Ok(())
    }

    fn take(&self, request_id: &str) -> Result<bool, String> {
        let mut ids = self.0.lock().map_err(|_| "Job lock unavailable")?;
        Ok(match ids.iter().position(|id| id == request_id) {
            Some(index) => {
                ids.remove(index);
                true
            }
            None => false,
        })
    }
}

#[tauri::command]
pub(crate) async fn invoke_capability(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    request_id: String,
    request: InvokeCapabilityRequest,
) -> Result<InvokeOutcome, String> {
    available(&window)?;
    uuid::Uuid::parse_str(&request_id).map_err(|_| "Invalid request ID")?;
    // Reserve before the (up to 25 MiB) input checks so Stop can reach them.
    let (_guard, mut cancel) = lumen::reserve(
        &ctrl.capability_job,
        request_id.clone(),
        "A capability request is already running",
    )
    .map_err(|e| e.to_string())?;
    if ctrl.capability_cancels.take(&request_id)? {
        return Err(CANCELLED.into());
    }
    request.validate().map_err(|e| e.to_string())?;
    let (port, token) = ctrl.ensure_started(&app).await.map_err(|e| e.to_string())?;
    tokio::select! {
        biased;
        _ = &mut cancel => Err(CANCELLED.into()),
        outcome = post_invoke(&ctrl.http, port, &token, &request) => outcome,
    }
}

#[tauri::command]
pub(crate) fn cancel_capability(
    window: tauri::WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    request_id: String,
) -> Result<(), String> {
    require_main_window(&window)?;
    uuid::Uuid::parse_str(&request_id).map_err(|_| "Invalid request ID")?;
    ctrl.capability_cancels.record(&request_id)?;
    lumen::cancel_request(&ctrl.capability_job, &request_id)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SaveArtifactRequest {
    capability_id: String,
    output_mime: String,
    artifact_sha256: String,
    #[serde(default)]
    output_text: Option<String>,
    #[serde(default)]
    output_base64: Option<String>,
}

fn artifact_extension(mime: &str) -> Option<(&'static str, &'static str)> {
    Some(match mime {
        "image/png" => ("PNG image", "png"),
        "image/jpeg" => ("JPEG image", "jpg"),
        "image/webp" => ("WebP image", "webp"),
        "image/svg+xml" => ("SVG image", "svg"),
        "audio/wav" | "audio/x-wav" => ("WAV audio", "wav"),
        "audio/mpeg" => ("MP3 audio", "mp3"),
        "audio/ogg" => ("Ogg audio", "ogg"),
        "audio/flac" => ("FLAC audio", "flac"),
        "video/mp4" => ("MP4 video", "mp4"),
        "video/webm" => ("WebM video", "webm"),
        "model/gltf-binary" => ("glTF binary model", "glb"),
        "text/plain" => ("Text", "txt"),
        "text/markdown" => ("Markdown", "md"),
        "application/json" => ("JSON", "json"),
        "text/csv" => ("CSV", "csv"),
        _ => return None,
    })
}

fn artifact_file_name(capability_id: &str, sha256: &str, extension: &str) -> String {
    let stem: String = capability_id
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    format!("lucid-{stem}-{}.{extension}", &sha256[..12])
}

/// Saves only bytes that still match their digest, through the native save
/// dialog, never overwriting an existing file.
#[tauri::command]
pub(crate) async fn save_capability_artifact(
    window: tauri::WebviewWindow,
    app: AppHandle,
    artifact: SaveArtifactRequest,
) -> Result<bool, String> {
    require_main_window(&window)?;
    if !valid_capability_id(&artifact.capability_id) {
        return Err("Invalid capability".into());
    }
    tokio::task::spawn_blocking(move || {
        use tauri_plugin_dialog::DialogExt;
        let (label, extension) =
            artifact_extension(&artifact.output_mime).context("Unsupported artifact type")?;
        let bytes = verified_artifact_bytes(
            &artifact.output_mime,
            artifact.output_text.as_deref(),
            artifact.output_base64.as_deref(),
            &artifact.artifact_sha256,
        )?;
        let Some(path) = app
            .dialog()
            .file()
            .add_filter(label, &[extension])
            .set_file_name(artifact_file_name(
                &artifact.capability_id,
                &artifact.artifact_sha256,
                extension,
            ))
            .blocking_save_file()
        else {
            return Ok(false);
        };
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path.into_path()?)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok::<_, anyhow::Error>(true)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancel_that_arrives_before_the_job_is_reserved_still_stops_it() {
        let slot = lumen::JobSlot::default();
        let cancels = EarlyCancels::default();
        let id = "6f1c8f3e-2d4b-4c8e-9a51-0b7d2e4f6a10";
        // Stop first: nothing is reserved yet, so only the record catches it.
        cancels.record(id).unwrap();
        lumen::cancel_request(&slot, id).unwrap();
        let (guard, _cancel) = lumen::reserve(&slot, id.to_string(), "busy").unwrap();
        assert!(cancels.take(id).unwrap());
        drop(guard);
        // Consumed once: a later request with another id is unaffected.
        assert!(!cancels.take(id).unwrap());

        // Reserved first: the slot carries the signal.
        let other = "0d9e2c71-5b3a-4f6e-8c42-7a1b9e3d5f20";
        let (_guard, mut cancel) = lumen::reserve(&slot, other.to_string(), "busy").unwrap();
        assert!(!cancels.take(other).unwrap());
        cancels.record(other).unwrap();
        lumen::cancel_request(&slot, other).unwrap();
        assert!(cancel.try_recv().is_ok());
    }

    #[test]
    fn early_cancels_stay_bounded() {
        let cancels = EarlyCancels::default();
        for i in 0..(MAX_EARLY_CANCELS + 4) {
            cancels.record(&format!("id-{i}")).unwrap();
        }
        cancels.record("id-20").unwrap();
        assert_eq!(cancels.0.lock().unwrap().len(), MAX_EARLY_CANCELS);
        assert!(!cancels.take("id-0").unwrap());
        assert!(cancels
            .take(&format!("id-{}", MAX_EARLY_CANCELS + 3))
            .unwrap());
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn sha(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn png() -> Vec<u8> {
        b"\x89PNG\r\n\x1a\nnot-decoded-here".to_vec()
    }

    fn glb(json: &[u8]) -> Vec<u8> {
        let mut padded = json.to_vec();
        while !padded.len().is_multiple_of(4) {
            padded.push(b' ');
        }
        let total = 12 + 8 + padded.len();
        let mut out = Vec::new();
        out.extend_from_slice(b"glTF");
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&(padded.len() as u32).to_le_bytes());
        out.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
        out.extend_from_slice(&padded);
        out
    }

    fn entry() -> serde_json::Value {
        serde_json::json!({
            "capability_id": "image.generate",
            "model_id": "flux3-klein:q8",
            "display_name": "FLUX.3 Klein",
            "input_mimes": ["image/png"],
            "output_mime": "image/png",
            "max_input_bytes": 26214400u64,
            "max_output_bytes": 67108864u64,
            "estimated_memory_mib": 9000,
            "public_share_eligible": true,
            "share_scope": "public_pool",
            "route": "local",
            "provider_name": "Racksworth",
            "source": "bridge"
        })
    }

    fn request(capability_id: &str) -> InvokeCapabilityRequest {
        InvokeCapabilityRequest {
            capability_id: capability_id.into(),
            model_id: None,
            params: serde_json::json!({"prompt": "a lighthouse"}),
            input_mime: None,
            input_base64: None,
            allow_public_pool: false,
            local_only: false,
        }
    }

    fn success(bytes: &[u8], mime: &str, route: &str, verification: &str) -> serde_json::Value {
        serde_json::json!({
            "ok": true,
            "capability_id": "image.generate",
            "model_id": "flux3-klein:q8",
            "output_mime": mime,
            "output_base64": STANDARD.encode(bytes),
            "artifact_sha256": sha(bytes),
            "route": route,
            "verification": verification,
            "provider_name": "Racksworth",
            "latency_ms": 4100
        })
    }

    #[test]
    fn catalog_keeps_valid_entries_and_drops_each_invalid_one() {
        let mutate = |key: &str, value: serde_json::Value| {
            let mut entry = entry();
            entry[key] = value;
            entry
        };
        // A peer is never this device.
        let mut peer_local = mutate("source", serde_json::json!("peer"));
        peer_local["route"] = serde_json::json!("local");
        // Restricted weights never reach the Public Pool.
        let mut restricted = mutate("route", serde_json::json!("public-pool"));
        restricted["public_share_eligible"] = serde_json::json!(false);
        let mut public_peer = mutate("route", serde_json::json!("public-pool"));
        public_peer["source"] = serde_json::json!("peer");
        // No route goes further than the provider's declared scope.
        let mut trusted_local_only = mutate("route", serde_json::json!("trusted-circle"));
        trusted_local_only["source"] = serde_json::json!("peer");
        trusted_local_only["share_scope"] = serde_json::json!("local_only");
        let mut public_trusted_scope = public_peer.clone();
        public_trusted_scope["share_scope"] = serde_json::json!("trusted_circle");
        let mut ineligible_public_scope = mutate("share_scope", serde_json::json!("public_pool"));
        ineligible_public_scope["public_share_eligible"] = serde_json::json!(false);
        let body = serde_json::json!({
            "ok": true,
            "capabilities": [
                entry(),
                entry(),
                mutate("route", serde_json::json!("Local")),
                mutate("route", serde_json::json!("public_pool")),
                mutate("source", serde_json::json!("plugin")),
                mutate("capability_id", serde_json::json!("Image.Generate")),
                mutate("capability_id", serde_json::json!("image")),
                mutate("capability_id", serde_json::json!("image..generate")),
                mutate("model_id", serde_json::json!("../model")),
                mutate("provider_name", serde_json::json!("Local\u{202E}looP")),
                mutate("provider_name", serde_json::json!(" Racksworth")),
                mutate("provider_name", serde_json::json!("x".repeat(81))),
                mutate("display_name", serde_json::json!("line\nbreak")),
                mutate("output_mime", serde_json::json!("image/PNG")),
                mutate("input_mimes", serde_json::to_value(vec!["image/png"; 9]).unwrap()),
                mutate("estimated_memory_mib", serde_json::json!(-1)),
                mutate("public_share_eligible", serde_json::json!("yes")),
                // Renderable, but not a type lucidd can route today.
                mutate("output_mime", serde_json::json!("image/svg+xml")),
                mutate("output_mime", serde_json::json!("audio/mpeg")),
                // Descriptor limits and scope are required and bounded.
                mutate("max_input_bytes", serde_json::json!(MAX_INPUT_BYTES + 1)),
                mutate("max_output_bytes", serde_json::json!(0)),
                mutate("max_output_bytes", serde_json::json!(MAX_OUTPUT_BYTES + 1)),
                mutate("share_scope", serde_json::json!("public")),
                mutate("share_scope", serde_json::Value::Null),
                peer_local,
                restricted,
                public_peer,
                trusted_local_only,
                public_trusted_scope,
                ineligible_public_scope,
            ],
            "bridged_providers": [
                {"provider_id": "racksworth", "provider_name": "Racksworth", "capability_count": 6, "last_heartbeat_ms": 1765300000000u64},
                {"provider_id": "racksworth", "provider_name": "Duplicate", "capability_count": 1, "last_heartbeat_ms": 1},
                {"provider_id": "bad id", "provider_name": "Bad", "capability_count": 1, "last_heartbeat_ms": 1},
                {"provider_id": "huge", "provider_name": "Huge", "capability_count": 100000, "last_heartbeat_ms": 1},
            ]
        });
        let catalog = parse_catalog(&body).unwrap();
        assert_eq!(catalog.capabilities.len(), 2);
        assert_eq!(catalog.capabilities[0].route, "local");
        assert_eq!(catalog.capabilities[0].source, "bridge");
        assert_eq!(catalog.capabilities[1].route, "public-pool");
        assert_eq!(catalog.capabilities[1].source, "peer");
        // Limits and scope reach the WebView unchanged.
        let ipc = serde_json::to_value(&catalog.capabilities[0]).unwrap();
        assert_eq!(ipc["max_input_bytes"], 26214400u64);
        assert_eq!(ipc["max_output_bytes"], 67108864u64);
        assert_eq!(ipc["share_scope"], "public_pool");
        assert_eq!(catalog.bridged_providers.len(), 1);
        assert_eq!(catalog.bridged_providers[0].provider_name, "Racksworth");
        assert_eq!(catalog.bridged_providers[0].capability_count, 6);

        assert!(parse_catalog(&serde_json::json!({"ok": false})).is_err());
        assert_eq!(
            parse_catalog(&serde_json::json!({"ok": true})).unwrap(),
            CapabilityCatalog::default()
        );
        assert!(parse_catalog(&serde_json::json!({"ok": true, "capabilities": {}})).is_err());
    }

    #[test]
    fn catalog_inputs_are_limited_to_types_lucidd_routes() {
        let mut mixed = entry();
        mixed["capability_id"] = serde_json::json!("document.ocr");
        mixed["output_mime"] = serde_json::json!("text/markdown");
        mixed["input_mimes"] =
            serde_json::json!(["image/webp", "image/png", "audio/mpeg", "application/pdf"]);
        let mut malformed = mixed.clone();
        malformed["input_mimes"] = serde_json::json!(["image/png", "Image/PNG"]);
        let catalog = parse_catalog(&serde_json::json!({
            "ok": true, "capabilities": [mixed, malformed]
        }))
        .unwrap();
        assert_eq!(catalog.capabilities.len(), 1);
        assert_eq!(
            catalog.capabilities[0].input_mimes,
            vec!["image/png".to_string(), "application/pdf".to_string()]
        );
    }

    #[test]
    fn an_oversized_catalog_keeps_the_most_private_routes_instead_of_failing() {
        let offer = |route: &str, index: usize| {
            let mut entry = entry();
            entry["model_id"] = serde_json::json!(format!("model-{index}"));
            entry["route"] = serde_json::json!(route);
            if route != "local" {
                entry["source"] = serde_json::json!("peer");
            }
            entry
        };
        // Public Pool offers arrive first and alone exceed the limit.
        let mut entries: Vec<_> = (0..MAX_CAPABILITIES + 40)
            .map(|i| offer("public-pool", i))
            .collect();
        entries.extend((0..3).map(|i| offer("trusted-circle", 1000 + i)));
        entries.extend((0..2).map(|i| offer("local", 2000 + i)));
        let providers: Vec<_> = (0..MAX_BRIDGED_PROVIDERS + 5)
            .map(|i| {
                serde_json::json!({
                    "provider_id": format!("studio-{i}"), "provider_name": "Studio",
                    "capability_count": 1, "last_heartbeat_ms": 1
                })
            })
            .collect();
        let catalog = parse_catalog(&serde_json::json!({
            "ok": true, "capabilities": entries, "bridged_providers": providers
        }))
        .unwrap();
        assert_eq!(catalog.capabilities.len(), MAX_CAPABILITIES);
        let routes: Vec<_> = catalog.capabilities.iter().map(|e| e.route).collect();
        assert_eq!(routes[..2], ["local", "local"]);
        assert_eq!(routes[2..5], ["trusted-circle"; 3]);
        assert!(routes[5..].iter().all(|route| *route == "public-pool"));
        // lucidd's own order is kept within a route.
        assert_eq!(catalog.capabilities[0].model_id, "model-2000");
        assert_eq!(catalog.capabilities[2].model_id, "model-1000");
        assert_eq!(catalog.capabilities[5].model_id, "model-0");
        assert_eq!(catalog.bridged_providers.len(), MAX_BRIDGED_PROVIDERS);
        assert_eq!(catalog.bridged_providers[0].provider_id, "studio-0");
    }

    #[test]
    fn requests_are_validated_before_anything_is_sent() {
        assert!(request("image.generate").validate().is_ok());
        for id in [
            "",
            "image",
            "Image.generate",
            "image.",
            ".image",
            "image/generate",
            "image.gen erate",
        ] {
            assert!(request(id).validate().is_err(), "accepted {id:?}");
        }
        let mut bad = request("image.generate");
        bad.params = serde_json::json!(["prompt"]);
        assert!(bad.validate().is_err());
        bad.params = serde_json::json!({"prompt": "x".repeat(MAX_PARAMS_BYTES)});
        assert!(bad.validate().is_err());

        let mut model = request("image.generate");
        model.model_id = Some("../../etc/passwd".into());
        assert!(model.validate().is_err());

        let mut input = request("document.ocr");
        input.input_mime = Some("image/png".into());
        assert!(input.validate().is_err(), "data without type");
        input.input_base64 = Some(STANDARD.encode(png()));
        assert!(input.validate().is_ok());
        input.input_base64 = Some(STANDARD.encode(b"GIF89a-not-a-png"));
        assert!(input.validate().is_err(), "mislabeled input");
        input.input_base64 = Some("not base64!".into());
        assert!(input.validate().is_err());
        input.input_mime = Some("text/html".into());
        input.input_base64 = Some(STANDARD.encode(b"<html>"));
        assert!(
            input.validate().is_err(),
            "input type outside the allowlist"
        );
        // Renderable here, but lucidd can't route them: never sent.
        for (mime, bytes) in [
            ("image/webp", b"RIFF\0\0\0\0WEBPVP8 ".to_vec()),
            ("audio/mpeg", b"ID3\x04\0".to_vec()),
        ] {
            input.input_mime = Some(mime.into());
            input.input_base64 = Some(STANDARD.encode(bytes));
            assert!(input.validate().is_err(), "{mime}");
        }

        let mut local = request("image.generate");
        local.local_only = true;
        local.allow_public_pool = true;
        assert!(local.validate().is_err());
    }

    #[test]
    fn private_requests_always_forbid_public_fallback_unless_allowed_once() {
        let mut req = request("image.generate");
        assert_eq!(req.privacy_headers(), vec![(NO_PUBLIC_FALLBACK, "true")]);
        let wire = serde_json::to_value(req.wire()).unwrap();
        assert!(wire.get("allow_public_pool").is_none());

        req.allow_public_pool = true;
        assert!(req.privacy_headers().is_empty());
        let wire = serde_json::to_value(req.wire()).unwrap();
        assert_eq!(wire["allow_public_pool"], true);

        req.allow_public_pool = false;
        req.local_only = true;
        assert_eq!(
            req.privacy_headers(),
            vec![(LOCAL_ONLY, "true"), (NO_PUBLIC_FALLBACK, "true")]
        );
        // The wire body carries exactly the fields lucidd accepts.
        let wire = serde_json::to_value(req.wire()).unwrap();
        let keys: Vec<_> = wire.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, vec!["capability_id", "params"]);
    }

    #[test]
    fn artifacts_must_match_digest_type_and_magic_bytes() {
        let req = request("image.generate");
        let ok = parse_success(&req, &success(&png(), "image/png", "local", "local")).unwrap();
        assert_eq!(ok.route, "local");
        assert_eq!(ok.verification, "local");
        assert_eq!(ok.byte_len, png().len() as u64);

        let mut tampered = success(&png(), "image/png", "local", "local");
        tampered["artifact_sha256"] = serde_json::json!("00".repeat(32));
        assert!(parse_success(&req, &tampered).is_err());
        let mut upper = success(&png(), "image/png", "local", "local");
        upper["artifact_sha256"] = serde_json::json!(sha(&png()).to_ascii_uppercase());
        assert!(parse_success(&req, &upper).is_err());

        assert!(parse_success(&req, &success(&png(), "image/jpeg", "local", "local")).is_err());
        assert!(parse_success(&req, &success(b"<html>", "text/html", "local", "local")).is_err());
        assert!(parse_success(
            &req,
            &success(&png(), "application/octet-stream", "local", "local")
        )
        .is_err());
        // Renderable, but not a type lucidd routes today.
        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>";
        assert!(parse_success(&req, &success(svg, "image/svg+xml", "local", "local")).is_err());

        let mut other = success(&png(), "image/png", "local", "local");
        other["capability_id"] = serde_json::json!("video.generate");
        assert!(parse_success(&req, &other).is_err());

        let mut pinned = request("image.generate");
        pinned.model_id = Some("sdxl".into());
        assert!(parse_success(&pinned, &success(&png(), "image/png", "local", "local")).is_err());

        // Text artifacts are hashed over their UTF-8 bytes and never Base64.
        let mut text = request("text.translate");
        text.params = serde_json::json!({"text": "hola", "dst": "en"});
        let body = serde_json::json!({
            "ok": true, "capability_id": "text.translate", "model_id": "hy-mt3-7b",
            "output_mime": "text/plain", "output_text": "hello",
            "artifact_sha256": sha(b"hello"), "route": "trusted-circle",
            "verification": "receipt-verified", "provider_name": "Studio Mac", "latency_ms": 12
        });
        let artifact = parse_success(&text, &body).unwrap();
        assert_eq!(artifact.output_text.as_deref(), Some("hello"));
        let mut both = body.clone();
        both["output_base64"] = serde_json::json!(STANDARD.encode(b"hello"));
        assert!(parse_success(&text, &both).is_err());
        let mut binary_text = body.clone();
        binary_text["output_text"] = serde_json::Value::Null;
        binary_text["output_base64"] = serde_json::json!(STANDARD.encode(b"hello"));
        assert!(parse_success(&text, &binary_text).is_err());
    }

    #[test]
    fn routes_and_verification_are_allowlisted_and_earned() {
        let req = request("image.generate");
        for (route, verification, ok) in [
            ("local", "local", true),
            ("trusted-circle", "receipt-verified", true),
            ("local", "receipt-verified", false),
            ("trusted-circle", "local", false),
            ("trusted-circle", "canary-qualified", false),
            ("trusted-circle-sharded", "receipt-verified", false),
            ("peer", "receipt-verified", false),
            ("local", "spot-checked", false),
            ("local", "unknown", false),
        ] {
            assert_eq!(
                parse_success(&req, &success(&png(), "image/png", route, verification)).is_ok(),
                ok,
                "{route} / {verification}"
            );
        }
        // A private chat never accepts a Public Pool result it did not allow.
        assert!(parse_success(
            &req,
            &success(&png(), "image/png", "public-pool", "canary-qualified")
        )
        .is_err());
        let mut allowed = request("image.generate");
        allowed.allow_public_pool = true;
        assert!(parse_success(
            &allowed,
            &success(&png(), "image/png", "public-pool", "canary-qualified")
        )
        .is_ok());
        assert!(parse_success(
            &allowed,
            &success(&png(), "image/png", "public-pool", "receipt-verified")
        )
        .is_ok());
        assert!(parse_success(
            &allowed,
            &success(&png(), "image/png", "public-pool", "local")
        )
        .is_err());
        // Local Only accepts nothing from another device.
        let mut local = request("image.generate");
        local.local_only = true;
        assert!(parse_success(&local, &success(&png(), "image/png", "local", "local")).is_ok());
        assert!(parse_success(
            &local,
            &success(&png(), "image/png", "trusted-circle", "receipt-verified")
        )
        .is_err());

        let mut spoofed = success(&png(), "image/png", "local", "local");
        spoofed["provider_name"] = serde_json::json!("Racksworth\u{202E}");
        assert!(parse_success(&req, &spoofed).is_err());
    }

    #[test]
    fn public_approval_is_structured_only_for_a_matching_428() {
        let req = request("audio.speak");
        let body = serde_json::json!({
            "ok": false, "error": "public_pool_approval_required",
            "public_fallback_available": true, "capability_id": "audio.speak", "provider_count": 3
        });
        assert_eq!(
            parse_public_approval(&req, &body).unwrap(),
            InvokeOutcome::PublicApprovalRequired {
                capability_id: "audio.speak".into(),
                provider_count: 3,
                public_fallback_available: true,
            }
        );
        let serialized = serde_json::to_value(parse_public_approval(&req, &body).unwrap()).unwrap();
        assert_eq!(serialized["status"], "public_approval_required");

        for (key, value) in [
            ("error", serde_json::json!("other")),
            ("public_fallback_available", serde_json::json!(false)),
            ("capability_id", serde_json::json!("image.generate")),
            ("ok", serde_json::json!(true)),
        ] {
            let mut wrong = body.clone();
            wrong[key] = value;
            assert!(parse_public_approval(&req, &wrong).is_err(), "{key}");
        }
        // An approved retry or a Local Only chat never asks again.
        let mut allowed = request("audio.speak");
        allowed.allow_public_pool = true;
        assert!(parse_public_approval(&allowed, &body).is_err());
        let mut local = request("audio.speak");
        local.local_only = true;
        assert!(parse_public_approval(&local, &body).is_err());
    }

    #[test]
    fn media_magic_bytes_cover_every_renderable_type() {
        let glb_ok = glb(br#"{"asset":{"version":"2.0"}}"#);
        assert!(validate_media_bytes("model/gltf-binary", &glb_ok).is_ok());
        let mut short = glb_ok.clone();
        short.push(0);
        assert!(
            validate_media_bytes("model/gltf-binary", &short).is_err(),
            "length mismatch"
        );
        let mut v1 = glb_ok.clone();
        v1[4] = 1;
        assert!(
            validate_media_bytes("model/gltf-binary", &v1).is_err(),
            "glTF 1.0"
        );
        assert!(validate_media_bytes("model/gltf-binary", b"glTF").is_err());

        for (mime, bytes) in [
            ("image/png", png()),
            ("image/jpeg", b"\xff\xd8\xff\xe0jfif".to_vec()),
            ("image/webp", b"RIFF\0\0\0\0WEBPVP8 ".to_vec()),
            ("audio/wav", b"RIFF\0\0\0\0WAVEfmt ".to_vec()),
            ("audio/mpeg", b"ID3\x04\0".to_vec()),
            ("audio/mpeg", b"\xff\xfb\x90\x00".to_vec()),
            ("audio/ogg", b"OggS\0".to_vec()),
            ("audio/flac", b"fLaC\0".to_vec()),
            ("video/mp4", b"\0\0\0\x20ftypisom".to_vec()),
            ("video/webm", b"\x1a\x45\xdf\xa3\x9f".to_vec()),
            ("application/json", br#"{"a":1}"#.to_vec()),
        ] {
            assert!(validate_media_bytes(mime, &bytes).is_ok(), "{mime}");
            assert!(
                validate_media_bytes(mime, b"MZ\x90\0").is_err(),
                "{mime} accepted junk"
            );
        }
        assert!(validate_media_bytes("audio/wav", b"RIFF\0\0\0\0WEBP").is_err());

        for svg in [
            "<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
            "\u{FEFF}<?xml version=\"1.0\"?>\n<!-- art -->\n<!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" \"x\">\n<svg viewBox=\"0 0 1 1\"></svg>",
        ] {
            assert!(validate_media_bytes("image/svg+xml", svg.as_bytes()).is_ok(), "{svg}");
        }
        for svg in [
            "<html><svg></svg></html>",
            "<svgx/>",
            "<!DOCTYPE svg [<!ENTITY a \"b\">]><svg/>",
            "<?xml version=\"1.0\"",
            "",
        ] {
            assert!(
                validate_media_bytes("image/svg+xml", svg.as_bytes()).is_err(),
                "{svg}"
            );
        }
    }

    #[test]
    fn saved_artifacts_get_safe_names_and_known_extensions() {
        let digest = sha(&png());
        assert_eq!(
            artifact_file_name("mesh3d.generate", &digest, "glb"),
            format!("lucid-mesh3d-generate-{}.glb", &digest[..12])
        );
        for mime in OUTPUT_MIMES {
            assert!(artifact_extension(mime).is_some(), "{mime}");
        }
        assert!(artifact_extension("text/html").is_none());
        assert!(
            verified_artifact_bytes("image/png", None, Some(&STANDARD.encode(png())), &digest)
                .is_ok()
        );
        assert!(verified_artifact_bytes(
            "image/png",
            None,
            Some(&STANDARD.encode(png())),
            &"0".repeat(64)
        )
        .is_err());
    }

    #[test]
    fn error_bodies_become_short_printable_messages() {
        assert_eq!(
            error_message(
                br#"{"error":"no provider\u0007 for audio.speak"}"#,
                "fallback"
            ),
            "no provider for audio.speak"
        );
        assert_eq!(error_message(b"<html>", "fallback"), "fallback");
        assert_eq!(error_message(br#"{"error":"   "}"#, "fallback"), "fallback");
        assert_eq!(
            error_message(
                format!(r#"{{"error":"{}"}}"#, "x".repeat(1000)).as_bytes(),
                "f"
            )
            .len(),
            300
        );
    }

    /// Serves one HTTP response and returns the request head and body.
    async fn serve_once(
        listener: tokio::net::TcpListener,
        status: &str,
        body: serde_json::Value,
    ) -> (String, serde_json::Value) {
        serve_once_with(listener, status, "", body).await
    }

    /// `serve_once`, with extra response header lines (each ending `\r\n`).
    async fn serve_once_with(
        listener: tokio::net::TcpListener,
        status: &str,
        extra_headers: &str,
        body: serde_json::Value,
    ) -> (String, serde_json::Value) {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let body_start = loop {
            assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
            if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                break end + 4;
            }
        };
        let head = std::str::from_utf8(&request[..body_start])
            .unwrap()
            .to_ascii_lowercase();
        let length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        while request.len() < body_start + length {
            assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
        }
        let sent: serde_json::Value =
            serde_json::from_slice(&request[body_start..body_start + length]).unwrap();
        let payload = body.to_string();
        socket
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n{payload}",
                    payload.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        (head, sent)
    }

    #[test]
    fn provenance_headers_must_agree_with_the_validated_body() {
        use reqwest::header::{HeaderMap, HeaderValue};
        let req = request("image.generate");
        let local = parse_success(&req, &success(&png(), "image/png", "local", "local")).unwrap();
        let headers = |pairs: &[(&'static str, &'static str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.append(*name, HeaderValue::from_static(value));
            }
            map
        };
        // Absent, or exactly what the body says: accepted.
        assert!(check_provenance_headers(&HeaderMap::new(), &local).is_ok());
        assert!(check_provenance_headers(
            &headers(&[(ROUTE_HEADER, "local"), (VERIFICATION_HEADER, "local")]),
            &local
        )
        .is_ok());
        assert!(
            check_provenance_headers(&headers(&[(VERIFICATION_HEADER, "local")]), &local).is_ok()
        );
        // Any disagreement, repetition or odd spelling fails closed.
        for pairs in [
            vec![(ROUTE_HEADER, "trusted-circle")],
            vec![(VERIFICATION_HEADER, "receipt-verified")],
            vec![(ROUTE_HEADER, "local"), (ROUTE_HEADER, "local")],
            vec![(ROUTE_HEADER, "local, local")],
            vec![(ROUTE_HEADER, "Local")],
            vec![(ROUTE_HEADER, " local")],
            vec![(ROUTE_HEADER, "")],
        ] {
            assert!(
                check_provenance_headers(&headers(&pairs), &local).is_err(),
                "{pairs:?}"
            );
        }
        let mut odd = HeaderMap::new();
        odd.insert(ROUTE_HEADER, HeaderValue::from_bytes(b"loc\xffal").unwrap());
        assert!(check_provenance_headers(&odd, &local).is_err());
    }

    #[tokio::test]
    async fn an_invoke_whose_headers_contradict_its_body_is_refused() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let body = success(&png(), "image/png", "local", "local");

        // lucidd's own shape: headers repeat the body.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve_once_with(
            listener,
            "200 OK",
            "x-lucid-route: local\r\nx-lucid-verification: local\r\n",
            body.clone(),
        ));
        let outcome = post_invoke(&client, port, "t", &request("image.generate")).await;
        server.await.unwrap();
        assert!(matches!(outcome, Ok(InvokeOutcome::Ok { .. })));

        // A header claiming another route than the body: refused.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve_once_with(
            listener,
            "200 OK",
            "x-lucid-route: trusted-circle\r\nx-lucid-verification: local\r\n",
            body,
        ));
        let error = post_invoke(&client, port, "t", &request("image.generate"))
            .await
            .unwrap_err();
        server.await.unwrap();
        assert!(error.contains("conflicting provenance"), "{error}");
    }

    #[tokio::test]
    async fn private_invoke_sends_no_public_fallback_and_surfaces_428_then_allowed_retry() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. Private call: forbids public fallback, gets the structured 428.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let approval = serde_json::json!({
            "ok": false, "error": "public_pool_approval_required",
            "public_fallback_available": true, "capability_id": "image.generate", "provider_count": 2
        });
        let server = tokio::spawn(serve_once(listener, "428 Precondition Required", approval));
        let req = request("image.generate");
        let outcome = post_invoke(&client, port, "secret-token", &req)
            .await
            .unwrap();
        let (head, sent) = server.await.unwrap();
        assert!(head.starts_with("post /api/lucid/capabilities/invoke http/1.1\r\n"));
        assert!(head.contains("\r\nauthorization: bearer secret-token\r\n"));
        assert!(head.contains("\r\nx-lucid-no-public-fallback: true\r\n"));
        assert!(!head.contains("x-lucid-local-only"));
        assert!(sent.get("allow_public_pool").is_none());
        assert_eq!(sent["params"]["prompt"], "a lighthouse");
        assert!(matches!(
            outcome,
            InvokeOutcome::PublicApprovalRequired {
                provider_count: 2,
                ..
            }
        ));

        // 2. The user allowed it once: no header, explicit body flag, and the
        //    Public Pool artifact is accepted and verified.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve_once(
            listener,
            "200 OK",
            success(&png(), "image/png", "public-pool", "canary-qualified"),
        ));
        let mut allowed = request("image.generate");
        allowed.allow_public_pool = true;
        let outcome = post_invoke(&client, port, "secret-token", &allowed)
            .await
            .unwrap();
        let (head, sent) = server.await.unwrap();
        assert!(!head.contains("x-lucid-no-public-fallback"));
        assert_eq!(sent["allow_public_pool"], true);
        let InvokeOutcome::Ok { artifact } = outcome else {
            panic!("expected an artifact");
        };
        assert_eq!(artifact.route, "public-pool");
        assert_eq!(artifact.verification, "canary-qualified");
        assert_eq!(artifact.artifact_sha256, sha(&png()));

        // 3. Errors come back as a short message, not a raw body.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve_once(
            listener,
            "503 Service Unavailable",
            serde_json::json!({"ok": false, "error": "no provider for image.generate"}),
        ));
        let mut local = request("image.generate");
        local.local_only = true;
        let error = post_invoke(&client, port, "secret-token", &local)
            .await
            .unwrap_err();
        let (head, _) = server.await.unwrap();
        assert!(head.contains("\r\nx-lucid-local-only: true\r\n"));
        assert!(head.contains("\r\nx-lucid-no-public-fallback: true\r\n"));
        assert_eq!(error, "no provider for image.generate");
    }
}
