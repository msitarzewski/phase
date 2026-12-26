// SPDX-License-Identifier: Apache-2.0

#![deny(unsafe_code)]

//! libp2p, Kademlia DHT, mDNS, Noise+QUIC transport. Decentralized peer
//! discovery and capability advertisement for the Phase substrate.
//!
//! This crate carries the network code that lived inside
//! `daemon/src/network/` prior to phase-core M2. Job execution itself stays
//! out of phase-net — `Discovery` is purely about peer discovery, capability
//! gossip, manifest publication, and the JobOffer/JobResponse wire surface.
//! The execution-side `Worker` trait lives in `phase-protocol`; the wasmtime
//! implementation lives in `crates/plasm/` (after M7).

pub mod discovery;
pub mod peer;
pub mod protocol;

pub use discovery::{
    is_allowed_tor_multiaddr, parse_tor_dial_target, BlobStream, BlobStreamHandler,
    BlobTransferHandler, CapacityOfferHandler, CapacityOfferReply, Discovery, DiscoveryConfig,
    JobRelayHandler, JobRelayLiveStream, JobRelayStreamHandler, NatReachability, NearbyMdnsPeer,
    PairHandler, PeerTransportMetrics, ReachabilityConfig, ReachabilityConnection,
    ReachabilityPath, ReachabilityRole, ReachabilitySnapshot, RelayServerLimits, RendezvousPeer,
    RendezvousServerLimits, ShardHydrateHandler, ShardHydrateReply, ShardRpcAdmission,
    ShardRpcHandler, ShardRpcLocalEndpoint, ShardRpcRevocation, ShardRpcSessionEnd,
    ShardRpcSessionReport, ShardRpcTrafficCounters, ShardRpcTunnel, ShardStageHandler,
    Socks5Target, Socks5TorTransport, TorAddressError, TorSocks5Config,
    CAPACITY_OFFER_MIN_INTERVAL, CAPACITY_OFFER_RATE_LIMITED_REASON,
    MAX_INBOUND_SHARD_RPC_SESSIONS, MAX_INBOUND_SHARD_RPC_SESSIONS_PER_PEER,
    MAX_OUTBOUND_CAPACITY_OFFERS, MAX_OUTBOUND_SHARD_RPC_SESSIONS,
    MAX_PENDING_SHARD_RPC_HANDSHAKES, MAX_PENDING_SHARD_RPC_HANDSHAKES_PER_PEER,
};
pub use peer::{BandwidthBucket, LatencyBucket, PeerCapabilities, PeerInfo};
pub use protocol::{
    read_pair_frame, write_pair_frame, BlobStreamError, BlobStreamFrame, BlobStreamFrameKind,
    BlobStreamRequest, BlobStreamValidator, CapacityOfferError, CapacityOfferRequestFrame,
    CapacityOfferResponseFrame, CapacityOfferResponseKind, JobOffer, JobRelayRequest,
    JobRelayResponse, JobRelayStreamControl, JobRelayStreamControlKind, JobRelayStreamError,
    JobRelayStreamFrame, JobRelayStreamFrameKind, JobRelayStreamOpen, JobRelayStreamValidator,
    JobRequest, JobRequirements, JobResponse, JobResult, RejectionReason, ShardHydrateError,
    ShardHydrateRequestFrame, ShardHydrateResponseFrame, ShardHydrateResponseKind,
    ShardRpcDecision, ShardRpcDecisionKind, ShardRpcError, ShardRpcOpen, ShardStageError,
    ShardStageRequest, ShardStageResponse, ShardStageResponseKind,
    BLOB_STREAM_DEFAULT_IDLE_TIMEOUT_MS, BLOB_STREAM_MAX_CHUNK_BYTES,
    BLOB_STREAM_MAX_DEADLINE_AHEAD_MS, BLOB_STREAM_MAX_IDLE_TIMEOUT_MS,
    BLOB_STREAM_MAX_METADATA_BYTES, BLOB_STREAM_MAX_REASON_BYTES, BLOB_STREAM_MIN_IDLE_TIMEOUT_MS,
    BLOB_STREAM_PROTOCOL, BLOB_STREAM_SCHEMA_VERSION, CAPACITY_OFFER_MAX_FRAME_BYTES,
    CAPACITY_OFFER_MAX_PAYLOAD_BYTES, CAPACITY_OFFER_MAX_REASON_BYTES,
    CAPACITY_OFFER_MAX_REQUEST_BYTES, CAPACITY_OFFER_PROTOCOL, CAPACITY_OFFER_SCHEMA_VERSION,
    JOB_RELAY_STREAM_MAX_EVENT_BYTES, JOB_RELAY_STREAM_MAX_OPEN_BYTES,
    JOB_RELAY_STREAM_MAX_REASON_BYTES, JOB_RELAY_STREAM_MAX_RECEIPT_BYTES,
    JOB_RELAY_STREAM_PROTOCOL, JOB_RELAY_STREAM_SCHEMA_VERSION, PAIR_MAX_FRAME_BYTES,
    PAIR_PROTOCOL, PAIR_STREAM_TIMEOUT_SECS, SHARD_HYDRATE_MAX_PAYLOAD_BYTES,
    SHARD_HYDRATE_MAX_REASON_BYTES, SHARD_HYDRATE_MAX_REQUEST_BYTES, SHARD_HYDRATE_PROTOCOL,
    SHARD_HYDRATE_SCHEMA_VERSION, SHARD_RPC_DEDUP_PROTOCOL, SHARD_RPC_DEFAULT_IDLE_TIMEOUT_MS,
    SHARD_RPC_DEFAULT_SESSION_MS, SHARD_RPC_LEASED_PROTOCOL, SHARD_RPC_MAX_IDLE_TIMEOUT_MS,
    SHARD_RPC_MAX_REASON_BYTES, SHARD_RPC_MAX_SESSION_MS, SHARD_RPC_MIN_IDLE_TIMEOUT_MS,
    SHARD_RPC_MIN_SESSION_MS, SHARD_RPC_PROTOCOL, SHARD_RPC_SCHEMA_VERSION,
    SHARD_STAGE_DEFAULT_IDLE_TIMEOUT_MS, SHARD_STAGE_MAX_DEADLINE_AHEAD_MS,
    SHARD_STAGE_MAX_IDLE_TIMEOUT_MS, SHARD_STAGE_MAX_PAYLOAD_BYTES, SHARD_STAGE_MAX_PLAN_BYTES,
    SHARD_STAGE_MAX_REASON_BYTES, SHARD_STAGE_MAX_RECEIPT_BYTES, SHARD_STAGE_MIN_IDLE_TIMEOUT_MS,
    SHARD_STAGE_PROTOCOL, SHARD_STAGE_SCHEMA_VERSION,
};

// Re-export libp2p's `PeerId` so downstream Phase crates (lucidd, future
// workers) can speak in canonical peer identifiers without each one taking
// a direct `libp2p` dependency. This is the same pattern phase-identity
// uses for `SigningKey`/`VerifyingKey` from `ed25519-dalek`.
pub use libp2p::{Multiaddr, PeerId};

/// Re-export of `libp2p::identity` so downstream Phase crates (the LUCID
/// model registry, future workers) can derive `PeerId` from an Ed25519
/// public key — the same derivation libp2p itself uses internally — without
/// pulling `libp2p` in as a direct dependency. This keeps lucidd's
/// Cargo.toml free of a heavyweight transport stack it doesn't otherwise
/// need.
pub use libp2p::identity as libp2p_identity;
