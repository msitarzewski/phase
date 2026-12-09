// SPDX-License-Identifier: AGPL-3.0-or-later

//! Stateless browser boundary for a dedicated public-pool consumer.
//! Serve with `into_make_service_with_connect_info::<SocketAddr>()` behind HTTPS.
//! Do not attach request/body tracing, access logs, or persistent chat storage.
//! The backend must enforce public-only dispatch (no local/circle fallback),
//! ephemeral consumer identities, cancellation and no prompt replay/logging.

use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    extract::{ConnectInfo, DefaultBodyLimit, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{sse::Event, Html, IntoResponse, Response, Sse},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::{
    sync::Semaphore,
    time::{timeout, timeout_at, Instant},
};

const HTML: &str = include_str!("../assets/web_gateway.html");
const MAX_BODY: usize = 64 * 1024;
const MAX_MESSAGES: usize = 20;
const MAX_CHARS: usize = 16_384;
const MAX_TOKENS: u32 = 1024;
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_MODELS: usize = 256;
const MAX_CATALOG_REQUESTS: usize = 32;
const MAX_CHAT_CATALOG_REQUESTS: usize = 64;
const MAX_GLOBAL_CONCURRENT_STREAMS: usize = 64;
const MAX_GATEWAY_EVENT_SUBSCRIBERS: usize = 128;
const MAX_GATEWAY_CONNECTIONS: usize = 256;
const MAX_GATEWAY_CONNS_PER_IP: usize = 8;
const GATEWAY_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const GATEWAY_BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);
const GATEWAY_EVENTS_POLL_INTERVAL: Duration = Duration::from_secs(5);
const GATEWAY_EVENTS_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(25);
const GATEWAY_EVENTS_MAX_LIFETIME: Duration = Duration::from_secs(90);
const GATEWAY_HEALTH_CACHE_TTL: Duration = Duration::from_secs(5);
const MIN_PROVIDERS_FOR_AGGREGATE_SPEED: usize = 3;
const CATALOG_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_UPSTREAM_FRAME: usize = 64 * 1024;

/// Normalize a client IP into a rate-limit bucket key: exact IPv4 (/32) or
/// IPv6 /64 prefix so a single IPv6 host cannot spray /128 addresses to
/// exhaust `max_tracked_ips` and lock out other users.
fn rate_limit_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            let masked = u128::from(v6) & 0xffff_ffff_ffff_ffff_0000_0000_0000_0000;
            IpAddr::V6(Ipv6Addr::from(masked))
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PublicModel {
    pub id: String,
    pub display_name: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatInput {
    model: String,
    messages: Vec<ChatMessage>,
    max_tokens: Option<u64>,
}

/// Validated request, excluding all tools, uploads and user identifiers.
#[derive(Serialize)]
pub struct GatewayRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub max_tokens: u32,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verification {
    ReceiptVerified,
    CanaryQualified,
    SpotChecked,
    Unverified,
}

pub enum GatewayEvent {
    Token(String),
    /// Only report evidence finalized by the trusted public-only backend.
    Finished(Verification),
}

/// Deliberately opaque: raw upstream errors must never reach clients or logs.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("public gateway operation failed")]
pub struct GatewayError;

pub type GatewayStream =
    Pin<Box<dyn Stream<Item = Result<GatewayEvent, GatewayError>> + Send + 'static>>;

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct PublicNetworkStats {
    pub providers_online: usize,
    pub models_available: usize,
    pub pooled_gpu_bytes: u64,
    pub median_rtt_ms: Option<u64>,
    pub avg_tok_per_s: Option<f64>,
}

/// Trusted adapter boundary. Implementations MUST list only explicitly public
/// text models, use ephemeral consumer identities, and never fall back to local
/// or Trusted Circle execution. Dropping the future/stream must cancel work.
/// Never forward raw provider metadata, prompts or errors to a logger.
#[async_trait]
pub trait GatewayBackend: Send + Sync + 'static {
    async fn models(&self) -> Result<Vec<PublicModel>, GatewayError>;
    async fn chat(&self, request: GatewayRequest) -> Result<GatewayStream, GatewayError>;
    async fn network_stats(&self) -> Option<PublicNetworkStats> {
        None
    }
}

#[derive(Clone)]
pub struct WebGatewayConfig {
    pub burst: u32,
    pub refill_per_second: f64,
    pub max_concurrent_streams_per_ip: usize,
    pub max_tracked_ips: usize,
    pub request_timeout: Duration,
    /// Exact immediate proxy IP; off by default. Proxy must overwrite or
    /// append the real client IP as the rightmost X-Forwarded-For value.
    pub trusted_proxy: Option<IpAddr>,
}

impl Default for WebGatewayConfig {
    fn default() -> Self {
        Self {
            burst: 6,
            refill_per_second: 0.1,
            max_concurrent_streams_per_ip: 2,
            max_tracked_ips: 4096,
            request_timeout: Duration::from_secs(120),
            trusted_proxy: None,
        }
    }
}

#[derive(Clone)]
struct CachedGatewaySnapshot {
    fetched_at: Instant,
    models: Vec<PublicModel>,
    stats: Option<PublicNetworkStats>,
}

#[derive(Clone)]
pub struct WebGatewayState {
    backend: Arc<dyn GatewayBackend>,
    config: WebGatewayConfig,
    limits: Arc<Mutex<HashMap<IpAddr, Bucket>>>,
    catalog_slots: Arc<Semaphore>,
    chat_catalog_slots: Arc<Semaphore>,
    global_stream_slots: Arc<Semaphore>,
    event_slots: Arc<Semaphore>,
    snapshot_cache: Arc<tokio::sync::RwLock<Option<CachedGatewaySnapshot>>>,
}

impl WebGatewayState {
    pub fn new(
        backend: Arc<dyn GatewayBackend>,
        config: WebGatewayConfig,
    ) -> Result<Self, GatewayError> {
        if config.burst == 0
            || !config.refill_per_second.is_finite()
            || config.refill_per_second <= 0.0
            || config.max_concurrent_streams_per_ip == 0
            || config.max_tracked_ips == 0
            || config.request_timeout.is_zero()
        {
            return Err(GatewayError);
        }
        Ok(Self {
            backend,
            config,
            limits: Arc::new(Mutex::new(HashMap::new())),
            catalog_slots: Arc::new(Semaphore::new(MAX_CATALOG_REQUESTS)),
            chat_catalog_slots: Arc::new(Semaphore::new(MAX_CHAT_CATALOG_REQUESTS)),
            global_stream_slots: Arc::new(Semaphore::new(MAX_GLOBAL_CONCURRENT_STREAMS)),
            event_slots: Arc::new(Semaphore::new(MAX_GATEWAY_EVENT_SUBSCRIBERS)),
            snapshot_cache: Arc::new(tokio::sync::RwLock::new(None)),
        })
    }

    fn client_ip(&self, peer: SocketAddr, headers: &HeaderMap) -> Result<IpAddr, GatewayError> {
        if self.config.trusted_proxy.map(|ip| ip.to_canonical()) == Some(peer.ip().to_canonical()) {
            let mut values = headers.get_all("x-forwarded-for").iter();
            let value = values.next().ok_or(GatewayError)?;
            if values.next().is_some() {
                return Err(GatewayError);
            }
            return value
                .to_str()
                .map_err(|_| GatewayError)?
                .rsplit(',')
                .next()
                .ok_or(GatewayError)?
                .trim()
                .parse::<IpAddr>()
                .map(rate_limit_key)
                .map_err(|_| GatewayError);
        }
        Ok(rate_limit_key(peer.ip()))
    }

    fn admit(&self, ip: IpAddr) -> Result<Lease, u64> {
        let key = rate_limit_key(ip);
        let global_permit = Arc::clone(&self.global_stream_slots)
            .try_acquire_owned()
            .map_err(|_| 1_u64)?;
        let burst = f64::from(self.config.burst);
        let refill = self.config.refill_per_second;
        let mut buckets = self.limits.lock().map_err(|_| 1_u64)?;
        let now = Instant::now();
        if !buckets.contains_key(&key) && buckets.len() >= self.config.max_tracked_ips {
            // Prefer evicting the oldest fully-replenished inactive bucket.
            // If all inactive buckets are still refilling (e.g. an attacker
            // spraying IPv6 /64 prefixes), evict the oldest inactive entry so
            // new legitimate users are never globally locked out. Active
            // streams are never evicted.
            let evict = buckets
                .iter()
                .filter(|(_, b)| b.active == 0 && b.available(now, refill, burst) >= burst)
                .min_by_key(|(_, b)| b.updated)
                .map(|(ip, _)| *ip)
                .or_else(|| {
                    buckets
                        .iter()
                        .filter(|(_, b)| b.active == 0)
                        .min_by_key(|(_, b)| b.updated)
                        .map(|(ip, _)| *ip)
                });
            if let Some(old) = evict {
                buckets.remove(&old);
            } else {
                return Err(1);
            }
        }
        let bucket = buckets.entry(key).or_insert(Bucket {
            tokens: burst,
            updated: now,
            active: 0,
        });
        bucket.tokens = bucket.available(now, refill, burst);
        bucket.updated = now;
        if bucket.active >= self.config.max_concurrent_streams_per_ip {
            return Err(1);
        }
        if bucket.tokens < 1.0 {
            return Err(((1.0 - bucket.tokens) / refill).ceil().max(1.0) as u64);
        }
        bucket.tokens -= 1.0;
        bucket.active += 1;
        Ok(Lease {
            limits: Arc::clone(&self.limits),
            ip: key,
            _global_permit: global_permit,
        })
    }
}

struct Bucket {
    tokens: f64,
    updated: Instant,
    active: usize,
}

impl Bucket {
    fn available(&self, now: Instant, refill: f64, burst: f64) -> f64 {
        (self.tokens + now.duration_since(self.updated).as_secs_f64() * refill).min(burst)
    }
}

struct Lease {
    limits: Arc<Mutex<HashMap<IpAddr, Bucket>>>,
    ip: IpAddr,
    _global_permit: tokio::sync::OwnedSemaphorePermit,
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Ok(mut buckets) = self.limits.lock() {
            if let Some(bucket) = buckets.get_mut(&self.ip) {
                bucket.active -= 1;
            }
        }
    }
}

pub fn build_web_gateway_router(state: WebGatewayState) -> Router {
    // Hash the exact inline bytes; no unsafe-inline, external scripts or nonce
    // reuse. The HTML is static, so these hashes are stable for each build.
    let hash = |tag: &str| {
        let start = format!("<{tag}>");
        let end = format!("</{tag}>");
        let content = HTML
            .split_once(&start)
            .and_then(|(_, rest)| rest.split_once(&end))
            .expect("embedded gateway asset must contain its inline script/style")
            .0;
        STANDARD.encode(Sha256::digest(content.as_bytes()))
    };
    let csp = HeaderValue::from_str(&format!(
        "default-src 'none'; script-src 'sha256-{}'; style-src 'sha256-{}'; connect-src 'self'; img-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; object-src 'none'",
        hash("script"), hash("style")
    ))
    .expect("valid static CSP");
    let request_timeout = state.config.request_timeout;
    Router::new()
        .route("/", get(|| async { Html(HTML) }))
        .route("/api/gateway/health", get(health))
        .route("/api/gateway/models", get(models))
        .route("/api/gateway/events", get(events))
        .route("/api/gateway/chat", post(chat))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            let csp = csp.clone();
            async move {
                let mut response = match timeout(request_timeout, next.run(request)).await {
                    Ok(response) => response,
                    Err(_) => error(StatusCode::GATEWAY_TIMEOUT, "Request timed out."),
                };
                let headers = response.headers_mut();
                headers.insert(header::CONTENT_SECURITY_POLICY, csp);
                headers.insert(
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                );
                headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
                headers.insert(
                    header::REFERRER_POLICY,
                    HeaderValue::from_static("no-referrer"),
                );
                headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                response
            }
        }))
        .with_state(state)
}

fn error(status: StatusCode, message: &'static str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn upstream_error() -> Response {
    error(
        StatusCode::BAD_GATEWAY,
        "Public pool temporarily unavailable.",
    )
}

fn safe_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with(['.', '-'])
        && !id.starts_with("12D3Koo")
        && !id.starts_with("Qm")
        && !id.starts_with("sha256:")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

fn sanitize_models(models: Vec<PublicModel>) -> Vec<PublicModel> {
    let mut seen = HashSet::new();
    models
        .into_iter()
        .filter(|m| safe_model_id(&m.id) && seen.insert(m.id.clone()))
        .take(MAX_MODELS)
        .map(|mut m| {
            // Invalid display names fall back to the already sanitized ID.
            if m.display_name.is_empty()
                || m.display_name.len() > 128
                || m.display_name.starts_with("12D3Koo")
                || m.display_name.starts_with("Qm")
                || !m
                    .display_name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b" ._:+()-".contains(&b))
            {
                m.display_name = m.id.clone();
            }
            m
        })
        .collect()
}

async fn public_models_bounded(
    state: &WebGatewayState,
    slots: &Semaphore,
    deadline: Instant,
) -> Result<Vec<PublicModel>, GatewayError> {
    let _slot = slots.try_acquire().map_err(|_| GatewayError)?;
    timeout_at(deadline, state.backend.models())
        .await
        .map_err(|_| GatewayError)?
        .map(sanitize_models)
}

async fn public_models(state: &WebGatewayState) -> Result<Vec<PublicModel>, GatewayError> {
    public_models_bounded(
        state,
        &state.catalog_slots,
        Instant::now() + CATALOG_TIMEOUT,
    )
    .await
}

async fn cached_snapshot(state: &WebGatewayState) -> Result<CachedGatewaySnapshot, GatewayError> {
    let now = Instant::now();
    if let Some(cached) = state.snapshot_cache.read().await.as_ref() {
        if now.saturating_duration_since(cached.fetched_at) < GATEWAY_HEALTH_CACHE_TTL {
            return Ok(cached.clone());
        }
    }
    let models = public_models(state).await?;
    let stats = match state.catalog_slots.try_acquire() {
        Ok(_slot) => timeout(Duration::from_secs(2), state.backend.network_stats())
            .await
            .ok()
            .flatten(),
        Err(_) => None,
    };
    let snapshot = CachedGatewaySnapshot {
        fetched_at: Instant::now(),
        models,
        stats,
    };
    *state.snapshot_cache.write().await = Some(snapshot.clone());
    Ok(snapshot)
}

fn health_body(snapshot: &CachedGatewaySnapshot) -> Value {
    let mut body = json!({
        "status": "ok",
        "mode": "public-web-gateway",
        "models_available": snapshot.models.len()
    });
    if let Some(stats) = &snapshot.stats {
        body["providers_online"] = json!(stats.providers_online);
        body["pooled_gpu_bytes"] = json!(stats.pooled_gpu_bytes);
        // Require at least 3 online providers before surfacing aggregate
        // RTT/throughput so a 1-2 donor pool cannot leak one donor's speed.
        if stats.providers_online >= MIN_PROVIDERS_FOR_AGGREGATE_SPEED {
            body["median_rtt_ms"] = json!(stats.median_rtt_ms);
            body["avg_tok_per_s"] = json!(stats.avg_tok_per_s);
        } else {
            body["median_rtt_ms"] = json!(null);
            body["avg_tok_per_s"] = json!(null);
        }
    }
    body
}

async fn health(State(state): State<WebGatewayState>) -> Response {
    match cached_snapshot(&state).await {
        Ok(snapshot) => Json(health_body(&snapshot)).into_response(),
        Err(_) => upstream_error(),
    }
}

async fn models(State(state): State<WebGatewayState>) -> Response {
    match cached_snapshot(&state).await {
        Ok(snapshot) => Json(snapshot.models).into_response(),
        Err(_) => upstream_error(),
    }
}

async fn events(State(state): State<WebGatewayState>) -> Response {
    let Ok(permit) = Arc::clone(&state.event_slots).try_acquire_owned() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Public pool event stream is at capacity.",
        );
    };
    let initial = match cached_snapshot(&state).await {
        Ok(snapshot) => snapshot,
        Err(_) => return upstream_error(),
    };
    let stream = async_stream::stream! {
        let _permit = permit;
        let deadline = Instant::now() + GATEWAY_EVENTS_MAX_LIFETIME;
        let mut last_payload = json!({
            "models": initial.models,
            "health": health_body(&initial),
        })
        .to_string();
        yield Ok::<Event, Infallible>(Event::default().event("catalog").data(last_payload.clone()));

        let mut poll = tokio::time::interval(GATEWAY_EVENTS_POLL_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        poll.tick().await;
        let mut keepalive = tokio::time::interval(GATEWAY_EVENTS_KEEPALIVE_INTERVAL);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        keepalive.tick().await;

        loop {
            if Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                _ = poll.tick() => {
                    if let Ok(snapshot) = cached_snapshot(&state).await {
                        let payload = json!({
                            "models": snapshot.models,
                            "health": health_body(&snapshot),
                        })
                        .to_string();
                        if payload != last_payload {
                            last_payload = payload.clone();
                            yield Ok(Event::default().event("catalog").data(payload));
                        }
                    }
                }
                _ = keepalive.tick() => {
                    yield Ok(Event::default().comment("keepalive"));
                }
            }
        }
    };
    Sse::new(stream).into_response()
}

async fn chat(
    State(state): State<WebGatewayState>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    let Some(ConnectInfo(peer)) = peer else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Client address unavailable.",
        );
    };
    let Ok(ip) = state.client_ip(peer, &headers) else {
        return error(StatusCode::BAD_REQUEST, "Invalid client address.");
    };
    let raw = match timeout(
        GATEWAY_BODY_READ_TIMEOUT,
        axum::body::to_bytes(body, MAX_BODY),
    )
    .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => return error(StatusCode::PAYLOAD_TOO_LARGE, "Request too large."),
        Err(_) => return error(StatusCode::REQUEST_TIMEOUT, "Request body timed out."),
    };
    let input: ChatInput = match serde_json::from_slice(&raw) {
        Ok(input) => input,
        Err(_) => return error(StatusCode::BAD_REQUEST, "Invalid text chat request."),
    };
    if !safe_model_id(&input.model)
        || input.messages.is_empty()
        || input.messages.len() > MAX_MESSAGES
        || input.max_tokens == Some(0)
        || input
            .messages
            .iter()
            .any(|m| !matches!(m.role.as_str(), "user" | "assistant" | "system"))
        || input
            .messages
            .iter()
            .map(|m| m.content.chars().count())
            .sum::<usize>()
            > MAX_CHARS
    {
        return error(
            StatusCode::BAD_REQUEST,
            "Invalid model, messages or prompt length.",
        );
    }
    let lease = match state.admit(ip) {
        Ok(lease) => lease,
        Err(seconds) => {
            let mut response = error(StatusCode::TOO_MANY_REQUESTS, "Please try again later.");
            if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
            return response;
        }
    };
    let start = Instant::now();
    let deadline = start + state.config.request_timeout;
    match public_models_bounded(&state, &state.chat_catalog_slots, deadline).await {
        Ok(models) if models.iter().any(|m| m.id == input.model) => {}
        Ok(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "Model is not available in the public pool.",
            )
        }
        Err(_) => return upstream_error(),
    }
    let request = GatewayRequest {
        model: input.model,
        messages: input.messages,
        max_tokens: input
            .max_tokens
            .unwrap_or(u64::from(MAX_TOKENS))
            .min(u64::from(MAX_TOKENS)) as u32,
    };
    let upstream = match timeout_at(deadline, state.backend.chat(request)).await {
        Ok(Ok(stream)) => stream,
        _ => return upstream_error(),
    };
    let events = async_stream::stream! {
        // Moving the lease into the body releases concurrency even when the
        // response is dropped without polling; no detached producer exists.
        let mut upstream = upstream;
        let mut bytes = 0_usize;
        let (verification, failure) = loop {
            if Instant::now() >= deadline {
                break (Verification::Unverified, Some("Request timed out."));
            }
            match timeout_at(deadline, upstream.next()).await {
                Ok(Some(Ok(GatewayEvent::Token(text)))) => {
                    bytes = bytes.saturating_add(text.len());
                    if bytes > MAX_OUTPUT_BYTES {
                        break (Verification::Unverified, Some("Response exceeded the size limit."));
                    }
                    if !text.is_empty() {
                        yield Ok::<_, Infallible>(Event::default().data(json!({"token": text}).to_string()));
                    }
                }
                Ok(Some(Ok(GatewayEvent::Finished(verification)))) => break (verification, None),
                Err(_) => break (Verification::Unverified, Some("Request timed out.")),
                _ => break (Verification::Unverified, Some("Public pool stream interrupted.")),
            }
        };
        drop(upstream);
        drop(lease);
        let mut terminal = json!({
            "done": true, "route": "public_pool", "verification": verification,
            "latency_ms": start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
        });
        if let Some(message) = failure {
            terminal["error"] = json!(message);
        }
        yield Ok(Event::default().data(terminal.to_string()));
    };
    let mut response = Sse::new(events)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

/// HTTP adapter for an explicitly dedicated Wave 2 public-only daemon.
/// The daemon must enforce public-only routing *before dispatch* and provide a
/// public-only catalog, ephemeral identities and cancellation. This adapter
/// additionally requires explicit catalog access & route markers; legacy
/// mixed local/circle OpenAI endpoints are deliberately incompatible.
pub struct LoopbackGatewayBackend {
    client: reqwest::Client,
    base: String,
}

impl LoopbackGatewayBackend {
    pub fn new(port: u16) -> Result<Self, GatewayError> {
        if port == 0 {
            return Err(GatewayError);
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| GatewayError)?;
        Ok(Self {
            client,
            base: format!("http://127.0.0.1:{port}"),
        })
    }
}

#[async_trait]
impl GatewayBackend for LoopbackGatewayBackend {
    async fn network_stats(&self) -> Option<PublicNetworkStats> {
        let response = self
            .client
            .get(format!("{}/api/lucid/public-pool-stats", self.base))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.ok()?;
            if bytes.len().saturating_add(chunk.len()) > 16 * 1024 {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).ok()
    }

    async fn models(&self) -> Result<Vec<PublicModel>, GatewayError> {
        let response = self
            .client
            .get(format!("{}/v1/models", self.base))
            .header("x-lucid-public-only", "true")
            .send()
            .await
            .map_err(|_| GatewayError)?;
        if !response.status().is_success() {
            return Err(GatewayError);
        }
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| GatewayError)?;
            if bytes.len().saturating_add(chunk.len()) > 512 * 1024 {
                return Err(GatewayError);
            }
            bytes.extend_from_slice(&chunk);
        }
        let catalog: Value = serde_json::from_slice(&bytes).map_err(|_| GatewayError)?;
        let entries = catalog
            .get("data")
            .and_then(Value::as_array)
            .ok_or(GatewayError)?;
        Ok(entries
            .iter()
            .filter(|m| {
                m.get("x_lucid_access").and_then(Value::as_str) == Some("public-pool")
                    && m.get("vision").and_then(Value::as_bool) == Some(false)
            })
            .filter_map(|m| {
                let id = m.get("id")?.as_str()?.to_owned();
                Some(PublicModel {
                    display_name: id.clone(),
                    id,
                })
            })
            .collect())
    }

    async fn chat(&self, request: GatewayRequest) -> Result<GatewayStream, GatewayError> {
        let response = self
            .client
            .post(format!("{}/v1/chat/completions", self.base))
            .header("x-lucid-public-only", "true")
            .json(&json!({
                "model": request.model, "messages": request.messages,
                "max_tokens": request.max_tokens, "stream": true, "store": false
            }))
            .send()
            .await
            .map_err(|_| GatewayError)?;
        let routed_via_ok = response
            .headers()
            .get("x-lucid-routed-via")
            .and_then(|v| v.to_str().ok())
            == Some("public-pool");
        let route_header_ok = match response.headers().get("x-lucid-route") {
            Some(v) => v.to_str().ok() == Some("public-pool"),
            None => true,
        };
        if !response.status().is_success()
            || !routed_via_ok
            || !route_header_ok
            || !response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.split(';').next() == Some("text/event-stream"))
        {
            return Err(GatewayError);
        }
        Ok(Box::pin(async_stream::try_stream! {
            let mut stream = response.bytes_stream();
            let mut line = Vec::new();
            let mut data = Vec::new();
            let mut final_verification = None;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|_| GatewayError)?;
                for byte in chunk {
                    if byte != b'\n' {
                        if line.len() >= MAX_UPSTREAM_FRAME { Err(GatewayError)?; }
                        line.push(byte);
                        continue;
                    }
                    let raw = line.strip_suffix(b"\r").unwrap_or(&line);
                    if raw.is_empty() {
                        if !data.is_empty() {
                            // All data lines, separated by LF (SSE framing).
                            data.pop();
                            if data == b"[DONE]" {
                                yield GatewayEvent::Finished(final_verification.ok_or(GatewayError)?);
                                return;
                            }
                            if final_verification.is_some() { Err(GatewayError)?; }
                            let frame: Value = serde_json::from_slice(&data).map_err(|_| GatewayError)?;
                            if frame.get("error").is_some() { Err(GatewayError)?; }
                            let choices = frame.get("choices").and_then(Value::as_array).ok_or(GatewayError)?;
                            if choices.len() != 1 { Err(GatewayError)?; }
                            let choice = &choices[0];
                            let delta = choice.get("delta").and_then(Value::as_object).ok_or(GatewayError)?;
                            if delta.keys().any(|key| !matches!(key.as_str(), "role" | "content")) {
                                Err(GatewayError)?;
                            }
                            if let Some(content) = delta.get("content") {
                                let text = content.as_str().ok_or(GatewayError)?;
                                if !text.is_empty() {
                                    yield GatewayEvent::Token(text.to_owned());
                                }
                            }
                            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                                if !matches!(reason, "stop" | "length") { Err(GatewayError)?; }
                                // Never upgrade pending/unknown/missing receipts.
                                let verification = match frame
                                    .get("x_lucid_verification")
                                    .and_then(Value::as_str)
                                {
                                    Some("spot-checked") => Verification::SpotChecked,
                                    Some("receipt-verified") => Verification::ReceiptVerified,
                                    Some("canary-qualified") => Verification::CanaryQualified,
                                    Some(_) => Verification::Unverified,
                                    None => {
                                        let verified =
                                            frame.get("x_lucid_receipt_verified").is_some_and(
                                                |v| {
                                                    v.as_bool() == Some(true)
                                                        || v.as_str() == Some("true")
                                                },
                                            );
                                        if verified {
                                            Verification::ReceiptVerified
                                        } else {
                                            Verification::Unverified
                                        }
                                    }
                                };
                                final_verification = Some(verification);
                            }
                            data.clear();
                        }
                    } else if let Some(value) = raw.strip_prefix(b"data:") {
                        let value = value.strip_prefix(b" ").unwrap_or(value);
                        if data.len().saturating_add(value.len()).saturating_add(1) > MAX_UPSTREAM_FRAME {
                            Err(GatewayError)?;
                        }
                        data.extend_from_slice(value);
                        data.push(b'\n');
                    }
                    line.clear();
                }
            }
            Err(GatewayError)?;
        }))
    }
}

struct TokioHyperIo(tokio::net::TcpStream);

impl hyper::rt::Read for TokioHyperIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        mut buf: hyper::rt::ReadBufCursor<'_>,
    ) -> std::task::Poll<Result<(), std::io::Error>> {
        let cap = buf.remaining().min(8192);
        let mut tmp = [0u8; 8192];
        let mut read_buf = tokio::io::ReadBuf::new(&mut tmp[..cap]);
        match tokio::io::AsyncRead::poll_read(Pin::new(&mut self.0), cx, &mut read_buf) {
            std::task::Poll::Ready(Ok(())) => {
                buf.put_slice(read_buf.filled());
                std::task::Poll::Ready(Ok(()))
            }
            std::task::Poll::Ready(Err(e)) => std::task::Poll::Ready(Err(e)),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

impl hyper::rt::Write for TokioHyperIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<Result<usize, std::io::Error>> {
        tokio::io::AsyncWrite::poll_write(Pin::new(&mut self.0), cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), std::io::Error>> {
        tokio::io::AsyncWrite::poll_flush(Pin::new(&mut self.0), cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), std::io::Error>> {
        tokio::io::AsyncWrite::poll_shutdown(Pin::new(&mut self.0), cx)
    }
}

#[derive(Clone, Default)]
struct TokioHyperTimer;

struct TokioHyperSleep(Pin<Box<tokio::time::Sleep>>);

impl std::future::Future for TokioHyperSleep {
    type Output = ();
    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        self.0.as_mut().poll(cx)
    }
}

impl hyper::rt::Sleep for TokioHyperSleep {}

impl hyper::rt::Timer for TokioHyperTimer {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn hyper::rt::Sleep>> {
        Box::pin(TokioHyperSleep(Box::pin(tokio::time::sleep(duration))))
    }

    fn sleep_until(&self, deadline: std::time::Instant) -> Pin<Box<dyn hyper::rt::Sleep>> {
        Box::pin(TokioHyperSleep(Box::pin(tokio::time::sleep_until(
            Instant::from_std(deadline),
        ))))
    }
}

struct PerIpConnGuard {
    counts: Arc<Mutex<HashMap<IpAddr, usize>>>,
    key: IpAddr,
}

impl Drop for PerIpConnGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.counts.lock() {
            if let Some(count) = map.get_mut(&self.key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    map.remove(&self.key);
                }
            }
        }
    }
}

/// Serve the stateless web chat gateway with bounded global and per-IP
/// concurrent TCP connections, an active HTTP/1 header-read timeout (blocking
/// slowloris), disabled keep-alive idle sockets, accept-error backoff, and a
/// total per-connection deadline.
pub async fn serve_web_gateway(
    listener: tokio::net::TcpListener,
    router: Router,
    request_timeout: Duration,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    use tower::Service as _;

    let conn_cap = Arc::new(Semaphore::new(MAX_GATEWAY_CONNECTIONS));
    let per_ip_conns: Arc<Mutex<HashMap<IpAddr, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let conn_deadline = request_timeout.saturating_add(Duration::from_secs(15));
    loop {
        let accepted = tokio::select! {
            _ = shutdown.wait_for(|v| *v) => break,
            res = listener.accept() => res,
        };
        let (stream, peer_addr) = match accepted {
            Ok(pair) => pair,
            Err(_) => {
                // Back off briefly on transient accept errors (e.g. EMFILE) so
                // the accept loop never spins a CPU core.
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let Ok(permit) = Arc::clone(&conn_cap).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let ip_key = rate_limit_key(peer_addr.ip());
        let ip_guard = {
            let Ok(mut map) = per_ip_conns.lock() else {
                drop(stream);
                continue;
            };
            let entry = map.entry(ip_key).or_insert(0);
            if *entry >= MAX_GATEWAY_CONNS_PER_IP {
                if *entry == 0 {
                    map.remove(&ip_key);
                }
                drop(stream);
                continue;
            }
            *entry += 1;
            PerIpConnGuard {
                counts: Arc::clone(&per_ip_conns),
                key: ip_key,
            }
        };
        let app = router.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ip_guard = ip_guard;
            let io = TokioHyperIo(stream);
            let svc =
                hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let mut app = app.clone();
                    async move {
                        let mut req = req.map(axum::body::Body::new);
                        req.extensions_mut().insert(ConnectInfo(peer_addr));
                        app.call(req).await
                    }
                });
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(TokioHyperTimer)
                .header_read_timeout(GATEWAY_HEADER_READ_TIMEOUT)
                .keep_alive(false)
                .serve_connection(io, svc);
            let _ = timeout(conn_deadline, conn).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_gateway_model_ids_are_not_paths_or_peer_ids() {
        for invalid in [
            "",
            "/private/model",
            "../secret",
            "C:\\model",
            "12D3KooWabc",
            "QmPeer",
            "sha256:abc",
        ] {
            assert!(!safe_model_id(invalid), "{invalid}");
        }
        assert!(safe_model_id("gemma-4-12b:latest"));
    }

    #[test]
    fn web_gateway_display_name_falls_back_to_alias() {
        let models = sanitize_models(vec![PublicModel {
            id: "gemma-4".to_owned(),
            display_name: "/private/model.gguf".to_owned(),
        }]);
        assert_eq!(models[0].display_name, "gemma-4");
    }
}
