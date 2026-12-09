// SPDX-License-Identifier: AGPL-3.0-or-later

//! Short-lived, authenticated loopback capability workers. Callback addresses
//! and tokens stay in the local registry and never enter discovery records.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use phase_protocol::{CapabilityDescriptor, CapabilityOutput, CapabilityRequest, ShareScope};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time::Instant;
use uuid::Uuid;

use crate::router::queue::{wait_for_preemption, QueueCaller, SlotPermit, SlotQueue};

pub const HEARTBEAT_TTL: Duration = Duration::from_secs(45);
const MAX_PROVIDERS: usize = 32;
const MAX_CAPABILITIES: usize = 64;
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(1200);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
const PREEMPT_WAIT: Duration = Duration::from_secs(6);

pub type BridgeOutput = CapabilityOutput;

/// Registration contains a bearer secret: never derive Debug or Serialize.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeRegistration {
    pub provider_id: String,
    pub provider_name: String,
    pub callback_url: String,
    pub callback_token: String,
    pub capabilities: Vec<CapabilityDescriptor>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeProviderId {
    pub provider_id: String,
}

#[derive(Clone, Serialize)]
pub struct BridgedProviderSummary {
    pub provider_id: String,
    pub provider_name: String,
    pub capability_count: usize,
    pub last_heartbeat_ms: u64,
}

/// An invocation candidate is bound to one registration generation; an
/// unregister/re-register cannot redirect an already selected invocation.
#[derive(Clone)]
pub struct BridgeCandidate {
    pub provider_id: String,
    pub provider_name: String,
    pub descriptor: CapabilityDescriptor,
    registration_id: Uuid,
}

struct Provider {
    registration: BridgeRegistration,
    registration_id: Uuid,
    heartbeat: Instant,
    last_heartbeat_ms: u64,
    invalidated: watch::Sender<bool>,
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.invalidated.send_replace(true);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("invalid bridge registration")]
    InvalidRegistration,
    #[error("callback must be an explicit HTTP loopback origin")]
    InvalidCallback,
    #[error("capability is not eligible for public sharing")]
    PublicShareIneligible,
    #[error("bridge provider limit reached")]
    ProviderLimit,
    #[error("bridge provider unavailable")]
    Unavailable,
    #[error("capability share scope forbids this request")]
    ScopeDenied,
    #[error("invalid capability input")]
    InvalidInput,
    #[error("capability worker busy")]
    Busy,
    #[error("capability worker request failed")]
    CallbackFailed,
    #[error("invalid capability worker output")]
    InvalidOutput,
    #[error("capability worker request cancelled")]
    Cancelled,
}

pub struct BridgeRegistry {
    providers: Mutex<BTreeMap<String, Provider>>,
    client: reqwest::Client,
}

/// Parse only the two canonical literal loopback origins. Do not use URL
/// parser normalization as an authorization check (alternate numeric IP
/// encodings, credentials, embedded paths, DNS, etc. are not allowed).
fn callback_origin(raw: &str) -> Result<String, BridgeError> {
    let raw = raw.strip_suffix('/').unwrap_or(raw);
    let port = raw
        .strip_prefix("http://127.0.0.1:")
        .or_else(|| raw.strip_prefix("http://[::1]:"))
        .ok_or(BridgeError::InvalidCallback)?;
    if port.is_empty()
        || !port.bytes().all(|b| b.is_ascii_digit())
        || !port.parse::<u16>().is_ok_and(|port| port != 0)
    {
        return Err(BridgeError::InvalidCallback);
    }
    Ok(raw.to_owned())
}

fn valid_provider_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl BridgeRegistry {
    pub fn new() -> Result<Self, reqwest::Error> {
        Ok(Self {
            providers: Mutex::new(BTreeMap::new()),
            // No environment-configured proxy, no redirects: neither the
            // callback's bearer nor invocation input may leave loopback.
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(CALLBACK_TIMEOUT)
                .build()?,
        })
    }

    fn active(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Provider>> {
        let mut providers = self.providers.lock().unwrap_or_else(|e| e.into_inner());
        providers.retain(|_, provider| provider.heartbeat.elapsed() < HEARTBEAT_TTL);
        providers
    }

    /// The watch task holds only a Weak reference; dropping the daemon/registry
    /// stops it. Reads and mutations independently purge expired registrations.
    pub fn spawn_expiry_task(self: &Arc<Self>) {
        let registry = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(registry) = registry.upgrade() else {
                    return;
                };
                drop(registry.active());
            }
        });
    }

    pub fn register(&self, mut registration: BridgeRegistration) -> Result<(), BridgeError> {
        registration.callback_url = callback_origin(&registration.callback_url)?;
        if !valid_provider_id(&registration.provider_id)
            || registration.provider_name.is_empty()
            || registration.provider_name.len() > 128
            || registration.provider_name.chars().any(char::is_control)
            || registration.callback_token.is_empty()
            || registration.callback_token.len() > 1024
            || !registration
                .callback_token
                .bytes()
                .all(|b| b.is_ascii_graphic())
            || registration.capabilities.is_empty()
            || registration.capabilities.len() > MAX_CAPABILITIES
        {
            return Err(BridgeError::InvalidRegistration);
        }
        let mut keys = HashSet::new();
        for descriptor in &registration.capabilities {
            if descriptor.share_scope == ShareScope::PublicPool && !descriptor.public_share_eligible
            {
                return Err(BridgeError::PublicShareIneligible);
            }
            if descriptor.validate().is_err()
                || !keys.insert((&descriptor.capability_id, &descriptor.model_id))
            {
                return Err(BridgeError::InvalidRegistration);
            }
        }
        let mut providers = self.active();
        if providers.len() >= MAX_PROVIDERS && !providers.contains_key(&registration.provider_id) {
            return Err(BridgeError::ProviderLimit);
        }
        let (invalidated, _) = watch::channel(false);
        providers.insert(
            registration.provider_id.clone(),
            Provider {
                registration,
                registration_id: Uuid::new_v4(),
                heartbeat: Instant::now(),
                last_heartbeat_ms: now_ms(),
                invalidated,
            },
        );
        Ok(())
    }

    pub fn heartbeat(&self, provider_id: &str) -> Result<(), BridgeError> {
        let mut providers = self.active();
        let provider = providers
            .get_mut(provider_id)
            .ok_or(BridgeError::Unavailable)?;
        provider.heartbeat = Instant::now();
        provider.last_heartbeat_ms = now_ms();
        Ok(())
    }

    pub fn unregister(&self, provider_id: &str) -> Result<(), BridgeError> {
        self.active()
            .remove(provider_id)
            .ok_or(BridgeError::Unavailable)?;
        Ok(())
    }

    pub fn providers(&self) -> Vec<BridgedProviderSummary> {
        self.active()
            .values()
            .map(|provider| BridgedProviderSummary {
                provider_id: provider.registration.provider_id.clone(),
                provider_name: provider.registration.provider_name.clone(),
                capability_count: provider.registration.capabilities.len(),
                last_heartbeat_ms: provider.last_heartbeat_ms,
            })
            .collect()
    }

    pub fn all_candidates(&self) -> Vec<BridgeCandidate> {
        self.active()
            .values()
            .flat_map(|provider| {
                provider
                    .registration
                    .capabilities
                    .iter()
                    .map(|descriptor| BridgeCandidate {
                        provider_id: provider.registration.provider_id.clone(),
                        provider_name: provider.registration.provider_name.clone(),
                        descriptor: descriptor.clone(),
                        registration_id: provider.registration_id,
                    })
            })
            .collect()
    }

    pub fn candidates(&self, capability_id: &str, model_id: Option<&str>) -> Vec<BridgeCandidate> {
        self.all_candidates()
            .into_iter()
            .filter(|candidate| {
                candidate.descriptor.capability_id == capability_id
                    && model_id.is_none_or(|model_id| candidate.descriptor.model_id == model_id)
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn invoke(
        &self,
        candidate: &BridgeCandidate,
        params: serde_json::Value,
        input_mime: Option<String>,
        input_base64: Option<String>,
        queue: &Arc<SlotQueue>,
        caller: QueueCaller,
    ) -> Result<BridgeOutput, BridgeError> {
        if !match caller {
            QueueCaller::Local => true,
            QueueCaller::Peer(_) | QueueCaller::TrustedCircle(_) => {
                candidate.descriptor.share_scope != ShareScope::LocalOnly
            }
            QueueCaller::PublicPool(_) => {
                candidate.descriptor.share_scope == ShareScope::PublicPool
                    && candidate.descriptor.public_share_eligible
            }
        } {
            return Err(BridgeError::ScopeDenied);
        }
        let request = CapabilityRequest {
            capability_id: candidate.descriptor.capability_id.clone(),
            model_id: Some(candidate.descriptor.model_id.clone()),
            params,
            input_mime,
            input_base64,
            allow_public_pool: None,
        };
        if matches!(caller, QueueCaller::Local) {
            request.validate_for(&candidate.descriptor)
        } else {
            request.validate_remote_for(&candidate.descriptor)
        }
        .map_err(|_| BridgeError::InvalidInput)?;
        let permit = queue
            .acquire_preempting_public(caller, false, PREEMPT_WAIT)
            .await
            .ok_or(BridgeError::Busy)?;
        let preemption = permit.preemption_signal();
        let (origin, token, mut invalidated) = {
            let providers = self.active();
            let provider = providers
                .get(&candidate.provider_id)
                .filter(|provider| {
                    provider.registration_id == candidate.registration_id
                        && provider
                            .registration
                            .capabilities
                            .contains(&candidate.descriptor)
                })
                .ok_or(BridgeError::Unavailable)?;
            (
                provider.registration.callback_url.clone(),
                provider.registration.callback_token.clone(),
                provider.invalidated.subscribe(),
            )
        };
        let job_id = Uuid::new_v4();
        let mut cancel = CallbackCancel {
            client: self.client.clone(),
            origin,
            token,
            job_id,
            deadline: Instant::now() + CALLBACK_TIMEOUT,
            permit: Some(permit),
        };
        let response = tokio::select! {
            biased;
            _ = wait_for_preemption(preemption) => Err(BridgeError::Cancelled),
            _ = invalidated.wait_for(|value| *value) => Err(BridgeError::Cancelled),
            result = invoke_callback(&cancel, &request, &candidate.descriptor) => result,
        };
        if response.is_ok() {
            // Valid terminal output means the job is finished.
            drop(cancel.permit.take());
        } else {
            // Keep the shared permit until the cancellation call finishes.
            // If this future is itself dropped while cancelling, Drop retries.
            let stopped = cancel.cancel().await;
            let permit = cancel.permit.take();
            if !stopped {
                // Failed cancellation is not proof the device is free. Retain
                // the lease through the original job deadline rather than
                // hand the same GPU to a higher-tier request prematurely.
                let deadline = cancel.deadline;
                tokio::spawn(async move {
                    tokio::time::sleep_until(deadline).await;
                    drop(permit);
                });
            }
        }
        response
    }
}

/// The only paths constructed from a callback URL. The UUID is daemon-owned,
/// not a client-provided path. The armed guard owns the execution slot until
/// DELETE acknowledges cancellation, even on disconnect. With an ambiguous
/// or failed cancellation it retains the lease through the job deadline.
struct CallbackCancel {
    client: reqwest::Client,
    origin: String,
    token: String,
    job_id: Uuid,
    deadline: Instant,
    permit: Option<SlotPermit>,
}

impl CallbackCancel {
    async fn cancel(&self) -> bool {
        self.client
            .delete(format!("{}/v1/bridge/jobs/{}", self.origin, self.job_id))
            .bearer_auth(&self.token)
            .timeout(CANCEL_TIMEOUT)
            .send()
            .await
            .is_ok_and(|response| {
                matches!(
                    response.status(),
                    reqwest::StatusCode::OK | reqwest::StatusCode::NO_CONTENT
                )
            })
    }
}

impl Drop for CallbackCancel {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            let cancel = Self {
                client: self.client.clone(),
                origin: self.origin.clone(),
                token: self.token.clone(),
                job_id: self.job_id,
                deadline: self.deadline,
                permit: None,
            };
            tokio::spawn(async move {
                if !cancel.cancel().await {
                    tokio::time::sleep_until(cancel.deadline).await;
                }
                drop(permit);
            });
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallbackResponse {
    ok: bool,
    output_mime: String,
    #[serde(default)]
    output_text: Option<String>,
    #[serde(default)]
    output_base64: Option<String>,
    latency_ms: u64,
    #[serde(default)]
    error: Option<String>,
}

async fn invoke_callback(
    cancel: &CallbackCancel,
    request: &CapabilityRequest,
    descriptor: &CapabilityDescriptor,
) -> Result<BridgeOutput, BridgeError> {
    let response = cancel
        .client
        .post(format!("{}/v1/bridge/invoke", cancel.origin))
        .bearer_auth(&cancel.token)
        .json(&serde_json::json!({
            "job_id": cancel.job_id.to_string(),
            "capability_id": request.capability_id,
            "model_id": request.model_id,
            "params": request.params,
            "input_mime": request.input_mime,
            "input_base64": request.input_base64,
        }))
        .send()
        .await
        .map_err(|_| BridgeError::CallbackFailed)?;
    if !response.status().is_success() {
        return Err(BridgeError::CallbackFailed);
    }
    // JSON string escaping can expand UTF-8 bytes by at most 6x. Base64
    // binary output has smaller expansion; bound the wire size while reading.
    let multiplier = if descriptor.output_mime.starts_with("text/")
        || descriptor.output_mime == "application/json"
    {
        6
    } else {
        2
    };
    let cap = descriptor
        .max_output_bytes
        .saturating_mul(multiplier)
        .saturating_add(8192);
    if response.content_length().is_some_and(|length| length > cap) {
        return Err(BridgeError::InvalidOutput);
    }
    let mut body = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|_| BridgeError::CallbackFailed)?;
        if (body.len() as u64).saturating_add(chunk.len() as u64) > cap {
            return Err(BridgeError::InvalidOutput);
        }
        body.extend_from_slice(&chunk);
    }
    let response: CallbackResponse =
        serde_json::from_slice(&body).map_err(|_| BridgeError::InvalidOutput)?;
    if !response.ok || response.error.is_some() {
        return Err(BridgeError::CallbackFailed);
    }
    CapabilityOutput::from_payload(
        descriptor,
        response.output_mime,
        response.output_text,
        response.output_base64,
        response.latency_ms,
    )
    .map_err(|_| BridgeError::InvalidOutput)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::queue::SlotQueueConfig;
    use axum::{
        extract::Path,
        http::{header, HeaderMap, StatusCode},
        routing::{delete, post},
        Json, Router,
    };
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use serde_json::{json, Value};
    use tokio::sync::mpsc;

    fn registration(url: &str, share_scope: ShareScope) -> BridgeRegistration {
        BridgeRegistration {
            provider_id: "racksworth".into(),
            provider_name: "Racksworth".into(),
            callback_url: url.into(),
            callback_token: "local-worker-secret".into(),
            capabilities: vec![CapabilityDescriptor {
                capability_id: "image.generate".into(),
                model_id: "image-model".into(),
                display_name: "Image generator".into(),
                input_mimes: vec![],
                output_mime: "image/png".into(),
                max_input_bytes: 4096,
                max_output_bytes: 16,
                estimated_memory_mib: 64,
                public_share_eligible: true,
                share_scope,
            }],
        }
    }

    #[test]
    fn callback_origin_only_accepts_literal_loopback() {
        for url in [
            "http://127.0.0.1:1234",
            "http://127.0.0.1:1/",
            "http://[::1]:65535",
        ] {
            assert!(callback_origin(url).is_ok(), "{url}");
        }
        for url in [
            "https://127.0.0.1:1234",
            "http://localhost:1234",
            "http://127.1:1234",
            "http://127.0.0.2:1234",
            "http://[::ffff:127.0.0.1]:1234",
            "http://10.0.0.1:1234",
            "http://127.0.0.1",
            "http://127.0.0.1:0",
            "http://127.0.0.1:65536",
            "http://user:password@127.0.0.1:1234",
            "http://127.0.0.1:1234@evil.example",
            "http://127.0.0.1:1234/private",
            "http://127.0.0.1:1234?x=y",
            "http://127.0.0.1:1234#fragment",
            "http://2130706433:1234",
            "http://127.0.0.1:1234\\evil.example",
        ] {
            assert!(
                matches!(callback_origin(url), Err(BridgeError::InvalidCallback)),
                "{url}"
            );
        }
    }

    #[test]
    fn registration_rejects_license_scope_mismatch_and_duplicate_capabilities() {
        let registry = BridgeRegistry::new().unwrap();
        let mut provider = registration("http://127.0.0.1:1234", ShareScope::PublicPool);
        provider.capabilities[0].public_share_eligible = false;
        assert!(matches!(
            registry.register(provider),
            Err(BridgeError::PublicShareIneligible)
        ));
        assert!(registry.providers().is_empty());
        let mut provider = registration("http://127.0.0.1:1234", ShareScope::TrustedCircle);
        provider.capabilities.push(provider.capabilities[0].clone());
        assert!(matches!(
            registry.register(provider),
            Err(BridgeError::InvalidRegistration)
        ));
        assert!(registry.providers().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_expires_at_45_seconds_and_unregister_is_immediate() {
        let registry = Arc::new(BridgeRegistry::new().unwrap());
        registry.spawn_expiry_task();
        registry
            .register(registration("http://127.0.0.1:1234", ShareScope::LocalOnly))
            .unwrap();
        let first = registry.candidates("image.generate", Some("image-model"));
        assert_eq!(first.len(), 1);
        assert_eq!(registry.providers()[0].capability_count, 1);
        tokio::time::advance(Duration::from_secs(44)).await;
        registry.heartbeat("racksworth").unwrap();
        tokio::time::advance(Duration::from_secs(44)).await;
        assert_eq!(registry.all_candidates().len(), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(registry.all_candidates().is_empty());
        assert!(matches!(
            registry.heartbeat("racksworth"),
            Err(BridgeError::Unavailable)
        ));
        registry
            .register(registration("http://127.0.0.1:1234", ShareScope::LocalOnly))
            .unwrap();
        let next = registry.all_candidates();
        assert_ne!(first[0].registration_id, next[0].registration_id);
        registry.unregister("racksworth").unwrap();
        assert!(registry.providers().is_empty());
    }

    async fn serve_mock(router: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (url, server)
    }

    fn queue() -> Arc<SlotQueue> {
        SlotQueue::new(SlotQueueConfig::default(), || 1)
    }

    #[tokio::test]
    async fn invokes_http_worker_validates_magic_and_size() {
        let valid = STANDARD.encode(b"\x89PNG\r\n\x1a\n");
        let queue = queue();
        for (data, ok) in [
            (valid, true),
            (STANDARD.encode(b"fake png"), false),
            (STANDARD.encode(b"\x89PNG\r\n\x1a\n123456789"), false),
        ] {
            let router = Router::new().route("/v1/bridge/invoke", post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let data = data.clone();
                async move {
                    assert_eq!(headers[header::AUTHORIZATION], "Bearer local-worker-secret");
                    assert_eq!(body["capability_id"], "image.generate");
                    assert_eq!(body["model_id"], "image-model");
                    assert_eq!(body["params"]["prompt"], "draw a tree");
                    assert!(Uuid::parse_str(body["job_id"].as_str().unwrap()).is_ok());
                    Json(json!({"ok": true, "output_mime": "image/png", "output_base64": data, "latency_ms": 4}))
                }
            })).route("/v1/bridge/jobs/:id", delete(|| async { StatusCode::NO_CONTENT }));
            let (url, server) = serve_mock(router).await;
            let registry = BridgeRegistry::new().unwrap();
            registry
                .register(registration(&url, ShareScope::LocalOnly))
                .unwrap();
            let candidate = registry.all_candidates().pop().unwrap();
            let output = registry
                .invoke(
                    &candidate,
                    json!({"prompt": "draw a tree"}),
                    None,
                    None,
                    &queue,
                    QueueCaller::Local,
                )
                .await;
            if ok {
                let output = output.unwrap();
                assert_eq!(output.latency_ms, 4);
                output.validate_for(&candidate.descriptor).unwrap();
            } else {
                assert!(matches!(output, Err(BridgeError::InvalidOutput)));
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn public_preemption_and_client_disconnect_send_authenticated_delete() {
        for preempt in [true, false] {
            let (started_tx, mut started_rx) = mpsc::unbounded_channel::<String>();
            let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel::<String>();
            let router = Router::new()
                .route(
                    "/v1/bridge/invoke",
                    post(move |headers: HeaderMap, Json(body): Json<Value>| {
                        let started_tx = started_tx.clone();
                        async move {
                            assert_eq!(
                                headers[header::AUTHORIZATION],
                                "Bearer local-worker-secret"
                            );
                            started_tx
                                .send(body["job_id"].as_str().unwrap().into())
                                .unwrap();
                            std::future::pending::<StatusCode>().await
                        }
                    }),
                )
                .route(
                    "/v1/bridge/jobs/:id",
                    delete(move |headers: HeaderMap, Path(job_id): Path<String>| {
                        let cancel_tx = cancel_tx.clone();
                        async move {
                            assert_eq!(
                                headers[header::AUTHORIZATION],
                                "Bearer local-worker-secret"
                            );
                            cancel_tx.send(job_id).unwrap();
                            StatusCode::NO_CONTENT
                        }
                    }),
                );
            let (url, server) = serve_mock(router).await;
            let registry = Arc::new(BridgeRegistry::new().unwrap());
            registry
                .register(registration(&url, ShareScope::PublicPool))
                .unwrap();
            let candidate = registry.all_candidates().pop().unwrap();
            let queue = queue();
            let task_queue = queue.clone();
            let job = tokio::spawn(async move {
                registry
                    .invoke(
                        &candidate,
                        json!({"prompt": "draw a tree"}),
                        None,
                        None,
                        &task_queue,
                        QueueCaller::PublicPool(phase_net::PeerId::random()),
                    )
                    .await
            });
            let wait = Duration::from_secs(5);
            let started = tokio::time::timeout(wait, started_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if preempt {
                let local = queue
                    .acquire_preempting_public(QueueCaller::Local, false, wait)
                    .await
                    .expect("public job yields slot");
                assert!(matches!(job.await.unwrap(), Err(BridgeError::Cancelled)));
                drop(local);
            } else {
                job.abort();
                assert!(job.await.unwrap_err().is_cancelled());
            }
            let cancelled = tokio::time::timeout(wait, cancel_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(started, cancelled);
            server.abort();
        }
    }

    #[tokio::test]
    async fn scope_guards_reject_remote_local_only_and_public_circle_only() {
        let registry = BridgeRegistry::new().unwrap();
        let queue = queue();
        for (scope, caller) in [
            (
                ShareScope::LocalOnly,
                QueueCaller::TrustedCircle(phase_net::PeerId::random()),
            ),
            (
                ShareScope::TrustedCircle,
                QueueCaller::PublicPool(phase_net::PeerId::random()),
            ),
        ] {
            registry
                .register(registration("http://127.0.0.1:1", scope))
                .unwrap();
            let candidate = registry.all_candidates().pop().unwrap();
            assert!(matches!(
                registry
                    .invoke(&candidate, json!({}), None, None, &queue, caller)
                    .await,
                Err(BridgeError::ScopeDenied)
            ));
        }
    }
}
