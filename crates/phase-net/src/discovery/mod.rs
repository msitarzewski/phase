// SPDX-License-Identifier: Apache-2.0

//! Peer discovery and capability gossip over libp2p.
//!
//! `Discovery` owns the libp2p swarm — Kademlia DHT, mDNS, and a
//! JSON-encoded `request_response` protocol for the JobOffer / JobResponse
//! exchange. It runs its event loop on an internal Tokio task and exposes a
//! command-channel API to the rest of the daemon.
//!
//! Why a background task? Prior to phase-core M2 the swarm was driven by
//! whoever called `Discovery::run().await` — fine when that caller was
//! `plasmd`'s main loop, but it made it impossible to expose a synchronous
//! `send_job_offer()` API because the request and the response are emitted
//! by the *same* swarm. A driver task lets the public API send a command and
//! receive the response without the caller having to interleave it with
//! swarm polling.

pub mod tor_socks5;
pub use tor_socks5::{
    is_allowed_tor_multiaddr, parse_tor_dial_target, Socks5Target, Socks5TorTransport,
    TorAddressError, TorSocks5Config,
};

use anyhow::{anyhow, Context, Result};
use ed25519_dalek::SigningKey;
use futures::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, StreamExt};
use libp2p::{
    allow_block_list, autonat, connection_limits,
    core::transport::ListenerId,
    dcutr, identify,
    identity::Keypair,
    kad::{
        store::{MemoryStore, RecordStore},
        Behaviour as KademliaBehaviour, BucketInserts, Caching, Event as KademliaEvent,
        GetProvidersOk, GetRecordOk, InboundRequest, Mode as KademliaMode, QueryId, QueryResult,
        StoreInserts,
    },
    mdns,
    multiaddr::Protocol,
    ping, relay, rendezvous,
    request_response::{self, cbor, json, OutboundRequestId, ProtocolSupport, ResponseChannel},
    swarm::{
        behaviour::toggle::Toggle,
        dial_opts::{DialOpts, PeerCondition},
        ConnectionId, NetworkBehaviour, SwarmEvent,
    },
    Multiaddr, PeerId, StreamProtocol, Swarm, SwarmBuilder,
};
use phase_identity::NodeIdentity;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    pin::Pin,
    sync::{Arc, Mutex as StdMutex, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};

use crate::peer::PeerCapabilities;
use crate::protocol::{
    BlobStreamFrame, BlobStreamFrameKind, BlobStreamRequest, BlobStreamValidator,
    CapacityOfferRequestFrame, CapacityOfferResponseFrame, CapacityOfferResponseKind, JobOffer,
    JobRelayRequest, JobRelayResponse, JobRelayStreamControl, JobRelayStreamControlKind,
    JobRelayStreamFrame, JobRelayStreamFrameKind, JobRelayStreamOpen, JobRelayStreamValidator,
    JobResponse, RejectionReason, ShardHydrateRequestFrame, ShardHydrateResponseFrame,
    ShardHydrateResponseKind, ShardRpcDecision, ShardRpcDecisionKind, ShardRpcOpen,
    ShardStageRequest, ShardStageResponse, ShardStageResponseKind, BLOB_STREAM_MAX_CHUNK_BYTES,
    BLOB_STREAM_MAX_METADATA_BYTES, BLOB_STREAM_PROTOCOL, CAPACITY_OFFER_MAX_FRAME_BYTES,
    CAPACITY_OFFER_MAX_PAYLOAD_BYTES, CAPACITY_OFFER_MAX_REQUEST_BYTES, CAPACITY_OFFER_PROTOCOL,
    JOB_RELAY_STREAM_DEFAULT_IDLE_TIMEOUT_MS, JOB_RELAY_STREAM_MAX_EVENT_BYTES,
    JOB_RELAY_STREAM_MAX_OPEN_BYTES, JOB_RELAY_STREAM_PROTOCOL, JOB_RELAY_STREAM_SCHEMA_VERSION,
    PAIR_PROTOCOL, PAIR_STREAM_TIMEOUT_SECS, SHARD_HYDRATE_MAX_PAYLOAD_BYTES,
    SHARD_HYDRATE_MAX_REQUEST_FRAME_BYTES, SHARD_HYDRATE_MAX_RESPONSE_FRAME_BYTES,
    SHARD_HYDRATE_PROTOCOL, SHARD_RPC_DEDUP_PROTOCOL, SHARD_RPC_LEASED_PROTOCOL,
    SHARD_RPC_MAX_REASON_BYTES, SHARD_RPC_PROTOCOL, SHARD_STAGE_MAX_PAYLOAD_BYTES,
    SHARD_STAGE_MAX_PLAN_BYTES, SHARD_STAGE_MAX_RECEIPT_BYTES, SHARD_STAGE_PROTOCOL,
    SHARD_STAGE_SCHEMA_VERSION,
};

/// Concurrent inbound pairing streams across all peers and per peer on this swarm.
const MAX_INBOUND_PAIR_STREAMS: usize = 8;
const MAX_INBOUND_PAIR_PER_PEER: usize = 2;

/// Concurrent inbound shard-hydrate control exchanges, across all peers and per peer.
const MAX_INBOUND_SHARD_HYDRATE: usize = 16;
const MAX_INBOUND_SHARD_HYDRATE_PER_PEER: usize = 4;
const MAX_OUTBOUND_SHARD_HYDRATE: usize = 8;
const SHARD_HYDRATE_READ_TIMEOUT: Duration = Duration::from_secs(10);
const SHARD_HYDRATE_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const SHARD_HYDRATE_HANDLER_TIMEOUT: Duration = Duration::from_secs(15);
const SHARD_HYDRATE_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Concurrent inbound capacity-offer exchanges, across all peers and per peer.
const MAX_INBOUND_CAPACITY_OFFERS: usize = 16;
const MAX_INBOUND_CAPACITY_OFFERS_PER_PEER: usize = 4;
/// Concurrent outbound capacity-offer requests from this node.
pub const MAX_OUTBOUND_CAPACITY_OFFERS: usize = 4;
/// One served offer per peer per interval; faster requests are refused
/// without reaching the workload handler.
pub const CAPACITY_OFFER_MIN_INTERVAL: Duration = Duration::from_secs(5);
/// Refusal reason for a request inside [`CAPACITY_OFFER_MIN_INTERVAL`], so a
/// requester can tell "too soon" apart from the workload refusing.
pub const CAPACITY_OFFER_RATE_LIMITED_REASON: &str = "capacity offer requested too often";
/// Rate-limit entries kept before stale ones are pruned.
const MAX_CAPACITY_OFFER_RATE_ENTRIES: usize = 1024;
const CAPACITY_OFFER_READ_TIMEOUT: Duration = Duration::from_secs(2);
const CAPACITY_OFFER_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on the workload handler producing (and signing) one offer.
#[cfg(not(test))]
const CAPACITY_OFFER_HANDLER_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(test)]
const CAPACITY_OFFER_HANDLER_TIMEOUT: Duration = Duration::from_millis(500);
/// Whole-exchange bound on the requesting side.
const CAPACITY_OFFER_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Encoded request frame bound: the payload plus its small envelope.
const CAPACITY_OFFER_REQUEST_WIRE_MAX_BYTES: usize = CAPACITY_OFFER_MAX_REQUEST_BYTES + 32;

/// Wire protocol identifier for the JobOffer request/response exchange.
const JOB_OFFER_PROTOCOL: &str = "/phase/job-offer/1.0.0";

/// LUCID M5 peer-relay protocol identifier. Carries a CBOR-encoded
/// `JobRelayRequest` and gets back a `JobRelayResponse`. The inner payload
/// is bincode owned by lucidd; phase-net stays inference-agnostic.
const JOB_RELAY_PROTOCOL: &str = "/phase/job-relay/1.0.0";

const MAX_INBOUND_STREAM_TASKS: usize = 64;
const MAX_INBOUND_STREAMS_PER_PEER: usize = 4;
/// Shard-rpc tunnels are long-lived, so they get their own admission pools:
/// a quiet tunnel can neither starve request/response-shaped substreams nor
/// be starved by them. A session slot is taken only once the workload handler
/// has admitted the caller, so peers that never complete a handshake (or are
/// refused) cannot occupy one.
pub const MAX_INBOUND_SHARD_RPC_SESSIONS: usize = 32;
pub const MAX_INBOUND_SHARD_RPC_SESSIONS_PER_PEER: usize = 8;
/// Short-lived slots for streams still in the open/admission handshake. The
/// per-peer allowance matches the per-peer session cap so an admitted peer
/// opening several tunnels at once is never dropped mid-handshake; peers a
/// workload filter rejects never reach this pool.
pub const MAX_PENDING_SHARD_RPC_HANDSHAKES: usize = 32;
pub const MAX_PENDING_SHARD_RPC_HANDSHAKES_PER_PEER: usize =
    MAX_INBOUND_SHARD_RPC_SESSIONS_PER_PEER;
pub const MAX_OUTBOUND_SHARD_RPC_SESSIONS: usize = 128;
/// The requester writes its fixed-size open envelope immediately after
/// negotiation, so a stream that has not delivered it within this bound is
/// dropped and its handshake slot freed.
const SHARD_RPC_OPEN_READ_TIMEOUT: Duration = Duration::from_secs(2);
/// Bound on writing a decision frame; raw tunnel bytes never flow before the
/// admission decision is written.
const SHARD_RPC_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const SHARD_RPC_ADMISSION_TIMEOUT: Duration = Duration::from_secs(10);
/// After one direction reaches EOF (forwarded as a write shutdown to the
/// other side) the remaining direction gets this long to drain. A peer that
/// stops sending is almost always about to close; a long linger would only
/// delay propagating a remote teardown to the local endpoint.
const SHARD_RPC_HALF_CLOSE_LINGER: Duration = Duration::from_secs(2);
const SHARD_RPC_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const SHARD_RPC_SPLICE_BUFFER_BYTES: usize = 256 * 1024;
const SHARD_RPC_OPEN_WIRE_MAX_BYTES: usize = 256;
const SHARD_RPC_DECISION_WIRE_MAX_BYTES: usize = SHARD_RPC_MAX_REASON_BYTES + 256;
const MAX_BLOB_BYTES_PER_PEER_PER_SECOND: usize = 16 * 1024 * 1024;
const BLOB_BANDWIDTH_WINDOW: Duration = Duration::from_secs(1);

struct BlobBandwidthWindow {
    started: tokio::time::Instant,
    bytes: usize,
}

/// Generic Kademlia allocation bounds. Workload layers impose tighter schema
/// limits after this transport gate, but peer-supplied records must be bounded
/// before the driver accumulates them in memory.
pub const MAX_KAD_RECORD_KEY_BYTES: usize = 512;
pub const MAX_KAD_RECORD_VALUE_BYTES: usize = 64 * 1024;
pub const MAX_KAD_RECORD_VALUES_PER_QUERY: usize = 256;
pub const MAX_KAD_RECORD_BYTES_PER_QUERY: usize = 4 * 1024 * 1024;
pub const MAX_PROVIDER_PEERS_PER_QUERY: usize = 64;
const MAX_PENDING_PROVIDER_QUERIES: usize = 32;
const MAX_PENDING_RELAY_LISTENS: usize = 32;
const DISCOVERY_OPERATION_TIMEOUT: Duration = Duration::from_secs(10);

/// Callback the daemon registers to serve inbound JobRelay requests.
///
/// phase-net knows nothing about `SignedManifest<JobSpec>` or `JobEvent` —
/// the bytes flow through unmodified. lucidd installs a handler that
/// decodes the bincode payload, runs its local worker, and re-encodes the
/// resulting stream as a batch.
///
/// SEC-06: the handler receives the **delivering peer's libp2p `PeerId`** as
/// its first argument. lucidd's authz gate (SEC-01) uses it as an alternative
/// acceptance path — a signer whose Ed25519 key derives to this PeerId is
/// implicitly authorized even if absent from the operator allowlist. phase-net
/// supplies the identity; the policy decision stays in lucidd.
pub type JobRelayHandler = std::sync::Arc<
    dyn Fn(
            PeerId,
            Vec<u8>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = JobRelayResponse> + Send>>
        + Send
        + Sync
        + 'static,
>;

/// Live-relay server callback. The handler receives a validated open envelope,
/// a bounded stream of requester control messages, and a bounded sender for
/// server response frames. It must emit the v2 decision/event/receipt lifecycle
/// in sequence; phase-net validates every frame again before it reaches the
/// wire.
pub type JobRelayStreamHandler = Arc<
    dyn Fn(
            PeerId,
            JobRelayStreamOpen,
            mpsc::Receiver<JobRelayStreamControl>,
            mpsc::Sender<JobRelayStreamFrame>,
        ) -> Pin<Box<dyn Future<Output = ()> + Send>>
        + Send
        + Sync
        + 'static,
>;

/// Workload-neutral content callback. The caller owns lookup, authorization,
/// and storage; phase-net supplies a validated request and a bounded sender
/// whose failure signals that the requester closed the stream.
pub type BlobStreamHandler = Arc<
    dyn Fn(
            PeerId,
            BlobStreamRequest,
            mpsc::Sender<BlobStreamFrame>,
        ) -> Pin<Box<dyn Future<Output = ()> + Send>>
        + Send
        + Sync
        + 'static,
>;

type BlobRequestFilter = Arc<dyn Fn(&PeerId, &BlobStreamRequest) -> bool + Send + Sync>;

/// Inbound `/phase/blob/1.0.0` handler for content the owner is sending to
/// specific peers right now, separate from the general content handler set by
/// [`Discovery::set_blob_stream_handler`].
///
/// Phase-net consults it before the general handler. A peer the peer filter
/// refuses is treated exactly as if this handler were not installed, so with
/// general serving off its stream is dropped before anything is read. A
/// request the request filter refuses falls through to the general handler.
/// Streams it does serve are exempt from the per-peer blob egress cap, which
/// bounds what peers can pull on their own initiative; stream-count admission
/// still applies.
#[derive(Clone)]
pub struct BlobTransferHandler {
    accepts_peer: Arc<dyn Fn(&PeerId) -> bool + Send + Sync>,
    accepts_request: BlobRequestFilter,
    serve: BlobStreamHandler,
}

impl BlobTransferHandler {
    pub fn new(
        accepts_peer: impl Fn(&PeerId) -> bool + Send + Sync + 'static,
        accepts_request: impl Fn(&PeerId, &BlobStreamRequest) -> bool + Send + Sync + 'static,
        serve: BlobStreamHandler,
    ) -> Self {
        Self {
            accepts_peer: Arc::new(accepts_peer),
            accepts_request: Arc::new(accepts_request),
            serve,
        }
    }
}

impl std::fmt::Debug for BlobTransferHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlobTransferHandler")
            .finish_non_exhaustive()
    }
}

/// Peer-connection callback. Fired once for every newly established libp2p
/// connection, after its first Identify has registered the peer's addresses
/// with Kademlia, with the authenticated remote `PeerId`. The callback runs on
/// the swarm driver task and must not block; callers that need to do real
/// work should hand it to their own task.
pub type PeerConnectHandler = Arc<dyn Fn(PeerId) + Send + Sync + 'static>;

/// Workload-neutral pipeline-stage execution callback. `phase-net` validates
/// frame bounds and delivers the authenticated libp2p `PeerId` alongside the
/// opaque `ShardStageRequest`; the workload layer enforces authorization,
/// partition-plan verification, execution, and stage-receipt signing.
pub type ShardStageHandler = Arc<
    dyn Fn(PeerId, ShardStageRequest) -> Pin<Box<dyn Future<Output = ShardStageResponse> + Send>>
        + Send
        + Sync
        + 'static,
>;

type ShardRpcAdmit = Arc<
    dyn Fn(PeerId, ShardRpcOpen) -> Pin<Box<dyn Future<Output = ShardRpcAdmission> + Send>>
        + Send
        + Sync
        + 'static,
>;

type ShardRpcPeerFilter = Arc<dyn Fn(&PeerId) -> bool + Send + Sync + 'static>;

/// Opt-in inbound pairing callback, given the authenticated peer and substream.
pub type PairHandler = Arc<
    dyn Fn(PeerId, libp2p::Stream) -> Pin<Box<dyn Future<Output = ()> + Send>>
        + Send
        + Sync
        + 'static,
>;

/// Workload-neutral tunnel admission service for [`SHARD_RPC_PROTOCOL`].
///
/// `phase-net` validates the open envelope and supplies the authenticated
/// libp2p `PeerId`; the workload layer decides whether that peer may open a
/// tunnel and, if so, which local byte endpoint the tunnel reaches. An
/// optional synchronous peer filter runs before any byte is read, so peers
/// the workload would never admit are dropped without holding a handshake
/// slot and without learning anything about the serving node.
#[derive(Clone)]
pub struct ShardRpcHandler {
    admit_fn: ShardRpcAdmit,
    peer_filter: Option<ShardRpcPeerFilter>,
}

impl ShardRpcHandler {
    pub fn new<F, Fut>(admit: F) -> Self
    where
        F: Fn(PeerId, ShardRpcOpen) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ShardRpcAdmission> + Send + 'static,
    {
        Self {
            admit_fn: Arc::new(move |peer, open| Box::pin(admit(peer, open))),
            peer_filter: None,
        }
    }

    /// Drop inbound streams from peers for which `filter` returns `false`
    /// before reading anything from them.
    pub fn with_peer_filter(
        mut self,
        filter: impl Fn(&PeerId) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.peer_filter = Some(Arc::new(filter));
        self
    }

    /// The synchronous pre-filter: `false` means streams from `peer` are
    /// dropped before anything is read.
    pub fn accepts_peer(&self, peer: &PeerId) -> bool {
        self.peer_filter.as_ref().is_none_or(|filter| filter(peer))
    }

    /// Run the admission callback (what `phase-net` does once a validated
    /// open envelope has arrived from an accepted peer).
    pub async fn admit(&self, peer: PeerId, open: ShardRpcOpen) -> ShardRpcAdmission {
        (self.admit_fn)(peer, open).await
    }
}

impl std::fmt::Debug for ShardRpcHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShardRpcHandler")
            .field("peer_filter", &self.peer_filter.is_some())
            .finish_non_exhaustive()
    }
}

type CapacityOfferRespond = Arc<
    dyn Fn(PeerId, Vec<u8>) -> Pin<Box<dyn Future<Output = CapacityOfferReply> + Send>>
        + Send
        + Sync
        + 'static,
>;

/// What a [`CapacityOfferHandler`] answers for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapacityOfferReply {
    /// An opaque (workload-signed) offer, at most
    /// [`CAPACITY_OFFER_MAX_PAYLOAD_BYTES`].
    Offer(Vec<u8>),
    /// A bounded, human-readable refusal.
    Refused(String),
}

/// Workload-neutral responder for [`CAPACITY_OFFER_PROTOCOL`].
///
/// `phase-net` supplies the authenticated libp2p `PeerId` and the opaque
/// request bytes; the workload layer decides what (if anything) to offer.
/// An optional synchronous peer filter runs before any byte is read, so
/// peers the workload would never answer are dropped without learning
/// anything. Exchanges are point-to-point only: nothing is published.
#[derive(Clone)]
pub struct CapacityOfferHandler {
    respond_fn: CapacityOfferRespond,
    peer_filter: Option<ShardRpcPeerFilter>,
}

impl CapacityOfferHandler {
    pub fn new<F, Fut>(respond: F) -> Self
    where
        F: Fn(PeerId, Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = CapacityOfferReply> + Send + 'static,
    {
        Self {
            respond_fn: Arc::new(move |peer, request| Box::pin(respond(peer, request))),
            peer_filter: None,
        }
    }

    /// Drop inbound requests from peers for which `filter` returns `false`
    /// before reading anything from them.
    pub fn with_peer_filter(
        mut self,
        filter: impl Fn(&PeerId) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.peer_filter = Some(Arc::new(filter));
        self
    }

    /// The synchronous pre-filter: `false` means requests from `peer` are
    /// dropped before anything is read.
    pub fn accepts_peer(&self, peer: &PeerId) -> bool {
        self.peer_filter.as_ref().is_none_or(|filter| filter(peer))
    }

    /// Run the workload responder.
    pub async fn respond(&self, peer: PeerId, request: Vec<u8>) -> CapacityOfferReply {
        (self.respond_fn)(peer, request).await
    }
}

impl std::fmt::Debug for CapacityOfferHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapacityOfferHandler")
            .field("peer_filter", &self.peer_filter.is_some())
            .finish_non_exhaustive()
    }
}

type ShardHydrateRespond = Arc<
    dyn Fn(PeerId, Vec<u8>) -> Pin<Box<dyn Future<Output = ShardHydrateReply> + Send>>
        + Send
        + Sync
        + 'static,
>;

/// What a [`ShardHydrateHandler`] answers for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShardHydrateReply {
    Ok(Vec<u8>),
    Refused(String),
}

/// Workload-neutral responder for [`SHARD_HYDRATE_PROTOCOL`].
#[derive(Clone)]
pub struct ShardHydrateHandler {
    respond_fn: ShardHydrateRespond,
    peer_filter: Option<ShardRpcPeerFilter>,
}

impl ShardHydrateHandler {
    pub fn new<F, Fut>(respond: F) -> Self
    where
        F: Fn(PeerId, Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ShardHydrateReply> + Send + 'static,
    {
        Self {
            respond_fn: Arc::new(move |peer, request| Box::pin(respond(peer, request))),
            peer_filter: None,
        }
    }

    pub fn with_peer_filter(
        mut self,
        filter: impl Fn(&PeerId) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.peer_filter = Some(Arc::new(filter));
        self
    }

    pub fn accepts_peer(&self, peer: &PeerId) -> bool {
        self.peer_filter.as_ref().is_none_or(|filter| filter(peer))
    }

    pub async fn respond(&self, peer: PeerId, request: Vec<u8>) -> ShardHydrateReply {
        (self.respond_fn)(peer, request).await
    }
}

impl std::fmt::Debug for ShardHydrateHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShardHydrateHandler")
            .field("peer_filter", &self.peer_filter.is_some())
            .finish_non_exhaustive()
    }
}

/// Per-peer minimum interval between served capacity offers.
struct CapacityOfferRateLimiter {
    interval: Duration,
    last_served: StdMutex<HashMap<PeerId, tokio::time::Instant>>,
}

impl CapacityOfferRateLimiter {
    fn new(interval: Duration) -> Arc<Self> {
        Arc::new(Self {
            interval,
            last_served: StdMutex::new(HashMap::new()),
        })
    }

    /// `true` (and the peer's clock restarts) when `peer` has not been served
    /// within the interval.
    fn allow(&self, peer: PeerId) -> bool {
        let now = tokio::time::Instant::now();
        let Ok(mut last_served) = self.last_served.lock() else {
            return false;
        };
        if last_served.len() >= MAX_CAPACITY_OFFER_RATE_ENTRIES {
            last_served.retain(|_, at| now.duration_since(*at) < self.interval);
            if last_served.len() >= MAX_CAPACITY_OFFER_RATE_ENTRIES {
                return false;
            }
        }
        match last_served.get(&peer) {
            Some(at) if now.duration_since(*at) < self.interval => false,
            _ => {
                last_served.insert(peer, now);
                true
            }
        }
    }
}

/// Resolves when an established tunnel session must be torn down (for
/// example, because the operator withdrew the authorization that admitted it).
pub type ShardRpcRevocation = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

trait ShardRpcLocalIo: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static {}

impl<T> ShardRpcLocalIo for T where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static
{
}

/// The local byte endpoint an admitted tunnel is spliced onto, plus an
/// optional revocation signal that ends the session early.
pub struct ShardRpcLocalEndpoint {
    io: Box<dyn ShardRpcLocalIo>,
    revoked: Option<ShardRpcRevocation>,
}

impl ShardRpcLocalEndpoint {
    pub fn new(
        io: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    ) -> Self {
        Self {
            io: Box::new(io),
            revoked: None,
        }
    }

    /// End the session as soon as `revoked` resolves.
    pub fn with_revocation(mut self, revoked: impl Future<Output = ()> + Send + 'static) -> Self {
        self.revoked = Some(Box::pin(revoked));
        self
    }
}

impl std::fmt::Debug for ShardRpcLocalEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShardRpcLocalEndpoint")
            .field("revocable", &self.revoked.is_some())
            .finish_non_exhaustive()
    }
}

/// Admission decision returned by a [`ShardRpcHandler`].
#[derive(Debug)]
pub enum ShardRpcAdmission {
    Accept(ShardRpcLocalEndpoint),
    Reject { reason: String },
}

impl ShardRpcAdmission {
    pub fn reject(reason: impl Into<String>) -> Self {
        Self::Reject {
            reason: reason.into(),
        }
    }
}

/// Why a spliced tunnel session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShardRpcSessionEnd {
    /// The local endpoint closed (or failed) first.
    LocalClosed,
    /// The remote peer closed (or failed) first.
    RemoteClosed,
    /// No bytes moved in either direction for the negotiated idle bound.
    IdleTimeout,
    /// The negotiated total session lifetime elapsed.
    SessionExpired,
    /// The revocation signal fired, or the serving handler was replaced.
    Revoked,
}

/// Live cumulative byte counters updated in real time as a
/// `/phase/shard-rpc/1.0.0` tunnel pumps encrypted frames. Strictly byte counts
/// only — never inspects or records payload content.
#[derive(Debug, Clone, Default)]
pub struct ShardRpcTrafficCounters {
    pub bytes_to_remote: Arc<std::sync::atomic::AtomicU64>,
    pub bytes_from_remote: Arc<std::sync::atomic::AtomicU64>,
}

/// Outcome of one spliced tunnel session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardRpcSessionReport {
    pub end: ShardRpcSessionEnd,
    pub bytes_to_remote: u64,
    pub bytes_from_remote: u64,
    /// Transport error that ended the session, if it did not end cleanly.
    pub error: Option<String>,
}

/// An accepted outbound tunnel, not yet spliced onto a local endpoint.
/// Holds one of the bounded outbound session slots until dropped.
pub struct ShardRpcTunnel {
    peer: PeerId,
    session_id: [u8; 32],
    stream: libp2p::swarm::Stream,
    idle_timeout: Duration,
    max_session: Duration,
    _permit: OwnedSemaphorePermit,
}

impl ShardRpcTunnel {
    pub fn peer(&self) -> PeerId {
        self.peer
    }

    pub fn session_id(&self) -> [u8; 32] {
        self.session_id
    }

    /// Pump bytes between `local` and the remote peer until either side
    /// closes, the negotiated idle or session bound elapses, or `revoked`
    /// resolves.
    pub async fn splice(
        self,
        local: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin,
        revoked: Option<ShardRpcRevocation>,
    ) -> ShardRpcSessionReport {
        self.splice_with_counters(local, revoked, None).await
    }

    /// Same as [`Self::splice`], while also updating caller-provided live
    /// cumulative TX/RX byte counters on every chunk.
    pub async fn splice_with_counters(
        self,
        local: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin,
        revoked: Option<ShardRpcRevocation>,
        counters: Option<ShardRpcTrafficCounters>,
    ) -> ShardRpcSessionReport {
        let Self {
            stream,
            idle_timeout,
            max_session,
            _permit,
            ..
        } = self;
        splice_shard_rpc_session(stream, local, idle_timeout, max_session, revoked, counters).await
    }
}

impl std::fmt::Debug for ShardRpcTunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShardRpcTunnel")
            .field("peer", &self.peer)
            .field("idle_timeout", &self.idle_timeout)
            .field("max_session", &self.max_session)
            .finish_non_exhaustive()
    }
}

struct InboundStreamAdmission {
    global: Arc<Semaphore>,
    per_peer: StdMutex<HashMap<PeerId, usize>>,
    blob_bandwidth: StdMutex<HashMap<PeerId, BlobBandwidthWindow>>,
    per_peer_limit: usize,
}

impl InboundStreamAdmission {
    fn new(global_limit: usize, per_peer_limit: usize) -> Arc<Self> {
        assert!(global_limit > 0 && per_peer_limit > 0);
        Arc::new(Self {
            global: Arc::new(Semaphore::new(global_limit)),
            per_peer: StdMutex::new(HashMap::new()),
            blob_bandwidth: StdMutex::new(HashMap::new()),
            per_peer_limit,
        })
    }

    fn try_acquire(self: &Arc<Self>, peer: PeerId) -> Option<InboundStreamPermit> {
        let global_permit = self.global.clone().try_acquire_owned().ok()?;
        let mut counts = self.per_peer.lock().ok()?;
        let count = counts.entry(peer).or_default();
        if *count >= self.per_peer_limit {
            return None;
        }
        *count += 1;
        drop(counts);
        Some(InboundStreamPermit {
            admission: self.clone(),
            peer,
            _global_permit: global_permit,
        })
    }
}

struct InboundStreamPermit {
    admission: Arc<InboundStreamAdmission>,
    peer: PeerId,
    _global_permit: OwnedSemaphorePermit,
}

impl Drop for InboundStreamPermit {
    fn drop(&mut self) {
        let Ok(mut counts) = self.admission.per_peer.lock() else {
            return;
        };
        let mut remove_bandwidth = false;
        if let Some(count) = counts.get_mut(&self.peer) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.peer);
                remove_bandwidth = true;
            }
        }
        drop(counts);
        if remove_bandwidth {
            if let Ok(mut bandwidth) = self.admission.blob_bandwidth.lock() {
                bandwidth.remove(&self.peer);
            }
        }
    }
}

impl InboundStreamPermit {
    /// Fixed-window aggregate egress cap shared by every blob stream from one
    /// peer. Admission already bounds stream count; this prevents those
    /// admitted streams from multiplying unbounded content throughput.
    async fn wait_for_blob_budget(&self, bytes: usize) {
        debug_assert!(bytes <= BLOB_STREAM_MAX_CHUNK_BYTES);
        loop {
            let wait = {
                let now = tokio::time::Instant::now();
                let Ok(mut windows) = self.admission.blob_bandwidth.lock() else {
                    // Poisoning fails closed with one full-window delay rather
                    // than allowing unmetered egress.
                    tokio::time::sleep(BLOB_BANDWIDTH_WINDOW).await;
                    continue;
                };
                let window = windows.entry(self.peer).or_insert(BlobBandwidthWindow {
                    started: now,
                    bytes: 0,
                });
                if now.duration_since(window.started) >= BLOB_BANDWIDTH_WINDOW {
                    window.started = now;
                    window.bytes = 0;
                }
                if bytes <= MAX_BLOB_BYTES_PER_PEER_PER_SECOND.saturating_sub(window.bytes) {
                    window.bytes += bytes;
                    None
                } else {
                    Some(BLOB_BANDWIDTH_WINDOW.saturating_sub(now.duration_since(window.started)))
                }
            };
            match wait {
                None => return,
                Some(delay) => tokio::time::sleep(delay).await,
            }
        }
    }
}

/// Requester-side handle for one real libp2p v2 substream.
///
/// The frame channel is deliberately bounded. If the router or HTTP client is
/// slow, this handle stops reading the libp2p stream and transport backpressure
/// reaches the serving peer instead of growing an unbounded event buffer.
pub struct JobRelayLiveStream {
    job_id: [u8; 32],
    frames: mpsc::Receiver<std::result::Result<JobRelayStreamFrame, String>>,
    controls: mpsc::Sender<JobRelayStreamControl>,
}

impl JobRelayLiveStream {
    /// Receive the next validated frame. `None` means the v2 transport task
    /// has shut down; callers must still require an explicit terminal receipt.
    pub async fn next_frame(&mut self) -> Option<Result<JobRelayStreamFrame>> {
        self.frames
            .recv()
            .await
            .map(|result| result.map_err(anyhow::Error::msg))
    }

    /// Idempotently request cancellation of the remote job.
    pub async fn cancel(&self, reason: impl Into<String>) -> Result<()> {
        self.send_control(JobRelayStreamControlKind::Cancel {
            reason: reason.into(),
        })
        .await
    }

    /// Acknowledge that the terminal receipt was received and verified.
    pub async fn acknowledge_receipt(&self) -> Result<()> {
        self.send_control(JobRelayStreamControlKind::ReceiptAck)
            .await
    }

    async fn send_control(&self, kind: JobRelayStreamControlKind) -> Result<()> {
        let control = JobRelayStreamControl {
            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
            job_id: self.job_id,
            kind,
        };
        control
            .validate_for(self.job_id)
            .map_err(anyhow::Error::new)?;
        self.controls
            .send(control)
            .await
            .map_err(|_| anyhow!("live relay stream already closed"))
    }
}

/// Requester-side handle for one `/phase/blob/1.0.0` substream.
///
/// Frames are read directly from the libp2p stream, so no whole-object buffer
/// exists in phase-net. Dropping this value closes the stream; [`Self::cancel`]
/// provides an explicit async close when deterministic cancellation is useful.
pub struct BlobStream {
    content_id: [u8; 32],
    stream: libp2p::swarm::Stream,
    validator: BlobStreamValidator,
    idle_timeout: Duration,
    deadline: tokio::time::Instant,
    closed: bool,
}

impl BlobStream {
    pub fn content_id(&self) -> &[u8; 32] {
        &self.content_id
    }

    /// Read and validate the next frame. Completion is represented only by an
    /// explicit `Eof` or `Rejected` frame; an early stream close is an error.
    pub async fn next_frame(&mut self) -> Result<BlobStreamFrame> {
        if self.closed || self.validator.is_complete() {
            return Err(anyhow!("blob stream already completed"));
        }
        let now = tokio::time::Instant::now();
        if now >= self.deadline {
            let _ = self.stream.close().await;
            self.closed = true;
            return Err(anyhow!("blob stream deadline reached"));
        }
        let wait = self.idle_timeout.min(self.deadline - now);
        let frame = match tokio::time::timeout(
            wait,
            read_postcard_frame(&mut self.stream, BLOB_STREAM_WIRE_MAX_BYTES),
        )
        .await
        {
            Ok(Ok(frame)) => frame,
            Ok(Err(error)) => {
                let protocol_error = self.validator.validate_eof().err().map(anyhow::Error::new);
                let _ = self.stream.close().await;
                self.closed = true;
                return Err(
                    protocol_error.unwrap_or_else(|| error.context("read blob stream frame"))
                );
            }
            Err(_) if tokio::time::Instant::now() >= self.deadline => {
                let _ = self.stream.close().await;
                self.closed = true;
                return Err(anyhow!("blob stream deadline reached"));
            }
            Err(_) => {
                let _ = self.stream.close().await;
                self.closed = true;
                return Err(anyhow!("blob stream idle timeout reached"));
            }
        };
        if let Err(error) = self.validator.validate(&frame) {
            let _ = self.stream.close().await;
            self.closed = true;
            return Err(anyhow::Error::new(error));
        }
        if self.validator.is_complete() {
            self.closed = true;
            let _ = self.stream.close().await;
        }
        Ok(frame)
    }

    /// Cancel the request by closing its substream. No workload-specific
    /// cancellation message is introduced into this byte-transfer protocol.
    pub async fn cancel(mut self) -> Result<()> {
        self.stream.close().await.context("close blob stream")
    }
}

/// SEC-06: inbound relay request-size cap. A `SignedManifest<JobSpec>` for an
/// inference job is a few KB (a chat history plus a signature); 256 KiB is a
/// generous ceiling that rejects buffer-exhaustion floods at the libp2p codec
/// before the inner JSON is ever parsed.
const RELAY_MAX_REQUEST_BYTES: usize = 256 * 1024;

/// SEC-06: relay response-size cap. A batch-shaped `Vec<JobEvent>` for a
/// `max_tokens`-capped generation plus the signed receipt is bounded; 8 MiB
/// covers a long completion with headroom while capping how much a malicious
/// *serving* peer can make a requester buffer.
const RELAY_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// SEC-06: JobOffer is a tiny fixed-shape struct; 64 KiB each way is ample.
const OFFER_MAX_BYTES: usize = 64 * 1024;

const IDENTIFY_PROTOCOL: &str = "/phase/reachability/1.0.0";
const MAX_TRACKED_REACHABILITY_ADDRESSES: usize = 64;
const MAX_RENDEZVOUS_DISCOVER_RESULTS: u64 = 256;

/// Dedicated, explicit public inference discovery namespace. Never used for
/// private/circle registration.
pub const PUBLIC_POOL_NAMESPACE: &str = "phase-lucid-public-v1";

const MAX_RENDEZVOUS_REGISTRATIONS_PER_PEER: usize = 2;
const MAX_RENDEZVOUS_REGISTRATIONS_TOTAL: usize = 128;
/// Cap registrations within any single namespace so public-pool churn can never
/// exhaust relay slots needed by Trusted Circle namespaces.
const MAX_RENDEZVOUS_REGISTRATIONS_PER_NAMESPACE: usize = 64;
const MAX_RENDEZVOUS_COOKIES: usize = 256;
const MAX_PUBLIC_DISCOVERY_CURSORS: usize = 16;
const MAX_RENDEZVOUS_PENDING_PER_IP: usize = 16;
const MAX_RENDEZVOUS_CONNECTIONS_PER_IP: usize = 64;
const MAX_RENDEZVOUS_EVENTS_PER_WINDOW: usize = 2048;
const MAX_RENDEZVOUS_EVENTS_PER_PEER: usize = 16;
const MAX_RENDEZVOUS_EVENTS_PER_IP: usize = 64;
const MAX_RENDEZVOUS_PEERS_PER_IP: usize = 16;
/// Byte caps guarding relay memory against oversized PeerRecords in upstream
/// `libp2p-rendezvous` (whose codec permits up to 1 MiB per frame).
const MAX_RENDEZVOUS_RECORD_BYTES: usize = 8 * 1024;
const MAX_RENDEZVOUS_TOTAL_RECORD_BYTES: usize = 1024 * 1024;
const RENDEZVOUS_ADMISSION_WINDOW: Duration = Duration::from_secs(60);

const MAX_RELAY_RESERVATIONS: usize = 1_024;
const MAX_RELAY_RESERVATIONS_PER_PEER: usize = 8;
const MAX_RELAY_CIRCUITS: usize = 2_048;
const MAX_RELAY_CIRCUITS_PER_PEER: usize = 16;
const MAX_RELAY_CIRCUIT_DURATION: Duration = Duration::from_secs(60 * 60);
const MAX_RELAY_CIRCUIT_BYTES: u64 = 1024 * 1024 * 1024;

/// High-level reachability role. The default ordinary peer role may consume
/// relay, AutoNAT, and rendezvous services but is never instantiated as a
/// server for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReachabilityRole {
    Peer,
    Infrastructure,
}

/// Bounded circuit-relay server allocation. This is only accepted for an
/// [`ReachabilityRole::Infrastructure`] node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayServerLimits {
    pub max_reservations: usize,
    pub max_reservations_per_peer: usize,
    pub reservation_duration: Duration,
    pub max_circuits: usize,
    pub max_circuits_per_peer: usize,
    pub max_circuit_duration: Duration,
    pub max_circuit_bytes: u64,
}

impl Default for RelayServerLimits {
    fn default() -> Self {
        Self {
            max_reservations: 512,
            // Matches upstream libp2p's default (4) within MAX_RELAY_RESERVATIONS_PER_PEER (8)
            // so Wi-Fi <-> Cellular roaming can re-reserve before stale pre-roam sockets time out.
            max_reservations_per_peer: 4,
            reservation_duration: Duration::from_secs(60 * 60),
            max_circuits: 1_024,
            // Gives multi-peer roaming enough headroom within MAX_RELAY_CIRCUITS_PER_PEER (16)
            // while pre-roam circuits drain on idle/duration bounds.
            max_circuits_per_peer: 8,
            // 15 minutes / 256 MiB keeps relayed & Tor inference turns from
            // dropping mid-stream while remaining well inside MAX_RELAY_CIRCUIT_* caps.
            max_circuit_duration: Duration::from_secs(15 * 60),
            max_circuit_bytes: 256 * 1024 * 1024,
        }
    }
}

impl RelayServerLimits {
    fn validate(&self) -> Result<()> {
        if self.max_reservations == 0 || self.max_reservations > MAX_RELAY_RESERVATIONS {
            return Err(anyhow!(
                "relay max_reservations must be within 1..={MAX_RELAY_RESERVATIONS}"
            ));
        }
        if self.max_reservations_per_peer == 0
            || self.max_reservations_per_peer > MAX_RELAY_RESERVATIONS_PER_PEER
            || self.max_reservations_per_peer > self.max_reservations
        {
            return Err(anyhow!(
                "relay max_reservations_per_peer must be bounded by the per-peer and total limits"
            ));
        }
        if self.reservation_duration.is_zero()
            || self.reservation_duration > MAX_RELAY_CIRCUIT_DURATION
        {
            return Err(anyhow!(
                "relay reservation duration is outside the safe range"
            ));
        }
        if self.max_circuits == 0 || self.max_circuits > MAX_RELAY_CIRCUITS {
            return Err(anyhow!(
                "relay max_circuits must be within 1..={MAX_RELAY_CIRCUITS}"
            ));
        }
        if self.max_circuits_per_peer == 0
            || self.max_circuits_per_peer > MAX_RELAY_CIRCUITS_PER_PEER
            || self.max_circuits_per_peer > self.max_circuits
        {
            return Err(anyhow!(
                "relay max_circuits_per_peer must be bounded by the per-peer and total limits"
            ));
        }
        if self.max_circuit_duration.is_zero()
            || self.max_circuit_duration > MAX_RELAY_CIRCUIT_DURATION
        {
            return Err(anyhow!("relay circuit duration is outside the safe range"));
        }
        if self.max_circuit_bytes == 0 || self.max_circuit_bytes > MAX_RELAY_CIRCUIT_BYTES {
            return Err(anyhow!(
                "relay max_circuit_bytes must be within 1..={MAX_RELAY_CIRCUIT_BYTES}"
            ));
        }
        Ok(())
    }

    fn to_libp2p_config(&self) -> relay::Config {
        relay::Config {
            max_reservations: self.max_reservations,
            max_reservations_per_peer: self.max_reservations_per_peer,
            reservation_duration: self.reservation_duration,
            max_circuits: self.max_circuits,
            max_circuits_per_peer: self.max_circuits_per_peer,
            max_circuit_duration: self.max_circuit_duration,
            max_circuit_bytes: self.max_circuit_bytes,
            ..relay::Config::default()
        }
    }
}

/// Rendezvous TTL bounds. Registration counts, cookie memory, and ingress
/// admission are independently bounded by the server wrapper below.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RendezvousServerLimits {
    pub min_ttl_seconds: u64,
    pub max_ttl_seconds: u64,
}

impl Default for RendezvousServerLimits {
    fn default() -> Self {
        Self {
            min_ttl_seconds: rendezvous::MIN_TTL,
            max_ttl_seconds: rendezvous::DEFAULT_TTL,
        }
    }
}

impl RendezvousServerLimits {
    fn validate(&self) -> Result<()> {
        if self.min_ttl_seconds < rendezvous::MIN_TTL
            || self.max_ttl_seconds > rendezvous::MAX_TTL
            || self.min_ttl_seconds > self.max_ttl_seconds
        {
            return Err(anyhow!(
                "rendezvous TTL bounds must satisfy {} <= min <= max <= {} seconds",
                rendezvous::MIN_TTL,
                rendezvous::MAX_TTL
            ));
        }
        Ok(())
    }

    fn to_libp2p_config(&self) -> rendezvous::server::Config {
        rendezvous::server::Config::default()
            .with_min_ttl(self.min_ttl_seconds)
            .with_max_ttl(self.max_ttl_seconds)
            .with_max_registration_per_peer(MAX_RENDEZVOUS_REGISTRATIONS_PER_PEER)
            // Upstream checks the current count before insertion. Keep
            // space for that insertion inside our advertised hard ceiling.
            .with_max_registration_total(MAX_RENDEZVOUS_REGISTRATIONS_TOTAL - 1)
            .with_max_stored_cookies(MAX_RENDEZVOUS_COOKIES)
    }
}

/// Admission before handing decoded events to the upstream registration
/// behaviour. The protocol codec itself is private in libp2p-rendezvous;
/// its request size/stream bounds and the swarm connection limits apply
/// before this gate. We budget all server events (not only registrations)
/// so discover/refresh churn cannot bypass the registration-count limit.
struct RendezvousAdmission {
    window: std::time::Instant,
    total_events: usize,
    peer_events: HashMap<PeerId, usize>,
    ip_events: HashMap<IpAddr, usize>,
    origins: HashMap<PeerId, HashSet<IpAddr>>,
    /// Upstream has one live row per (peer, namespace). Its total limit
    /// consequently also bounds each namespace; account for live rows and
    /// their source IPs until unregister/expiry rather than disconnect.
    registrations: HashMap<(PeerId, rendezvous::Namespace), LiveRendezvousRegistration>,
    /// Peers observed submitting an oversized PeerRecord (> MAX_RENDEZVOUS_RECORD_BYTES)
    /// are blocked for the current admission window so they cannot keep renewing.
    oversized_peers: HashSet<PeerId>,
}

struct LiveRendezvousRegistration {
    origins: HashSet<IpAddr>,
    expires_at: std::time::Instant,
    record_bytes: usize,
}

impl RendezvousAdmission {
    fn new() -> Self {
        Self {
            window: std::time::Instant::now(),
            total_events: 0,
            peer_events: HashMap::new(),
            ip_events: HashMap::new(),
            origins: HashMap::new(),
            registrations: HashMap::new(),
            oversized_peers: HashSet::new(),
        }
    }

    fn total_record_bytes(&self) -> usize {
        self.registrations.values().map(|r| r.record_bytes).sum()
    }

    fn admit(&mut self, peer: PeerId, ip: IpAddr, now: std::time::Instant) -> bool {
        if now.saturating_duration_since(self.window) >= RENDEZVOUS_ADMISSION_WINDOW {
            self.window = now;
            self.total_events = 0;
            self.peer_events.clear();
            self.ip_events.clear();
            self.origins.clear();
            self.oversized_peers.clear();
        }
        if self.oversized_peers.contains(&peer) {
            return false;
        }
        if self.total_events >= MAX_RENDEZVOUS_EVENTS_PER_WINDOW
            || self.peer_events.get(&peer).copied().unwrap_or_default()
                >= MAX_RENDEZVOUS_EVENTS_PER_PEER
            || self.ip_events.get(&ip).copied().unwrap_or_default() >= MAX_RENDEZVOUS_EVENTS_PER_IP
        {
            return false;
        }
        self.registrations.retain(|_, live| live.expires_at > now);
        let admitted_at_ip: HashSet<_> = self
            .registrations
            .iter()
            .filter(|(_, live)| live.origins.contains(&ip))
            .map(|((peer, _), _)| *peer)
            .chain(
                self.origins
                    .iter()
                    .filter(|(_, origins)| origins.contains(&ip))
                    .map(|(peer, _)| *peer),
            )
            .collect();
        if !admitted_at_ip.contains(&peer) && admitted_at_ip.len() >= MAX_RENDEZVOUS_PEERS_PER_IP {
            return false;
        }
        self.total_events += 1;
        *self.peer_events.entry(peer).or_default() += 1;
        *self.ip_events.entry(ip).or_default() += 1;
        self.origins.entry(peer).or_default().insert(ip);
        true
    }

    fn observe_registration_event(
        &mut self,
        event: &rendezvous::server::Event,
        now: std::time::Instant,
    ) {
        match event {
            rendezvous::server::Event::PeerRegistered { peer, registration } => {
                let origins = self.origins.get(peer).cloned().unwrap_or_default();
                let record_bytes = 128usize.saturating_add(
                    registration
                        .record
                        .addresses()
                        .iter()
                        .map(|addr| addr.as_ref().len())
                        .sum::<usize>(),
                );
                // Block any peer submitting oversized records or flooding a
                // single namespace past its reserved quota without locking out
                // unrelated peers or Trusted Circle namespaces.
                let ns_count = self
                    .registrations
                    .keys()
                    .filter(|(p, ns)| p != peer && *ns == registration.namespace)
                    .count();
                if record_bytes > MAX_RENDEZVOUS_RECORD_BYTES
                    || ns_count >= MAX_RENDEZVOUS_REGISTRATIONS_PER_NAMESPACE
                    || self.total_record_bytes().saturating_add(record_bytes)
                        > MAX_RENDEZVOUS_TOTAL_RECORD_BYTES
                {
                    self.oversized_peers.insert(*peer);
                }
                self.registrations.insert(
                    (*peer, registration.namespace.clone()),
                    LiveRendezvousRegistration {
                        origins,
                        expires_at: now + Duration::from_secs(registration.ttl),
                        record_bytes,
                    },
                );
            }
            rendezvous::server::Event::PeerUnregistered { peer, namespace } => {
                self.registrations.remove(&(*peer, namespace.clone()));
            }
            rendezvous::server::Event::RegistrationExpired(registration) => {
                let key = (
                    registration.record.peer_id(),
                    registration.namespace.clone(),
                );
                // A renewal can leave an older timer queued in the
                // upstream behavior. It must not uncharge the renewed row.
                if self
                    .registrations
                    .get(&key)
                    .is_some_and(|live| live.expires_at <= now)
                {
                    self.registrations.remove(&key);
                }
            }
            _ => {}
        }
    }
}

/// Delegates the wire protocol to libp2p while enforcing transport-bound
/// admission rather than trusting IPs supplied in advertised peer records.
struct BoundedRendezvousServer {
    inner: rendezvous::server::Behaviour,
    admission: RendezvousAdmission,
    connection_ips: HashMap<ConnectionId, IpAddr>,
    pending_ips: HashMap<ConnectionId, IpAddr>,
}

impl BoundedRendezvousServer {
    fn new(limits: &RendezvousServerLimits) -> Self {
        Self {
            inner: rendezvous::server::Behaviour::new(limits.to_libp2p_config()),
            admission: RendezvousAdmission::new(),
            connection_ips: HashMap::new(),
            pending_ips: HashMap::new(),
        }
    }

    fn source_ip(address: &Multiaddr) -> Option<IpAddr> {
        address.iter().find_map(|part| match part {
            Protocol::Ip4(ip) => Some(IpAddr::V4(ip)),
            // Normalize mapped IPv6 to IPv4 and bucket native IPv6 by /64 prefix
            // so one IPv6 host cannot spin up distinct /128 budgets.
            Protocol::Ip6(ip) => Some(ip.to_ipv4_mapped().map(IpAddr::V4).unwrap_or_else(|| {
                let masked = u128::from(ip) & 0xffff_ffff_ffff_ffff_0000_0000_0000_0000;
                IpAddr::V6(std::net::Ipv6Addr::from(masked))
            })),
            _ => None,
        })
    }
}

impl NetworkBehaviour for BoundedRendezvousServer {
    type ConnectionHandler = <rendezvous::server::Behaviour as NetworkBehaviour>::ConnectionHandler;
    type ToSwarm = rendezvous::server::Event;

    fn handle_pending_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<(), libp2p::swarm::ConnectionDenied> {
        if let Some(ip) = Self::source_ip(remote_addr) {
            let pending = self
                .pending_ips
                .values()
                .filter(|origin| **origin == ip)
                .count();
            let established = self
                .connection_ips
                .values()
                .filter(|origin| **origin == ip)
                .count();
            if pending >= MAX_RENDEZVOUS_PENDING_PER_IP
                || pending + established >= MAX_RENDEZVOUS_CONNECTIONS_PER_IP
            {
                return Err(libp2p::swarm::ConnectionDenied::new(std::io::Error::other(
                    "rendezvous ingress connection quota reached",
                )));
            }
            self.pending_ips.insert(connection_id, ip);
        }
        self.inner
            .handle_pending_inbound_connection(connection_id, local_addr, remote_addr)
    }

    fn handle_established_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<libp2p::swarm::THandler<Self>, libp2p::swarm::ConnectionDenied> {
        self.pending_ips.remove(&connection_id);
        self.inner.handle_established_inbound_connection(
            connection_id,
            peer,
            local_addr,
            remote_addr,
        )
    }

    fn handle_established_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        addr: &Multiaddr,
        role_override: libp2p::core::Endpoint,
        port_use: libp2p::core::transport::PortUse,
    ) -> Result<libp2p::swarm::THandler<Self>, libp2p::swarm::ConnectionDenied> {
        self.inner.handle_established_outbound_connection(
            connection_id,
            peer,
            addr,
            role_override,
            port_use,
        )
    }

    fn on_swarm_event(&mut self, event: libp2p::swarm::behaviour::FromSwarm<'_>) {
        use libp2p::swarm::behaviour::FromSwarm;
        match event {
            FromSwarm::ListenFailure(failure) => {
                self.pending_ips.remove(&failure.connection_id);
            }
            FromSwarm::ConnectionEstablished(connection) => {
                self.pending_ips.remove(&connection.connection_id);
                if let Some(ip) = Self::source_ip(connection.endpoint.get_remote_address()) {
                    self.connection_ips.insert(connection.connection_id, ip);
                }
            }
            FromSwarm::ConnectionClosed(connection) => {
                self.connection_ips.remove(&connection.connection_id);
            }
            FromSwarm::AddressChange(change) => {
                self.connection_ips.remove(&change.connection_id);
                if let Some(ip) = Self::source_ip(change.new.get_remote_address()) {
                    self.connection_ips.insert(change.connection_id, ip);
                }
            }
            _ => {}
        }
        self.inner.on_swarm_event(event);
    }

    fn on_connection_handler_event(
        &mut self,
        peer: PeerId,
        connection_id: ConnectionId,
        event: libp2p::swarm::THandlerOutEvent<Self>,
    ) {
        // The handler event's authenticated peer and observed source address
        // are both required. Unknown source IPs fail closed for rendezvous.
        if self
            .connection_ips
            .get(&connection_id)
            .is_some_and(|ip| self.admission.admit(peer, *ip, std::time::Instant::now()))
        {
            self.inner
                .on_connection_handler_event(peer, connection_id, event);
        }
    }

    fn poll(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<libp2p::swarm::ToSwarm<Self::ToSwarm, libp2p::swarm::THandlerInEvent<Self>>>
    {
        let event = self.inner.poll(cx);
        if let std::task::Poll::Ready(libp2p::swarm::ToSwarm::GenerateEvent(event)) = &event {
            self.admission
                .observe_registration_event(event, std::time::Instant::now());
        }
        event
    }
}

/// Explicit gates for every Reachability Plane role. Use
/// [`Discovery::new_with_reachability`] to override the safe ordinary-peer
/// defaults without changing legacy [`DiscoveryConfig`] construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReachabilityConfig {
    pub role: ReachabilityRole,
    /// Disable direct listeners, multicast discovery and hole-punch/probe
    /// listeners. Reserved relay circuits remain available over outbound
    /// control connections; this mode never exposes infrastructure services.
    pub outbound_only: bool,
    /// A dedicated public-pool consumer never listens (including relayed
    /// reservations), advertises capabilities, registers, or serves jobs.
    pub public_consumer_only: bool,
    /// The persistent identity must not be discovered or dialed by a
    /// separate public consumer (including during DHT queries).
    pub public_consumer_excluded_peer: Option<PeerId>,
    /// Optional fail-closed Tor SOCKS5 transport configuration. When set,
    /// direct TCP and QUIC transports are NOT registered on the swarm at all,
    /// `outbound_only` is required, mDNS/DCUtR/AutoNAT are disabled, and
    /// private/LAN/QUIC peer addresses are blocked at both address ingestion
    /// and transport dial.
    pub tor_socks5: Option<TorSocks5Config>,
    /// Enable libp2p mDNS LAN peer discovery. Automatically suppressed when
    /// `outbound_only` is true or `tor_socks5` is configured.
    pub mdns_enabled: bool,
    pub relay_client: bool,
    pub dcutr: bool,
    pub identify: bool,
    pub autonat_client: bool,
    pub autonat_server: bool,
    pub rendezvous_client: bool,
    pub relay_server: Option<RelayServerLimits>,
    pub rendezvous_server: Option<RendezvousServerLimits>,
}

impl Default for ReachabilityConfig {
    fn default() -> Self {
        Self {
            role: ReachabilityRole::Peer,
            outbound_only: false,
            public_consumer_only: false,
            public_consumer_excluded_peer: None,
            tor_socks5: None,
            mdns_enabled: true,
            relay_client: true,
            dcutr: true,
            identify: true,
            autonat_client: true,
            autonat_server: false,
            rendezvous_client: true,
            relay_server: None,
            rendezvous_server: None,
        }
    }
}

impl ReachabilityConfig {
    pub fn validate(&self) -> Result<()> {
        if self.public_consumer_only
            && (!self.outbound_only
                || self.tor_socks5.is_some()
                || self.role != ReachabilityRole::Peer)
        {
            return Err(anyhow!(
                "dedicated public consumers require outbound-only clearnet peer mode"
            ));
        }
        if self.public_consumer_excluded_peer.is_some() && !self.public_consumer_only {
            return Err(anyhow!(
                "public consumer peer exclusion requires dedicated public consumer mode"
            ));
        }
        if self.outbound_only && self.role == ReachabilityRole::Infrastructure {
            return Err(anyhow!(
                "outbound-only peers cannot run infrastructure services"
            ));
        }
        if let Some(tor) = &self.tor_socks5 {
            tor.validate()?;
            if !self.outbound_only {
                return Err(anyhow!("tor_socks5 requires outbound_only = true"));
            }
            if self.role == ReachabilityRole::Infrastructure {
                return Err(anyhow!(
                    "tor_socks5 peers cannot run infrastructure services"
                ));
            }
        }
        if self.role == ReachabilityRole::Peer
            && (self.relay_server.is_some()
                || self.autonat_server
                || self.rendezvous_server.is_some())
        {
            return Err(anyhow!(
                "ordinary peers cannot enable reachability server roles"
            ));
        }
        if self.dcutr && (!self.relay_client || !self.identify) {
            return Err(anyhow!("DCUtR requires relay-client and identify support"));
        }
        if self.autonat_client && !self.identify {
            return Err(anyhow!("AutoNAT client requires identify support"));
        }
        if let Some(limits) = &self.relay_server {
            limits.validate()?;
        }
        if let Some(limits) = &self.rendezvous_server {
            limits.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReachabilityPath {
    Unknown,
    Direct,
    Relayed,
    Dcutr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatReachability {
    Unknown,
    Public,
    Private,
}

/// Live observed transport metrics for a connected peer, derived strictly from
/// libp2p connection paths and `/ipfs/ping/1.0.0` round-trip measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerTransportMetrics {
    pub path: ReachabilityPath,
    pub rtt_ms: Option<u64>,
}

const MAX_TRACKED_PEER_METRICS: usize = 2_048;
const MAX_RECORDED_RTT_MS: u64 = 60_000;

fn path_rank(path: ReachabilityPath) -> u8 {
    match path {
        ReachabilityPath::Direct => 3,
        ReachabilityPath::Dcutr => 2,
        ReachabilityPath::Relayed => 1,
        ReachabilityPath::Unknown => 0,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReachabilityConnection {
    pub peer_id: PeerId,
    pub path: ReachabilityPath,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReachabilitySnapshot {
    pub role: ReachabilityRole,
    pub outbound_only: bool,
    pub tor_socks5_active: bool,
    pub active_path: ReachabilityPath,
    pub nat: NatReachability,
    pub listen_addresses: Vec<Multiaddr>,
    pub observed_addresses: Vec<Multiaddr>,
    pub external_addresses: Vec<Multiaddr>,
    pub connections: Vec<ReachabilityConnection>,
    /// Peers with at least one direct connection whose remote address is on a
    /// private network: a LAN, link-local, loopback or CGNAT/overlay address.
    /// Relayed connections never count.
    pub local_network_peers: Vec<PeerId>,
}

/// A peer's currently known direct LAN routes from mDNS discovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NearbyMdnsPeer {
    pub peer_id: PeerId,
    pub addresses: Vec<Multiaddr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RendezvousPeer {
    pub namespace: String,
    pub peer_id: PeerId,
    pub addresses: Vec<Multiaddr>,
    pub ttl_seconds: u64,
}

/// Dedicated, bounded routes restored from verified public rendezvous
/// records. Unlike Kademlia buckets and protocol address LRUs this does not
/// evict a known provider merely because many peers share a bucket. It has
/// no protocols, listener or publication behavior of its own.
#[derive(Default)]
struct PublicSeedRoutes {
    addresses: HashMap<PeerId, Vec<Multiaddr>>,
}

impl NetworkBehaviour for PublicSeedRoutes {
    type ConnectionHandler = libp2p::swarm::dummy::ConnectionHandler;
    type ToSwarm = std::convert::Infallible;

    fn handle_pending_outbound_connection(
        &mut self,
        _: ConnectionId,
        peer: Option<PeerId>,
        _: &[Multiaddr],
        _: libp2p::core::Endpoint,
    ) -> Result<Vec<Multiaddr>, libp2p::swarm::ConnectionDenied> {
        Ok(peer
            .and_then(|peer| self.addresses.get(&peer).cloned())
            .unwrap_or_default())
    }

    fn handle_established_inbound_connection(
        &mut self,
        _: ConnectionId,
        _: PeerId,
        _: &Multiaddr,
        _: &Multiaddr,
    ) -> Result<libp2p::swarm::THandler<Self>, libp2p::swarm::ConnectionDenied> {
        Ok(libp2p::swarm::dummy::ConnectionHandler)
    }

    fn handle_established_outbound_connection(
        &mut self,
        _: ConnectionId,
        _: PeerId,
        _: &Multiaddr,
        _: libp2p::core::Endpoint,
        _: libp2p::core::transport::PortUse,
    ) -> Result<libp2p::swarm::THandler<Self>, libp2p::swarm::ConnectionDenied> {
        Ok(libp2p::swarm::dummy::ConnectionHandler)
    }

    fn on_connection_handler_event(
        &mut self,
        _: PeerId,
        _: ConnectionId,
        event: libp2p::swarm::THandlerOutEvent<Self>,
    ) {
        match event {}
    }

    fn on_swarm_event(&mut self, _: libp2p::swarm::behaviour::FromSwarm<'_>) {}

    fn poll(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<libp2p::swarm::ToSwarm<Self::ToSwarm, libp2p::swarm::THandlerInEvent<Self>>>
    {
        std::task::Poll::Pending
    }
}

#[allow(
    unreachable_code,
    reason = "libp2p NetworkBehaviour derive emits unreachable arms for Infallible sub-behaviours on Rust 1.100+"
)]
mod combined_behaviour {
    use super::*;

    /// Combined network behaviour: Kademlia DHT + mDNS local discovery +
    /// JSON-coded request/response for JobOffer.
    #[derive(NetworkBehaviour)]
    pub(super) struct CombinedBehaviour {
        /// Hard swarm-level bounds apply before any application protocol is
        /// negotiated. This protects rendezvous/relay deployments as well as the
        /// LUCID-specific substreams below.
        pub(super) connection_limits: connection_limits::Behaviour,
        pub(super) blocked_peers: allow_block_list::Behaviour<allow_block_list::BlockedPeers>,
        pub(super) public_seed_routes: PublicSeedRoutes,
        pub(super) kademlia: KademliaBehaviour<MemoryStore>,
        pub(super) mdns: Toggle<mdns::tokio::Behaviour>,
        pub(super) relay_client: Toggle<relay::client::Behaviour>,
        pub(super) relay_server: Toggle<relay::Behaviour>,
        pub(super) dcutr: Toggle<dcutr::Behaviour>,
        pub(super) identify: Toggle<identify::Behaviour>,
        pub(super) ping: ping::Behaviour,
        pub(super) autonat_client: Toggle<autonat::v2::client::Behaviour>,
        pub(super) autonat_server: Toggle<autonat::v2::server::Behaviour>,
        pub(super) rendezvous_client: Toggle<rendezvous::client::Behaviour>,
        pub(super) rendezvous_server: Toggle<BoundedRendezvousServer>,
        pub(super) job_offer: json::Behaviour<JobOffer, JobResponse>,
        /// LUCID M5 peer-relay request/response. CBOR-encoded so the binary
        /// payload (bincode `SignedManifest<JobSpec>` / `Vec<JobEvent>`) doesn't
        /// suffer the 4-5× blow-up JSON's u8 arrays cause.
        pub(super) job_relay: cbor::Behaviour<JobRelayRequest, JobRelayResponse>,
        /// Distinct v2 bidirectional substreams. The behaviour only negotiates
        /// and opens streams; Phase's bounded frame codec and state machine live
        /// in this module and `protocol.rs`.
        pub(super) job_relay_stream: libp2p_stream::Behaviour,
    }
}

use combined_behaviour::{CombinedBehaviour, CombinedBehaviourEvent};

/// Discovery configuration.
#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    /// Listen address (e.g., `"/ip4/0.0.0.0/tcp/0"`).
    pub listen_addr: String,

    /// Bootstrap peers to connect to.
    pub bootstrap_peers: Vec<String>,

    /// Local peer capabilities.
    pub capabilities: PeerCapabilities,

    /// Persistent node identity. When `Some`, the libp2p peer-id and the
    /// node's receipt-signing key both derive from this keypair, so the
    /// peer-id is stable across restarts. When `None`, a fresh keypair is
    /// generated (matches the legacy ephemeral behaviour and is appropriate
    /// for tests that don't care about identity continuity).
    pub identity: Option<NodeIdentity>,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            listen_addr: "/ip4/0.0.0.0/tcp/0".to_string(),
            bootstrap_peers: Vec::new(),
            capabilities: PeerCapabilities::default(),
            identity: None,
        }
    }
}

/// Commands the public `Discovery` handle sends to the background driver task.
enum Command {
    Listen {
        addr: String,
        reply: oneshot::Sender<Result<()>>,
    },
    ListenAddrs {
        reply: oneshot::Sender<Vec<Multiaddr>>,
    },
    ReachabilitySnapshot {
        reply: oneshot::Sender<ReachabilitySnapshot>,
    },
    NearbyMdnsPeers {
        reply: oneshot::Sender<Vec<NearbyMdnsPeer>>,
    },
    #[cfg(test)]
    InspectDriver(Box<dyn FnOnce(&mut Driver) + Send>),
    AddExternalAddress {
        address: Multiaddr,
        reply: oneshot::Sender<Result<()>>,
    },
    RendezvousRegister {
        rendezvous_node: PeerId,
        namespace: rendezvous::Namespace,
        ttl_seconds: Option<u64>,
        reply: oneshot::Sender<Result<()>>,
    },
    RendezvousUnregister {
        rendezvous_node: PeerId,
        namespace: rendezvous::Namespace,
        reply: oneshot::Sender<Result<()>>,
    },
    RendezvousDiscover {
        rendezvous_node: PeerId,
        namespace: Option<rendezvous::Namespace>,
        limit: u64,
        reply: oneshot::Sender<Result<Vec<RendezvousPeer>>>,
    },
    Bootstrap {
        reply: oneshot::Sender<Result<()>>,
    },
    Dial {
        addr: String,
        reply: oneshot::Sender<Result<()>>,
    },
    SeedPairPeerAddresses {
        peer: PeerId,
        addresses: Vec<Multiaddr>,
        reply: oneshot::Sender<Result<()>>,
    },
    SeedPublicPeerAddresses {
        addresses: Vec<(PeerId, Multiaddr)>,
        reply: oneshot::Sender<Result<()>>,
    },
    PreparePublicRelay {
        peer: PeerId,
        reply: oneshot::Sender<(Vec<PeerId>, bool)>,
    },
    AdvertiseCapabilities {
        reply: oneshot::Sender<Result<()>>,
    },
    DiscoverPeers {
        arch: String,
        kind_label: String,
        reply: oneshot::Sender<Result<()>>,
    },
    PublishKadRecord {
        key: Vec<u8>,
        value: Vec<u8>,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Look up records published under `key` on the Kademlia DHT.
    ///
    /// The driver issues a `get_record` query and accumulates every
    /// peer-supplied value until libp2p reports the query as complete
    /// (`step.last == true`). Duplicate raw payloads are de-duplicated by
    /// the driver — callers see at most one entry per distinct value.
    GetKadRecord {
        key: Vec<u8>,
        reply: oneshot::Sender<Result<Vec<Vec<u8>>>>,
    },
    StartProvidingKey {
        key: Vec<u8>,
        reply: oneshot::Sender<Result<()>>,
    },
    GetProviderPeers {
        key: Vec<u8>,
        reply: oneshot::Sender<Result<Vec<PeerId>>>,
    },
    SendJobOffer {
        peer: PeerId,
        offer: JobOffer,
        reply: oneshot::Sender<Result<JobResponse>>,
    },
    /// Evaluate a JobOffer against local capabilities. Same logic as the
    /// receive-side handler, exposed so tests can drive the rejection
    /// contract without round-tripping through libp2p.
    EvaluateOffer {
        offer: JobOffer,
        reply: oneshot::Sender<JobResponse>,
    },
    /// LUCID M5: ship a `JobRelayRequest` to `peer` over the relay
    /// protocol and await the `JobRelayResponse`. The serving peer's
    /// inbound handler is whoever registered via `SetJobRelayHandler`.
    SendJobRelay {
        peer: PeerId,
        request: JobRelayRequest,
        reply: oneshot::Sender<Result<JobRelayResponse>>,
    },
    /// LUCID M5: install (or replace) the callback that serves inbound
    /// `JobRelayRequest`s. The default — no handler — refuses every
    /// inbound relay request with a structured "no handler" reason so a
    /// daemon that never wired one in fails closed.
    SetJobRelayHandler {
        handler: Option<JobRelayHandler>,
    },
}

/// Peer discovery service. Owns no swarm directly — instead holds a handle
/// to the background driver task that does.
pub struct Discovery {
    local_peer_id: PeerId,
    signing_key: SigningKey,
    capabilities: PeerCapabilities,
    cmd_tx: mpsc::Sender<Command>,
    public_consumer_only: bool,
    mdns_enabled: bool,
    /// Prototype for outbound substream negotiation. `Control` is `Clone`;
    /// every outbound open takes its own clone so negotiation with one slow
    /// or dead peer never serializes opens to other peers. Each clone gets a
    /// guaranteed slot in libp2p-stream's per-peer channel and is dropped as
    /// soon as its substream is negotiated, so buffering stays bounded by the
    /// number of concurrent callers.
    job_relay_stream_control: libp2p_stream::Control,
    job_relay_stream_handler: Arc<RwLock<Option<JobRelayStreamHandler>>>,
    blob_stream_handler: Arc<RwLock<Option<BlobStreamHandler>>>,
    blob_transfer_handler: Arc<RwLock<Option<BlobTransferHandler>>>,
    /// Notified once per connection, after the first Identify on it has
    /// been processed. `None` → no callback.
    peer_connect_handler: Arc<std::sync::RwLock<Option<PeerConnectHandler>>>,
    shard_stage_handler: Arc<RwLock<Option<ShardStageHandler>>>,
    pair_handler: Arc<RwLock<Option<PairHandler>>>,
    shard_rpc_handler: Arc<RwLock<Option<ShardRpcHandler>>>,
    shard_rpc_dedup_handler: Arc<RwLock<Option<ShardRpcHandler>>>,
    shard_rpc_leased_handler: Arc<RwLock<Option<ShardRpcHandler>>>,
    /// Bumped whenever the shard-rpc handler is replaced or cleared. Every
    /// inbound session watches it, so withdrawing the handler tears down the
    /// sessions it admitted; dropping `Discovery` closes the channel and has
    /// the same effect.
    shard_rpc_generation: tokio::sync::watch::Sender<u64>,
    shard_rpc_dedup_generation: tokio::sync::watch::Sender<u64>,
    shard_rpc_leased_generation: tokio::sync::watch::Sender<u64>,
    outbound_shard_rpc_sessions: Arc<Semaphore>,
    capacity_offer_handler: Arc<RwLock<Option<CapacityOfferHandler>>>,
    outbound_capacity_offers: Arc<Semaphore>,
    shard_hydrate_handler: Arc<RwLock<Option<ShardHydrateHandler>>>,
    outbound_shard_hydrate: Arc<Semaphore>,
    peer_transport_metrics: Arc<RwLock<HashMap<PeerId, PeerTransportMetrics>>>,
    #[cfg(test)]
    shard_rpc_sessions: Arc<InboundStreamAdmission>,
    /// A cancellation signal also stops detached outbound stream pumps.
    shutdown_signal: tokio::sync::watch::Sender<bool>,
    outbound_stream_tasks: tokio::sync::Mutex<tokio::task::JoinSet<()>>,
    /// The mutex makes concurrent shutdown calls idempotent and lets each
    /// caller await actual swarm teardown, even while other Arc handles exist.
    driver: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Discovery {
    /// Create a new discovery service. Spawns the background swarm-driver task.
    pub fn new(config: DiscoveryConfig) -> Result<Self> {
        Self::new_with_reachability(config, ReachabilityConfig::default())
    }

    /// Create a discovery service with explicit Reachability Plane roles.
    /// Ordinary callers should use [`Self::new`], whose defaults enable client
    /// traversal features without exposing relay, AutoNAT, or rendezvous
    /// servers.
    pub fn new_with_reachability(
        config: DiscoveryConfig,
        reachability: ReachabilityConfig,
    ) -> Result<Self> {
        reachability.validate()?;

        // Resolve node identity. If the caller provided a persistent one,
        // use it; otherwise fall back to a freshly generated ephemeral
        // identity (legacy behaviour). The libp2p peer-id and the receipt
        // signing key are both derived from this same 32-byte Ed25519
        // secret, so they always agree.
        let node_identity = config
            .identity
            .clone()
            .unwrap_or_else(NodeIdentity::generate);

        let signing_key = node_identity.signing_key().clone();
        let secret_bytes = signing_key.to_bytes();
        let mut secret_for_libp2p = secret_bytes;
        let keypair = Keypair::ed25519_from_bytes(&mut secret_for_libp2p)
            .context("Failed to derive libp2p keypair from node identity")?;
        let local_peer_id = PeerId::from(keypair.public());

        if !reachability.public_consumer_only {
            info!("Local peer ID: {}", local_peer_id);
            info!(
                "Node public key: {}",
                hex::encode(signing_key.verifying_key().to_bytes())
            );
        }

        // Create Kademlia behaviour. libp2p-kad 0.48 defaults new nodes to
        // `Mode::Client`, which means they CAN issue queries but won't
        // SERVE them — `GetRecord` requests to a client-mode peer fail
        // with "protocol not supported". For our small-network use (mDNS
        // discovery on a LAN, no global DHT bootstrap), we always want to
        // be a server so other peers can resolve our advertised records.
        let store = MemoryStore::new(local_peer_id);
        let kad_behaviour = {
            let mut config = libp2p::kad::Config::default();
            config.set_kbucket_inserts(BucketInserts::Manual);
            // Filter inbound writes so a remote peer replicating a stale or
            // shorter-TTL copy of a key we locally published can never
            // overwrite or expire our authoritative local record.
            config.set_record_filtering(StoreInserts::FilterBoth);
            if reachability.public_consumer_only {
                config
                    .set_replication_interval(None)
                    .set_publication_interval(None)
                    .set_provider_publication_interval(None)
                    .set_periodic_bootstrap_interval(None)
                    .set_caching(Caching::Disabled);
            }
            let mut k = KademliaBehaviour::with_config(local_peer_id, store, config);
            k.set_mode(Some(if reachability.public_consumer_only {
                KademliaMode::Client
            } else {
                KademliaMode::Server
            }));
            k
        };

        let build_behaviour = |key: &Keypair,
                               relay_client: relay::client::Behaviour|
         -> std::result::Result<
            CombinedBehaviour,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            // Create mDNS behaviour for local network discovery.
            let mdns_behaviour = if !reachability.mdns_enabled
                || reachability.outbound_only
                || reachability.tor_socks5.is_some()
            {
                None
            } else {
                Some(mdns::tokio::Behaviour::new(
                    mdns::Config::default(),
                    key.public().to_peer_id(),
                )?)
            };

            // JSON-coded request/response for JobOffer. SEC-06: cap both
            // directions — a JobOffer is a small fixed-shape struct, so an
            // oversized frame is always abuse. The size maxima live on the
            // codec; `with_codec` installs the configured one.
            let offer_codec = json::codec::Codec::<JobOffer, JobResponse>::default()
                .set_request_size_maximum(OFFER_MAX_BYTES as u64)
                .set_response_size_maximum(OFFER_MAX_BYTES as u64);
            let protocol_support = if reachability.public_consumer_only {
                ProtocolSupport::Outbound
            } else {
                ProtocolSupport::Full
            };
            let job_offer = json::Behaviour::<JobOffer, JobResponse>::with_codec(
                offer_codec,
                [(
                    StreamProtocol::new(JOB_OFFER_PROTOCOL),
                    protocol_support.clone(),
                )],
                request_response::Config::default(),
            );

            // CBOR-coded request/response for the LUCID M5 job relay.
            // The default per-request timeout is generous enough for a
            // batch-shaped inference response (we set a wall-clock cap
            // on the requesting side anyway). SEC-06: cap request and
            // response sizes so an oversized frame is rejected at the
            // codec (`io.take(max)`) before it is ever buffered/parsed.
            let relay_codec = cbor::codec::Codec::<JobRelayRequest, JobRelayResponse>::default()
                .set_request_size_maximum(RELAY_MAX_REQUEST_BYTES as u64)
                .set_response_size_maximum(RELAY_MAX_RESPONSE_BYTES as u64);
            let job_relay = cbor::Behaviour::<JobRelayRequest, JobRelayResponse>::with_codec(
                relay_codec,
                [(StreamProtocol::new(JOB_RELAY_PROTOCOL), protocol_support)],
                request_response::Config::default()
                    .with_request_timeout(Duration::from_secs(5 * 60)),
            );
            let job_relay_stream = libp2p_stream::Behaviour::new();

            let tor_active = reachability.tor_socks5.is_some();
            let relay_client = reachability.relay_client.then_some(relay_client).into();
            let relay_server = reachability
                .relay_server
                .as_ref()
                .map(|limits| relay::Behaviour::new(local_peer_id, limits.to_libp2p_config()))
                .into();
            let dcutr = (reachability.dcutr && !reachability.outbound_only && !tor_active)
                .then(|| dcutr::Behaviour::new(local_peer_id))
                .into();
            let identify = reachability
                .identify
                .then(|| {
                    identify::Behaviour::new(
                        identify::Config::new_with_signed_peer_record(
                            IDENTIFY_PROTOCOL.to_string(),
                            key,
                        )
                        .with_agent_version(format!("phase-net/{}", env!("CARGO_PKG_VERSION")))
                        .with_push_listen_addr_updates(!tor_active),
                    )
                })
                .into();
            let autonat_client =
                (reachability.autonat_client && !reachability.outbound_only && !tor_active)
                    .then(autonat::v2::client::Behaviour::default)
                    .into();
            let autonat_server = reachability
                .autonat_server
                .then(autonat::v2::server::Behaviour::default)
                .into();
            let rendezvous_client = reachability
                .rendezvous_client
                .then(|| rendezvous::client::Behaviour::new(key.clone()))
                .into();
            let rendezvous_server = reachability
                .rendezvous_server
                .as_ref()
                .map(BoundedRendezvousServer::new)
                .into();

            let conn_limits = match reachability.role {
                ReachabilityRole::Infrastructure => connection_limits::ConnectionLimits::default()
                    .with_max_pending_incoming(Some(128))
                    .with_max_pending_outgoing(Some(64))
                    .with_max_established_incoming(Some(1_024))
                    .with_max_established_outgoing(Some(256))
                    .with_max_established_per_peer(Some(8))
                    .with_max_established(Some(1_280)),
                ReachabilityRole::Peer => connection_limits::ConnectionLimits::default()
                    .with_max_pending_incoming(Some(32))
                    .with_max_pending_outgoing(Some(32))
                    .with_max_established_incoming(Some(128))
                    .with_max_established_outgoing(Some(128))
                    .with_max_established_per_peer(Some(4))
                    .with_max_established(Some(256)),
            };

            let mut blocked_peers = allow_block_list::Behaviour::default();
            if let Some(peer) = reachability.public_consumer_excluded_peer {
                blocked_peers.block_peer(peer);
            }
            Ok(CombinedBehaviour {
                connection_limits: connection_limits::Behaviour::new(conn_limits),
                blocked_peers,
                public_seed_routes: PublicSeedRoutes::default(),
                kademlia: kad_behaviour,
                mdns: mdns_behaviour.into(),
                relay_client,
                relay_server,
                dcutr,
                identify,
                ping: ping::Behaviour::new(
                    ping::Config::new()
                        .with_interval(Duration::from_secs(15))
                        .with_timeout(Duration::from_secs(15)),
                ),
                autonat_client,
                autonat_server,
                rendezvous_client,
                rendezvous_server,
                job_offer,
                job_relay,
                job_relay_stream,
            })
        };

        // Build swarm with tokio executor. When `tor_socks5` is configured,
        // direct TCP and QUIC transports are NOT registered at all — every
        // dial physically goes through the configured local SOCKS5 proxy or
        // fails closed.
        let mut swarm = if let Some(tor_cfg) = reachability.tor_socks5.clone() {
            use libp2p::core::Transport as _;
            let noise = libp2p::noise::Config::new(&keypair)?;
            SwarmBuilder::with_existing_identity(keypair)
                .with_tokio()
                .with_other_transport(|key| {
                    let base = Socks5TorTransport::new(tor_cfg, key.public().to_peer_id());
                    base.upgrade(libp2p::core::upgrade::Version::V1Lazy)
                        .authenticate(noise)
                        .multiplex(libp2p::yamux::Config::default())
                })?
                .with_relay_client(libp2p::noise::Config::new, libp2p::yamux::Config::default)?
                .with_behaviour(build_behaviour)?
                .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(60)))
                .build()
        } else {
            SwarmBuilder::with_existing_identity(keypair)
                .with_tokio()
                .with_tcp(
                    libp2p::tcp::Config::default().nodelay(true),
                    libp2p::noise::Config::new,
                    libp2p::yamux::Config::default,
                )?
                .with_quic()
                .with_relay_client(libp2p::noise::Config::new, libp2p::yamux::Config::default)?
                .with_behaviour(build_behaviour)?
                .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(60)))
                .build()
        };

        // Register inbound protocols on serving-capable swarms only.
        // The handler itself is replaceable at runtime through the shared
        // slot; accepting substreams never blocks swarm polling.
        let mdns_enabled = swarm.behaviour().mdns.is_enabled();
        let mut job_relay_stream_control = swarm.behaviour().job_relay_stream.new_control();
        let pair_handler = Arc::new(RwLock::new(None));
        let capacity_offer_handler: Arc<RwLock<Option<CapacityOfferHandler>>> =
            Arc::new(RwLock::new(None));
        let shard_hydrate_handler: Arc<RwLock<Option<ShardHydrateHandler>>> =
            Arc::new(RwLock::new(None));
        let job_relay_stream_handler: Arc<RwLock<Option<JobRelayStreamHandler>>> =
            Arc::new(RwLock::new(None));
        let blob_stream_handler: Arc<RwLock<Option<BlobStreamHandler>>> =
            Arc::new(RwLock::new(None));
        let blob_transfer_handler: Arc<RwLock<Option<BlobTransferHandler>>> =
            Arc::new(RwLock::new(None));
        let peer_connect_handler: Arc<std::sync::RwLock<Option<PeerConnectHandler>>> =
            Arc::new(std::sync::RwLock::new(None));
        let shard_stage_handler: Arc<RwLock<Option<ShardStageHandler>>> =
            Arc::new(RwLock::new(None));
        let shard_rpc_handler: Arc<RwLock<Option<ShardRpcHandler>>> = Arc::new(RwLock::new(None));
        let (shard_rpc_generation, shard_rpc_generation_rx) = tokio::sync::watch::channel(0_u64);
        let shard_rpc_dedup_handler: Arc<RwLock<Option<ShardRpcHandler>>> =
            Arc::new(RwLock::new(None));
        let (shard_rpc_dedup_generation, shard_rpc_dedup_generation_rx) =
            tokio::sync::watch::channel(0_u64);
        let shard_rpc_leased_handler: Arc<RwLock<Option<ShardRpcHandler>>> =
            Arc::new(RwLock::new(None));
        let (shard_rpc_leased_generation, shard_rpc_leased_generation_rx) =
            tokio::sync::watch::channel(0_u64);
        let shard_rpc_sessions = InboundStreamAdmission::new(
            MAX_INBOUND_SHARD_RPC_SESSIONS,
            MAX_INBOUND_SHARD_RPC_SESSIONS_PER_PEER,
        );
        let mut incoming_tasks = tokio::task::JoinSet::new();
        if !reachability.public_consumer_only {
            let incoming_job_relay_streams = job_relay_stream_control
                .accept(StreamProtocol::new(JOB_RELAY_STREAM_PROTOCOL))
                .context("register live relay stream protocol")?;
            let incoming_blob_streams = job_relay_stream_control
                .accept(StreamProtocol::new(BLOB_STREAM_PROTOCOL))
                .context("register blob stream protocol")?;
            let incoming_shard_stage_streams = job_relay_stream_control
                .accept(StreamProtocol::new(SHARD_STAGE_PROTOCOL))
                .context("register shard stage protocol")?;
            let incoming_shard_rpc_streams = job_relay_stream_control
                .accept(StreamProtocol::new(SHARD_RPC_PROTOCOL))
                .context("register shard rpc protocol")?;
            let incoming_pair_streams = job_relay_stream_control
                .accept(StreamProtocol::new(PAIR_PROTOCOL))
                .context("register pairing stream protocol")?;
            let incoming_shard_rpc_dedup_streams = job_relay_stream_control
                .accept(StreamProtocol::new(SHARD_RPC_DEDUP_PROTOCOL))
                .context("register shard rpc dedup protocol")?;
            let incoming_shard_rpc_leased_streams = job_relay_stream_control
                .accept(StreamProtocol::new(SHARD_RPC_LEASED_PROTOCOL))
                .context("register leased shard rpc protocol")?;
            let incoming_capacity_offer_streams = job_relay_stream_control
                .accept(StreamProtocol::new(CAPACITY_OFFER_PROTOCOL))
                .context("register capacity offer protocol")?;
            let incoming_shard_hydrate_streams = job_relay_stream_control
                .accept(StreamProtocol::new(SHARD_HYDRATE_PROTOCOL))
                .context("register shard hydrate protocol")?;
            incoming_tasks.spawn(run_incoming_pair_streams(
                incoming_pair_streams,
                pair_handler.clone(),
            ));
            incoming_tasks.spawn(run_incoming_capacity_offer_streams(
                incoming_capacity_offer_streams,
                capacity_offer_handler.clone(),
                InboundStreamAdmission::new(
                    MAX_INBOUND_CAPACITY_OFFERS,
                    MAX_INBOUND_CAPACITY_OFFERS_PER_PEER,
                ),
                CapacityOfferRateLimiter::new(CAPACITY_OFFER_MIN_INTERVAL),
            ));
            incoming_tasks.spawn(run_incoming_shard_hydrate_streams(
                incoming_shard_hydrate_streams,
                shard_hydrate_handler.clone(),
                InboundStreamAdmission::new(
                    MAX_INBOUND_SHARD_HYDRATE,
                    MAX_INBOUND_SHARD_HYDRATE_PER_PEER,
                ),
            ));
            let inbound_stream_admission =
                InboundStreamAdmission::new(MAX_INBOUND_STREAM_TASKS, MAX_INBOUND_STREAMS_PER_PEER);
            incoming_tasks.spawn(run_incoming_job_relay_streams(
                incoming_job_relay_streams,
                job_relay_stream_handler.clone(),
                inbound_stream_admission.clone(),
            ));
            incoming_tasks.spawn(run_incoming_blob_streams(
                incoming_blob_streams,
                blob_stream_handler.clone(),
                blob_transfer_handler.clone(),
                inbound_stream_admission.clone(),
            ));
            incoming_tasks.spawn(run_incoming_shard_stage_streams(
                incoming_shard_stage_streams,
                shard_stage_handler.clone(),
                inbound_stream_admission,
            ));
            incoming_tasks.spawn(run_incoming_shard_rpc_streams(
                incoming_shard_rpc_streams,
                shard_rpc_handler.clone(),
                ShardRpcAdmissionPools {
                    handshakes: InboundStreamAdmission::new(
                        MAX_PENDING_SHARD_RPC_HANDSHAKES,
                        MAX_PENDING_SHARD_RPC_HANDSHAKES_PER_PEER,
                    ),
                    sessions: shard_rpc_sessions.clone(),
                },
                shard_rpc_generation_rx,
            ));
            incoming_tasks.spawn(run_incoming_shard_rpc_streams(
                incoming_shard_rpc_dedup_streams,
                shard_rpc_dedup_handler.clone(),
                ShardRpcAdmissionPools {
                    handshakes: InboundStreamAdmission::new(
                        MAX_PENDING_SHARD_RPC_HANDSHAKES,
                        MAX_PENDING_SHARD_RPC_HANDSHAKES_PER_PEER,
                    ),
                    sessions: shard_rpc_sessions.clone(),
                },
                shard_rpc_dedup_generation_rx,
            ));

            incoming_tasks.spawn(run_incoming_shard_rpc_streams(
                incoming_shard_rpc_leased_streams,
                shard_rpc_leased_handler.clone(),
                ShardRpcAdmissionPools {
                    handshakes: InboundStreamAdmission::new(
                        MAX_PENDING_SHARD_RPC_HANDSHAKES,
                        MAX_PENDING_SHARD_RPC_HANDSHAKES_PER_PEER,
                    ),
                    sessions: shard_rpc_sessions.clone(),
                },
                shard_rpc_leased_generation_rx,
            ));
        }

        // Wire up bootstrap peers. Format expected:
        //   /ip4/x.x.x.x/tcp/<port>/p2p/<peer-id>
        //   /dns4/host.example/tcp/<port>/p2p/<peer-id>
        //   /ip6/...
        // We extract the trailing /p2p/<id> component, add the address to
        // Kademlia's routing table so DHT queries can route to it, then
        // queue a dial so the connection establishes during driver startup.
        // An explicitly local bind or an entirely LAN bootstrap list opts
        // into LAN routes. Explicit bootstrap addresses stay usable even
        // when they are mixed with public seeds.
        let local_bootstrap = config
            .listen_addr
            .parse()
            .is_ok_and(|addr| is_local_bind(&addr))
            || (!config.bootstrap_peers.is_empty()
                && config
                    .bootstrap_peers
                    .iter()
                    .all(|raw| raw.parse().is_ok_and(|addr| is_local_bind(&addr))));
        let mut local_addresses = LocalKademliaAddresses::default();
        for peer_addr_str in &config.bootstrap_peers {
            match peer_addr_str.parse::<Multiaddr>() {
                Ok(addr) => {
                    let peer_id_opt = match addr.iter().last() {
                        Some(Protocol::P2p(peer_id)) => Some(peer_id),
                        _ => None,
                    };
                    match peer_id_opt {
                        Some(peer_id) => {
                            if Some(peer_id) == reachability.public_consumer_excluded_peer {
                                continue;
                            }
                            if let Some(tor) = &reachability.tor_socks5 {
                                if !is_allowed_tor_multiaddr(
                                    &addr,
                                    tor.allow_private_targets_for_tests,
                                ) {
                                    warn!(
                                        "Skipping non-Tor-safe bootstrap multiaddr in Tor mode: {}",
                                        addr
                                    );
                                    continue;
                                }
                            }
                            if is_kademlia_routable_addr(&addr, true) {
                                if !is_kademlia_routable_addr(&addr, false) {
                                    local_addresses.bootstrap.insert((peer_id, addr.clone()));
                                }
                                swarm
                                    .behaviour_mut()
                                    .kademlia
                                    .add_address(&peer_id, addr.clone());
                            }
                            match swarm.dial(addr.clone()) {
                                Ok(()) => info!("Dialing bootstrap peer: {}", addr),
                                Err(e) => warn!("Bootstrap dial failed: {}: {}", addr, e),
                            }
                        }
                        None => warn!("Bootstrap peer missing /p2p/ component: {}", addr),
                    }
                }
                Err(e) => warn!("Invalid bootstrap multiaddr {peer_addr_str:?}: {e}"),
            }
        }

        // Channel sized large enough for typical bursts (one command per
        // public method call). Backpressure here would mean the daemon is
        // calling Discovery faster than libp2p can keep up — fine to block.
        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>(32);

        let driver_caps = config.capabilities.clone();
        let driver_peer_id = local_peer_id;
        let driver_reachability = reachability.clone();
        let peer_transport_metrics: Arc<RwLock<HashMap<PeerId, PeerTransportMetrics>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let driver_metrics = Arc::clone(&peer_transport_metrics);
        let (shutdown_signal, shutdown_rx) = tokio::sync::watch::channel(false);
        let driver_peer_connect_handler = peer_connect_handler.clone();
        let driver = tokio::spawn(async move {
            Driver::run(
                swarm,
                cmd_rx,
                driver_caps,
                driver_peer_id,
                driver_reachability,
                local_bootstrap,
                local_addresses,
                driver_metrics,
                shutdown_rx,
                driver_peer_connect_handler,
            )
            .await;
            // The swarm owns the connection tasks; dropping it also
            // closes pending command replies. Do not leave acceptors alive
            // merely because the caller still holds a stream Control.
            incoming_tasks.shutdown().await;
        });

        Ok(Self {
            local_peer_id,
            signing_key,
            capabilities: config.capabilities,
            cmd_tx,
            public_consumer_only: reachability.public_consumer_only,
            mdns_enabled,
            job_relay_stream_control,
            job_relay_stream_handler,
            blob_stream_handler,
            blob_transfer_handler,
            peer_connect_handler,
            shard_stage_handler,
            pair_handler,
            shard_rpc_handler,
            shard_rpc_dedup_handler,
            shard_rpc_leased_handler,
            shard_rpc_generation,
            shard_rpc_dedup_generation,
            shard_rpc_leased_generation,
            outbound_shard_rpc_sessions: Arc::new(Semaphore::new(MAX_OUTBOUND_SHARD_RPC_SESSIONS)),
            capacity_offer_handler,
            outbound_capacity_offers: Arc::new(Semaphore::new(MAX_OUTBOUND_CAPACITY_OFFERS)),
            shard_hydrate_handler,
            outbound_shard_hydrate: Arc::new(Semaphore::new(MAX_OUTBOUND_SHARD_HYDRATE)),
            peer_transport_metrics,
            #[cfg(test)]
            shard_rpc_sessions,
            shutdown_signal,
            outbound_stream_tasks: tokio::sync::Mutex::new(tokio::task::JoinSet::new()),
            driver: tokio::sync::Mutex::new(Some(driver)),
        })
    }

    /// True until teardown is requested or the driver exits.
    pub fn is_active(&self) -> bool {
        !*self.shutdown_signal.borrow() && !self.cmd_tx.is_closed()
    }

    /// Stop the swarm and wait for its task and inbound acceptors to exit.
    /// Other Arc holders cannot keep this swarm running after shutdown.
    pub async fn shutdown(&self) {
        self.shutdown_signal.send_replace(true);
        let mut driver = self.driver.lock().await;
        if let Some(handle) = driver.as_mut() {
            let _ = handle.await;
        }
        *driver = None;
        self.outbound_stream_tasks.lock().await.shutdown().await;
    }

    /// Get the local libp2p peer ID.
    pub fn local_peer_id(&self) -> &PeerId {
        &self.local_peer_id
    }

    /// Get local advertised capabilities.
    pub fn capabilities(&self) -> &PeerCapabilities {
        &self.capabilities
    }

    /// Snapshot live transport path and smoothed libp2p ping RTT (ms) for
    /// currently connected peers. Zero extra network traffic.
    pub fn peer_transport_metrics(&self) -> HashMap<PeerId, PeerTransportMetrics> {
        self.peer_transport_metrics
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Node's Ed25519 verifying key, hex-encoded.
    pub fn public_key_hex(&self) -> String {
        hex::encode(self.signing_key.verifying_key().to_bytes())
    }

    /// Borrow the node's Ed25519 signing key.
    ///
    /// Used by the daemon to build a co-key'd ExecutionHandler (or, after
    /// M4, any Worker implementation) so receipts and the libp2p PeerId
    /// share one root identity.
    pub fn signing_key(&self) -> &SigningKey {
        &self.signing_key
    }

    /// Start listening on the configured address.
    ///
    /// Takes `&self` rather than `&mut self`: the swarm lives behind the
    /// internal driver task and is reached through a cloneable
    /// `mpsc::Sender`. That lets a single `Arc<Discovery>` be shared across
    /// the router (LUCID M5), the model registry's refresh task, and any
    /// HTTP handler without external locking.
    pub async fn listen(&self, addr: &str) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::Listen {
                addr: addr.to_string(),
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Return the concrete addresses currently bound by the swarm. This is
    /// especially useful after listening on port zero and avoids tests or
    /// operators guessing an ephemeral port from log output.
    pub async fn listen_addrs(&self) -> Result<Vec<Multiaddr>> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::ListenAddrs { reply: tx })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))
    }

    /// Snapshot the currently observed reachability state. Paths represent
    /// real established connections or successful DCUtR events; this method
    /// never infers traversal success merely from enabled configuration.
    pub async fn reachability_snapshot(&self) -> Result<ReachabilitySnapshot> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::ReachabilitySnapshot { reply: tx })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))
    }

    /// Whether `peer` is directly connected over a private network right now.
    /// See [`ReachabilitySnapshot::local_network_peers`].
    pub async fn is_on_local_network(&self, peer: &PeerId) -> bool {
        self.reachability_snapshot()
            .await
            .is_ok_and(|snapshot| snapshot.local_network_peers.contains(peer))
    }

    /// Whether the swarm has LAN multicast discovery enabled.
    pub fn mdns_enabled(&self) -> bool {
        self.mdns_enabled
    }

    /// Snapshot the current direct LAN routes learned through mDNS.
    pub async fn nearby_mdns_peers(&self) -> Result<Vec<NearbyMdnsPeer>> {
        if !self.mdns_enabled() {
            return Ok(Vec::new());
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::NearbyMdnsPeers { reply: tx })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))
    }

    /// Add an operator-verified external address. Unspecified, multicast,
    /// memory-only, and transport-less addresses are rejected before they can
    /// be advertised through identify or rendezvous.
    pub async fn add_external_address(&self, address: Multiaddr) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::AddExternalAddress { address, reply: tx })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Register this node's confirmed external addresses with a rendezvous
    /// server and wait for the signed registration acknowledgement.
    pub async fn register_rendezvous(
        &self,
        rendezvous_node: PeerId,
        namespace: &str,
        ttl_seconds: Option<u64>,
    ) -> Result<()> {
        let namespace = parse_rendezvous_namespace(namespace)?;
        if ttl_seconds
            .is_some_and(|ttl| !(rendezvous::MIN_TTL..=rendezvous::MAX_TTL).contains(&ttl))
        {
            return Err(anyhow!(
                "rendezvous TTL must be within {}..={} seconds",
                rendezvous::MIN_TTL,
                rendezvous::MAX_TTL
            ));
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::RendezvousRegister {
                rendezvous_node,
                namespace,
                ttl_seconds,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Best-effort withdrawal of a registration. The wire protocol has no
    /// acknowledgement for unregister, so success means queued locally only.
    pub async fn unregister_rendezvous(
        &self,
        rendezvous_node: PeerId,
        namespace: &str,
    ) -> Result<()> {
        let namespace = parse_rendezvous_namespace(namespace)?;
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::RendezvousUnregister {
                rendezvous_node,
                namespace,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Discover a bounded page of registrations from a rendezvous server.
    /// Returned addresses are protocol-signed by the registering peer; callers
    /// still decide which peer to dial.
    pub async fn discover_rendezvous(
        &self,
        rendezvous_node: PeerId,
        namespace: Option<&str>,
        limit: u64,
    ) -> Result<Vec<RendezvousPeer>> {
        if !(1..=MAX_RENDEZVOUS_DISCOVER_RESULTS).contains(&limit) {
            return Err(anyhow!(
                "rendezvous discover limit must be within 1..={MAX_RENDEZVOUS_DISCOVER_RESULTS}"
            ));
        }
        let namespace = namespace.map(parse_rendezvous_namespace).transpose()?;
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::RendezvousDiscover {
                rendezvous_node,
                namespace,
                limit,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Bootstrap the DHT.
    pub async fn bootstrap(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::Bootstrap { reply: tx })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Manually dial a peer by multiaddr. A pinned, already connected or
    /// currently dialing peer makes this an idempotent request.
    pub async fn dial_peer(&self, addr: &str) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::Dial {
                addr: addr.to_string(),
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Restore already verified rendezvous routes to a replacement dedicated
    /// consumer swarm. Does not dial peers or publish any records. The caller
    /// supplies only live routes from signed public rendezvous registrations.
    pub async fn seed_public_peer_addresses(
        &self,
        addresses: Vec<(PeerId, Multiaddr)>,
    ) -> Result<()> {
        // At most 16 relay pages × 16 verified publishers × 8 addresses.
        if addresses.len() > 2048 {
            return Err(anyhow!("public peer address seed exceeds capacity"));
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::SeedPublicPeerAddresses {
                addresses,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// A circuit dial can collide with a bootstrap control dial already in
    /// progress. Prepare the selected provider's relay control connection
    /// before opening its stream, within the existing negotiation deadline.
    async fn prepare_public_relay(
        &self,
        peer: PeerId,
        deadline: tokio::time::Instant,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::PreparePublicRelay { peer, reply: tx })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        let (relays, has_direct_route) = rx
            .await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?;
        if relays.is_empty() {
            return Ok(());
        }
        // A reachable direct route must not wait on an offline alternative.
        let wait_deadline = if has_direct_route {
            deadline.min(tokio::time::Instant::now() + Duration::from_secs(1))
        } else {
            deadline
        };
        let ready = tokio::time::timeout_at(wait_deadline, async {
            loop {
                let snapshot = self.reachability_snapshot().await?;
                if snapshot.connections.iter().any(|connection| {
                    relays.contains(&connection.peer_id)
                        && matches!(
                            connection.path,
                            ReachabilityPath::Direct | ReachabilityPath::Dcutr
                        )
                }) {
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        match ready {
            Ok(result) => result,
            Err(_) if has_direct_route => Ok(()),
            Err(_) => Err(anyhow!("public relay control connection timed out")),
        }
    }

    /// Advertise this node's capabilities on the DHT.
    pub async fn advertise_capabilities(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::AdvertiseCapabilities { reply: tx })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Discover peers advertising a given architecture + workload label.
    ///
    /// `kind_label` is the string form of the kind, e.g. `"wasm"` or
    /// `"inference"`. Pre-M2 this was a free-form runtime string like
    /// `"wasmtime"`; the workload-agnostic form is what M2 introduces.
    pub async fn discover_peers(&self, arch: &str, kind_label: &str) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::DiscoverPeers {
                arch: arch.to_string(),
                kind_label: kind_label.to_string(),
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Publish an opaque Kademlia record (key + value bytes).
    ///
    /// The daemon's `ManifestRecord` keys/values go through this entry
    /// point — phase-net deliberately does not depend on `ManifestRecord`
    /// (it lives in `daemon/src/provider/`) so the API is bytes-in,
    /// bytes-out. The boot manifest record shape stays daemon-side and is
    /// scheduled to move to `phase-artifact-server` in M6.
    pub async fn publish_kad_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<()> {
        validate_kad_record_key(&key)?;
        if value.is_empty() || value.len() > MAX_KAD_RECORD_VALUE_BYTES {
            return Err(anyhow!(
                "Kademlia record value must be within 1..={MAX_KAD_RECORD_VALUE_BYTES} bytes"
            ));
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::PublishKadRecord {
                key,
                value,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Look up records published under `key` on the Kademlia DHT.
    ///
    /// Issues a Kademlia `get_record` query and accumulates distinct
    /// peer-supplied values until completion, subject to the generic record,
    /// count, and aggregate-byte bounds above. Decoding (and signature
    /// verification, in the case of LUCID records) remains the caller's
    /// responsibility.
    ///
    /// Returns an empty `Vec` if no peer holds a record under `key` — that
    /// is *not* an error, just a normal "miss".
    pub async fn get_kad_record(&self, key: Vec<u8>) -> Result<Vec<Vec<u8>>> {
        validate_kad_record_key(&key)?;
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::GetKadRecord { key, reply: tx })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Advertise this peer as a provider for an opaque, bounded application
    /// key. Completion reflects the Kademlia operation, not an application
    /// trust or availability verdict.
    pub async fn start_providing_key(&self, key: Vec<u8>) -> Result<()> {
        validate_kad_record_key(&key)?;
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::StartProvidingKey { key, reply: tx })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Discover at most [`MAX_PROVIDER_PEERS_PER_QUERY`] distinct provider
    /// identities for an opaque application key. Callers must authenticate
    /// the application records served by those peers independently.
    pub async fn get_provider_peers(&self, key: Vec<u8>) -> Result<Vec<PeerId>> {
        validate_kad_record_key(&key)?;
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::GetProviderPeers { key, reply: tx })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Send a `JobOffer` to a peer over the libp2p request/response wire
    /// and await its `JobResponse`.
    ///
    /// This is the wire-level dispatch entry point — what the November
    /// 2025 MVP exposed as the local-only `handle_job_offer` helper now
    /// has a real over-the-network counterpart. The pre-M2 boundary test
    /// (`daemon/tests/boundary_libp2p_job.rs`) used the local helper; M2
    /// re-points it at this method.
    ///
    /// Returns an error if the peer is unreachable, the request times out,
    /// or the response fails to deserialize.
    pub async fn send_job_offer(&self, peer: PeerId, offer: JobOffer) -> Result<JobResponse> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::SendJobOffer {
                peer,
                offer,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Send a [`JobRelayRequest`] to `peer` over the `/phase/job-relay/1.0.0`
    /// protocol and await the [`JobRelayResponse`].
    ///
    /// Phase-net does not interpret the inner payload — it only ferries
    /// the bytes. The serving peer's inbound handler (registered via
    /// [`Discovery::set_job_relay_handler`]) is responsible for decoding
    /// the bincode `SignedManifest<JobSpec>`, executing it on a local
    /// worker, and re-encoding the result.
    pub async fn send_job_relay(
        &self,
        peer: PeerId,
        request: JobRelayRequest,
    ) -> Result<JobRelayResponse> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::SendJobRelay {
                peer,
                request,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        rx.await
            .map_err(|_| anyhow!("Discovery driver dropped reply"))?
    }

    /// Install (or replace) the inbound handler for the LUCID M5 job
    /// relay protocol. Pass `None` to fall back to the default
    /// "no handler installed" refusal — every inbound request comes back
    /// as `JobRelayResponse::Err`.
    pub async fn set_job_relay_handler(&self, handler: Option<JobRelayHandler>) -> Result<()> {
        self.cmd_tx
            .send(Command::SetJobRelayHandler { handler })
            .await
            .map_err(|_| anyhow!("Discovery driver shut down"))?;
        Ok(())
    }

    /// Open a distinct v2 live-relay substream and send its validated open
    /// envelope. The returned handle yields server frames as they arrive;
    /// it does not batch them or synthesize a stream after completion.
    pub async fn open_job_relay_stream(
        &self,
        peer: PeerId,
        open: JobRelayStreamOpen,
    ) -> Result<JobRelayLiveStream> {
        if !self.is_active() {
            return Err(anyhow!("Discovery driver shut down"));
        }
        let mut shutdown_rx = self.shutdown_signal.subscribe();
        let now_unix_ms = unix_time_ms();
        open.validate(now_unix_ms).map_err(anyhow::Error::new)?;
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(open.deadline_unix_ms.saturating_sub(now_unix_ms));
        let idle_timeout = Duration::from_millis(open.idle_timeout_ms);
        let negotiation_deadline = outbound_stream_negotiation_deadline(deadline);

        if self.public_consumer_only {
            tokio::select! {
                _ = async { let _ = shutdown_rx.wait_for(|stopped| *stopped).await; } => return Err(anyhow!("Discovery driver shut down")),
                prepared = tokio::time::timeout_at(negotiation_deadline, self.prepare_public_relay(peer, negotiation_deadline)) => {
                    prepared.map_err(|_| anyhow!("public relay control preparation timed out"))??;
                }
            }
        }

        let mut stream = tokio::select! {
            _ = async { let _ = shutdown_rx.wait_for(|stopped| *stopped).await; } => {
                return Err(anyhow!("Discovery driver shut down"));
            }
            stream = tokio::time::timeout_at(
                negotiation_deadline,
                open_outbound_stream(&self.job_relay_stream_control, peer, JOB_RELAY_STREAM_PROTOCOL),
            ) => stream,
        }
        .map_err(|_| anyhow!("live relay negotiation timed out"))?
        .map_err(|e| anyhow!("open live relay stream to {peer}: {e}"))?;

        tokio::select! {
            _ = async { let _ = shutdown_rx.wait_for(|stopped| *stopped).await; } => {
                return Err(anyhow!("Discovery driver shut down"));
            }
            written = tokio::time::timeout_at(
                negotiation_deadline,
                write_postcard_frame(&mut stream, &open, JOB_RELAY_STREAM_MAX_OPEN_BYTES + 1024),
            ) => written,
        }
        .map_err(|_| anyhow!("live relay open write timed out"))?
        .context("write live relay open envelope")?;

        let (reader, writer) = stream.split();
        let (frames_tx, frames_rx) = mpsc::channel(8);
        let (controls_tx, controls_rx) = mpsc::channel(4);
        let job_id = open.job_id;
        let mut tasks = self.outbound_stream_tasks.lock().await;
        if !self.is_active() {
            return Err(anyhow!("Discovery driver shut down"));
        }
        while tasks.try_join_next().is_some() {}
        tasks.spawn(drive_outbound_job_relay_stream(
            reader,
            writer,
            job_id,
            frames_tx,
            controls_rx,
            idle_timeout,
            deadline,
        ));

        Ok(JobRelayLiveStream {
            job_id,
            frames: frames_rx,
            controls: controls_tx,
        })
    }

    /// Install or clear the server callback for v2 live-relay substreams.
    /// With no handler, phase-net returns an explicit sequence-zero refusal.
    pub fn set_job_relay_stream_handler(
        &self,
        handler: Option<JobRelayStreamHandler>,
    ) -> Result<()> {
        let mut slot = self
            .job_relay_stream_handler
            .write()
            .map_err(|_| anyhow!("live relay handler lock poisoned"))?;
        *slot = handler;
        Ok(())
    }

    /// Open a workload-neutral, resumable content stream to `peer`.
    ///
    /// The request carries a fixed 32-byte content ID plus bounded opaque
    /// metadata. The returned handle yields validated frames immediately as
    /// they arrive and never buffers the complete object.
    pub async fn open_blob_stream(
        &self,
        peer: PeerId,
        request: BlobStreamRequest,
    ) -> Result<BlobStream> {
        let now = unix_time_ms();
        request.validate(now).map_err(anyhow::Error::new)?;
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(request.deadline_unix_ms.saturating_sub(now));
        let idle_timeout = Duration::from_millis(request.idle_timeout_ms);
        let negotiation_deadline = outbound_stream_negotiation_deadline(deadline);

        let mut stream = tokio::time::timeout_at(
            negotiation_deadline,
            open_outbound_stream(&self.job_relay_stream_control, peer, BLOB_STREAM_PROTOCOL),
        )
        .await
        .map_err(|_| anyhow!("blob stream negotiation timed out"))?
        .map_err(|error| anyhow!("open blob stream to {peer}: {error}"))?;

        tokio::time::timeout_at(
            negotiation_deadline,
            write_postcard_frame(&mut stream, &request, BLOB_STREAM_REQUEST_WIRE_MAX_BYTES),
        )
        .await
        .map_err(|_| anyhow!("blob stream request write timed out"))??;

        let content_id = request.content_id;
        let offset = request.offset;
        Ok(BlobStream {
            content_id,
            stream,
            validator: BlobStreamValidator::new(content_id, offset),
            idle_timeout,
            deadline,
            closed: false,
        })
    }

    /// Install or clear the inbound blob callback. With no handler, phase-net
    /// returns a bounded explicit rejection without consulting storage.
    pub fn set_blob_stream_handler(&self, handler: Option<BlobStreamHandler>) -> Result<()> {
        let mut slot = self
            .blob_stream_handler
            .write()
            .map_err(|_| anyhow!("blob stream handler lock poisoned"))?;
        *slot = handler;
        Ok(())
    }

    /// Install or clear the handler for transfers this node is making to
    /// specific peers. See [`BlobTransferHandler`].
    pub fn set_blob_transfer_handler(&self, handler: Option<BlobTransferHandler>) -> Result<()> {
        let mut slot = self
            .blob_transfer_handler
            .write()
            .map_err(|_| anyhow!("blob transfer handler lock poisoned"))?;
        *slot = handler;
        Ok(())
    }

    /// Install or clear the callback invoked once for each connection, after
    /// the first Identify on it is received and its permitted addresses are
    /// registered with Kademlia. Repeated Identifies on the same connection
    /// do not re-fire; every new connection fires once, also when an older
    /// connection to the same peer is still open. Connections already
    /// identified before the handler is installed are not reported. The
    /// callback runs on the swarm driver task, so it must return promptly; do
    /// real work on its own task.
    pub fn set_peer_connect_handler(&self, handler: Option<PeerConnectHandler>) -> Result<()> {
        let mut slot = self
            .peer_connect_handler
            .write()
            .map_err(|_| anyhow!("peer connect handler lock poisoned"))?;
        *slot = handler;
        Ok(())
    }

    /// Execute one bounded pipeline stage on `peer` over [`SHARD_STAGE_PROTOCOL`].
    pub async fn execute_shard_stage(
        &self,
        peer: PeerId,
        request: ShardStageRequest,
    ) -> Result<ShardStageResponse> {
        let now = unix_time_ms();
        request.validate(now).map_err(anyhow::Error::new)?;
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(request.deadline_unix_ms.saturating_sub(now));
        let idle_timeout = Duration::from_millis(request.idle_timeout_ms);
        let negotiation_deadline = outbound_stream_negotiation_deadline(deadline);

        let mut stream = tokio::time::timeout_at(
            negotiation_deadline,
            open_outbound_stream(&self.job_relay_stream_control, peer, SHARD_STAGE_PROTOCOL),
        )
        .await
        .map_err(|_| anyhow!("shard stage negotiation timed out"))?
        .map_err(|error| anyhow!("open shard stage stream to {peer}: {error}"))?;

        tokio::time::timeout_at(
            negotiation_deadline,
            write_postcard_frame(&mut stream, &request, SHARD_STAGE_REQUEST_WIRE_MAX_BYTES),
        )
        .await
        .map_err(|_| anyhow!("shard stage request write timed out"))??;

        let read_deadline = deadline.min(tokio::time::Instant::now() + idle_timeout);
        let response: ShardStageResponse = tokio::time::timeout_at(
            read_deadline,
            read_postcard_frame(&mut stream, SHARD_STAGE_RESPONSE_WIRE_MAX_BYTES),
        )
        .await
        .map_err(|_| anyhow!("shard stage response timed out"))??;
        let _ = stream.close().await;

        response
            .validate_for(request.session_id, request.stage_index)
            .map_err(anyhow::Error::new)?;
        Ok(response)
    }

    /// Install or clear the inbound pipeline-stage callback. With no handler,
    /// phase-net drops inbound stage streams fail-closed.
    pub fn set_shard_stage_handler(&self, handler: Option<ShardStageHandler>) -> Result<()> {
        let mut slot = self
            .shard_stage_handler
            .write()
            .map_err(|_| anyhow!("shard stage handler lock poisoned"))?;
        *slot = handler;
        Ok(())
    }

    /// Open an authorized opaque byte tunnel to `peer` over
    /// [`SHARD_RPC_PROTOCOL`].
    ///
    /// Returns only after the serving side has admitted the session; raw
    /// bytes never cross before that. A refusal surfaces as an error carrying
    /// the server's bounded reason. At most [`MAX_OUTBOUND_SHARD_RPC_SESSIONS`]
    /// tunnels (handshaking or spliced) exist at once.
    pub async fn open_shard_rpc_tunnel(
        &self,
        peer: PeerId,
        open: ShardRpcOpen,
    ) -> Result<ShardRpcTunnel> {
        self.open_shard_rpc_tunnel_on(peer, SHARD_RPC_PROTOCOL, open)
            .await
    }

    /// Open a wire-deduplicated shard-rpc tunnel over [`SHARD_RPC_DEDUP_PROTOCOL`].
    pub async fn open_shard_rpc_dedup_tunnel(
        &self,
        peer: PeerId,
        open: ShardRpcOpen,
    ) -> Result<ShardRpcTunnel> {
        self.open_shard_rpc_tunnel_on(peer, SHARD_RPC_DEDUP_PROTOCOL, open)
            .await
    }

    /// Open only a lease-bound service; deliberately no fallback to v1/v2.
    pub async fn open_shard_rpc_leased_tunnel(
        &self,
        peer: PeerId,
        open: ShardRpcOpen,
    ) -> Result<ShardRpcTunnel> {
        self.open_shard_rpc_tunnel_on(peer, SHARD_RPC_LEASED_PROTOCOL, open)
            .await
    }

    async fn open_shard_rpc_tunnel_on(
        &self,
        peer: PeerId,
        protocol: &'static str,
        open: ShardRpcOpen,
    ) -> Result<ShardRpcTunnel> {
        open.validate().map_err(anyhow::Error::new)?;
        let permit = self
            .outbound_shard_rpc_sessions
            .clone()
            .try_acquire_owned()
            .map_err(|_| anyhow!("outbound shard rpc session limit reached"))?;
        let negotiation_deadline =
            tokio::time::Instant::now() + OUTBOUND_STREAM_NEGOTIATION_TIMEOUT;

        let mut stream = tokio::time::timeout_at(
            negotiation_deadline,
            open_outbound_stream(&self.job_relay_stream_control, peer, protocol),
        )
        .await
        .map_err(|_| anyhow!("shard rpc negotiation timed out"))?
        .map_err(|error| anyhow!("open shard rpc stream to {peer}: {error}"))?;

        tokio::time::timeout_at(
            negotiation_deadline,
            write_postcard_frame(&mut stream, &open, SHARD_RPC_OPEN_WIRE_MAX_BYTES),
        )
        .await
        .map_err(|_| anyhow!("shard rpc open write timed out"))?
        .context("write shard rpc open")?;

        let decision: ShardRpcDecision = tokio::time::timeout(
            SHARD_RPC_ADMISSION_TIMEOUT + SHARD_RPC_HANDSHAKE_TIMEOUT,
            read_postcard_frame(&mut stream, SHARD_RPC_DECISION_WIRE_MAX_BYTES),
        )
        .await
        .map_err(|_| anyhow!("shard rpc admission decision timed out"))?
        .context("read shard rpc admission decision")?;
        decision
            .validate_for(open.session_id)
            .map_err(anyhow::Error::new)?;
        match decision.kind {
            ShardRpcDecisionKind::Accepted => Ok(ShardRpcTunnel {
                peer,
                session_id: open.session_id,
                stream,
                idle_timeout: Duration::from_millis(open.idle_timeout_ms),
                max_session: Duration::from_millis(open.max_session_ms),
                _permit: permit,
            }),
            ShardRpcDecisionKind::Rejected { reason } => {
                let _ = tokio::time::timeout(SHARD_RPC_TEARDOWN_TIMEOUT, stream.close()).await;
                Err(anyhow!("shard rpc tunnel rejected by {peer}: {reason}"))
            }
        }
    }

    /// Ask `peer` for a capacity offer over [`CAPACITY_OFFER_PROTOCOL`].
    ///
    /// `request` is the workload's opaque request (at most
    /// [`CAPACITY_OFFER_MAX_REQUEST_BYTES`]); the reply is the peer's opaque
    /// offer or its bounded refusal. The exchange is point-to-point over the
    /// authenticated connection and is never published. At most
    /// [`MAX_OUTBOUND_CAPACITY_OFFERS`] requests run at once.
    pub async fn request_capacity_offer(
        &self,
        peer: PeerId,
        request: Vec<u8>,
    ) -> Result<CapacityOfferReply> {
        let frame = CapacityOfferRequestFrame::new(request);
        frame.validate().map_err(anyhow::Error::new)?;
        let _permit = self
            .outbound_capacity_offers
            .clone()
            .try_acquire_owned()
            .map_err(|_| anyhow!("outbound capacity offer request limit reached"))?;
        let deadline = tokio::time::Instant::now() + CAPACITY_OFFER_REQUEST_TIMEOUT;

        let mut stream = tokio::time::timeout_at(
            deadline,
            open_outbound_stream(
                &self.job_relay_stream_control,
                peer,
                CAPACITY_OFFER_PROTOCOL,
            ),
        )
        .await
        .map_err(|_| anyhow!("capacity offer negotiation timed out"))?
        .map_err(|error| anyhow!("open capacity offer stream to {peer}: {error}"))?;

        tokio::time::timeout_at(
            deadline,
            write_postcard_frame(&mut stream, &frame, CAPACITY_OFFER_REQUEST_WIRE_MAX_BYTES),
        )
        .await
        .map_err(|_| anyhow!("capacity offer request write timed out"))?
        .context("write capacity offer request")?;
        let response: CapacityOfferResponseFrame = tokio::time::timeout_at(
            deadline,
            read_postcard_frame(&mut stream, CAPACITY_OFFER_MAX_FRAME_BYTES),
        )
        .await
        .map_err(|_| anyhow!("capacity offer response timed out"))?
        .context("read capacity offer response")?;
        response.validate().map_err(anyhow::Error::new)?;
        let _ = tokio::time::timeout(SHARD_RPC_TEARDOWN_TIMEOUT, stream.close()).await;
        Ok(match response.kind {
            CapacityOfferResponseKind::Offer { payload } => CapacityOfferReply::Offer(payload),
            CapacityOfferResponseKind::Refused { reason } => CapacityOfferReply::Refused(reason),
        })
    }

    /// Install or clear the inbound capacity-offer responder. With no
    /// handler, inbound requests are dropped before anything is read.
    pub fn set_capacity_offer_handler(&self, handler: Option<CapacityOfferHandler>) -> Result<()> {
        let mut slot = self
            .capacity_offer_handler
            .write()
            .map_err(|_| anyhow!("capacity offer handler lock poisoned"))?;
        *slot = handler;
        Ok(())
    }

    /// Open an authenticated pairing stream, optionally seeding dial routes.
    /// The deadline covers address registration, connection and negotiation.
    pub async fn open_pair_stream(
        &self,
        peer: PeerId,
        addrs: Vec<Multiaddr>,
    ) -> Result<libp2p::Stream> {
        tokio::time::timeout(OUTBOUND_STREAM_NEGOTIATION_TIMEOUT, async {
            if !addrs.is_empty() {
                let (tx, rx) = oneshot::channel();
                self.cmd_tx
                    .send(Command::SeedPairPeerAddresses {
                        peer,
                        addresses: addrs,
                        reply: tx,
                    })
                    .await
                    .map_err(|_| anyhow!("Discovery driver shut down"))?;
                rx.await.context("Discovery driver dropped reply")??;
            }
            open_outbound_stream(&self.job_relay_stream_control, peer, PAIR_PROTOCOL)
                .await
                .with_context(|| format!("open pairing stream to {peer}"))
        })
        .await
        .context("pairing stream negotiation timed out")?
    }

    /// Install or clear the callback for new inbound pairing streams.
    pub fn set_pair_handler(&self, handler: Option<PairHandler>) -> Result<()> {
        if self.public_consumer_only && handler.is_some() {
            return Err(anyhow!("dedicated public consumer cannot serve pairing"));
        }
        let mut slot = self
            .pair_handler
            .write()
            .map_err(|_| anyhow!("pairing handler lock poisoned"))?;
        *slot = handler;
        Ok(())
    }

    /// Install or clear the inbound shard-rpc admission callback. With no
    /// handler, inbound tunnels are dropped before any handshake. Replacing
    /// or clearing the handler also tears down every inbound session the
    /// previous handler admitted.
    pub fn set_shard_rpc_handler(&self, handler: Option<ShardRpcHandler>) -> Result<()> {
        let mut slot = self
            .shard_rpc_handler
            .write()
            .map_err(|_| anyhow!("shard rpc handler lock poisoned"))?;
        *slot = handler;
        self.shard_rpc_generation
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        Ok(())
    }

    /// Install or clear the inbound wire-dedup shard-rpc admission callback.
    pub fn set_shard_rpc_dedup_handler(&self, handler: Option<ShardRpcHandler>) -> Result<()> {
        let mut slot = self
            .shard_rpc_dedup_handler
            .write()
            .map_err(|_| anyhow!("shard rpc dedup handler lock poisoned"))?;
        *slot = handler;
        self.shard_rpc_dedup_generation
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        Ok(())
    }

    /// Install a lease-bound service handler independently of v1/v2.
    pub fn set_shard_rpc_leased_handler(&self, handler: Option<ShardRpcHandler>) -> Result<()> {
        let mut slot = self
            .shard_rpc_leased_handler
            .write()
            .map_err(|_| anyhow!("leased shard rpc handler lock poisoned"))?;
        *slot = handler;
        self.shard_rpc_leased_generation
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        Ok(())
    }

    /// Send a shard hydration control request (`Start`/`Poll`/`Cancel`) over
    /// [`SHARD_HYDRATE_PROTOCOL`].
    pub async fn request_shard_hydrate(
        &self,
        peer: PeerId,
        request: Vec<u8>,
    ) -> Result<ShardHydrateReply> {
        let frame = ShardHydrateRequestFrame::new(request);
        frame.validate().map_err(anyhow::Error::new)?;
        let _permit = self
            .outbound_shard_hydrate
            .clone()
            .try_acquire_owned()
            .map_err(|_| anyhow!("outbound shard hydrate request limit reached"))?;
        let deadline = tokio::time::Instant::now() + SHARD_HYDRATE_REQUEST_TIMEOUT;

        let mut stream = tokio::time::timeout_at(
            deadline,
            open_outbound_stream(&self.job_relay_stream_control, peer, SHARD_HYDRATE_PROTOCOL),
        )
        .await
        .map_err(|_| anyhow!("shard hydrate negotiation timed out"))?
        .map_err(|error| anyhow!("open shard hydrate stream to {peer}: {error}"))?;

        tokio::time::timeout_at(
            deadline,
            write_postcard_frame(&mut stream, &frame, SHARD_HYDRATE_MAX_REQUEST_FRAME_BYTES),
        )
        .await
        .map_err(|_| anyhow!("shard hydrate request write timed out"))?
        .context("write shard hydrate request")?;
        let response: ShardHydrateResponseFrame = tokio::time::timeout_at(
            deadline,
            read_postcard_frame(&mut stream, SHARD_HYDRATE_MAX_RESPONSE_FRAME_BYTES),
        )
        .await
        .map_err(|_| anyhow!("shard hydrate response timed out"))?
        .context("read shard hydrate response")?;
        response.validate().map_err(anyhow::Error::new)?;
        let _ = tokio::time::timeout(SHARD_RPC_TEARDOWN_TIMEOUT, stream.close()).await;
        Ok(match response.kind {
            ShardHydrateResponseKind::Ok { payload } => ShardHydrateReply::Ok(payload),
            ShardHydrateResponseKind::Refused { reason } => ShardHydrateReply::Refused(reason),
        })
    }

    /// Install or clear the inbound shard-hydrate responder.
    pub fn set_shard_hydrate_handler(&self, handler: Option<ShardHydrateHandler>) -> Result<()> {
        let mut slot = self
            .shard_hydrate_handler
            .write()
            .map_err(|_| anyhow!("shard hydrate handler lock poisoned"))?;
        *slot = handler;
        Ok(())
    }

    /// Run until the background driver task exits. The November 2025 MVP's
    /// `plasmd start` calls this to keep the daemon alive after dispatching
    /// configuration. After M2 the actual swarm polling lives inside the
    /// driver task; this method just waits for that task to finish, which
    /// happens when all `Discovery` handles are dropped or the process is
    /// killed.
    pub async fn run(&mut self) -> Result<()> {
        if let Some(handle) = self.driver.get_mut().as_mut() {
            // The driver task should outlive `run()` only if the caller
            // intentionally tears the daemon down. JoinError just means the
            // task was cancelled — surface it but don't crash the daemon.
            if let Err(e) = handle.await {
                warn!("Discovery driver task exited with error: {:?}", e);
            }
        }
        *self.driver.get_mut() = None;
        self.outbound_stream_tasks.get_mut().shutdown().await;
        Ok(())
    }

    /// Evaluate a JobOffer against local capabilities without going over
    /// the wire. Preserved as a public entry point for tests that already
    /// drove the rejection contract through this surface; production code
    /// should prefer [`Discovery::send_job_offer`].
    pub async fn handle_job_offer(&self, offer: JobOffer) -> JobResponse {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(Command::EvaluateOffer {
                offer: offer.clone(),
                reply: tx,
            })
            .await
            .is_err()
        {
            // Driver gone; return a synthetic rejection so the API stays
            // total. Production callers should treat this as fatal.
            return JobResponse::Rejected {
                job_id: offer.job_id,
                reason: RejectionReason::InvalidRequest {
                    details: "discovery driver shut down".into(),
                },
            };
        }
        rx.await.unwrap_or_else(|_| JobResponse::Rejected {
            job_id: offer.job_id,
            reason: RejectionReason::InvalidRequest {
                details: "discovery driver dropped reply".into(),
            },
        })
    }
}

const JOB_RELAY_STREAM_WIRE_MAX_BYTES: usize = JOB_RELAY_STREAM_MAX_EVENT_BYTES + 4096;
const BLOB_STREAM_REQUEST_WIRE_MAX_BYTES: usize = BLOB_STREAM_MAX_METADATA_BYTES + 1024;
const BLOB_STREAM_WIRE_MAX_BYTES: usize = BLOB_STREAM_MAX_CHUNK_BYTES + 1024;
const SHARD_STAGE_REQUEST_WIRE_MAX_BYTES: usize =
    SHARD_STAGE_MAX_PLAN_BYTES + SHARD_STAGE_MAX_PAYLOAD_BYTES + 4096;
const SHARD_STAGE_RESPONSE_WIRE_MAX_BYTES: usize =
    SHARD_STAGE_MAX_PAYLOAD_BYTES + SHARD_STAGE_MAX_RECEIPT_BYTES + 4096;
/// Transport control-lock, multistream-select, and initial-open-envelope
/// budget. Caller-provided idle timeouts govern silence only after a substream
/// is established; coupling them to scheduler/negotiation time made the
/// protocol's valid 250 ms minimum unusable under bounded CPU load.
const OUTBOUND_STREAM_NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(10);
const BLOB_STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a request for a new stream may go unanswered before it is repeated.
const OUTBOUND_STREAM_REPEAT_AFTER: Duration = Duration::from_millis(500);

/// Opens a stream to `peer`, dialing it first if needed.
///
/// `libp2p-stream` queues a request for a peer it does not count as connected
/// until the next connection to it is set up. A request made after that point
/// and before the connection is announced waits for a connection that never
/// comes, although the peer is connected. Repeating it reaches the connection.
///
/// `Control::open_stream` takes `&mut self`; a private clone per request keeps
/// a dead peer's stalled dial from blocking negotiation with every other peer.
async fn open_outbound_stream(
    control: &libp2p_stream::Control,
    peer: PeerId,
    protocol: &'static str,
) -> std::result::Result<libp2p::Stream, libp2p_stream::OpenStreamError> {
    let protocol = StreamProtocol::new(protocol);
    let (mut control, mut repeat) = (control.clone(), control.clone());
    tokio::select! {
        biased;
        opened = control.open_stream(peer, protocol.clone()) => opened,
        opened = async {
            tokio::time::sleep(OUTBOUND_STREAM_REPEAT_AFTER).await;
            repeat.open_stream(peer, protocol.clone()).await
        } => opened,
    }
}

fn outbound_stream_negotiation_deadline(
    total_deadline: tokio::time::Instant,
) -> tokio::time::Instant {
    total_deadline.min(tokio::time::Instant::now() + OUTBOUND_STREAM_NEGOTIATION_TIMEOUT)
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

async fn write_postcard_frame<W, T>(writer: &mut W, value: &T, maximum: usize) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: serde::Serialize,
{
    let encoded = postcard::to_stdvec(value).context("encode live relay frame")?;
    if encoded.is_empty() || encoded.len() > maximum {
        return Err(anyhow!(
            "encoded live relay frame size {} exceeds maximum {maximum}",
            encoded.len()
        ));
    }
    let length = u32::try_from(encoded.len()).context("live relay frame length exceeds u32")?;
    writer
        .write_all(&length.to_be_bytes())
        .await
        .context("write live relay frame length")?;
    writer
        .write_all(&encoded)
        .await
        .context("write live relay frame body")?;
    writer.flush().await.context("flush live relay frame")?;
    Ok(())
}

async fn read_postcard_frame<R, T>(reader: &mut R, maximum: usize) -> Result<T>
where
    R: AsyncRead + Unpin,
    T: serde::de::DeserializeOwned,
{
    let mut length_bytes = [0_u8; 4];
    reader
        .read_exact(&mut length_bytes)
        .await
        .context("read live relay frame length")?;
    let length = u32::from_be_bytes(length_bytes) as usize;
    if length == 0 || length > maximum {
        return Err(anyhow!(
            "live relay wire frame size {length} is outside 1..={maximum}"
        ));
    }
    let mut encoded = vec![0_u8; length];
    reader
        .read_exact(&mut encoded)
        .await
        .context("read live relay frame body")?;
    postcard::from_bytes(&encoded).context("decode live relay frame")
}

// Keep the in-flight read_exact calls in the stream. Dropping next() when
// another select! branch wins must not discard a partial length or body.
fn postcard_frames<R, T>(reader: R, maximum: usize) -> impl futures::Stream<Item = Result<T>>
where
    R: AsyncRead + Unpin,
    T: serde::de::DeserializeOwned,
{
    futures::stream::try_unfold(reader, move |mut reader| async move {
        let frame = read_postcard_frame(&mut reader, maximum).await?;
        Ok(Some((frame, reader)))
    })
}

async fn drive_outbound_job_relay_stream<R, W>(
    reader: R,
    mut writer: W,
    job_id: [u8; 32],
    frames_tx: mpsc::Sender<std::result::Result<JobRelayStreamFrame, String>>,
    mut controls_rx: mpsc::Receiver<JobRelayStreamControl>,
    idle_timeout: Duration,
    deadline: tokio::time::Instant,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut validator = JobRelayStreamValidator::new(job_id);
    let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;
    let frames = postcard_frames::<_, JobRelayStreamFrame>(reader, JOB_RELAY_STREAM_WIRE_MAX_BYTES);
    tokio::pin!(frames);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                fail_outbound_live_stream(
                    &mut writer,
                    &frames_tx,
                    job_id,
                    "live relay deadline reached",
                ).await;
                break;
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                fail_outbound_live_stream(
                    &mut writer,
                    &frames_tx,
                    job_id,
                    "live relay idle timeout reached",
                ).await;
                break;
            }
            control = controls_rx.recv() => {
                let Some(control) = control else {
                    let cancel = JobRelayStreamControl {
                        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                        job_id,
                        kind: JobRelayStreamControlKind::Cancel {
                            reason: "requester dropped live relay stream".to_string(),
                        },
                    };
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        write_postcard_frame(
                            &mut writer,
                            &cancel,
                            JOB_RELAY_STREAM_MAX_OPEN_BYTES,
                        ),
                    ).await;
                    let _ = tokio::time::timeout(Duration::from_secs(1), writer.close()).await;
                    break;
                };
                if let Err(error) = control.validate_for(job_id) {
                    let _ = frames_tx.try_send(Err(error.to_string()));
                    break;
                }
                if matches!(control.kind, JobRelayStreamControlKind::ReceiptAck)
                    && !validator.is_complete()
                {
                    let _ = frames_tx.try_send(Err(
                        "receipt acknowledged before terminal receipt".to_string()
                    ));
                    break;
                }
                let acknowledged = matches!(control.kind, JobRelayStreamControlKind::ReceiptAck);
                let write_deadline = deadline.min(tokio::time::Instant::now() + idle_timeout);
                match tokio::time::timeout_at(
                    write_deadline,
                    write_postcard_frame(
                        &mut writer,
                        &control,
                        JOB_RELAY_STREAM_MAX_OPEN_BYTES,
                    ),
                ).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        let _ = frames_tx.try_send(Err(error.to_string()));
                        break;
                    }
                    Err(_) => {
                        let _ = frames_tx.try_send(Err(
                            "live relay control write timed out".to_string()
                        ));
                        break;
                    }
                }
                idle_deadline = tokio::time::Instant::now() + idle_timeout;
                if acknowledged {
                    let _ = writer.close().await;
                    break;
                }
            }
            Some(result) = frames.next() => {
                let frame = match result {
                    Ok(frame) => frame,
                    Err(error) => {
                        if validator.validate_eof().is_err() {
                            let _ = frames_tx.try_send(Err(error.to_string()));
                        }
                        break;
                    }
                };
                if let Err(error) = validator.validate(&frame) {
                    let _ = frames_tx.try_send(Err(error.to_string()));
                    break;
                }
                let delivery_deadline = deadline.min(tokio::time::Instant::now() + idle_timeout);
                let delivery = tokio::time::timeout_at(delivery_deadline, frames_tx.send(Ok(frame))).await;
                if !matches!(delivery, Ok(Ok(()))) {
                    let cancel = JobRelayStreamControl {
                        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                        job_id,
                        kind: JobRelayStreamControlKind::Cancel {
                            reason: "requester stopped consuming live relay output before liveness deadline".to_string(),
                        },
                    };
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        write_postcard_frame(
                            &mut writer,
                            &cancel,
                            JOB_RELAY_STREAM_MAX_OPEN_BYTES,
                        ),
                    ).await;
                    break;
                }
                idle_deadline = tokio::time::Instant::now() + idle_timeout;
            }
        }
    }
}

async fn fail_outbound_live_stream<W>(
    writer: &mut W,
    frames_tx: &mpsc::Sender<std::result::Result<JobRelayStreamFrame, String>>,
    job_id: [u8; 32],
    reason: &'static str,
) where
    W: AsyncWrite + Unpin,
{
    let cancel = JobRelayStreamControl {
        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
        job_id,
        kind: JobRelayStreamControlKind::Cancel {
            reason: reason.to_string(),
        },
    };
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        write_postcard_frame(writer, &cancel, JOB_RELAY_STREAM_MAX_OPEN_BYTES),
    )
    .await;
    let _ = frames_tx.try_send(Err(reason.to_string()));
    let _ = tokio::time::timeout(Duration::from_secs(1), writer.close()).await;
}

async fn run_incoming_job_relay_streams(
    mut incoming: libp2p_stream::IncomingStreams,
    handler_slot: Arc<RwLock<Option<JobRelayStreamHandler>>>,
    admission: Arc<InboundStreamAdmission>,
) {
    while let Some((peer, stream)) = incoming.next().await {
        let serving_enabled = handler_slot
            .read()
            .map(|handler| handler.is_some())
            .unwrap_or(false);
        if !serving_enabled {
            debug!(peer = %peer, "dropping inbound live relay stream while serving is disabled");
            drop(stream);
            continue;
        }
        let Some(permit) = admission.try_acquire(peer) else {
            warn!(peer = %peer, "dropping inbound live relay stream at admission limit");
            drop(stream);
            continue;
        };
        let handler_slot = handler_slot.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = serve_incoming_job_relay_stream(peer, stream, handler_slot).await {
                warn!(peer = %peer, error = %error, "live relay inbound stream failed");
            }
        });
    }
}

async fn serve_incoming_job_relay_stream(
    peer: PeerId,
    stream: libp2p::swarm::Stream,
    handler_slot: Arc<RwLock<Option<JobRelayStreamHandler>>>,
) -> Result<()> {
    let (mut reader, mut writer) = stream.split();
    let open: JobRelayStreamOpen = tokio::time::timeout(
        Duration::from_millis(JOB_RELAY_STREAM_DEFAULT_IDLE_TIMEOUT_MS),
        read_postcard_frame(&mut reader, JOB_RELAY_STREAM_MAX_OPEN_BYTES + 1024),
    )
    .await
    .map_err(|_| anyhow!("live relay open envelope timed out"))?
    .context("read live relay open envelope")?;

    if let Err(error) = open.validate(unix_time_ms()) {
        let rejection = JobRelayStreamFrame {
            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
            job_id: open.job_id,
            sequence: 0,
            kind: JobRelayStreamFrameKind::Rejected {
                reason: format!("invalid live relay open: {error}"),
            },
        };
        write_postcard_frame(&mut writer, &rejection, JOB_RELAY_STREAM_WIRE_MAX_BYTES).await?;
        writer.close().await?;
        return Ok(());
    }

    let handler = handler_slot
        .read()
        .map_err(|_| anyhow!("live relay handler lock poisoned"))?
        .clone();
    let Some(handler) = handler else {
        let rejection = JobRelayStreamFrame {
            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
            job_id: open.job_id,
            sequence: 0,
            kind: JobRelayStreamFrameKind::Rejected {
                reason: "no live relay handler installed".to_string(),
            },
        };
        write_postcard_frame(&mut writer, &rejection, JOB_RELAY_STREAM_WIRE_MAX_BYTES).await?;
        writer.close().await?;
        return Ok(());
    };

    let job_id = open.job_id;
    let deadline_after =
        Duration::from_millis(open.deadline_unix_ms.saturating_sub(unix_time_ms()));
    let deadline = tokio::time::Instant::now() + deadline_after;
    let idle_timeout = Duration::from_millis(open.idle_timeout_ms);
    let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;
    let (controls_tx, controls_rx) = mpsc::channel(4);
    let (frames_tx, mut frames_rx) = mpsc::channel(8);
    let mut handler_task = tokio::spawn(handler(peer, open, controls_rx, frames_tx));
    let mut validator = JobRelayStreamValidator::new(job_id);
    let mut accepted = false;
    let mut next_sequence = 0_u64;
    let controls =
        postcard_frames::<_, JobRelayStreamControl>(reader, JOB_RELAY_STREAM_MAX_OPEN_BYTES);
    tokio::pin!(controls);

    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                let _ = controls_tx.send(JobRelayStreamControl {
                    schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                    job_id,
                    kind: JobRelayStreamControlKind::Cancel {
                        reason: "live relay deadline reached".to_string(),
                    },
                }).await;
                send_live_timeout_frame(
                    &mut writer,
                    &mut validator,
                    job_id,
                    next_sequence,
                    accepted,
                    "live relay deadline reached",
                    deadline,
                ).await?;
                break;
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                let _ = controls_tx.send(JobRelayStreamControl {
                    schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                    job_id,
                    kind: JobRelayStreamControlKind::Cancel {
                        reason: "live relay idle timeout reached".to_string(),
                    },
                }).await;
                send_live_timeout_frame(
                    &mut writer,
                    &mut validator,
                    job_id,
                    next_sequence,
                    accepted,
                    "live relay idle timeout reached",
                    deadline,
                ).await?;
                break;
            }
            frame = frames_rx.recv() => {
                let Some(frame) = frame else {
                    break;
                };
                validator.validate(&frame).map_err(anyhow::Error::new)?;
                accepted |= matches!(&frame.kind, JobRelayStreamFrameKind::Accepted);
                next_sequence = next_sequence.saturating_add(1);
                let write_deadline = deadline.min(tokio::time::Instant::now() + idle_timeout);
                tokio::time::timeout_at(
                    write_deadline,
                    write_postcard_frame(
                        &mut writer,
                        &frame,
                        JOB_RELAY_STREAM_WIRE_MAX_BYTES,
                    ),
                )
                .await
                .map_err(|_| anyhow!("live relay response write timed out"))??;
                idle_deadline = tokio::time::Instant::now() + idle_timeout;
            }
            Some(result) = controls.next() => {
                let control = match result {
                    Ok(control) => control,
                    Err(error) => {
                        let _ = controls_tx.send(JobRelayStreamControl {
                            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                            job_id,
                            kind: JobRelayStreamControlKind::Cancel {
                                reason: format!("requester stream lost: {error}"),
                            },
                        }).await;
                        break;
                    }
                };
                control.validate_for(job_id).map_err(anyhow::Error::new)?;
                let acknowledged = matches!(control.kind, JobRelayStreamControlKind::ReceiptAck);
                controls_tx
                    .send(control)
                    .await
                    .map_err(|_| anyhow!("live relay handler stopped receiving controls"))?;
                idle_deadline = tokio::time::Instant::now() + idle_timeout;
                if acknowledged {
                    if !validator.is_complete() {
                        return Err(anyhow!("requester acknowledged receipt before completion"));
                    }
                    break;
                }
            }
        }
    }

    // Give a cooperative handler one short cleanup window to observe the
    // cancellation we just delivered. A non-cooperative handler is then
    // aborted deterministically so its worker permit and stream resources
    // cannot leak beyond the liveness boundary.
    if tokio::time::timeout(Duration::from_millis(250), &mut handler_task)
        .await
        .is_err()
    {
        handler_task.abort();
        let _ = handler_task.await;
    }
    writer.close().await.context("close live relay stream")?;
    Ok(())
}

async fn send_live_timeout_frame<W>(
    writer: &mut W,
    validator: &mut JobRelayStreamValidator,
    job_id: [u8; 32],
    sequence: u64,
    accepted: bool,
    reason: &'static str,
    deadline: tokio::time::Instant,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    if validator.is_complete() {
        return Ok(());
    }
    let kind = if accepted {
        JobRelayStreamFrameKind::Failed {
            reason: reason.to_string(),
        }
    } else {
        JobRelayStreamFrameKind::Rejected {
            reason: reason.to_string(),
        }
    };
    let frame = JobRelayStreamFrame {
        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
        job_id,
        sequence,
        kind,
    };
    validator.validate(&frame).map_err(anyhow::Error::new)?;
    let write_deadline = deadline.min(tokio::time::Instant::now() + Duration::from_secs(1));
    let _ = tokio::time::timeout_at(
        write_deadline,
        write_postcard_frame(writer, &frame, JOB_RELAY_STREAM_WIRE_MAX_BYTES),
    )
    .await;
    Ok(())
}

async fn run_incoming_blob_streams(
    mut incoming: libp2p_stream::IncomingStreams,
    handler_slot: Arc<RwLock<Option<BlobStreamHandler>>>,
    transfer_slot: Arc<RwLock<Option<BlobTransferHandler>>>,
    admission: Arc<InboundStreamAdmission>,
) {
    while let Some((peer, stream)) = incoming.next().await {
        let serving_enabled = handler_slot
            .read()
            .map(|handler| handler.is_some())
            .unwrap_or(false);
        let transfer = transfer_slot
            .read()
            .ok()
            .and_then(|slot| slot.clone())
            .filter(|transfer| (transfer.accepts_peer)(&peer));
        if !serving_enabled && transfer.is_none() {
            debug!(peer = %peer, "dropping inbound blob stream while content serving is disabled");
            drop(stream);
            continue;
        }
        let Some(permit) = admission.try_acquire(peer) else {
            warn!(peer = %peer, "dropping inbound blob stream at admission limit");
            drop(stream);
            continue;
        };
        let handler_slot = handler_slot.clone();
        tokio::spawn(async move {
            if let Err(error) =
                serve_incoming_blob_stream(peer, stream, handler_slot, transfer, permit).await
            {
                warn!(peer = %peer, error = %error, "blob inbound stream failed");
            }
        });
    }
}

async fn run_incoming_shard_stage_streams(
    mut incoming: libp2p_stream::IncomingStreams,
    handler_slot: Arc<RwLock<Option<ShardStageHandler>>>,
    admission: Arc<InboundStreamAdmission>,
) {
    while let Some((peer, stream)) = incoming.next().await {
        let serving_enabled = handler_slot
            .read()
            .map(|handler| handler.is_some())
            .unwrap_or(false);
        if !serving_enabled {
            debug!(peer = %peer, "dropping inbound shard stage stream while cluster serving is disabled");
            drop(stream);
            continue;
        }
        let Some(permit) = admission.try_acquire(peer) else {
            warn!(peer = %peer, "dropping inbound shard stage stream at admission limit");
            drop(stream);
            continue;
        };
        let handler_slot = handler_slot.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = serve_incoming_shard_stage_stream(peer, stream, handler_slot).await
            {
                warn!(peer = %peer, error = %error, "shard stage inbound stream failed");
            }
        });
    }
}

async fn serve_incoming_shard_stage_stream(
    peer: PeerId,
    mut stream: libp2p::swarm::Stream,
    handler_slot: Arc<RwLock<Option<ShardStageHandler>>>,
) -> Result<()> {
    let request: ShardStageRequest = tokio::time::timeout(
        BLOB_STREAM_OPEN_TIMEOUT,
        read_postcard_frame(&mut stream, SHARD_STAGE_REQUEST_WIRE_MAX_BYTES),
    )
    .await
    .map_err(|_| anyhow!("shard stage request open timed out"))?
    .context("read shard stage request")?;

    if let Err(error) = request.validate(unix_time_ms()) {
        let rejection = ShardStageResponse {
            schema_version: SHARD_STAGE_SCHEMA_VERSION,
            session_id: request.session_id,
            stage_index: request.stage_index,
            kind: ShardStageResponseKind::Rejected {
                reason: format!("invalid shard stage request: {error}"),
            },
        };
        write_postcard_frame(&mut stream, &rejection, SHARD_STAGE_RESPONSE_WIRE_MAX_BYTES).await?;
        stream
            .close()
            .await
            .context("close rejected shard stream")?;
        return Ok(());
    }

    let handler = handler_slot
        .read()
        .map_err(|_| anyhow!("shard stage handler lock poisoned"))?
        .clone();
    let Some(handler) = handler else {
        let rejection = ShardStageResponse {
            schema_version: SHARD_STAGE_SCHEMA_VERSION,
            session_id: request.session_id,
            stage_index: request.stage_index,
            kind: ShardStageResponseKind::Rejected {
                reason: "no shard stage handler installed".to_string(),
            },
        };
        write_postcard_frame(&mut stream, &rejection, SHARD_STAGE_RESPONSE_WIRE_MAX_BYTES).await?;
        stream
            .close()
            .await
            .context("close rejected shard stream")?;
        return Ok(());
    };

    let session_id = request.session_id;
    let stage_index = request.stage_index;
    let deadline_after =
        Duration::from_millis(request.deadline_unix_ms.saturating_sub(unix_time_ms()));
    let exec_timeout = deadline_after.min(Duration::from_millis(request.idle_timeout_ms));

    let response = match tokio::time::timeout(exec_timeout, handler(peer, request)).await {
        Ok(resp) => resp,
        Err(_) => ShardStageResponse {
            schema_version: SHARD_STAGE_SCHEMA_VERSION,
            session_id,
            stage_index,
            kind: ShardStageResponseKind::Failed {
                reason: "shard stage execution timed out".to_string(),
            },
        },
    };
    response
        .validate_for(session_id, stage_index)
        .map_err(anyhow::Error::new)?;
    write_postcard_frame(&mut stream, &response, SHARD_STAGE_RESPONSE_WIRE_MAX_BYTES).await?;
    stream.close().await.context("close shard stage stream")?;
    Ok(())
}

async fn run_incoming_pair_streams(
    mut incoming: libp2p_stream::IncomingStreams,
    handler_slot: Arc<RwLock<Option<PairHandler>>>,
) {
    let admission =
        InboundStreamAdmission::new(MAX_INBOUND_PAIR_STREAMS, MAX_INBOUND_PAIR_PER_PEER);
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        let (peer, stream) = tokio::select! {
            biased;
            _ = tasks.join_next(), if !tasks.is_empty() => continue,
            stream = incoming.next() => match stream {
                Some(stream) => stream,
                None => break,
            },
        };
        // Drop unhandled streams before reading or reserving a slot.
        let Some(handler) = handler_slot.read().ok().and_then(|slot| slot.clone()) else {
            continue;
        };
        let Some(permit) = admission.try_acquire(peer) else {
            continue;
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(PAIR_STREAM_TIMEOUT_SECS);
        tasks.spawn(async move {
            let _permit = permit;
            if tokio::time::timeout_at(deadline, async move { handler(peer, stream).await })
                .await
                .is_err()
            {
                debug!(%peer, "inbound pairing stream timed out");
            }
        });
    }
}

/// Inbound shard-rpc admission pools: short-lived handshake slots, and
/// long-lived session slots taken only after the workload admits the caller.
struct ShardRpcAdmissionPools {
    handshakes: Arc<InboundStreamAdmission>,
    sessions: Arc<InboundStreamAdmission>,
}

async fn run_incoming_shard_rpc_streams(
    mut incoming: libp2p_stream::IncomingStreams,
    handler_slot: Arc<RwLock<Option<ShardRpcHandler>>>,
    pools: ShardRpcAdmissionPools,
    generation: tokio::sync::watch::Receiver<u64>,
) {
    while let Some((peer, stream)) = incoming.next().await {
        let accepted = handler_slot
            .read()
            .map(|handler| handler.as_ref().is_some_and(|h| h.accepts_peer(&peer)))
            .unwrap_or(false);
        if !accepted {
            // No handler, or a peer the workload would never admit: drop the
            // stream before reading anything (indistinguishable to the peer).
            debug!(peer = %peer, "dropping inbound shard rpc stream");
            drop(stream);
            continue;
        }
        let Some(handshake) = pools.handshakes.try_acquire(peer) else {
            warn!(peer = %peer, "dropping inbound shard rpc stream at handshake limit");
            drop(stream);
            continue;
        };
        let handler_slot = handler_slot.clone();
        let sessions = pools.sessions.clone();
        let generation = generation.clone();
        tokio::spawn(async move {
            if let Err(error) = serve_incoming_shard_rpc_stream(
                peer,
                stream,
                handler_slot,
                handshake,
                sessions,
                generation,
            )
            .await
            {
                warn!(peer = %peer, error = %error, "shard rpc inbound stream failed");
            }
        });
    }
}

async fn run_incoming_capacity_offer_streams(
    mut incoming: libp2p_stream::IncomingStreams,
    handler_slot: Arc<RwLock<Option<CapacityOfferHandler>>>,
    admission: Arc<InboundStreamAdmission>,
    rate_limiter: Arc<CapacityOfferRateLimiter>,
) {
    while let Some((peer, stream)) = incoming.next().await {
        let handler = handler_slot
            .read()
            .ok()
            .and_then(|handler| handler.as_ref().filter(|h| h.accepts_peer(&peer)).cloned());
        let Some(handler) = handler else {
            // No responder, or a peer the workload would never answer: drop
            // before reading anything (indistinguishable to the peer).
            debug!(peer = %peer, "dropping inbound capacity offer stream");
            drop(stream);
            continue;
        };
        let Some(permit) = admission.try_acquire(peer) else {
            warn!(peer = %peer, "dropping inbound capacity offer stream at concurrency limit");
            drop(stream);
            continue;
        };
        let rate_limiter = rate_limiter.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) =
                serve_incoming_capacity_offer_stream(peer, stream, handler, rate_limiter).await
            {
                debug!(peer = %peer, error = %error, "capacity offer inbound stream failed");
            }
        });
    }
}

async fn serve_incoming_capacity_offer_stream(
    peer: PeerId,
    mut stream: libp2p::swarm::Stream,
    handler: CapacityOfferHandler,
    rate_limiter: Arc<CapacityOfferRateLimiter>,
) -> Result<()> {
    // Charged before anything is read: a malformed, oversized or stalled
    // request costs the peer the same budget as a well-formed one, and a
    // rate-limited request is answered without being read at all.
    let response = if !rate_limiter.allow(peer) {
        CapacityOfferResponseFrame::refused(CAPACITY_OFFER_RATE_LIMITED_REASON)
    } else {
        let request: CapacityOfferRequestFrame = tokio::time::timeout(
            CAPACITY_OFFER_READ_TIMEOUT,
            read_postcard_frame(&mut stream, CAPACITY_OFFER_REQUEST_WIRE_MAX_BYTES),
        )
        .await
        .map_err(|_| anyhow!("capacity offer request timed out"))?
        .context("read capacity offer request")?;
        respond_to_capacity_offer(peer, request, handler).await
    };
    tokio::time::timeout(CAPACITY_OFFER_WRITE_TIMEOUT, async {
        write_postcard_frame(&mut stream, &response, CAPACITY_OFFER_MAX_FRAME_BYTES).await?;
        stream.close().await.context("close capacity offer stream")
    })
    .await
    .map_err(|_| anyhow!("capacity offer response write timed out"))?
}

/// The workload's answer to one admitted, read request.
async fn respond_to_capacity_offer(
    peer: PeerId,
    request: CapacityOfferRequestFrame,
    handler: CapacityOfferHandler,
) -> CapacityOfferResponseFrame {
    if let Err(error) = request.validate() {
        CapacityOfferResponseFrame::refused(format!("invalid capacity offer request: {error}"))
    } else {
        match tokio::time::timeout(
            CAPACITY_OFFER_HANDLER_TIMEOUT,
            handler.respond(peer, request.payload),
        )
        .await
        {
            Ok(CapacityOfferReply::Offer(payload))
                if !payload.is_empty() && payload.len() <= CAPACITY_OFFER_MAX_PAYLOAD_BYTES =>
            {
                CapacityOfferResponseFrame::offer(payload)
            }
            Ok(CapacityOfferReply::Offer(_)) => {
                CapacityOfferResponseFrame::refused("capacity offer exceeds its size limit")
            }
            Ok(CapacityOfferReply::Refused(reason)) => CapacityOfferResponseFrame::refused(reason),
            Err(_) => CapacityOfferResponseFrame::refused("capacity offer timed out"),
        }
    }
}

async fn run_incoming_shard_hydrate_streams(
    mut incoming: libp2p_stream::IncomingStreams,
    handler_slot: Arc<RwLock<Option<ShardHydrateHandler>>>,
    admission: Arc<InboundStreamAdmission>,
) {
    while let Some((peer, stream)) = incoming.next().await {
        let handler = handler_slot
            .read()
            .ok()
            .and_then(|handler| handler.as_ref().filter(|h| h.accepts_peer(&peer)).cloned());
        let Some(handler) = handler else {
            debug!(peer = %peer, "dropping inbound shard hydrate stream");
            drop(stream);
            continue;
        };
        let Some(permit) = admission.try_acquire(peer) else {
            warn!(peer = %peer, "dropping inbound shard hydrate stream at concurrency limit");
            drop(stream);
            continue;
        };
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = serve_incoming_shard_hydrate_stream(peer, stream, handler).await {
                debug!(peer = %peer, error = %error, "shard hydrate inbound stream failed");
            }
        });
    }
}

async fn serve_incoming_shard_hydrate_stream(
    peer: PeerId,
    mut stream: libp2p::swarm::Stream,
    handler: ShardHydrateHandler,
) -> Result<()> {
    let request: ShardHydrateRequestFrame = tokio::time::timeout(
        SHARD_HYDRATE_READ_TIMEOUT,
        read_postcard_frame(&mut stream, SHARD_HYDRATE_MAX_REQUEST_FRAME_BYTES),
    )
    .await
    .map_err(|_| anyhow!("shard hydrate request timed out"))?
    .context("read shard hydrate request")?;
    let response = if let Err(error) = request.validate() {
        ShardHydrateResponseFrame::refused(format!("invalid shard hydrate request: {error}"))
    } else {
        match tokio::time::timeout(
            SHARD_HYDRATE_HANDLER_TIMEOUT,
            handler.respond(peer, request.payload),
        )
        .await
        {
            Ok(ShardHydrateReply::Ok(payload))
                if !payload.is_empty() && payload.len() <= SHARD_HYDRATE_MAX_PAYLOAD_BYTES =>
            {
                ShardHydrateResponseFrame::ok(payload)
            }
            Ok(ShardHydrateReply::Ok(_)) => {
                ShardHydrateResponseFrame::refused("shard hydrate response exceeds size limit")
            }
            Ok(ShardHydrateReply::Refused(reason)) => ShardHydrateResponseFrame::refused(reason),
            Err(_) => ShardHydrateResponseFrame::refused("shard hydrate handler timed out"),
        }
    };
    tokio::time::timeout(SHARD_HYDRATE_WRITE_TIMEOUT, async {
        write_postcard_frame(
            &mut stream,
            &response,
            SHARD_HYDRATE_MAX_RESPONSE_FRAME_BYTES,
        )
        .await?;
        stream.close().await.context("close shard hydrate stream")
    })
    .await
    .map_err(|_| anyhow!("shard hydrate response write timed out"))?
}

async fn reject_shard_rpc_open(
    stream: &mut libp2p::swarm::Stream,
    session_id: [u8; 32],
    reason: String,
) -> Result<()> {
    let decision = ShardRpcDecision::rejected(session_id, reason);
    tokio::time::timeout(SHARD_RPC_HANDSHAKE_TIMEOUT, async {
        write_postcard_frame(stream, &decision, SHARD_RPC_DECISION_WIRE_MAX_BYTES).await?;
        stream
            .close()
            .await
            .context("close rejected shard rpc stream")
    })
    .await
    .map_err(|_| anyhow!("shard rpc rejection write timed out"))?
}

async fn serve_incoming_shard_rpc_stream(
    peer: PeerId,
    mut stream: libp2p::swarm::Stream,
    handler_slot: Arc<RwLock<Option<ShardRpcHandler>>>,
    handshake: InboundStreamPermit,
    sessions: Arc<InboundStreamAdmission>,
    mut generation: tokio::sync::watch::Receiver<u64>,
) -> Result<()> {
    // Sessions are bound to the handler generation that admits them.
    let admitted_generation = *generation.borrow_and_update();

    let open: ShardRpcOpen = tokio::time::timeout(
        SHARD_RPC_OPEN_READ_TIMEOUT,
        read_postcard_frame(&mut stream, SHARD_RPC_OPEN_WIRE_MAX_BYTES),
    )
    .await
    .map_err(|_| anyhow!("shard rpc open timed out"))?
    .context("read shard rpc open")?;
    if let Err(error) = open.validate() {
        return reject_shard_rpc_open(
            &mut stream,
            open.session_id,
            format!("invalid shard rpc open: {error}"),
        )
        .await;
    }

    let handler = handler_slot
        .read()
        .map_err(|_| anyhow!("shard rpc handler lock poisoned"))?
        .clone();
    let Some(handler) = handler else {
        return reject_shard_rpc_open(
            &mut stream,
            open.session_id,
            "no shard rpc handler installed".to_string(),
        )
        .await;
    };

    let admission = match tokio::time::timeout(
        SHARD_RPC_ADMISSION_TIMEOUT,
        handler.admit(peer, open.clone()),
    )
    .await
    {
        Ok(admission) => admission,
        Err(_) => ShardRpcAdmission::reject("shard rpc admission timed out"),
    };
    let endpoint = match admission {
        ShardRpcAdmission::Accept(endpoint) => endpoint,
        ShardRpcAdmission::Reject { reason } => {
            return reject_shard_rpc_open(&mut stream, open.session_id, reason).await;
        }
    };
    if *generation.borrow() != admitted_generation {
        return reject_shard_rpc_open(
            &mut stream,
            open.session_id,
            "shard rpc handler was withdrawn during admission".to_string(),
        )
        .await;
    }
    let Some(session_permit) = sessions.try_acquire(peer) else {
        return reject_shard_rpc_open(
            &mut stream,
            open.session_id,
            "shard rpc session limit reached".to_string(),
        )
        .await;
    };

    tokio::time::timeout(
        SHARD_RPC_HANDSHAKE_TIMEOUT,
        write_postcard_frame(
            &mut stream,
            &ShardRpcDecision::accepted(open.session_id),
            SHARD_RPC_DECISION_WIRE_MAX_BYTES,
        ),
    )
    .await
    .map_err(|_| anyhow!("shard rpc accept write timed out"))??;
    drop(handshake);

    let ShardRpcLocalEndpoint { io, revoked } = endpoint;
    let endpoint_revoked = revoked.unwrap_or_else(|| Box::pin(std::future::pending()));
    let handler_withdrawn = async move {
        // A closed channel means `Discovery` itself is gone: also revoke.
        while generation.changed().await.is_ok() {
            if *generation.borrow() != admitted_generation {
                return;
            }
        }
    };
    let revocation: ShardRpcRevocation = Box::pin(async move {
        tokio::select! {
            () = endpoint_revoked => {}
            () = handler_withdrawn => {}
        }
    });

    let report = splice_shard_rpc_session(
        stream,
        io,
        Duration::from_millis(open.idle_timeout_ms),
        Duration::from_millis(open.max_session_ms),
        Some(revocation),
        None,
    )
    .await;
    drop(session_permit);
    info!(
        peer = %peer,
        end = ?report.end,
        bytes_to_peer = report.bytes_to_remote,
        bytes_from_peer = report.bytes_from_remote,
        error = report.error.as_deref().unwrap_or(""),
        "inbound shard rpc session ended"
    );
    Ok(())
}

/// Millisecond activity clock shared by both splice directions.
struct SpliceActivity {
    started: tokio::time::Instant,
    last_active_ms: std::sync::atomic::AtomicU64,
}

impl SpliceActivity {
    fn new() -> Self {
        Self {
            started: tokio::time::Instant::now(),
            last_active_ms: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn touch(&self) {
        let elapsed = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_active_ms
            .fetch_max(elapsed, std::sync::atomic::Ordering::Relaxed);
    }

    fn idle_deadline(&self, idle_timeout: Duration) -> tokio::time::Instant {
        let last = self
            .last_active_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        self.started + Duration::from_millis(last) + idle_timeout
    }
}

/// Which side of one splice direction failed.
enum PumpError {
    Source(std::io::Error),
    Sink(std::io::Error),
}

async fn pump_local_to_remote<R, W>(
    from: &mut R,
    to: &mut W,
    activity: &SpliceActivity,
    moved: &std::sync::atomic::AtomicU64,
    shared: Option<&std::sync::atomic::AtomicU64>,
) -> std::result::Result<(), PumpError>
where
    R: tokio::io::AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0_u8; SHARD_RPC_SPLICE_BUFFER_BYTES];
    loop {
        let read = tokio::io::AsyncReadExt::read(from, &mut buffer)
            .await
            .map_err(PumpError::Source)?;
        if read == 0 {
            return to.close().await.map_err(PumpError::Sink);
        }
        activity.touch();
        to.write_all(&buffer[..read])
            .await
            .map_err(PumpError::Sink)?;
        to.flush().await.map_err(PumpError::Sink)?;
        moved.fetch_add(read as u64, std::sync::atomic::Ordering::Relaxed);
        if let Some(counter) = shared {
            counter.fetch_add(read as u64, std::sync::atomic::Ordering::Relaxed);
        }
        activity.touch();
    }
}

async fn pump_remote_to_local<R, W>(
    from: &mut R,
    to: &mut W,
    activity: &SpliceActivity,
    moved: &std::sync::atomic::AtomicU64,
    shared: Option<&std::sync::atomic::AtomicU64>,
) -> std::result::Result<(), PumpError>
where
    R: AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut buffer = vec![0_u8; SHARD_RPC_SPLICE_BUFFER_BYTES];
    loop {
        let read = from.read(&mut buffer).await.map_err(PumpError::Source)?;
        if read == 0 {
            return tokio::io::AsyncWriteExt::shutdown(to)
                .await
                .map_err(PumpError::Sink);
        }
        activity.touch();
        tokio::io::AsyncWriteExt::write_all(to, &buffer[..read])
            .await
            .map_err(PumpError::Sink)?;
        tokio::io::AsyncWriteExt::flush(to)
            .await
            .map_err(PumpError::Sink)?;
        moved.fetch_add(read as u64, std::sync::atomic::Ordering::Relaxed);
        if let Some(counter) = shared {
            counter.fetch_add(read as u64, std::sync::atomic::Ordering::Relaxed);
        }
        activity.touch();
    }
}

/// Splice an established tunnel substream onto a local byte endpoint.
///
/// Both directions run concurrently with half-close propagation: EOF from
/// one side is forwarded as a write shutdown to the other, which then has
/// [`SHARD_RPC_HALF_CLOSE_LINGER`] to finish. The session also ends on the
/// idle bound (no bytes in either direction), the total session bound, or
/// revocation; the local endpoint is then closed and the substream reset.
async fn splice_shard_rpc_session<L>(
    remote: libp2p::swarm::Stream,
    local: L,
    idle_timeout: Duration,
    max_session: Duration,
    revoked: Option<ShardRpcRevocation>,
    counters: Option<ShardRpcTrafficCounters>,
) -> ShardRpcSessionReport
where
    L: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin,
{
    let activity = SpliceActivity::new();
    let to_remote = std::sync::atomic::AtomicU64::new(0);
    let from_remote = std::sync::atomic::AtomicU64::new(0);
    let shared_to = counters.as_ref().map(|c| c.bytes_to_remote.as_ref());
    let shared_from = counters.as_ref().map(|c| c.bytes_from_remote.as_ref());
    let (mut remote_reader, mut remote_writer) = AsyncReadExt::split(remote);
    let (mut local_reader, mut local_writer) = tokio::io::split(local);
    let session_deadline = tokio::time::Instant::now() + max_session;
    let mut revoked = revoked.unwrap_or_else(|| Box::pin(std::future::pending()));

    let (end, error) = {
        let upstream = pump_local_to_remote(
            &mut local_reader,
            &mut remote_writer,
            &activity,
            &to_remote,
            shared_to,
        );
        let downstream = pump_remote_to_local(
            &mut remote_reader,
            &mut local_writer,
            &activity,
            &from_remote,
            shared_from,
        );
        tokio::pin!(upstream, downstream);
        let mut upstream_done = false;
        let mut downstream_done = false;
        let mut first_closed: Option<ShardRpcSessionEnd> = None;
        let mut linger_deadline: Option<tokio::time::Instant> = None;
        loop {
            let idle_deadline = activity.idle_deadline(idle_timeout);
            // Revocation and the bounds are polled before the pumps, so a
            // fired revocation can never lose to a pump with buffered data.
            tokio::select! {
                biased;
                () = &mut revoked => {
                    break (ShardRpcSessionEnd::Revoked, None);
                }
                () = tokio::time::sleep_until(session_deadline) => {
                    break (ShardRpcSessionEnd::SessionExpired, None);
                }
                () = tokio::time::sleep_until(idle_deadline) => {
                    if activity.idle_deadline(idle_timeout) <= tokio::time::Instant::now() {
                        break (ShardRpcSessionEnd::IdleTimeout, None);
                    }
                }
                () = async {
                    match linger_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let first = first_closed.unwrap_or(ShardRpcSessionEnd::LocalClosed);
                    break (first, Some("half-closed tunnel did not finish within the linger bound".to_string()));
                }
                result = &mut upstream, if !upstream_done => {
                    upstream_done = true;
                    match result {
                        Ok(()) => {
                            let first = *first_closed.get_or_insert(ShardRpcSessionEnd::LocalClosed);
                            if downstream_done {
                                break (first, None);
                            }
                            linger_deadline = Some(tokio::time::Instant::now() + SHARD_RPC_HALF_CLOSE_LINGER);
                        }
                        // Once one side has closed, the end is attributed to
                        // it; a later error only rides along in `error`.
                        Err(PumpError::Source(error)) => {
                            break (first_closed.unwrap_or(ShardRpcSessionEnd::LocalClosed), Some(error.to_string()));
                        }
                        Err(PumpError::Sink(error)) => {
                            break (first_closed.unwrap_or(ShardRpcSessionEnd::RemoteClosed), Some(error.to_string()));
                        }
                    }
                }
                result = &mut downstream, if !downstream_done => {
                    downstream_done = true;
                    match result {
                        Ok(()) => {
                            let first = *first_closed.get_or_insert(ShardRpcSessionEnd::RemoteClosed);
                            if upstream_done {
                                break (first, None);
                            }
                            linger_deadline = Some(tokio::time::Instant::now() + SHARD_RPC_HALF_CLOSE_LINGER);
                        }
                        Err(PumpError::Source(error)) => {
                            break (first_closed.unwrap_or(ShardRpcSessionEnd::RemoteClosed), Some(error.to_string()));
                        }
                        Err(PumpError::Sink(error)) => {
                            break (first_closed.unwrap_or(ShardRpcSessionEnd::LocalClosed), Some(error.to_string()));
                        }
                    }
                }
            }
        }
    };

    // The local endpoint is closed first, so a revoked serving side cuts its
    // local backend off before anything else.
    let _ = tokio::time::timeout(
        SHARD_RPC_TEARDOWN_TIMEOUT,
        tokio::io::AsyncWriteExt::shutdown(&mut local_writer),
    )
    .await;
    drop(local_reader);
    drop(local_writer);
    // A clean end (both directions finished) closes the substream gracefully.
    // Any other end — revocation, a bound, a transport error — drops it while
    // still open, which resets it: the peer's reads end and, unlike a mere
    // FIN, its writes fail at once instead of vanishing into a closed stream.
    let clean = error.is_none()
        && matches!(
            end,
            ShardRpcSessionEnd::LocalClosed | ShardRpcSessionEnd::RemoteClosed
        );
    if clean {
        let _ = tokio::time::timeout(SHARD_RPC_TEARDOWN_TIMEOUT, remote_writer.close()).await;
    }
    drop(remote_reader);
    drop(remote_writer);

    ShardRpcSessionReport {
        end,
        bytes_to_remote: to_remote.into_inner(),
        bytes_from_remote: from_remote.into_inner(),
        error,
    }
}

async fn serve_incoming_blob_stream(
    peer: PeerId,
    mut stream: libp2p::swarm::Stream,
    handler_slot: Arc<RwLock<Option<BlobStreamHandler>>>,
    transfer: Option<BlobTransferHandler>,
    admission_permit: InboundStreamPermit,
) -> Result<()> {
    let request: BlobStreamRequest = tokio::time::timeout(
        BLOB_STREAM_OPEN_TIMEOUT,
        read_postcard_frame(&mut stream, BLOB_STREAM_REQUEST_WIRE_MAX_BYTES),
    )
    .await
    .map_err(|_| anyhow!("blob request open timed out"))?
    .context("read blob request")?;

    if let Err(error) = request.validate(unix_time_ms()) {
        let rejection = BlobStreamFrame {
            schema_version: crate::protocol::BLOB_STREAM_SCHEMA_VERSION,
            content_id: request.content_id,
            kind: BlobStreamFrameKind::Rejected {
                reason: format!("invalid blob request: {error}"),
            },
        };
        write_postcard_frame(&mut stream, &rejection, BLOB_STREAM_WIRE_MAX_BYTES).await?;
        stream.close().await.context("close rejected blob stream")?;
        return Ok(());
    }

    let transfer = transfer.filter(|transfer| (transfer.accepts_request)(&peer, &request));
    let metered = transfer.is_none();
    let handler = match transfer {
        Some(transfer) => Some(transfer.serve),
        None => handler_slot
            .read()
            .map_err(|_| anyhow!("blob stream handler lock poisoned"))?
            .clone(),
    };
    let Some(handler) = handler else {
        let rejection = BlobStreamFrame {
            schema_version: crate::protocol::BLOB_STREAM_SCHEMA_VERSION,
            content_id: request.content_id,
            kind: BlobStreamFrameKind::Rejected {
                reason: "no blob stream handler installed".to_string(),
            },
        };
        write_postcard_frame(&mut stream, &rejection, BLOB_STREAM_WIRE_MAX_BYTES).await?;
        stream.close().await.context("close rejected blob stream")?;
        return Ok(());
    };

    let content_id = request.content_id;
    let requested_offset = request.offset;
    let idle_timeout = Duration::from_millis(request.idle_timeout_ms);
    let deadline_after =
        Duration::from_millis(request.deadline_unix_ms.saturating_sub(unix_time_ms()));
    let deadline = tokio::time::Instant::now() + deadline_after;
    let (mut reader, mut writer) = stream.split();
    let (frames_tx, mut frames_rx) = mpsc::channel(4);
    let handler_task = tokio::spawn(handler(peer, request, frames_tx));
    let mut validator = BlobStreamValidator::new(content_id, requested_offset);
    let mut close_probe = [0_u8; 1];

    let result = loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                break Ok(());
            }
            _ = tokio::time::sleep(idle_timeout) => {
                break Ok(());
            }
            frame = frames_rx.recv() => {
                let Some(frame) = frame else {
                    break validator.validate_eof().map_err(anyhow::Error::new);
                };
                if let Err(error) = validator.validate(&frame) {
                    break Err(anyhow::Error::new(error));
                }
                if let BlobStreamFrameKind::Chunk { bytes, .. } = &frame.kind {
                    if metered
                        && tokio::time::timeout_at(
                            deadline,
                            admission_permit.wait_for_blob_budget(bytes.len()),
                        )
                        .await
                        .is_err()
                    {
                        break Ok(());
                    }
                }
                let write_wait = idle_timeout.min(
                    deadline.saturating_duration_since(tokio::time::Instant::now()),
                );
                match tokio::time::timeout(
                    write_wait,
                    write_postcard_frame(&mut writer, &frame, BLOB_STREAM_WIRE_MAX_BYTES),
                ).await {
                    Ok(Ok(())) if validator.is_complete() => break Ok(()),
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => break Err(error.context("write blob frame")),
                    Err(_) => break Ok(()),
                }
            }
            close = reader.read(&mut close_probe) => {
                match close {
                    Ok(0) | Err(_) => break Ok(()),
                    Ok(_) => break Err(anyhow!("requester sent data after blob request")),
                }
            }
        }
    };

    handler_task.abort();
    let _ = handler_task.await;
    let close_result = writer.close().await.context("close blob stream");
    result?;
    close_result
}

// ---------------------------------------------------------------------------
// Driver — owns the swarm, processes commands and behaviour events.
// ---------------------------------------------------------------------------

struct Driver {
    swarm: Swarm<CombinedBehaviour>,
    capabilities: PeerCapabilities,
    local_peer_id: PeerId,
    reachability: ReachabilityConfig,
    nat_reachability: NatReachability,
    observed_addresses: Vec<Multiaddr>,
    connection_paths: HashMap<ConnectionId, ReachabilityConnection>,
    /// Direct connections whose remote address is on a private network.
    local_connections: HashSet<ConnectionId>,
    ping_failures: HashMap<ConnectionId, u8>,
    peer_transport_metrics: Arc<RwLock<HashMap<PeerId, PeerTransportMetrics>>>,
    local_bootstrap: bool,
    direct_listeners: HashMap<ListenerId, bool>,
    local_kademlia_addresses: LocalKademliaAddresses,
    pending_relay_listens: Vec<PendingRelayListen>,
    pending_provider_queries: HashMap<QueryId, PendingProviderQuery>,
    pending_rendezvous_registrations: PendingRendezvousRegistrations,
    pending_rendezvous_discoveries: PendingRendezvousDiscoveries,
    /// One bounded cookie per public relay, so repeated bounded discovery
    /// rotates through its registration set instead of revisiting page one.
    public_discovery_cursors: HashMap<PeerId, PublicDiscoveryCursor>,
    /// Outstanding SendJobOffer requests, keyed by libp2p's outbound id.
    pending_offers: HashMap<OutboundRequestId, oneshot::Sender<Result<JobResponse>>>,
    /// Outstanding GetKadRecord queries. Each entry pairs a Kademlia
    /// `QueryId` with the reply channel the caller is awaiting and the
    /// running accumulation of unique record payloads (the same peer can
    /// report a record more than once; we de-dupe before replying).
    pending_get_records: HashMap<QueryId, PendingGetRecord>,
    /// Locally published before we had a route. Keep only keys so a refresh
    /// replaces the pending value and an inbound record is never republished.
    cold_publications: HashSet<libp2p::kad::RecordKey>,
    /// Outstanding outbound JobRelay requests.
    pending_relays: HashMap<OutboundRequestId, oneshot::Sender<Result<JobRelayResponse>>>,
    /// Inbound JobRelay handler. `None` → refuse every inbound request.
    job_relay_handler: Option<JobRelayHandler>,
    /// SEC-06: completed inbound-relay responses flow back from the spawned
    /// handler tasks here so the driver can call `send_response` without ever
    /// awaiting the (slow, GPU-heavy) handler itself. Decouples relay
    /// execution from the swarm event loop — one slow job no longer stalls
    /// peer connectivity.
    relay_reply_tx: mpsc::Sender<(ResponseChannel<JobRelayResponse>, JobRelayResponse)>,
    /// Fired once per connection, after the first Identify on it is received
    /// and registered with Kademlia.
    peer_connect_handler: Arc<std::sync::RwLock<Option<PeerConnectHandler>>>,
    /// Open connections already reported to `peer_connect_handler`. An entry
    /// is removed when its connection closes. Keyed by connection, not by
    /// peer: a peer that restarts can reconnect while its dead connection
    /// still looks open here, and that new connection must be reported.
    peer_connect_notified: HashSet<ConnectionId>,
}

/// Local routes with explicit provenance, stored with the destination PeerId.
#[derive(Default)]
struct LocalKademliaAddresses {
    bootstrap: HashSet<(PeerId, Multiaddr)>,
    mdns: HashSet<(PeerId, Multiaddr)>,
}

impl LocalKademliaAddresses {
    fn permits(&self, peer: PeerId, address: &Multiaddr, allow_local: bool) -> bool {
        is_kademlia_routable_addr(address, allow_local) || {
            let route = (peer, address.clone());
            self.bootstrap.contains(&route) || self.mdns.contains(&route)
        }
    }
}

struct PendingRelayListen {
    relay_peer: PeerId,
    address: Multiaddr,
    reply: oneshot::Sender<Result<()>>,
    deadline: tokio::time::Instant,
}

enum ProviderReply {
    Publish(oneshot::Sender<Result<()>>),
    Lookup(oneshot::Sender<Result<Vec<PeerId>>>),
}

struct PendingProviderQuery {
    reply: ProviderReply,
    peers: Vec<PeerId>,
    deadline: tokio::time::Instant,
}

impl PendingProviderQuery {
    fn insert(&mut self, peer: PeerId) {
        if self.peers.len() < MAX_PROVIDER_PEERS_PER_QUERY && !self.peers.contains(&peer) {
            self.peers.push(peer);
        }
    }

    fn is_closed(&self) -> bool {
        match &self.reply {
            ProviderReply::Publish(reply) => reply.is_closed(),
            ProviderReply::Lookup(reply) => reply.is_closed(),
        }
    }

    fn complete(mut self, error: Option<anyhow::Error>) {
        match self.reply {
            ProviderReply::Publish(reply) => {
                let _ = reply.send(error.map_or(Ok(()), Err));
            }
            ProviderReply::Lookup(reply) => {
                self.peers.sort_unstable();
                let result = match error {
                    Some(error) if self.peers.is_empty() => Err(error),
                    _ => Ok(self.peers),
                };
                let _ = reply.send(result);
            }
        }
    }
}

/// A circuit reservation must use an established direct control connection.
/// Otherwise relay-client's dial can collide with an already-pending bootstrap
/// dial, close the reservation listener, and leave no circuit to advertise.
fn relay_control_peer(address: &Multiaddr) -> Option<(PeerId, Multiaddr)> {
    let mut control = Multiaddr::empty();
    for protocol in address.iter() {
        if matches!(protocol, Protocol::P2pCircuit) {
            return match control.iter().last() {
                Some(Protocol::P2p(peer)) => Some((peer, control)),
                _ => None,
            };
        }
        control.push(protocol);
    }
    None
}

type RendezvousRegistrationKey = (PeerId, rendezvous::Namespace);
type RendezvousDiscoveryKey = (PeerId, Option<rendezvous::Namespace>);
struct PublicDiscoveryCursor {
    cookie: Option<rendezvous::Cookie>,
    page_limit: u64,
}

type PendingRendezvousRegistrations =
    HashMap<RendezvousRegistrationKey, Vec<oneshot::Sender<Result<()>>>>;
type PendingRendezvousDiscoveries =
    HashMap<RendezvousDiscoveryKey, Vec<oneshot::Sender<Result<Vec<RendezvousPeer>>>>>;

/// Accumulator for an outstanding `GetKadRecord` query.
///
/// libp2p emits multiple `OutboundQueryProgressed` events as the iterative
/// query walks the kbucket tree — one per peer that responded — and the
/// driver folds each value into `values` before sending the final reply
/// when `step.last` is set.
/// Bounded deadlines for iterative Kademlia reads. On NATted WAN/LAN fleets,
/// one unreachable k-bucket peer can delay `step.last` for 10–60s even after
/// reachable peers have already answered; tightening the deadline after the
/// first hit still collects concurrent peer replies (preserving equivocation
/// checks) without discarding valid records on caller timeout.
const KAD_GET_RECORD_TIMEOUT: Duration = Duration::from_secs(4);
const KAD_GET_RECORD_POST_HIT_GRACE: Duration = Duration::from_millis(500);
const KAD_GET_PROVIDERS_TIMEOUT: Duration = Duration::from_secs(4);
const KAD_GET_PROVIDERS_POST_HIT_GRACE: Duration = Duration::from_millis(1000);

struct PendingGetRecord {
    reply: oneshot::Sender<Result<Vec<Vec<u8>>>>,
    values: Vec<Vec<u8>>,
    total_bytes: usize,
    truncated: bool,
    deadline: tokio::time::Instant,
}

impl PendingGetRecord {
    fn insert_bounded(&mut self, value: Vec<u8>) {
        if value.is_empty() || value.len() > MAX_KAD_RECORD_VALUE_BYTES {
            self.truncated = true;
            return;
        }
        if self.values.contains(&value) {
            return;
        }
        let Some(projected_bytes) = self.total_bytes.checked_add(value.len()) else {
            self.truncated = true;
            return;
        };
        if self.values.len() >= MAX_KAD_RECORD_VALUES_PER_QUERY
            || projected_bytes > MAX_KAD_RECORD_BYTES_PER_QUERY
        {
            self.truncated = true;
            return;
        }
        self.total_bytes = projected_bytes;
        self.values.push(value);
    }
}

fn validate_kad_record_key(key: &[u8]) -> Result<()> {
    if key.is_empty() || key.len() > MAX_KAD_RECORD_KEY_BYTES {
        return Err(anyhow!(
            "Kademlia record key must be within 1..={MAX_KAD_RECORD_KEY_BYTES} bytes"
        ));
    }
    Ok(())
}

impl Driver {
    fn allow_local_kademlia_addresses(&self) -> bool {
        self.local_bootstrap
            || (!self.direct_listeners.is_empty()
                && self.direct_listeners.values().all(|local| *local))
    }

    fn add_kademlia_address(&mut self, peer: PeerId, address: &Multiaddr) {
        if Some(peer) != self.reachability.public_consumer_excluded_peer
            && self.permits_peer_address(address)
            && is_kademlia_routable_addr(address, self.allow_local_kademlia_addresses())
        {
            self.swarm
                .behaviour_mut()
                .kademlia
                .add_address(&peer, address.clone());
        }
    }

    fn prune_local_kademlia_addresses(&mut self) {
        let local = &self.local_kademlia_addresses;
        let kad = &mut self.swarm.behaviour_mut().kademlia;
        let mut rejected = Vec::new();
        for bucket in kad.kbuckets() {
            for entry in bucket.iter() {
                let peer = *entry.node.key.preimage();
                rejected.extend(
                    entry
                        .node
                        .value
                        .iter()
                        .filter(|addr| !local.permits(peer, addr, false))
                        .map(|addr| (peer, addr.clone())),
                );
            }
        }
        for (peer, address) in rejected {
            kad.remove_address(&peer, &address);
        }
    }

    fn has_direct_connection(&self, peer: &PeerId) -> bool {
        self.connection_paths.values().any(|connection| {
            connection.peer_id == *peer
                && matches!(
                    connection.path,
                    ReachabilityPath::Direct | ReachabilityPath::Dcutr
                )
        })
    }

    fn expire_listen_address(&mut self, address: &Multiaddr) {
        self.swarm.remove_external_address(address);
        self.observed_addresses
            .retain(|candidate| candidate != address);
        if self.swarm.external_addresses().next().is_none() {
            self.nat_reachability = NatReachability::Unknown;
        }
    }

    fn listen(&mut self, raw: String, reply: oneshot::Sender<Result<()>>) {
        let address = match raw.parse::<Multiaddr>() {
            Ok(address) => address,
            Err(error) => {
                let _ = reply.send(Err(anyhow!("parse listen address: {error}")));
                return;
            }
        };
        let relay = relay_control_peer(&address);
        if self.reachability.public_consumer_only {
            let _ = reply.send(Err(anyhow!(
                "dedicated public consumer refuses all listeners and relay reservations"
            )));
            return;
        }
        if self.reachability.outbound_only && relay.is_none() {
            let _ = reply.send(Err(anyhow!("outbound-only mode refuses direct listeners")));
            return;
        }
        if let Some((relay_peer, control_address)) = relay {
            if !self.has_direct_connection(&relay_peer) {
                if self.pending_relay_listens.len() >= MAX_PENDING_RELAY_LISTENS {
                    let _ = reply.send(Err(anyhow!("relay-listener operation capacity reached")));
                    return;
                }
                let options = DialOpts::peer_id(relay_peer)
                    .condition(PeerCondition::NotDialing)
                    .addresses(vec![control_address])
                    .build();
                match self.swarm.dial(options) {
                    Ok(()) | Err(libp2p::swarm::DialError::DialPeerConditionFalse(_)) => {
                        self.pending_relay_listens.push(PendingRelayListen {
                            relay_peer,
                            address,
                            reply,
                            deadline: tokio::time::Instant::now() + DISCOVERY_OPERATION_TIMEOUT,
                        });
                    }
                    Err(error) => {
                        let _ = reply.send(Err(anyhow!("connect relay control peer: {error}")));
                    }
                }
                return;
            }
        }
        let result = self
            .swarm
            .listen_on(address.clone())
            .map(|listener_id| {
                // A wildcard bind conveys no information about WAN reachability.
                if !is_wildcard_bind(&address)
                    && !address
                        .iter()
                        .any(|part| matches!(part, Protocol::P2pCircuit))
                {
                    let was_local = self.allow_local_kademlia_addresses();
                    self.direct_listeners
                        .insert(listener_id, is_local_bind(&address));
                    if was_local && !self.allow_local_kademlia_addresses() {
                        self.prune_local_kademlia_addresses();
                    }
                }
                info!("Listening on: {}", address);
            })
            .map_err(anyhow::Error::from);
        let _ = reply.send(result);
    }

    fn finish_relay_listens(&mut self, peer: PeerId, failure: Option<&str>) {
        let pending = std::mem::take(&mut self.pending_relay_listens);
        for request in pending {
            if request.relay_peer != peer {
                self.pending_relay_listens.push(request);
                continue;
            }
            if request.reply.is_closed() {
                continue;
            }
            if let Some(reason) = failure {
                let _ = request
                    .reply
                    .send(Err(anyhow!("relay control connection failed: {reason}")));
            } else if request.deadline <= tokio::time::Instant::now() {
                let _ = request
                    .reply
                    .send(Err(anyhow!("relay control connection timed out")));
            } else {
                let result = self
                    .swarm
                    .listen_on(request.address)
                    .map(|_| ())
                    .map_err(anyhow::Error::from);
                let _ = request.reply.send(result);
            }
        }
    }

    fn expire_operations(&mut self) {
        let now = tokio::time::Instant::now();
        let pending = std::mem::take(&mut self.pending_relay_listens);
        for request in pending {
            if request.reply.is_closed() {
                continue;
            }
            if request.deadline <= now {
                let _ = request
                    .reply
                    .send(Err(anyhow!("relay control connection timed out")));
            } else {
                self.pending_relay_listens.push(request);
            }
        }
        let expired = self
            .pending_provider_queries
            .iter()
            .filter_map(|(id, query)| (query.deadline <= now || query.is_closed()).then_some(*id))
            .collect::<Vec<_>>();
        for id in expired {
            if let Some(mut query) = self.swarm.behaviour_mut().kademlia.query_mut(&id) {
                query.finish();
            }
            if let Some(query) = self.pending_provider_queries.remove(&id) {
                query.complete(Some(anyhow!("provider operation timed out")));
            }
        }
        let expired_records = self
            .pending_get_records
            .iter()
            .filter_map(|(id, query)| {
                (query.deadline <= now || query.reply.is_closed()).then_some(*id)
            })
            .collect::<Vec<_>>();
        for id in expired_records {
            if let Some(mut query) = self.swarm.behaviour_mut().kademlia.query_mut(&id) {
                query.finish();
            }
            if let Some(query) = self.pending_get_records.remove(&id) {
                let _ = query.reply.send(Ok(query.values));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run(
        swarm: Swarm<CombinedBehaviour>,
        mut cmd_rx: mpsc::Receiver<Command>,
        capabilities: PeerCapabilities,
        local_peer_id: PeerId,
        reachability: ReachabilityConfig,
        local_bootstrap: bool,
        local_kademlia_addresses: LocalKademliaAddresses,
        peer_transport_metrics: Arc<RwLock<HashMap<PeerId, PeerTransportMetrics>>>,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
        peer_connect_handler: Arc<std::sync::RwLock<Option<PeerConnectHandler>>>,
    ) {
        // SEC-06: channel for spawned relay-handler tasks to hand finished
        // responses back to the driver. Bounded; if it fills, the spawned
        // task awaits — which throttles inbound relay completion, never the
        // swarm loop. Sized to a small multiple of typical concurrency.
        let (relay_reply_tx, mut relay_reply_rx) =
            mpsc::channel::<(ResponseChannel<JobRelayResponse>, JobRelayResponse)>(64);

        let mut driver = Driver {
            swarm,
            capabilities,
            local_peer_id,
            reachability,
            nat_reachability: NatReachability::Unknown,
            observed_addresses: Vec::new(),
            connection_paths: HashMap::new(),
            local_connections: HashSet::new(),
            ping_failures: HashMap::new(),
            peer_transport_metrics,
            local_bootstrap,
            direct_listeners: HashMap::new(),
            local_kademlia_addresses,
            pending_relay_listens: Vec::new(),
            pending_provider_queries: HashMap::new(),
            pending_rendezvous_registrations: HashMap::new(),
            pending_rendezvous_discoveries: HashMap::new(),
            public_discovery_cursors: HashMap::new(),
            pending_offers: HashMap::new(),
            pending_get_records: HashMap::new(),
            cold_publications: HashSet::new(),
            pending_relays: HashMap::new(),
            job_relay_handler: None,
            relay_reply_tx,
            peer_connect_handler,
            peer_connect_notified: HashSet::new(),
        };

        let mut operation_expiry = tokio::time::interval(Duration::from_millis(200));
        operation_expiry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            tokio::select! {
                _ = async { let _ = shutdown_rx.wait_for(|stopped| *stopped).await; } => break,
                _ = operation_expiry.tick(), if !driver.pending_relay_listens.is_empty()
                    || !driver.pending_provider_queries.is_empty()
                    || !driver.pending_get_records.is_empty() => {
                    driver.expire_operations();
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(c) => driver.handle_command(c),
                        None => break, // All Discovery handles dropped.
                    }
                }
                // SEC-06: a spawned relay handler finished — ship its response.
                Some((channel, response)) = relay_reply_rx.recv() => {
                    driver.send_relay_response(channel, response);
                }
                event = driver.swarm.next() => {
                    match event {
                        Some(ev) => driver.handle_swarm_event(ev).await,
                        None => break,
                    }
                }
            }
        }
    }

    fn handle_command(&mut self, cmd: Command) {
        match cmd {
            Command::Listen { addr, reply } => {
                self.listen(addr, reply);
            }
            Command::ListenAddrs { reply } => {
                let _ = reply.send(self.swarm.listeners().cloned().collect());
            }
            Command::ReachabilitySnapshot { reply } => {
                let _ = reply.send(self.build_reachability_snapshot());
            }
            Command::NearbyMdnsPeers { reply } => {
                let _ = reply.send(self.nearby_mdns_peers());
            }
            #[cfg(test)]
            Command::InspectDriver(inspect) => inspect(self),
            Command::AddExternalAddress { address, reply } => {
                let result = if self.reachability.public_consumer_only {
                    Err(anyhow!(
                        "dedicated public consumer cannot advertise addresses"
                    ))
                } else if self.reachability.tor_socks5.is_some() {
                    Err(anyhow!(
                        "tor_socks5 peers cannot advertise external addresses"
                    ))
                } else if is_observable_address(&address) {
                    self.swarm.add_external_address(address);
                    Ok(())
                } else {
                    Err(anyhow!("external address is not safely dialable"))
                };
                let _ = reply.send(result);
            }
            Command::RendezvousRegister {
                rendezvous_node,
                namespace,
                ttl_seconds,
                reply,
            } => {
                if self.reachability.public_consumer_only {
                    let _ = reply.send(Err(anyhow!(
                        "dedicated public consumer cannot register with rendezvous"
                    )));
                    return;
                }
                let result = self
                    .swarm
                    .behaviour_mut()
                    .rendezvous_client
                    .as_mut()
                    .ok_or_else(|| anyhow!("rendezvous client role is disabled"))
                    .and_then(|client| {
                        client
                            .register(namespace.clone(), rendezvous_node, ttl_seconds)
                            .map_err(|error| anyhow!("start rendezvous registration: {error}"))
                    });
                match result {
                    Ok(()) => self
                        .pending_rendezvous_registrations
                        .entry((rendezvous_node, namespace))
                        .or_default()
                        .push(reply),
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            Command::RendezvousUnregister {
                rendezvous_node,
                namespace,
                reply,
            } => {
                if self.reachability.public_consumer_only {
                    let _ = reply.send(Err(anyhow!(
                        "dedicated public consumer cannot unregister with rendezvous"
                    )));
                    return;
                }
                let result = self
                    .swarm
                    .behaviour_mut()
                    .rendezvous_client
                    .as_mut()
                    .ok_or_else(|| anyhow!("rendezvous client role is disabled"))
                    .map(|client| client.unregister(namespace, rendezvous_node));
                let _ = reply.send(result);
            }
            Command::RendezvousDiscover {
                rendezvous_node,
                namespace,
                limit,
                reply,
            } => {
                if self.reachability.public_consumer_only
                    && namespace
                        .as_ref()
                        .is_none_or(|ns| ns != PUBLIC_POOL_NAMESPACE)
                {
                    let _ = reply.send(Err(anyhow!(
                        "dedicated public consumer can only discover the public pool namespace"
                    )));
                    return;
                }
                let cookie = namespace
                    .as_ref()
                    .filter(|ns| *ns == PUBLIC_POOL_NAMESPACE)
                    .and_then(|_| {
                        if !self.public_discovery_cursors.contains_key(&rendezvous_node)
                            && self.public_discovery_cursors.len() >= MAX_PUBLIC_DISCOVERY_CURSORS
                        {
                            // Relay DNS rotation must not strand cursor slots.
                            self.public_discovery_cursors.clear();
                        }
                        let cursor = self
                            .public_discovery_cursors
                            .entry(rendezvous_node)
                            .or_insert(PublicDiscoveryCursor {
                                cookie: None,
                                page_limit: limit,
                            });
                        if cursor.page_limit != limit {
                            cursor.page_limit = limit;
                            cursor.cookie = None;
                        }
                        cursor.cookie.clone()
                    });
                let result = self
                    .swarm
                    .behaviour_mut()
                    .rendezvous_client
                    .as_mut()
                    .ok_or_else(|| anyhow!("rendezvous client role is disabled"))
                    .map(|client| {
                        client.discover(namespace.clone(), cookie, Some(limit), rendezvous_node);
                    });
                match result {
                    Ok(()) => self
                        .pending_rendezvous_discoveries
                        .entry((rendezvous_node, namespace))
                        .or_default()
                        .push(reply),
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            Command::Bootstrap { reply } => {
                let res = match self.swarm.behaviour_mut().kademlia.bootstrap() {
                    Ok(_) => {
                        info!("DHT bootstrap initiated");
                        Ok(())
                    }
                    Err(e) => {
                        warn!("DHT bootstrap failed (normal for standalone nodes): {}", e);
                        warn!("Node will wait for incoming connections or manual peer additions");
                        if !self.reachability.outbound_only {
                            info!("mDNS is active for local network peer discovery");
                        }
                        Ok(()) // Not fatal.
                    }
                };
                let _ = reply.send(res);
            }
            Command::Dial { addr, reply } => {
                let res = (|| -> Result<()> {
                    let multiaddr: Multiaddr =
                        addr.parse().context("Failed to parse peer address")?;
                    if self
                        .reachability
                        .public_consumer_excluded_peer
                        .is_some_and(|peer| {
                            multiaddr.iter().any(|part| part == Protocol::P2p(peer))
                        })
                    {
                        return Err(anyhow!(
                            "dedicated public consumer cannot dial its persistent peer"
                        ));
                    }
                    if self.reachability.tor_socks5.is_some()
                        && !self.permits_peer_address(&multiaddr)
                    {
                        return Err(anyhow!(
                            "peer address is blocked in Tor SOCKS5 mode (private/LAN/QUIC not permitted): {multiaddr}"
                        ));
                    }
                    // Multiaddr's implicit DialOpts conversion uses Always,
                    // even when its terminal /p2p pins a peer. Maintenance
                    // may repeatedly dial the same relay; coalesce those
                    // requests without widening the supplied address set.
                    let options = match multiaddr.iter().last() {
                        Some(Protocol::P2p(peer)) => DialOpts::peer_id(peer)
                            .condition(PeerCondition::DisconnectedAndNotDialing)
                            .addresses(vec![multiaddr.clone()])
                            .build(),
                        _ => multiaddr.clone().into(),
                    };
                    match self.swarm.dial(options) {
                        Ok(()) => {
                            info!("Dialing peer at: {}", multiaddr);
                            Ok(())
                        }
                        Err(libp2p::swarm::DialError::DialPeerConditionFalse(
                            PeerCondition::DisconnectedAndNotDialing,
                        )) => Ok(()),
                        Err(error) => Err(error.into()),
                    }
                })();
                let _ = reply.send(res);
            }
            Command::SeedPairPeerAddresses {
                peer,
                addresses,
                reply,
            } => {
                let _ = reply.send(self.seed_pair_peer_addresses(peer, addresses));
            }
            Command::SeedPublicPeerAddresses { addresses, reply } => {
                if !self.reachability.public_consumer_only {
                    let _ = reply.send(Err(anyhow!(
                        "public peer seeds require dedicated public consumer mode"
                    )));
                    return;
                }
                let mut seed_routes = HashMap::<PeerId, Vec<Multiaddr>>::new();
                for (peer, mut address) in addresses {
                    if peer == self.local_peer_id
                        || Some(peer) == self.reachability.public_consumer_excluded_peer
                        || address.len() > 1024
                        || !self.permits_peer_address(&address)
                        || self
                            .reachability
                            .public_consumer_excluded_peer
                            .is_some_and(|excluded| {
                                address.iter().any(|part| part == Protocol::P2p(excluded))
                            })
                    {
                        continue;
                    }
                    // Rendezvous records can omit the final destination ID,
                    // including on a /p2p-circuit address. Bind it to the
                    // verified publisher; never overwrite a conflicting pin.
                    match address.iter().last() {
                        Some(Protocol::P2p(destination)) if destination != peer => continue,
                        Some(Protocol::P2p(_)) => {}
                        _ => address.push(Protocol::P2p(peer)),
                    }
                    let routes = seed_routes.entry(peer).or_default();
                    if !routes.contains(&address) {
                        routes.push(address.clone());
                    }
                    self.add_kademlia_address(peer, &address);
                    self.swarm.add_peer_address(peer, address);
                }
                self.swarm.behaviour_mut().public_seed_routes.addresses = seed_routes;
                let _ = reply.send(Ok(()));
            }
            Command::PreparePublicRelay { peer, reply } => {
                let mut waiting = Vec::new();
                let routes = self
                    .swarm
                    .behaviour()
                    .public_seed_routes
                    .addresses
                    .get(&peer)
                    .cloned()
                    .unwrap_or_default();
                let has_direct_route = routes
                    .iter()
                    .any(|address| relay_control_peer(address).is_none());
                if self.swarm.is_connected(&peer)
                    || routes
                        .iter()
                        .filter_map(relay_control_peer)
                        .any(|(relay, _)| self.has_direct_connection(&relay))
                {
                    let _ = reply.send((waiting, has_direct_route));
                    return;
                }
                for (relay, control_address) in routes.iter().filter_map(relay_control_peer) {
                    if waiting.contains(&relay) {
                        continue;
                    }
                    let opts = DialOpts::peer_id(relay)
                        .condition(PeerCondition::NotDialing)
                        .addresses(vec![control_address])
                        .build();
                    if matches!(
                        self.swarm.dial(opts),
                        Ok(()) | Err(libp2p::swarm::DialError::DialPeerConditionFalse(_))
                    ) {
                        waiting.push(relay);
                    }
                }
                let _ = reply.send((waiting, has_direct_route));
            }
            Command::AdvertiseCapabilities { reply } => {
                if self.reachability.public_consumer_only {
                    let _ = reply.send(Err(anyhow!(
                        "dedicated public consumer cannot advertise capabilities"
                    )));
                    return;
                }
                use libp2p::kad::RecordKey;
                let res = (|| -> Result<()> {
                    // Advertise one record per supported kind. Each is a
                    // (arch, kind_label) tuple so a scheduler can ask the
                    // DHT for "x86_64 + inference" peers in one query.
                    for kind in &self.capabilities.supported_kinds {
                        let kind_label = serde_json::to_string(kind)
                            .ok()
                            .and_then(|s| {
                                // serde_json renders the enum as `"wasm"`;
                                // strip the quotes for the kad key.
                                let trimmed = s.trim_matches('"').to_string();
                                if trimmed.is_empty() {
                                    None
                                } else {
                                    Some(trimmed)
                                }
                            })
                            .unwrap_or_else(|| "unknown".into());

                        let capability_key = format!(
                            "/phase/capability/{}/{}",
                            self.capabilities.arch, kind_label
                        );
                        let key = RecordKey::new(&capability_key.as_bytes());
                        self.swarm
                            .behaviour_mut()
                            .kademlia
                            .start_providing(key)
                            .context("Failed to advertise capabilities")?;
                        info!("Advertising capabilities: {}", capability_key);
                    }
                    Ok(())
                })();
                let _ = reply.send(res);
            }
            Command::DiscoverPeers {
                arch,
                kind_label,
                reply,
            } => {
                if self.reachability.public_consumer_only {
                    let _ = reply.send(Err(anyhow!(
                        "dedicated public consumer cannot discover non-public capabilities"
                    )));
                    return;
                }
                use libp2p::kad::RecordKey;
                let capability_key = format!("/phase/capability/{}/{}", arch, kind_label);
                let key = RecordKey::new(&capability_key.as_bytes());
                self.swarm.behaviour_mut().kademlia.get_providers(key);
                info!("Discovering peers with capability: {}", capability_key);
                let _ = reply.send(Ok(()));
            }
            Command::PublishKadRecord { key, value, reply } => {
                if self.reachability.public_consumer_only {
                    let _ = reply.send(Err(anyhow!(
                        "dedicated public consumer cannot publish DHT records"
                    )));
                    return;
                }
                use libp2p::kad::{Quorum, Record, RecordKey};
                let res = (|| -> Result<()> {
                    let record_key = RecordKey::new(&key);
                    let kad = &mut self.swarm.behaviour_mut().kademlia;
                    // put_record inserts synchronously, even with zero peers.
                    // Remote quorum is a separate, asynchronous result.
                    let query = kad
                        .put_record(Record::new(record_key.clone(), value.clone()), Quorum::One)?;
                    anyhow::ensure!(
                        kad.store_mut()
                            .get(&record_key)
                            .is_some_and(|stored| stored.publisher == Some(self.local_peer_id)
                                && stored.value == value),
                        "Kademlia local record insertion failed"
                    );
                    let cold = kad.kbuckets().next().is_none();
                    if cold {
                        self.cold_publications.insert(record_key);
                    }
                    info!(target: "phase_net::publication", ?query, cold, "Kademlia put_record verified in local store");
                    Ok(())
                })();
                if res.is_err() {
                    info!(target: "phase_net::publication", "Kademlia put_record failed locally");
                }
                let _ = reply.send(res);
            }
            Command::GetKadRecord { key, reply } => {
                use libp2p::kad::RecordKey;
                let record_key = RecordKey::new(&key);
                let query_id = self.swarm.behaviour_mut().kademlia.get_record(record_key);
                self.pending_get_records.insert(
                    query_id,
                    PendingGetRecord {
                        reply,
                        values: Vec::new(),
                        total_bytes: 0,
                        truncated: false,
                        deadline: tokio::time::Instant::now() + KAD_GET_RECORD_TIMEOUT,
                    },
                );
            }
            Command::StartProvidingKey { key, reply } => {
                if self.reachability.public_consumer_only {
                    let _ = reply.send(Err(anyhow!(
                        "dedicated public consumer cannot publish DHT providers"
                    )));
                    return;
                }
                if self.pending_provider_queries.len() >= MAX_PENDING_PROVIDER_QUERIES {
                    let _ = reply.send(Err(anyhow!("provider operation capacity reached")));
                    return;
                }
                let result = validate_kad_record_key(&key).and_then(|()| {
                    self.swarm
                        .behaviour_mut()
                        .kademlia
                        .start_providing(libp2p::kad::RecordKey::new(&key))
                        .map_err(|error| anyhow!("start provider advertisement: {error}"))
                });
                match result {
                    Ok(query) => {
                        self.pending_provider_queries.insert(
                            query,
                            PendingProviderQuery {
                                reply: ProviderReply::Publish(reply),
                                peers: Vec::new(),
                                deadline: tokio::time::Instant::now() + DISCOVERY_OPERATION_TIMEOUT,
                            },
                        );
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            Command::GetProviderPeers { key, reply } => {
                if self.reachability.public_consumer_only {
                    let _ = reply.send(Err(anyhow!(
                        "dedicated public consumer cannot discover DHT providers"
                    )));
                    return;
                }
                if let Err(error) = validate_kad_record_key(&key) {
                    let _ = reply.send(Err(error));
                    return;
                }
                if self.pending_provider_queries.len() >= MAX_PENDING_PROVIDER_QUERIES {
                    let _ = reply.send(Err(anyhow!("provider operation capacity reached")));
                    return;
                }
                let query = self
                    .swarm
                    .behaviour_mut()
                    .kademlia
                    .get_providers(libp2p::kad::RecordKey::new(&key));
                self.pending_provider_queries.insert(
                    query,
                    PendingProviderQuery {
                        reply: ProviderReply::Lookup(reply),
                        peers: Vec::new(),
                        deadline: tokio::time::Instant::now() + KAD_GET_PROVIDERS_TIMEOUT,
                    },
                );
            }
            Command::SendJobOffer { peer, offer, reply } => {
                let req_id = self
                    .swarm
                    .behaviour_mut()
                    .job_offer
                    .send_request(&peer, offer);
                self.pending_offers.insert(req_id, reply);
            }
            Command::EvaluateOffer { offer, reply } => {
                let response = self.evaluate_offer(offer);
                let _ = reply.send(response);
            }
            Command::SendJobRelay {
                peer,
                request,
                reply,
            } => {
                let req_id = self
                    .swarm
                    .behaviour_mut()
                    .job_relay
                    .send_request(&peer, request);
                self.pending_relays.insert(req_id, reply);
            }
            Command::SetJobRelayHandler { handler } => {
                self.job_relay_handler = handler;
            }
        }
    }

    async fn handle_swarm_event(&mut self, event: SwarmEvent<CombinedBehaviourEvent>) {
        match event {
            SwarmEvent::Behaviour(CombinedBehaviourEvent::Kademlia(kad)) => {
                self.handle_kad_event(kad);
            }
            SwarmEvent::Behaviour(CombinedBehaviourEvent::Mdns(mdns_ev)) => {
                self.handle_mdns_event(mdns_ev);
            }
            SwarmEvent::Behaviour(CombinedBehaviourEvent::RelayClient(event)) => {
                self.handle_relay_client_event(event);
            }
            SwarmEvent::Behaviour(CombinedBehaviourEvent::RelayServer(event)) => {
                debug!(?event, "reachability: relay-server event");
            }
            SwarmEvent::Behaviour(CombinedBehaviourEvent::Dcutr(event)) => {
                self.handle_dcutr_event(event);
            }
            SwarmEvent::Behaviour(CombinedBehaviourEvent::Identify(event)) => {
                self.handle_identify_event(event);
            }
            SwarmEvent::Behaviour(CombinedBehaviourEvent::Ping(event)) => match event.result {
                Ok(rtt) => {
                    self.ping_failures.remove(&event.connection);
                    let rtt_ms = (rtt.as_millis() as u64).clamp(1, MAX_RECORDED_RTT_MS);
                    let path = self
                        .connection_paths
                        .get(&event.connection)
                        .map(|c| c.path)
                        .unwrap_or(ReachabilityPath::Unknown);
                    if let Ok(mut metrics) = self.peer_transport_metrics.write() {
                        if metrics.contains_key(&event.peer)
                            || metrics.len() < MAX_TRACKED_PEER_METRICS
                        {
                            metrics
                                .entry(event.peer)
                                .and_modify(|entry| {
                                    // Prefer best observed path and only smooth RTT from
                                    // connections at least as good as the current best path.
                                    let incoming_rank = path_rank(path);
                                    let current_rank = path_rank(entry.path);
                                    if incoming_rank > current_rank {
                                        entry.path = path;
                                        entry.rtt_ms = Some(rtt_ms);
                                    } else if incoming_rank == current_rank {
                                        entry.rtt_ms = Some(match entry.rtt_ms {
                                            Some(prev) => (prev.saturating_add(rtt_ms)) / 2,
                                            None => rtt_ms,
                                        });
                                    }
                                })
                                .or_insert(PeerTransportMetrics {
                                    path,
                                    rtt_ms: Some(rtt_ms),
                                });
                        }
                    }
                }
                Err(ping::Failure::Unsupported) => {
                    // Pre-Wave-B peers (including relays/helpers not yet upgraded)
                    // do not negotiate `/ipfs/ping/1.0.0`; never treat that as dead.
                    self.ping_failures.remove(&event.connection);
                }
                Err(error) => {
                    let count = self
                        .ping_failures
                        .entry(event.connection)
                        .and_modify(|c| *c = c.saturating_add(1))
                        .or_insert(1);
                    if *count >= 2 {
                        debug!(
                            peer = %event.peer,
                            connection = ?event.connection,
                            failures = *count,
                            %error,
                            "reachability: consecutive ping failures; closing unresponsive connection"
                        );
                        self.ping_failures.remove(&event.connection);
                        let _ = self.swarm.close_connection(event.connection);
                    } else {
                        debug!(
                            peer = %event.peer,
                            connection = ?event.connection,
                            failures = *count,
                            %error,
                            "reachability: transient ping failure; awaiting confirmation"
                        );
                    }
                }
            },
            SwarmEvent::Behaviour(CombinedBehaviourEvent::AutonatClient(event)) => {
                self.handle_autonat_client_event(event);
            }
            SwarmEvent::Behaviour(CombinedBehaviourEvent::AutonatServer(event)) => {
                debug!(?event, "reachability: AutoNAT-server probe event");
            }
            SwarmEvent::Behaviour(CombinedBehaviourEvent::RendezvousClient(event)) => {
                self.handle_rendezvous_client_event(event);
            }
            SwarmEvent::Behaviour(CombinedBehaviourEvent::RendezvousServer(event)) => {
                debug!(?event, "reachability: rendezvous-server event");
            }
            SwarmEvent::Behaviour(CombinedBehaviourEvent::JobOffer(rr)) => {
                self.handle_job_offer_event(rr);
            }
            SwarmEvent::Behaviour(CombinedBehaviourEvent::JobRelay(rr)) => {
                self.handle_job_relay_event(rr);
            }
            SwarmEvent::NewListenAddr { address, .. } => {
                info!("Listening on new address: {}", address);
                if address
                    .iter()
                    .any(|part| matches!(part, Protocol::P2pCircuit))
                {
                    info!("Circuit-relay reservation exposed address: {}", address);
                }
            }
            SwarmEvent::ExpiredListenAddr { address, .. } => {
                if address
                    .iter()
                    .any(|part| matches!(part, Protocol::P2pCircuit))
                {
                    warn!(%address, "circuit-relay reservation address expired");
                }
                self.expire_listen_address(&address);
            }
            SwarmEvent::ListenerClosed {
                listener_id,
                addresses,
                reason,
                ..
            } => {
                let was_local = self.allow_local_kademlia_addresses();
                self.direct_listeners.remove(&listener_id);
                if was_local && !self.allow_local_kademlia_addresses() {
                    self.prune_local_kademlia_addresses();
                }
                for address in &addresses {
                    if address
                        .iter()
                        .any(|part| matches!(part, Protocol::P2pCircuit))
                    {
                        warn!(%address, ?reason, "circuit-relay listener closed; maintenance will re-reserve");
                    }
                    self.expire_listen_address(address);
                }
            }
            SwarmEvent::ConnectionEstablished {
                peer_id,
                connection_id,
                endpoint,
                ..
            } => {
                let path = if endpoint.is_relayed() {
                    ReachabilityPath::Relayed
                } else {
                    ReachabilityPath::Direct
                };
                if !endpoint.is_relayed() && is_local_bind(endpoint.get_remote_address()) {
                    self.local_connections.insert(connection_id);
                }
                self.connection_paths
                    .insert(connection_id, ReachabilityConnection { peer_id, path });
                info!(%peer_id, ?path, "Connected to peer");
                if !endpoint.is_relayed() {
                    self.finish_relay_listens(peer_id, None);
                }
            }
            SwarmEvent::OutgoingConnectionError {
                peer_id: Some(peer),
                error,
                ..
            } => {
                // A competing behaviour may skip its dial because the
                // bootstrap control dial is pending. That is not a failure
                // of the control connection we are waiting for.
                if !matches!(error, libp2p::swarm::DialError::DialPeerConditionFalse(_))
                    && !self.has_direct_connection(&peer)
                {
                    self.finish_relay_listens(peer, Some(&error.to_string()));
                }
                debug!(%peer, %error, "outbound connection failed");
            }
            SwarmEvent::ConnectionClosed {
                peer_id,
                connection_id,
                cause,
                ..
            } => {
                self.connection_paths.remove(&connection_id);
                self.local_connections.remove(&connection_id);
                self.ping_failures.remove(&connection_id);
                self.peer_connect_notified.remove(&connection_id);
                let best_remaining = self
                    .connection_paths
                    .values()
                    .filter(|conn| conn.peer_id == peer_id)
                    .map(|conn| conn.path)
                    .max_by_key(|p| path_rank(*p));
                if let Ok(mut metrics) = self.peer_transport_metrics.write() {
                    match best_remaining {
                        Some(path) => {
                            if let Some(entry) = metrics.get_mut(&peer_id) {
                                if path_rank(path) < path_rank(entry.path) {
                                    entry.rtt_ms = None;
                                }
                                entry.path = path;
                            }
                        }
                        None => {
                            metrics.remove(&peer_id);
                        }
                    }
                }
                debug!("Connection closed to {}: {:?}", peer_id, cause);
            }
            SwarmEvent::NewExternalAddrCandidate { address } => {
                self.track_observed_address(address);
            }
            SwarmEvent::ExternalAddrConfirmed { address } => {
                self.track_observed_address(address);
                self.nat_reachability = NatReachability::Public;
            }
            SwarmEvent::ExternalAddrExpired { address } => {
                self.observed_addresses
                    .retain(|candidate| candidate != &address);
                if self.swarm.external_addresses().next().is_none() {
                    self.nat_reachability = NatReachability::Unknown;
                }
            }
            SwarmEvent::NewExternalAddrOfPeer { peer_id, address } => {
                if self.permits_peer_address(&address) {
                    self.add_kademlia_address(peer_id, &address);
                    self.swarm.add_peer_address(peer_id, address);
                }
            }
            other => {
                debug!("Other swarm event: {:?}", other);
            }
        }
    }

    fn handle_relay_client_event(&mut self, event: relay::client::Event) {
        match event {
            relay::client::Event::ReservationReqAccepted {
                relay_peer_id,
                renewal,
                limit,
            } => {
                info!(%relay_peer_id, renewal, ?limit, "reachability: relay reservation accepted");
            }
            relay::client::Event::OutboundCircuitEstablished {
                relay_peer_id,
                limit,
            } => {
                info!(%relay_peer_id, ?limit, "reachability: outbound relay circuit established");
            }
            relay::client::Event::InboundCircuitEstablished { src_peer_id, limit } => {
                info!(%src_peer_id, ?limit, "reachability: inbound relay circuit established");
            }
        }
    }

    fn handle_dcutr_event(&mut self, event: dcutr::Event) {
        match event.result {
            Ok(connection_id) => {
                self.connection_paths.insert(
                    connection_id,
                    ReachabilityConnection {
                        peer_id: event.remote_peer_id,
                        path: ReachabilityPath::Dcutr,
                    },
                );
                info!(
                    peer_id = %event.remote_peer_id,
                    ?connection_id,
                    "reachability: DCUtR established a direct connection"
                );
            }
            Err(error) => {
                debug!(
                    peer_id = %event.remote_peer_id,
                    %error,
                    "reachability: DCUtR did not establish a direct connection"
                );
            }
        }
    }

    fn handle_identify_event(&mut self, event: identify::Event) {
        match event {
            identify::Event::Received {
                peer_id,
                connection_id,
                info,
            } => {
                self.track_observed_address(info.observed_addr);
                for address in info.listen_addrs {
                    if !self.permits_peer_address(&address) {
                        continue;
                    }
                    self.add_kademlia_address(peer_id, &address);
                    self.swarm.add_peer_address(peer_id, address);
                }
                // Notify once per connection, after Identify has registered
                // the peer's addresses with Kademlia, so a republish pass can
                // reach it. libp2p-identify re-sends Identify every 5 minutes
                // and on pushes; those repeats are not new connections.
                if self.peer_connect_notified.insert(connection_id) {
                    let peer_connect = self
                        .peer_connect_handler
                        .read()
                        .ok()
                        .and_then(|slot| slot.as_ref().cloned());
                    if let Some(handler) = peer_connect {
                        handler(peer_id);
                    }
                }
            }
            identify::Event::Error { peer_id, error, .. } => {
                debug!(%peer_id, %error, "reachability: identify exchange failed");
            }
            identify::Event::Sent { .. } | identify::Event::Pushed { .. } => {}
        }
    }

    fn handle_autonat_client_event(&mut self, event: autonat::v2::client::Event) {
        let autonat::v2::client::Event {
            tested_addr,
            server,
            result,
            ..
        } = event;
        self.track_observed_address(tested_addr.clone());
        match result {
            Ok(()) => {
                self.nat_reachability = NatReachability::Public;
                info!(%server, address = %tested_addr, "reachability: AutoNAT dial-back succeeded");
            }
            Err(error) => {
                if self.nat_reachability != NatReachability::Public {
                    self.nat_reachability = NatReachability::Private;
                }
                debug!(%server, address = %tested_addr, %error, "reachability: AutoNAT dial-back failed");
            }
        }
    }

    fn handle_rendezvous_client_event(&mut self, event: rendezvous::client::Event) {
        match event {
            rendezvous::client::Event::Registered {
                rendezvous_node,
                ttl,
                namespace,
            } => {
                if let Some(waiters) = self
                    .pending_rendezvous_registrations
                    .remove(&(rendezvous_node, namespace.clone()))
                {
                    for waiter in waiters {
                        let _ = waiter.send(Ok(()));
                    }
                }
                info!(%rendezvous_node, %namespace, ttl, "reachability: rendezvous registration accepted");
            }
            rendezvous::client::Event::RegisterFailed {
                rendezvous_node,
                namespace,
                error,
            } => {
                if let Some(waiters) = self
                    .pending_rendezvous_registrations
                    .remove(&(rendezvous_node, namespace.clone()))
                {
                    let message = format!("rendezvous registration failed: {error:?}");
                    for waiter in waiters {
                        let _ = waiter.send(Err(anyhow!(message.clone())));
                    }
                }
                warn!(%rendezvous_node, %namespace, ?error, "reachability: rendezvous registration failed");
            }
            rendezvous::client::Event::Discovered {
                rendezvous_node,
                registrations,
                cookie,
            } => {
                let namespace = cookie.namespace().cloned();
                let mut result_limit = MAX_RENDEZVOUS_DISCOVER_RESULTS;
                if namespace
                    .as_ref()
                    .is_some_and(|ns| ns == PUBLIC_POOL_NAMESPACE)
                {
                    if let Some(cursor) = self.public_discovery_cursors.get_mut(&rendezvous_node) {
                        let used_cookie = cursor.cookie.take().is_some();
                        result_limit = cursor.page_limit;
                        if registrations.is_empty() && used_cookie {
                            // A full last page can only be recognized by
                            // probing the empty continuation. Return page one
                            // instead of presenting a spurious empty catalog.
                            if let Some(client) =
                                self.swarm.behaviour_mut().rendezvous_client.as_mut()
                            {
                                client.discover(
                                    namespace.clone(),
                                    None,
                                    Some(result_limit),
                                    rendezvous_node,
                                );
                                return;
                            }
                        } else if registrations.len() as u64 >= result_limit {
                            // Full page: advance cursor on the next call.
                            cursor.cookie = Some(cookie);
                        }
                    }
                }
                let excluded_peer = self.reachability.public_consumer_excluded_peer;
                let peers = registrations
                    .into_iter()
                    .take(result_limit as usize)
                    .filter(|registration| Some(registration.record.peer_id()) != excluded_peer)
                    .map(|registration| {
                        let peer_id = registration.record.peer_id();
                        let addresses: Vec<_> = registration
                            .record
                            .addresses()
                            .iter()
                            .filter(|address| self.permits_peer_address(address))
                            .cloned()
                            .collect();
                        for address in &addresses {
                            self.add_kademlia_address(peer_id, address);
                            self.swarm.add_peer_address(peer_id, address.clone());
                        }
                        RendezvousPeer {
                            namespace: registration.namespace.to_string(),
                            peer_id,
                            addresses,
                            ttl_seconds: registration.ttl,
                        }
                    })
                    .collect::<Vec<_>>();
                if let Some(waiters) = self
                    .pending_rendezvous_discoveries
                    .remove(&(rendezvous_node, namespace))
                {
                    for waiter in waiters {
                        let _ = waiter.send(Ok(peers.clone()));
                    }
                }
            }
            rendezvous::client::Event::DiscoverFailed {
                rendezvous_node,
                namespace,
                error,
            } => {
                if namespace
                    .as_ref()
                    .is_some_and(|ns| ns == PUBLIC_POOL_NAMESPACE)
                {
                    self.public_discovery_cursors.remove(&rendezvous_node);
                }
                if let Some(waiters) = self
                    .pending_rendezvous_discoveries
                    .remove(&(rendezvous_node, namespace.clone()))
                {
                    let message = format!("rendezvous discovery failed: {error:?}");
                    for waiter in waiters {
                        let _ = waiter.send(Err(anyhow!(message.clone())));
                    }
                }
                warn!(%rendezvous_node, ?namespace, ?error, "reachability: rendezvous discovery failed");
            }
            rendezvous::client::Event::Expired { peer } => {
                debug!(%peer, "reachability: rendezvous registration expired");
            }
        }
    }

    fn permits_peer_address(&self, address: &Multiaddr) -> bool {
        if !is_observable_address(address) {
            return false;
        }
        if let Some(tor) = &self.reachability.tor_socks5 {
            return is_allowed_tor_multiaddr(address, tor.allow_private_targets_for_tests);
        }
        true
    }

    fn track_observed_address(&mut self, address: Multiaddr) {
        if !self.permits_peer_address(&address) || self.observed_addresses.contains(&address) {
            return;
        }
        if self.observed_addresses.len() == MAX_TRACKED_REACHABILITY_ADDRESSES {
            self.observed_addresses.remove(0);
        }
        self.observed_addresses.push(address);
    }

    fn build_reachability_snapshot(&self) -> ReachabilitySnapshot {
        let mut listen_addresses = self.swarm.listeners().cloned().collect::<Vec<_>>();
        let mut observed_addresses = self.observed_addresses.clone();
        let mut external_addresses = self.swarm.external_addresses().cloned().collect::<Vec<_>>();
        listen_addresses.sort_by_key(ToString::to_string);
        observed_addresses.sort_by_key(ToString::to_string);
        external_addresses.sort_by_key(ToString::to_string);

        let mut connections = self.connection_paths.values().cloned().collect::<Vec<_>>();
        connections.sort_by(|left, right| {
            left.peer_id
                .to_string()
                .cmp(&right.peer_id.to_string())
                .then_with(|| {
                    reachability_path_rank(left.path).cmp(&reachability_path_rank(right.path))
                })
        });
        let active_path = connections
            .iter()
            .map(|connection| connection.path)
            .max_by_key(|path| reachability_path_rank(*path))
            .unwrap_or(ReachabilityPath::Unknown);

        // Over Tor an inbound connection arrives from the local Tor process, so
        // a loopback address there says nothing about where the peer is.
        let local_network_peers = if self.reachability.tor_socks5.is_some() {
            Vec::new()
        } else {
            let mut peers = self
                .local_connections
                .iter()
                .filter_map(|id| self.connection_paths.get(id))
                .map(|connection| connection.peer_id)
                .collect::<Vec<_>>();
            peers.sort_unstable();
            peers.dedup();
            peers
        };

        ReachabilitySnapshot {
            role: self.reachability.role,
            outbound_only: self.reachability.outbound_only,
            tor_socks5_active: self.reachability.tor_socks5.is_some(),
            active_path,
            nat: self.nat_reachability,
            listen_addresses,
            observed_addresses,
            external_addresses,
            connections,
            local_network_peers,
        }
    }

    fn seed_pair_peer_addresses(
        &mut self,
        peer: PeerId,
        mut addresses: Vec<Multiaddr>,
    ) -> Result<()> {
        let excluded = self.reachability.public_consumer_excluded_peer;
        if peer == self.local_peer_id || Some(peer) == excluded {
            return Err(anyhow!("pairing peer is excluded"));
        }
        for address in &mut addresses {
            if !self.permits_peer_address(address)
                || excluded.is_some_and(|id| address.iter().any(|part| part == Protocol::P2p(id)))
            {
                return Err(anyhow!("pairing peer address is not permitted"));
            }
            match address.iter().last() {
                Some(Protocol::P2p(id)) if id != peer => {
                    return Err(anyhow!("pairing peer address has a conflicting peer ID"));
                }
                Some(Protocol::P2p(_)) => {}
                _ => address.push(Protocol::P2p(peer)),
            }
        }
        for address in addresses {
            self.swarm.add_peer_address(peer, address);
        }
        Ok(())
    }

    fn nearby_mdns_peers(&self) -> Vec<NearbyMdnsPeer> {
        if !self.swarm.behaviour().mdns.is_enabled() {
            return Vec::new();
        }
        let mut peers = BTreeMap::<PeerId, Vec<Multiaddr>>::new();
        for (peer, address) in &self.local_kademlia_addresses.mdns {
            if *peer != self.local_peer_id {
                peers.entry(*peer).or_default().push(address.clone());
            }
        }
        peers
            .into_iter()
            .map(|(peer_id, mut addresses)| {
                addresses.sort_unstable();
                NearbyMdnsPeer { peer_id, addresses }
            })
            .collect()
    }

    fn handle_mdns_event(&mut self, event: mdns::Event) {
        match event {
            mdns::Event::Discovered(list) => {
                for (peer_id, multiaddr) in list {
                    info!("mDNS discovered peer: {} at {}", peer_id, multiaddr);
                    // Preserve direct, first-hand LAN routes without trusting
                    // other private addresses advertised by the same peer.
                    if is_local_bind(&multiaddr)
                        && is_observable_address(&multiaddr)
                        && !multiaddr
                            .iter()
                            .any(|part| matches!(part, Protocol::P2pCircuit))
                    {
                        if let Ok(address) = multiaddr.clone().with_p2p(peer_id) {
                            self.local_kademlia_addresses
                                .mdns
                                .insert((peer_id, address.clone()));
                            self.swarm
                                .behaviour_mut()
                                .kademlia
                                .add_address(&peer_id, address);
                        }
                    } else {
                        self.add_kademlia_address(peer_id, &multiaddr);
                    }
                    self.swarm.add_peer_address(peer_id, multiaddr);
                }
            }
            mdns::Event::Expired(list) => {
                for (peer_id, multiaddr) in list {
                    debug!("mDNS peer expired: {} at {}", peer_id, multiaddr);
                    if let Ok(address) = multiaddr.with_p2p(peer_id) {
                        let allow_local = self.allow_local_kademlia_addresses();
                        let local = &mut self.local_kademlia_addresses;
                        if local.mdns.remove(&(peer_id, address.clone()))
                            && !local.permits(peer_id, &address, allow_local)
                        {
                            self.swarm
                                .behaviour_mut()
                                .kademlia
                                .remove_address(&peer_id, &address);
                        }
                    }
                }
            }
        }
    }

    fn republish_cold_records(&mut self) {
        let kad = &mut self.swarm.behaviour_mut().kademlia;
        for key in self.cold_publications.drain() {
            let Some(record) = kad.store_mut().get(&key).map(|r| r.into_owned()) else {
                continue;
            };
            if record.publisher == Some(self.local_peer_id) {
                match kad.put_record(record, libp2p::kad::Quorum::One) {
                    Ok(query) => {
                        info!(target: "phase_net::publication", ?query, "Kademlia put_record retried after first route")
                    }
                    Err(_) => {
                        info!(target: "phase_net::publication", "Kademlia put_record retry failed locally")
                    }
                }
            }
        }
    }

    fn handle_kad_event(&mut self, event: KademliaEvent) {
        match event {
            KademliaEvent::OutboundQueryProgressed {
                id, result, step, ..
            } => {
                // Match against any in-flight `GetKadRecord` query. libp2p
                // emits one event per peer that responds plus a terminal
                // event with `step.last == true` — we fold values until the
                // terminator and only then reply to the awaiting caller.
                if let QueryResult::GetRecord(res) = result {
                    if let Some(pending) = self.pending_get_records.get_mut(&id) {
                        match res {
                            Ok(GetRecordOk::FoundRecord(rec)) => {
                                let was_truncated = pending.truncated;
                                pending.insert_bounded(rec.record.value);
                                if !pending.values.is_empty() {
                                    let grace =
                                        tokio::time::Instant::now() + KAD_GET_RECORD_POST_HIT_GRACE;
                                    pending.deadline = pending.deadline.min(grace);
                                }
                                if pending.truncated && !was_truncated {
                                    warn!(
                                        query = ?id,
                                        max_values = MAX_KAD_RECORD_VALUES_PER_QUERY,
                                        max_bytes = MAX_KAD_RECORD_BYTES_PER_QUERY,
                                        "Kademlia record query reached a transport allocation bound; extra values are dropped"
                                    );
                                }
                            }
                            Ok(GetRecordOk::FinishedWithNoAdditionalRecord { .. }) => {
                                // No new records; terminator handled below.
                            }
                            Err(e) => {
                                // `NotFound` is a normal miss, not an
                                // error — surface every other case as a
                                // log line; the caller still gets whatever
                                // values we accumulated so far.
                                debug!("get_record query {:?} returned error: {:?}", id, e);
                            }
                        }
                        if step.last {
                            // Take and reply once the iterative query has
                            // exhausted its candidates.
                            if let Some(p) = self.pending_get_records.remove(&id) {
                                let _ = p.reply.send(Ok(p.values));
                            }
                        }
                    } else {
                        debug!("get_record event for unknown query id {:?}", id);
                    }
                } else if let QueryResult::PutRecord(outcome)
                | QueryResult::RepublishRecord(outcome) = result
                {
                    if outcome.is_ok() {
                        info!(target: "phase_net::publication", query = ?id, "Kademlia put_record completed");
                    } else {
                        info!(target: "phase_net::publication", query = ?id, "Kademlia put_record failed to reach remote quorum");
                    }
                } else if let QueryResult::GetProviders(result) = result {
                    let mut error = None;
                    let mut complete = step.last;
                    if let Some(pending) = self.pending_provider_queries.get_mut(&id) {
                        match result {
                            Ok(GetProvidersOk::FoundProviders { providers, .. }) => {
                                for peer in providers {
                                    pending.insert(peer);
                                }
                                if !pending.peers.is_empty() {
                                    let grace = tokio::time::Instant::now()
                                        + KAD_GET_PROVIDERS_POST_HIT_GRACE;
                                    pending.deadline = pending.deadline.min(grace);
                                }
                                complete |= pending.peers.len() == MAX_PROVIDER_PEERS_PER_QUERY;
                            }
                            Ok(GetProvidersOk::FinishedWithNoAdditionalRecord { .. }) => {}
                            Err(failure) => {
                                error = Some(anyhow!("provider lookup failed: {failure}"));
                                complete = true;
                            }
                        }
                    }
                    if complete {
                        if let Some(mut query) = self.swarm.behaviour_mut().kademlia.query_mut(&id)
                        {
                            query.finish();
                        }
                        if let Some(pending) = self.pending_provider_queries.remove(&id) {
                            pending.complete(error);
                        }
                    }
                } else if let QueryResult::StartProviding(result) = result {
                    if let Some(pending) = self.pending_provider_queries.remove(&id) {
                        pending.complete(
                            result
                                .err()
                                .map(|error| anyhow!("provider publication failed: {error}")),
                        );
                    }
                } else {
                    debug!("Outbound query result: {:?}", result);
                }
            }
            KademliaEvent::RoutingUpdated {
                peer,
                addresses,
                is_new_peer,
                ..
            } => {
                // A known peer can acquire another address from the
                // connection handler even in manual insertion mode.
                let allow_local = self.allow_local_kademlia_addresses();
                let local = &self.local_kademlia_addresses;
                let kad = &mut self.swarm.behaviour_mut().kademlia;
                for address in addresses.iter() {
                    if !local.permits(peer, address, allow_local) {
                        kad.remove_address(&peer, address);
                    }
                }
                if is_new_peer
                    && !self.cold_publications.is_empty()
                    && kad.kbuckets().next().is_some()
                {
                    self.republish_cold_records();
                }
                debug!("Kademlia routing table updated");
            }
            KademliaEvent::InboundRequest { request } => match request {
                InboundRequest::PutRecord {
                    record: Some(record),
                    ..
                } if !self.reachability.public_consumer_only => {
                    let kad = &mut self.swarm.behaviour_mut().kademlia;
                    let local_owns_key = kad
                        .store_mut()
                        .get(&record.key)
                        .is_some_and(|existing| existing.publisher == Some(self.local_peer_id));
                    if local_owns_key {
                        debug!("Ignoring inbound Kademlia PutRecord for locally published key");
                    } else if let Err(error) = kad.store_mut().put(record) {
                        debug!(?error, "Inbound Kademlia PutRecord not stored");
                    }
                }
                InboundRequest::AddProvider {
                    record: Some(record),
                } if !self.reachability.public_consumer_only => {
                    if let Err(error) = self
                        .swarm
                        .behaviour_mut()
                        .kademlia
                        .store_mut()
                        .add_provider(record)
                    {
                        debug!(?error, "Inbound Kademlia AddProvider not stored");
                    }
                }
                _ => {}
            },
            KademliaEvent::UnroutablePeer { peer } => {
                warn!("Unroutable peer: {}", peer);
            }
            KademliaEvent::RoutablePeer { peer, address } => {
                self.add_kademlia_address(peer, &address);
            }
            KademliaEvent::PendingRoutablePeer { peer, address } => {
                debug!("Pending routable peer: {} at {}", peer, address);
            }
            _ => {}
        }
    }

    fn handle_job_offer_event(&mut self, event: request_response::Event<JobOffer, JobResponse>) {
        use request_response::{Event, Message};
        match event {
            Event::Message { message, .. } => match message {
                Message::Request {
                    request, channel, ..
                } => {
                    let response = self.evaluate_offer(request);
                    self.send_offer_response(channel, response);
                }
                Message::Response {
                    request_id,
                    response,
                } => {
                    if let Some(tx) = self.pending_offers.remove(&request_id) {
                        let _ = tx.send(Ok(response));
                    }
                }
            },
            Event::OutboundFailure {
                request_id, error, ..
            } => {
                if let Some(tx) = self.pending_offers.remove(&request_id) {
                    let _ = tx.send(Err(anyhow!("JobOffer outbound failure: {:?}", error)));
                }
            }
            Event::InboundFailure { error, .. } => {
                warn!("JobOffer inbound failure: {:?}", error);
            }
            Event::ResponseSent { .. } => {
                // Response delivery confirmed; nothing to do.
            }
        }
    }

    fn send_offer_response(
        &mut self,
        channel: ResponseChannel<JobResponse>,
        response: JobResponse,
    ) {
        if self
            .swarm
            .behaviour_mut()
            .job_offer
            .send_response(channel, response)
            .is_err()
        {
            warn!("Failed to send JobResponse — peer connection lost?");
        }
    }

    /// SEC-06: ship a finished relay response over its `ResponseChannel`.
    /// Called both inline (no-handler refusal) and from the `relay_reply_rx`
    /// select arm (spawned handler completion).
    fn send_relay_response(
        &mut self,
        channel: ResponseChannel<JobRelayResponse>,
        response: JobRelayResponse,
    ) {
        if self
            .swarm
            .behaviour_mut()
            .job_relay
            .send_response(channel, response)
            .is_err()
        {
            warn!("Failed to send JobRelayResponse — peer connection lost?");
        }
    }

    /// SEC-06: handle a relay event WITHOUT blocking the swarm loop.
    ///
    /// The inbound `Request` branch no longer `await`s the handler inline.
    /// Instead it `tokio::spawn`s the (potentially slow, GPU-heavy) handler
    /// and routes the finished response back through `relay_reply_tx`, so the
    /// driver keeps polling other peers' events while a job runs. The
    /// delivering peer's `PeerId` is threaded into the handler for SEC-01's
    /// PeerID-bind authz path.
    fn handle_job_relay_event(
        &mut self,
        event: request_response::Event<JobRelayRequest, JobRelayResponse>,
    ) {
        use request_response::{Event, Message};
        match event {
            Event::Message { peer, message, .. } => match message {
                Message::Request {
                    request, channel, ..
                } => {
                    let reply_tx = self.relay_reply_tx.clone();
                    match self.job_relay_handler.clone() {
                        Some(handler) => {
                            // Off-driver: spawn the handler so a slow job
                            // can't stall the swarm event loop.
                            tokio::spawn(async move {
                                let response = handler(peer, request.payload).await;
                                let _ = reply_tx.send((channel, response)).await;
                            });
                        }
                        None => {
                            // No handler installed → refuse closed. Send
                            // inline (cheap, no await on user code).
                            self.send_relay_response(
                                channel,
                                JobRelayResponse::Err {
                                    reason: "no job-relay handler installed".to_string(),
                                },
                            );
                        }
                    }
                }
                Message::Response {
                    request_id,
                    response,
                } => {
                    if let Some(tx) = self.pending_relays.remove(&request_id) {
                        let _ = tx.send(Ok(response));
                    }
                }
            },
            Event::OutboundFailure {
                request_id, error, ..
            } => {
                if let Some(tx) = self.pending_relays.remove(&request_id) {
                    let _ = tx.send(Err(anyhow!("JobRelay outbound failure: {:?}", error)));
                }
            }
            Event::InboundFailure { error, .. } => {
                warn!("JobRelay inbound failure: {:?}", error);
            }
            Event::ResponseSent { .. } => {}
        }
    }

    /// Match a JobOffer against this node's capabilities. Same contract as
    /// the pre-M2 `Discovery::handle_job_offer`, with the wasm-runtime
    /// string mapped through to `JobSpecKind::Wasm`.
    fn evaluate_offer(&self, offer: JobOffer) -> JobResponse {
        info!(
            "Received job offer: {} (module: {})",
            offer.job_id, offer.module_hash
        );

        // Architecture check.
        if offer.requirements.arch != self.capabilities.arch {
            return JobResponse::Rejected {
                job_id: offer.job_id,
                reason: RejectionReason::ArchMismatch {
                    required: offer.requirements.arch,
                    available: self.capabilities.arch.clone(),
                },
            };
        }

        // Workload-kind check. The wire still carries the legacy
        // `wasm_runtime` string from the November 2025 MVP — `"wasmtime-27"`
        // and the like — so phase-net maps any runtime that starts with a
        // recognised prefix onto the corresponding `JobSpecKind` and checks
        // that this node advertises support for it. Unrecognised runtimes
        // come back as `None` and are rejected, which is conservative.
        let requested_kind = classify_runtime(&offer.requirements.wasm_runtime);
        match requested_kind {
            Some(kind) if !self.capabilities.supported_kinds.contains(&kind) => {
                return JobResponse::Rejected {
                    job_id: offer.job_id,
                    reason: RejectionReason::RuntimeNotSupported {
                        required: offer.requirements.wasm_runtime,
                    },
                };
            }
            None => {
                return JobResponse::Rejected {
                    job_id: offer.job_id,
                    reason: RejectionReason::RuntimeNotSupported {
                        required: offer.requirements.wasm_runtime,
                    },
                };
            }
            _ => {}
        }

        // CPU check.
        if offer.requirements.cpu_cores > self.capabilities.cpu_count {
            return JobResponse::Rejected {
                job_id: offer.job_id,
                reason: RejectionReason::InsufficientResources {
                    missing: format!(
                        "CPU: need {}, have {}",
                        offer.requirements.cpu_cores, self.capabilities.cpu_count
                    ),
                },
            };
        }

        // Memory check.
        if offer.requirements.memory_mb > self.capabilities.memory_mb {
            return JobResponse::Rejected {
                job_id: offer.job_id,
                reason: RejectionReason::InsufficientResources {
                    missing: format!(
                        "Memory: need {} MB, have {} MB",
                        offer.requirements.memory_mb, self.capabilities.memory_mb
                    ),
                },
            };
        }

        let estimated_start = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        JobResponse::Accepted {
            job_id: offer.job_id,
            estimated_start,
            node_peer_id: self.local_peer_id.to_string(),
        }
    }
}

/// Map a wire `wasm_runtime` string onto a `JobSpecKind`. Conservative —
/// anything we don't recognise comes back as `None`, which the caller
/// treats as `RuntimeNotSupported`.
///
/// The prefix (text before the first `-`) must be a canonical `JobSpecKind`
/// wire name (`wasm`, `inference`, `embedding`, …), resolved through the
/// protocol's own serde vocabulary so phase-net never names an inference
/// backend. The only aliases are the November 2025 MVP's WASM runtime names
/// (`wasmtime-27`, `wasm3-…`), kept so that wire format stays intact.
fn classify_runtime(runtime: &str) -> Option<phase_protocol::JobSpecKind> {
    use phase_protocol::JobSpecKind;
    let prefix = runtime.split('-').next().unwrap_or("");
    match prefix {
        "wasmtime" | "wasm3" => Some(JobSpecKind::Wasm),
        "" => None,
        kind => serde_json::from_value(serde_json::Value::String(kind.to_owned())).ok(),
    }
}

fn parse_rendezvous_namespace(namespace: &str) -> Result<rendezvous::Namespace> {
    if namespace.is_empty() {
        return Err(anyhow!("rendezvous namespace cannot be empty"));
    }
    rendezvous::Namespace::new(namespace.to_owned()).map_err(|error| anyhow!(error))
}

fn reachability_path_rank(path: ReachabilityPath) -> u8 {
    match path {
        ReachabilityPath::Unknown => 0,
        ReachabilityPath::Relayed => 1,
        ReachabilityPath::Direct => 2,
        ReachabilityPath::Dcutr => 3,
    }
}

/// Conservatively accept only address shapes this swarm can actually dial.
/// Loopback and private IPs remain valid for LAN peers and deterministic tests;
/// unspecified, multicast, memory-only, zero-port, and transport-less addresses
/// are never advertised as reachability candidates.
fn is_observable_address(address: &Multiaddr) -> bool {
    let mut has_host = false;
    let mut has_tcp = false;
    let mut has_udp = false;
    let mut has_quic = false;
    let mut has_circuit = false;

    for protocol in address.iter() {
        match protocol {
            Protocol::Ip4(ip) => {
                if ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() {
                    return false;
                }
                has_host = true;
            }
            Protocol::Ip6(ip) => {
                if ip.is_unspecified() || ip.is_multicast() {
                    return false;
                }
                has_host = true;
            }
            Protocol::Dns(name) | Protocol::Dns4(name) | Protocol::Dns6(name) => {
                if name.is_empty() {
                    return false;
                }
                has_host = true;
            }
            Protocol::Onion3(onion) => {
                if onion.port() == 0 {
                    return false;
                }
                has_host = true;
                has_tcp = true;
            }
            Protocol::Tcp(port) => {
                if port == 0 {
                    return false;
                }
                has_tcp = true;
            }
            Protocol::Udp(port) => {
                if port == 0 {
                    return false;
                }
                has_udp = true;
            }
            Protocol::Quic | Protocol::QuicV1 => has_quic = true,
            Protocol::P2pCircuit => has_circuit = true,
            Protocol::Memory(_) | Protocol::Unix(_) => return false,
            _ => {}
        }
    }

    has_host && (has_tcp || (has_udp && has_quic) || has_circuit)
}

fn is_local_ipv4(ip: Ipv4Addr) -> bool {
    let [first, second, ..] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || (first == 100 && (64..=127).contains(&second))
}

fn is_local_ipv6(ip: Ipv6Addr) -> bool {
    ip.to_ipv4_mapped().map_or_else(
        || ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
        is_local_ipv4,
    )
}

fn is_local_bind(address: &Multiaddr) -> bool {
    match address.iter().next() {
        Some(Protocol::Ip4(ip)) => is_local_ipv4(ip),
        Some(Protocol::Ip6(ip)) => is_local_ipv6(ip),
        _ => false,
    }
}

fn is_wildcard_bind(address: &Multiaddr) -> bool {
    match address.iter().next() {
        Some(Protocol::Ip4(ip)) => ip.is_unspecified(),
        Some(Protocol::Ip6(ip)) => ip.is_unspecified(),
        _ => false,
    }
}

fn is_reserved_wan_ipv4(ip: Ipv4Addr) -> bool {
    matches!(
        ip.octets(),
        [0, ..]
            | [192, 0, 2, _]
            | [198, 18..=19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
            | [240..=255, ..]
    )
}

fn is_kademlia_routable_addr(address: &Multiaddr, allow_local_addrs: bool) -> bool {
    if !is_observable_address(address) {
        return false;
    }
    // A circuit's reachable endpoint is its outer relay address.
    let allow_ipv4 = |ip: Ipv4Addr| {
        !ip.is_unspecified()
            && !ip.is_broadcast()
            && !ip.is_multicast()
            && (allow_local_addrs || !(is_local_ipv4(ip) || is_reserved_wan_ipv4(ip)))
    };
    let allow_ipv6 = |ip: Ipv6Addr| {
        ip.to_ipv4_mapped().map_or_else(
            || {
                !ip.is_unspecified()
                    && !ip.is_multicast()
                    && (allow_local_addrs
                        || !(is_local_ipv6(ip) || ip.segments()[..2] == [0x2001, 0xdb8]))
            },
            allow_ipv4,
        )
    };
    match address.iter().next() {
        Some(Protocol::Ip4(ip)) => allow_ipv4(ip),
        Some(Protocol::Ip6(ip)) => allow_ipv6(ip),
        Some(Protocol::Dns(name) | Protocol::Dns4(name) | Protocol::Dns6(name)) => {
            match name.parse::<IpAddr>() {
                Ok(IpAddr::V4(ip)) => allow_ipv4(ip),
                Ok(IpAddr::V6(ip)) => allow_ipv6(ip),
                Err(_) => {
                    let name = name.trim_end_matches('.').to_ascii_lowercase();
                    allow_local_addrs
                        || !["local", "internal", "lan", "home.arpa", "localhost"]
                            .iter()
                            .any(|suffix| {
                                name == *suffix
                                    || name
                                        .strip_suffix(suffix)
                                        .is_some_and(|prefix| prefix.ends_with('.'))
                            })
                }
            }
        }
        Some(Protocol::Onion3(onion)) => onion.port() != 0,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// hex shim — phase-net doesn't want a direct hex dependency, but ed25519-dalek
// produces raw bytes we need to surface in hex for the daemon's "node public
// key" log line. This tiny encoder avoids the extra crate.
// ---------------------------------------------------------------------------
mod hex {
    pub fn encode(bytes: impl AsRef<[u8]>) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let bytes = bytes.as_ref();
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        out
    }
}

#[cfg(test)]
mod rendezvous_admission_tests {
    use super::*;

    #[test]
    fn per_peer_and_ip_budgets_recover_at_window_boundary() {
        let mut admission = RendezvousAdmission::new();
        let now = admission.window;
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let peer = PeerId::random();
        for _ in 0..MAX_RENDEZVOUS_EVENTS_PER_PEER {
            assert!(admission.admit(peer, ip, now));
        }
        assert!(!admission.admit(peer, ip, now));
        for _ in 1..MAX_RENDEZVOUS_EVENTS_PER_IP.div_ceil(MAX_RENDEZVOUS_EVENTS_PER_PEER) {
            let peer = PeerId::random();
            for _ in 0..MAX_RENDEZVOUS_EVENTS_PER_PEER {
                assert!(admission.admit(peer, ip, now));
            }
        }
        assert_eq!(admission.ip_events[&ip], MAX_RENDEZVOUS_EVENTS_PER_IP);
        assert!(!admission.admit(PeerId::random(), ip, now));
        assert!(admission.admit(peer, ip, now + RENDEZVOUS_ADMISSION_WINDOW));
    }

    #[test]
    fn active_registration_stays_charged_to_ip_after_window_rollover() {
        let mut admission = RendezvousAdmission::new();
        let now = admission.window;
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let namespace = rendezvous::Namespace::new(PUBLIC_POOL_NAMESPACE.to_owned()).unwrap();
        let mut registered = Vec::new();
        for _ in 0..MAX_RENDEZVOUS_PEERS_PER_IP {
            let key = Keypair::generate_ed25519();
            let peer = key.public().to_peer_id();
            assert!(admission.admit(peer, ip, now));
            let registration = rendezvous::Registration {
                namespace: namespace.clone(),
                record: libp2p::core::PeerRecord::new(
                    &key,
                    vec!["/ip4/127.0.0.1/tcp/4001".parse().unwrap()],
                )
                .unwrap(),
                ttl: rendezvous::DEFAULT_TTL,
            };
            admission.observe_registration_event(
                &rendezvous::server::Event::PeerRegistered { peer, registration },
                now,
            );
            registered.push(peer);
        }
        let next = now + RENDEZVOUS_ADMISSION_WINDOW;
        assert!(!admission.admit(PeerId::random(), ip, next));
        assert!(admission.admit(registered[1], ip, next));
        admission.observe_registration_event(
            &rendezvous::server::Event::PeerUnregistered {
                peer: registered[0],
                namespace,
            },
            next,
        );
        assert!(admission.admit(PeerId::random(), ip, next));
    }

    #[test]
    fn expiration_of_an_old_registration_keeps_renewed_row_charged() {
        let mut admission = RendezvousAdmission::new();
        let now = admission.window;
        let key = Keypair::generate_ed25519();
        let peer = key.public().to_peer_id();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let registration = rendezvous::Registration {
            namespace: rendezvous::Namespace::new(PUBLIC_POOL_NAMESPACE.to_owned()).unwrap(),
            record: libp2p::core::PeerRecord::new(
                &key,
                vec!["/ip4/127.0.0.1/tcp/4001".parse().unwrap()],
            )
            .unwrap(),
            ttl: rendezvous::DEFAULT_TTL,
        };
        let registration_key = (peer, registration.namespace.clone());
        assert!(admission.admit(peer, ip, now));
        let registered = rendezvous::server::Event::PeerRegistered {
            peer,
            registration: registration.clone(),
        };
        admission.observe_registration_event(&registered, now);
        let renewed = now + RENDEZVOUS_ADMISSION_WINDOW;
        assert!(admission.admit(peer, ip, renewed));
        admission.observe_registration_event(&registered, renewed);
        let expired = rendezvous::server::Event::RegistrationExpired(registration);
        admission.observe_registration_event(
            &expired,
            now + Duration::from_secs(rendezvous::DEFAULT_TTL),
        );
        assert!(admission.registrations.contains_key(&registration_key));
        admission.observe_registration_event(
            &expired,
            renewed + Duration::from_secs(rendezvous::DEFAULT_TTL),
        );
        assert!(!admission.registrations.contains_key(&registration_key));
    }

    #[test]
    fn global_ingress_budget_bounds_state_across_sources() {
        let mut admission = RendezvousAdmission::new();
        let now = admission.window;
        for i in 0..MAX_RENDEZVOUS_EVENTS_PER_WINDOW {
            let ip = IpAddr::V4(Ipv4Addr::from((i + 1) as u32));
            assert!(admission.admit(PeerId::random(), ip, now));
        }
        assert!(!admission.admit(PeerId::random(), "192.0.2.1".parse().unwrap(), now));
        assert_eq!(admission.origins.len(), MAX_RENDEZVOUS_EVENTS_PER_WINDOW);
        assert_eq!(
            admission.peer_events.len(),
            MAX_RENDEZVOUS_EVENTS_PER_WINDOW
        );
    }
}

#[cfg(test)]
mod tests;
