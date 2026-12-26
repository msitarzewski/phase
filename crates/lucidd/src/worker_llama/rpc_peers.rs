// SPDX-License-Identifier: AGPL-3.0-or-later

//! Coordinator side of the `/phase/shard-rpc/1.0.0` tunnel: Tier-1
//! Trusted-Circle layer offload to *enrolled peers* instead of raw sockets.
//!
//! `llama-server --rpc` only speaks plain TCP, and `ggml-rpc` has no
//! authentication or encryption of its own. For every `llama-server` spawn the
//! worker binds one ephemeral loopback listener (`127.0.0.1:0`) per
//! `--llama-rpc-peers` PeerId and hands those addresses to `llama-server --rpc`
//! like any other loopback RPC endpoint. Each TCP connection `llama-server`
//! opens is carried over its own Noise-encrypted libp2p `shard-rpc` session to
//! exactly that peer, whose `lucidd` admits it only if this node is enrolled
//! there and its operator has `cluster_enabled = true`, then bridges it to a
//! loopback `ggml-rpc-server`.
//!
//! The proxy endpoints are ordinary loopback `--rpc` entries, so all of the
//! Wave 1 guardrails apply unchanged: the per-spawn API key and CORS lockdown
//! of `llama-server`, the live `cluster_enabled` gate on every job and respawn,
//! the `trusted-circle-sharded` route label, and the `X-Lucid-Local-Only`
//! refusal. In addition each proxy:
//!
//! - opens a tunnel only for a client whose first frame is a `ggml-rpc` HELLO,
//!   so browser-originated HTTP (or any other stray local connection) never
//!   reaches a provider and can never be mistaken for a lost RPC link;
//! - refuses new connections and drops live tunnels as soon as the
//!   coordinator's own `cluster_enabled` gate closes;
//! - bounds concurrent tunnels per peer;
//! - belongs to exactly one spawned model: a tunnel that ends from the remote
//!   side (provider revoked, idle/session bound, peer lost) retires *that*
//!   model only, whose `llama-server` would otherwise abort on the next use of
//!   its dead `ggml-rpc` socket. Other resident models are unaffected;
//! - reports whether its peer's device is attached. The pinned `b12651`
//!   `llama-server` does not fail a load whose `--rpc` device it cannot reach:
//!   it logs `Failed to connect`, drops the device, and runs those layers
//!   locally. The worker therefore refuses any load (or respawn) after which
//!   a peer holds no tunnel established for that spawn, rather than serving
//!   it under a trusted-circle label it did not earn. Tunnels left from a
//!   crashed child never count for its respawn. A local process that speaks
//!   `ggml-rpc` to the proxy port itself could still make an unattached
//!   device look attached (a mislabel only: its layers would run here).
//!
//! Residual exposure: a proxy port is still reachable by local processes that
//! speak `ggml-rpc` themselves. They reach only the enrolled provider's
//! `ggml-rpc-server`, through its own protocol checks, and can at worst disturb
//! the one model that owns the proxy. Clients that have not sent their HELLO
//! wait in a small separate pool with a short timeout and never occupy a
//! tunnel slot; a local process flooding that pool can still delay the owning
//! model's load, which loopback alone cannot prevent. Tunnels need a direct libp2p connection
//! to the peer: relayed circuits are byte- and time-limited and will cut a
//! weight upload short, failing the load. A single-client `ggml-rpc-server`
//! serves one tunnel at a time; further connections wait in its backlog.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use phase_net::{
    BlobStreamFrame, BlobStreamFrameKind, BlobStreamRequest, BlobTransferHandler, Discovery,
    PeerId, ShardRpcOpen, ShardRpcSessionEnd, ShardRpcTrafficCounters,
    MAX_INBOUND_SHARD_RPC_SESSIONS_PER_PEER, SHARD_RPC_DEFAULT_IDLE_TIMEOUT_MS,
    SHARD_RPC_DEFAULT_SESSION_MS, SHARD_RPC_SCHEMA_VERSION,
};
use ring::rand::SecureRandom;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

use crate::content::{blob_frame, send_rejection};
use crate::shard_plan::SliceTensorEntry;

use super::{
    validate_loopback_rpc_servers, validate_rpc_offload_flags, validate_tensor_split,
    RpcClusterGate, MAX_RPC_ENDPOINTS,
};

/// How often a live tunnel re-checks the coordinator's `cluster_enabled` gate.
pub const RPC_PEER_GATE_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// `ggml-rpc` frames start with a one-byte command and a little-endian `u64`
/// payload size. A client's first command is always HELLO (`0x0e`, verified
/// against the pinned llama.cpp build, which sends a 24-byte payload).
const GGML_RPC_FRAME_HEADER_BYTES: usize = 9;
const GGML_RPC_CMD_HELLO: u8 = 0x0e;
const GGML_RPC_MAX_HELLO_PAYLOAD_BYTES: u64 = 4096;

/// `ggml-rpc` `RPC_CMD_SET_TENSOR` opcode (`b12977`).
pub const GGML_RPC_CMD_SET_TENSOR: u8 = 0x06;
/// Packed `sizeof(rpc_msg_set_tensor_req)` in `llama.cpp b12977`:
/// `rpc_tensor` (296 bytes) + `cache_flag` (1 byte) + `offset` (8 bytes).
pub const GGML_RPC_SET_TENSOR_HEADER_BYTES: usize = 305;
/// Synthetic wire-dedup opcode carried ONLY inside `/phase/shard-rpc/2.0.0`.
/// Never collides with any `enum rpc_cmd` (`0..=25`).
pub const LUCID_RPC_CMD_SET_TENSOR_HYDRATED: u8 = 0xfe;
/// Minimum tensor payload size inspected for wire-level SHA-256 dedup (64 KiB).
pub const LUCID_RPC_DEDUP_MIN_PAYLOAD_BYTES: usize = 64 * 1024;
/// Upper bound on a single buffered `SET_TENSOR` payload for dedup hashing (512 MiB).
pub const LUCID_RPC_DEDUP_MAX_PAYLOAD_BYTES: usize = 512 * 1024 * 1024;
/// Fixed wire body size of a `LUCID_RPC_CMD_SET_TENSOR_HYDRATED` frame:
/// `header` (305) + `sha256` (32) + `expected_payload_len` (8).
pub const LUCID_RPC_HYDRATED_REF_BODY_BYTES: u64 =
    (GGML_RPC_SET_TENSOR_HEADER_BYTES + 32 + 8) as u64;

/// Connections per proxy that may be waiting for their HELLO at once. They
/// never count against the tunnel cap, so stray or silent local clients
/// cannot crowd out `llama-server`'s own connection.
const MAX_PENDING_RPC_HANDSHAKES: usize = 16;

/// Tunables for the per-peer loopback proxies.
#[derive(Debug, Clone)]
pub struct RpcPeerTunnelConfig {
    /// Requested silence bound per tunnel (enforced by both ends).
    pub idle_timeout: Duration,
    /// Requested total lifetime per tunnel (enforced by both ends).
    pub max_session: Duration,
    /// Concurrent tunnels (connections past their HELLO) per peer and
    /// spawned model. One `llama-server` normally holds a single connection
    /// per `--rpc` endpoint.
    pub max_connections_per_peer: usize,
    /// How long a new local connection may take to send its HELLO header
    /// before it is dropped without a tunnel ever being opened.
    /// `llama-server` sends it immediately after connecting.
    pub handshake_timeout: Duration,
    /// How long an opened tunnel may wait for the helper's first response.
    pub first_response_timeout: Duration,
}

impl Default for RpcPeerTunnelConfig {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_millis(SHARD_RPC_DEFAULT_IDLE_TIMEOUT_MS),
            max_session: Duration::from_millis(SHARD_RPC_DEFAULT_SESSION_MS),
            max_connections_per_peer: MAX_INBOUND_SHARD_RPC_SESSIONS_PER_PEER,
            handshake_timeout: Duration::from_secs(1),
            first_response_timeout: Duration::from_secs(5),
        }
    }
}

/// Parse `--llama-rpc-peers`: canonical PeerIds, no duplicates, at most
/// [`MAX_RPC_ENDPOINTS`].
pub fn parse_rpc_peer_ids(raw: &[String]) -> std::io::Result<Vec<PeerId>> {
    if raw.len() > MAX_RPC_ENDPOINTS {
        return Err(invalid_input(format!(
            "at most {MAX_RPC_ENDPOINTS} --llama-rpc-peers are supported"
        )));
    }
    let mut peers = Vec::with_capacity(raw.len());
    for value in raw {
        let peer: PeerId = value
            .trim()
            .parse()
            .map_err(|_| invalid_input(format!("invalid --llama-rpc-peers PeerId {value:?}")))?;
        if peers.contains(&peer) {
            return Err(invalid_input(format!(
                "duplicate --llama-rpc-peers PeerId {peer}"
            )));
        }
        peers.push(peer);
    }
    Ok(peers)
}

/// Validate the complete startup RPC offload flag set, before any identity
/// or network is touched: loopback-only `rpc_servers`, well-formed PeerIds,
/// a well-formed `tensor_split` that has some RPC endpoint to split across,
/// and at most [`MAX_RPC_ENDPOINTS`] endpoints in total.
pub fn validate_rpc_offload_cli(
    rpc_servers: &[String],
    rpc_peers: &[String],
    tensor_split: Option<&str>,
) -> std::io::Result<Vec<PeerId>> {
    let peers = parse_rpc_peer_ids(rpc_peers)?;
    if peers.is_empty() {
        validate_rpc_offload_flags(rpc_servers, tensor_split)?;
    } else {
        validate_loopback_rpc_servers(rpc_servers)?;
        if let Some(split) = tensor_split {
            validate_tensor_split(split)?;
        }
    }
    if rpc_servers.len().saturating_add(peers.len()) > MAX_RPC_ENDPOINTS {
        return Err(invalid_input(format!(
            "at most {MAX_RPC_ENDPOINTS} combined --llama-rpc-servers/--llama-rpc-peers endpoints are supported"
        )));
    }
    Ok(peers)
}

fn invalid_input(message: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message)
}

/// Point-in-time slice hydration progress for one helper peer.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HelperHydrationSnapshot {
    /// `"hydrating"`, `"ready"`, `"partial"`, or `"error"`
    pub state: String,
    pub ready_tensors: u32,
    pub total_tensors: u32,
    pub ready_bytes: u64,
    pub total_bytes: u64,
    pub bytes_per_sec: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Point-in-time live traffic snapshot for one helper peer's `/phase/shard-rpc`
/// tunnel(s). Byte counters and hydration progress only — never exposes payload content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcPeerTrafficSnapshot {
    pub peer_id: PeerId,
    pub active_tunnels: usize,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub dedup_hits: u64,
    pub dedup_saved_bytes: u64,
    pub hydration: Option<HelperHydrationSnapshot>,
}

#[derive(Debug, Clone)]
struct RpcPeerTrafficSlot {
    peer_id: PeerId,
    counters: ShardRpcTrafficCounters,
    active_tunnels: Arc<AtomicUsize>,
    dedup_hits: Arc<AtomicU64>,
    dedup_saved_bytes: Arc<AtomicU64>,
    hydration: Arc<std::sync::Mutex<Option<HelperHydrationSnapshot>>>,
}

/// Shared live traffic counters for every peer configured in [`RpcPeerOffload`].
#[derive(Debug, Default)]
pub struct RpcTrafficTracker {
    slots: Vec<RpcPeerTrafficSlot>,
}

impl RpcTrafficTracker {
    fn for_peers(peers: &[PeerId]) -> Self {
        let slots = peers
            .iter()
            .copied()
            .map(|peer_id| RpcPeerTrafficSlot {
                peer_id,
                counters: ShardRpcTrafficCounters::default(),
                active_tunnels: Arc::new(AtomicUsize::new(0)),
                dedup_hits: Arc::new(AtomicU64::new(0)),
                dedup_saved_bytes: Arc::new(AtomicU64::new(0)),
                hydration: Arc::new(std::sync::Mutex::new(None)),
            })
            .collect();
        Self { slots }
    }

    fn slot_for(&self, peer: PeerId) -> Option<RpcPeerTrafficSlot> {
        self.slots.iter().find(|s| s.peer_id == peer).cloned()
    }

    pub fn set_hydration(&self, peer: PeerId, status: Option<HelperHydrationSnapshot>) {
        if let Some(slot) = self.slot_for(peer) {
            if let Ok(mut guard) = slot.hydration.lock() {
                *guard = status;
            }
        }
    }

    pub fn clear_all_hydration(&self) {
        for slot in &self.slots {
            if let Ok(mut guard) = slot.hydration.lock() {
                *guard = None;
            }
        }
    }

    pub fn snapshot(&self) -> Vec<RpcPeerTrafficSnapshot> {
        self.slots
            .iter()
            .map(|slot| RpcPeerTrafficSnapshot {
                peer_id: slot.peer_id,
                active_tunnels: slot.active_tunnels.load(Ordering::Relaxed),
                tx_bytes: slot.counters.bytes_to_remote.load(Ordering::Relaxed),
                rx_bytes: slot.counters.bytes_from_remote.load(Ordering::Relaxed),
                dedup_hits: slot.dedup_hits.load(Ordering::Relaxed),
                dedup_saved_bytes: slot.dedup_saved_bytes.load(Ordering::Relaxed),
                hydration: slot.hydration.lock().ok().and_then(|g| g.clone()),
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Slices a helper pulls straight from this coordinator
// ---------------------------------------------------------------------------

/// Marks a `/phase/blob/1.0.0` request for a byte range of a model that is
/// being loaded across helpers. The range length follows as a little-endian
/// `u64`; content requests carry no metadata at all.
const SLICE_REQUEST_TAG: &[u8] = b"lucid-slice/1\0";
/// Tensors closer together than this travel in one range. GGUF starts every
/// tensor on a 32-byte boundary, so a shorter gap is padding: no other tensor,
/// however small, fits in it.
const SLICE_SPAN_MAX_GAP_BYTES: u64 = 31;
/// How often a running transfer re-checks that its helper is still allowed.
const SLICE_RECHECK_CHUNKS: u32 = 256;

/// Request metadata asking for `len` bytes from the request's offset.
pub(crate) fn slice_request_metadata(len: u64) -> Vec<u8> {
    let mut metadata = SLICE_REQUEST_TAG.to_vec();
    metadata.extend_from_slice(&len.to_le_bytes());
    metadata
}

fn slice_request_len(metadata: &[u8]) -> Option<u64> {
    let len = metadata.strip_prefix(SLICE_REQUEST_TAG)?;
    Some(u64::from_le_bytes(len.try_into().ok()?)).filter(|len| *len > 0)
}

/// Group `tensors` by position into runs one range request can cover, each at
/// most `max_bytes` long unless a single tensor is larger.
pub(crate) fn slice_spans(
    mut tensors: Vec<SliceTensorEntry>,
    max_bytes: u64,
) -> Vec<Vec<SliceTensorEntry>> {
    tensors.sort_by_key(|tensor| tensor.offset);
    let mut spans: Vec<Vec<SliceTensorEntry>> = Vec::new();
    for tensor in tensors {
        let end = tensor.offset.saturating_add(tensor.size);
        match spans.last_mut() {
            Some(span)
                if tensor.offset <= span_range(span).1.saturating_add(SLICE_SPAN_MAX_GAP_BYTES)
                    && end - span_range(span).0 <= max_bytes =>
            {
                span.push(tensor);
            }
            _ => spans.push(vec![tensor]),
        }
    }
    spans
}

/// `[start, end)` in the model file of one [`slice_spans`] run.
pub(crate) fn span_range(span: &[SliceTensorEntry]) -> (u64, u64) {
    let start = span.first().map_or(0, |tensor| tensor.offset);
    let end = span
        .iter()
        .map(|tensor| tensor.offset.saturating_add(tensor.size))
        .max()
        .unwrap_or(start);
    (start, end)
}

struct SliceGrant {
    peer: PeerId,
    model: [u8; 32],
    path: PathBuf,
    ranges: Vec<(u64, u64)>,
    allowed: Box<dyn Fn() -> bool + Send + Sync>,
    sent: Option<Arc<AtomicU64>>,
    /// Closes when the [`SliceShare`] is dropped.
    live: watch::Receiver<()>,
}

impl SliceGrant {
    fn is_live(&self) -> bool {
        self.live.has_changed().is_ok() && (self.allowed)()
    }
}

/// One helper's permission to pull its slices of one model. Dropping it ends
/// the permission, including for a transfer that is under way.
pub(crate) struct SliceShare {
    _grant: Arc<SliceGrant>,
    _live: watch::Sender<()>,
}

/// What this coordinator is sharing with its helpers right now.
///
/// A helper that is about to hold part of a model may read exactly the ranges
/// of its assigned slices, only while the load is preparing. These are the
/// bytes the RPC tunnel would otherwise push to it, so this does not depend on
/// `serve_model_content`, which offers whole models to the circle.
#[derive(Clone, Default)]
struct SliceShares {
    grants: Arc<std::sync::Mutex<Vec<Weak<SliceGrant>>>>,
}

impl SliceShares {
    fn share(&self, grant: SliceGrant, live: watch::Sender<()>) -> SliceShare {
        let grant = Arc::new(grant);
        if let Ok(mut grants) = self.grants.lock() {
            grants.retain(|other| other.strong_count() > 0);
            grants.push(Arc::downgrade(&grant));
        }
        SliceShare {
            _grant: grant,
            _live: live,
        }
    }

    fn find(&self, matches: impl Fn(&SliceGrant) -> bool) -> Option<Arc<SliceGrant>> {
        let grants = self.grants.lock().ok()?;
        grants
            .iter()
            .filter_map(Weak::upgrade)
            .find(|grant| grant.live.has_changed().is_ok() && matches(grant))
    }

    fn handler(&self) -> BlobTransferHandler {
        let peers = self.clone();
        let shares = self.clone();
        BlobTransferHandler::new(
            move |peer| peers.find(|grant| grant.peer == *peer).is_some(),
            |_, request| slice_request_len(&request.metadata).is_some(),
            Arc::new(move |peer, request, frames| {
                let shares = shares.clone();
                Box::pin(async move { shares.serve(peer, request, frames).await })
            }),
        )
    }

    async fn serve(
        &self,
        peer: PeerId,
        request: BlobStreamRequest,
        frames: mpsc::Sender<BlobStreamFrame>,
    ) {
        let model = request.content_id;
        let start = request.offset;
        let end = slice_request_len(&request.metadata).and_then(|len| start.checked_add(len));
        let found = end.and_then(|end| {
            let grant = self.find(|grant| {
                grant.peer == peer
                    && grant.model == model
                    && grant
                        .ranges
                        .iter()
                        .any(|(from, to)| *from <= start && end <= *to)
            })?;
            Some((grant, end))
        });
        let Some((grant, end)) = found else {
            send_rejection(&frames, model, "content unavailable").await;
            return;
        };
        if !grant.is_live() {
            send_rejection(&frames, model, "content unavailable").await;
            return;
        }
        let mut live = grant.live.clone();
        tokio::select! {
            biased;
            // Ending without `Eof` tells the helper the transfer was cut short.
            _ = live.changed() => {}
            () = Self::send(&grant, start, end, &frames) => {}
        }
    }

    async fn send(
        grant: &SliceGrant,
        start: u64,
        end: u64,
        frames: &mpsc::Sender<BlobStreamFrame>,
    ) {
        let model = grant.model;
        let opened = async {
            let mut file = tokio::fs::File::open(&grant.path).await?;
            let metadata = file.metadata().await?;
            if !metadata.is_file() || metadata.len() < end {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
            }
            file.seek(std::io::SeekFrom::Start(start)).await?;
            Ok(file)
        };
        let mut file = match opened.await {
            Ok(file) => file,
            Err(error) => {
                tracing::warn!(peer = %grant.peer, %error, "could not read the model file to share its slices");
                send_rejection(frames, model, "stored content is unavailable").await;
                return;
            }
        };
        let accepted = BlobStreamFrameKind::Accepted {
            total_size: end,
            offset: start,
        };
        if frames.send(blob_frame(model, accepted)).await.is_err() {
            return;
        }
        let mut offset = start;
        let mut chunks = 0_u32;
        let mut buffer = vec![0_u8; phase_net::BLOB_STREAM_MAX_CHUNK_BYTES];
        while offset < end {
            chunks = chunks.wrapping_add(1);
            if chunks.is_multiple_of(SLICE_RECHECK_CHUNKS) && !grant.is_live() {
                return;
            }
            let want = (end - offset).min(buffer.len() as u64) as usize;
            let read = match file.read(&mut buffer[..want]).await {
                Ok(0) | Err(_) => return,
                Ok(read) => read,
            };
            let chunk = BlobStreamFrameKind::Chunk {
                offset,
                bytes: buffer[..read].to_vec(),
            };
            if frames.send(blob_frame(model, chunk)).await.is_err() {
                return;
            }
            offset += read as u64;
            if let Some(sent) = &grant.sent {
                sent.fetch_add(read as u64, Ordering::Relaxed);
            }
        }
        let _ = frames
            .send(blob_frame(model, BlobStreamFrameKind::Eof { offset }))
            .await;
    }
}

struct ActiveTunnelGuard(Arc<AtomicUsize>);

impl ActiveTunnelGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for ActiveTunnelGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Enrolled-peer RPC layer offload for [`super::LlamaCppConfig`]: which peers
/// each spawned `llama-server` offloads layers to, over which transport.
#[derive(Clone)]
pub struct RpcPeerOffload {
    discovery: Arc<Discovery>,
    peers: Vec<PeerId>,
    tunnel: RpcPeerTunnelConfig,
    traffic: Arc<RpcTrafficTracker>,
    enrollment: Arc<dyn Fn(&PeerId) -> bool + Send + Sync>,
    slice_shares: SliceShares,
}

impl RpcPeerOffload {
    pub fn new(
        discovery: Arc<Discovery>,
        peers: Vec<PeerId>,
        tunnel: RpcPeerTunnelConfig,
    ) -> std::io::Result<Self> {
        if peers.is_empty() || peers.len() > MAX_RPC_ENDPOINTS {
            return Err(invalid_input(format!(
                "RPC peer offload needs 1..={MAX_RPC_ENDPOINTS} peers"
            )));
        }
        for (index, peer) in peers.iter().enumerate() {
            if peers[..index].contains(peer) {
                return Err(invalid_input(format!(
                    "duplicate --llama-rpc-peers PeerId {peer}"
                )));
            }
        }
        if peers.contains(discovery.local_peer_id()) {
            return Err(invalid_input(
                "--llama-rpc-peers must not name this node's own PeerId".to_string(),
            ));
        }
        if tunnel.max_connections_per_peer == 0 {
            return Err(invalid_input(
                "RPC peer proxies need at least one connection slot per peer".to_string(),
            ));
        }
        let traffic = Arc::new(RpcTrafficTracker::for_peers(&peers));
        Ok(Self {
            discovery,
            peers,
            tunnel,
            traffic,
            enrollment: Arc::new(|_| true),
            slice_shares: SliceShares::default(),
        })
    }

    /// Let helpers pull their slices from this node while a model that spans
    /// them loads. Without this they fall back to the RPC tunnel, which sends
    /// one helper at a time and keeps nothing for the next load.
    pub fn serve_slices(&self) -> anyhow::Result<()> {
        self.discovery
            .set_blob_transfer_handler(Some(self.slice_shares.handler()))
    }

    /// Allow `peer` to read `tensors` of `model` from `path` until the
    /// returned share is dropped or `allowed` turns false.
    pub(crate) fn share_slices(
        &self,
        peer: PeerId,
        model: [u8; 32],
        path: PathBuf,
        tensors: &[SliceTensorEntry],
        allowed: impl Fn() -> bool + Send + Sync + 'static,
    ) -> SliceShare {
        let (sender, live) = watch::channel(());
        let grant = SliceGrant {
            peer,
            model,
            path,
            ranges: slice_spans(tensors.to_vec(), u64::MAX)
                .iter()
                .map(|span| span_range(span))
                .collect(),
            allowed: Box::new(allowed),
            sent: self
                .traffic
                .slot_for(peer)
                .map(|slot| slot.counters.bytes_to_remote),
            live,
        };
        self.slice_shares.share(grant, sender)
    }

    /// Apply live coordinator-side enrollment per individual RPC peer.
    pub fn with_peer_enrollment(
        mut self,
        enrollment: impl Fn(&PeerId) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.enrollment = Arc::new(enrollment);
        self
    }

    pub(crate) fn peer_is_enrolled(&self, peer: &PeerId) -> bool {
        self.peers.contains(peer) && (self.enrollment)(peer)
    }

    pub fn peers(&self) -> &[PeerId] {
        &self.peers
    }

    pub fn discovery(&self) -> Arc<Discovery> {
        self.discovery.clone()
    }

    pub fn traffic_tracker(&self) -> Arc<RpcTrafficTracker> {
        self.traffic.clone()
    }

    /// Bind one `127.0.0.1:0` proxy per peer, in order, for one spawned
    /// model. Each accepted connection is admitted only while `gate` is open.
    pub(crate) async fn bind(&self, gate: RpcClusterGate) -> std::io::Result<RpcPeerProxySet> {
        let peers = self.peers.clone();
        self.bind_peers(gate, &peers, HashMap::new(), HashMap::new())
            .await
    }

    /// [`Self::bind`] for exactly `peers`, in the given order: the helpers a
    /// slice plan assigns at least one slice. Helpers left out get no proxy
    /// and do not appear in `--rpc`. Every peer must be one of this
    /// offload's configured peers, at most once.
    #[cfg(test)]
    pub(crate) async fn bind_subset(
        &self,
        gate: RpcClusterGate,
        peers: &[PeerId],
    ) -> std::io::Result<RpcPeerProxySet> {
        self.bind_subset_with_hydration(gate, peers, HashMap::new())
            .await
    }

    /// Same as [`Self::bind_subset`], attaching per-peer confirmed hydrated
    /// tensor SHA-256 sets so `/phase/shard-rpc/2.0.0` can substitute matching
    /// `RPC_CMD_SET_TENSOR` payloads with 345-byte references.
    pub(crate) async fn bind_subset_with_hydration(
        &self,
        gate: RpcClusterGate,
        peers: &[PeerId],
        hydrated_hashes: HashMap<PeerId, Arc<HashSet<[u8; 32]>>>,
    ) -> std::io::Result<RpcPeerProxySet> {
        if peers.is_empty() {
            return Err(invalid_input(
                "a slice plan with RPC helpers names at least one peer".to_string(),
            ));
        }
        for (index, peer) in peers.iter().enumerate() {
            if !self.peers.contains(peer) {
                return Err(invalid_input(format!(
                    "slice plan helper {peer} is not a configured RPC peer"
                )));
            }
            if peers[..index].contains(peer) {
                return Err(invalid_input(format!(
                    "slice plan names RPC peer {peer} twice"
                )));
            }
        }
        self.bind_peers(gate, peers, hydrated_hashes, HashMap::new())
            .await
    }

    /// Bind the previously authorized opaque service leases; no raw v1/v2
    /// fallback or v11 tensor rewriting is allowed on these sessions.
    pub(crate) async fn bind_leased(
        &self,
        gate: RpcClusterGate,
        leases: HashMap<PeerId, [u8; 32]>,
    ) -> std::io::Result<RpcPeerProxySet> {
        if leases.len() != self.peers.len() || self.peers.iter().any(|p| !leases.contains_key(p)) {
            return Err(invalid_input(
                "Leases must cover exactly the selected peers".into(),
            ));
        }
        self.bind_peers(gate, &self.peers, HashMap::new(), leases)
            .await
    }

    async fn bind_peers(
        &self,
        gate: RpcClusterGate,
        peers: &[PeerId],
        hydrated_hashes: HashMap<PeerId, Arc<HashSet<[u8; 32]>>>,
        leases: HashMap<PeerId, [u8; 32]>,
    ) -> std::io::Result<RpcPeerProxySet> {
        let (losses_tx, remote_losses) = watch::channel(0_u64);
        let losses_tx = Arc::new(losses_tx);
        let (attach_failures_tx, attach_failures) = watch::channel(0_u64);
        let attach_failures_tx = Arc::new(attach_failures_tx);
        let failed_attaches = Arc::new(std::sync::Mutex::new(Vec::new()));
        let live = Arc::new(AtomicUsize::new(0));
        let spawn_generation = Arc::new(AtomicU64::new(0));
        let mut proxies = Vec::with_capacity(peers.len());
        for &peer in peers {
            if !self.peer_is_enrolled(&peer) {
                return Err(invalid_input("RPC peer is not enrolled".into()));
            }
            let peer_gate = {
                let gate = gate.clone();
                let enrollment = self.enrollment.clone();
                RpcClusterGate::new(move || gate.is_open() && enrollment(&peer))
            };
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let endpoint = listener.local_addr()?;
            let attached = Arc::new(std::sync::Mutex::new(Attachment::default()));
            let traffic_slot = self.traffic.slot_for(peer);
            let peer_hydrated = hydrated_hashes.get(&peer).cloned();
            let accept_task = tokio::spawn(run_rpc_peer_proxy(
                listener,
                ProxyContext {
                    discovery: self.discovery.clone(),
                    peer,
                    gate: peer_gate,
                    config: self.tunnel.clone(),
                    losses: losses_tx.clone(),
                    attach_failures: attach_failures_tx.clone(),
                    failed_attaches: failed_attaches.clone(),
                    live: live.clone(),
                    attached: attached.clone(),
                    spawn_generation: spawn_generation.clone(),
                    pending: Arc::new(Semaphore::new(MAX_PENDING_RPC_HANDSHAKES)),
                    tunnel_slots: Arc::new(Semaphore::new(self.tunnel.max_connections_per_peer)),
                    traffic: traffic_slot,
                    hydrated_hashes: peer_hydrated,
                    lease: leases.get(&peer).copied(),
                },
            ));
            tracing::debug!(%peer, %endpoint, "bound trusted-circle RPC peer proxy");
            proxies.push(RpcPeerProxy {
                endpoint,
                peer,
                attached,
                accept_task,
            });
        }
        Ok(RpcPeerProxySet {
            proxies,
            remote_losses,
            attach_failures,
            failed_attaches,
            spawn_generation,
            #[cfg(test)]
            live,
        })
    }
}

impl std::fmt::Debug for RpcPeerOffload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcPeerOffload")
            .field("peers", &self.peers)
            .field("tunnel", &self.tunnel)
            .finish_non_exhaustive()
    }
}

/// The loopback proxies of one spawned model. Dropping the set closes every
/// listener and tears down every tunnel it carries.
pub(crate) struct RpcPeerProxySet {
    proxies: Vec<RpcPeerProxy>,
    remote_losses: watch::Receiver<u64>,
    attach_failures: watch::Receiver<u64>,
    /// `(spawn generation, peer)` of every tunnel that failed to attach.
    failed_attaches: FailedAttaches,
    /// Bumped before every respawn of the owning model, so only tunnels the
    /// current child established count as attached.
    spawn_generation: Arc<AtomicU64>,
    #[cfg(test)]
    live: Arc<AtomicUsize>,
}

impl RpcPeerProxySet {
    /// Loopback `--rpc` endpoints, one per peer, in peer order.
    pub(crate) fn rpc_endpoints(&self) -> Vec<String> {
        self.proxies
            .iter()
            .map(|proxy| proxy.endpoint.to_string())
            .collect()
    }

    /// Ticks once per tunnel that ended other than by `llama-server` closing
    /// its own socket (remote side, local gate, or a bound).
    pub(crate) fn remote_losses(&self) -> watch::Receiver<u64> {
        self.remote_losses.clone()
    }

    /// Ticks when a post-HELLO RPC connection for the current spawn generation
    /// fails to establish its libp2p tunnel or receive initial remote bytes.
    /// Subscribe *before* spawning `llama-server` so startup can fail
    /// fast instead of letting `llama-server` drop the device and shift
    /// `--tensor-split` onto surviving helpers.
    pub(crate) fn attach_failures(&self) -> watch::Receiver<u64> {
        self.attach_failures.clone()
    }

    /// Peers, in order, whose own tunnel failed to attach during the current
    /// spawn generation. Unlike [`Self::unattached_peers`], this never names
    /// a helper `llama-server` simply had not dialled yet when another one
    /// failed.
    ///
    /// Peers that refused because another coordinator is using them are left
    /// out: see [`Self::in_use_peers`].
    pub(crate) fn attach_failed_peers(&self) -> Vec<PeerId> {
        self.failed_peers(false)
    }

    /// Peers, in order, that refused a tunnel of the current spawn generation
    /// because another coordinator is using them. Nothing is wrong with them.
    pub(crate) fn in_use_peers(&self) -> Vec<PeerId> {
        self.failed_peers(true)
    }

    fn failed_peers(&self, in_use: bool) -> Vec<PeerId> {
        let generation = self.spawn_generation.load(Ordering::SeqCst);
        let failed = self
            .failed_attaches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.proxies
            .iter()
            .map(|proxy| proxy.peer)
            .filter(|peer| failed.contains(&(generation, *peer, in_use)))
            .collect()
    }

    /// Peers, in order, that hold no tunnel established for the current
    /// spawn. After a healthy load every peer must hold one: `llama-server`
    /// keeps its `ggml-rpc` socket for the life of the device, and drops
    /// (and runs locally) any device it could not attach.
    pub(crate) fn unattached_peers(&self) -> Vec<PeerId> {
        let generation = self.spawn_generation.load(Ordering::SeqCst);
        self.proxies
            .iter()
            .filter(|proxy| {
                let attachment = proxy
                    .attached
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                attachment.generation != generation || attachment.tunnels == 0
            })
            .map(|proxy| proxy.peer)
            .collect()
    }

    /// A read-only readiness check for the exact model's current spawn. The
    /// supervisor retains ownership of the listeners and tunnel lifetimes;
    /// consumers can only observe whether every configured peer is attached.
    pub(crate) fn attachment_probe(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let generation = self.spawn_generation.clone();
        let attachments: Vec<_> = self
            .proxies
            .iter()
            .map(|proxy| proxy.attached.clone())
            .collect();
        Arc::new(move || {
            let generation = generation.load(Ordering::SeqCst);
            !attachments.is_empty()
                && attachments.iter().all(|attachment| {
                    attachment.lock().is_ok_and(|attachment| {
                        attachment.generation == generation && attachment.tunnels > 0
                    })
                })
        })
    }

    /// Start a new spawn generation before respawning the owning model:
    /// tunnels of the previous child (which may linger while closing) no
    /// longer count as attached.
    pub(crate) fn begin_respawn(&self) {
        self.spawn_generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Connections currently being handled (handshaking or tunnelled).
    #[cfg(test)]
    pub(crate) fn live_connections(&self) -> usize {
        self.live.load(Ordering::SeqCst)
    }
}

struct RpcPeerProxy {
    endpoint: SocketAddr,
    peer: PeerId,
    /// Tunnels to `peer` established through this proxy and still live.
    attached: Arc<std::sync::Mutex<Attachment>>,
    accept_task: JoinHandle<()>,
}

/// Live tunnels a proxy established during one spawn generation.
#[derive(Debug, Default)]
struct Attachment {
    generation: u64,
    tunnels: usize,
}

/// Counts one established tunnel, in the spawn generation its connection
/// arrived in, for as long as it lives. A tunnel of an older generation
/// (the connection of a child that has since crashed) never counts and
/// never disturbs a newer generation's count.
struct AttachedTunnel {
    attachment: Arc<std::sync::Mutex<Attachment>>,
    generation: u64,
    counted: bool,
}

impl AttachedTunnel {
    fn new(attachment: &Arc<std::sync::Mutex<Attachment>>, generation: u64) -> Self {
        let mut current = attachment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if generation > current.generation {
            *current = Attachment {
                generation,
                tunnels: 0,
            };
        }
        let counted = generation == current.generation;
        if counted {
            current.tunnels += 1;
        }
        Self {
            attachment: attachment.clone(),
            generation,
            counted,
        }
    }
}

impl Drop for AttachedTunnel {
    fn drop(&mut self) {
        let mut current = self
            .attachment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.counted && current.generation == self.generation {
            current.tunnels = current.tunnels.saturating_sub(1);
        }
    }
}

impl Drop for RpcPeerProxy {
    fn drop(&mut self) {
        // The accept task owns the per-connection `JoinSet`; aborting it drops
        // the set, which aborts every live tunnel and closes its sockets.
        self.accept_task.abort();
    }
}

/// Which peer's tunnel failed to attach in which spawn generation, and whether
/// the peer refused it because another coordinator is using it.
type FailedAttaches = Arc<std::sync::Mutex<Vec<(u64, PeerId, bool)>>>;

fn refused_as_in_use(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains(crate::shard_worker::SHARD_RPC_IN_USE)
}

#[derive(Clone)]
struct ProxyContext {
    discovery: Arc<Discovery>,
    peer: PeerId,
    gate: RpcClusterGate,
    config: RpcPeerTunnelConfig,
    losses: Arc<watch::Sender<u64>>,
    attach_failures: Arc<watch::Sender<u64>>,
    failed_attaches: FailedAttaches,
    live: Arc<AtomicUsize>,
    /// Established tunnels of this proxy (see [`AttachedTunnel`]).
    attached: Arc<std::sync::Mutex<Attachment>>,
    spawn_generation: Arc<AtomicU64>,
    /// Connections still waiting for their HELLO.
    pending: Arc<Semaphore>,
    /// Established tunnels (past HELLO), capped per peer and model.
    tunnel_slots: Arc<Semaphore>,
    /// Optional live TX/RX byte counters for Activity Monitor telemetry.
    traffic: Option<RpcPeerTrafficSlot>,
    /// Confirmed hydrated tensor SHA-256 digests on `peer` for wire-level dedup.
    hydrated_hashes: Option<Arc<HashSet<[u8; 32]>>>,
    lease: Option<[u8; 32]>,
}

async fn run_rpc_peer_proxy(listener: TcpListener, context: ProxyContext) {
    let peer = context.peer;
    let mut tunnels = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (local, from) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        tracing::warn!(%peer, %error, "RPC peer proxy accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                if !from.ip().is_loopback() {
                    tracing::warn!(%peer, %from, "dropping non-loopback RPC peer proxy connection");
                    continue;
                }
                if !context.gate.is_open() {
                    tracing::warn!(%peer, "refusing RPC peer tunnel: cluster_enabled is off");
                    continue;
                }
                let Ok(pending) = context.pending.clone().try_acquire_owned() else {
                    tracing::warn!(%peer, "refusing RPC peer proxy connection: too many clients awaiting HELLO");
                    continue;
                };
                while tunnels.try_join_next().is_some() {}
                context.live.fetch_add(1, Ordering::SeqCst);
                let context = context.clone();
                // A connection belongs to the spawn generation it arrived in,
                // however long its tunnel takes to open.
                let generation = context.spawn_generation.load(Ordering::SeqCst);
                tunnels.spawn(async move {
                    serve_rpc_peer_connection(&context, local, pending, generation).await;
                    context.live.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Some(_) = tunnels.join_next(), if !tunnels.is_empty() => {}
        }
    }
}

/// Observe the first nonempty remote write before the client can receive it.
struct FirstResponseWriter<W, F> {
    writer: W,
    on_response: Option<F>,
}

impl<W: AsyncWrite + Unpin, F: FnOnce() + Unpin> AsyncWrite for FirstResponseWriter<W, F> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if !bytes.is_empty() {
            if let Some(on_response) = this.on_response.take() {
                on_response();
            }
        }
        std::pin::Pin::new(&mut this.writer).poll_write(cx, bytes)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().writer).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().writer).poll_shutdown(cx)
    }
}

fn is_ggml_rpc_hello(header: &[u8; GGML_RPC_FRAME_HEADER_BYTES]) -> bool {
    let mut size = [0_u8; 8];
    size.copy_from_slice(&header[1..]);
    header[0] == GGML_RPC_CMD_HELLO && u64::from_le_bytes(size) <= GGML_RPC_MAX_HELLO_PAYLOAD_BYTES
}

async fn serve_rpc_peer_connection(
    context: &ProxyContext,
    mut local: TcpStream,
    pending: tokio::sync::OwnedSemaphorePermit,
    generation: u64,
) {
    let peer = context.peer;
    // `ggml-rpc` issues one small command per graph step; never batch them.
    let _ = local.set_nodelay(true);

    // Nothing is dialled until the client proves it is a ggml-rpc client.
    let mut header = [0_u8; GGML_RPC_FRAME_HEADER_BYTES];
    match tokio::time::timeout(
        context.config.handshake_timeout,
        local.read_exact(&mut header),
    )
    .await
    {
        Ok(Ok(_)) if is_ggml_rpc_hello(&header) => {}
        Ok(Ok(_)) => {
            tracing::warn!(%peer, "refusing RPC peer tunnel: client did not open with a ggml-rpc HELLO");
            return;
        }
        Ok(Err(_)) | Err(_) => {
            tracing::debug!(%peer, "RPC peer proxy client sent no ggml-rpc handshake");
            return;
        }
    }
    drop(pending);
    // Only clients past their HELLO count toward the tunnel cap.
    let Ok(_tunnel_slot) = context.tunnel_slots.clone().try_acquire_owned() else {
        tracing::warn!(%peer, limit = context.config.max_connections_per_peer, "refusing RPC peer tunnel at the per-peer connection cap");
        return;
    };

    let Some(session_id) = context.lease.or_else(random_session_id) else {
        tracing::error!(%peer, "OS CSPRNG unavailable; refusing RPC peer tunnel");
        record_attach_failure(context, generation);
        return;
    };
    let open = ShardRpcOpen {
        schema_version: SHARD_RPC_SCHEMA_VERSION,
        session_id,
        idle_timeout_ms: duration_ms(context.config.idle_timeout),
        max_session_ms: duration_ms(context.config.max_session),
    };
    let want_dedup = context
        .hydrated_hashes
        .as_ref()
        .is_some_and(|set| !set.is_empty());
    let (tunnel, use_dedup) = if context.lease.is_some() {
        match context
            .discovery
            .open_shard_rpc_leased_tunnel(peer, open)
            .await
        {
            Ok(tunnel) => (tunnel, false),
            Err(_) => {
                record_attach_failure(context, generation);
                return;
            }
        }
    } else if want_dedup {
        match context
            .discovery
            .open_shard_rpc_dedup_tunnel(peer, open.clone())
            .await
        {
            Ok(tunnel) => {
                tracing::info!(
                    %peer,
                    hydrated_tensors = context.hydrated_hashes.as_ref().map_or(0, |s| s.len()),
                    "opened wire-dedup /phase/shard-rpc/2.0.0 tunnel"
                );
                (tunnel, true)
            }
            Err(error) if refused_as_in_use(&error) => {
                tracing::info!(%peer, "trusted-circle RPC helper is in use by another computer");
                record_attach_outcome(context, generation, true);
                return;
            }
            Err(dedup_err) => {
                tracing::debug!(
                    %peer,
                    error = %format!("{dedup_err:#}"),
                    "peer did not accept /phase/shard-rpc/2.0.0; falling back to v1"
                );
                match context.discovery.open_shard_rpc_tunnel(peer, open).await {
                    Ok(tunnel) => (tunnel, false),
                    Err(error) => {
                        tracing::warn!(%peer, error = %format!("{error:#}"), "trusted-circle RPC tunnel was not established");
                        record_attach_outcome(context, generation, refused_as_in_use(&error));
                        return;
                    }
                }
            }
        }
    } else {
        match context.discovery.open_shard_rpc_tunnel(peer, open).await {
            Ok(tunnel) => (tunnel, false),
            Err(error) => {
                // Dropping `local` fails `llama-server`'s RPC handshake. Signal
                // `attach_failures` immediately so startup aborts before
                // `llama-server` shifts `--tensor-split` onto surviving helpers.
                tracing::warn!(%peer, error = %format!("{error:#}"), "trusted-circle RPC tunnel was not established");
                record_attach_outcome(context, generation, refused_as_in_use(&error));
                return;
            }
        }
    };
    // The opt-in may have been withdrawn while the tunnel was negotiated.
    if !context.gate.is_open() {
        tracing::warn!(%peer, "cluster_enabled turned off during tunnel setup; dropping it");
        record_attach_failure(context, generation);
        return;
    }
    let (responded, mut first_response) = oneshot::channel();
    let mut attached = None;
    let mut active_traffic = None;
    let mut dedup_pump_task: Option<JoinHandle<()>> = None;
    let report = {
        let traffic_counters = context.traffic.as_ref().map(|slot| slot.counters.clone());

        // Replay the consumed header and observe the first remote bytes without
        // assuming anything about the helper's response format.
        let (reader, writer) = local.into_split();
        let writer = FirstResponseWriter {
            writer,
            on_response: Some(|| {
                attached = Some(AttachedTunnel::new(&context.attached, generation));
                active_traffic = context
                    .traffic
                    .as_ref()
                    .map(|slot| ActiveTunnelGuard::new(slot.active_tunnels.clone()));
                let _ = responded.send(());
            }),
        };
        let chained_reader = std::io::Cursor::new(header).chain(reader);
        if use_dedup {
            let (mut dedup_writer, dedup_reader) = tokio::io::duplex(256 * 1024);
            let hashes = context
                .hydrated_hashes
                .clone()
                .unwrap_or_else(|| Arc::new(HashSet::new()));
            let dedup_hits = context.traffic.as_ref().map(|s| s.dedup_hits.clone());
            let dedup_saved = context
                .traffic
                .as_ref()
                .map(|s| s.dedup_saved_bytes.clone());
            dedup_pump_task = Some(tokio::spawn(async move {
                let _ = pump_coordinator_to_dedup_tunnel(
                    chained_reader,
                    &mut dedup_writer,
                    &hashes,
                    dedup_hits.as_deref(),
                    dedup_saved.as_deref(),
                )
                .await;
                let _ = dedup_writer.shutdown().await;
            }));
            let local = tokio::io::join(dedup_reader, writer);
            let splice = tunnel.splice_with_counters(
                local,
                Some(Box::pin(gate_closed(context.gate.clone()))),
                traffic_counters,
            );
            tokio::pin!(splice);
            tokio::select! {
                biased;
                report = &mut splice => report,
                Ok(()) = &mut first_response => splice.await,
                () = tokio::time::sleep(context.config.first_response_timeout) => {
                    tracing::warn!(%peer, "trusted-circle RPC helper did not respond before the startup deadline");
                    if let Some(task) = dedup_pump_task.take() {
                        task.abort();
                    }
                    record_attach_failure(context, generation);
                    return;
                }
            }
        } else {
            let local = tokio::io::join(chained_reader, writer);
            let splice = tunnel.splice_with_counters(
                local,
                Some(Box::pin(gate_closed(context.gate.clone()))),
                traffic_counters,
            );
            tokio::pin!(splice);
            tokio::select! {
                biased;
                report = &mut splice => report,
                Ok(()) = &mut first_response => splice.await,
                () = tokio::time::sleep(context.config.first_response_timeout) => {
                    tracing::warn!(%peer, "trusted-circle RPC helper did not respond before the startup deadline");
                    record_attach_failure(context, generation);
                    return;
                }
            }
        }
    };
    if let Some(task) = dedup_pump_task.take() {
        task.abort();
    }
    if attached.is_none() && report.end != ShardRpcSessionEnd::LocalClosed {
        tracing::warn!(%peer, ?report, "trusted-circle RPC helper closed before responding");
        record_attach_failure(context, generation);
        return;
    }
    if report.end == ShardRpcSessionEnd::LocalClosed {
        tracing::debug!(%peer, ?report, "trusted-circle RPC tunnel closed by llama-server");
    } else {
        tracing::warn!(%peer, ?report, "trusted-circle RPC tunnel ended outside llama-server's control");
        // The tunnel no longer counts as attached by the time anyone woken
        // by the loss asks which peers are unattached.
        drop(attached);
        drop(active_traffic);
        context
            .losses
            .send_modify(|count| *count = count.wrapping_add(1));
    }
}

fn record_attach_failure(context: &ProxyContext, generation: u64) {
    record_attach_outcome(context, generation, false);
}

fn record_attach_outcome(context: &ProxyContext, generation: u64, in_use: bool) {
    if context.spawn_generation.load(Ordering::SeqCst) == generation {
        // Named before the tick, so whoever the tick wakes can attribute it.
        {
            let mut failed = context
                .failed_attaches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Older generations can no longer be asked about.
            failed.retain(|(recorded, _, _)| *recorded == generation);
            // The first reason stands; later dials fail for the same one.
            if !failed.iter().any(|(_, peer, _)| *peer == context.peer) {
                failed.push((generation, context.peer, in_use));
            }
        }
        context
            .attach_failures
            .send_modify(|count| *count = count.wrapping_add(1));
    }
}

async fn gate_closed(gate: RpcClusterGate) {
    // `interval` ticks immediately, so the gate is checked before the first
    // sleep rather than after it.
    let mut checks = tokio::time::interval(RPC_PEER_GATE_POLL_INTERVAL);
    loop {
        checks.tick().await;
        if !gate.is_open() {
            tracing::warn!("cluster_enabled turned off; dropping trusted-circle RPC tunnel");
            return;
        }
    }
}

fn random_session_id() -> Option<[u8; 32]> {
    let mut session_id = [0_u8; 32];
    ring::rand::SystemRandom::new()
        .fill(&mut session_id)
        .ok()
        .map(|()| session_id)
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Coordinator-side wire-dedup pump: reads framed `ggml-rpc` requests from
/// local `llama-server`, replaces any `RPC_CMD_SET_TENSOR` whose payload
/// SHA-256 is confirmed hydrated on the helper with a 354-byte
/// `LUCID_RPC_CMD_SET_TENSOR_HYDRATED` reference, and streams all other
/// frames verbatim.
pub async fn pump_coordinator_to_dedup_tunnel<R, W>(
    mut reader: R,
    mut writer: W,
    hydrated_hashes: &HashSet<[u8; 32]>,
    dedup_hits: Option<&AtomicU64>,
    dedup_saved_bytes: Option<&AtomicU64>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut frame_hdr = [0_u8; GGML_RPC_FRAME_HEADER_BYTES];
    let mut copy_buf = vec![0_u8; 64 * 1024];
    loop {
        match reader.read_exact(&mut frame_hdr).await {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(err) => return Err(err),
        }
        let cmd = frame_hdr[0];
        let mut size_bytes = [0_u8; 8];
        size_bytes.copy_from_slice(&frame_hdr[1..9]);
        let req_size = u64::from_le_bytes(size_bytes);

        let payload_len = req_size.saturating_sub(GGML_RPC_SET_TENSOR_HEADER_BYTES as u64);
        let eligible_dedup = cmd == GGML_RPC_CMD_SET_TENSOR
            && !hydrated_hashes.is_empty()
            && req_size > GGML_RPC_SET_TENSOR_HEADER_BYTES as u64
            && payload_len >= LUCID_RPC_DEDUP_MIN_PAYLOAD_BYTES as u64
            && payload_len <= LUCID_RPC_DEDUP_MAX_PAYLOAD_BYTES as u64;

        if eligible_dedup {
            let mut set_hdr = [0_u8; GGML_RPC_SET_TENSOR_HEADER_BYTES];
            reader.read_exact(&mut set_hdr).await?;
            let payload_usize = usize::try_from(payload_len).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "payload overflow")
            })?;
            let mut payload = vec![0_u8; payload_usize];
            reader.read_exact(&mut payload).await?;
            let digest: [u8; 32] = Sha256::digest(&payload).into();
            if hydrated_hashes.contains(&digest) {
                let mut ref_frame = Vec::with_capacity(
                    GGML_RPC_FRAME_HEADER_BYTES + LUCID_RPC_HYDRATED_REF_BODY_BYTES as usize,
                );
                ref_frame.push(LUCID_RPC_CMD_SET_TENSOR_HYDRATED);
                ref_frame.extend_from_slice(&LUCID_RPC_HYDRATED_REF_BODY_BYTES.to_le_bytes());
                ref_frame.extend_from_slice(&set_hdr);
                ref_frame.extend_from_slice(&digest);
                ref_frame.extend_from_slice(&payload_len.to_le_bytes());
                writer.write_all(&ref_frame).await?;
                writer.flush().await?;
                if let Some(hits) = dedup_hits {
                    hits.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(saved) = dedup_saved_bytes {
                    saved.fetch_add(payload_len.saturating_sub(40), Ordering::Relaxed);
                }
            } else {
                writer.write_all(&frame_hdr).await?;
                writer.write_all(&set_hdr).await?;
                writer.write_all(&payload).await?;
                writer.flush().await?;
            }
            continue;
        }

        // Passthrough for all non-dedup frames (HELLO, GRAPH_COMPUTE, small tensors, etc.)
        writer.write_all(&frame_hdr).await?;
        let mut remaining = req_size;
        while remaining > 0 {
            let to_read =
                usize::try_from(remaining.min(copy_buf.len() as u64)).unwrap_or(copy_buf.len());
            let n = reader.read(&mut copy_buf[..to_read]).await?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated ggml-rpc request frame",
                ));
            }
            writer.write_all(&copy_buf[..n]).await?;
            remaining -= n as u64;
        }
        writer.flush().await?;
    }
}

/// Helper-side wire-dedup pump: reads framed requests from `/phase/shard-rpc/2.0.0`,
/// expands any `LUCID_RPC_CMD_SET_TENSOR_HYDRATED` reference from `<slice_cache_dir>/<sha256>`
/// into a standard `RPC_CMD_SET_TENSOR` frame for local `ggml-rpc-server`, and streams
/// all other frames verbatim. Fails closed on missing or size-mismatched cache files.
pub async fn pump_dedup_tunnel_to_rpc_server<R, W>(
    mut reader: R,
    mut writer: W,
    slice_cache_dir: PathBuf,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut frame_hdr = [0_u8; GGML_RPC_FRAME_HEADER_BYTES];
    let mut copy_buf = vec![0_u8; 64 * 1024];
    loop {
        match reader.read_exact(&mut frame_hdr).await {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(err) => return Err(err),
        }
        let cmd = frame_hdr[0];
        let mut size_bytes = [0_u8; 8];
        size_bytes.copy_from_slice(&frame_hdr[1..9]);
        let req_size = u64::from_le_bytes(size_bytes);

        if cmd == LUCID_RPC_CMD_SET_TENSOR_HYDRATED && req_size == LUCID_RPC_HYDRATED_REF_BODY_BYTES
        {
            let mut set_hdr = [0_u8; GGML_RPC_SET_TENSOR_HEADER_BYTES];
            let mut digest = [0_u8; 32];
            let mut len_bytes = [0_u8; 8];
            reader.read_exact(&mut set_hdr).await?;
            reader.read_exact(&mut digest).await?;
            reader.read_exact(&mut len_bytes).await?;
            let expected_len = u64::from_le_bytes(len_bytes);
            if expected_len > LUCID_RPC_DEDUP_MAX_PAYLOAD_BYTES as u64 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "hydrated tensor length exceeds ceiling",
                ));
            }
            let digest_hex = hex::encode(digest);
            let cache_path = slice_cache_dir.join(&digest_hex);
            let link_meta = tokio::fs::symlink_metadata(&cache_path)
                .await
                .map_err(|err| {
                    std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("hydrated slice {digest_hex} missing on helper: {err}"),
                    )
                })?;
            if link_meta.file_type().is_symlink() || !link_meta.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("hydrated slice {digest_hex} is not a regular file"),
                ));
            }
            let mut file = tokio::fs::File::open(&cache_path).await.map_err(|err| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("hydrated slice {digest_hex} missing on helper: {err}"),
                )
            })?;
            let actual_len = file.metadata().await?.len();
            if actual_len != expected_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "hydrated slice {digest_hex} size mismatch: expected {expected_len}, got {actual_len}"
                    ),
                ));
            }
            let total_size = (GGML_RPC_SET_TENSOR_HEADER_BYTES as u64)
                .checked_add(expected_len)
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "frame size overflow")
                })?;
            let mut out_hdr = [0_u8; GGML_RPC_FRAME_HEADER_BYTES];
            out_hdr[0] = GGML_RPC_CMD_SET_TENSOR;
            out_hdr[1..9].copy_from_slice(&total_size.to_le_bytes());
            writer.write_all(&out_hdr).await?;
            writer.write_all(&set_hdr).await?;
            let mut remaining = expected_len;
            let mut sha = Sha256::new();
            while remaining > 0 {
                let to_read =
                    usize::try_from(remaining.min(copy_buf.len() as u64)).unwrap_or(copy_buf.len());
                let n = file.read(&mut copy_buf[..to_read]).await?;
                if n == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "hydrated slice file truncated during replay",
                    ));
                }
                sha.update(&copy_buf[..n]);
                remaining -= n as u64;
                // A file damaged on disk never completes a tensor. Without it,
                // the next load fetches the slice again.
                if remaining == 0 && sha.finalize_reset().as_slice() != digest {
                    let _ = tokio::fs::remove_file(&cache_path).await;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("hydrated slice {digest_hex} is damaged on disk"),
                    ));
                }
                writer.write_all(&copy_buf[..n]).await?;
            }
            writer.flush().await?;
            continue;
        }

        // Passthrough
        writer.write_all(&frame_hdr).await?;
        let mut remaining = req_size;
        while remaining > 0 {
            let to_read =
                usize::try_from(remaining.min(copy_buf.len() as u64)).unwrap_or(copy_buf.len());
            let n = reader.read(&mut copy_buf[..to_read]).await?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated ggml-rpc request frame on helper",
                ));
            }
            writer.write_all(&copy_buf[..n]).await?;
            remaining -= n as u64;
        }
        writer.flush().await?;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use phase_identity::NodeIdentity;
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::shard_worker::make_opt_in_inbound_shard_rpc_handler;
    use crate::shard_worker::shard_rpc_test_support::*;

    /// The HELLO frame the pinned llama.cpp client opens with: command
    /// `0x0e`, a 24-byte payload.
    fn hello() -> Vec<u8> {
        let mut frame = vec![GGML_RPC_CMD_HELLO];
        frame.extend_from_slice(&24_u64.to_le_bytes());
        frame.extend_from_slice(&[0_u8; 24]);
        frame
    }

    #[test]
    fn rpc_peer_flags_are_validated_before_any_network_is_touched() {
        let a = PeerId::random().to_string();
        let b = PeerId::random().to_string();
        assert_eq!(
            parse_rpc_peer_ids(&[a.clone(), format!(" {b} ")])
                .unwrap()
                .len(),
            2
        );
        assert!(parse_rpc_peer_ids(&["not-a-peer".to_string()]).is_err());
        let duplicate = parse_rpc_peer_ids(&[a.clone(), a.clone()]).unwrap_err();
        assert!(duplicate.to_string().contains("duplicate"), "{duplicate}");
        let too_many: Vec<String> = (0..=MAX_RPC_ENDPOINTS)
            .map(|_| PeerId::random().to_string())
            .collect();
        assert!(parse_rpc_peer_ids(&too_many).is_err());

        let loopback = vec!["127.0.0.1:50052".to_string()];
        let one_peer = std::slice::from_ref(&a);
        // A tensor split needs some RPC endpoint; enrolled peers count.
        assert!(validate_rpc_offload_cli(&[], one_peer, Some("30,70")).is_ok());
        let missing = validate_rpc_offload_cli(&[], &[], Some("30,70")).unwrap_err();
        assert!(
            missing
                .to_string()
                .contains("requires --llama-rpc-servers or --llama-rpc-peers"),
            "{missing}"
        );
        // Peers never relax the loopback-only or split-syntax rules.
        assert!(
            validate_rpc_offload_cli(&["198.51.100.7:50052".to_string()], one_peer, None).is_err()
        );
        assert!(validate_rpc_offload_cli(&loopback, one_peer, Some("0,0")).is_err());
        // Explicit servers plus peers share one endpoint budget.
        let fifteen_peers: Vec<String> = (0..MAX_RPC_ENDPOINTS - 1)
            .map(|_| PeerId::random().to_string())
            .collect();
        assert!(validate_rpc_offload_cli(&loopback, &fifteen_peers, None).is_ok());
        let two_servers = vec!["127.0.0.1:50052".to_string(), "127.0.0.1:50053".to_string()];
        assert!(validate_rpc_offload_cli(&two_servers, &fifteen_peers, None).is_err());
    }

    #[test]
    fn only_a_bounded_ggml_rpc_hello_opens_a_tunnel() {
        let header = |command: u8, size: u64| {
            let mut frame = [0_u8; GGML_RPC_FRAME_HEADER_BYTES];
            frame[0] = command;
            frame[1..].copy_from_slice(&size.to_le_bytes());
            frame
        };
        assert!(is_ggml_rpc_hello(&header(GGML_RPC_CMD_HELLO, 24)));
        assert!(is_ggml_rpc_hello(&header(GGML_RPC_CMD_HELLO, 0)));
        assert!(!is_ggml_rpc_hello(&header(
            GGML_RPC_CMD_HELLO,
            GGML_RPC_MAX_HELLO_PAYLOAD_BYTES + 1
        )));
        assert!(!is_ggml_rpc_hello(&header(0x00, 24)));
        // Anything a browser can send starts with an HTTP method token.
        let mut http = [0_u8; GGML_RPC_FRAME_HEADER_BYTES];
        http.copy_from_slice(b"GET / HTT");
        assert!(!is_ggml_rpc_hello(&http));
    }

    struct Pair {
        _provider: Arc<Discovery>,
        coordinator: Arc<Discovery>,
        provider_peer: PeerId,
        provider_config: Arc<crate::node_config::NodeConfigStore>,
        backend: EchoBackend,
    }

    /// Provider (real shard-rpc bridge onto an echo backend, enrolling
    /// `coordinator` iff `enrolled`) connected to a coordinator node.
    async fn provider_and_coordinator(enrolled: bool) -> Pair {
        let provider_identity = NodeIdentity::generate();
        let coordinator_identity = NodeIdentity::generate();
        let provider = discovery_for(&provider_identity);
        let coordinator = discovery_for(&coordinator_identity);
        connect(&coordinator, &provider).await;
        let backend = EchoBackend::start().await;
        let provider_config = cluster_config(true);
        let enrolled_identities: Vec<&NodeIdentity> = if enrolled {
            vec![&coordinator_identity]
        } else {
            Vec::new()
        };
        provider
            .set_shard_rpc_handler(Some(
                make_opt_in_inbound_shard_rpc_handler(
                    policy_enrolling(&enrolled_identities),
                    provider_config.clone(),
                    backend.port,
                )
                .unwrap(),
            ))
            .unwrap();
        Pair {
            provider_peer: *provider.local_peer_id(),
            _provider: provider,
            coordinator,
            provider_config,
            backend,
        }
    }

    fn set_one_shot_helper(pair: &Pair, reply: Option<&'static [u8]>) {
        use phase_net::{ShardRpcAdmission, ShardRpcHandler, ShardRpcLocalEndpoint};

        pair._provider
            .set_shard_rpc_handler(Some(ShardRpcHandler::new(move |_, _| async move {
                let (mut helper, bridge) = tokio::io::duplex(128);
                tokio::spawn(async move {
                    let mut request = vec![0; hello().len()];
                    helper.read_exact(&mut request).await.unwrap();
                    assert_eq!(request, hello());
                    if let Some(reply) = reply {
                        helper.write_all(reply).await.unwrap();
                        helper.shutdown().await.unwrap();
                    } else {
                        let mut probe = [0];
                        let _ = helper.read(&mut probe).await;
                    }
                });
                ShardRpcAdmission::Accept(ShardRpcLocalEndpoint::new(bridge))
            })))
            .unwrap();
    }

    fn switch_gate(open: bool) -> (RpcClusterGate, Arc<AtomicBool>) {
        let state = Arc::new(AtomicBool::new(open));
        let reader = state.clone();
        (
            RpcClusterGate::new(move || reader.load(Ordering::SeqCst)),
            state,
        )
    }

    async fn bind_one(
        pair: &Pair,
        gate: RpcClusterGate,
        config: RpcPeerTunnelConfig,
    ) -> (RpcPeerProxySet, SocketAddr) {
        let proxies =
            RpcPeerOffload::new(pair.coordinator.clone(), vec![pair.provider_peer], config)
                .unwrap()
                .bind(gate)
                .await
                .unwrap();
        let endpoints = proxies.rpc_endpoints();
        assert_eq!(endpoints.len(), 1);
        let endpoint = endpoints[0].parse().unwrap();
        (proxies, endpoint)
    }

    /// `true` once the connection's read side reports EOF or an error.
    async fn closed_within(stream: &mut TcpStream, within: Duration) -> bool {
        let mut byte = [0_u8; 1];
        matches!(
            tokio::time::timeout(within, stream.read(&mut byte)).await,
            Ok(Ok(0)) | Ok(Err(_))
        )
    }

    async fn wait_until(within: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let started = tokio::time::Instant::now();
        while started.elapsed() < within {
            if condition() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        condition()
    }

    /// Connect as llama-server does: HELLO first, then (echoed) traffic.
    async fn rpc_client(endpoint: SocketAddr) -> TcpStream {
        let mut stream = TcpStream::connect(endpoint).await.unwrap();
        let hello = hello();
        stream.write_all(&hello).await.unwrap();
        let mut echoed = vec![0_u8; hello.len()];
        tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut echoed))
            .await
            .expect("HELLO reaches the provider backend and comes back")
            .unwrap();
        assert_eq!(
            echoed, hello,
            "the consumed HELLO header is replayed intact"
        );
        stream
    }

    #[test]
    fn offload_config_rejects_self_duplicates_and_empty_peer_sets() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let coordinator = discovery_for(&NodeIdentity::generate());
            let other = PeerId::random();
            let own = *coordinator.local_peer_id();
            let config = RpcPeerTunnelConfig::default;
            assert!(RpcPeerOffload::new(coordinator.clone(), vec![other], config()).is_ok());
            assert!(RpcPeerOffload::new(coordinator.clone(), Vec::new(), config()).is_err());
            assert!(RpcPeerOffload::new(coordinator.clone(), vec![own], config()).is_err());
            assert!(
                RpcPeerOffload::new(coordinator.clone(), vec![other, other], config()).is_err()
            );
            let no_slots = RpcPeerTunnelConfig {
                max_connections_per_peer: 0,
                ..config()
            };
            assert!(RpcPeerOffload::new(coordinator, vec![other], no_slots).is_err());
        });
    }

    #[tokio::test]
    async fn unenrolled_peer_does_not_block_other_slice_helpers() {
        let coordinator = discovery_for(&NodeIdentity::generate());
        let allowed = PeerId::random();
        let denied = PeerId::random();
        let offload = RpcPeerOffload::new(
            coordinator,
            vec![allowed, denied],
            RpcPeerTunnelConfig::default(),
        )
        .unwrap()
        .with_peer_enrollment(move |peer| *peer == allowed);
        let (gate, _) = switch_gate(true);
        assert!(offload.bind_subset(gate.clone(), &[denied]).await.is_err());
        assert!(offload.bind_subset(gate, &[allowed]).await.is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slice_plan_binds_only_its_own_helpers_in_plan_order() {
        let coordinator = discovery_for(&NodeIdentity::generate());
        let (a, b, c) = (PeerId::random(), PeerId::random(), PeerId::random());
        let offload =
            RpcPeerOffload::new(coordinator, vec![a, b, c], RpcPeerTunnelConfig::default())
                .unwrap();
        let (gate, _) = switch_gate(true);

        let subset = offload.bind_subset(gate.clone(), &[c, a]).await.unwrap();
        assert_eq!(subset.rpc_endpoints().len(), 2);
        assert_eq!(
            subset.unattached_peers(),
            [c, a],
            "one loopback endpoint per plan helper, in the plan's device order"
        );
        super::super::validate_loopback_rpc_servers(&subset.rpc_endpoints()).unwrap();

        for (peers, needle) in [
            (vec![], "at least one peer"),
            (vec![a, PeerId::random()], "not a configured RPC peer"),
            (vec![b, b], "twice"),
        ] {
            let error = offload
                .bind_subset(gate.clone(), &peers)
                .await
                .err()
                .expect("an invalid subset is refused");
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            assert!(error.to_string().contains(needle), "{error}");
        }
        assert_eq!(offload.bind(gate).await.unwrap().rpc_endpoints().len(), 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn proxy_tunnels_loopback_tcp_to_the_enrolled_providers_backend() {
        let _gate = two_node_gate().await;
        let pair = provider_and_coordinator(true).await;
        let (gate, _) = switch_gate(true);
        let (proxies, endpoint) = bind_one(&pair, gate, RpcPeerTunnelConfig::default()).await;
        assert!(endpoint.ip().is_loopback() && endpoint.port() != 0);
        super::super::validate_loopback_rpc_servers(&proxies.rpc_endpoints())
            .expect("proxy endpoints satisfy the Wave 1 loopback rule");

        // What llama-server does: connect to the --rpc endpoint and speak.
        assert_eq!(proxies.unattached_peers(), [pair.provider_peer]);
        let rpc = rpc_client(endpoint).await;
        assert!(
            proxies.unattached_peers().is_empty(),
            "an established tunnel attaches the peer's device"
        );
        let payload = pattern(3 * 1024 * 1024 + 1, 0x77);
        let expected = payload.clone();
        let (mut reader, mut writer) = rpc.into_split();
        let write = tokio::spawn(async move {
            writer.write_all(&payload).await.unwrap();
            writer
        });
        let mut echoed = vec![0_u8; expected.len()];
        tokio::time::timeout(Duration::from_secs(30), reader.read_exact(&mut echoed))
            .await
            .expect("round trip completes")
            .unwrap();
        assert!(
            echoed == expected,
            "bytes survive coordinator -> provider -> backend -> back"
        );
        let rpc = reader.reunite(write.await.unwrap()).unwrap();
        assert!(pair.backend.wait_live(1, Duration::from_secs(2)).await);

        // llama-server closing its socket is a clean local close: the bridge
        // connection is released and no loss is reported.
        let losses = proxies.remote_losses();
        drop(rpc);
        assert!(pair.backend.wait_live(0, Duration::from_secs(5)).await);
        assert!(wait_until(Duration::from_secs(5), || proxies.live_connections() == 0).await);
        assert_eq!(*losses.borrow(), 0);
        assert_eq!(proxies.unattached_peers(), [pair.provider_peer]);

        // Generations only move forward: a tunnel whose connection arrived
        // in an older generation never counts and never resets a newer one.
        {
            let attachment = Arc::new(std::sync::Mutex::new(Attachment::default()));
            let current = AttachedTunnel::new(&attachment, 2);
            let stale = AttachedTunnel::new(&attachment, 1);
            assert_eq!(attachment.lock().unwrap().tunnels, 1);
            drop(stale);
            assert_eq!(attachment.lock().unwrap().tunnels, 1);
            drop(current);
            assert_eq!(attachment.lock().unwrap().tunnels, 0);
        }

        // A respawn counts only its own tunnels: one still open from the
        // previous child no longer attaches the device.
        let previous_child = rpc_client(endpoint).await;
        assert!(proxies.unattached_peers().is_empty());
        proxies.begin_respawn();
        assert_eq!(
            proxies.unattached_peers(),
            [pair.provider_peer],
            "a lingering tunnel of the crashed child must not count for its respawn"
        );
        let respawned_child = rpc_client(endpoint).await;
        assert!(proxies.unattached_peers().is_empty());
        drop(previous_child);
        assert!(wait_until(Duration::from_secs(5), || proxies.live_connections() == 1).await);
        assert!(
            proxies.unattached_peers().is_empty(),
            "the old tunnel closing does not detach the respawn's device"
        );
        drop(respawned_child);
        assert!(wait_until(Duration::from_secs(5), || proxies.live_connections() == 0).await);
        assert_eq!(proxies.unattached_peers(), [pair.provider_peer]);

        // Dropping the proxy set closes the listener.
        drop(proxies);
        assert!(
            wait_until(Duration::from_secs(2), || std::net::TcpStream::connect(
                endpoint
            )
            .is_err())
            .await
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn proxy_dials_nothing_for_non_rpc_or_silent_clients() {
        let _gate = two_node_gate().await;
        let pair = provider_and_coordinator(true).await;
        let (gate, _) = switch_gate(true);
        let config = RpcPeerTunnelConfig {
            handshake_timeout: Duration::from_millis(300),
            ..RpcPeerTunnelConfig::default()
        };
        let (proxies, endpoint) = bind_one(&pair, gate, config).await;

        // A browser-style HTTP request, a silent client, and an oversized
        // HELLO are all dropped without a tunnel or a reported loss.
        let mut browser = TcpStream::connect(endpoint).await.unwrap();
        browser
            .write_all(b"POST /x HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        assert!(closed_within(&mut browser, Duration::from_secs(2)).await);
        let mut silent = TcpStream::connect(endpoint).await.unwrap();
        assert!(closed_within(&mut silent, Duration::from_secs(2)).await);
        let mut oversized = TcpStream::connect(endpoint).await.unwrap();
        let mut frame = vec![GGML_RPC_CMD_HELLO];
        frame.extend_from_slice(&u64::MAX.to_le_bytes());
        oversized.write_all(&frame).await.unwrap();
        assert!(closed_within(&mut oversized, Duration::from_secs(2)).await);

        assert!(wait_until(Duration::from_secs(5), || proxies.live_connections() == 0).await);
        assert_eq!(pair.backend.accepted.load(Ordering::SeqCst), 0);
        assert_eq!(*proxies.remote_losses().borrow(), 0);
        assert_eq!(
            *proxies.attach_failures().borrow(),
            0,
            "non-HELLO or silent clients must never trigger a startup attach failure"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn proxy_fails_closed_on_local_gate_and_reports_remote_revocation() {
        let _gate = two_node_gate().await;
        let pair = provider_and_coordinator(true).await;
        let (gate, open) = switch_gate(false);
        let (proxies, endpoint) = bind_one(&pair, gate, RpcPeerTunnelConfig::default()).await;
        let losses = proxies.remote_losses();

        // Coordinator gate closed: connections are dropped and nothing ever
        // reaches the provider.
        let mut refused = TcpStream::connect(endpoint).await.unwrap();
        assert!(closed_within(&mut refused, Duration::from_secs(2)).await);
        assert_eq!(pair.backend.accepted.load(Ordering::SeqCst), 0);

        // Gate open: tunnel established. Closing the gate drops it.
        open.store(true, Ordering::SeqCst);
        let mut live = rpc_client(endpoint).await;
        open.store(false, Ordering::SeqCst);
        assert!(closed_within(&mut live, Duration::from_secs(3)).await);
        assert!(pair.backend.wait_live(0, Duration::from_secs(3)).await);
        assert!(wait_until(Duration::from_secs(3), || *losses.borrow() >= 1).await);

        // The provider withdrawing cluster_enabled mid-session also drops the
        // tunnel, and is reported as a loss.
        open.store(true, Ordering::SeqCst);
        let mut live = rpc_client(endpoint).await;
        let before = *losses.borrow();
        set_cluster(&pair.provider_config, false);
        assert!(closed_within(&mut live, Duration::from_secs(3)).await);
        drop(live);
        assert!(wait_until(Duration::from_secs(5), || *losses.borrow() > before).await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn helper_closing_without_a_hello_response_reports_attach_failure() {
        let _gate = two_node_gate().await;
        let pair = provider_and_coordinator(true).await;
        set_one_shot_helper(&pair, Some(b""));
        let (gate, _) = switch_gate(true);
        let (proxies, endpoint) = bind_one(&pair, gate, RpcPeerTunnelConfig::default()).await;
        let mut failures = proxies.attach_failures();
        let mut client = TcpStream::connect(endpoint).await.unwrap();
        client.write_all(&hello()).await.unwrap();

        tokio::time::timeout(Duration::from_secs(5), failures.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*failures.borrow(), 1);
        assert_eq!(proxies.unattached_peers(), [pair.provider_peer]);
        assert_eq!(*proxies.remote_losses().borrow(), 0);
        assert!(closed_within(&mut client, Duration::from_secs(2)).await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_attach_failure_names_only_the_helper_whose_tunnel_failed() {
        let _gate = two_node_gate().await;
        let pair = provider_and_coordinator(true).await;
        set_one_shot_helper(&pair, Some(b""));
        let (gate, _) = switch_gate(true);
        // llama-server dials helpers one by one: the first fails before the
        // second is ever dialled.
        let not_yet_dialled = PeerId::random();
        let proxies = RpcPeerOffload::new(
            pair.coordinator.clone(),
            vec![pair.provider_peer, not_yet_dialled],
            RpcPeerTunnelConfig::default(),
        )
        .unwrap()
        .bind(gate)
        .await
        .unwrap();
        let mut failures = proxies.attach_failures();
        let endpoint: SocketAddr = proxies.rpc_endpoints()[0].parse().unwrap();
        let mut client = TcpStream::connect(endpoint).await.unwrap();
        client.write_all(&hello()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), failures.changed())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            proxies.unattached_peers(),
            [pair.provider_peer, not_yet_dialled]
        );
        assert_eq!(
            proxies.attach_failed_peers(),
            [pair.provider_peer],
            "only the helper whose own tunnel failed is to blame"
        );
        // A respawn starts a clean slate.
        proxies.begin_respawn();
        assert!(proxies.attach_failed_peers().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_helper_in_use_by_another_computer_refuses_at_once_and_is_not_blamed() {
        let _gate = two_node_gate().await;
        let coordinator_identity = NodeIdentity::generate();
        let other_identity = NodeIdentity::generate();
        let provider = discovery_for(&NodeIdentity::generate());
        let coordinator = discovery_for(&coordinator_identity);
        let other = discovery_for(&other_identity);
        connect(&coordinator, &provider).await;
        connect(&other, &provider).await;
        let backend = EchoBackend::start().await;
        let policy = policy_enrolling(&[&coordinator_identity, &other_identity]);
        let workload = crate::shard_worker::RpcWorkloadGate::default();
        provider
            .set_shard_rpc_handler(Some(
                crate::shard_worker::make_opt_in_inbound_shard_rpc_handler_with_gate(
                    policy.clone(),
                    cluster_config(true),
                    backend.port,
                    workload.clone(),
                )
                .unwrap(),
            ))
            .unwrap();
        let slices = tempfile::tempdir().unwrap();
        provider
            .set_shard_rpc_dedup_handler(Some(
                crate::shard_worker::make_opt_in_inbound_shard_rpc_dedup_handler_with_gate(
                    policy,
                    cluster_config(true),
                    backend.port,
                    slices.path().join("slices"),
                    workload.clone(),
                )
                .unwrap(),
            ))
            .unwrap();
        let peer = *provider.local_peer_id();
        let bind = |discovery: Arc<Discovery>, hydrated: bool| async move {
            // A helper with cached slices is reached over the dedup tunnel.
            let hashes = HashMap::from([(peer, Arc::new(HashSet::from([[1_u8; 32]])))]);
            RpcPeerOffload::new(discovery, vec![peer], RpcPeerTunnelConfig::default())
                .unwrap()
                .bind_subset_with_hydration(
                    RpcClusterGate::new(|| true),
                    &[peer],
                    if hydrated { hashes } else { HashMap::new() },
                )
                .await
                .unwrap()
        };

        // The other computer's model is loaded on the helper.
        let theirs = bind(other, false).await;
        let endpoint: SocketAddr = theirs.rpc_endpoints()[0].parse().unwrap();
        let live = rpc_client(endpoint).await;

        for hydrated in [false, true] {
            let ours = bind(coordinator.clone(), hydrated).await;
            let mut failures = ours.attach_failures();
            let endpoint: SocketAddr = ours.rpc_endpoints()[0].parse().unwrap();
            let mut client = TcpStream::connect(endpoint).await.unwrap();
            client.write_all(&hello()).await.unwrap();
            // Well before the deadline for a helper that never answers.
            tokio::time::timeout(Duration::from_secs(3), failures.changed())
                .await
                .expect("refused without waiting")
                .unwrap();
            assert_eq!(ours.in_use_peers(), [peer]);
            assert!(ours.attach_failed_peers().is_empty());
        }

        // Once their model is unloaded, this computer gets the helper.
        drop(live);
        drop(theirs);
        let own = *coordinator.local_peer_id();
        assert!(wait_until(Duration::from_secs(5), || !workload.in_use_by_other(&own)).await);
        let ours = bind(coordinator, true).await;
        let endpoint: SocketAddr = ours.rpc_endpoints()[0].parse().unwrap();
        let _live = rpc_client(endpoint).await;
        assert!(ours.in_use_peers().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn silent_helper_reports_attach_failure_at_the_response_deadline() {
        let _gate = two_node_gate().await;
        let pair = provider_and_coordinator(true).await;
        set_one_shot_helper(&pair, None);
        let (gate, _) = switch_gate(true);
        assert_eq!(
            RpcPeerTunnelConfig::default().first_response_timeout,
            Duration::from_secs(5)
        );
        let config = RpcPeerTunnelConfig {
            first_response_timeout: Duration::from_millis(200),
            ..RpcPeerTunnelConfig::default()
        };
        let (proxies, endpoint) = bind_one(&pair, gate, config).await;
        let mut failures = proxies.attach_failures();
        let mut client = TcpStream::connect(endpoint).await.unwrap();
        client.write_all(&hello()).await.unwrap();

        tokio::time::timeout(Duration::from_secs(4), failures.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*failures.borrow(), 1);
        assert_eq!(proxies.unattached_peers(), [pair.provider_peer]);
        assert!(closed_within(&mut client, Duration::from_secs(2)).await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn helper_closing_after_a_response_does_not_report_attach_failure() {
        let _gate = two_node_gate().await;
        let pair = provider_and_coordinator(true).await;
        set_one_shot_helper(&pair, Some(b"x"));
        let (gate, _) = switch_gate(true);
        let (proxies, endpoint) = bind_one(&pair, gate, RpcPeerTunnelConfig::default()).await;
        let mut client = TcpStream::connect(endpoint).await.unwrap();
        client.write_all(&hello()).await.unwrap();
        let mut bytes = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, b"x");
        drop(client);
        assert!(wait_until(Duration::from_secs(5), || proxies.live_connections() == 0).await);
        assert_eq!(*proxies.attach_failures().borrow(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn proxy_refuses_unenrolled_coordinators_and_excess_connections() {
        let _gate = two_node_gate().await;
        // The provider does not enroll this coordinator: llama-server's
        // connection is dropped and the backend is never reached.
        let pair = provider_and_coordinator(false).await;
        let (gate, _) = switch_gate(true);
        let (proxies, endpoint) =
            bind_one(&pair, gate.clone(), RpcPeerTunnelConfig::default()).await;
        let attach_failures = proxies.attach_failures();
        let mut refused = TcpStream::connect(endpoint).await.unwrap();
        refused.write_all(&hello()).await.unwrap();
        assert!(closed_within(&mut refused, Duration::from_secs(5)).await);
        assert!(wait_until(Duration::from_secs(5), || proxies.live_connections() == 0).await);
        assert_eq!(pair.backend.accepted.load(Ordering::SeqCst), 0);
        assert_eq!(*proxies.remote_losses().borrow(), 0);
        assert_eq!(
            *attach_failures.borrow(),
            1,
            "a post-HELLO refused tunnel must tick attach_failures immediately"
        );
        assert_eq!(
            proxies.unattached_peers(),
            [pair.provider_peer],
            "a refused tunnel never counts as an attached device"
        );

        // Per-peer connection cap.
        let pair = provider_and_coordinator(true).await;
        let (proxies, endpoint) = bind_one(
            &pair,
            gate,
            RpcPeerTunnelConfig {
                max_connections_per_peer: 1,
                ..RpcPeerTunnelConfig::default()
            },
        )
        .await;
        let cap_attach_failures = proxies.attach_failures();
        // Silent clients waiting for HELLO never take the only tunnel slot.
        let mut silent = Vec::new();
        for _ in 0..3 {
            silent.push(TcpStream::connect(endpoint).await.unwrap());
        }
        let _first = rpc_client(endpoint).await;
        // A second real client is refused at the cap after its HELLO, well
        // before any handshake timeout could explain the close.
        let mut second = TcpStream::connect(endpoint).await.unwrap();
        second.write_all(&hello()).await.unwrap();
        assert!(closed_within(&mut second, Duration::from_millis(500)).await);
        assert_eq!(pair.backend.accepted.load(Ordering::SeqCst), 1);
        assert_eq!(
            *cap_attach_failures.borrow(),
            0,
            "rejecting an excess connection at cap must not abort startup"
        );
        for mut stream in silent {
            assert!(closed_within(&mut stream, Duration::from_secs(3)).await);
        }
        assert!(wait_until(Duration::from_secs(3), || proxies.live_connections() == 1).await);
    }

    #[tokio::test]
    async fn ending_a_share_stops_every_transfer_that_uses_it() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, &vec![7_u8; 4 << 20]).unwrap();
        let shares = SliceShares::default();
        let peer = PeerId::random();
        let (sender, live) = watch::channel(());
        let share = shares.share(
            SliceGrant {
                peer,
                model: [3; 32],
                path: file.path().to_path_buf(),
                ranges: vec![(0, 4 << 20)],
                allowed: Box::new(|| true),
                sent: None,
                live,
            },
            sender,
        );
        // Two at once, as helpers pull, each stuck on a reader that stopped.
        let mut transfers = Vec::new();
        for _ in 0..2 {
            let (frames, mut reader) = mpsc::channel(1);
            let shares = shares.clone();
            let request = BlobStreamRequest {
                schema_version: phase_net::BLOB_STREAM_SCHEMA_VERSION,
                content_id: [3; 32],
                offset: 0,
                deadline_unix_ms: u64::MAX,
                idle_timeout_ms: 60_000,
                metadata: slice_request_metadata(4 << 20),
            };
            let transfer = tokio::spawn(async move { shares.serve(peer, request, frames).await });
            let first = reader.recv().await.unwrap().kind;
            assert!(matches!(first, BlobStreamFrameKind::Accepted { .. }));
            transfers.push((transfer, reader));
        }
        drop(share);
        for (transfer, _reader) in transfers {
            tokio::time::timeout(Duration::from_secs(5), transfer)
                .await
                .expect("the transfer ends with the share")
                .unwrap();
        }
    }

    #[tokio::test]
    async fn wire_dedup_round_trips_set_tensor_and_saves_bandwidth() {
        let cache_dir = tempfile::tempdir().unwrap();
        // 256 KiB tensor payload (well below ggml-rpc's 10 MiB threshold!)
        let payload: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let digest_hex = hex::encode(digest);
        std::fs::write(cache_dir.path().join(&digest_hex), &payload).unwrap();

        // Build HELLO + SET_TENSOR (hit) + SET_TENSOR (miss) stream
        let mut original = Vec::new();
        original.extend_from_slice(&hello());

        let set_hdr = [0x42_u8; GGML_RPC_SET_TENSOR_HEADER_BYTES];
        let hit_total = (set_hdr.len() + payload.len()) as u64;
        original.push(GGML_RPC_CMD_SET_TENSOR);
        original.extend_from_slice(&hit_total.to_le_bytes());
        original.extend_from_slice(&set_hdr);
        original.extend_from_slice(&payload);

        let miss_payload = vec![0x99_u8; 128 * 1024];
        let miss_total = (set_hdr.len() + miss_payload.len()) as u64;
        original.push(GGML_RPC_CMD_SET_TENSOR);
        original.extend_from_slice(&miss_total.to_le_bytes());
        original.extend_from_slice(&set_hdr);
        original.extend_from_slice(&miss_payload);

        let mut hydrated = HashSet::new();
        hydrated.insert(digest);
        let hits = AtomicU64::new(0);
        let saved = AtomicU64::new(0);

        let mut wire = Vec::new();
        pump_coordinator_to_dedup_tunnel(
            std::io::Cursor::new(&original),
            &mut wire,
            &hydrated,
            Some(&hits),
            Some(&saved),
        )
        .await
        .unwrap();

        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert!(saved.load(Ordering::Relaxed) >= 256 * 1024 - 64);
        assert!(
            wire.len() + 250_000 < original.len(),
            "wire bytes ({}) must save >250 KB over original ({})",
            wire.len(),
            original.len()
        );

        let mut replayed = Vec::new();
        pump_dedup_tunnel_to_rpc_server(
            std::io::Cursor::new(&wire),
            &mut replayed,
            cache_dir.path().to_path_buf(),
        )
        .await
        .unwrap();

        assert_eq!(
            replayed, original,
            "helper replay must reconstruct the exact ggml-rpc stream byte-for-byte"
        );

        // A slice damaged on disk, same length, never completes its tensor and
        // is dropped, so the next load fetches it again.
        let cached = cache_dir.path().join(&digest_hex);
        let mut damaged = payload.clone();
        damaged[1000] ^= 1;
        std::fs::write(&cached, &damaged).unwrap();
        let mut partial_replay = Vec::new();
        let err = pump_dedup_tunnel_to_rpc_server(
            std::io::Cursor::new(&wire),
            &mut partial_replay,
            cache_dir.path().to_path_buf(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            partial_replay.len() < hello().len() + GGML_RPC_FRAME_HEADER_BYTES + hit_total as usize
        );
        assert!(!cached.exists());

        // A missing file must fail closed on replay.
        let mut failed_replay = Vec::new();
        let err = pump_dedup_tunnel_to_rpc_server(
            std::io::Cursor::new(&wire),
            &mut failed_replay,
            cache_dir.path().to_path_buf(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }
}
