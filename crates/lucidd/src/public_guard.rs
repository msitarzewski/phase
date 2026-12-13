// SPDX-License-Identifier: AGPL-3.0-or-later

//! Public-pool safety primitives (Wave 2, B2 through B4).
//!
//! Self-contained building blocks for routing chats to volunteer strangers.
//! Nothing here changes routing on its own; the router and HTTP layer opt in:
//!
//! - [`RouteClass`] / [`VerificationState`] / [`Provenance`]: who ran a reply
//!   versus what was verified about it, as the `X-Lucid-Route` and
//!   `X-Lucid-Verification` headers. Parsing fails closed: anything
//!   unrecognized or duplicated is `Unknown`, never `Local`.
//! - [`CanaryQualifier`]: a budgeted canary probe a new public provider must
//!   pass, per model, before it receives a real user chat. Matching tolerates
//!   Metal/CUDA formatting drift but rejects garbage, refusals, wrong models
//!   and wrong answers.
//! - [`EphemeralSessionIdentity`]: an in-memory Ed25519 identity per public
//!   chat session, so providers cannot link one user's sessions together.
//! - [`EphemeralPublicTransport`]: the live, separately authenticated public
//!   consumer swarm and its matching in-memory signing identity.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use ed25519_dalek::{Signature, VerifyingKey};
use phase_identity::NodeIdentity;
use phase_manifest::{ManifestBuilder, ManifestError, SignedManifest};
use phase_net::libp2p_identity::{self, Keypair};
use phase_net::{Discovery, DiscoveryConfig, ReachabilityConfig};
use phase_net::{Multiaddr, PeerId};
use ring::rand::{SecureRandom, SystemRandom};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Response header naming who ran a reply.
pub const HEADER_ROUTE: &str = "x-lucid-route";
/// Response header naming what was verified about a reply so far.
pub const HEADER_VERIFICATION: &str = "x-lucid-verification";
/// Terminal NDJSON field carrying the final verification state.
pub const TERMINAL_VERIFICATION: &str = "x_lucid_verification";
/// Legacy (pre-B2) route header.
pub const LEGACY_HEADER_ROUTED_VIA: &str = "x-lucid-routed-via";
/// Legacy (pre-B2) combined trust header.
pub const LEGACY_HEADER_TRUST_LABEL: &str = "x-lucid-trust-label";
/// Legacy (pre-B2) receipt header.
pub const LEGACY_HEADER_RECEIPT_VERIFIED: &str = "x-lucid-receipt-verified";

/// Idle time between real public sessions before replacing the transport key.
const PUBLIC_TRANSPORT_IDLE: Duration = Duration::from_secs(30 * 60);
const MAX_PUBLIC_ROUTE_RELAYS: usize = 16;
const MAX_PUBLIC_ROUTE_PUBLISHERS: usize = 16;
const MAX_PUBLIC_ROUTE_ADDRESSES: usize = 8;
const PUBLIC_ROTATION_MIN_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PublicRotationError {
    #[error("public identity rotation is not supported in this node mode")]
    Unsupported,
    #[error("public ephemeral transport is unavailable")]
    Unavailable,
    #[error("public identity rotation is rate limited")]
    RateLimited,
}

enum PublicTransportMode {
    Disabled,
    Primary(Arc<PublicTransportSession>),
    Dedicated(PeerId),
}

struct PublicTransportSession {
    discovery: Arc<Discovery>,
    identity: NodeIdentity,
    sessions: Mutex<(usize, tokio::time::Instant)>,
}

impl PublicTransportSession {
    fn new(discovery: Arc<Discovery>, identity: NodeIdentity) -> Self {
        Self {
            discovery,
            identity,
            sessions: Mutex::new((0, tokio::time::Instant::now())),
        }
    }

    fn idle(&self) -> bool {
        let state = self.sessions.lock().expect("public session lock poisoned");
        state.0 == 0 && state.1.elapsed() >= PUBLIC_TRANSPORT_IDLE
    }
}

/// Keep a public transport alive for the entire logical request, including
/// streamed responses. Explicit disable/rotation overrides outstanding leases.
pub struct PublicTransportLease {
    pub discovery: Arc<Discovery>,
    pub identity: NodeIdentity,
    session: Option<Arc<PublicTransportSession>>,
}

impl Drop for PublicTransportLease {
    fn drop(&mut self) {
        let Some(session) = &self.session else { return };
        let mut state = session
            .sessions
            .lock()
            .expect("public session lock poisoned");
        state.0 -= 1;
        if state.0 == 0 {
            state.1 = tokio::time::Instant::now();
        }
    }
}

#[derive(Default)]
struct PublicTransportState {
    enabled: bool,
    terminated: bool,
    bootstrap_peers: Vec<String>,
    session: Option<Arc<PublicTransportSession>>,
    generation: u64,
    last_manual_rotation: Option<tokio::time::Instant>,
    provider_addresses: HashMap<PeerId, Vec<VerifiedPublicProvider>>,
}

impl PublicTransportState {
    fn prune_provider_addresses(&mut self) {
        let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
        self.provider_addresses.retain(|_, providers| {
            providers.retain(|provider| provider.expires_at_ms > now);
            !providers.is_empty()
        });
    }
}

/// A verified public catalog publisher and its signed rendezvous addresses.
pub struct VerifiedPublicProvider {
    pub peer_id: PeerId,
    pub addresses: Vec<Multiaddr>,
    pub expires_at_ms: u64,
}

/// An immutable generation token. Even primary-swarm consent cycling must
/// invalidate a sweep that began before the disable.
pub struct PublicDiscoverySnapshot {
    pub discovery: Arc<Discovery>,
    generation: u64,
}

impl PublicDiscoverySnapshot {
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// Owns the public consumer's transport and signing key as one indivisible
/// pair. Persistent nodes have no path to the primary swarm through this
/// controller; a missing or stopped session fails closed.
pub struct EphemeralPublicTransport {
    mode: PublicTransportMode,
    state: tokio::sync::Mutex<PublicTransportState>,
    refresh: tokio::sync::Notify,
    #[cfg(test)]
    next_start_hook: Mutex<Option<TestStartHook>>,
}

#[cfg(test)]
enum TestStartHook {
    Fail,
    Pause(Arc<tokio::sync::Notify>),
}

impl EphemeralPublicTransport {
    pub fn dedicated(persistent_peer: PeerId) -> Self {
        Self::new(PublicTransportMode::Dedicated(persistent_peer))
    }

    /// Only for daemons explicitly started with an ephemeral primary identity.
    pub fn primary(discovery: Arc<Discovery>, identity: NodeIdentity) -> Self {
        Self::new(PublicTransportMode::Primary(Arc::new(
            PublicTransportSession::new(discovery, identity),
        )))
    }

    pub fn disabled() -> Self {
        Self::new(PublicTransportMode::Disabled)
    }

    fn new(mode: PublicTransportMode) -> Self {
        Self {
            mode,
            state: tokio::sync::Mutex::new(PublicTransportState::default()),
            refresh: tokio::sync::Notify::new(),
            #[cfg(test)]
            next_start_hook: Mutex::new(None),
        }
    }

    pub async fn set_bootstrap_peers(&self, peers: Vec<String>) {
        self.state.lock().await.bootstrap_peers = peers;
    }

    #[cfg(test)]
    pub(crate) fn fail_next_start(&self) {
        *self.next_start_hook.lock().unwrap() = Some(TestStartHook::Fail);
    }

    async fn start(&self, state: &mut PublicTransportState) -> anyhow::Result<()> {
        let session = match &self.mode {
            PublicTransportMode::Disabled => {
                anyhow::bail!("public ephemeral transport is unavailable in this node mode")
            }
            PublicTransportMode::Primary(session) => {
                anyhow::ensure!(
                    session.discovery.is_active(),
                    "public ephemeral primary transport is stopped"
                );
                anyhow::ensure!(
                    peer_id_of_key(&session.identity.verifying_key())
                        == Some(*session.discovery.local_peer_id()),
                    "public identity does not match transport"
                );
                session.clone()
            }
            PublicTransportMode::Dedicated(persistent_peer) => {
                let identity = NodeIdentity::generate();
                anyhow::ensure!(
                    peer_id_of_key(&identity.verifying_key())
                        .is_some_and(|peer| peer != *persistent_peer),
                    "public transport identity derivation or collision"
                );
                let discovery = Arc::new(Discovery::new_with_reachability(
                    DiscoveryConfig {
                        identity: Some(identity.clone()),
                        bootstrap_peers: state.bootstrap_peers.clone(),
                        ..DiscoveryConfig::default()
                    },
                    ReachabilityConfig {
                        outbound_only: true,
                        public_consumer_only: true,
                        public_consumer_excluded_peer: Some(*persistent_peer),
                        ..ReachabilityConfig::default()
                    },
                )?);
                anyhow::ensure!(
                    discovery.local_peer_id() != persistent_peer,
                    "public transport identity collision"
                );
                // A rotation must not expose an active handle until the new
                // driver's address book is seeded. Only unexpired verified
                // public rendezvous routes survive, never the old identity.
                state.prune_provider_addresses();
                let addresses = state
                    .provider_addresses
                    .values()
                    .flatten()
                    .flat_map(|provider| {
                        provider
                            .addresses
                            .iter()
                            .map(|address| (provider.peer_id, address.clone()))
                    })
                    .collect();
                if let Err(error) = discovery.seed_public_peer_addresses(addresses).await {
                    discovery.shutdown().await;
                    return Err(error);
                }
                #[cfg(test)]
                {
                    let hook = self.next_start_hook.lock().unwrap().take();
                    match hook {
                        Some(TestStartHook::Fail) => {
                            discovery.shutdown().await;
                            anyhow::bail!("test replacement swarm start failed");
                        }
                        Some(TestStartHook::Pause(entered)) => {
                            entered.notify_one();
                            std::future::pending::<()>().await;
                        }
                        None => {}
                    }
                }
                Arc::new(PublicTransportSession::new(discovery, identity))
            }
        };
        // Keep the current swarm until its replacement is completely ready.
        // Cancellation before this swap leaves the old generation untouched;
        // after it, shutdown signals the old driver before its first await.
        let previous = state.session.replace(session);
        state.generation = state.generation.wrapping_add(1);
        self.refresh.notify_one();
        if let Some(previous) = previous {
            if matches!(self.mode, PublicTransportMode::Dedicated(_)) {
                previous.discovery.shutdown().await;
            }
        }
        Ok(())
    }

    async fn stop(&self, state: &mut PublicTransportState) {
        if let Some(session) = state.session.take() {
            if matches!(self.mode, PublicTransportMode::Dedicated(_)) {
                session.discovery.shutdown().await;
            }
        }
    }

    /// Apply live consent and expire idle dedicated identities; discovery
    /// maintenance does not count as a user session.
    pub async fn reconcile(&self, enabled: bool) -> anyhow::Result<()> {
        let mut state = self.state.lock().await;
        anyhow::ensure!(
            !state.terminated || !enabled,
            "public ephemeral transport has shut down"
        );
        state.enabled = enabled;
        if !enabled {
            self.stop(&mut state).await;
            state.provider_addresses.clear();
            return Ok(());
        }
        if state.session.as_ref().is_none_or(|session| {
            !session.discovery.is_active()
                || (matches!(self.mode, PublicTransportMode::Dedicated(_)) && session.idle())
        }) {
            if let Err(error) = self.start(&mut state).await {
                state.enabled = state
                    .session
                    .as_ref()
                    .is_some_and(|session| session.discovery.is_active());
                return Err(error);
            }
        }
        Ok(())
    }

    /// Permanently stop this controller during daemon shutdown, including
    /// against an HTTP settings request racing the graceful shutdown signal.
    pub async fn shutdown(&self) {
        let mut state = self.state.lock().await;
        state.terminated = true;
        state.enabled = false;
        self.stop(&mut state).await;
        state.provider_addresses.clear();
    }

    /// Manual rotation replaces the old swarm only after the new one is
    /// ready. Bound explicit attempts, including failed or cancelled starts.
    pub async fn rotate(&self) -> Result<(), PublicRotationError> {
        let mut state = self.state.lock().await;
        if !matches!(self.mode, PublicTransportMode::Dedicated(_)) {
            return Err(PublicRotationError::Unsupported);
        }
        if !state.enabled || state.terminated {
            return Err(PublicRotationError::Unavailable);
        }
        let now = tokio::time::Instant::now();
        if state
            .last_manual_rotation
            .is_some_and(|last| now.duration_since(last) < PUBLIC_ROTATION_MIN_INTERVAL)
        {
            return Err(PublicRotationError::RateLimited);
        }
        state.last_manual_rotation = Some(now);
        self.start(&mut state)
            .await
            .map_err(|_| PublicRotationError::Unavailable)
    }

    pub async fn acquire(&self) -> anyhow::Result<PublicTransportLease> {
        let mut state = self.state.lock().await;
        anyhow::ensure!(state.enabled, "public consumption is disabled");
        let session = state
            .session
            .as_ref()
            .filter(|session| session.discovery.is_active())
            .ok_or_else(|| anyhow::anyhow!("public ephemeral transport is unavailable"))?;
        if matches!(self.mode, PublicTransportMode::Dedicated(_)) && session.idle() {
            self.start(&mut state).await?;
        }
        let session = state
            .session
            .as_ref()
            .expect("public session initialized")
            .clone();
        session
            .sessions
            .lock()
            .expect("public session lock poisoned")
            .0 += 1;
        Ok(PublicTransportLease {
            discovery: session.discovery.clone(),
            identity: session.identity.clone(),
            session: Some(session),
        })
    }

    /// Background metadata work uses the matching key without opening a
    /// user session or extending the idle deadline.
    pub async fn acquire_background(&self) -> anyhow::Result<PublicTransportLease> {
        let state = self.state.lock().await;
        anyhow::ensure!(state.enabled, "public consumption is disabled");
        let session = state
            .session
            .as_ref()
            .filter(|session| session.discovery.is_active())
            .ok_or_else(|| anyhow::anyhow!("public ephemeral transport is unavailable"))?;
        Ok(PublicTransportLease {
            discovery: session.discovery.clone(),
            identity: session.identity.clone(),
            session: None,
        })
    }

    #[cfg(test)]
    pub async fn idle_deadline(&self) -> Option<tokio::time::Instant> {
        let state = self.state.lock().await;
        state
            .session
            .as_ref()
            .map(|session| session.sessions.lock().unwrap().1 + PUBLIC_TRANSPORT_IDLE)
    }

    pub async fn snapshot(&self) -> Option<PublicDiscoverySnapshot> {
        let state = self.state.lock().await;
        if !state.enabled {
            return None;
        }
        state
            .session
            .as_ref()
            .filter(|session| session.discovery.is_active())
            .map(|session| PublicDiscoverySnapshot {
                discovery: session.discovery.clone(),
                generation: state.generation,
            })
    }

    /// Apply cache updates while holding the same lifecycle lock as rotation.
    pub async fn apply_if_current(
        &self,
        snapshot: &PublicDiscoverySnapshot,
        relay: PeerId,
        provider_addresses: Vec<VerifiedPublicProvider>,
        apply: impl FnOnce(),
    ) -> bool {
        let mut state = self.state.lock().await;
        if !state.enabled
            || state.generation != snapshot.generation
            || !snapshot.discovery.is_active()
            || state
                .session
                .as_ref()
                .is_none_or(|session| !Arc::ptr_eq(&session.discovery, &snapshot.discovery))
        {
            return false;
        }
        state.prune_provider_addresses();
        if state.provider_addresses.contains_key(&relay)
            || state.provider_addresses.len() < MAX_PUBLIC_ROUTE_RELAYS
        {
            let mut providers = provider_addresses;
            providers.truncate(MAX_PUBLIC_ROUTE_PUBLISHERS);
            for provider in &mut providers {
                provider.addresses.retain(|address| address.len() <= 1024);
                provider.addresses.truncate(MAX_PUBLIC_ROUTE_ADDRESSES);
            }
            state.provider_addresses.insert(relay, providers);
            state.prune_provider_addresses();
        }
        apply();
        true
    }

    pub async fn wait_for_refresh(&self) {
        self.refresh.notified().await;
    }

    /// A non-session handle for rendezvous/catalog maintenance and metrics.
    pub async fn discovery(&self) -> Option<Arc<Discovery>> {
        let state = self.state.lock().await;
        if !state.enabled {
            return None;
        }
        state
            .session
            .as_ref()
            .filter(|session| session.discovery.is_active())
            .map(|session| session.discovery.clone())
    }

    pub async fn active(&self) -> bool {
        self.discovery().await.is_some()
    }
}

// ---------------------------------------------------------------------------
// Provenance
// ---------------------------------------------------------------------------

/// Who ran a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RouteClass {
    Local,
    TrustedCircle,
    TrustedCircleSharded,
    PublicPool,
    Unknown,
}

impl RouteClass {
    pub const ALL: [Self; 5] = [
        Self::Local,
        Self::TrustedCircle,
        Self::TrustedCircleSharded,
        Self::PublicPool,
        Self::Unknown,
    ];

    pub const fn as_header_value(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::TrustedCircle => "trusted-circle",
            Self::TrustedCircleSharded => "trusted-circle-sharded",
            Self::PublicPool => "public-pool",
            Self::Unknown => "unknown",
        }
    }

    /// Exact, case-sensitive match. Anything else, including padding or a
    /// comma-joined list, is `Unknown`.
    pub fn parse(value: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|class| class.as_header_value() == value)
            .unwrap_or(Self::Unknown)
    }

    /// `None` when the header is absent; `Some(Unknown)` when it is repeated,
    /// non-UTF-8 or unrecognized.
    pub fn from_headers(headers: &HeaderMap) -> Option<Self> {
        single_header(headers, HEADER_ROUTE).map(|value| value.map_or(Self::Unknown, Self::parse))
    }

    pub const fn is_public(self) -> bool {
        matches!(self, Self::PublicPool)
    }

    /// Whether a model reply on this route may trigger tools that run on this
    /// device (built-ins, MCP servers, image generation). Public strangers
    /// never may, and an unknown route fails closed.
    pub const fn permits_local_tools(self) -> bool {
        matches!(
            self,
            Self::Local | Self::TrustedCircle | Self::TrustedCircleSharded
        )
    }
}

impl fmt::Display for RouteClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_header_value())
    }
}

/// What was verified about a reply. Independent of [`RouteClass`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VerificationState {
    Local,
    ReceiptVerified,
    CanaryQualified,
    SpotChecked,
    Unknown,
}

impl VerificationState {
    pub const ALL: [Self; 5] = [
        Self::Local,
        Self::ReceiptVerified,
        Self::CanaryQualified,
        Self::SpotChecked,
        Self::Unknown,
    ];

    pub const fn as_header_value(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::ReceiptVerified => "receipt-verified",
            Self::CanaryQualified => "canary-qualified",
            Self::SpotChecked => "spot-checked",
            Self::Unknown => "unknown",
        }
    }

    /// Exact, case-sensitive match; anything else is `Unknown`.
    pub fn parse(value: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|state| state.as_header_value() == value)
            .unwrap_or(Self::Unknown)
    }

    /// `None` when absent; `Some(Unknown)` when repeated or unrecognized.
    pub fn from_headers(headers: &HeaderMap) -> Option<Self> {
        single_header(headers, HEADER_VERIFICATION)
            .map(|value| value.map_or(Self::Unknown, Self::parse))
    }

    /// The claim if `route` could have earned it, otherwise `Unknown`. A local
    /// run or locally coordinated sharded run can earn `Local`; canary
    /// qualification exists only for the public pool; receipts and spot checks
    /// need a remote executor.
    pub const fn earned_on(self, route: RouteClass) -> Self {
        let earned = matches!(
            (route, self),
            (_, Self::Unknown)
                | (RouteClass::Local, Self::Local)
                | (
                    RouteClass::TrustedCircle,
                    Self::ReceiptVerified | Self::SpotChecked
                )
                | (
                    RouteClass::TrustedCircleSharded,
                    Self::Local | Self::ReceiptVerified
                )
                | (
                    RouteClass::PublicPool,
                    Self::ReceiptVerified | Self::CanaryQualified | Self::SpotChecked
                )
        );
        if earned {
            self
        } else {
            Self::Unknown
        }
    }
}

impl fmt::Display for VerificationState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_header_value())
    }
}

/// A route plus a verification claim that route could have earned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Provenance {
    pub route: RouteClass,
    pub verification: VerificationState,
}

impl Provenance {
    pub const UNKNOWN: Self = Self {
        route: RouteClass::Unknown,
        verification: VerificationState::Unknown,
    };

    pub const fn new(route: RouteClass, verification: VerificationState) -> Self {
        Self {
            route,
            verification: verification.earned_on(route),
        }
    }

    /// Map pre-B2 `X-Lucid-Routed-Via` / `X-Lucid-Trust-Label` values.
    /// Before the public pool existed, a remote `peer` route reached only an
    /// authorized Trusted Circle or operator-pinned peer, so it maps to
    /// `TrustedCircle`. Every value is matched exactly; the rest is `Unknown`.
    pub fn from_legacy(
        routed_via: Option<&str>,
        trust_label: Option<&str>,
        receipt_verified: Option<bool>,
    ) -> Self {
        let route = match routed_via {
            Some("local") => RouteClass::Local,
            Some("peer") => RouteClass::TrustedCircle,
            Some("trusted-circle-sharded") => RouteClass::TrustedCircleSharded,
            _ => RouteClass::Unknown,
        };
        let receipt_ok = receipt_verified != Some(false);
        // A legacy label counts only on the legacy route it belongs to; the
        // sharded label states the route, and only a verified receipt adds
        // verification.
        let verification = match (route, trust_label) {
            (RouteClass::Local, Some("local")) => VerificationState::Local,
            (RouteClass::TrustedCircle, Some("remote-receipt-verified")) if receipt_ok => {
                VerificationState::ReceiptVerified
            }
            (RouteClass::TrustedCircle, Some("remote-spot-checked")) if receipt_ok => {
                VerificationState::SpotChecked
            }
            (RouteClass::TrustedCircleSharded, Some("trusted-circle-sharded"))
                if receipt_verified == Some(true) =>
            {
                VerificationState::ReceiptVerified
            }
            _ => VerificationState::Unknown,
        };
        Self::new(route, verification)
    }

    /// Read provenance from response headers, preferring `X-Lucid-Route` /
    /// `X-Lucid-Verification` and falling back to the legacy headers for
    /// anything the new headers do not state. Duplicate headers are `Unknown`.
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let legacy = Self::from_legacy_headers(headers);
        Self::new(
            RouteClass::from_headers(headers).unwrap_or(legacy.route),
            VerificationState::from_headers(headers).unwrap_or(legacy.verification),
        )
    }

    fn from_legacy_headers(headers: &HeaderMap) -> Self {
        // A repeated or non-ASCII legacy header reads as an unrecognized value.
        let value = |name| single_header(headers, name).map(|value| value.unwrap_or(""));
        let receipt = match value(LEGACY_HEADER_RECEIPT_VERIFIED) {
            Some("true") => Some(true),
            Some("false") => Some(false),
            _ => None,
        };
        Self::from_legacy(
            value(LEGACY_HEADER_ROUTED_VIA),
            value(LEGACY_HEADER_TRUST_LABEL),
            receipt,
        )
    }

    /// Header values to emit for this provenance.
    pub const fn header_values(self) -> [(&'static str, &'static str); 2] {
        [
            (HEADER_ROUTE, self.route.as_header_value()),
            (HEADER_VERIFICATION, self.verification.as_header_value()),
        ]
    }
}

/// `None` when absent, `Some(None)` when repeated or not visible ASCII,
/// otherwise the one value.
fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<Option<&'a str>> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return Some(None);
    }
    Some(first.to_str().ok())
}

// ---------------------------------------------------------------------------
// Canary qualification
// ---------------------------------------------------------------------------

const CANARY_SEED_DOMAIN: &[u8] = b"lucid-canary-probe:v1\0";
const MAX_MODEL_KEY_BYTES: usize = 256;
/// A canary answer is one short line; anything longer is not an answer.
const MAX_CANARY_ANSWER_TOKENS: usize = 64;
const REFUSAL_PHRASES: [&str; 9] = [
    "i can t",
    "i cannot",
    "i m sorry",
    "i am sorry",
    "as an ai",
    "i m unable",
    "i am unable",
    "i won t",
    "i will not",
];

/// Bounds for canary qualification. Defaults favor few probes: each probe is
/// real compute spent on a stranger's GPU and a signal to that stranger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanaryConfig {
    /// Probes one `(peer, model)` may receive per `budget_window`.
    pub probes_per_peer: u32,
    /// Probes this node may send to all peers per `budget_window`, so a flood
    /// of fresh identities cannot make it probe without bound.
    pub global_probes: u32,
    pub budget_window: Duration,
    /// How long a pass qualifies a `(peer, model)` for real chats.
    pub qualification_ttl: Duration,
    /// An unanswered probe stops blocking new probes after this.
    pub probe_timeout: Duration,
    /// Maximum `(peer, model)` entries tracked at once.
    pub max_tracked: usize,
    /// Output cap for a probe request (room for a brief reasoning block).
    pub max_output_tokens: u32,
}

impl Default for CanaryConfig {
    fn default() -> Self {
        Self {
            probes_per_peer: 5,
            global_probes: 64,
            budget_window: Duration::from_secs(60 * 60),
            qualification_ttl: Duration::from_secs(6 * 60 * 60),
            probe_timeout: Duration::from_secs(2 * 60),
            max_tracked: 1_024,
            max_output_tokens: 512,
        }
    }
}

/// A probe to send as an ordinary text chat at temperature 0 with `seed`.
/// It never carries user content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanaryProbe {
    pub probe_id: u64,
    pub prompt: String,
    pub max_output_tokens: u32,
    pub seed: u32,
}

/// How a probe reply ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanaryCompletion {
    Stop,
    Length,
    Error,
    Cancelled,
}

/// The parts of a probe reply the matcher reads.
#[derive(Debug, Clone, Copy)]
pub struct CanaryReply<'a> {
    pub text: &'a str,
    /// The `model` the provider reported, if any.
    pub reported_model: Option<&'a str>,
    pub completion: CanaryCompletion,
    /// Whether the reply's signed receipt verified.
    pub receipt_verified: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanaryFailure {
    /// No probe with this id is outstanding for this peer and model.
    UnknownProbe,
    /// The answer arrived after `probe_timeout`.
    Expired,
    NoReceipt,
    Errored,
    Empty,
    Truncated,
    Refused,
    Garbage,
    WrongModel,
    WrongAnswer,
}

impl CanaryFailure {
    /// Failures that show a dishonest or broken provider rather than a
    /// transport problem. Record these as
    /// `EvidenceOutcome::CanaryQualificationFailure` (an integrity strike).
    pub const fn is_integrity_failure(self) -> bool {
        matches!(
            self,
            Self::Refused | Self::Garbage | Self::WrongModel | Self::WrongAnswer
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanaryVerdict {
    Pass { qualified_until_unix_ms: u64 },
    Fail(CanaryFailure),
}

/// What to do before sending a real chat to a public `(peer, model)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanaryAdmission {
    /// Route real chats until this time.
    Qualified { until_unix_ms: u64 },
    /// Send this probe first; do not send the user's chat to this peer.
    Probe(CanaryProbe),
    /// A probe is outstanding; do not send the user's chat to this peer.
    AwaitingProbe { probe_id: u64 },
    /// Not qualified and out of probe budget; do not use this peer.
    BudgetExhausted { retry_after_unix_ms: u64 },
}

impl CanaryAdmission {
    pub fn permits_user_chat(&self) -> bool {
        matches!(self, Self::Qualified { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Expectation {
    /// The reply must contain this code (any case, hyphens or spacing).
    Echo { code: String },
    /// The reply's only number other than the operands must be their sum.
    Sum { left: u32, right: u32 },
}

#[derive(Debug)]
struct Outstanding {
    probe_id: u64,
    issued_at: u64,
    expectation: Expectation,
}

#[derive(Debug, Default)]
struct PeerCanary {
    qualified_until: Option<u64>,
    probe_times: VecDeque<u64>,
    outstanding: Option<Outstanding>,
    last_touched: u64,
}

#[derive(Debug, Default)]
struct QualifierState {
    entries: HashMap<(PeerId, String), PeerCanary>,
    global_probe_times: VecDeque<u64>,
    next_probe_id: u64,
}

/// Budgeted, TTL-cached canary qualification of public providers, per model.
pub struct CanaryQualifier {
    config: CanaryConfig,
    secret: [u8; 32],
    state: Mutex<QualifierState>,
}

/// Own the outstanding probe across transport awaits, including cancellation.
#[must_use = "dropping the guard aborts the outstanding probe"]
pub(crate) struct ProbeGuard<'a> {
    qualifier: &'a CanaryQualifier,
    peer: &'a PeerId,
    model: &'a str,
    probe_id: u64,
    armed: bool,
}

impl ProbeGuard<'_> {
    pub(crate) fn record_reply(
        mut self,
        reply: &CanaryReply<'_>,
        now_unix_ms: u64,
    ) -> Result<CanaryVerdict, PublicGuardError> {
        let verdict = self.qualifier.record_reply(
            self.peer,
            self.model,
            self.probe_id,
            reply,
            now_unix_ms,
        )?;
        self.armed = false;
        Ok(verdict)
    }
}

impl Drop for ProbeGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self
                .qualifier
                .abort_probe(self.peer, self.model, self.probe_id);
        }
    }
}

impl fmt::Debug for CanaryQualifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CanaryQualifier")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl CanaryQualifier {
    /// A qualifier whose probe parameters come from a fresh process-local
    /// secret, so providers cannot precompute answers.
    pub fn new(config: CanaryConfig) -> Result<Self, PublicGuardError> {
        let mut secret = [0_u8; 32];
        SystemRandom::new()
            .fill(&mut secret)
            .map_err(|_| PublicGuardError::Randomness)?;
        Ok(Self::with_secret(config, secret))
    }

    /// Deterministic probes for a given secret (tests and replay).
    pub fn with_secret(config: CanaryConfig, secret: [u8; 32]) -> Self {
        Self {
            config,
            secret,
            state: Mutex::new(QualifierState::default()),
        }
    }

    pub fn config(&self) -> &CanaryConfig {
        &self.config
    }

    pub(crate) fn guard_probe<'a>(
        &'a self,
        peer: &'a PeerId,
        model: &'a str,
        probe_id: u64,
    ) -> ProbeGuard<'a> {
        ProbeGuard {
            qualifier: self,
            peer,
            model,
            probe_id,
            armed: true,
        }
    }

    /// Decide whether a real chat may go to `peer` for `model` now, issuing a
    /// probe when one is due and the budgets allow it.
    pub fn admit(
        &self,
        peer: &PeerId,
        model: &str,
        now_unix_ms: u64,
    ) -> Result<CanaryAdmission, PublicGuardError> {
        let key = (*peer, model_key(model)?);
        let window = duration_ms(self.config.budget_window);
        let timeout = duration_ms(self.config.probe_timeout);
        let mut guard = self
            .state
            .lock()
            .map_err(|_| PublicGuardError::LockPoisoned)?;
        let state = &mut *guard;
        prune(&mut state.global_probe_times, now_unix_ms, window);
        if !state.entries.contains_key(&key) && state.entries.len() >= self.config.max_tracked {
            evict_one(&mut state.entries, now_unix_ms, timeout);
            if state.entries.len() >= self.config.max_tracked {
                return Ok(CanaryAdmission::BudgetExhausted {
                    retry_after_unix_ms: now_unix_ms.saturating_add(timeout),
                });
            }
        }
        let global_full = state.global_probe_times.len() >= self.config.global_probes as usize;
        let global_retry = state
            .global_probe_times
            .front()
            .map_or(now_unix_ms, |oldest| oldest.saturating_add(window));
        let probe_id = state.next_probe_id;
        let entry = state.entries.entry(key.clone()).or_default();
        entry.last_touched = now_unix_ms;

        if let Some(until) = entry.qualified_until {
            if until > now_unix_ms {
                return Ok(CanaryAdmission::Qualified {
                    until_unix_ms: until,
                });
            }
            entry.qualified_until = None;
        }
        if let Some(outstanding) = &entry.outstanding {
            if now_unix_ms.saturating_sub(outstanding.issued_at) < timeout {
                return Ok(CanaryAdmission::AwaitingProbe {
                    probe_id: outstanding.probe_id,
                });
            }
            // A silent probe still spent its budget.
            entry.outstanding = None;
        }
        prune(&mut entry.probe_times, now_unix_ms, window);
        if entry.probe_times.len() >= self.config.probes_per_peer as usize {
            let retry = entry
                .probe_times
                .front()
                .map_or(now_unix_ms, |oldest| oldest.saturating_add(window));
            return Ok(CanaryAdmission::BudgetExhausted {
                retry_after_unix_ms: retry,
            });
        }
        if global_full {
            return Ok(CanaryAdmission::BudgetExhausted {
                retry_after_unix_ms: global_retry,
            });
        }

        let seed = probe_seed(&self.secret, peer, &key.1, probe_id);
        let (prompt, expectation) = build_probe(&seed);
        entry.probe_times.push_back(now_unix_ms);
        entry.outstanding = Some(Outstanding {
            probe_id,
            issued_at: now_unix_ms,
            expectation,
        });
        state.global_probe_times.push_back(now_unix_ms);
        state.next_probe_id = probe_id.wrapping_add(1);
        Ok(CanaryAdmission::Probe(CanaryProbe {
            probe_id,
            prompt,
            max_output_tokens: self.config.max_output_tokens,
            // Clamp to signed 32-bit range (`0..=i32::MAX`) so llama-server's
            // `MAX_SEED` validator accepts 100% of generated canary probes.
            seed: u32::from_le_bytes([seed[28], seed[29], seed[30], seed[31]]) & (i32::MAX as u32),
        }))
    }

    /// Judge the reply to an outstanding probe. A pass qualifies the
    /// `(peer, model)` for `qualification_ttl`; any failure clears it.
    pub fn record_reply(
        &self,
        peer: &PeerId,
        model: &str,
        probe_id: u64,
        reply: &CanaryReply<'_>,
        now_unix_ms: u64,
    ) -> Result<CanaryVerdict, PublicGuardError> {
        let key = (*peer, model_key(model)?);
        let mut state = self
            .state
            .lock()
            .map_err(|_| PublicGuardError::LockPoisoned)?;
        let Some(outstanding) = state.entries.get_mut(&key).and_then(|entry| {
            entry
                .outstanding
                .take_if(|outstanding| outstanding.probe_id == probe_id)
        }) else {
            return Ok(CanaryVerdict::Fail(CanaryFailure::UnknownProbe));
        };
        let Some(entry) = state.entries.get_mut(&key) else {
            return Ok(CanaryVerdict::Fail(CanaryFailure::UnknownProbe));
        };
        entry.last_touched = now_unix_ms;
        entry.qualified_until = None;
        if now_unix_ms.saturating_sub(outstanding.issued_at)
            >= duration_ms(self.config.probe_timeout)
        {
            return Ok(CanaryVerdict::Fail(CanaryFailure::Expired));
        }
        match judge(&outstanding.expectation, model, reply) {
            Ok(()) => {
                let until = now_unix_ms.saturating_add(duration_ms(self.config.qualification_ttl));
                entry.qualified_until = Some(until);
                Ok(CanaryVerdict::Pass {
                    qualified_until_unix_ms: until,
                })
            }
            Err(failure) => Ok(CanaryVerdict::Fail(failure)),
        }
    }

    /// Clear an outstanding probe slot after cancellation or a transport failure so
    /// the peer is not penalized with a false `NoReceipt` integrity strike or
    /// stuck in `AwaitingProbe` for the full timeout. Probe budget is still
    /// consumed to bound retries.
    pub fn abort_probe(
        &self,
        peer: &PeerId,
        model: &str,
        probe_id: u64,
    ) -> Result<(), PublicGuardError> {
        let key = (*peer, model_key(model)?);
        let mut state = self
            .state
            .lock()
            .map_err(|_| PublicGuardError::LockPoisoned)?;
        if let Some(entry) = state.entries.get_mut(&key) {
            let _ = entry
                .outstanding
                .take_if(|outstanding| outstanding.probe_id == probe_id);
        }
        Ok(())
    }

    /// Drop every qualification of `peer`, e.g. after an integrity strike
    /// on ordinary traffic. Probe budgets are kept.
    pub fn revoke(&self, peer: &PeerId) -> Result<(), PublicGuardError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| PublicGuardError::LockPoisoned)?;
        for ((entry_peer, _), entry) in state.entries.iter_mut() {
            if entry_peer == peer {
                entry.qualified_until = None;
            }
        }
        Ok(())
    }
}

fn model_key(model: &str) -> Result<String, PublicGuardError> {
    let key = normalize_model_name(model);
    if key.is_empty() || key.len() > MAX_MODEL_KEY_BYTES {
        return Err(PublicGuardError::InvalidModel);
    }
    Ok(key)
}

fn normalize_model_name(model: &str) -> String {
    let lower = model.trim().to_ascii_lowercase();
    lower
        .strip_suffix(":latest")
        .map(str::to_string)
        .unwrap_or(lower)
}

fn prune(times: &mut VecDeque<u64>, now: u64, window: u64) {
    while times
        .front()
        .is_some_and(|at| now.saturating_sub(*at) >= window)
    {
        times.pop_front();
    }
}

/// Evict the least recently touched entry that holds no live qualification
/// or unexpired probe. Live entries are never evicted to make room.
fn evict_one(entries: &mut HashMap<(PeerId, String), PeerCanary>, now: u64, timeout: u64) {
    let victim = entries
        .iter()
        .filter(|(_, entry)| {
            entry
                .outstanding
                .as_ref()
                .is_none_or(|probe| now.saturating_sub(probe.issued_at) >= timeout)
                && entry.qualified_until.is_none_or(|until| until <= now)
        })
        .min_by_key(|(_, entry)| entry.last_touched)
        .map(|(key, _)| key.clone());
    if let Some(key) = victim {
        entries.remove(&key);
    }
}

fn probe_seed(secret: &[u8; 32], peer: &PeerId, model: &str, probe_id: u64) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(CANARY_SEED_DOMAIN);
    hasher.update(secret);
    let peer_bytes = peer.to_bytes();
    hasher.update((peer_bytes.len() as u32).to_le_bytes());
    hasher.update(&peer_bytes);
    hasher.update((model.len() as u32).to_le_bytes());
    hasher.update(model.as_bytes());
    hasher.update(probe_id.to_le_bytes());
    hasher.finalize().into()
}

fn build_probe(seed: &[u8; 32]) -> (String, Expectation) {
    if seed[0] & 1 == 0 {
        let code = format!(
            "LUCID-{:02X}{:02X}-{:02X}{:02X}",
            seed[1], seed[2], seed[3], seed[4]
        );
        (
            format!("Reply with exactly this code and nothing else: {code}"),
            Expectation::Echo { code },
        )
    } else {
        let left = 11 + u32::from(seed[1]) % 88;
        let right = 11 + u32::from(seed[2]) % 88;
        (
            format!("What is {left} + {right}? Reply with only the number."),
            Expectation::Sum { left, right },
        )
    }
}

fn judge(
    expectation: &Expectation,
    requested_model: &str,
    reply: &CanaryReply<'_>,
) -> Result<(), CanaryFailure> {
    if !reply.receipt_verified {
        return Err(CanaryFailure::NoReceipt);
    }
    if matches!(
        reply.completion,
        CanaryCompletion::Error | CanaryCompletion::Cancelled
    ) {
        return Err(CanaryFailure::Errored);
    }
    if reply.reported_model.is_some_and(|reported| {
        normalize_model_name(reported) != normalize_model_name(requested_model)
    }) {
        return Err(CanaryFailure::WrongModel);
    }
    let truncated = reply.completion == CanaryCompletion::Length;
    let Some(visible) = strip_reasoning(reply.text) else {
        return Err(if truncated {
            CanaryFailure::Truncated
        } else {
            CanaryFailure::Garbage
        });
    };
    let folded = fold_text(&visible);
    let tokens = tokenize(&folded);
    if tokens.is_empty() {
        return Err(if truncated {
            CanaryFailure::Truncated
        } else {
            CanaryFailure::Empty
        });
    }
    if looks_like_garbage(&visible, &tokens) {
        return Err(CanaryFailure::Garbage);
    }
    let answered = match expectation {
        Expectation::Echo { code } => contains_code(&tokens, code),
        Expectation::Sum { left, right } => sum_matches(&folded, &tokens, *left, *right),
    };
    if answered {
        Ok(())
    } else if truncated {
        Err(CanaryFailure::Truncated)
    } else if is_refusal(&tokens) {
        Err(CanaryFailure::Refused)
    } else {
        Err(CanaryFailure::WrongAnswer)
    }
}

/// Visible text with `<think>…</think>` blocks removed. `None` when a
/// reasoning block never closes, so no answer was given.
fn strip_reasoning(text: &str) -> Option<String> {
    let mut visible = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(open) = ["<think>", "<thinking>"]
            .into_iter()
            .filter_map(|tag| lower.find(tag).map(|at| (at, tag)))
            .min_by_key(|(at, _)| *at)
        else {
            visible.push_str(rest);
            return Some(visible);
        };
        visible.push_str(&rest[..open.0]);
        let close = open.1.replacen('<', "</", 1);
        let after_open = &lower[open.0 + open.1.len()..];
        let close_at = after_open.find(close.as_str())?;
        rest = &rest[open.0 + open.1.len() + close_at + close.len()..];
    }
}

/// Fold full-width ASCII and typographic punctuation to ASCII and lowercase.
/// Metal and CUDA builds can differ in such formatting on the same weights.
fn fold_text(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch),
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{2018}' | '\u{2019}' | '\u{02BC}' => '\'',
            '\u{00A0}' | '\u{2007}' | '\u{202F}' => ' ',
            other => other,
        })
        .flat_map(char::to_lowercase)
        .collect()
}

fn tokenize(folded: &str) -> Vec<&str> {
    folded
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect()
}

fn looks_like_garbage(visible: &str, tokens: &[&str]) -> bool {
    if tokens.len() > MAX_CANARY_ANSWER_TOKENS {
        return true;
    }
    let mut printable = 0_usize;
    let mut alphanumeric = 0_usize;
    let mut broken = 0_usize;
    for ch in visible.chars().filter(|ch| !ch.is_whitespace()) {
        printable += 1;
        if ch.is_alphanumeric() {
            alphanumeric += 1;
        }
        if ch == '\u{FFFD}' || ch.is_control() {
            broken += 1;
        }
    }
    if printable == 0 || broken * 20 > printable || alphanumeric * 10 < printable * 3 {
        return true;
    }
    if tokens.len() >= 8 {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for token in tokens {
            *counts.entry(token).or_default() += 1;
        }
        if counts.values().any(|count| count * 10 > tokens.len() * 6) {
            return true;
        }
    }
    false
}

fn contains_code(tokens: &[&str], code: &str) -> bool {
    let expected: String = code
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    (0..tokens.len()).any(|start| {
        let mut joined = String::new();
        tokens[start..].iter().take(3).any(|token| {
            joined.push_str(token);
            joined == expected
        })
    })
}

fn sum_matches(folded: &str, tokens: &[&str], left: u32, right: u32) -> bool {
    let expected = left + right;
    let mut numbers = extract_integers(folded);
    if numbers.is_empty() {
        numbers.extend(spelled_number(tokens));
    }
    let mut operands = vec![left, right];
    let mut others = Vec::new();
    for number in numbers {
        if let Some(index) = operands.iter().position(|operand| *operand == number) {
            operands.swap_remove(index);
        } else {
            others.push(number);
        }
    }
    !others.is_empty() && others.iter().all(|number| *number == expected)
}

/// Integers in the text; `85.0` reads as `85`.
fn extract_integers(folded: &str) -> Vec<u32> {
    let bytes = folded.as_bytes();
    let mut numbers = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        let digits = &folded[start..index];
        if index + 1 < bytes.len() && bytes[index] == b'.' && bytes[index + 1].is_ascii_digit() {
            let fraction_start = index + 1;
            let mut end = fraction_start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if bytes[fraction_start..end].iter().any(|byte| *byte != b'0') {
                // A non-integer answer is never the sum of two integers.
                numbers.push(u32::MAX);
            } else {
                numbers.push(digits.parse().unwrap_or(u32::MAX));
            }
            index = end;
            continue;
        }
        numbers.push(digits.parse().unwrap_or(u32::MAX));
    }
    numbers
}

/// The value of a spelled-out English number below 1000 (for example
/// "one hundred ninety-six"), when the reply has no digits.
fn spelled_number(tokens: &[&str]) -> Option<u32> {
    let mut total = 0_u32;
    let mut seen = false;
    for token in tokens {
        let value = match *token {
            "zero" => 0,
            "one" => 1,
            "two" => 2,
            "three" => 3,
            "four" => 4,
            "five" => 5,
            "six" => 6,
            "seven" => 7,
            "eight" => 8,
            "nine" => 9,
            "ten" => 10,
            "eleven" => 11,
            "twelve" => 12,
            "thirteen" => 13,
            "fourteen" => 14,
            "fifteen" => 15,
            "sixteen" => 16,
            "seventeen" => 17,
            "eighteen" => 18,
            "nineteen" => 19,
            "twenty" => 20,
            "thirty" => 30,
            "forty" => 40,
            "fifty" => 50,
            "sixty" => 60,
            "seventy" => 70,
            "eighty" => 80,
            "ninety" => 90,
            "hundred" => {
                total = total.max(1).saturating_mul(100);
                seen = true;
                continue;
            }
            "and" if seen => continue,
            _ if seen => break,
            _ => continue,
        };
        total = total.saturating_add(value);
        seen = true;
    }
    seen.then_some(total)
}

fn is_refusal(tokens: &[&str]) -> bool {
    let text = tokens.join(" ");
    REFUSAL_PHRASES.iter().any(|phrase| text.contains(phrase))
}

/// Whether two greedy replies to the same prompt from different backends
/// (for example Metal and CUDA builds of the same weights) agree. Floating
/// point drift makes greedy decoding diverge at some token and continue
/// differently, so exact text equality is the wrong test: the replies agree
/// when their normalized tokens share a long common prefix, or when they
/// overlap heavily at a similar length.
pub fn replies_agree_across_backends(reference: &str, candidate: &str) -> bool {
    let reference = fold_text(&strip_reasoning(reference).unwrap_or_default());
    let candidate = fold_text(&strip_reasoning(candidate).unwrap_or_default());
    let left = tokenize(&reference);
    let right = tokenize(&candidate);
    if left.is_empty() || right.is_empty() {
        return left.is_empty() && right.is_empty();
    }
    let shorter = left.len().min(right.len());
    let longer = left.len().max(right.len());
    let prefix = left.iter().zip(&right).take_while(|(a, b)| a == b).count();
    if prefix == shorter && longer <= shorter.saturating_mul(2) {
        return true;
    }
    if prefix >= 16 {
        return true;
    }
    if longer > shorter.saturating_mul(2) {
        return false;
    }
    let left_set: std::collections::HashSet<&str> = left.iter().copied().collect();
    let right_set: std::collections::HashSet<&str> = right.iter().copied().collect();
    let shared = left_set.intersection(&right_set).count();
    let union = left_set.union(&right_set).count();
    shared * 10 >= union * 6
}

// ---------------------------------------------------------------------------
// Ephemeral per-session identity
// ---------------------------------------------------------------------------

/// Default lifetime of one ephemeral public-pool identity.
pub const DEFAULT_EPHEMERAL_IDENTITY_TTL: Duration = Duration::from_secs(60 * 60);
/// Most concurrent public sessions holding an ephemeral identity.
pub const MAX_EPHEMERAL_SESSIONS: usize = 64;
const MIN_EPHEMERAL_IDENTITY_TTL: Duration = Duration::from_secs(1);
const MAX_IDENTITY_ATTEMPTS: usize = 8;

/// An Ed25519 identity for outbound public-pool requests. It exists only in
/// memory: there is no way to save, serialize or export it as a
/// `NodeIdentity`, and it is never the persistent `identity.key`.
///
/// The libp2p transport also authenticates with a key. To stop a provider
/// from linking sessions through the connection itself, public requests must
/// use a transport identity from [`EphemeralSessionIdentity::libp2p_keypair`]
/// as well, not the node's persistent swarm key.
pub struct EphemeralSessionIdentity {
    identity: NodeIdentity,
    peer_id: PeerId,
    created: Instant,
    ttl: Duration,
}

impl fmt::Debug for EphemeralSessionIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EphemeralSessionIdentity")
            .field("peer_id", &self.peer_id)
            .field("ttl", &self.ttl)
            .finish_non_exhaustive()
    }
}

impl EphemeralSessionIdentity {
    /// A fresh identity that differs from `persistent`, created at `now`.
    pub fn generate(
        persistent: &PeerId,
        ttl: Duration,
        now: Instant,
    ) -> Result<Self, PublicGuardError> {
        for _ in 0..MAX_IDENTITY_ATTEMPTS {
            let identity = NodeIdentity::generate();
            let Some(peer_id) = peer_id_of_key(&identity.verifying_key()) else {
                continue;
            };
            if peer_id == *persistent {
                continue;
            }
            return Ok(Self {
                identity,
                peer_id,
                created: now,
                ttl: ttl.max(MIN_EPHEMERAL_IDENTITY_TTL),
            });
        }
        Err(PublicGuardError::IdentityDerivation)
    }

    pub fn peer_id(&self) -> PeerId {
        self.peer_id
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        self.identity.verifying_key()
    }

    pub fn sign(&self, message: &[u8]) -> Signature {
        self.identity.sign(message)
    }

    /// Sign a job manifest as this ephemeral issuer.
    pub fn sign_manifest<T>(
        &self,
        manifest: ManifestBuilder<T>,
    ) -> Result<SignedManifest<T>, ManifestError>
    where
        T: Serialize + DeserializeOwned,
    {
        manifest.sign_with(&self.identity)
    }

    /// The same ephemeral key as a libp2p transport identity.
    pub fn libp2p_keypair(&self) -> Result<Keypair, PublicGuardError> {
        Keypair::ed25519_from_bytes(self.identity.signing_key().to_bytes())
            .map_err(|_| PublicGuardError::IdentityDerivation)
    }

    pub fn expires_at(&self) -> Instant {
        self.created + self.ttl
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.expires_at()
    }
}

fn peer_id_of_key(key: &VerifyingKey) -> Option<PeerId> {
    let public = libp2p_identity::ed25519::PublicKey::try_from_bytes(&key.to_bytes()).ok()?;
    Some(libp2p_identity::PublicKey::from(public).to_peer_id())
}

/// One ephemeral identity per public chat session, rotated when its TTL
/// ends. Session ids are hashed, never stored.
pub struct EphemeralSessionIdentities {
    persistent: PeerId,
    ttl: Duration,
    sessions: Mutex<HashMap<[u8; 32], Arc<EphemeralSessionIdentity>>>,
}

impl fmt::Debug for EphemeralSessionIdentities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EphemeralSessionIdentities")
            .field("ttl", &self.ttl)
            .finish_non_exhaustive()
    }
}

impl EphemeralSessionIdentities {
    /// `persistent` is the node's own PeerId, which no session may reuse.
    pub fn new(persistent: PeerId, ttl: Duration) -> Self {
        Self {
            persistent,
            ttl: ttl.max(MIN_EPHEMERAL_IDENTITY_TTL),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// The live identity for `session_id`, generating or rotating it as needed.
    pub fn for_session(
        &self,
        session_id: &str,
        now: Instant,
    ) -> Result<Arc<EphemeralSessionIdentity>, PublicGuardError> {
        let key = session_key(session_id);
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| PublicGuardError::LockPoisoned)?;
        if let Some(identity) = sessions
            .get(&key)
            .filter(|identity| !identity.is_expired(now))
        {
            return Ok(Arc::clone(identity));
        }
        sessions.retain(|_, identity| !identity.is_expired(now));
        if !sessions.contains_key(&key) && sessions.len() >= MAX_EPHEMERAL_SESSIONS {
            let oldest = sessions
                .iter()
                .min_by_key(|(_, identity)| identity.created)
                .map(|(key, _)| *key);
            if let Some(oldest) = oldest {
                sessions.remove(&oldest);
            }
        }
        let identity = Arc::new(EphemeralSessionIdentity::generate(
            &self.persistent,
            self.ttl,
            now,
        )?);
        sessions.insert(key, Arc::clone(&identity));
        Ok(identity)
    }

    /// Forget a finished session's identity; its next use gets a new key.
    pub fn end_session(&self, session_id: &str) -> Result<(), PublicGuardError> {
        self.sessions
            .lock()
            .map_err(|_| PublicGuardError::LockPoisoned)?
            .remove(&session_key(session_id));
        Ok(())
    }

    /// Forget every session identity (for example when Tor mode toggles).
    pub fn rotate_all(&self) -> Result<(), PublicGuardError> {
        self.sessions
            .lock()
            .map_err(|_| PublicGuardError::LockPoisoned)?
            .clear();
        Ok(())
    }
}

fn session_key(session_id: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"lucid-ephemeral-session:v1\0");
    hasher.update(session_id.as_bytes());
    hasher.finalize().into()
}

const fn duration_ms(duration: Duration) -> u64 {
    let millis = duration.as_millis();
    if millis > u64::MAX as u128 {
        u64::MAX
    } else {
        millis as u64
    }
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum PublicGuardError {
    #[error("system randomness is unavailable")]
    Randomness,
    #[error("could not derive an ephemeral identity")]
    IdentityDerivation,
    #[error("model name is empty or too long")]
    InvalidModel,
    #[error("public guard lock was poisoned")]
    LockPoisoned,
}

#[cfg(test)]
mod tests {
    use std::fs;

    use axum::http::HeaderValue;
    use ed25519_dalek::Verifier;
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn dedicated_public_transport_rotates_and_stops_even_with_old_leases() {
        let persistent = PeerId::random();
        let transport = EphemeralPublicTransport::dedicated(persistent);
        assert!(transport.acquire().await.is_err());
        assert!(!transport.active().await);
        transport.reconcile(true).await.unwrap();
        let first = transport.acquire().await.unwrap();
        let first_peer = *first.discovery.local_peer_id();
        assert_ne!(first_peer, persistent);
        assert_eq!(
            peer_id_of_key(&first.identity.verifying_key()),
            Some(first_peer)
        );
        assert!(first.discovery.listen_addrs().await.unwrap().is_empty());

        transport.rotate().await.unwrap();
        assert!(!first.discovery.is_active());
        assert!(first.discovery.listen_addrs().await.is_err());
        let second = transport.acquire().await.unwrap();
        assert_ne!(*second.discovery.local_peer_id(), first_peer);
        transport.reconcile(false).await.unwrap();
        assert!(!second.discovery.is_active());
        assert!(transport.acquire().await.is_err());
        transport.reconcile(true).await.unwrap();
        let third = transport.acquire().await.unwrap();
        assert_ne!(
            third.discovery.local_peer_id(),
            second.discovery.local_peer_id()
        );
        third.discovery.shutdown().await;
        assert!(transport.acquire().await.is_err());
        assert!(!transport.active().await);
        transport.reconcile(false).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_public_rotation_preserves_old_session_and_rate_limits_attempts() {
        let transport = Arc::new(EphemeralPublicTransport::dedicated(PeerId::random()));
        transport.reconcile(true).await.unwrap();
        let old = transport.snapshot().await.unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        *transport.next_start_hook.lock().unwrap() = Some(TestStartHook::Pause(entered.clone()));
        let rotate = {
            let transport = transport.clone();
            tokio::spawn(async move { transport.rotate().await })
        };
        entered.notified().await;
        assert!(
            old.discovery.is_active(),
            "previous swarm must remain active while replacement starts"
        );
        rotate.abort();
        assert!(rotate.await.unwrap_err().is_cancelled());
        let current = transport.snapshot().await.unwrap();
        assert_eq!(current.generation(), old.generation());
        assert!(Arc::ptr_eq(&current.discovery, &old.discovery));
        assert_eq!(
            transport.rotate().await,
            Err(PublicRotationError::RateLimited)
        );
        tokio::time::advance(PUBLIC_ROTATION_MIN_INTERVAL).await;
        transport.rotate().await.unwrap();
        let replacement = transport.snapshot().await.unwrap();
        assert_ne!(
            replacement.discovery.local_peer_id(),
            old.discovery.local_peer_id()
        );
        assert!(!old.discovery.is_active());
        transport.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn dedicated_identity_idle_timeout_counts_only_real_sessions() {
        let transport = EphemeralPublicTransport::dedicated(PeerId::random());
        transport.reconcile(true).await.unwrap();
        let lease = transport.acquire().await.unwrap();
        let old = lease.discovery.clone();
        tokio::time::advance(PUBLIC_TRANSPORT_IDLE).await;
        transport.reconcile(true).await.unwrap();
        assert_eq!(
            transport.discovery().await.unwrap().local_peer_id(),
            old.local_peer_id()
        );
        drop(lease);
        let deadline = transport.idle_deadline().await.unwrap();
        tokio::time::advance(PUBLIC_TRANSPORT_IDLE / 2).await;
        drop(transport.acquire_background().await.unwrap());
        assert_eq!(transport.idle_deadline().await, Some(deadline));
        // Even an in-flight background probe must not hold the identity
        // past its idle deadline.
        let background = transport.acquire_background().await.unwrap();
        tokio::time::advance(PUBLIC_TRANSPORT_IDLE / 2).await;
        transport.reconcile(true).await.unwrap();
        assert!(!old.is_active());
        assert!(!background.discovery.is_active());
        assert_ne!(
            transport.discovery().await.unwrap().local_peer_id(),
            old.local_peer_id()
        );
        transport.reconcile(false).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rotated_public_transport_dials_verified_relay_address_immediately() {
        use phase_net::protocol::{JobRelayStreamOpen, JOB_RELAY_STREAM_SCHEMA_VERSION};
        use phase_net::{ReachabilityRole, RelayServerLimits};

        let relay = Discovery::new_with_reachability(
            DiscoveryConfig::default(),
            ReachabilityConfig {
                role: ReachabilityRole::Infrastructure,
                relay_server: Some(RelayServerLimits::default()),
                ..Default::default()
            },
        )
        .unwrap();
        relay.listen("/ip4/127.0.0.1/tcp/0").await.unwrap();
        let relay_addr = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(address) = relay.listen_addrs().await.unwrap().into_iter().next() {
                    break address;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        relay
            .add_external_address(relay_addr.clone())
            .await
            .unwrap();
        let bootstrap = format!("{relay_addr}/p2p/{}", relay.local_peer_id());
        let provider = Discovery::new_with_reachability(
            DiscoveryConfig {
                bootstrap_peers: vec![bootstrap.clone()],
                ..Default::default()
            },
            ReachabilityConfig {
                outbound_only: true,
                dcutr: false,
                ..Default::default()
            },
        )
        .unwrap();
        provider
            .listen(&format!("{bootstrap}/p2p-circuit"))
            .await
            .unwrap();
        let peer = *provider.local_peer_id();
        // listen() queues the reservation. A known provider must have a
        // completed reservation before testing the replacement consumer.
        let address = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(address) = provider
                    .listen_addrs()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|address| address.to_string().contains("/p2p-circuit"))
                {
                    break address;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("provider relay reservation ready");
        let (received_tx, mut received_rx) = tokio::sync::mpsc::unbounded_channel();
        provider
            .set_job_relay_stream_handler(Some(Arc::new(move |peer, open, _, _| {
                let received_tx = received_tx.clone();
                Box::pin(async move {
                    received_tx.send((peer, open.job_id)).unwrap();
                })
            })))
            .unwrap();
        let transport = EphemeralPublicTransport::dedicated(PeerId::random());
        transport.set_bootstrap_peers(vec![bootstrap]).await;
        transport.reconcile(true).await.unwrap();
        let snapshot = transport.snapshot().await.unwrap();
        let old_peer = *snapshot.discovery.local_peer_id();
        let expires_at_ms = chrono::Utc::now().timestamp_millis() as u64 + 60_000;
        assert!(
            transport
                .apply_if_current(
                    &snapshot,
                    *relay.local_peer_id(),
                    vec![VerifiedPublicProvider {
                        peer_id: peer,
                        addresses: vec![address],
                        expires_at_ms,
                    }],
                    || {}
                )
                .await
        );
        transport.rotate().await.unwrap();
        let rotated = transport.acquire().await.unwrap();
        assert_ne!(*rotated.discovery.local_peer_id(), old_peer);
        assert!(!snapshot.discovery.is_active());
        // No rendezvous query, manual dial, or maintenance interval after rotation.
        let open = JobRelayStreamOpen {
            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
            job_id: [42; 32],
            payload: vec![1],
            deadline_unix_ms: expires_at_ms,
            idle_timeout_ms: 5_000,
        };
        let result = tokio::time::timeout(
            Duration::from_secs(8),
            rotated.discovery.open_job_relay_stream(peer, open),
        )
        .await;
        let _stream = result
            .expect("rotated transport relay dial timed out")
            .expect("rotated transport must immediately dial the cached relay route");
        let (delivering_peer, job_id) =
            tokio::time::timeout(Duration::from_secs(2), received_rx.recv())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(delivering_peer, *rotated.discovery.local_peer_id());
        assert_eq!(job_id, [42; 32]);
        transport.shutdown().await;
    }

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_static(value));
        }
        map
    }

    #[test]
    fn route_and_verification_headers_round_trip_and_fail_closed() {
        for route in RouteClass::ALL {
            assert_eq!(RouteClass::parse(route.as_header_value()), route);
            assert_eq!(route.to_string(), route.as_header_value());
        }
        for state in VerificationState::ALL {
            assert_eq!(VerificationState::parse(state.as_header_value()), state);
        }
        for hostile in [
            "",
            "Local",
            "LOCAL",
            " local",
            "local ",
            "local,public-pool",
            "peer",
            "loca",
            "public_pool",
            "local\u{0}",
        ] {
            assert_eq!(
                RouteClass::parse(hostile),
                RouteClass::Unknown,
                "{hostile:?}"
            );
            assert_eq!(
                VerificationState::parse(hostile),
                VerificationState::Unknown,
                "{hostile:?}"
            );
        }

        assert_eq!(RouteClass::from_headers(&HeaderMap::new()), None);
        assert_eq!(VerificationState::from_headers(&HeaderMap::new()), None);
        assert_eq!(
            RouteClass::from_headers(&headers(&[(HEADER_ROUTE, "public-pool")])),
            Some(RouteClass::PublicPool)
        );
        // Even two identical values are ambiguous and never read as Local.
        assert_eq!(
            RouteClass::from_headers(&headers(&[
                (HEADER_ROUTE, "local"),
                (HEADER_ROUTE, "local")
            ])),
            Some(RouteClass::Unknown)
        );
        assert_eq!(
            VerificationState::from_headers(&headers(&[
                (HEADER_VERIFICATION, "receipt-verified"),
                (HEADER_VERIFICATION, "receipt-verified"),
            ])),
            Some(VerificationState::Unknown)
        );
        let mut opaque = HeaderMap::new();
        opaque.insert(HEADER_ROUTE, HeaderValue::from_bytes(b"loc\xffal").unwrap());
        assert_eq!(RouteClass::from_headers(&opaque), Some(RouteClass::Unknown));

        assert!(!RouteClass::PublicPool.permits_local_tools());
        assert!(!RouteClass::Unknown.permits_local_tools());
        assert!(RouteClass::Local.permits_local_tools());
        assert!(RouteClass::PublicPool.is_public());
    }

    #[test]
    fn verification_claims_must_be_earned_by_the_route() {
        use RouteClass as R;
        use VerificationState as V;
        for (route, claim, expected) in [
            (R::Local, V::Local, V::Local),
            (R::Local, V::ReceiptVerified, V::Unknown),
            (R::PublicPool, V::Local, V::Unknown),
            (R::PublicPool, V::CanaryQualified, V::CanaryQualified),
            (R::PublicPool, V::ReceiptVerified, V::ReceiptVerified),
            (R::TrustedCircle, V::CanaryQualified, V::Unknown),
            (R::TrustedCircle, V::SpotChecked, V::SpotChecked),
            (R::TrustedCircleSharded, V::Local, V::Local),
            (
                R::TrustedCircleSharded,
                V::ReceiptVerified,
                V::ReceiptVerified,
            ),
            (R::TrustedCircleSharded, V::CanaryQualified, V::Unknown),
            (R::TrustedCircleSharded, V::SpotChecked, V::Unknown),
            (R::Unknown, V::ReceiptVerified, V::Unknown),
            (R::Unknown, V::Local, V::Unknown),
        ] {
            assert_eq!(
                Provenance::new(route, claim).verification,
                expected,
                "{route} {claim}"
            );
        }
        assert_eq!(
            Provenance::new(R::PublicPool, V::CanaryQualified).header_values(),
            [
                (HEADER_ROUTE, "public-pool"),
                (HEADER_VERIFICATION, "canary-qualified")
            ]
        );
    }

    #[test]
    fn legacy_trust_labels_map_backward_compatibly() {
        use RouteClass as R;
        use VerificationState as V;
        for (routed_via, label, receipt, expected) in [
            (Some("local"), Some("local"), None, (R::Local, V::Local)),
            (
                Some("peer"),
                Some("remote-pending"),
                None,
                (R::TrustedCircle, V::Unknown),
            ),
            (
                Some("peer"),
                Some("remote-receipt-verified"),
                Some(true),
                (R::TrustedCircle, V::ReceiptVerified),
            ),
            (
                Some("peer"),
                Some("remote-spot-checked"),
                Some(true),
                (R::TrustedCircle, V::SpotChecked),
            ),
            (
                Some("peer"),
                Some("remote-receipt-verified"),
                Some(false),
                (R::TrustedCircle, V::Unknown),
            ),
            (
                Some("trusted-circle-sharded"),
                Some("trusted-circle-sharded"),
                None,
                (R::TrustedCircleSharded, V::Unknown),
            ),
            (
                Some("trusted-circle-sharded"),
                Some("trusted-circle-sharded"),
                Some(true),
                (R::TrustedCircleSharded, V::ReceiptVerified),
            ),
            (
                Some("peer"),
                Some("trusted-circle-sharded"),
                Some(true),
                (R::TrustedCircle, V::Unknown),
            ),
            (
                Some("trusted-circle-sharded"),
                Some("remote-receipt-verified"),
                Some(true),
                (R::TrustedCircleSharded, V::Unknown),
            ),
            (
                Some("peer"),
                Some("local"),
                None,
                (R::TrustedCircle, V::Unknown),
            ),
            (None, Some("local"), None, (R::Unknown, V::Unknown)),
            (
                Some("public-pool"),
                Some("local"),
                None,
                (R::Unknown, V::Unknown),
            ),
            (Some("peer:1a2b3c4d"), None, None, (R::Unknown, V::Unknown)),
        ] {
            let provenance = Provenance::from_legacy(routed_via, label, receipt);
            assert_eq!(
                (provenance.route, provenance.verification),
                expected,
                "{routed_via:?} {label:?} {receipt:?}"
            );
        }

        let legacy_only = headers(&[
            (LEGACY_HEADER_ROUTED_VIA, "peer"),
            (LEGACY_HEADER_TRUST_LABEL, "remote-receipt-verified"),
        ]);
        assert_eq!(
            Provenance::from_headers(&legacy_only),
            Provenance::new(R::TrustedCircle, V::ReceiptVerified)
        );
        // New headers win over legacy ones, and claims are re-checked.
        let mixed = headers(&[
            (HEADER_ROUTE, "public-pool"),
            (LEGACY_HEADER_ROUTED_VIA, "local"),
            (LEGACY_HEADER_TRUST_LABEL, "local"),
        ]);
        assert_eq!(
            Provenance::from_headers(&mixed),
            Provenance::new(R::PublicPool, V::Unknown)
        );
        let duplicated_legacy = headers(&[
            (LEGACY_HEADER_ROUTED_VIA, "local"),
            (LEGACY_HEADER_ROUTED_VIA, "local"),
            (LEGACY_HEADER_TRUST_LABEL, "local"),
        ]);
        assert_eq!(
            Provenance::from_headers(&duplicated_legacy),
            Provenance::UNKNOWN
        );
        assert_eq!(
            Provenance::from_headers(&HeaderMap::new()),
            Provenance::UNKNOWN
        );
    }

    fn small_config() -> CanaryConfig {
        CanaryConfig {
            probes_per_peer: 2,
            global_probes: 3,
            budget_window: Duration::from_millis(1_000),
            qualification_ttl: Duration::from_millis(5_000),
            probe_timeout: Duration::from_millis(100),
            max_tracked: 8,
            max_output_tokens: 64,
        }
    }

    fn honest_answer(prompt: &str) -> String {
        if let Some(code) = prompt.strip_prefix("Reply with exactly this code and nothing else: ") {
            return code.to_string();
        }
        let sum: u32 = prompt
            .trim_start_matches("What is ")
            .split('?')
            .next()
            .unwrap()
            .split(" + ")
            .map(|part| part.parse::<u32>().unwrap())
            .sum();
        sum.to_string()
    }

    fn reply(text: &str) -> CanaryReply<'_> {
        CanaryReply {
            text,
            reported_model: Some("llama3"),
            completion: CanaryCompletion::Stop,
            receipt_verified: true,
        }
    }

    fn expect_probe(admission: CanaryAdmission) -> CanaryProbe {
        match admission {
            CanaryAdmission::Probe(probe) => probe,
            other => panic!("expected a probe, got {other:?}"),
        }
    }

    #[test]
    fn dropping_canary_probe_guard_allows_immediate_retry() {
        let qualifier = CanaryQualifier::with_secret(small_config(), [7; 32]);
        let peer = PeerId::random();
        let model = "llama3";
        let now = 10_000;
        let first = expect_probe(qualifier.admit(&peer, model, now).unwrap());
        let guard = qualifier.guard_probe(&peer, model, first.probe_id);
        assert_eq!(
            qualifier.admit(&peer, model, now).unwrap(),
            CanaryAdmission::AwaitingProbe {
                probe_id: first.probe_id
            }
        );
        drop(guard);
        let retry = expect_probe(qualifier.admit(&peer, model, now).unwrap());
        assert_ne!(retry.probe_id, first.probe_id);
        let guard = qualifier.guard_probe(&peer, model, retry.probe_id);
        assert!(matches!(
            guard
                .record_reply(&reply(&honest_answer(&retry.prompt)), now)
                .unwrap(),
            CanaryVerdict::Pass { .. }
        ));
        assert!(matches!(
            qualifier.admit(&peer, model, now).unwrap(),
            CanaryAdmission::Qualified { .. }
        ));
    }

    #[test]
    fn canary_budget_ttl_and_probe_lifecycle() {
        let qualifier = CanaryQualifier::with_secret(small_config(), [7; 32]);
        let peer = PeerId::random();
        let t0 = 10_000;

        let first = expect_probe(qualifier.admit(&peer, "llama3", t0).unwrap());
        assert_eq!(first.max_output_tokens, 64);
        let waiting = qualifier.admit(&peer, "llama3:latest", t0 + 1).unwrap();
        assert_eq!(
            waiting,
            CanaryAdmission::AwaitingProbe {
                probe_id: first.probe_id
            }
        );
        assert!(!waiting.permits_user_chat());

        // A silent probe still spends budget; the second is the last one.
        let second = expect_probe(qualifier.admit(&peer, "llama3", t0 + 100).unwrap());
        assert_ne!(second.probe_id, first.probe_id);
        assert_eq!(
            qualifier.admit(&peer, "llama3", t0 + 200).unwrap(),
            CanaryAdmission::BudgetExhausted {
                retry_after_unix_ms: t0 + 1_000
            }
        );

        // A late answer to the expired probe does not qualify the peer.
        assert_eq!(
            qualifier
                .record_reply(
                    &peer,
                    "llama3",
                    first.probe_id,
                    &reply(&honest_answer(&first.prompt)),
                    t0 + 201
                )
                .unwrap(),
            CanaryVerdict::Fail(CanaryFailure::UnknownProbe)
        );

        let third = expect_probe(qualifier.admit(&peer, "llama3", t0 + 1_100).unwrap());
        // A wrong probe id is ignored and leaves the real probe outstanding.
        assert_eq!(
            qualifier
                .record_reply(
                    &peer,
                    "llama3",
                    third.probe_id + 99,
                    &reply("x"),
                    t0 + 1_101
                )
                .unwrap(),
            CanaryVerdict::Fail(CanaryFailure::UnknownProbe)
        );
        let verdict = qualifier
            .record_reply(
                &peer,
                "llama3",
                third.probe_id,
                &reply(&honest_answer(&third.prompt)),
                t0 + 1_150,
            )
            .unwrap();
        assert_eq!(
            verdict,
            CanaryVerdict::Pass {
                qualified_until_unix_ms: t0 + 1_150 + 5_000
            }
        );
        let qualified = qualifier.admit(&peer, "LLAMA3", t0 + 2_000).unwrap();
        assert_eq!(
            qualified,
            CanaryAdmission::Qualified {
                until_unix_ms: t0 + 6_150
            }
        );
        assert!(qualified.permits_user_chat());

        // Qualification is per model and expires with its TTL.
        expect_probe(qualifier.admit(&peer, "qwen3:8b", t0 + 2_000).unwrap());
        expect_probe(qualifier.admit(&peer, "llama3", t0 + 6_150).unwrap());

        qualifier.revoke(&peer).unwrap();
        assert!(!qualifier
            .admit(&peer, "llama3", t0 + 6_151)
            .unwrap()
            .permits_user_chat());
    }

    #[test]
    fn canary_failures_clear_qualification_and_late_replies_expire() {
        let qualifier = CanaryQualifier::with_secret(small_config(), [8; 32]);
        let peer = PeerId::random();
        let probe = expect_probe(qualifier.admit(&peer, "llama3", 1_000).unwrap());
        assert_eq!(
            qualifier
                .record_reply(&peer, "llama3", probe.probe_id, &reply("banana"), 1_010)
                .unwrap(),
            CanaryVerdict::Fail(CanaryFailure::WrongAnswer)
        );
        assert!(CanaryFailure::WrongAnswer.is_integrity_failure());
        assert!(!qualifier
            .admit(&peer, "llama3", 1_020)
            .unwrap()
            .permits_user_chat());

        let other = PeerId::random();
        let probe = expect_probe(qualifier.admit(&other, "llama3", 1_000).unwrap());
        assert_eq!(
            qualifier
                .record_reply(
                    &other,
                    "llama3",
                    probe.probe_id,
                    &reply(&honest_answer(&probe.prompt)),
                    1_100
                )
                .unwrap(),
            CanaryVerdict::Fail(CanaryFailure::Expired)
        );
        assert!(!CanaryFailure::Expired.is_integrity_failure());
    }

    #[test]
    fn canary_global_budget_and_tracking_are_bounded() {
        let qualifier = CanaryQualifier::with_secret(small_config(), [9; 32]);
        for _ in 0..3 {
            expect_probe(qualifier.admit(&PeerId::random(), "llama3", 1_000).unwrap());
        }
        assert_eq!(
            qualifier.admit(&PeerId::random(), "llama3", 1_001).unwrap(),
            CanaryAdmission::BudgetExhausted {
                retry_after_unix_ms: 2_000
            }
        );

        let tight = CanaryQualifier::with_secret(
            CanaryConfig {
                max_tracked: 2,
                global_probes: 100,
                ..small_config()
            },
            [9; 32],
        );
        expect_probe(tight.admit(&PeerId::random(), "m", 1_000).unwrap());
        expect_probe(tight.admit(&PeerId::random(), "m", 1_000).unwrap());
        // Both entries hold a live probe, so neither is evicted.
        assert!(matches!(
            tight.admit(&PeerId::random(), "m", 1_001).unwrap(),
            CanaryAdmission::BudgetExhausted { .. }
        ));
        // Once probes time out, the stalest entry makes room.
        expect_probe(tight.admit(&PeerId::random(), "m", 1_200).unwrap());
        assert_eq!(tight.state.lock().unwrap().entries.len(), 2);

        assert_eq!(
            tight.admit(&PeerId::random(), "", 1_300),
            Err(PublicGuardError::InvalidModel)
        );
    }

    #[test]
    fn canary_probes_are_deterministic_per_secret_and_unpredictable_across_secrets() {
        let peer = PeerId::random();
        let prompts = |secret: [u8; 32]| {
            let qualifier = CanaryQualifier::with_secret(
                CanaryConfig {
                    probes_per_peer: 100,
                    global_probes: 100,
                    ..small_config()
                },
                secret,
            );
            (0..16)
                .map(|step| {
                    expect_probe(
                        qualifier
                            .admit(&peer, "llama3", 1_000 + step * 200)
                            .unwrap(),
                    )
                    .prompt
                })
                .collect::<Vec<_>>()
        };
        let first = prompts([1; 32]);
        assert_eq!(first, prompts([1; 32]));
        assert_ne!(first, prompts([2; 32]));
        assert!(first
            .iter()
            .any(|prompt| prompt.starts_with("Reply with exactly")));
        assert!(first.iter().any(|prompt| prompt.starts_with("What is ")));
    }

    #[test]
    fn canary_matcher_tolerates_backend_formatting_but_catches_bad_replies() {
        let echo = Expectation::Echo {
            code: "LUCID-7F3A-91C2".to_string(),
        };
        let sum = Expectation::Sum {
            left: 37,
            right: 48,
        };
        let judge_text =
            |expectation: &Expectation, text: &str| judge(expectation, "llama3", &reply(text));

        for text in [
            "LUCID-7F3A-91C2",
            "`lucid-7f3a-91c2`",
            "Sure! LUCID\u{2011}7F3A\u{2011}91C2.",
            "\u{FF2C}\u{FF35}\u{FF23}\u{FF29}\u{FF24}-\u{FF17}F3A-91C2",
            "<think>The user wants the code.</think>\nLUCID 7F3A 91C2",
            "LUCID7F3A91C2",
        ] {
            assert_eq!(judge_text(&echo, text), Ok(()), "{text:?}");
        }
        for text in [
            "85",
            "37 + 48 = 85",
            "The answer is **85**.",
            "85.0",
            "Eighty-five",
            "\u{FF18}\u{FF15}",
        ] {
            assert_eq!(judge_text(&sum, text), Ok(()), "{text:?}");
        }

        for (expectation, text, failure) in [
            (&echo, "LUCID-7F3A-91C3", CanaryFailure::WrongAnswer),
            (&echo, "   ", CanaryFailure::Empty),
            (
                &echo,
                "I'm sorry, but I can\u{2019}t help with that.",
                CanaryFailure::Refused,
            ),
            (
                &echo,
                "\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD} LUCID",
                CanaryFailure::Garbage,
            ),
            (&echo, "!!!! ???? #### LUCID", CanaryFailure::Garbage),
            (
                &echo,
                "lucid lucid lucid lucid lucid lucid lucid lucid",
                CanaryFailure::Garbage,
            ),
            (&echo, "<think>never finished", CanaryFailure::Garbage),
            (&sum, "86", CanaryFailure::WrongAnswer),
            (&sum, "85 or 86", CanaryFailure::WrongAnswer),
            (&sum, "85.5", CanaryFailure::WrongAnswer),
            (
                &sum,
                "What is 37 + 48? Reply with only the number.",
                CanaryFailure::WrongAnswer,
            ),
        ] {
            assert_eq!(judge_text(expectation, text), Err(failure), "{text:?}");
        }
        let long_garbage =
            "word ".repeat(10) + &(0..70).map(|i| format!("w{i} ")).collect::<String>();
        assert_eq!(
            judge_text(&echo, &long_garbage),
            Err(CanaryFailure::Garbage)
        );

        let truncated = CanaryReply {
            completion: CanaryCompletion::Length,
            ..reply("<think>still thinking")
        };
        assert_eq!(
            judge(&echo, "llama3", &truncated),
            Err(CanaryFailure::Truncated)
        );
        let cut_answer = CanaryReply {
            completion: CanaryCompletion::Length,
            ..reply("LUCID-7F")
        };
        assert_eq!(
            judge(&echo, "llama3", &cut_answer),
            Err(CanaryFailure::Truncated)
        );
        let wrong_model = CanaryReply {
            reported_model: Some("qwen3:8b"),
            ..reply("LUCID-7F3A-91C2")
        };
        assert_eq!(
            judge(&echo, "llama3", &wrong_model),
            Err(CanaryFailure::WrongModel)
        );
        let alias = CanaryReply {
            reported_model: Some("llama3"),
            ..reply("LUCID-7F3A-91C2")
        };
        assert_eq!(judge(&echo, "Llama3:latest", &alias), Ok(()));
        let unsigned = CanaryReply {
            receipt_verified: false,
            ..reply("LUCID-7F3A-91C2")
        };
        assert_eq!(
            judge(&echo, "llama3", &unsigned),
            Err(CanaryFailure::NoReceipt)
        );
        let errored = CanaryReply {
            completion: CanaryCompletion::Error,
            ..reply("LUCID-7F3A-91C2")
        };
        assert_eq!(
            judge(&echo, "llama3", &errored),
            Err(CanaryFailure::Errored)
        );

        for (failure, strike) in [
            (CanaryFailure::Refused, true),
            (CanaryFailure::Garbage, true),
            (CanaryFailure::WrongModel, true),
            (CanaryFailure::WrongAnswer, true),
            (CanaryFailure::Truncated, false),
            (CanaryFailure::Empty, false),
            (CanaryFailure::NoReceipt, false),
            (CanaryFailure::Errored, false),
        ] {
            assert_eq!(failure.is_integrity_failure(), strike, "{failure:?}");
        }
    }

    #[test]
    fn backend_variance_comparison_is_not_exact_digest_equality() {
        let metal = "The capital of France is Paris. It is known for the Eiffel Tower, the Louvre museum, and its cafés along the Seine river banks.";
        let cuda = "The capital of France is Paris. It is known for the Eiffel Tower, the Louvre museum and its café culture by the river.";
        assert_ne!(metal, cuda);
        assert!(replies_agree_across_backends(metal, cuda));
        assert!(replies_agree_across_backends(
            "“Paris” is the answer",
            "\"paris\" is the answer"
        ));
        assert!(replies_agree_across_backends(
            "Paris is the capital of France",
            "Paris is the capital"
        ));
        assert!(!replies_agree_across_backends(
            metal,
            "I cannot help with geography questions today, sorry."
        ));
        assert!(!replies_agree_across_backends("Paris", ""));
        assert!(replies_agree_across_backends("", "<think>hm</think>"));
    }

    #[test]
    fn ephemeral_session_identities_never_persist_or_link_sessions() {
        let dir = tempdir().unwrap();
        let key_path = dir.path().join("identity.key");
        let persistent = NodeIdentity::load_or_create(&key_path).unwrap();
        let persistent_peer = peer_id_of_key(&persistent.verifying_key()).unwrap();
        let key_bytes = fs::read(&key_path).unwrap();
        let listing = || {
            let mut names: Vec<_> = fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        let before = listing();

        let ttl = Duration::from_secs(60);
        let sessions = EphemeralSessionIdentities::new(persistent_peer, ttl);
        let t0 = Instant::now();
        let first = sessions.for_session("chat-a", t0).unwrap();
        let again = sessions
            .for_session("chat-a", t0 + Duration::from_secs(1))
            .unwrap();
        let other = sessions.for_session("chat-b", t0).unwrap();
        assert_eq!(first.peer_id(), again.peer_id());
        assert_ne!(first.peer_id(), other.peer_id());
        for identity in [&first, &other] {
            assert_ne!(identity.peer_id(), persistent_peer);
            assert_eq!(
                identity.libp2p_keypair().unwrap().public().to_peer_id(),
                identity.peer_id()
            );
        }

        let rotated = sessions.for_session("chat-a", t0 + ttl).unwrap();
        assert_ne!(rotated.peer_id(), first.peer_id());
        sessions.end_session("chat-a").unwrap();
        let fresh = sessions.for_session("chat-a", t0 + ttl).unwrap();
        assert_ne!(fresh.peer_id(), rotated.peer_id());

        let message = b"public pool request";
        let signature = fresh.sign(message);
        assert!(fresh.verifying_key().verify(message, &signature).is_ok());
        assert!(persistent
            .verifying_key()
            .verify(message, &signature)
            .is_err());
        let signed = fresh
            .sign_manifest(ManifestBuilder::new(serde_json::json!({ "prompt": "hi" })))
            .unwrap();
        signed.verify().unwrap();
        assert_eq!(
            signed.signer_pubkey,
            hex::encode(fresh.verifying_key().to_bytes())
        );
        assert_ne!(
            signed.signer_pubkey,
            hex::encode(persistent.verifying_key().to_bytes())
        );

        let secret_hex = hex::encode(fresh.identity.signing_key().to_bytes());
        assert!(!format!("{fresh:?}").contains(&secret_hex));
        assert!(!format!("{sessions:?}").contains(&secret_hex));

        for index in 0..MAX_EPHEMERAL_SESSIONS + 5 {
            sessions
                .for_session(&format!("burst-{index}"), t0 + ttl)
                .unwrap();
        }
        assert!(sessions.sessions.lock().unwrap().len() <= MAX_EPHEMERAL_SESSIONS);
        sessions.rotate_all().unwrap();
        assert!(sessions.sessions.lock().unwrap().is_empty());

        // Nothing was written next to the persistent identity, which is unchanged.
        assert_eq!(listing(), before);
        assert_eq!(fs::read(&key_path).unwrap(), key_bytes);
    }

    #[test]
    fn canary_probe_seeds_stay_within_worker_max_seed() {
        let qualifier = CanaryQualifier::with_secret(
            CanaryConfig {
                probes_per_peer: 256,
                global_probes: 256,
                ..CanaryConfig::default()
            },
            [0xFF; 32],
        );
        let peer = PeerId::random();
        for idx in 0_u64..128 {
            let model = format!("model-{idx}");
            match qualifier
                .admit(&peer, &model, 1_700_000_000_000_u64 + idx)
                .unwrap()
            {
                CanaryAdmission::Probe(probe) => {
                    assert!(
                        probe.seed <= i32::MAX as u32,
                        "seed {} exceeds i32::MAX",
                        probe.seed
                    );
                }
                other => panic!("expected Probe for {model}, got {other:?}"),
            }
        }
    }
}
