// SPDX-License-Identifier: AGPL-3.0-or-later

//! Native OAuth for Streamable HTTP MCP. Only Status crosses the IPC boundary.
//! The tools state lock serializes short file transactions, never browser or network I/O.

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, ensure, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::{header, Client, RequestBuilder, Response, StatusCode};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, State, WebviewWindow};
use tauri_plugin_opener::OpenerExt;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::time::timeout;
use url::Url;

use super::{
    build_web_client, close_mcp_session, is_http_mcp_approved, is_loopback_mcp_host,
    load_tools_state, mcp_http_exec_fingerprint, read_bounded_http_body, read_bounded_line,
    require_main_window, resolve_clearnet_host, snapshot_for, tools_state_lock, tor_proxy_addr,
    validate_mcp_http_server, validate_mcp_http_url, validate_outbound_web_url, write_private_file,
    AppController, McpServerConfig, McpTransport, ToolsHubSnapshot,
};

pub(super) const TOKEN_FILE: &str = "mcp-oauth-tokens.json";
const CIMD: &str = "https://phasebased.net/oauth/lucid-client.json";
const MAX_BODY: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Default)]
pub struct Status {
    oauth_connected: bool,
    oauth_store_unreadable: bool,
    oauth_scope: Option<String>,
    oauth_expires_at_ms: Option<u64>,
    oauth_requires_auth: bool,
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
struct Challenge {
    resource_metadata: Option<String>,
    scope: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Registration {
    client_id: String,
    client_secret: Option<String>,
    token_endpoint_auth_method: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Grant {
    issuer: String,
    resource: String,
    token_endpoint: String,
    registration: Registration,
    access_token: String,
    refresh_token: Option<String>,
    expires_at_ms: Option<u64>,
    scope: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
struct Entry {
    // Includes the entire approved URL, headers and optional client ID.
    binding: String,
    challenge: Option<Challenge>,
    // Keep the serialized name for compatibility with pre-registered clients.
    override_issuer: Option<String>,
    grant: Option<Grant>,
    // Stable through refresh-token rotation. Never derived from a credential.
    generation: Option<String>,
    // Invalidates late callbacks after edits, disconnects and overlapping sign-ins.
    login_id: Option<String>,
}

type Store = HashMap<String, Entry>;

pub(super) const ANONYMOUS_LOGIN: &str = "anonymous";

impl Entry {
    fn issuer(&self) -> Option<&str> {
        self.override_issuer
            .as_deref()
            .or_else(|| self.grant.as_ref().map(|g| g.issuer.as_str()))
    }

    fn generation(&self) -> &str {
        self.generation
            .as_deref()
            .unwrap_or(if self.grant.is_some() {
                "legacy"
            } else {
                ANONYMOUS_LOGIN
            })
    }

    fn disconnect(&mut self, challenge: Option<Challenge>) {
        self.override_issuer = self.issuer().map(str::to_owned);
        self.grant = None;
        self.challenge = challenge;
        self.login_id = None;
        self.generation = Some(uuid::Uuid::new_v4().to_string());
    }
}

fn read_store(dir: &Path) -> Result<Store> {
    match std::fs::read(dir.join(TOKEN_FILE)) {
        Ok(data) => serde_json::from_slice(&data).map_err(|_| anyhow!("Invalid MCP OAuth store.")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Store::new()),
        Err(_) => bail!("Cannot read the MCP OAuth store."),
    }
}

fn write_store(dir: &Path, store: &Store) -> Result<()> {
    write_private_file(&dir.join(TOKEN_FILE), &serde_json::to_vec(store)?)
        .map_err(|_| anyhow!("Cannot save the MCP OAuth store."))
}

/// Caller holds tools_state_lock. Clear before committing an endpoint change.
pub(super) fn clear(dir: &Path, id: &str) -> Result<()> {
    // Removing one server cannot authorize a reset of every other account.
    // Dispatch stays closed until the operator explicitly resets the store.
    let Ok(mut store) = read_store(dir) else {
        return Ok(());
    };
    if store.remove(id).is_some() {
        write_store(dir, &store)?;
    }
    Ok(())
}

/// Return every affected server so the caller can invalidate in-memory access.
fn disconnect(dir: &Path, id: &str) -> Result<Vec<String>> {
    let server = saved_server(dir, id)?;
    ensure!(
        server.transport == McpTransport::Http,
        "OAuth requires an HTTP MCP server."
    );
    let Ok(mut store) = read_store(dir) else {
        let ids: Vec<_> = load_tools_state(dir)
            .mcp_servers
            .into_iter()
            .filter(|s| s.transport == McpTransport::Http)
            .map(|s| s.id)
            .collect();
        for id in &ids {
            super::clear_mcp_discovery(dir, id)?;
        }
        // Preserve unreadable data in the private directory for recovery.
        let backup = dir.join(format!("{TOKEN_FILE}.unreadable-{}", uuid::Uuid::new_v4()));
        std::fs::rename(dir.join(TOKEN_FILE), backup)
            .map_err(|_| anyhow!("Cannot move the unreadable MCP OAuth store aside."))?;
        return Ok(ids);
    };
    super::clear_mcp_discovery(dir, id)?;
    let entry = store.entry(id.to_owned()).or_insert_with(|| Entry {
        binding: mcp_http_exec_fingerprint(&server),
        ..Entry::default()
    });
    entry.disconnect(None);
    write_store(dir, &store)?;
    Ok(vec![id.to_owned()])
}

pub(super) fn clear_if_changed(
    dir: &Path,
    previous: Option<&McpServerConfig>,
    server: &McpServerConfig,
) -> Result<()> {
    if previous.is_none_or(|prev| {
        super::mcp_launch_fingerprint(prev) != super::mcp_launch_fingerprint(server)
    }) {
        clear(dir, &server.id)?;
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl Grant {
    fn exposes_secret(&self, text: &str) -> bool {
        [
            Some(self.access_token.as_str()),
            self.refresh_token.as_deref(),
            self.registration.client_secret.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|secret| !secret.is_empty() && text.contains(secret))
    }

    fn exposes_json_secret(&self, value: &serde_json::Value) -> bool {
        use serde_json::Value;
        match value {
            Value::String(s) => self.exposes_secret(s),
            Value::Object(map) => map
                .iter()
                .any(|(k, v)| self.exposes_secret(k) || self.exposes_json_secret(v)),
            Value::Array(list) => list.iter().any(|v| self.exposes_json_secret(v)),
            _ => false,
        }
    }

    fn exposes_body_secret(&self, text: &str) -> bool {
        if self.exposes_secret(text) {
            return true;
        }
        if !text.contains('\\') {
            return false;
        }
        // JSON escapes are decoded before results, metadata or errors reach IPC.
        // Check each complete JSON document, including multiline SSE events.
        let exposed = |doc: &str| {
            serde_json::from_str(doc).is_ok_and(|value| self.exposes_json_secret(&value))
        };
        if exposed(text) {
            return true;
        }
        let mut event = String::new();
        for line in text.lines().chain(std::iter::once("")) {
            let line = line.trim_end_matches('\r');
            if line.is_empty() && !event.is_empty() {
                if exposed(&event) {
                    return true;
                }
                event.clear();
            } else if let Some(data) = line.strip_prefix("data:") {
                event.push_str(data);
                event.push('\n');
            }
        }
        false
    }

    fn expired(&self) -> bool {
        self.expires_at_ms.is_some_and(|t| t <= now_ms())
    }
}

/// Derive the public status and opaque revision from the same store snapshot.
pub(crate) fn populate_status(dir: &Path, servers: &mut [McpServerConfig]) {
    let store = read_store(dir);
    for server in servers {
        if server.transport != McpTransport::Http {
            server.mcp_revision = super::mcp_revision(server, ANONYMOUS_LOGIN);
            continue;
        }
        let entry = store
            .as_ref()
            .ok()
            .and_then(|entries| entries.get(&server.id))
            .filter(|e| e.binding == mcp_http_exec_fingerprint(server));
        server.mcp_revision = if store.is_ok() {
            super::mcp_revision(server, entry.map_or(ANONYMOUS_LOGIN, Entry::generation))
        } else {
            // Allow repair via Tools Hub, but do not offer stale private context.
            crate::mcp_extensions::keep_rust_owned_catalog(None, server);
            String::new()
        };
        let grant = entry.and_then(|e| e.grant.as_ref());
        let connected = grant.is_some_and(|g| !g.expired() || g.refresh_token.is_some());
        server.oauth = Some(Status {
            oauth_connected: connected,
            oauth_store_unreadable: store.is_err(),
            oauth_scope: grant.and_then(|g| {
                g.scope
                    .as_ref()
                    .filter(|scope| !g.exposes_secret(scope))
                    .cloned()
            }),
            oauth_expires_at_ms: grant.and_then(|g| g.expires_at_ms),
            oauth_requires_auth: store.is_err()
                || (!connected && entry.is_some_and(|e| e.challenge.is_some() || grant.is_some())),
        });
    }
}

fn check_tor() -> Result<()> {
    ensure!(
        tor_proxy_addr()?.is_none(),
        "MCP OAuth is disabled in Tor / TailsOS mode."
    );
    Ok(())
}

fn check_server(server: &McpServerConfig) -> Result<Url> {
    check_tor()?;
    ensure!(
        server.transport == McpTransport::Http && is_http_mcp_approved(server),
        "Approve this HTTP MCP server in Tools Hub before signing in."
    );
    ensure!(
        !server.headers.keys().any(|k| ["Authorization", "Host"]
            .iter()
            .any(|h| k.trim().eq_ignore_ascii_case(h))),
        "Remove manual Authorization and Host headers before signing in."
    );
    let url = validate_mcp_http_server(server)?;
    ensure!(
        url.fragment().is_none(),
        "MCP OAuth resource URLs cannot contain a fragment."
    );
    Ok(url)
}

fn saved_server(dir: &Path, id: &str) -> Result<McpServerConfig> {
    load_tools_state(dir)
        .mcp_servers
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| anyhow!("MCP server not found."))
}

async fn edit_entry<T>(
    dir: &Path,
    server: &McpServerConfig,
    change: impl FnOnce(&mut Entry) -> Result<T>,
) -> Result<T> {
    let _lock = tools_state_lock().lock().await;
    let saved = saved_server(dir, &server.id)?;
    let binding = mcp_http_exec_fingerprint(server);
    ensure!(
        saved.transport == McpTransport::Http
            && is_http_mcp_approved(&saved)
            && mcp_http_exec_fingerprint(&saved) == binding,
        "MCP server changed during OAuth."
    );
    let mut store = read_store(dir)?;
    let entry = store.entry(server.id.clone()).or_default();
    if entry.binding != binding {
        *entry = Entry {
            binding,
            ..Entry::default()
        };
    }
    let result = change(entry)?;
    write_store(dir, &store)?;
    Ok(result)
}

// Split only on commas outside quoted strings. A new authentication scheme
// terminates the preceding challenge even when it shares the same field line.
fn bearer_challenge(value: &str) -> Option<Challenge> {
    let (mut quoted, mut escaped) = (false, false);
    let fields = value.split(|c| {
        if escaped {
            escaped = false;
        } else if quoted && c == '\\' {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
        }
        c == ',' && !quoted
    });
    let mut result = None;
    for field in fields {
        let mut param = field.trim();
        let name = param.split([' ', '\t', '=']).next()?;
        let rest = param[name.len()..].trim_start();
        if !rest.starts_with('=') {
            if result.is_some() {
                break;
            }
            if !name.eq_ignore_ascii_case("Bearer") {
                continue;
            }
            result = Some(Challenge::default());
            param = rest;
        }
        let Some(challenge) = result.as_mut() else {
            continue;
        };
        let Some((key, raw)) = param.split_once('=') else {
            continue;
        };
        let value = raw.trim();
        let value = if let Some(q) = value.strip_prefix('"') {
            let mut chars = q.strip_suffix('"')?.chars();
            let mut out = String::new();
            while let Some(c) = chars.next() {
                out.push(if c == '\\' { chars.next()? } else { c });
            }
            out
        } else {
            value.to_string()
        };
        if key.trim().eq_ignore_ascii_case("resource_metadata") {
            challenge.resource_metadata = Some(value);
        } else if key.trim().eq_ignore_ascii_case("scope") {
            challenge.scope = Some(value);
        }
    }
    result
}

fn challenge_from(response: &Response) -> Challenge {
    response
        .headers()
        .get_all(header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .find_map(bearer_challenge)
        .unwrap_or_default()
}

fn local(url: &Url) -> bool {
    is_loopback_mcp_host(url.host_str().unwrap_or_default())
}

fn endpoint(raw: &str, allow_local: bool) -> Result<Url> {
    let url =
        validate_mcp_http_url(raw).map_err(|_| anyhow!("Invalid or insecure OAuth endpoint."))?;
    ensure!(
        url.fragment().is_none(),
        "OAuth endpoint contains a fragment."
    );
    if local(&url) {
        ensure!(allow_local, "Remote OAuth metadata cannot target loopback.");
    } else {
        validate_outbound_web_url(url.as_str(), false)?;
    }
    Ok(url)
}

// Resolve every destination, including token refreshes, immediately before use.
// The existing web client disables redirects and ambient proxies and pins DNS.
async fn pinned_client(url: &Url) -> Result<Client> {
    check_tor()?;
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("Missing OAuth host."))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| anyhow!("Missing OAuth port."))?;
    let addresses = if local(url) {
        let ip = host
            .trim_matches(['[', ']'])
            .parse()
            .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        vec![std::net::SocketAddr::new(ip, port)]
    } else {
        validate_outbound_web_url(url.as_str(), false)?;
        resolve_clearnet_host(host.to_owned(), port).await?
    };
    build_web_client(None, Some((host.trim_matches(['[', ']']), &addresses)))
}

async fn json_body<T: DeserializeOwned>(response: Response) -> Result<T> {
    ensure!(
        response.status().is_success(),
        "OAuth server returned HTTP {}.",
        response.status().as_u16()
    );
    let body = read_bounded_http_body(response, MAX_BODY)
        .await
        .map_err(|_| anyhow!("Unable to read OAuth response."))?;
    serde_json::from_str(&body).map_err(|_| anyhow!("Invalid OAuth server response."))
}

async fn metadata<T: DeserializeOwned>(urls: Vec<Url>) -> Result<T> {
    for url in urls {
        let response = pinned_client(&url)
            .await?
            .get(url)
            .header(header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| anyhow!("OAuth metadata request failed."))?;
        if matches!(
            response.status(),
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        ) {
            continue;
        }
        return json_body(response).await;
    }
    bail!("No OAuth metadata was found for this server.")
}

#[derive(Deserialize)]
struct ProtectedResource {
    resource: String,
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

#[derive(Deserialize)]
struct AuthorizationServer {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    #[serde(default)]
    client_id_metadata_document_supported: bool,
    #[serde(default)]
    authorization_response_iss_parameter_supported: bool,
    #[serde(default)]
    code_challenge_methods_supported: Vec<String>,
}

fn well_known(base: &Url, kind: &str) -> Url {
    let mut url = base.clone();
    let path = base.path().trim_end_matches('/');
    url.set_path(&format!("/.well-known/{kind}{path}"));
    url
}

fn resource_locations(url: &Url, challenge: &Challenge) -> Result<Vec<Url>> {
    if let Some(raw) = &challenge.resource_metadata {
        return Ok(vec![endpoint(raw, local(url))?]);
    }
    let mut locations = vec![well_known(url, "oauth-protected-resource")];
    if url.path() != "/" || url.query().is_some() {
        locations.push(url.join("/.well-known/oauth-protected-resource")?);
    }
    Ok(locations)
}

fn issuer_locations(issuer: &Url) -> Vec<Url> {
    let mut locations = vec![
        well_known(issuer, "oauth-authorization-server"),
        well_known(issuer, "openid-configuration"),
    ];
    if issuer.path() != "/" {
        let mut oidc = issuer.clone();
        oidc.set_path(&format!(
            "{}/.well-known/openid-configuration",
            issuer.path().trim_end_matches('/')
        ));
        locations.push(oidc);
    }
    locations
}

fn resource_id(url: &Url) -> String {
    if url.path() == "/" && url.query().is_none() {
        url.origin().ascii_serialization()
    } else {
        url.to_string()
    }
}

fn validate_scope(scope: &str) -> Result<()> {
    ensure!(
        scope.len() <= 4096
            && scope
                .bytes()
                .all(|b| matches!(b, 0x20..=0x21 | 0x23..=0x5b | 0x5d..=0x7e)),
        "Invalid OAuth scope."
    );
    Ok(())
}

async fn discover(url: &Url, challenge: Challenge) -> Result<(AuthorizationServer, String)> {
    let prm: ProtectedResource = metadata(resource_locations(url, &challenge)?).await?;
    let resource = endpoint(&prm.resource, local(url))?;
    ensure!(
        &resource == url,
        "OAuth resource does not match this MCP endpoint."
    );
    let issuer = prm
        .authorization_servers
        .first()
        .ok_or_else(|| anyhow!("No OAuth authorization server advertised."))?;
    let base = endpoint(issuer, local(url))?;
    ensure!(base.query().is_none(), "Invalid OAuth issuer.");
    let auth: AuthorizationServer = metadata(issuer_locations(&base)).await?;
    ensure!(&auth.issuer == issuer, "OAuth metadata issuer mismatch.");
    ensure!(
        auth.code_challenge_methods_supported
            .iter()
            .any(|m| m == "S256"),
        "OAuth server does not advertise PKCE S256."
    );
    endpoint(&auth.authorization_endpoint, local(&base))?;
    endpoint(&auth.token_endpoint, local(&base))?;
    let scope = challenge
        .scope
        .unwrap_or_else(|| prm.scopes_supported.join(" "));
    validate_scope(&scope)?;
    Ok((auth, scope))
}

pub(super) fn validate_client_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty() && id.len() <= 2048 && id.bytes().all(|c| c.is_ascii_graphic() || c == b' '),
        "Invalid OAuth client ID."
    );
    Ok(())
}

async fn register(
    auth: &AuthorizationServer,
    client_id: Option<&str>,
    redirect: &str,
    allow_local: bool,
) -> Result<Registration> {
    if let Some(id) =
        client_id.or_else(|| auth.client_id_metadata_document_supported.then_some(CIMD))
    {
        validate_client_id(id)?;
        return Ok(Registration {
            client_id: id.to_owned(),
            client_secret: None,
            token_endpoint_auth_method: None,
        });
    }
    let raw = auth.registration_endpoint.as_deref().ok_or_else(|| {
        anyhow!(
            "This provider requires a registered OAuth client ID. Enter one in server settings."
        )
    })?;
    let url = endpoint(raw, allow_local)?;
    let response = pinned_client(&url)
        .await?
        .post(url)
        .json(&serde_json::json!({
            "client_name": "LUCID Desktop",
            "application_type": "native",
            "redirect_uris": [redirect],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none"
        }))
        .send()
        .await
        .map_err(|_| anyhow!("OAuth client registration failed."))?;
    let registration: Registration = json_body(response).await?;
    validate_client_id(&registration.client_id)?;
    Ok(registration)
}

fn random_string() -> Result<String> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow!("Secure random generation failed."))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn s256(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

// All per-attempt secrets stay in memory until the callback is validated.
struct Attempt {
    state: String,
    verifier: String,
    redirect: String,
    issuer: String,
    require_iss: bool,
}

impl Attempt {
    fn new(auth: &AuthorizationServer, redirect: String) -> Result<Self> {
        Ok(Self {
            state: random_string()?,
            verifier: random_string()?,
            redirect,
            issuer: auth.issuer.clone(),
            require_iss: auth.authorization_response_iss_parameter_supported,
        })
    }

    fn authorize_url(
        &self,
        mut url: Url,
        client_id: &str,
        resource: &str,
        scope: &str,
    ) -> Result<Url> {
        let challenge = s256(&self.verifier);
        let params = [
            ("response_type", "code"),
            ("client_id", client_id),
            ("redirect_uri", &self.redirect),
            ("state", &self.state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("resource", resource),
        ];
        ensure!(
            !url.query_pairs()
                .any(|(k, _)| k == "scope" || params.iter().any(|(key, _)| k == *key)),
            "Ambiguous OAuth authorization endpoint."
        );
        url.query_pairs_mut().extend_pairs(params);
        if !scope.is_empty() {
            url.query_pairs_mut().append_pair("scope", scope);
        }
        Ok(url)
    }

    fn validate(&self, target: &str) -> Result<String> {
        let query = target
            .strip_prefix("/callback?")
            .ok_or_else(|| anyhow!("Invalid OAuth callback path."))?;
        let mut fields = HashMap::new();
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            ensure!(
                fields.insert(key, value).is_none(),
                "Ambiguous OAuth callback."
            );
        }
        ensure!(
            fields.get("state").is_some_and(|v| v == &self.state),
            "OAuth state mismatch."
        );
        // RFC 9207: compare the decoded value exactly, including on errors.
        match fields.get("iss") {
            Some(iss) => ensure!(iss == &self.issuer, "OAuth issuer mismatch."),
            None => ensure!(!self.require_iss, "Missing OAuth issuer."),
        }
        ensure!(
            !fields.contains_key("error"),
            "OAuth authorization was declined."
        );
        fields
            .remove("code")
            .filter(|code| !code.is_empty())
            .map(|v| v.into_owned())
            .ok_or_else(|| anyhow!("Missing OAuth authorization code."))
    }

    fn matches_state(&self, target: &str) -> bool {
        let Some(query) = target.strip_prefix("/callback?") else {
            return false;
        };
        let mut states =
            url::form_urlencoded::parse(query.as_bytes()).filter(|(key, _)| key == "state");
        states.next().is_some_and(|(_, value)| value == self.state) && states.next().is_none()
    }

    async fn callback(&self, listener: TcpListener) -> Result<String> {
        let address = listener.local_addr()?.to_string();
        timeout(Duration::from_secs(180), async {
            loop {
                let (socket, _) = listener.accept().await?;
                let mut stream = BufReader::new(socket);
                let incoming = timeout(Duration::from_secs(3), callback_target(&mut stream, &address)).await;
                let Ok(Ok(target)) = incoming else { continue; };
                let result = self.validate(&target);
                let (status, text) = if result.is_ok() {
                    ("200 OK", "Authorization received. Return to LUCID Desktop.")
                } else {
                    ("400 Bad Request", "Authorization failed. Return to LUCID Desktop.")
                };
                let reply = format!("HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{text}", text.len());
                let _ = stream.write_all(reply.as_bytes()).await;
                // An unrelated local request must not consume the one login attempt.
                if self.matches_state(&target) { return result; }
            }
        }).await.map_err(|_| anyhow!("MCP OAuth sign-in timed out."))?
    }
}

async fn callback_target(
    stream: &mut BufReader<tokio::net::TcpStream>,
    address: &str,
) -> Result<String> {
    let line = read_bounded_line(stream, 16384)
        .await?
        .ok_or_else(|| anyhow!("Empty request."))?;
    let mut fields = line.split_ascii_whitespace();
    ensure!(fields.next() == Some("GET"), "Invalid callback method.");
    let target = fields
        .next()
        .ok_or_else(|| anyhow!("Missing callback path."))?;
    ensure!(
        fields.next() == Some("HTTP/1.1") && fields.next().is_none(),
        "Invalid callback request."
    );
    let mut host = false;
    for _ in 0..64 {
        let line = read_bounded_line(stream, 8192)
            .await?
            .ok_or_else(|| anyhow!("Incomplete callback."))?;
        if line.trim().is_empty() {
            ensure!(host, "Missing callback host.");
            return Ok(target.to_string());
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("host") {
                ensure!(!host && value.trim() == address, "Invalid callback host.");
                host = true;
            }
        }
    }
    bail!("Too many callback headers.")
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    token_type: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    scope: Option<String>,
    resource: Option<String>,
}

#[derive(Debug)]
struct GrantRejected;

impl std::fmt::Display for GrantRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OAuth grant rejected. Sign in again.")
    }
}
impl std::error::Error for GrantRejected {}

async fn token_request(
    url: Url,
    registration: &Registration,
    resource: &str,
    mut form: Vec<(&str, &str)>,
) -> Result<Tokens> {
    let mut request = pinned_client(&url).await?.post(url);
    let id = registration.client_id.as_str();
    let secret = registration.client_secret.as_deref();
    form.push(("resource", resource));
    match registration
        .token_endpoint_auth_method
        .as_deref()
        .unwrap_or(if secret.is_some() {
            "client_secret_basic"
        } else {
            "none"
        }) {
        "none" => form.push(("client_id", id)),
        "client_secret_post" => {
            form.push(("client_id", id));
            form.push((
                "client_secret",
                secret.ok_or_else(|| anyhow!("Missing OAuth client secret."))?,
            ));
        }
        "client_secret_basic" => {
            let encode = |value: &str| {
                url::form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>()
            };
            request = request.basic_auth(
                encode(id),
                Some(encode(
                    secret.ok_or_else(|| anyhow!("Missing OAuth client secret."))?,
                )),
            );
        }
        _ => bail!("Unsupported OAuth client authentication method."),
    }
    let response = request
        .form(&form)
        .send()
        .await
        .map_err(|_| anyhow!("OAuth token request failed."))?;
    if matches!(
        response.status(),
        StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED
    ) {
        return Err(GrantRejected.into());
    }
    let tokens: Tokens = json_body(response).await?;
    ensure!(
        tokens.token_type.eq_ignore_ascii_case("Bearer")
            && !tokens.access_token.is_empty()
            && tokens.access_token.bytes().all(|c| c.is_ascii_graphic()),
        "Invalid OAuth bearer token."
    );
    ensure!(
        tokens.resource.as_deref().is_none_or(|r| r == resource),
        "Token resource mismatch."
    );
    if let Some(scope) = &tokens.scope {
        validate_scope(scope)?;
    }
    Ok(tokens)
}

impl Tokens {
    fn expiry(&self) -> Option<u64> {
        self.expires_in
            .map(|secs| now_ms().saturating_add(secs.saturating_mul(1000)))
    }
}

fn confirmation_message(resource: &Url, issuer: &Url, authorize: &Url, scope: &str) -> String {
    let scopes = if scope.trim().is_empty() {
        "(provider default)"
    } else {
        scope
    };
    format!(
        "Sign in to MCP at {}?\n\nAuthorization server: {}\nBrowser destination: {}\nRequested scopes: {scopes}\n\nContinue only if you trust these destinations and permissions.",
        resource.origin().ascii_serialization(),
        issuer.origin().ascii_serialization(),
        authorize.origin().ascii_serialization(),
    )
}

async fn sign_in<F: Future<Output = Result<bool>>>(
    dir: &Path,
    server: &McpServerConfig,
    confirm: impl FnOnce(String) -> F,
    open: impl FnOnce(Url) -> Result<()>,
) -> Result<()> {
    let url = check_server(server)?;
    let resource = resource_id(&url);
    let login_id = random_string()?;
    let (challenge, previous_issuer) = edit_entry(dir, server, |entry| {
        // Invalidate a call still in flight when sign-in started. A successful
        // callback rotates again, excluding calls begun during browser consent.
        entry.generation = Some(uuid::Uuid::new_v4().to_string());
        entry.login_id = Some(login_id.clone());
        Ok((entry.challenge.clone(), entry.issuer().map(str::to_owned)))
    })
    .await?;
    let challenge = match challenge {
        Some(challenge) if challenge != Challenge::default() => challenge,
        _ => initial_challenge(&url, server).await?,
    };
    let (auth, scope) = discover(&url, challenge).await?;
    ensure!(
        previous_issuer
            .as_ref()
            .is_none_or(|issuer| issuer == &auth.issuer),
        "The authorization server changed. Verify the issuer and register the MCP server again."
    );
    let issuer = Url::parse(&auth.issuer)?;
    let allow_local = local(&url) && local(&issuer);
    let authorize = endpoint(&auth.authorization_endpoint, allow_local)?;
    pinned_client(&authorize).await?;
    let token = endpoint(&auth.token_endpoint, allow_local)?;
    let active = |e: &Entry| {
        e.login_id.as_ref() == Some(&login_id) && e.binding == mcp_http_exec_fingerprint(server)
    };
    let verify = || -> Result<()> {
        check_tor()?;
        ensure!(
            read_store(dir)?.get(&server.id).is_some_and(active),
            "OAuth sign-in cancelled."
        );
        Ok(())
    };
    verify()?;
    ensure!(
        confirm(confirmation_message(&url, &issuer, &authorize, &scope)).await?,
        "OAuth sign-in cancelled."
    );
    verify()?;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let redirect = format!("http://{}/callback", listener.local_addr()?);
    let registration = register(
        &auth,
        server.oauth_client_id.as_deref(),
        &redirect,
        allow_local,
    )
    .await?;
    let attempt = Attempt::new(&auth, redirect)?;
    verify()?;
    open(attempt.authorize_url(authorize, &registration.client_id, &resource, &scope)?)?;
    let code = attempt.callback(listener).await?;
    verify()?;
    let tokens = token_request(
        token,
        &registration,
        &resource,
        vec![
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("code_verifier", &attempt.verifier),
            ("redirect_uri", &attempt.redirect),
        ],
    )
    .await?;
    edit_entry(dir, server, |entry| {
        ensure!(active(entry), "OAuth sign-in cancelled.");
        super::clear_mcp_discovery(dir, &server.id)?;
        entry.override_issuer = Some(auth.issuer.clone());
        entry.generation = Some(login_id.clone());
        entry.grant = Some(Grant {
            issuer: auth.issuer,
            resource,
            registration,
            token_endpoint: auth.token_endpoint,
            expires_at_ms: tokens.expiry(),
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            scope: tokens
                .scope
                .or_else(|| (!scope.is_empty()).then_some(scope)),
        });
        entry.challenge = None;
        entry.login_id = None;
        Ok(())
    })
    .await
}

// Sign-in is also available before Test & Discover has seen a challenge.
async fn initial_challenge(url: &Url, server: &McpServerConfig) -> Result<Challenge> {
    let client = pinned_client(url).await?;
    let mut req = client
        .post(url.clone())
        .header("MCP-Protocol-Version", super::MCP_PROTOCOL_VERSION_LATEST)
        .header("Mcp-Method", "server/discover")
        .header(header::ACCEPT, "application/json, text/event-stream");
    for (key, value) in &server.headers {
        req = req.header(key.trim(), value.trim());
    }
    let response = req.json(&serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "server/discover",
        "params": super::attach_mcp_meta(serde_json::json!({}), super::MCP_PROTOCOL_VERSION_LATEST)
    })).send().await.map_err(|_| anyhow!("Unable to contact MCP server."))?;
    Ok(if response.status() == StatusCode::UNAUTHORIZED {
        challenge_from(&response)
    } else {
        Challenge::default()
    })
}

#[tauri::command]
pub async fn start_mcp_oauth(
    window: WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    server_id: String,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    let dir = &ctrl.state_dir;
    let server = {
        let _lock = tools_state_lock().lock().await;
        let server = saved_server(dir, &server_id).map_err(|e| e.to_string())?;
        super::invalidate_mcp_access(&ctrl, &server_id);
        server
    };
    sign_in(
        dir,
        &server,
        |message| super::confirm_mcp_native(&app, "Confirm MCP OAuth Sign-In", message),
        |url| {
            app.opener()
                .open_url(url.as_str(), None::<&str>)
                .map_err(|_| anyhow!("Could not open the system browser."))
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    {
        let _lock = tools_state_lock().lock().await;
        super::invalidate_mcp_access(&ctrl, &server_id);
    }
    close_mcp_session(&server_id).await;
    snapshot_for(dir).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn disconnect_mcp_oauth(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    server_id: String,
) -> Result<ToolsHubSnapshot, String> {
    require_main_window(&window)?;
    let affected = {
        let _lock = tools_state_lock().lock().await;
        let ids = disconnect(&ctrl.state_dir, &server_id).map_err(|e| e.to_string())?;
        for id in &ids {
            super::invalidate_mcp_access(&ctrl, id);
        }
        ids
    };
    for id in affected {
        close_mcp_session(&id).await;
    }
    snapshot_for(&ctrl.state_dir).map_err(|e| e.to_string())
}

// A typed error prevents protocol negotiation and stale-session recovery from
// replaying an HTTP request after authentication has already failed.
#[derive(Debug)]
pub(super) struct AuthError {
    message: String,
    terminal: bool,
}

pub(crate) fn is_terminal_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<AuthError>()
        .is_some_and(|err| err.terminal)
}

pub(super) fn auth_error(err: anyhow::Error) -> anyhow::Error {
    if err.is::<AuthError>() {
        err
    } else {
        AuthError {
            message: err.to_string(),
            terminal: true,
        }
        .into()
    }
}

fn network_error(message: &str) -> anyhow::Error {
    AuthError {
        message: message.to_owned(),
        terminal: false,
    }
    .into()
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for AuthError {}

fn bound_entry(dir: &Path, server: &McpServerConfig) -> Result<Option<Entry>> {
    if server.transport != McpTransport::Http {
        return Ok(None);
    }
    Ok(read_store(dir)?
        .remove(&server.id)
        .filter(|entry| entry.binding == mcp_http_exec_fingerprint(server)))
}

pub(crate) fn login_generation(dir: &Path, server: &McpServerConfig) -> Result<String> {
    Ok(bound_entry(dir, server)?
        .as_ref()
        .map_or(ANONYMOUS_LOGIN, Entry::generation)
        .to_owned())
}

fn check_login(dir: &Path, server: &McpServerConfig, expected: &str) -> Result<()> {
    ensure!(
        login_generation(dir, server)? == expected,
        "MCP OAuth login changed. Start the request again."
    );
    Ok(())
}

fn current_grant(dir: &Path, server: &McpServerConfig) -> Result<Option<Grant>> {
    let Some(entry) = bound_entry(dir, server)? else {
        return Ok(None);
    };
    if let Some(grant) = &entry.grant {
        let url = check_server(server)?;
        ensure!(
            resource_id(&url) == grant.resource,
            "MCP OAuth resource changed."
        );
    }
    Ok(entry.grant)
}

async fn unauthorized(
    dir: &Path,
    server: &McpServerConfig,
    challenge: Challenge,
    rejected: Option<&str>,
    generation: &str,
) -> Result<()> {
    edit_entry(dir, server, |entry| {
        if entry.generation() == generation
            && entry.grant.as_ref().map(|g| g.access_token.as_str()) == rejected
        {
            if rejected.is_some() {
                super::clear_mcp_discovery(dir, &server.id)?;
                entry.disconnect(Some(challenge));
            } else {
                entry.challenge = Some(challenge);
            }
        }
        Ok(())
    })
    .await
}

async fn refresh(
    dir: &Path,
    server: &McpServerConfig,
    stale: &Grant,
    challenge: Challenge,
    generation: &str,
) -> Result<Grant> {
    // Never spend one rotating refresh token twice. Re-read after waiting, and
    // compare again on write so disconnect or a new login always wins.
    static REFRESH: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    let _lock = REFRESH
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let url = check_server(server)?;
    let mut grant =
        current_grant(dir, server)?.ok_or_else(|| anyhow!("MCP OAuth disconnected."))?;
    check_login(dir, server, generation)?;
    if grant.access_token != stale.access_token || grant.refresh_token != stale.refresh_token {
        return Ok(grant);
    }
    let Some(refresh_token) = &grant.refresh_token else {
        unauthorized(
            dir,
            server,
            challenge,
            Some(&grant.access_token),
            generation,
        )
        .await?;
        bail!("MCP OAuth session expired. Sign in again.");
    };
    let issuer = endpoint(&grant.issuer, local(&url))?;
    let response = token_request(
        endpoint(&grant.token_endpoint, local(&issuer))?,
        &grant.registration,
        &grant.resource,
        vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ],
    )
    .await;
    let tokens = match response {
        Err(e) if e.is::<GrantRejected>() => {
            unauthorized(
                dir,
                server,
                challenge,
                Some(&grant.access_token),
                generation,
            )
            .await?;
            return Err(e);
        }
        other => other?,
    };
    grant.expires_at_ms = tokens.expiry();
    grant.access_token = tokens.access_token;
    grant.refresh_token = tokens.refresh_token.or(grant.refresh_token);
    grant.scope = tokens.scope.or(grant.scope);
    edit_entry(dir, server, |entry| {
        ensure!(
            entry.generation() == generation
                && entry
                    .grant
                    .as_ref()
                    .is_some_and(|g| g.access_token == stale.access_token
                        && g.refresh_token == stale.refresh_token),
            "MCP OAuth session changed during refresh."
        );
        entry.grant = Some(grant);
        entry.challenge = None;
        Ok(())
    })
    .await?;
    let refreshed =
        current_grant(dir, server)?.ok_or_else(|| anyhow!("MCP OAuth disconnected."))?;
    check_login(dir, server, generation)?;
    Ok(refreshed)
}

pub(super) async fn send(
    req: RequestBuilder,
    server: &McpServerConfig,
    dir: Option<&Path>,
    allow_replay: bool,
    expected_login: Option<&str>,
) -> Result<(StatusCode, header::HeaderMap, String)> {
    send_inner(req, server, dir, allow_replay, expected_login)
        .await
        .map_err(auth_error)
}

async fn send_inner(
    req: RequestBuilder,
    server: &McpServerConfig,
    dir: Option<&Path>,
    allow_replay: bool,
    expected_login: Option<&str>,
) -> Result<(StatusCode, header::HeaderMap, String)> {
    check_tor()?;
    let (client, request) = req.build_split();
    let request = request.map_err(|_| anyhow!("Invalid MCP HTTP request."))?;
    let generation = match (dir, expected_login) {
        (Some(dir), None) => login_generation(dir, server)?,
        (Some(_), Some(id)) => id.to_owned(),
        (None, None) => String::new(),
        (None, Some(_)) => bail!("Cannot verify the MCP OAuth login."),
    };
    let verify = || -> Result<()> {
        check_tor()?;
        if let Some(dir) = dir {
            check_login(dir, server, &generation)?;
        }
        Ok(())
    };
    let mut grant = dir
        .map(|dir| current_grant(dir, server))
        .transpose()?
        .flatten();
    verify()?;
    let client = if let (Some(dir), Some(g)) = (dir, &grant) {
        ensure!(
            request.url() == &check_server(server)?,
            "MCP OAuth request destination mismatch."
        );
        let client = pinned_client(request.url()).await?;
        if g.expired() {
            grant = Some(refresh(dir, server, g, Challenge::default(), &generation).await?);
        }
        client
    } else {
        client
    };

    for attempt in 0..=1 {
        let mut req = request
            .try_clone()
            .ok_or_else(|| anyhow!("Cannot retry MCP request."))?;
        if let Some(g) = &grant {
            let mut bearer = header::HeaderValue::from_str(&format!("Bearer {}", g.access_token))
                .map_err(|_| anyhow!("Invalid MCP OAuth credential."))?;
            bearer.set_sensitive(true);
            req.headers_mut().insert(header::AUTHORIZATION, bearer);
        }
        // DNS and refresh can both outlive a disconnect or an account change.
        verify()?;
        let response = client
            .execute(req)
            .await
            .map_err(|_| network_error("Unable to reach MCP HTTP endpoint."))?;
        verify()?;
        match response.status() {
            StatusCode::FORBIDDEN => bail!("MCP HTTP 403. Access denied by the server."),
            StatusCode::UNAUTHORIZED => {
                let challenge = challenge_from(&response);
                if let Some(dir) = dir {
                    if let (Some(stale), 0) = (&grant, attempt) {
                        grant = Some(refresh(dir, server, stale, challenge, &generation).await?);
                        ensure!(
                            allow_replay,
                            "MCP HTTP 401. Credentials refreshed, but this request cannot be replayed. Start the call again."
                        );
                        continue;
                    }
                    unauthorized(
                        dir,
                        server,
                        challenge,
                        grant.as_ref().map(|g| g.access_token.as_str()),
                        &generation,
                    )
                    .await?;
                }
                bail!("MCP HTTP 401. Sign in or configure an Authorization header in Tools Hub.");
            }
            status => {
                let headers = response.headers().clone();
                let text = read_bounded_http_body(response, super::MAX_MCP_HTTP_RESPONSE_BYTES)
                    .await
                    .map_err(|err| network_error(&err.to_string()))?;
                verify()?;
                // A gateway can echo Authorization in a diagnostic or HTTP error.
                // Never persist that text as last_status or forward it to the WebView.
                if let Some(g) = &grant {
                    ensure!(
                        !g.exposes_body_secret(&text)
                            && !headers
                                .values()
                                .filter_map(|v| v.to_str().ok())
                                .any(|v| g.exposes_secret(v)),
                        "MCP server echoed an OAuth credential. Response discarded."
                    );
                }
                return Ok((status, headers, text));
            }
        }
    }
    unreachable!("only the first 401 can retry")
}

#[cfg(test)]
mod tests {
    use super::super::{mcp_http_exchange, save_tools_state, ToolsHubState};
    use super::*;
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    use tokio::sync::mpsc;

    fn approved(url: &str) -> McpServerConfig {
        let mut server: McpServerConfig = serde_json::from_value(json!({
            "name": "Test MCP", "id": uuid::Uuid::new_v4().to_string(),
            "transport": "http", "url": url, "oauth_connected": true, "oauth_scope": "forged"
        }))
        .unwrap();
        assert!(server.oauth.is_none());
        server.approved_http_fingerprint = Some(mcp_http_exec_fingerprint(&server));
        server
    }

    fn save(dir: &Path, server: &McpServerConfig) {
        save_tools_state(
            dir,
            &ToolsHubState {
                mcp_servers: vec![server.clone()],
                ..ToolsHubState::default()
            },
        )
        .unwrap();
    }

    async fn approve(_: String) -> Result<bool> {
        Ok(true)
    }

    fn auth_document(base: &str) -> Value {
        json!({
            "issuer": format!("{base}/tenant"),
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "registration_endpoint": format!("{base}/register"),
            "code_challenge_methods_supported": ["S256"],
            "authorization_response_iss_parameter_supported": true
        })
    }

    #[test]
    fn challenges_respect_quotes_schemes_and_case() {
        let parsed = bearer_challenge(r#"Basic realm="one,two", BeArEr realm="x\",y", RESOURCE_METADATA = "https://example.org/meta?x=a,b", scope="tools:read tools:write", Digest scope="wrong""#).unwrap();
        assert_eq!(
            parsed.resource_metadata.as_deref(),
            Some("https://example.org/meta?x=a,b")
        );
        assert_eq!(parsed.scope.as_deref(), Some("tools:read tools:write"));
        assert_eq!(
            bearer_challenge("Bearer scope=read")
                .unwrap()
                .scope
                .as_deref(),
            Some("read")
        );
        assert_eq!(bearer_challenge("Bearer"), Some(Challenge::default()));
        assert_eq!(
            bearer_challenge(r#"Digest realm="Bearer", scope="wrong""#),
            None
        );
        assert!(bearer_challenge("Bearer scope=\"unterminated").is_none());
    }

    #[test]
    fn pkce_and_callback_validate_before_handling_errors() {
        assert_eq!(
            s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let auth = serde_json::from_value(auth_document("https://issuer.example")).unwrap();
        let mut attempt = Attempt::new(&auth, "http://127.0.0.1:4567/callback".into()).unwrap();
        assert_eq!(attempt.verifier.len(), 43);
        assert_ne!(attempt.state, attempt.verifier);
        let valid = format!("/callback?state={}&code=right", attempt.state);
        let issuer = "&iss=https%3A%2F%2Fissuer.example%2Ftenant";
        assert_eq!(
            attempt.validate(&format!("{valid}{issuer}")).unwrap(),
            "right"
        );
        for bad in [
            valid.clone(),
            format!("{valid}{issuer}/"),
            format!("{valid}{issuer}&code=wrong"),
            format!("{valid}{issuer}&iss=wrong"),
            format!("{valid}{issuer}&state=wrong"),
            format!("{valid}&iss=https://ISSUER.example/tenant"),
            format!("/callback?state=wrong&code=right{issuer}"),
            format!("/callback?code=right{issuer}"),
            format!("/other?state={}&code=right{issuer}", attempt.state),
        ] {
            assert!(attempt.validate(&bad).is_err());
        }
        attempt.require_iss = false;
        assert_eq!(attempt.validate(&valid).unwrap(), "right");
        assert!(attempt.validate(&format!("{valid}&iss=other")).is_err());
        let error = attempt
            .validate(&format!("{valid}&iss=other&error=secret"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("issuer mismatch") && !error.contains("secret"));
        assert!(attempt
            .authorize_url(
                Url::parse("https://example.org/auth?resource=other").unwrap(),
                "client",
                "resource",
                ""
            )
            .is_err());
    }

    #[test]
    fn native_approval_and_ssrf_guards_fail_closed() {
        let mut server = approved("https://mcp.example.org/mcp");
        server.oauth_client_id = Some("modified".into());
        assert!(check_server(&server).is_err());
        server.approved_http_fingerprint = None;
        assert!(check_server(&server).is_err());
        server
            .headers
            .insert("AUTHORIZATION".into(), "manual".into());
        server.approved_http_fingerprint = Some(mcp_http_exec_fingerprint(&server));
        assert!(check_server(&server).is_err());
        server.transport = McpTransport::Stdio;
        assert!(check_server(&server).is_err());
        for invalid in [
            "http://example.org",
            "https://192.168.1.2",
            "https://169.254.169.254",
            "https://[::ffff:127.0.0.1]/",
            "https://[fc00::a]/",
            "https://router.internal/",
            "https://secret@public.example/",
            "https://public.example/#fragment",
            "file:///etc/passwd",
        ] {
            assert!(endpoint(invalid, true).is_err(), "{invalid}");
        }
        assert!(endpoint("http://127.0.0.1:1234", false).is_err());
        assert!(endpoint("http://127.0.0.1:1234", true).is_ok());
        assert!(endpoint("http://localhost:1234", true).is_ok());
        assert!(endpoint("http://[::1]:1234", true).is_ok());
        assert!(validate_client_id("client\nhidden").is_err());
        assert!(validate_scope("scope\nhidden").is_err());
    }

    #[tokio::test]
    async fn wrong_state_does_not_end_the_loopback_login() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect = format!("http://{}/callback", listener.local_addr().unwrap());
        let auth = serde_json::from_value(auth_document("https://issuer.example")).unwrap();
        let attempt = Attempt::new(&auth, redirect.clone()).unwrap();
        let callback = async {
            let client = Client::builder().no_proxy().build().unwrap();
            for (state, status) in [
                ("unrelated", StatusCode::BAD_REQUEST),
                (attempt.state.as_str(), StatusCode::OK),
            ] {
                let reply = client
                    .get(&redirect)
                    .query(&[
                        ("code", "accepted"),
                        ("state", state),
                        ("iss", &attempt.issuer),
                    ])
                    .send()
                    .await
                    .unwrap();
                assert_eq!(reply.status(), status);
            }
        };
        let (code, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(attempt.callback(listener), callback)
        })
        .await
        .unwrap();
        assert_eq!(code.unwrap(), "accepted");
    }

    #[tokio::test]
    async fn tor_blocks_login_and_refresh_before_io() {
        // Set Tor in a child process so unrelated parallel tests retain their environment.
        if std::env::var_os("LUCID_OAUTH_TOR_TEST").is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tools_hub::mcp_oauth::tests::tor_blocks_login_and_refresh_before_io",
                ])
                .env("LUCID_OAUTH_TOR_TEST", "yes")
                .env("LUCID_TOR_SOCKS5", "127.0.0.1:9050")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let mut server = approved("https://example.org/mcp");
        server.server_instructions = Some("Pre-Tor instructions".into());
        save(temp.path(), &server);
        let snapshot = snapshot_for(temp.path()).unwrap();
        assert!(snapshot.mcp_locked_by_tor);
        assert!(snapshot.state.mcp_servers[0].server_instructions.is_none());
        let err = sign_in(temp.path(), &server, approve, |_| {
            panic!("browser opened under Tor")
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Tor"));
        let err = refresh(
            temp.path(),
            &server,
            &test_grant(&server),
            Challenge::default(),
            "legacy",
        )
        .await
        .err()
        .unwrap();
        assert!(err.to_string().contains("Tor"));
        assert!(!temp.path().join(TOKEN_FILE).exists());
    }

    fn test_grant(server: &McpServerConfig) -> Grant {
        let url = Url::parse(&server.url).unwrap();
        Grant {
            issuer: url.origin().ascii_serialization(),
            resource: resource_id(&url),
            token_endpoint: url.join("/token").unwrap().to_string(),
            registration: Registration {
                client_id: "client".into(),
                client_secret: None,
                token_endpoint_auth_method: None,
            },
            access_token: "old-access".into(),
            refresh_token: Some("old-refresh".into()),
            expires_at_ms: None,
            scope: Some("tools:read".into()),
        }
    }

    async fn store_grant(dir: &Path, server: &McpServerConfig, grant: Grant) {
        save(dir, server);
        edit_entry(dir, server, |entry| {
            entry.grant = Some(grant);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn edits_disconnect_and_stale_saves_cannot_retarget_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let server = approved("https://example.org/tools");
        for url in [
            "https://other.example/tools",
            "https://example.org:8443/tools",
            "https://example.org/other",
        ] {
            store_grant(dir, &server, test_grant(&server)).await;
            clear_if_changed(dir, Some(&server), &server).unwrap();
            assert!(current_grant(dir, &server).unwrap().is_some());
            let mut edited = approved(url);
            edited.id.clone_from(&server.id);
            assert!(current_grant(dir, &edited).unwrap().is_none());
            clear_if_changed(dir, Some(&server), &edited).unwrap();
            assert!(current_grant(dir, &server).unwrap().is_none());
            save(dir, &edited);
            assert!(edit_entry(dir, &server, |_| Ok(())).await.is_err());
        }
        assert!(!std::fs::read_to_string(dir.join(TOKEN_FILE))
            .unwrap()
            .contains("old-refresh"));
        assert!(current_grant(dir, &server).unwrap().is_none());
    }

    #[test]
    fn bad_store_does_not_lock_the_hub_or_enable_anonymous_dispatch() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut server = approved("https://example.org/mcp");
        let mut other = approved("https://second.example.org/mcp");
        server.server_instructions = Some("Private".into());
        other.server_instructions = Some("Also private".into());
        save_tools_state(
            dir,
            &ToolsHubState {
                mcp_servers: vec![server.clone(), other.clone()],
                ..ToolsHubState::default()
            },
        )
        .unwrap();
        std::fs::write(dir.join(TOKEN_FILE), b"{invalid").unwrap();
        let snapshot = snapshot_for(dir).unwrap();
        let status = snapshot.state.mcp_servers[0].oauth.as_ref().unwrap();
        assert!(snapshot
            .state
            .mcp_servers
            .iter()
            .all(|s| s.mcp_revision.is_empty() && s.server_instructions.is_none()));
        assert!(
            status.oauth_store_unreadable && status.oauth_requires_auth && !status.oauth_connected
        );
        assert!(login_generation(dir, &server).is_err());
        assert!(current_grant(dir, &server).is_err());
        assert_eq!(std::fs::read(dir.join(TOKEN_FILE)).unwrap(), b"{invalid");
        clear(dir, &server.id).unwrap();
        assert_eq!(std::fs::read(dir.join(TOKEN_FILE)).unwrap(), b"{invalid");
        assert_eq!(
            disconnect(dir, &server.id).unwrap(),
            vec![server.id, other.id]
        );
        assert!(load_tools_state(dir)
            .mcp_servers
            .iter()
            .all(|s| s.server_instructions.is_none()));
        assert!(read_store(dir).unwrap().is_empty());
        assert!(std::fs::read_dir(dir).unwrap().flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("{TOKEN_FILE}.unreadable-"))
        }));
    }

    struct Request {
        path: String,
        headers: String,
        body: String,
    }

    impl Request {
        fn form(&self) -> HashMap<String, String> {
            url::form_urlencoded::parse(self.body.as_bytes())
                .into_owned()
                .collect()
        }
    }

    struct Mock {
        base: String,
        requests: mpsc::UnboundedReceiver<Request>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Mock {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    type Reply = (u16, String, Value);

    fn ok(value: Value) -> Reply {
        (200, String::new(), value)
    }
    fn missing() -> Reply {
        (404, String::new(), Value::Null)
    }

    impl Mock {
        async fn start(script: impl FnOnce(&str) -> Vec<Reply>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let replies = script(&base);
            let (tx, requests) = mpsc::unbounded_channel();
            let task = tokio::spawn(async move {
                for (status, extra, value) in replies {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut socket = BufReader::new(socket);
                    let mut first = String::new();
                    socket.read_line(&mut first).await.unwrap();
                    let mut headers = String::new();
                    let mut len = 0;
                    loop {
                        let mut line = String::new();
                        let count = socket.read_line(&mut line).await.unwrap();
                        if count == 0 || line.trim().is_empty() {
                            break;
                        }
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap();
                        }
                        headers.push_str(&line);
                    }
                    let mut buf = vec![0; len];
                    socket.read_exact(&mut buf).await.unwrap();
                    tx.send(Request {
                        path: first.split_whitespace().nth(1).unwrap().into(),
                        headers,
                        body: String::from_utf8(buf).unwrap(),
                    })
                    .unwrap();
                    let body = value.to_string();
                    let reply = format!("HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
                    socket.write_all(reply.as_bytes()).await.unwrap();
                }
            });
            Self {
                base,
                requests,
                task,
            }
        }

        fn next(&mut self, expected: &str) -> Request {
            let req = self.requests.try_recv().unwrap();
            assert_eq!(req.path, expected);
            req
        }
    }

    fn prm(base: &str) -> Value {
        json!({"resource": format!("{base}/mcp"),"authorization_servers":[format!("{base}/tenant")],
            "scopes_supported":["default","other"]})
    }

    #[tokio::test]
    async fn discovery_uses_path_then_root_and_oidc_fallback() {
        let mut mock = Mock::start(|base| {
            vec![
                missing(),
                ok(prm(base)),
                missing(),
                missing(),
                ok(auth_document(base)),
            ]
        })
        .await;
        let url = Url::parse(&format!("{}/mcp", mock.base)).unwrap();
        let (auth, scope) = discover(&url, Challenge::default()).await.unwrap();
        assert_eq!(scope, "default other");
        assert_eq!(auth.issuer, format!("{}/tenant", mock.base));
        for path in [
            "/.well-known/oauth-protected-resource/mcp",
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-authorization-server/tenant",
            "/.well-known/openid-configuration/tenant",
            "/tenant/.well-known/openid-configuration",
        ] {
            mock.next(path);
        }
    }

    #[tokio::test]
    async fn discovery_rejects_wrong_resource_wrong_issuer_and_pkce_downgrade() {
        for (field, value, reason) in [
            ("resource", json!("https://other.example/mcp"), "resource"),
            ("issuer", json!("https://other.example"), "issuer"),
            ("code_challenge_methods_supported", json!(["plain"]), "S256"),
            ("token_endpoint", json!("https://10.0.0.2/token"), "private"),
        ] {
            let mock = Mock::start(|base| {
                let mut resource = prm(base);
                let mut auth = auth_document(base);
                if field == "resource" {
                    resource[field] = value;
                } else {
                    auth[field] = value;
                }
                vec![ok(resource), ok(auth)]
            })
            .await;
            let error = discover(
                &Url::parse(&format!("{}/mcp", mock.base)).unwrap(),
                Challenge::default(),
            )
            .await
            .err()
            .unwrap();
            assert!(error.to_string().contains(reason), "{error}");
        }
    }

    #[tokio::test]
    async fn explicit_id_then_cimd_then_dynamic_registration() {
        let mut mock = Mock::start(|_| vec![ok(json!({"client_id":"registered"}))]).await;
        let mut auth: AuthorizationServer =
            serde_json::from_value(auth_document(&mock.base)).unwrap();
        auth.client_id_metadata_document_supported = true;
        let redirect = "http://127.0.0.1:4567/callback";
        assert_eq!(
            register(&auth, Some("explicit"), redirect, true)
                .await
                .unwrap()
                .client_id,
            "explicit"
        );
        assert_eq!(
            register(&auth, None, redirect, true)
                .await
                .unwrap()
                .client_id,
            CIMD
        );
        assert!(mock.requests.try_recv().is_err());
        auth.client_id_metadata_document_supported = false;
        assert_eq!(
            register(&auth, None, redirect, true)
                .await
                .unwrap()
                .client_id,
            "registered"
        );
        let body: Value = serde_json::from_str(&mock.next("/register").body).unwrap();
        assert_eq!(body["redirect_uris"], json!([redirect]));
        assert_eq!(body["token_endpoint_auth_method"], "none");
        auth.registration_endpoint = None;
        assert!(register(&auth, None, redirect, true).await.is_err());
    }

    fn callback_for(url: &Url, issuer: &str) -> Url {
        let params: HashMap<_, _> = url.query_pairs().into_owned().collect();
        let mut callback = Url::parse(&params["redirect_uri"]).unwrap();
        assert_eq!(callback.host_str(), Some("127.0.0.1"));
        assert!(callback.port().is_some());
        assert_eq!(callback.path(), "/callback");
        callback
            .query_pairs_mut()
            .append_pair("code", "auth-code")
            .append_pair("iss", issuer)
            .append_pair("state", &params["state"]);
        callback
    }

    fn challenge(base: &str) -> Reply {
        (401,format!("WWW-Authenticate: Basic realm=\"test\"\r\nWWW-Authenticate: Bearer resource_metadata=\"{base}/protected\", scope=\"tools:read\", error_description=\"DO_NOT_EXPOSE\"\r\n"),Value::Null)
    }

    #[tokio::test]
    async fn native_approval_shows_scopes_and_origins_before_registration_or_browser() {
        let mut mock =
            Mock::start(|base| vec![challenge(base), ok(prm(base)), ok(auth_document(base))]).await;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let server = approved(&format!("{}/mcp", mock.base));
        save(dir, &server);
        let prior_login = login_generation(dir, &server).unwrap();
        let error = sign_in(
            dir,
            &server,
            |message| {
                assert!(message.contains(&format!("Authorization server: {}", mock.base)));
                assert!(message.contains("Requested scopes: tools:read"));
                assert!(!message.contains("DO_NOT_EXPOSE"));
                std::future::ready(Ok(false))
            },
            |_| panic!("browser opened without approval"),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        assert_ne!(login_generation(dir, &server).unwrap(), prior_login);
        mock.next("/mcp");
        mock.next("/protected");
        mock.next("/.well-known/oauth-authorization-server/tenant");
        assert!(mock.requests.try_recv().is_err());
        assert!(current_grant(dir, &server).unwrap().is_none());
    }

    async fn exchange(dir: &Path, server: &McpServerConfig) -> Result<Value> {
        mcp_http_exchange(
            server,
            Some(dir),
            "tools/list",
            json!({}),
            Duration::from_secs(5),
            None,
        )
        .await
        .map(|r| r.0)
    }

    #[tokio::test]
    async fn http_login_and_401_rotation_keep_secrets_native() {
        let mut mock = Mock::start(|base| vec![
            challenge(base),ok(prm(base)),ok(auth_document(base)),
            ok(json!({"client_id":"dcr-id","client_secret":"dcr-secret","token_endpoint_auth_method":"client_secret_post"})),
            ok(json!({"access_token":"first-access","token_type":"Bearer","refresh_token":"first-refresh","scope":"tools:read","expires_in":3600})),
            challenge(base),
            ok(json!({"access_token":"second-access","token_type":"bearer","refresh_token":"second-refresh","expires_in":3600})),
            ok(json!({"jsonrpc":"2.0","id":1,"result":{"supportedVersions":["2026-07-28"]}})),
            ok(json!({"jsonrpc":"2.0","id":2,"result":{"tools":[]}})),
        ]).await;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let resource = format!("{}/mcp", mock.base);
        let server = approved(&resource);
        save(dir, &server);
        let anonymous = login_generation(dir, &server).unwrap();
        let error = exchange(dir, &server).await.unwrap_err();
        assert!(error.is::<AuthError>());
        assert!(error.to_string().contains("401"));
        assert!(!error.to_string().contains("DO_NOT_EXPOSE"));
        let shown = snapshot_for(dir).unwrap();
        assert!(
            shown.state.mcp_servers[0]
                .oauth
                .as_ref()
                .unwrap()
                .oauth_requires_auth
        );
        assert!(!mock.next("/mcp").headers.contains("authorization:"));
        let mut authorization = None;
        let mut callback_task = None;
        timeout(
            Duration::from_secs(10),
            sign_in(dir, &server, approve, |url| {
                let callback = callback_for(&url, &format!("{}/tenant", mock.base));
                authorization = Some(url);
                callback_task = Some(tokio::spawn(async move {
                    let response = Client::builder()
                        .no_proxy()
                        .build()
                        .unwrap()
                        .get(callback)
                        .send()
                        .await
                        .unwrap();
                    assert!(response.status().is_success());
                    let body = response.text().await.unwrap();
                    assert!(!body.contains("auth-code"));
                }));
                Ok(())
            }),
        )
        .await
        .unwrap()
        .unwrap();
        callback_task.unwrap().await.unwrap();
        let login = login_generation(dir, &server).unwrap();
        assert_ne!(login, anonymous);
        assert_eq!(
            read_store(dir).unwrap()[&server.id].override_issuer,
            Some(format!("{}/tenant", mock.base))
        );
        let authorization = authorization.unwrap();
        let params: HashMap<_, _> = authorization.query_pairs().into_owned().collect();
        assert_eq!(params["client_id"], "dcr-id");
        assert_eq!(params["scope"], "tools:read");
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(params["resource"], resource);
        assert!(!authorization.as_str().contains("dcr-secret"));
        mock.next("/protected");
        mock.next("/.well-known/oauth-authorization-server/tenant");
        let dcr: Value = serde_json::from_str(&mock.next("/register").body).unwrap();
        assert_eq!(dcr["redirect_uris"][0], params["redirect_uri"]);
        let exchange_form = mock.next("/token").form();
        assert_eq!(
            s256(&exchange_form["code_verifier"]),
            params["code_challenge"]
        );
        assert_eq!(exchange_form["resource"], resource);
        assert_eq!(exchange_form["code"], "auth-code");
        assert_eq!(exchange_form["client_secret"], "dcr-secret");
        assert_eq!(exchange_form["redirect_uri"], params["redirect_uri"]);
        assert_eq!(exchange(dir, &server).await.unwrap(), json!({"tools":[]}));
        assert_eq!(login_generation(dir, &server).unwrap(), login);
        let first = mock.next("/mcp");
        assert!(first.headers.contains("Bearer first-access"));
        let refresh = mock.next("/token").form();
        assert_eq!(refresh["grant_type"], "refresh_token");
        assert_eq!(refresh["resource"], resource);
        assert_eq!(refresh["refresh_token"], "first-refresh");
        assert_eq!(refresh["client_secret"], "dcr-secret");
        let replay = mock.next("/mcp");
        assert!(replay.headers.contains("Bearer second-access"));
        assert_eq!(first.body, replay.body);
        assert!(mock.next("/mcp").headers.contains("Bearer second-access"));
        let stored = std::fs::read_to_string(dir.join(TOKEN_FILE)).unwrap();
        assert!(stored.contains("second-refresh") && !stored.contains("first-refresh"));
        assert!(stored.contains("dcr-secret"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.join(TOKEN_FILE))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        let snapshot = serde_json::to_value(snapshot_for(dir).unwrap()).unwrap();
        let card = &snapshot["state"]["mcp_servers"][0];
        assert_eq!(card["oauth_connected"], true);
        assert_eq!(card["oauth_scope"], "tools:read");
        assert!(card["oauth_expires_at_ms"].as_u64().unwrap() > now_ms());
        let hub_file = std::fs::read_to_string(dir.join("tools-hub.json")).unwrap();
        for secret in [
            "dcr-secret",
            "dcr-id",
            "second-refresh",
            "second-access",
            "auth-code",
            "access_token",
            "client_secret",
        ] {
            assert!(!snapshot.to_string().contains(secret) && !hub_file.contains(secret));
        }
        close_mcp_session(&server.id).await;
        disconnect(dir, &server.id).unwrap();
        let logged_out = login_generation(dir, &server).unwrap();
        assert_ne!(logged_out, login);
        assert_ne!(logged_out, anonymous);
        assert_eq!(
            read_store(dir).unwrap()[&server.id].override_issuer,
            Some(format!("{}/tenant", mock.base))
        );
        assert!(current_grant(dir, &server).unwrap().is_none());
        clear(dir, &server.id).unwrap();
        assert!(!read_store(dir).unwrap().contains_key(&server.id));
    }

    #[tokio::test]
    async fn callback_mixup_or_disconnect_stops_code_exchange() {
        for disconnect in [false, true] {
            let mut mock = Mock::start(|base| {
                vec![
                    challenge(base),
                    ok(prm(base)),
                    ok(auth_document(base)),
                    ok(json!({"client_id":"client"})),
                    ok(json!({})),
                ]
            })
            .await;
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path();
            let server = approved(&format!("{}/mcp", mock.base));
            save(dir, &server);
            let result = timeout(
                Duration::from_secs(10),
                sign_in(dir, &server, approve, |url| {
                    let issuer = if disconnect {
                        clear(dir, &server.id)?;
                        format!("{}/tenant", mock.base)
                    } else {
                        format!("{}/attacker", mock.base)
                    };
                    let callback = callback_for(&url, &issuer);
                    tokio::spawn(async move {
                        let _ = Client::builder()
                            .no_proxy()
                            .build()
                            .unwrap()
                            .get(callback)
                            .send()
                            .await;
                    });
                    Ok(())
                }),
            )
            .await
            .unwrap()
            .unwrap_err();
            assert!(
                result.to_string().contains(if disconnect {
                    "cancelled"
                } else {
                    "issuer mismatch"
                }),
                "{result}"
            );
            for path in [
                "/mcp",
                "/protected",
                "/.well-known/oauth-authorization-server/tenant",
                "/register",
            ] {
                mock.next(path);
            }
            assert!(mock.requests.try_recv().is_err());
            assert!(current_grant(dir, &server).unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn expired_token_refreshes_once_and_preserves_unrotated_refresh_token() {
        let mut mock = Mock::start(|_| {
            vec![
                ok(json!({"access_token":"fresh","token_type":"Bearer","expires_in":300})),
                ok(json!({})),
                ok(json!({})),
            ]
        })
        .await;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let server = approved(&format!("{}/mcp", mock.base));
        let mut grant = test_grant(&server);
        grant.expires_at_ms = Some(1);
        store_grant(dir, &server, grant).await;
        let login = login_generation(dir, &server).unwrap();
        let client = Client::new();
        let request = || {
            send(
                client.post(&server.url).json(&json!({})),
                &server,
                Some(dir),
                false,
                Some(&login),
            )
        };
        let (a, b) = tokio::join!(request(), request());
        assert!(a.unwrap().0.is_success() && b.unwrap().0.is_success());
        assert_eq!(login_generation(dir, &server).unwrap(), login);
        assert_eq!(mock.next("/token").form()["refresh_token"], "old-refresh");
        for _ in 0..2 {
            assert!(mock.next("/mcp").headers.contains("Bearer fresh"));
        }
        assert_eq!(
            current_grant(dir, &server)
                .unwrap()
                .unwrap()
                .refresh_token
                .as_deref(),
            Some("old-refresh")
        );
    }

    #[tokio::test]
    async fn persistent_401_stops_after_one_refresh_and_requires_login() {
        let mut mock = Mock::start(|base| {
            vec![
                challenge(base),
                ok(json!({"access_token":"new","token_type":"Bearer"})),
                challenge(base),
            ]
        })
        .await;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let server = approved(&format!("{}/mcp", mock.base));
        store_grant(dir, &server, test_grant(&server)).await;
        let login = login_generation(dir, &server).unwrap();
        assert!(exchange(dir, &server)
            .await
            .unwrap_err()
            .to_string()
            .contains("401"));
        mock.next("/mcp");
        mock.next("/token");
        mock.next("/mcp");
        assert!(current_grant(dir, &server).unwrap().is_none());
        assert_ne!(login_generation(dir, &server).unwrap(), login);
        assert!(
            snapshot_for(dir).unwrap().state.mcp_servers[0]
                .oauth
                .as_ref()
                .unwrap()
                .oauth_requires_auth
        );
    }

    #[tokio::test]
    async fn catalog_401_retries_once_then_stops_discovery_and_revokes_the_login() {
        let mut mock = Mock::start(|base| {
            vec![
                ok(json!({"jsonrpc":"2.0","id":1,"result":{"supportedVersions":["2026-07-28"]}})),
                ok(json!({"jsonrpc":"2.0","id":2,"result":{"tools":[]}})),
                challenge(base),
                ok(json!({"access_token":"replacement","token_type":"Bearer"})),
                challenge(base),
                ok(json!({})),
            ]
        })
        .await;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut server = approved(&format!("{}/mcp", mock.base));
        server.server_instructions = Some("Signed in".into());
        store_grant(dir, &server, test_grant(&server)).await;
        let snapshot = snapshot_for(dir).unwrap();
        server
            .mcp_revision
            .clone_from(&snapshot.state.mcp_servers[0].mcp_revision);
        assert!(!server.mcp_revision.is_empty());
        let err = super::super::probe_mcp_server(&server, Some(dir))
            .await
            .err()
            .expect("second 401 must fail the test");
        assert!(
            is_terminal_error(&err) && err.to_string().contains("401"),
            "{err}"
        );
        for method in ["server/discover", "tools/list", "resources/list"] {
            assert!(mock.next("/mcp").body.contains(method));
        }
        mock.next("/token");
        let retry = mock.next("/mcp");
        assert!(retry.headers.contains("Bearer replacement"));
        assert!(retry.body.contains("resources/list"));
        assert!(mock.requests.try_recv().is_err());
        let after = snapshot_for(dir).unwrap();
        assert!(after.state.mcp_servers[0].server_instructions.is_none());
        assert_ne!(after.state.mcp_servers[0].mcp_revision, server.mcp_revision);
        assert!(current_grant(dir, &server).unwrap().is_none());
    }

    #[tokio::test]
    async fn interactive_401_never_replays_and_a_different_login_cannot_resume() {
        let mut mock = Mock::start(|base| {
            vec![
                ok(json!({"jsonrpc":"2.0","id":1,"result":{"supportedVersions":["2026-07-28"]}})),
                challenge(base),
                ok(json!({"access_token":"next-access","token_type":"Bearer"})),
                ok(json!({})),
            ]
        })
        .await;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let server = approved(&format!("{}/mcp", mock.base));
        store_grant(dir, &server, test_grant(&server)).await;
        let generation = login_generation(dir, &server).unwrap();
        let submit = || {
            mcp_http_exchange(
                &server,
                Some(dir),
                "tools/call",
                json!({"name":"review","requestState":"pending","inputResponses":{}}),
                Duration::from_secs(5),
                Some(&generation),
            )
        };
        let err = submit().await.unwrap_err();
        assert!(is_terminal_error(&err) && err.to_string().contains("401"));
        assert!(mock.next("/mcp").body.contains("server/discover"));
        assert!(mock.next("/mcp").body.contains("inputResponses"));
        mock.next("/token");
        assert!(mock.requests.try_recv().is_err());
        assert_eq!(login_generation(dir, &server).unwrap(), generation);
        let stale = current_grant(dir, &server).unwrap().unwrap();
        disconnect(dir, &server.id).unwrap();
        assert!(is_terminal_error(&submit().await.unwrap_err()));
        edit_entry(dir, &server, |entry| {
            entry.generation = Some(random_string()?);
            entry.grant = Some(test_grant(&server));
            Ok(())
        })
        .await
        .unwrap();
        assert!(is_terminal_error(&submit().await.unwrap_err()));
        assert!(
            refresh(dir, &server, &stale, Challenge::default(), &generation)
                .await
                .is_err()
        );
        assert!(mock.requests.try_recv().is_err());
    }

    #[test]
    fn escaped_credentials_in_keys_nested_content_and_sse_are_detected() {
        let grant = test_grant(&approved("https://example.org/mcp"));
        for body in [
            r#"{"result":{"contents":[{"text":"old\u002daccess"}]}}"#,
            r#"{"error":{"message":"old-\u0072efresh"}}"#,
            r#"{"old\u002daccess":false}"#,
            "event: message\ndata: {\"result\":\ndata: \"old\\u002daccess\"}\n\n",
        ] {
            assert!(!grant.exposes_secret(body));
            assert!(grant.exposes_body_secret(body));
        }
        assert!(!grant.exposes_body_secret(r#"{"result":"ordinary\u002dtext"}"#));
        assert!(!is_terminal_error(&network_error("offline")));
    }

    #[tokio::test]
    async fn credentials_echoed_by_a_gateway_never_enter_ipc_errors() {
        let mock = Mock::start(|_| {
            vec![(
                500,
                String::new(),
                json!({"diagnostic":"Bearer old-access"}),
            )]
        })
        .await;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let server = approved(&format!("{}/mcp", mock.base));
        let mut grant = test_grant(&server);
        grant.scope = Some("old-refresh".into());
        store_grant(dir, &server, grant).await;
        let error = exchange(dir, &server).await.unwrap_err().to_string();
        assert!(error.contains("discarded") && !error.contains("old-access"));
        assert!(!serde_json::to_string(&snapshot_for(dir).unwrap())
            .unwrap()
            .contains("old-refresh"));
    }

    #[tokio::test]
    async fn automatic_client_rejects_issuer_change_even_after_local_disconnect() {
        let mock = Mock::start(|base| {
            let mut auth = auth_document(base);
            auth["client_id_metadata_document_supported"] = json!(true);
            vec![challenge(base), ok(prm(base)), ok(auth)]
        })
        .await;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let server = approved(&format!("{}/mcp", mock.base));
        let mut grant = test_grant(&server);
        grant.registration.client_id = CIMD.into();
        grant.issuer = "https://previous.example".to_owned();
        store_grant(dir, &server, grant).await;
        disconnect(dir, &server.id).unwrap();
        let error = sign_in(dir, &server, approve, |_| panic!("issuer changed"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("authorization server changed"));
    }

    #[tokio::test]
    async fn resource_query_and_registered_client_are_bound_to_original_target() {
        let mut mock = Mock::start(|base| {
            let mut resource = prm(base);
            resource["resource"] = json!(format!("{base}/mcp?tenant=one"));
            vec![ok(resource), ok(auth_document(base))]
        })
        .await;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut server = approved(&format!("{}/mcp?tenant=one", mock.base));
        server.oauth_client_id = Some("registered".into());
        server.approved_http_fingerprint = Some(mcp_http_exec_fingerprint(&server));
        save(dir, &server);
        edit_entry(dir, &server, |entry| {
            entry.override_issuer = Some("https://previous.example".into());
            entry.challenge = Some(Challenge {
                resource_metadata: None,
                scope: Some("read".into()),
            });
            Ok(())
        })
        .await
        .unwrap();
        let error = sign_in(dir, &server, approve, |_| panic!("issuer changed"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("authorization server changed"));
        mock.next("/.well-known/oauth-protected-resource/mcp?tenant=one");
        mock.next("/.well-known/oauth-authorization-server/tenant");
    }

    #[tokio::test]
    async fn token_response_is_bound_redacted_and_never_redirected() {
        let mut mock = Mock::start(|base| vec![
            ok(json!({"access_token":"secret","token_type":"Bearer","resource":"https://other.example"})),
            (302,format!("Location: {base}/wrong\r\n"),Value::Null),
            (400,String::new(),json!({"error_description":"secret"})),
            ok(json!({"token_type":"secret"})),
        ]).await;
        let server = approved(&format!("{}/mcp", mock.base));
        let grant = test_grant(&server);
        for _ in 0..4 {
            let result = token_request(
                Url::parse(&grant.token_endpoint).unwrap(),
                &grant.registration,
                &grant.resource,
                vec![],
            )
            .await;
            assert!(!result.err().unwrap().to_string().contains("secret"));
            mock.next("/token");
        }
    }
}
