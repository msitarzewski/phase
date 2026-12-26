// SPDX-License-Identifier: AGPL-3.0-or-later

//! LUCID M6 — Model registry.
//!
//! Tracks which models are loaded on **this** node, advertises them onto
//! the Phase DHT (so other peers can discover us as a serving node for
//! those models), and answers "who can serve model X?" queries by reading
//! the DHT back.
//!
//! ## Wire shape
//!
//! Each loaded model is announced as a Kademlia record:
//!
//! ```text
//! key   = b"phase/model/" || model_cid (32 bytes)   // 44 bytes total
//! value = postcard(SignedModelAdvertisement)
//! ```
//!
//! `SignedModelAdvertisement` carries the [`ModelCapabilities`], the
//! advertising peer's Ed25519 public key, and a signature over the
//! canonical form (`postcard(ad)` without the signature field). The schema
//! is tagged with [`ADVERTISEMENT_SCHEMA_VERSION`] so future shapes can
//! be added without breaking old advertisers.
//!
//! ## Trust model
//!
//! The DHT itself is untrusted — any peer can put any record under any
//! key. Trust comes from the Ed25519 signature: a reader resolves a
//! record, verifies the signature against the embedded pubkey, and
//! independently checks that the libp2p `PeerId` derives from that
//! pubkey. Records that fail signature or peer-id binding are discarded.
//!
//! ## Coarse advertisement
//!
//! `ModelCapabilities` describes the **model** — what's loaded, at what
//! quantization, the worker's self-reported parallelism budget. It does
//! **not** include latency, bandwidth, or live load: those live on
//! [`phase_net::PeerCapabilities`] and are gossiped (and bucketed) by
//! the phase-net layer, not duplicated here. See MISSION.md's
//! "gossip-not-telemetry" framing.
//!
//! ## TTL refresh
//!
//! Kademlia records expire — libp2p's default is 36h, but we publish
//! conservatively on a 5-minute cadence so a record never has more than
//! that much staleness for downstream lookups. On `withdraw` (or `Drop`)
//! the refresh task is cancelled. We do **not** publish an explicit
//! tombstone: the registry rebuilds itself on restart (in-memory only),
//! and other peers will let the record expire naturally. A future M-task
//! may add a signed-withdrawal record if "loaded model just vanished"
//! turns into a real UX problem.
//!
//! ## Persistence
//!
//! The set of loaded models is **in-memory**. What persists across
//! restarts is the node's Ed25519 identity (via `phase-identity`), so a
//! restarted node re-advertises under the same pubkey and accumulates
//! the same reputation / discovery linkage. The DHT layer takes care of
//! re-propagating advertisements when the peer comes back online. Alias
//! consumers may additionally opt into a private, atomically replaced replay
//! state file through [`ModelRegistry::new_with_alias_replay_state`].

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use ed25519_dalek::{Signature, Signer, Verifier, VerifyingKey};
use futures::stream::{self, StreamExt};
use phase_artifact_server::{ArtifactStore, BlobId};
use phase_identity::NodeIdentity;
use phase_net::PeerId;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::public_guard::{
    EphemeralPublicTransport, PublicDiscoverySnapshot, VerifiedPublicProvider,
};

// ---------------------------------------------------------------------------
// Types — model identifiers, capability advertisement, and signed envelope.
// ---------------------------------------------------------------------------

/// Wire schema version for [`SignedModelAdvertisement`].
///
/// Bumped when fields are added/removed in a non-additive way **or when the
/// encoding changes** — because the signing payload is encoded and then
/// Ed25519-signed, the encoding is part of the canonical signed bytes.
///
/// Readers must check this before trusting the rest of the payload.
///
/// ## v2 — postcard encoding (SEC-12, RUSTSEC-2025-0141)
///
/// v1 encoded both the `SigningPayload` (signed canonical bytes) and the
/// wire envelope with `bincode 1.x`, which is now unmaintained. v2 switches
/// to `postcard`. Because the signed bytes change, a v1 node and a v2 node
/// would mis-verify each other's advertisements. The network is tiny (v0.1),
/// so this is a deliberate clean break: a v2 reader rejects v1 records on the
/// schema-version check before even reaching signature verification.
pub const ADVERTISEMENT_SCHEMA_VERSION: u32 = 2;

/// DHT key prefix for model advertisements. Final key shape:
/// `b"phase/model/" || model_cid` — exactly 12 + 32 = 44 bytes.
pub const MODEL_KEY_PREFIX: &[u8] = b"phase/model/";

/// Versioned DHT namespace for signed human alias records. The normalized
/// alias is hashed before it becomes a key so attacker-controlled names
/// cannot create oversized or path-shaped Kademlia keys.
pub const ALIAS_KEY_PREFIX: &[u8] = b"phase/model-alias/v1/";

/// Versioned DHT namespace for peers that can serve verified model bytes.
/// This is deliberately distinct from [`MODEL_KEY_PREFIX`]: possessing a
/// blob does not imply that the peer has loaded it for inference.
pub const CONTENT_PROVIDER_KEY_PREFIX: &[u8] = b"phase/content-provider/v1/";

/// Wire version for [`SignedAliasRecord`].
pub const ALIAS_SCHEMA_VERSION: u32 = 1;

/// Wire version for [`SignedContentProviderRecord`].
pub const CONTENT_PROVIDER_SCHEMA_VERSION: u32 = 1;

/// Alias records are deliberately short lived. Publishers may refresh them,
/// but a single signature cannot claim an alias indefinitely.
pub const MAX_ALIAS_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Content-provider claims are short lived and may be republished while the
/// content remains installed. Expiry prevents a one-time claim from becoming
/// a permanent assertion of availability.
pub const MAX_CONTENT_PROVIDER_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Upper bound carried by alias metadata. This is a protocol allocation cap,
/// not a promise that an operator has this much disk available.
pub const MAX_MODEL_SIZE_BYTES: u64 = 1 << 40;

/// How long between TTL refresh publishes. Kademlia's default record
/// lifetime is 36h, but we re-advertise on a much shorter cadence so a
/// reader sees freshness ≤ this interval. 5 minutes matches the design
/// brief and gives quick recovery after a transient outage.
pub const TTL_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Default advertisement lifetime baked into [`ModelCapabilities::valid_until`].
/// Set to `refresh_interval * 3` so a missed refresh doesn't immediately
/// invalidate the record from a consumer's perspective.
pub const ADVERTISEMENT_TTL: Duration = Duration::from_secs(15 * 60);

/// Minimum spacing between connection-triggered re-announcements. A burst of
/// peers reconnecting at once (for example after a hub restart) produces one
/// refresh pass at once and at most one trailing pass when the interval
/// ends, not one per peer.
pub const PEER_CONNECT_REPUBLISH_INTERVAL: Duration = Duration::from_secs(30);

/// Opaque provider-discovery key. Catalog records themselves are isolated by
/// publisher identity, so publishers cannot overwrite a shared model list.
pub const CATALOG_SERVICE_KEY: &[u8] = b"phase/lucid/catalog/providers/v1";
pub const CATALOG_KEY_PREFIX: &[u8] = b"phase/lucid/catalog/publisher/v1/";
const PUBLIC_CATALOG_KEY_PREFIX: &[u8] = b"phase/lucid/public-catalog/publisher/v1/";
const MAX_PUBLIC_RENDEZVOUS_SERVERS: usize = 16;
const MAX_PUBLIC_PROVIDER_ADDRESSES: usize = 8;
const MAX_PUBLIC_PROVIDER_ADDRESS_BYTES: usize = 1024;
const CATALOG_SIGNING_DOMAIN: &[u8] = b"phase:lucid:model-catalog:v1\0";
const PUBLIC_CATALOG_SIGNING_DOMAIN: &[u8] = b"phase:lucid:public-model-catalog:v1\0";
const CATALOG_SCHEMA_VERSION: u32 = 1;
const MAX_CATALOG_MODELS: usize = 64;
const MAX_CATALOG_PUBLISHERS: usize = 16;
const MAX_CATALOG_BYTES: usize = 64 * 1024;
const MAX_CATALOG_TOTAL_BYTES: usize = 1024 * 1024;
const CATALOG_TTL: Duration = Duration::from_secs(5 * 60);
const CATALOG_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const CATALOG_QUERY_TIMEOUT: Duration = Duration::from_secs(8);

/// Maximum clock skew accepted from a signed model advertiser. A peer may be
/// slightly ahead, but it cannot pre-sign records arbitrarily far in advance.
pub const MAX_ADVERTISEMENT_FUTURE_SKEW: Duration = Duration::from_secs(5 * 60);

/// Defensive decode limits for one model-CID lookup. `DhtTransport` already
/// owns the returned buffers, so these limits bound validation CPU and any
/// allocations performed by postcard at this layer; transports must also
/// enforce their own network/input limits before constructing the `Vec`.
pub const MAX_ADVERTISEMENT_RECORDS_PER_QUERY: usize = 256;
pub const MAX_ADVERTISEMENT_DECODE_BYTES_PER_QUERY: usize = 1024 * 1024;
pub const MAX_ADVERTISEMENT_RECORD_BYTES: usize = 16 * 1024;

/// Defensive input and replay-state limits for signed alias resolution.
pub const MAX_ALIAS_RECORDS_PER_QUERY: usize = 256;
pub const MAX_ALIAS_DECODE_BYTES_PER_QUERY: usize = 256 * 1024;
pub const MAX_ALIAS_RECORD_BYTES: usize = 4 * 1024;
pub const MAX_TRACKED_ALIAS_RECORDS: usize = 16_384;

/// Bounded durable alias replay-state format. The file contains only the
/// highest accepted sequence and its exact payload fingerprint per
/// `(normalized alias, publisher key)` pair.
pub const ALIAS_REPLAY_STATE_SCHEMA_VERSION: u32 = 1;
pub const MAX_ALIAS_REPLAY_STATE_BYTES: u64 = 8 * 1024 * 1024;

/// Defensive input limits for one content-provider lookup.
pub const MAX_CONTENT_PROVIDER_RECORDS_PER_QUERY: usize = 256;
pub const MAX_CONTENT_PROVIDER_DECODE_BYTES_PER_QUERY: usize = 256 * 1024;
pub const MAX_CONTENT_PROVIDER_RECORD_BYTES: usize = 4 * 1024;
pub const MAX_TRACKED_CONTENT_PROVIDER_RECORDS: usize = 16_384;

/// Hard cap on each class of local content refresh task. Alias and provider
/// tasks have separate maps because installation and serving are independent
/// capabilities, but neither map may grow without bound.
pub const MAX_LOCAL_CONTENT_REFRESH_TASKS: usize = 1_024;

const MAX_CAPABILITY_LABEL_BYTES: usize = 32;

/// Content identifier for a model — the SHA-256 of the underlying weight
/// file (e.g. the GGUF blob). 32 bytes; same hash space the rest of Phase
/// uses for manifest hashes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelCid(pub [u8; 32]);

impl ModelCid {
    /// Hex-encode for log output and DHT-key debugging.
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// Parse the canonical lowercase-or-uppercase 64-hex SHA-256 form.
    /// Algorithm prefixes and truncated digests are rejected so a CID has
    /// exactly one binary representation on the wire.
    pub fn from_hex(value: &str) -> Result<Self> {
        if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("model CID must be exactly 64 hexadecimal characters");
        }
        let mut bytes = [0u8; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            let offset = index * 2;
            *byte = u8::from_str_radix(&value[offset..offset + 2], 16)
                .context("decode model CID hex")?;
        }
        Ok(Self(bytes))
    }

    /// Render the DHT key for this CID:
    /// `b"phase/model/" || cid_bytes` (44 bytes).
    pub fn dht_key(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(MODEL_KEY_PREFIX.len() + self.0.len());
        out.extend_from_slice(MODEL_KEY_PREFIX);
        out.extend_from_slice(&self.0);
        out
    }

    /// Development-only deterministic name hash for the explicit EchoWorker.
    ///
    /// This is not a content identifier and is never accepted by production
    /// alias resolution, pulls, llama.cpp, or MLX. It exists only so the
    /// explicitly selected GPU-less echo fixture can participate in relay
    /// integration tests without a model artifact.
    ///
    /// Uses SHA-256 with the domain-separation prefix
    /// `b"phase/model-id-v1:"` so it is stable across Rust versions and
    /// architectures (`DefaultHasher` is not).
    #[doc(hidden)]
    pub fn development_name_hash(model_id: &str) -> Self {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(b"phase/model-id-v1:");
        hasher.update(model_id.as_bytes());
        let out = hasher.finalize();
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&out);
        Self(bytes)
    }
}

/// Normalize and validate the human-facing model alias used by the signed
/// name index. v1 intentionally accepts only a conservative ASCII subset;
/// Unicode lookalikes, whitespace, path separators, and shell-shaped leading
/// flags are rejected instead of being normalized ambiguously.
pub fn normalize_model_alias(alias: &str) -> Result<String> {
    if alias.is_empty() || alias.len() > 128 {
        bail!("model alias length must be between 1 and 128 bytes");
    }
    if !alias.is_ascii() {
        bail!("model alias must contain ASCII characters only");
    }
    let normalized = alias.to_ascii_lowercase();
    let mut chars = normalized.chars();
    let Some(first) = chars.next() else {
        bail!("model alias is empty");
    };
    if !first.is_ascii_alphanumeric() {
        bail!("model alias must start with an ASCII letter or digit");
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':')) {
        bail!("model alias contains an unsupported character");
    }
    if normalized.contains("..") {
        bail!("model alias cannot contain '..'");
    }
    Ok(normalized)
}

/// DHT key for a normalized alias. The full signed record repeats the alias,
/// and readers verify that it hashes to the queried key.
pub fn alias_dht_key(alias: &str) -> Result<Vec<u8>> {
    use sha2::{Digest, Sha256};
    let normalized = normalize_model_alias(alias)?;
    let mut hasher = Sha256::new();
    hasher.update(b"phase:model-alias-key:v1\0");
    hasher.update(normalized.as_bytes());
    let digest = hasher.finalize();
    let mut key = Vec::with_capacity(ALIAS_KEY_PREFIX.len() + digest.len());
    key.extend_from_slice(ALIAS_KEY_PREFIX);
    key.extend_from_slice(&digest);
    Ok(key)
}

/// DHT key for providers of one exact immutable content CID.
pub fn content_provider_dht_key(model_cid: &ModelCid) -> Vec<u8> {
    let mut key = Vec::with_capacity(CONTENT_PROVIDER_KEY_PREFIX.len() + model_cid.0.len());
    key.extend_from_slice(CONTENT_PROVIDER_KEY_PREFIX);
    key.extend_from_slice(&model_cid.0);
    key
}

/// Publisher-signed human alias mapping. A mapping identifies immutable
/// content plus the minimum metadata needed to select a compatible backend.
/// It does not claim that the publisher is globally authoritative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AliasRecord {
    pub alias: String,
    pub model_cid: ModelCid,
    pub format: String,
    pub size_bytes: u64,
    pub sequence: u64,
    pub issued_at: u64,
    pub valid_until: u64,
}

impl AliasRecord {
    pub fn new(
        alias: &str,
        model_cid: ModelCid,
        format: impl Into<String>,
        size_bytes: u64,
        sequence: u64,
    ) -> Result<Self> {
        let issued_at = unix_ms_now();
        Ok(Self {
            alias: normalize_model_alias(alias)?,
            model_cid,
            format: format.into(),
            size_bytes,
            sequence,
            issued_at,
            valid_until: issued_at + MAX_ALIAS_TTL.as_millis() as u64,
        })
    }

    fn validate_at(&self, now_ms: u64) -> Result<()> {
        if normalize_model_alias(&self.alias)? != self.alias {
            bail!("alias record is not in canonical normalized form");
        }
        if self.format.is_empty()
            || self.format.len() > 32
            || !self
                .format
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            bail!("alias record has invalid format metadata");
        }
        if self.size_bytes == 0 || self.size_bytes > MAX_MODEL_SIZE_BYTES {
            bail!("alias record size is outside the supported range");
        }
        if self.sequence == 0 {
            bail!("alias record sequence must be non-zero");
        }
        if self.valid_until <= self.issued_at
            || self.valid_until - self.issued_at > MAX_ALIAS_TTL.as_millis() as u64
        {
            bail!("alias record validity window is invalid");
        }
        if self.issued_at > now_ms.saturating_add(Duration::from_secs(5 * 60).as_millis() as u64) {
            bail!("alias record was issued too far in the future");
        }
        if now_ms >= self.valid_until {
            bail!("alias record has expired");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedAliasRecord {
    pub schema_version: u32,
    pub record: AliasRecord,
    pub publisher_pubkey: [u8; 32],
    pub signature: Vec<u8>,
}

#[derive(Debug, Serialize)]
struct AliasSigningPayload<'a> {
    schema_version: u32,
    record: &'a AliasRecord,
    publisher_pubkey: [u8; 32],
}

impl SignedAliasRecord {
    fn canonical_signed_bytes(
        schema_version: u32,
        record: &AliasRecord,
        publisher_pubkey: [u8; 32],
    ) -> Result<Vec<u8>> {
        postcard::to_allocvec(&AliasSigningPayload {
            schema_version,
            record,
            publisher_pubkey,
        })
        .context("serialize alias signing payload")
    }

    pub fn sign(record: AliasRecord, identity: &NodeIdentity) -> Result<Self> {
        record.validate_at(unix_ms_now())?;
        let publisher_pubkey = identity.verifying_key().to_bytes();
        let bytes = Self::canonical_signed_bytes(ALIAS_SCHEMA_VERSION, &record, publisher_pubkey)?;
        Ok(Self {
            schema_version: ALIAS_SCHEMA_VERSION,
            record,
            publisher_pubkey,
            signature: identity.signing_key().sign(&bytes).to_bytes().to_vec(),
        })
    }

    pub fn verify_at(&self, now_ms: u64) -> Result<()> {
        if self.schema_version != ALIAS_SCHEMA_VERSION {
            bail!("unsupported alias schema version: {}", self.schema_version);
        }
        self.record.validate_at(now_ms)?;
        let sig_bytes: &[u8; 64] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("alias signature has wrong length"))?;
        let bytes =
            Self::canonical_signed_bytes(self.schema_version, &self.record, self.publisher_pubkey)?;
        let key = VerifyingKey::from_bytes(&self.publisher_pubkey)
            .context("decode alias publisher key")?;
        key.verify(&bytes, &Signature::from_bytes(sig_bytes))
            .map_err(|e| anyhow!("alias signature failed to verify: {e}"))
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let bytes = postcard::to_allocvec(self).context("serialize signed alias record")?;
        if bytes.len() > MAX_ALIAS_RECORD_BYTES {
            bail!(
                "signed alias record exceeds the {}-byte record limit",
                MAX_ALIAS_RECORD_BYTES
            );
        }
        Ok(bytes)
    }

    pub fn decode_at(bytes: &[u8], now_ms: u64) -> Result<Self> {
        if bytes.len() > MAX_ALIAS_RECORD_BYTES {
            bail!(
                "signed alias record exceeds the {}-byte record limit",
                MAX_ALIAS_RECORD_BYTES
            );
        }
        let (record, remaining): (Self, &[u8]) =
            postcard::take_from_bytes(bytes).context("decode signed alias record")?;
        if !remaining.is_empty() {
            bail!("signed alias record contains trailing bytes");
        }
        record.verify_at(now_ms)?;
        Ok(record)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAlias {
    pub record: AliasRecord,
    pub publisher: PeerId,
}

type AliasSequenceKey = (String, [u8; 32]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AcceptedAliasRecord {
    sequence: u64,
    fingerprint: [u8; 32],
}

type AcceptedAliasRecords = Arc<RwLock<HashMap<AliasSequenceKey, AcceptedAliasRecord>>>;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AliasReplayStateFile {
    schema_version: u32,
    entries: Vec<AliasReplayStateEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AliasReplayStateEntry {
    alias: String,
    publisher_pubkey: String,
    sequence: u64,
    fingerprint: String,
}

/// Signed assertion that a peer can serve the exact verified bytes identified
/// by `model_cid`. It is a content-plane capability only; it says nothing
/// about whether the peer can execute inference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentProviderRecord {
    pub model_cid: ModelCid,
    pub size_bytes: u64,
    pub format: String,
    pub provider_peer_id: String,
    pub sequence: u64,
    pub issued_at: u64,
    pub valid_until: u64,
}

impl ContentProviderRecord {
    pub fn new(
        model_cid: ModelCid,
        size_bytes: u64,
        format: impl Into<String>,
        provider: PeerId,
        sequence: u64,
    ) -> Result<Self> {
        let issued_at = unix_ms_now();
        let record = Self {
            model_cid,
            size_bytes,
            format: format.into(),
            provider_peer_id: provider.to_string(),
            sequence,
            issued_at,
            valid_until: issued_at + MAX_CONTENT_PROVIDER_TTL.as_millis() as u64,
        };
        record.validate_at(issued_at)?;
        Ok(record)
    }

    fn validate_at(&self, now_ms: u64) -> Result<PeerId> {
        if self.model_cid.0.iter().all(|byte| *byte == 0) {
            bail!("content-provider CID cannot be all zeroes");
        }
        if self.size_bytes == 0 || self.size_bytes > MAX_MODEL_SIZE_BYTES {
            bail!("content-provider size is outside the supported range");
        }
        validate_capability_token(&self.format, "content format")?;
        if self.sequence == 0 {
            bail!("content-provider sequence must be non-zero");
        }
        if self.issued_at == 0
            || self.valid_until <= self.issued_at
            || self.valid_until - self.issued_at > MAX_CONTENT_PROVIDER_TTL.as_millis() as u64
        {
            bail!("content-provider validity window is invalid");
        }
        if self.issued_at > now_ms.saturating_add(MAX_ADVERTISEMENT_FUTURE_SKEW.as_millis() as u64)
        {
            bail!("content-provider record was issued too far in the future");
        }
        if now_ms >= self.valid_until {
            bail!("content-provider record has expired");
        }
        let provider: PeerId = self
            .provider_peer_id
            .parse()
            .context("decode content-provider PeerId")?;
        if provider.to_string() != self.provider_peer_id {
            bail!("content-provider PeerId is not in canonical form");
        }
        Ok(provider)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedContentProviderRecord {
    pub schema_version: u32,
    pub record: ContentProviderRecord,
    pub provider_pubkey: [u8; 32],
    pub signature: Vec<u8>,
}

#[derive(Debug, Serialize)]
struct ContentProviderSigningPayload<'a> {
    schema_version: u32,
    record: &'a ContentProviderRecord,
    provider_pubkey: [u8; 32],
}

impl SignedContentProviderRecord {
    fn canonical_signed_bytes(
        schema_version: u32,
        record: &ContentProviderRecord,
        provider_pubkey: [u8; 32],
    ) -> Result<Vec<u8>> {
        postcard::to_allocvec(&ContentProviderSigningPayload {
            schema_version,
            record,
            provider_pubkey,
        })
        .context("serialize content-provider signing payload")
    }

    pub fn sign(record: ContentProviderRecord, identity: &NodeIdentity) -> Result<Self> {
        let claimed_provider = record.validate_at(unix_ms_now())?;
        let provider_pubkey = identity.verifying_key().to_bytes();
        let derived_provider = peer_id_from_ed25519_pubkey(&provider_pubkey)?;
        if claimed_provider != derived_provider {
            bail!("content-provider PeerId does not match signing key");
        }
        let bytes = Self::canonical_signed_bytes(
            CONTENT_PROVIDER_SCHEMA_VERSION,
            &record,
            provider_pubkey,
        )?;
        Ok(Self {
            schema_version: CONTENT_PROVIDER_SCHEMA_VERSION,
            record,
            provider_pubkey,
            signature: identity.signing_key().sign(&bytes).to_bytes().to_vec(),
        })
    }

    pub fn verify_at(&self, now_ms: u64) -> Result<PeerId> {
        if self.schema_version != CONTENT_PROVIDER_SCHEMA_VERSION {
            bail!(
                "unsupported content-provider schema version: {}",
                self.schema_version
            );
        }
        let claimed_provider = self.record.validate_at(now_ms)?;
        let signature_bytes: &[u8; 64] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("content-provider signature has wrong length"))?;
        let bytes =
            Self::canonical_signed_bytes(self.schema_version, &self.record, self.provider_pubkey)?;
        let key = VerifyingKey::from_bytes(&self.provider_pubkey)
            .context("decode content-provider public key")?;
        key.verify(&bytes, &Signature::from_bytes(signature_bytes))
            .map_err(|error| anyhow!("content-provider signature failed to verify: {error}"))?;
        let derived_provider = peer_id_from_ed25519_pubkey(&self.provider_pubkey)?;
        if claimed_provider != derived_provider {
            bail!("content-provider PeerId does not match signing key");
        }
        Ok(derived_provider)
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let bytes = postcard::to_allocvec(self).context("serialize content-provider record")?;
        if bytes.len() > MAX_CONTENT_PROVIDER_RECORD_BYTES {
            bail!(
                "signed content-provider record exceeds the {}-byte record limit",
                MAX_CONTENT_PROVIDER_RECORD_BYTES
            );
        }
        Ok(bytes)
    }

    pub fn decode_at(bytes: &[u8], now_ms: u64) -> Result<Self> {
        if bytes.len() > MAX_CONTENT_PROVIDER_RECORD_BYTES {
            bail!(
                "signed content-provider record exceeds the {}-byte record limit",
                MAX_CONTENT_PROVIDER_RECORD_BYTES
            );
        }
        let (record, remaining): (Self, &[u8]) =
            postcard::take_from_bytes(bytes).context("decode content-provider record")?;
        if !remaining.is_empty() {
            bail!("signed content-provider record contains trailing bytes");
        }
        record.verify_at(now_ms)?;
        Ok(record)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentProviderCandidate {
    pub provider: PeerId,
    pub record: ContentProviderRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledModel {
    pub model_id: String,
    pub model_cid: ModelCid,
    pub format: String,
    pub size_bytes: u64,
    pub installed_at: u64,
}

#[derive(Debug, Clone, Copy)]
struct AcceptedContentProviderRecord {
    sequence: u64,
    fingerprint: [u8; 32],
}

type ContentProviderSequenceKey = (ModelCid, [u8; 32]);
type AcceptedContentProviderRecords =
    Arc<RwLock<HashMap<ContentProviderSequenceKey, AcceptedContentProviderRecord>>>;

/// What a peer claims about a single loaded model.
///
/// Coarse, model-shaped only — see the module docstring on the
/// "gossip-not-telemetry" boundary against `PeerCapabilities`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapabilities {
    /// Human-readable model identifier, e.g. `"qwen3-next-80b-q4"`. Used
    /// by router code to translate Ollama's `model` field on a chat
    /// request into a [`ModelCid`] for DHT lookup.
    pub model_id: String,

    /// Content identifier for the actual weights blob (SHA-256 of GGUF).
    pub model_cid: ModelCid,

    /// Quantization/format label as the worker reports it, e.g. `"Q4_K_M"`,
    /// `"Q8_0"`, `"F16"`. The signed-advertisement gate accepts a bounded
    /// ASCII protocol token and otherwise preserves its conventional case.
    pub quantization: String,

    /// Maximum context window the loaded model supports, in tokens.
    pub context_length: u32,

    /// Worker's self-reported maximum concurrent inference requests.
    pub max_concurrent: u32,

    /// Backend that loaded the model, e.g. `"llama.cpp"`, `"llama.cpp-vision"`,
    /// `"llama.cpp-embedding"`, or `"mlx"`.
    pub backend: String,

    /// Unix millisecond timestamp the advertisement was produced.
    pub advertised_at: u64,

    /// Unix millisecond timestamp after which this advertisement should
    /// be treated as stale. Default is `advertised_at + ADVERTISEMENT_TTL`.
    pub valid_until: u64,
}

pub(crate) const LLAMA_CPP_EMBEDDING_BACKEND: &str = "llama.cpp-embedding";
pub(crate) const LLAMA_CPP_VISION_BACKEND: &str = "llama.cpp-vision";

impl ModelCapabilities {
    /// Older advertisements have no task metadata. Recognize conventional
    /// embedding and reranker names while honoring the signed mode on new nodes.
    pub(crate) fn supports_chat(&self) -> bool {
        self.backend != LLAMA_CPP_EMBEDDING_BACKEND
            && !self.model_id.split(['-', '_', '.', ':']).any(|part| {
                matches!(
                    part,
                    "embed"
                        | "embedding"
                        | "embeddings"
                        | "rerank"
                        | "reranker"
                        | "bge"
                        | "e5"
                        | "minilm"
                        | "mxbai"
                )
            })
    }

    /// True when the signed backend advertisement declares a vision-capable
    /// multimodal projector (`mmproj`) for image inputs alongside chat.
    pub(crate) fn supports_vision(&self) -> bool {
        self.supports_chat() && self.backend == LLAMA_CPP_VISION_BACKEND
    }

    /// Build an advertisement with `advertised_at = now` and
    /// `valid_until = now + ADVERTISEMENT_TTL`. Callers can override
    /// either field before passing to `advertise_loaded`.
    pub fn now(
        model_id: impl Into<String>,
        model_cid: ModelCid,
        quantization: impl Into<String>,
        context_length: u32,
        max_concurrent: u32,
        backend: impl Into<String>,
    ) -> Self {
        let now = unix_ms_now();
        Self {
            model_id: model_id.into(),
            model_cid,
            quantization: quantization.into(),
            context_length,
            max_concurrent,
            backend: backend.into(),
            advertised_at: now,
            valid_until: now + ADVERTISEMENT_TTL.as_millis() as u64,
        }
    }

    fn validate_at(&self, now_ms: u64) -> Result<()> {
        if self.model_cid.0.iter().all(|byte| *byte == 0) {
            bail!("model advertisement CID cannot be all zeroes");
        }

        let normalized_model_id = normalize_model_alias(&self.model_id)
            .context("validate model advertisement model_id")?;
        if normalized_model_id != self.model_id {
            bail!("model advertisement model_id is not in canonical normalized form");
        }

        validate_capability_token(&self.quantization, "quantization/format")?;
        validate_capability_token(&self.backend, "backend")?;
        if self.backend.to_ascii_lowercase() != self.backend {
            bail!("model advertisement backend is not in canonical lowercase form");
        }

        if self.context_length == 0 {
            bail!("model advertisement context length must be non-zero");
        }
        if self.max_concurrent == 0 {
            bail!("model advertisement concurrency capacity must be non-zero");
        }

        if self.advertised_at == 0 || self.valid_until <= self.advertised_at {
            bail!("model advertisement validity window is invalid");
        }
        let ttl_ms = self.valid_until - self.advertised_at;
        if ttl_ms > ADVERTISEMENT_TTL.as_millis() as u64 {
            bail!("model advertisement TTL exceeds the protocol maximum");
        }
        if self.advertised_at
            > now_ms.saturating_add(MAX_ADVERTISEMENT_FUTURE_SKEW.as_millis() as u64)
        {
            bail!("model advertisement was issued too far in the future");
        }
        if now_ms >= self.valid_until {
            bail!("model advertisement has expired");
        }
        Ok(())
    }
}

fn validate_capability_token(value: &str, field: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > MAX_CAPABILITY_LABEL_BYTES
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        bail!("model advertisement has invalid {field} metadata");
    }
    Ok(())
}

/// Signed envelope around [`ModelCapabilities`]. This is what actually
/// goes onto the wire as the DHT record value.
///
/// Layout (postcard):
/// ```text
/// schema_version: u32
/// caps:           ModelCapabilities
/// pubkey:         [u8; 32]    // Ed25519 verifying key
/// signature:      [u8; 64]    // signature over the canonical form
/// ```
///
/// The "canonical form" signed is postcard-encoded `SigningPayload`
/// (everything except `signature`). This means tampering with **any**
/// field — including `pubkey` — invalidates the signature.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedModelAdvertisement {
    /// See [`ADVERTISEMENT_SCHEMA_VERSION`].
    pub schema_version: u32,

    /// The advertisement payload.
    pub caps: ModelCapabilities,

    /// Advertiser's Ed25519 public key. The reader independently checks
    /// that the libp2p `PeerId` it learned this record from derives from
    /// this same key — otherwise an attacker could replay an old, valid
    /// advertisement under a different peer-id and look like a serving
    /// node when they aren't.
    pub pubkey: [u8; 32],

    /// Detached Ed25519 signature over `postcard(SigningPayload { .. })`.
    /// Stored as `Vec<u8>` rather than `[u8; 64]` only because serde's
    /// stable surface ships `Deserialize` impls for arrays up to length
    /// 32; a 64-byte array would otherwise need `serde_big_array`. The
    /// length is checked at verify time — anything other than 64 bytes
    /// is rejected.
    pub signature: Vec<u8>,
}

/// Internal helper: the exact byte sequence covered by the signature.
/// Kept private so the only way to compute it is through
/// `SignedModelAdvertisement::canonical_signed_bytes()`.
#[derive(Debug, Serialize)]
struct SigningPayload<'a> {
    schema_version: u32,
    caps: &'a ModelCapabilities,
    pubkey: [u8; 32],
}

impl SignedModelAdvertisement {
    /// Produce the canonical bytes covered by `signature`. Must be
    /// identical on signer and verifier — that's why it's a single
    /// helper rather than open-coded at each site.
    fn canonical_signed_bytes(
        schema_version: u32,
        caps: &ModelCapabilities,
        pubkey: [u8; 32],
    ) -> Result<Vec<u8>> {
        postcard::to_allocvec(&SigningPayload {
            schema_version,
            caps,
            pubkey,
        })
        .context("serialize SigningPayload for advertisement")
    }

    /// Sign a fresh advertisement with the given identity.
    pub fn sign(caps: ModelCapabilities, identity: &NodeIdentity) -> Result<Self> {
        caps.validate_at(unix_ms_now())?;
        let pubkey = identity.verifying_key().to_bytes();
        let bytes = Self::canonical_signed_bytes(ADVERTISEMENT_SCHEMA_VERSION, &caps, pubkey)?;
        let signature = identity.signing_key().sign(&bytes).to_bytes().to_vec();
        Ok(Self {
            schema_version: ADVERTISEMENT_SCHEMA_VERSION,
            caps,
            pubkey,
            signature,
        })
    }

    /// Verify the signature over `caps` + `pubkey` + `schema_version`, then
    /// enforce the capability and timestamp invariants at the current time.
    /// Does **not** check that `pubkey` matches a libp2p `PeerId` — callers
    /// that consume records from the DHT must do that independently (we don't
    /// always have the `PeerId` at the point of verification, e.g. inside a
    /// unit test).
    pub fn verify(&self) -> Result<()> {
        self.verify_at(unix_ms_now())
    }

    /// Verify the exact wire schema, signature, and advertisement semantics at
    /// a caller-supplied time. The explicit time makes boundary tests
    /// deterministic and ensures all records in one DHT lookup share a clock
    /// snapshot.
    pub fn verify_at(&self, now_ms: u64) -> Result<()> {
        if self.schema_version != ADVERTISEMENT_SCHEMA_VERSION {
            bail!(
                "unsupported advertisement schema version: {}",
                self.schema_version
            );
        }
        // Ed25519 signatures are exactly 64 bytes. Anything else is a
        // protocol violation — fail before we hand garbage to the
        // signature library.
        let sig_bytes: &[u8; 64] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("advertisement signature has wrong length"))?;
        let bytes = Self::canonical_signed_bytes(self.schema_version, &self.caps, self.pubkey)?;
        let vk = VerifyingKey::from_bytes(&self.pubkey).context("decode advertisement pubkey")?;
        let sig = Signature::from_bytes(sig_bytes);
        vk.verify(&bytes, &sig)
            .map_err(|e| anyhow!("advertisement signature failed to verify: {e}"))?;
        self.caps.validate_at(now_ms)?;
        Ok(())
    }

    /// Postcard-encode the full signed envelope for DHT publication.
    pub fn encode(&self) -> Result<Vec<u8>> {
        postcard::to_allocvec(self).context("serialize SignedModelAdvertisement")
    }

    /// Decode + verify in one step. Returns the inner advertisement only
    /// after the signature and current semantic checks succeed.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        Self::decode_at(bytes, unix_ms_now())
    }

    /// Decode and verify at a caller-supplied time. The input must contain
    /// exactly one schema-v2 envelope: postcard trailing bytes are rejected.
    pub fn decode_at(bytes: &[u8], now_ms: u64) -> Result<Self> {
        if bytes.len() > MAX_ADVERTISEMENT_RECORD_BYTES {
            bail!(
                "signed advertisement exceeds the {}-byte record limit",
                MAX_ADVERTISEMENT_RECORD_BYTES
            );
        }
        let (ad, remaining): (SignedModelAdvertisement, &[u8]) =
            postcard::take_from_bytes(bytes).context("decode SignedModelAdvertisement")?;
        if !remaining.is_empty() {
            bail!("signed advertisement contains trailing bytes");
        }
        ad.verify_at(now_ms)?;
        Ok(ad)
    }
}

// ---------------------------------------------------------------------------
// DhtTransport — small abstraction over what the registry needs from the DHT.
// ---------------------------------------------------------------------------

/// Minimal DHT surface the registry consumes.
///
/// The trait keeps signed-record validation independent from libp2p event-loop
/// ownership and gives tests a deterministic in-memory transport. Production
/// wiring is [`crate::PhaseNetDhtTransport`], which delegates publication and
/// multi-record lookup to the active [`phase_net::Discovery`] swarm.
#[allow(
    clippy::double_must_use,
    reason = "async_trait generates must_use on methods returning an already-must-use boxed Future"
)]
#[async_trait]
pub trait DhtTransport: Send + Sync {
    /// Publish (or refresh) a record under `key`. Idempotent — calling
    /// twice with the same key/value updates the existing record.
    async fn put_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<()>;

    /// Look up records under `key`. Returns the raw byte payloads that
    /// other peers have published — the registry decodes and verifies
    /// each one before returning it to a caller.
    async fn get_record(&self, key: Vec<u8>) -> Result<Vec<Vec<u8>>>;

    /// Optional opaque provider discovery. Older test transports may opt out;
    /// production Phase transport implements the actual bounded operations.
    async fn start_providing_key(&self, _key: Vec<u8>) -> Result<()> {
        Err(ProviderDiscoveryUnsupported.into())
    }

    async fn get_provider_peers(&self, _key: Vec<u8>) -> Result<Vec<PeerId>> {
        Err(ProviderDiscoveryUnsupported.into())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("this transport does not support provider discovery")]
pub struct ProviderDiscoveryUnsupported;

/// A model discovered through signed, publisher-bound catalog records. Its
/// exact content identity is authoritative; human aliases are display names.
#[derive(Debug, Clone)]
pub struct NetworkModel {
    pub caps: ModelCapabilities,
    pub size_bytes: Option<u64>,
    pub format: Option<String>,
    pub providers: Vec<PeerId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CatalogModel {
    caps: ModelCapabilities,
    size_bytes: Option<u64>,
    format: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SignedCatalog {
    schema_version: u32,
    issued_at: u64,
    valid_until: u64,
    pubkey: [u8; 32],
    models: Vec<CatalogModel>,
    signature: Vec<u8>,
}

impl SignedCatalog {
    fn signing_bytes(&self, domain: &[u8]) -> Result<Vec<u8>> {
        let mut bytes = domain.to_vec();
        bytes.extend(postcard::to_allocvec(&(
            self.schema_version,
            self.issued_at,
            self.valid_until,
            self.pubkey,
            &self.models,
        ))?);
        Ok(bytes)
    }

    fn sign(models: Vec<CatalogModel>, identity: &NodeIdentity) -> Result<Self> {
        Self::sign_for_domain(models, identity, CATALOG_SIGNING_DOMAIN)
    }

    fn sign_for_domain(
        models: Vec<CatalogModel>,
        identity: &NodeIdentity,
        domain: &[u8],
    ) -> Result<Self> {
        let now = unix_ms_now();
        let mut catalog = Self {
            schema_version: CATALOG_SCHEMA_VERSION,
            issued_at: now,
            valid_until: now + CATALOG_TTL.as_millis() as u64,
            pubkey: identity.verifying_key().to_bytes(),
            models,
            signature: Vec::new(),
        };
        catalog.signature = identity
            .signing_key()
            .sign(&catalog.signing_bytes(domain)?)
            .to_bytes()
            .to_vec();
        catalog.validate(peer_id_from_ed25519_pubkey(&catalog.pubkey)?, now, domain)?;
        Ok(catalog)
    }

    fn validate(&self, publisher: PeerId, now: u64, domain: &[u8]) -> Result<()> {
        if self.schema_version != CATALOG_SCHEMA_VERSION
            || self.models.len() > MAX_CATALOG_MODELS
            || self.issued_at == 0
            || self.valid_until <= self.issued_at
            || self.valid_until - self.issued_at > CATALOG_TTL.as_millis() as u64
            || self.issued_at > now.saturating_add(MAX_ADVERTISEMENT_FUTURE_SKEW.as_millis() as u64)
            || now >= self.valid_until
        {
            bail!("invalid or expired model catalog");
        }
        if peer_id_from_ed25519_pubkey(&self.pubkey)? != publisher {
            bail!("catalog publisher does not match discovered peer");
        }
        let signature: &[u8; 64] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("catalog signature has wrong length"))?;
        VerifyingKey::from_bytes(&self.pubkey)?
            .verify_strict(
                &self.signing_bytes(domain)?,
                &Signature::from_bytes(signature),
            )
            .context("verify model catalog signature")?;
        let mut identities = std::collections::HashSet::new();
        for model in &self.models {
            model.caps.validate_at(now)?;
            if domain == PUBLIC_CATALOG_SIGNING_DOMAIN
                && (!public_text_capabilities(&model.caps)
                    || model.size_bytes.is_some()
                    || model.format.is_some())
            {
                bail!(
                    "public catalog must contain text-only compute offers without content metadata"
                );
            }
            if !identities.insert(model.caps.model_cid) {
                bail!("catalog repeats an exact model identity");
            }
            if let Some(size) = model.size_bytes {
                if size == 0 || size > MAX_MODEL_SIZE_BYTES {
                    bail!("invalid catalog model size");
                }
            }
            if let Some(format) = &model.format {
                validate_capability_token(format, "catalog format")?;
            }
            if model.size_bytes.is_some() != model.format.is_some() {
                bail!("catalog content metadata must be complete or absent");
            }
        }
        Ok(())
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let bytes = postcard::to_allocvec(self)?;
        if bytes.len() > MAX_CATALOG_BYTES {
            bail!("model catalog exceeds wire size limit");
        }
        Ok(bytes)
    }

    fn decode(bytes: &[u8], publisher: PeerId, now: u64) -> Result<Self> {
        Self::decode_for_domain(bytes, publisher, now, CATALOG_SIGNING_DOMAIN)
    }

    fn decode_for_domain(bytes: &[u8], publisher: PeerId, now: u64, domain: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_CATALOG_BYTES {
            bail!("model catalog exceeds wire size limit");
        }
        // Reject an attacker-declared model count before deserializing its
        // vector; byte limits alone do not constrain sequence size hints.
        let (_, remaining) = postcard::take_from_bytes::<(u32, u64, u64, [u8; 32])>(bytes)?;
        let (count, _) = postcard::take_from_bytes::<u64>(remaining)?;
        if count > MAX_CATALOG_MODELS as u64 {
            bail!("model catalog exceeds model count limit");
        }
        let (catalog, trailing): (Self, _) = postcard::take_from_bytes(bytes)?;
        if !trailing.is_empty() {
            bail!("model catalog contains trailing bytes");
        }
        catalog.validate(publisher, now, domain)?;
        Ok(catalog)
    }
}

pub fn catalog_publisher_key(publisher: &PeerId) -> Vec<u8> {
    let mut key = CATALOG_KEY_PREFIX.to_vec();
    key.extend(publisher.to_bytes());
    key
}

#[derive(Clone)]
struct CachedCatalogModel {
    publisher: PeerId,
    expires_at: u64,
    model: CatalogModel,
}

#[derive(Default)]
struct NetworkCatalogCache {
    refreshed: Option<tokio::time::Instant>,
    known_publishers: Vec<PeerId>,
    models: Vec<CachedCatalogModel>,
}

/// Upper bound on how long a single `publish_model_catalog` call waits inline
/// for Kademlia `ADD_PROVIDER` before continuing to write the signed catalog
/// record while the provider announcement completes in the background.
const CATALOG_PROVIDER_ANNOUNCE_WAIT: Duration = Duration::from_millis(800);

async fn publish_model_catalog(
    transport: &Arc<dyn DhtTransport>,
    identity: &NodeIdentity,
    loaded: &RwLock<HashMap<ModelCid, ModelCapabilities>>,
    installed: &RwLock<HashMap<String, InstalledModel>>,
    advertised: &Mutex<HashMap<ModelCid, tokio::task::JoinHandle<()>>>,
    publication: &Mutex<()>,
    provider_announced: &Mutex<Option<tokio::time::Instant>>,
) -> Result<()> {
    let _publication = publication.lock().await;
    // Opt-out is explicit for legacy/test transports and happens before any
    // catalog record is written. Production transport always implements this.
    // On WAN Kademlia fleets with NATted peers, `start_providing_key` can hit
    // its 10s query deadline while waiting for unreachable k-bucket peers even
    // though reachable relays already accepted ADD_PROVIDER. Throttle provider
    // announcements to once per refresh interval and cap the inline wait so
    // registering multiple local models never stalls startup for minutes.
    let should_announce = {
        let last = provider_announced.lock().await;
        last.is_none_or(|ts| ts.elapsed() >= CATALOG_REFRESH_INTERVAL)
    };
    if should_announce {
        let transport_bg = transport.clone();
        let announce_handle = tokio::spawn(async move {
            transport_bg
                .start_providing_key(CATALOG_SERVICE_KEY.to_vec())
                .await
        });
        match tokio::time::timeout(CATALOG_PROVIDER_ANNOUNCE_WAIT, announce_handle).await {
            Ok(Ok(Ok(()))) => {
                *provider_announced.lock().await = Some(tokio::time::Instant::now());
            }
            Ok(Ok(Err(error))) if error.is::<ProviderDiscoveryUnsupported>() => {
                return Err(error);
            }
            Ok(Ok(Err(error))) => {
                *provider_announced.lock().await = Some(tokio::time::Instant::now());
                warn!(
                    %error,
                    "catalog start_providing_key did not complete cleanly; continuing to publish signed catalog record"
                );
            }
            Ok(Err(join_error)) => {
                *provider_announced.lock().await = Some(tokio::time::Instant::now());
                warn!(
                    error = %join_error,
                    "catalog start_providing_key task aborted; continuing to publish signed catalog record"
                );
            }
            Err(_) => {
                *provider_announced.lock().await = Some(tokio::time::Instant::now());
                debug!(
                    "catalog start_providing_key continuing in background; publishing signed catalog record"
                );
            }
        }
    }
    let loaded = loaded.read().await;
    let installed = installed.read().await;
    let now = unix_ms_now();
    let mut capabilities = {
        let advertised = advertised.lock().await;
        loaded
            .iter()
            .filter(|(cid, _)| advertised.contains_key(cid))
            .map(|(_, caps)| caps.clone())
            .collect::<Vec<_>>()
    };
    capabilities.sort_by_key(|caps| caps.model_cid.0);
    let models = capabilities
        .into_iter()
        .take(MAX_CATALOG_MODELS)
        .map(|mut caps| {
            caps.advertised_at = now;
            caps.valid_until = now + ADVERTISEMENT_TTL.as_millis() as u64;
            let metadata = installed
                .values()
                .find(|model| model.model_cid == caps.model_cid);
            CatalogModel {
                caps,
                size_bytes: metadata.map(|model| model.size_bytes),
                format: metadata.map(|model| model.format.clone()),
            }
        })
        .collect();
    drop(installed);
    drop(loaded);
    let snapshot = SignedCatalog::sign(models, identity)?;
    let publisher = peer_id_from_ed25519_pubkey(&snapshot.pubkey)?;
    transport
        .put_record(catalog_publisher_key(&publisher), snapshot.encode()?)
        .await
}

fn public_catalog_publisher_key(publisher: &PeerId) -> Vec<u8> {
    let mut key = PUBLIC_CATALOG_KEY_PREFIX.to_vec();
    key.extend(publisher.to_bytes());
    key
}

pub(crate) fn public_text_capabilities(caps: &ModelCapabilities) -> bool {
    // Only real whole-model text backends, not embedding-only or image engines.
    // A multimodal model can execute a text-only turn.
    caps.supports_chat()
        && matches!(
            caps.backend.as_str(),
            "llama.cpp" | "llama.cpp-vision" | "mlx"
        )
}

/// Randomize a bounded candidate window after deduplication. Random keys
/// come from libp2p's random PeerId generator, not the advertised PeerIds.
fn randomize_peer_window(peers: &mut Vec<PeerId>, limit: usize) {
    peers.sort_unstable();
    peers.dedup();
    peers.sort_by_cached_key(|_| PeerId::random());
    peers.truncate(limit);
}

fn merge_catalog_models(records: &[CachedCatalogModel], now: u64) -> Vec<NetworkModel> {
    let mut models: HashMap<ModelCid, NetworkModel> = HashMap::new();
    for entry in records {
        if entry.expires_at <= now || entry.model.caps.validate_at(now).is_err() {
            continue;
        }
        let value = models
            .entry(entry.model.caps.model_cid)
            .or_insert_with(|| NetworkModel {
                caps: entry.model.caps.clone(),
                size_bytes: entry.model.size_bytes,
                format: entry.model.format.clone(),
                providers: Vec::new(),
            });
        if value.size_bytes != entry.model.size_bytes || value.format != entry.model.format {
            // Conflicting self-reported metadata is unknown; never invent a
            // size or silently choose one publisher's content claim.
            value.size_bytes = None;
            value.format = None;
        }
        if !value.providers.contains(&entry.publisher) {
            value.providers.push(entry.publisher);
        }
    }
    let mut models = models.into_values().collect::<Vec<_>>();
    for model in &mut models {
        model.providers.sort_unstable();
    }
    models.sort_by(|left, right| {
        left.caps
            .model_id
            .cmp(&right.caps.model_id)
            .then_with(|| left.caps.model_cid.0.cmp(&right.caps.model_cid.0))
    });
    models
}

// ---------------------------------------------------------------------------
// ModelRegistry — public API.
// ---------------------------------------------------------------------------

/// Tracks locally loaded models, advertises them onto the DHT on a
/// refresh cadence, and answers peer-discovery queries.
///
/// Cheap to clone (everything inside is behind `Arc`), so a router can
/// Aggregate snapshot of unexpired, signed public-pool catalog entries.
#[derive(Debug, Clone, Default)]
pub struct PublicPoolCatalogStats {
    /// Per unique active publisher: conservatively estimated active model
    /// memory footprint (bytes, capped at 128 GiB per peer) and the set of
    /// advertised unexpired ModelCids.
    pub providers: HashMap<PeerId, (u64, HashSet<ModelCid>)>,
}

/// Conservatively estimate a public model's active GPU memory footprint from
/// its verified CID (exact match for curated starter models) or parameter scale
/// token in `model_id` (e.g. `7b`, `14b`, `27b`, `70b`). Never trusts any
/// self-reported VRAM claim.
fn estimate_public_model_gpu_bytes(caps: &ModelCapabilities) -> Option<u64> {
    if let Some(exact) =
        crate::starter_models::curated_model_size_bytes_by_cid(&caps.model_cid.to_hex())
    {
        return Some(exact);
    }
    const GIB: u64 = 1_u64 << 30;
    let lower = caps.model_id.to_ascii_lowercase();
    let mut best_params_b: Option<u64> = None;
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '.') {
        let Some(num_part) = token.strip_suffix('b') else {
            continue;
        };
        if num_part.is_empty() {
            continue;
        }
        let parsed = num_part
            .split('.')
            .next()
            .and_then(|whole| whole.parse::<u64>().ok())
            .filter(|&b| (1..=200).contains(&b));
        if let Some(b) = parsed {
            best_params_b = Some(best_params_b.map_or(b, |prev| prev.max(b)));
        }
    }
    best_params_b.map(|b| {
        // Conservative Q4-equivalent footprint (~0.65 GiB per billion params,
        // minimum 2 GiB, capped at 128 GiB).
        let gib = ((b.saturating_mul(65)) / 100).clamp(2, 128);
        gib.saturating_mul(GIB)
    })
}

/// stash one in its `axum::Extension` and have it be the single source
/// of truth for both `/api/tags` (local) and per-request peer lookups
/// (remote).
pub struct ModelRegistry {
    /// Persistent node identity. Used to sign every advertisement and
    /// to derive the pubkey embedded in the record.
    identity: NodeIdentity,

    /// DHT transport. Behind a trait so tests can substitute an
    /// in-memory recorder and so M5 has a clean wiring point.
    transport: Arc<dyn DhtTransport>,

    /// Locally loaded models. `model_cid` → capabilities. Wrapped in an
    /// `RwLock` because typical access is "read often (find by id),
    /// write rarely (load/unload)".
    loaded: Arc<RwLock<HashMap<ModelCid, ModelCapabilities>>>,

    /// Verified local content indexed by normalized model alias. Installed
    /// bytes are visible to the content plane but are never treated as proof
    /// that an inference worker has loaded the model.
    installed: Arc<RwLock<HashMap<String, InstalledModel>>>,

    /// Serializes alias conflict checks with installed-catalog insertion so
    /// concurrent pulls cannot both pass the check and race to rebind a name.
    install_registration: Arc<Mutex<()>>,

    /// Active TTL refresh task per advertised model. Cancelled on
    /// `withdraw` and on `Drop`.
    refresh_tasks: Arc<Mutex<HashMap<ModelCid, JoinHandle<()>>>>,

    /// One refresh task per locally cataloged alias. Installation starts this
    /// task; removing the catalog entry stops it.
    alias_refresh_tasks: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,

    /// Content serving is opt-in, so this map is populated only by
    /// [`Self::publish_installed_content_provider`].
    provider_refresh_tasks: Arc<Mutex<HashMap<ModelCid, JoinHandle<()>>>>,

    /// Last locally issued sequence per alias/provider record. These counters
    /// survive task replacement and withdrawal during the process lifetime so
    /// re-enabling a capability cannot publish a rollback.
    local_alias_sequences: Arc<Mutex<HashMap<String, u64>>>,
    local_provider_sequences: Arc<Mutex<HashMap<ModelCid, u64>>>,

    /// Refresh interval. Overridable for tests so we don't have to wait
    /// 5 real minutes to exercise the refresh path.
    refresh_interval: Duration,

    /// Spacing between connection-triggered re-announcements.
    peer_connect_republish_interval: Duration,

    /// When this node last ran a connection-triggered re-announcement.
    last_peer_connect_republish: Arc<Mutex<Option<tokio::time::Instant>>>,

    /// Highest accepted sequence and exact payload fingerprint for each
    /// `(alias, publisher)` pair. The fingerprint makes same-sequence
    /// equivocation visible across independent DHT queries.
    accepted_alias_records: AcceptedAliasRecords,

    /// Optional durable checkpoint for alias replay state. A configured path
    /// is fully validated during construction and atomically replaced before a
    /// newly accepted resolution can be returned.
    alias_replay_state_path: Option<Arc<PathBuf>>,
    gguf_hash_cache: Option<Arc<GgufHashCache>>,

    /// Serializes alias replay comparison, durable checkpoint replacement, and
    /// the corresponding in-memory commit.
    alias_replay_update: Arc<Mutex<()>>,

    /// Highest accepted provider sequence and payload fingerprint for each
    /// `(content CID, publisher key)`. Keeping the fingerprint detects a peer
    /// reusing one sequence for two different signed claims across lookups.
    accepted_content_provider_records: AcceptedContentProviderRecords,
    catalog_refresh_task: Mutex<Option<JoinHandle<()>>>,
    catalog_publication: Arc<Mutex<()>>,
    catalog_provider_announced: Arc<Mutex<Option<tokio::time::Instant>>>,
    catalog_query: Arc<Mutex<()>>,
    network_catalog: Arc<RwLock<NetworkCatalogCache>>,
    /// Single-flight guard for catalog discovery sweeps. A background sweep
    /// holds this lock for its whole duration, so request-driven waits can
    /// await completion without ever cancelling the sweep itself.
    catalog_sweep: Arc<Mutex<()>>,
    /// Optional dynamic source of explicitly trusted/enrolled catalog publisher
    /// PeerIds (e.g. `ConsumerControl::authorized_issuers`). Merged ahead of
    /// Kademlia provider-set lookups so joined circle providers remain
    /// discoverable even when `CATALOG_SERVICE_KEY` provider lookups miss.
    known_publishers: Arc<std::sync::RwLock<Option<KnownPublishersProvider>>>,
    /// Live worker-owned placement view, shared by public advertisement and ingress.
    public_text_placement: std::sync::RwLock<Option<PublicTextPlacementProvider>>,
    /// Rendezvous-sourced public offers, isolated from trusted-circle DHT
    /// advertisements. Every row is signed in a separate public domain.
    public_pool_catalog: std::sync::RwLock<HashMap<PeerId, Vec<CachedCatalogModel>>>,
    // Signature-verified namespace members, including providers whose
    // text catalog is empty but which may offer non-text bridged work via
    // the authenticated capability catalog relay. Never used for text routing.
    public_capability_publishers: std::sync::RwLock<HashMap<PeerId, HashMap<PeerId, u64>>>,
    public_capability_presence: std::sync::RwLock<Option<Arc<dyn Fn() -> bool + Send + Sync>>>,
    /// Asks the reachability loop to republish the public catalog before its
    /// periodic refresh (a pinned cluster model just became warm). A request
    /// made while nobody waits is kept, so none is lost.
    public_catalog_refresh: tokio::sync::Notify,
    /// Short-TTL, bounded cache of cryptographically verified, conflict-free
    /// alias→CID resolutions to avoid repeating WAN DHT lookups on every
    /// `/api/chat` request.
    alias_cid_cache: RwLock<HashMap<String, (ModelCid, tokio::time::Instant)>>,
    /// Short-TTL, bounded cache of cryptographically verified peer lists per
    /// model CID from legacy single-key DHT queries, preventing repeated 10s
    /// Kademlia sweeps on back-to-back `/api/chat` requests.
    model_peers_cache: RwLock<HashMap<ModelCid, CachedModelPeers>>,
    /// Controls whether locally loaded/installed models are published to the
    /// Kademlia DHT (signed advertisements, signed aliases, and model catalog).
    /// Local-only Auto mode and Consume-only mode disable publication until the
    /// operator explicitly opts into sharing compute (`providing_enabled = true`).
    dht_publish_enabled: Arc<std::sync::atomic::AtomicBool>,
    /// Hard process-lifetime lock preventing live toggles from re-enabling DHT
    /// publication on a ConsumeOnly / Tor Join-Only daemon.
    dht_publish_locked_off: Arc<std::sync::atomic::AtomicBool>,

    /// All the memory this computer has for one model, in bytes. A model file
    /// larger than this is not offered to the network. `0` (the default)
    /// means "not known" or "not enforced": every model is treated as before.
    /// See [`Self::set_local_fit_limit`].
    local_fit_limit_bytes: Arc<std::sync::atomic::AtomicU64>,
    /// Optional allowlist of normalized model aliases permitted to be published
    /// to the Kademlia DHT when `dht_publish_enabled` is true. `None` permits
    /// all loaded/installed models (headless CLI `--worker` mode); `Some(set)`
    /// restricts publication strictly to operator-approved models so private
    /// local models are never published on startup or later imports.
    dht_allowed_models: Arc<std::sync::RwLock<Option<HashSet<String>>>>,
    /// Serializes DHT publication toggles against concurrent model imports so
    /// disabling sharing cannot race an in-flight advertisement task insert.
    dht_publish_gate: Arc<Mutex<()>>,
}

type CachedModelPeers = (Vec<(PeerId, ModelCapabilities)>, tokio::time::Instant);
type KnownPublishersProvider = Arc<dyn Fn() -> Vec<PeerId> + Send + Sync>;

/// Readiness of coordinator-owned whole-model text execution. This never
/// exposes helper identities or placement metadata on the public wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicTextPlacement {
    Local,
    TrustedCluster,
    Unavailable,
}

type PublicTextPlacementProvider = Arc<dyn Fn(&str) -> PublicTextPlacement + Send + Sync>;

/// Bridges phase-net identify events to the registry's immediate
/// re-announcement. Only an authorized peer (enrolled or operator-approved)
/// triggers a pass. The worker behind [`Self::callback`] spaces the passes;
/// the direct [`Self::on_peer_connected`] path uses the registry's own
/// limit in [`ModelRegistry::republish_advertisements`].
///
/// Holds a [`std::sync::Weak`] reference to the registry so a callback
/// installed on [`phase_net::discovery::Discovery`] cannot form a strong
/// reference cycle that prevents [`ModelRegistry::drop`] from running.
pub struct PeerRepublisher {
    registry: std::sync::Weak<ModelRegistry>,
    is_authorized: Arc<dyn Fn(PeerId) -> bool + Send + Sync>,
    interval: Duration,
}

impl PeerRepublisher {
    pub fn new(
        registry: Arc<ModelRegistry>,
        is_authorized: Arc<dyn Fn(PeerId) -> bool + Send + Sync>,
    ) -> Self {
        Self {
            interval: registry.peer_connect_republish_interval,
            registry: Arc::downgrade(&registry),
            is_authorized,
        }
    }

    /// Handle one established connection. Unauthorized peers are ignored.
    pub async fn on_peer_connected(&self, peer: PeerId) {
        if !(self.is_authorized)(peer) {
            return;
        }
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        registry.republish_advertisements().await;
    }

    /// Synchronous callback suitable for
    /// [`phase_net::discovery::Discovery::set_peer_connect_handler`].
    /// Lock-free on the swarm driver thread: forwards the peer ID over a
    /// bounded channel to one background worker task, where authorization
    /// (which may read the enrollment ledger), coalescing, and spacing run
    /// off the driver thread. Dropping the callback closes the channel and
    /// terminates the worker cleanly.
    pub fn callback(self: &Arc<Self>) -> phase_net::discovery::PeerConnectHandler {
        let weak_registry = self.registry.clone();
        let interval = self.interval;
        let is_authorized = Arc::clone(&self.is_authorized);
        let (tx, rx) = tokio::sync::mpsc::channel::<PeerId>(64);
        tokio::spawn(async move {
            peer_republish_worker(weak_registry, interval, is_authorized, rx).await;
        });
        Arc::new(move |peer| {
            // Runs on the swarm driver thread once per new connection, after
            // its first Identify. Never locks the enrollment ledger here: the
            // worker drains the bounded queue off the driver thread.
            let _ = tx.try_send(peer);
        })
    }
}

async fn peer_republish_worker(
    registry: std::sync::Weak<ModelRegistry>,
    interval: Duration,
    is_authorized: Arc<dyn Fn(PeerId) -> bool + Send + Sync>,
    mut rx: tokio::sync::mpsc::Receiver<PeerId>,
) {
    let mut last_pass: Option<tokio::time::Instant> = None;
    loop {
        // Wait for at least one authorized peer notification. Dropping the
        // callback closes `rx` and exits this worker cleanly.
        let mut saw_authorized = false;
        while !saw_authorized {
            let Some(peer) = rx.recv().await else {
                return;
            };
            if is_authorized(peer) {
                saw_authorized = true;
            }
            while let Ok(extra) = rx.try_recv() {
                if !saw_authorized && is_authorized(extra) {
                    saw_authorized = true;
                }
            }
        }
        // Run at most one pass per interval, keeping the channel drained
        // during the cooldown so strangers cannot fill it and a channel close
        // terminates the worker immediately.
        if let Some(last) = last_pass {
            let deadline = last + interval;
            while tokio::time::Instant::now() < deadline {
                tokio::select! {
                    biased;
                    msg = rx.recv() => {
                        if msg.is_none() {
                            return;
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => break,
                }
            }
        }
        while rx.try_recv().is_ok() {}
        let Some(registry) = registry.upgrade() else {
            return;
        };
        if registry.republish_advertisements_now().await {
            last_pass = Some(tokio::time::Instant::now());
        }
    }
}

/// Sign and publish one fresh alias record. Shared by the periodic refresh
/// task and the connection-triggered re-announcement, so both paths issue
/// records identically. Returns `false` when the local sequence is exhausted
/// and the caller should stop refreshing.
async fn refresh_signed_alias(
    transport: &dyn DhtTransport,
    identity: &NodeIdentity,
    sequences: &Mutex<HashMap<String, u64>>,
    alias: &str,
    cid: ModelCid,
    format: &str,
    size_bytes: u64,
) -> bool {
    let sequence = {
        let mut sequences = sequences.lock().await;
        match next_local_sequence(&mut sequences, alias.to_string()) {
            Ok(sequence) => sequence,
            Err(error) => {
                warn!(
                    alias = %alias,
                    %error,
                    "model registry: alias refresh sequence exhausted"
                );
                return false;
            }
        }
    };
    let record = match AliasRecord::new(alias, cid, format.to_string(), size_bytes, sequence) {
        Ok(record) => record,
        Err(error) => {
            warn!(alias = %alias, %error, "model registry: build alias refresh failed");
            return true;
        }
    };
    let value = match SignedAliasRecord::sign(record, identity).and_then(|signed| signed.encode()) {
        Ok(value) => value,
        Err(error) => {
            warn!(alias = %alias, %error, "model registry: sign alias refresh failed");
            return true;
        }
    };
    let key = match alias_dht_key(alias) {
        Ok(key) => key,
        Err(error) => {
            warn!(alias = %alias, %error, "model registry: alias key failed");
            return true;
        }
    };
    if let Err(error) = transport.put_record(key, value).await {
        debug!(alias = %alias, %error, "model registry: alias refresh put_record failed");
    }
    true
}

/// Re-sign and publish one loaded-model advertisement with a fresh
/// `advertised_at` / `valid_until`, exactly as the periodic refresh task does.
/// Shared by that task and the connection-triggered re-announcement.
async fn refresh_signed_advertisement(
    transport: &dyn DhtTransport,
    identity: &NodeIdentity,
    caps: &ModelCapabilities,
) {
    let cid = caps.model_cid;
    let mut refreshed = caps.clone();
    refreshed.advertised_at = unix_ms_now();
    refreshed.valid_until = refreshed.advertised_at + ADVERTISEMENT_TTL.as_millis() as u64;

    let signed = match SignedModelAdvertisement::sign(refreshed, identity) {
        Ok(s) => s,
        Err(e) => {
            warn!(
                "model registry: sign-on-refresh failed for {}: {e}",
                cid.to_hex()
            );
            return;
        }
    };
    let value = match signed.encode() {
        Ok(v) => v,
        Err(e) => {
            warn!(
                "model registry: encode-on-refresh failed for {}: {e}",
                cid.to_hex()
            );
            return;
        }
    };
    if let Err(e) = transport.put_record(cid.dht_key(), value).await {
        // Network blips are expected; log and keep going.
        debug!(
            "model registry: refresh put_record failed for {}: {e}",
            cid.to_hex()
        );
    }
}

/// Sign and publish one fresh content-provider record. Shared by the
/// periodic refresh task and the connection-triggered re-announcement.
async fn refresh_signed_provider(
    transport: &dyn DhtTransport,
    identity: &NodeIdentity,
    sequences: &Mutex<HashMap<ModelCid, u64>>,
    cid: ModelCid,
    format: &str,
    size_bytes: u64,
    provider: PeerId,
) -> bool {
    let sequence = {
        let mut sequences = sequences.lock().await;
        match next_local_sequence(&mut sequences, cid) {
            Ok(sequence) => sequence,
            Err(error) => {
                warn!(
                    cid = %cid.to_hex(),
                    %error,
                    "model registry: provider refresh sequence exhausted"
                );
                return false;
            }
        }
    };
    let record =
        match ContentProviderRecord::new(cid, size_bytes, format.to_string(), provider, sequence) {
            Ok(record) => record,
            Err(error) => {
                warn!(cid = %cid.to_hex(), %error, "model registry: build provider refresh failed");
                return true;
            }
        };
    let value = match SignedContentProviderRecord::sign(record, identity)
        .and_then(|signed| signed.encode())
    {
        Ok(value) => value,
        Err(error) => {
            warn!(cid = %cid.to_hex(), %error, "model registry: sign provider refresh failed");
            return true;
        }
    };
    let key = content_provider_dht_key(&cid);
    if let Err(error) = transport.put_record(key, value).await {
        debug!(cid = %cid.to_hex(), %error, "model registry: provider refresh put_record failed");
    }
    true
}

/// All the memory this computer has for one model, when the hardware probe
/// knows it for certain. `0` means "not known" and turns the check off.
///
/// Today that is only unified memory (`metal`): the GPU shares system
/// memory, so system memory is the whole figure. Every other probe result
/// returns `0`, because the probe cannot see all the GPU memory: the
/// `nvidia-smi` paths report the first card's size and no card from another
/// vendor, the adapter list can miss or mis-size a card, and a host reported
/// as `cpu` can still have a GPU that an operator-supplied runtime uses.
/// The GPU arguments are taken so a later, more complete probe can widen
/// this without a new call site.
///
/// This is a policy for what a node offers, not a proof that a model cannot
/// start: `llama-server` maps the file from disk, so with few GPU layers a
/// larger file can still run slowly.
pub fn local_fit_limit_bytes(
    total_memory_bytes: u64,
    gpu_backend: &str,
    _gpu_vram_bytes: Option<u64>,
    _gpu_count: u32,
) -> u64 {
    match gpu_backend {
        "metal" => total_memory_bytes,
        _ => 0,
    }
}

/// Refusal text for a model file that is larger than this computer's memory.
fn local_unfit_message(model_id: &str, size_bytes: u64, limit_bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    format!(
        "model '{model_id}' is too large for this computer: the file is {:.1} GiB and this computer has {:.1} GiB of memory for a model",
        size_bytes as f64 / GIB,
        limit_bytes as f64 / GIB,
    )
}

impl ModelRegistry {
    async fn refresh_network_catalog(&self) {
        let mut task = self.catalog_refresh_task.lock().await;
        if task.is_none() {
            let transport = self.transport.clone();
            let identity = self.identity.clone();
            let loaded = self.loaded.clone();
            let installed = self.installed.clone();
            let advertised = self.refresh_tasks.clone();
            let publication = self.catalog_publication.clone();
            let provider_announced = self.catalog_provider_announced.clone();
            *task = Some(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(CATALOG_REFRESH_INTERVAL).await;
                    if let Err(error) = publish_model_catalog(
                        &transport,
                        &identity,
                        &loaded,
                        &installed,
                        &advertised,
                        &publication,
                        &provider_announced,
                    )
                    .await
                    {
                        if !error.is::<ProviderDiscoveryUnsupported>() {
                            warn!(%error, "model catalog refresh failed");
                        }
                    }
                }
            }));
        }
        drop(task);
        if let Err(error) = publish_model_catalog(
            &self.transport,
            &self.identity,
            &self.loaded,
            &self.installed,
            &self.refresh_tasks,
            &self.catalog_publication,
            &self.catalog_provider_announced,
        )
        .await
        {
            if !error.is::<ProviderDiscoveryUnsupported>() {
                warn!(%error, "model catalog publication failed; legacy advertisements remain available");
            }
        }
    }

    /// Discover model catalogs without requiring a model name in advance.
    /// One serialized query per cache period bounds amplification from local
    /// clients polling the Ollama model list. Remote identities stay internal.
    /// Register a dynamic source of known trusted-circle publisher PeerIds
    /// (for example `ConsumerControl::authorized_issuers`) to include in every
    /// network catalog discovery sweep alongside Kademlia provider discovery.
    pub fn set_known_publishers_provider(
        &self,
        provider: Arc<dyn Fn() -> Vec<PeerId> + Send + Sync>,
    ) {
        if let Ok(mut slot) = self.known_publishers.write() {
            *slot = Some(provider);
        }
    }

    fn current_known_publishers(
        known_publishers: &std::sync::RwLock<Option<KnownPublishersProvider>>,
    ) -> Vec<PeerId> {
        let mut peers = known_publishers
            .read()
            .ok()
            .and_then(|slot| slot.as_ref().map(|f| f()))
            .unwrap_or_default();
        // Compare the full operator-owned membership, not a random subset.
        // Sampling here would invalidate the refresh cache on every call.
        peers.sort_unstable();
        peers.dedup();
        peers
    }

    /// Install the actual worker's placement/readiness check. A sharded
    /// provider must prove a current enrolled-helper route; callers cannot
    /// upgrade a local-only dispatch with a flag in a request.
    pub fn set_public_text_placement_provider(&self, provider: PublicTextPlacementProvider) {
        *self
            .public_text_placement
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(provider);
    }

    pub(crate) fn public_text_placement(
        &self,
        config: &crate::node_config::NodeConfig,
        cid: &str,
        require_resolver: bool,
    ) -> PublicTextPlacement {
        if !config.public_donate_enabled()
            || self
                .dht_publish_locked_off
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return PublicTextPlacement::Unavailable;
        }
        let provider = match self.public_text_placement.read() {
            Ok(slot) => slot.clone(),
            Err(_) => return PublicTextPlacement::Unavailable,
        };
        match provider.map(|provider| provider(cid)) {
            Some(PublicTextPlacement::TrustedCluster)
                if !config.public_cluster_donation_enabled() =>
            {
                PublicTextPlacement::Unavailable
            }
            Some(placement) => placement,
            None if require_resolver => PublicTextPlacement::Unavailable,
            None => PublicTextPlacement::Local,
        }
    }

    /// Publish explicitly approved text compute capacity using a domain and
    /// DHT key separate from the ordinary circle catalog. Never advertise
    /// content-serving metadata or installed-only aliases here.
    pub async fn publish_public_catalog(
        &self,
        config: &crate::node_config::NodeConfig,
    ) -> Result<bool> {
        if !config.public_donate_enabled()
            || self
                .dht_publish_locked_off
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(false);
        }
        let now = unix_ms_now();
        let unfit = self.local_unfit_cids().await;
        let mut caps: Vec<_> = self
            .loaded
            .read()
            .await
            .values()
            .filter(|caps| {
                !unfit.contains(&caps.model_cid)
                    && (config.is_public_model_approved(&caps.model_id)
                        || config.is_public_model_approved(&caps.model_cid.to_hex()))
                    && public_text_capabilities(caps)
                    && self.public_text_placement(config, &caps.model_cid.to_hex(), false)
                        != PublicTextPlacement::Unavailable
            })
            .cloned()
            .collect();
        caps.sort_by_key(|caps| caps.model_cid.0);
        caps.truncate(MAX_CATALOG_MODELS);
        let models = caps
            .into_iter()
            .map(|mut caps| {
                caps.advertised_at = now;
                caps.valid_until = now + ADVERTISEMENT_TTL.as_millis() as u64;
                CatalogModel {
                    caps,
                    size_bytes: None,
                    format: None,
                }
            })
            .collect::<Vec<_>>();
        let has_models = !models.is_empty();
        let catalog =
            SignedCatalog::sign_for_domain(models, &self.identity, PUBLIC_CATALOG_SIGNING_DOMAIN)?;
        let publisher = peer_id_from_ed25519_pubkey(&catalog.pubkey)?;
        self.transport
            .put_record(public_catalog_publisher_key(&publisher), catalog.encode()?)
            .await?;
        Ok(has_models)
    }

    /// Ask for the public catalog to be republished now rather than at the
    /// next periodic refresh. Publication itself keeps every consent and
    /// placement check; this only moves it earlier.
    pub fn request_public_catalog_refresh(&self) {
        self.public_catalog_refresh.notify_one();
    }

    /// Resolves once [`Self::request_public_catalog_refresh`] was called.
    pub async fn public_catalog_refresh_requested(&self) {
        self.public_catalog_refresh.notified().await;
    }

    /// Withdrawal does not turn on private publication or content sharing.
    /// As with the private catalog, expiry remains the fallback if offline.
    pub async fn withdraw_public_catalog(&self) -> Result<()> {
        let catalog = SignedCatalog::sign_for_domain(
            Vec::new(),
            &self.identity,
            PUBLIC_CATALOG_SIGNING_DOMAIN,
        )?;
        let publisher = peer_id_from_ed25519_pubkey(&catalog.pubkey)?;
        self.transport
            .put_record(public_catalog_publisher_key(&publisher), catalog.encode()?)
            .await
    }

    /// Refresh a bounded randomized page of public offers from one explicitly
    /// queried rendezvous server. Namespace membership alone is not enough:
    /// every returned provider must publish a valid signer-bound public
    /// catalog before it is considered a candidate.
    #[cfg(test)]
    pub async fn refresh_public_pool_peers(
        &self,
        rendezvous_server: PeerId,
        registrations: Vec<phase_net::discovery::RendezvousPeer>,
    ) {
        let (models, providers) = self
            .collect_public_pool_sweep(registrations, self.transport.clone())
            .await;
        self.commit_public_pool_sweep(
            rendezvous_server,
            models,
            providers
                .iter()
                .map(|provider| (provider.peer_id, provider.expires_at_ms))
                .collect(),
        );
    }

    /// Query only the public consumer generation that performed rendezvous.
    /// A sweep whose transport was retired must neither replace live catalogs
    /// nor contribute stale dial addresses to a successor transport.
    pub async fn refresh_public_pool_peers_via(
        &self,
        rendezvous_server: PeerId,
        registrations: Vec<phase_net::discovery::RendezvousPeer>,
        controller: &EphemeralPublicTransport,
        snapshot: &PublicDiscoverySnapshot,
    ) -> bool {
        self.refresh_public_pool_peers_fenced(
            rendezvous_server,
            registrations,
            Arc::new(crate::PhaseNetDhtTransport::new(snapshot.discovery.clone())),
            controller,
            snapshot,
        )
        .await
    }

    async fn refresh_public_pool_peers_fenced(
        &self,
        rendezvous_server: PeerId,
        registrations: Vec<phase_net::discovery::RendezvousPeer>,
        public_transport: Arc<dyn DhtTransport>,
        controller: &EphemeralPublicTransport,
        snapshot: &PublicDiscoverySnapshot,
    ) -> bool {
        let (models, providers) = self
            .collect_public_pool_sweep(registrations, public_transport)
            .await;
        let publishers = providers
            .iter()
            .map(|provider| (provider.peer_id, provider.expires_at_ms))
            .collect();
        // This check and both cache updates share the controller's lifecycle
        // lock. A non-atomic liveness check here would still race rotation.
        controller
            .apply_if_current(snapshot, rendezvous_server, providers, || {
                self.commit_public_pool_sweep(rendezvous_server, models, publishers);
            })
            .await
    }

    async fn collect_public_pool_sweep(
        &self,
        registrations: Vec<phase_net::discovery::RendezvousPeer>,
        public_transport: Arc<dyn DhtTransport>,
    ) -> (Vec<CachedCatalogModel>, Vec<VerifiedPublicProvider>) {
        let own_peer = peer_id_from_ed25519_pubkey(&self.identity.verifying_key().to_bytes()).ok();
        let now = unix_ms_now();
        let mut registrations_by_peer = HashMap::<PeerId, (u64, Vec<phase_net::Multiaddr>)>::new();
        for entry in registrations {
            if entry.namespace != phase_net::discovery::PUBLIC_POOL_NAMESPACE
                || entry.addresses.is_empty()
                || entry.ttl_seconds == 0
                || Some(entry.peer_id) == own_peer
            {
                continue;
            }
            let expires = now.saturating_add(entry.ttl_seconds.min(CATALOG_TTL.as_secs()) * 1000);
            let (previous_expiry, addresses) = registrations_by_peer
                .entry(entry.peer_id)
                .or_insert_with(|| (expires, Vec::new()));
            *previous_expiry = (*previous_expiry).min(expires);
            for address in entry.addresses {
                if address.is_empty()
                    || address.len() > MAX_PUBLIC_PROVIDER_ADDRESS_BYTES
                    || addresses.contains(&address)
                {
                    continue;
                }
                if addresses.len() < MAX_PUBLIC_PROVIDER_ADDRESSES {
                    addresses.push(address);
                } else if address
                    .iter()
                    .any(|protocol| protocol.tag() == "p2p-circuit")
                {
                    // Preserve circuit routes in preference to direct
                    // interfaces which may be unusable behind NAT.
                    if let Some(index) = addresses.iter().position(|existing| {
                        !existing
                            .iter()
                            .any(|protocol| protocol.tag() == "p2p-circuit")
                    }) {
                        addresses[index] = address;
                    }
                }
            }
        }
        registrations_by_peer.retain(|_, (_, addresses)| !addresses.is_empty());
        let mut peers: Vec<_> = registrations_by_peer.keys().copied().collect();
        randomize_peer_window(&mut peers, MAX_CATALOG_PUBLISHERS);
        let mut fetches = stream::iter(peers)
            .map(|publisher| {
                let transport = public_transport.clone();
                async move {
                    let res = tokio::time::timeout(
                        Duration::from_secs(5),
                        transport.get_record(public_catalog_publisher_key(&publisher)),
                    )
                    .await;
                    (publisher, res)
                }
            })
            .buffer_unordered(8);

        let mut models = Vec::new();
        let mut providers = Vec::new();
        let mut verified_total_bytes = 0usize;
        let query = async {
            while let Some((publisher, fetched)) = fetches.next().await {
                let Ok(Ok(records)) = fetched else { continue };
                let mut newest: Option<SignedCatalog> = None;
                let mut publisher_raw_bytes = 0usize;
                for bytes in records {
                    // Bound unverified bytes per publisher so junk DHT records for
                    // one publisher cannot exhaust the sweep budget for others.
                    let Some(next_pub_bytes) = publisher_raw_bytes.checked_add(bytes.len()) else {
                        break;
                    };
                    if next_pub_bytes > MAX_CATALOG_BYTES * 4 {
                        break;
                    }
                    publisher_raw_bytes = next_pub_bytes;
                    if let Ok(record) = SignedCatalog::decode_for_domain(
                        &bytes,
                        publisher,
                        now,
                        PUBLIC_CATALOG_SIGNING_DOMAIN,
                    ) {
                        let Some(next_verified) = verified_total_bytes.checked_add(bytes.len())
                        else {
                            break;
                        };
                        if next_verified > MAX_CATALOG_TOTAL_BYTES {
                            break;
                        }
                        verified_total_bytes = next_verified;
                        if newest
                            .as_ref()
                            .is_none_or(|previous| record.issued_at >= previous.issued_at)
                        {
                            newest = Some(record);
                        }
                    }
                }
                if let Some(catalog) = newest {
                    let (registration_expiry, addresses) = &registrations_by_peer[&publisher];
                    let expires_at = catalog.valid_until.min(*registration_expiry);
                    // The rendezvous address came from a signed peer record;
                    // keep it only when its owner separately verifies as a
                    // public catalog signer, and only until both proofs expire.
                    providers.push(VerifiedPublicProvider {
                        peer_id: publisher,
                        addresses: addresses.clone(),
                        expires_at_ms: expires_at,
                    });
                    models.extend(catalog.models.into_iter().map(|model| CachedCatalogModel {
                        publisher,
                        expires_at,
                        model,
                    }));
                }
            }
        };
        let _ = tokio::time::timeout(CATALOG_QUERY_TIMEOUT, query).await;
        let finished_at = unix_ms_now();
        providers.retain(|provider| provider.expires_at_ms > finished_at);
        models.retain(|model| model.expires_at > finished_at);
        (models, providers)
    }

    fn commit_public_pool_sweep(
        &self,
        rendezvous_server: PeerId,
        mut models: Vec<CachedCatalogModel>,
        mut publishers: HashMap<PeerId, u64>,
    ) {
        let now = unix_ms_now();
        models.retain(|entry| entry.expires_at > now);
        publishers.retain(|_, expires_at| *expires_at > now);
        if let Ok(mut cache) = self.public_pool_catalog.write() {
            cache.retain(|_, models| models.iter().any(|entry| entry.expires_at > now));
            if cache.contains_key(&rendezvous_server) || cache.len() < MAX_PUBLIC_RENDEZVOUS_SERVERS
            {
                cache.insert(rendezvous_server, models);
            }
        }
        if let Ok(mut cache) = self.public_capability_publishers.write() {
            cache.retain(|_, publishers| publishers.values().any(|expiry| *expiry > now));
            if cache.contains_key(&rendezvous_server) || cache.len() < MAX_PUBLIC_RENDEZVOUS_SERVERS
            {
                cache.insert(rendezvous_server, publishers);
            }
        }
    }

    /// Public capability probes are admitted only for signature-verified
    /// rendezvous members. A live catalog response is still required before
    /// any individual capability can be offered to a local consumer.
    pub(crate) fn public_capability_publishers(&self) -> Vec<PeerId> {
        let now = unix_ms_now();
        let mut peers = self
            .public_capability_publishers
            .read()
            .ok()
            .map(|cache| {
                cache
                    .values()
                    .flat_map(|publishers| publishers.iter())
                    .filter_map(|(peer, expiry)| (*expiry > now).then_some(*peer))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        peers.sort_unstable();
        peers.dedup();
        peers
    }

    pub fn set_public_capability_presence(&self, provider: Arc<dyn Fn() -> bool + Send + Sync>) {
        if let Ok(mut slot) = self.public_capability_presence.write() {
            *slot = Some(provider);
        }
    }

    pub fn has_public_capability(&self) -> bool {
        !self
            .dht_publish_locked_off
            .load(std::sync::atomic::Ordering::Acquire)
            && self
                .public_capability_presence
                .read()
                .ok()
                .and_then(|slot| slot.as_ref().map(|f| f()))
                .unwrap_or(false)
    }

    pub fn clear_public_pool(&self) {
        if let Ok(mut catalog) = self.public_pool_catalog.write() {
            catalog.clear();
        }
        if let Ok(mut catalog) = self.public_capability_publishers.write() {
            catalog.clear();
        }
    }

    pub fn is_public_pool_peer(&self, peer: &PeerId) -> bool {
        let now = unix_ms_now();
        self.public_pool_catalog.read().is_ok_and(|catalog| {
            catalog.values().flatten().any(|entry| {
                entry.publisher == *peer
                    && entry.expires_at > now
                    && entry.model.caps.validate_at(now).is_ok()
            })
        })
    }

    /// Summarize active, unexpired, signature-verified public-pool catalogs for
    /// network capacity telemetry without leaking PeerIds to untrusted callers.
    ///
    /// Public catalogs intentionally omit `size_bytes` (blob metadata). Derive
    /// a conservative, Sybil-capped GPU memory footprint from:
    /// 1. Exact cryptographic match against curated starter model CIDs, or
    /// 2. Explicit `size_bytes` if present, or
    /// 3. Conservative parameter-scale floor parsed from `model_id` (4 GiB min,
    ///    strictly capped at 128 GiB per unique publisher).
    pub async fn public_pool_catalog_stats(&self) -> PublicPoolCatalogStats {
        const MAX_PUBLIC_PEER_CONTRIBUTION_BYTES: u64 = 128 * (1_u64 << 30);
        let now = unix_ms_now();
        self.public_pool_catalog
            .read()
            .map(|catalog| {
                let mut providers: HashMap<PeerId, (u64, HashSet<ModelCid>)> = HashMap::new();
                for entry in catalog.values().flatten() {
                    if entry.expires_at <= now || entry.model.caps.validate_at(now).is_err() {
                        continue;
                    }
                    let model_bytes = entry
                        .model
                        .size_bytes
                        .or_else(|| estimate_public_model_gpu_bytes(&entry.model.caps))
                        .unwrap_or(4 * (1_u64 << 30))
                        .min(MAX_PUBLIC_PEER_CONTRIBUTION_BYTES);
                    let (max_bytes, models) = providers
                        .entry(entry.publisher)
                        .or_insert_with(|| (0, HashSet::new()));
                    if model_bytes > *max_bytes {
                        *max_bytes = model_bytes;
                    }
                    models.insert(entry.model.caps.model_cid);
                }
                PublicPoolCatalogStats { providers }
            })
            .unwrap_or_default()
    }

    /// Public offers are deliberately not merged into private catalog/alias
    /// resolution or the blob provider catalog. The router queries these
    /// only after explicit request-level public consume authorization.
    pub async fn public_pool_offers(&self) -> Vec<(PeerId, ModelCapabilities)> {
        let now = unix_ms_now();
        let mut offers = self
            .public_pool_catalog
            .read()
            .map(|catalog| {
                let mut seen = HashSet::new();
                catalog
                    .values()
                    .flatten()
                    .filter(|entry| {
                        entry.expires_at > now
                            && entry.model.caps.validate_at(now).is_ok()
                            && seen.insert((entry.publisher, entry.model.caps.model_cid))
                    })
                    .map(|entry| (entry.publisher, entry.model.caps.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        offers.sort_by_cached_key(|_| PeerId::random());
        offers
    }

    pub async fn find_public_pool_peers_by_model_id(
        &self,
        model_id: &str,
    ) -> Vec<(PeerId, ModelCapabilities)> {
        self.public_model_snapshot(model_id).await.1
    }

    /// Snapshot whether the public catalog knows this model and its exact,
    /// unambiguous offers. The first result is true even when conflicting
    /// aliases suppress every candidate: that still must not trigger a
    /// request-specific lookup through the primary DHT.
    pub(crate) async fn public_model_snapshot(
        &self,
        model_id: &str,
    ) -> (bool, Vec<(PeerId, ModelCapabilities)>) {
        let normalized = normalize_model_alias(model_id).ok();
        let cid = ModelCid::from_hex(model_id).ok();
        let offers = self
            .public_pool_offers()
            .await
            .into_iter()
            .filter(|(_, caps)| match cid {
                Some(cid) => cid == caps.model_cid,
                None => normalized.as_ref().is_some_and(|alias| {
                    alias.strip_suffix(":latest").unwrap_or(alias)
                        == caps
                            .model_id
                            .strip_suffix(":latest")
                            .unwrap_or(&caps.model_id)
                }),
            })
            .collect::<Vec<_>>();
        let known = !offers.is_empty();
        // Alias disagreement is not silently resolved to a different model.
        if cid.is_none()
            && offers.first().is_some_and(|(_, first)| {
                offers
                    .iter()
                    .any(|(_, caps)| caps.model_cid != first.model_cid)
            })
        {
            (known, Vec::new())
        } else {
            (known, offers)
        }
    }

    /// Start a catalog discovery sweep in the background unless one is
    /// already running. The sweep owns an owned guard on `catalog_sweep`
    /// for its whole lifetime, so a request that waits on that guard times
    /// out without cancelling the sweep itself (unlike a timeout around the
    /// sweep future, which drops and cancels it).
    fn spawn_background_catalog_refresh(&self) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let Ok(guard) = self.catalog_sweep.clone().try_lock_owned() else {
            // Another sweep is already in flight; its result will be used.
            return;
        };
        let transport = self.transport.clone();
        let known_publishers = self.known_publishers.clone();
        let catalog_query = self.catalog_query.clone();
        let network_catalog = self.network_catalog.clone();
        tokio::spawn(async move {
            let _guard = guard;
            if let Err(error) = Self::discover_catalog(
                transport,
                &known_publishers,
                &catalog_query,
                &network_catalog,
            )
            .await
            {
                debug!(%error, "background model catalog refresh failed");
            }
        });
    }

    pub async fn discover_network_models(&self) -> Result<Vec<NetworkModel>> {
        Self::discover_catalog(
            self.transport.clone(),
            &self.known_publishers,
            &self.catalog_query,
            &self.network_catalog,
        )
        .await
    }

    async fn discover_catalog(
        transport: Arc<dyn DhtTransport>,
        known_publishers: &std::sync::RwLock<Option<KnownPublishersProvider>>,
        catalog_query: &Mutex<()>,
        network_catalog: &RwLock<NetworkCatalogCache>,
    ) -> Result<Vec<NetworkModel>> {
        let mut known = Self::current_known_publishers(known_publishers);
        {
            let cache = network_catalog.read().await;
            if cache.known_publishers == known
                && cache
                    .refreshed
                    .is_some_and(|at| at.elapsed() < CATALOG_REFRESH_INTERVAL)
            {
                return Ok(merge_catalog_models(&cache.models, unix_ms_now()));
            }
        }
        let _query = catalog_query.lock().await;
        known = Self::current_known_publishers(known_publishers);
        {
            let cache = network_catalog.read().await;
            if cache.known_publishers == known
                && cache
                    .refreshed
                    .is_some_and(|at| at.elapsed() < CATALOG_REFRESH_INTERVAL)
            {
                return Ok(merge_catalog_models(&cache.models, unix_ms_now()));
            }
        }
        let result = tokio::time::timeout(
            CATALOG_QUERY_TIMEOUT,
            Self::query_network_catalog(transport, &known),
        )
        .await
        .map_err(|_| anyhow!("network model catalog discovery timed out"))
        .and_then(|result| result);
        let mut cache = network_catalog.write().await;
        // Failed attempts are also rate limited. Existing still-valid entries
        // remain useful during a transient discovery failure.
        cache.refreshed = Some(tokio::time::Instant::now());
        cache.known_publishers = known;
        match result {
            Ok((models, reported, queried)) => {
                // A publisher that did not give a successful, verifiable
                // report this round (timeout, error, empty or bad record,
                // byte budget hit) keeps its previous still-listed entries so
                // a partial refresh cannot drop healthy peers' models. Only
                // publishers that reported (their list is authoritative) or
                // are no longer queried are replaced or removed.
                let now = unix_ms_now();
                let retained = cache
                    .models
                    .iter()
                    .filter(|entry| {
                        entry.expires_at > now
                            && !reported.contains(&entry.publisher)
                            && queried.contains(&entry.publisher)
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                let mut merged = models;
                merged.extend(retained);
                cache.models = merged;
                Ok(merge_catalog_models(&cache.models, now))
            }
            Err(error) if cache.models.is_empty() => Err(error),
            Err(_) => Ok(merge_catalog_models(&cache.models, unix_ms_now())),
        }
    }

    /// The current signed offers with each publisher's own capabilities.
    /// Preserve per-peer metadata so a catalog summary cannot lend one
    /// peer's capabilities to another.
    pub(crate) async fn cached_network_offers(&self) -> Vec<(PeerId, ModelCapabilities)> {
        let now = unix_ms_now();
        self.network_catalog
            .read()
            .await
            .models
            .iter()
            .filter(|entry| entry.expires_at > now && entry.model.caps.validate_at(now).is_ok())
            .map(|entry| (entry.publisher, entry.model.caps.clone()))
            .collect()
    }

    /// Return only still-valid entries from the last validated discovery.
    pub async fn cached_network_models(&self) -> Vec<NetworkModel> {
        merge_catalog_models(&self.network_catalog.read().await.models, unix_ms_now())
    }

    async fn query_network_catalog(
        transport: Arc<dyn DhtTransport>,
        known_publishers: &[PeerId],
    ) -> Result<(Vec<CachedCatalogModel>, HashSet<PeerId>, HashSet<PeerId>)> {
        let mut publishers = known_publishers.to_vec();
        // Sample only when starting a refresh, preserving the existing
        // cache invalidation on actual enrollment changes.
        randomize_peer_window(&mut publishers, MAX_CATALOG_PUBLISHERS);
        match transport
            .get_provider_peers(CATALOG_SERVICE_KEY.to_vec())
            .await
        {
            Ok(mut discovered) => {
                randomize_peer_window(&mut discovered, MAX_CATALOG_PUBLISHERS);
                for peer in discovered {
                    if !publishers.contains(&peer) {
                        publishers.push(peer);
                    }
                }
            }
            Err(error) if !publishers.is_empty() => {
                debug!(
                    %error,
                    known_count = publishers.len(),
                    "catalog provider lookup failed; querying known circle publishers directly"
                );
            }
            Err(error) => return Err(error),
        }
        publishers.truncate(MAX_CATALOG_PUBLISHERS);
        let queried: HashSet<PeerId> = publishers.iter().copied().collect();
        let mut total_bytes = 0usize;
        let mut models = Vec::new();
        let mut reported = HashSet::new();
        let now = unix_ms_now();
        // Query bounded publisher catalogs concurrently (preserving prioritized
        // order via `buffered`) so stale or unreachable publishers never starve
        // live serving nodes within `CATALOG_QUERY_TIMEOUT`.
        let mut fetches = stream::iter(publishers)
            .map(move |publisher| {
                let transport = transport.clone();
                async move {
                    let res = tokio::time::timeout(
                        Duration::from_secs(5),
                        transport.get_record(catalog_publisher_key(&publisher)),
                    )
                    .await;
                    (publisher, res)
                }
            })
            .buffered(8);
        while let Some((publisher, fetched)) = fetches.next().await {
            let records = match fetched {
                Ok(Ok(records)) => records,
                Ok(Err(error)) => {
                    debug!(%error, "catalog publisher lookup failed");
                    continue;
                }
                Err(_) => {
                    debug!(%publisher, "catalog publisher lookup timed out");
                    continue;
                }
            };
            let mut newest: Option<SignedCatalog> = None;
            for bytes in records {
                let Some(next) = total_bytes.checked_add(bytes.len()) else {
                    break;
                };
                if next > MAX_CATALOG_TOTAL_BYTES {
                    return Ok((models, reported, queried));
                }
                total_bytes = next;
                match SignedCatalog::decode(&bytes, publisher, now) {
                    Ok(record)
                        if newest
                            .as_ref()
                            .is_none_or(|previous| record.issued_at >= previous.issued_at) =>
                    {
                        newest = Some(record)
                    }
                    Ok(_) => {}
                    Err(error) => debug!(%error, "discard unverifiable model catalog"),
                }
            }
            if let Some(catalog) = newest {
                reported.insert(publisher);
                models.extend(catalog.models.into_iter().map(|model| CachedCatalogModel {
                    publisher,
                    expires_at: catalog.valid_until,
                    model,
                }));
            }
            if total_bytes >= MAX_CATALOG_TOTAL_BYTES {
                break;
            }
        }
        Ok((models, reported, queried))
    }

    /// Create a registry bound to `identity` and `transport`. The
    /// registry does not start any background work until
    /// [`Self::advertise_loaded`] is called.
    pub fn new(identity: NodeIdentity, transport: Arc<dyn DhtTransport>) -> Self {
        Self {
            identity,
            transport,
            loaded: Arc::new(RwLock::new(HashMap::new())),
            installed: Arc::new(RwLock::new(HashMap::new())),
            install_registration: Arc::new(Mutex::new(())),
            refresh_tasks: Arc::new(Mutex::new(HashMap::new())),
            alias_refresh_tasks: Arc::new(Mutex::new(HashMap::new())),
            provider_refresh_tasks: Arc::new(Mutex::new(HashMap::new())),
            local_alias_sequences: Arc::new(Mutex::new(HashMap::new())),
            local_provider_sequences: Arc::new(Mutex::new(HashMap::new())),
            refresh_interval: TTL_REFRESH_INTERVAL,
            peer_connect_republish_interval: PEER_CONNECT_REPUBLISH_INTERVAL,
            last_peer_connect_republish: Arc::new(Mutex::new(None)),
            accepted_alias_records: Arc::new(RwLock::new(HashMap::new())),
            alias_replay_state_path: None,
            gguf_hash_cache: None,
            alias_replay_update: Arc::new(Mutex::new(())),
            accepted_content_provider_records: Arc::new(RwLock::new(HashMap::new())),
            catalog_refresh_task: Mutex::new(None),
            catalog_publication: Arc::new(Mutex::new(())),
            catalog_provider_announced: Arc::new(Mutex::new(None)),
            catalog_query: Arc::new(Mutex::new(())),
            network_catalog: Arc::new(RwLock::new(NetworkCatalogCache::default())),
            catalog_sweep: Arc::new(Mutex::new(())),
            known_publishers: Arc::new(std::sync::RwLock::new(None)),
            public_text_placement: std::sync::RwLock::new(None),
            public_pool_catalog: std::sync::RwLock::new(HashMap::new()),
            public_capability_publishers: std::sync::RwLock::new(HashMap::new()),
            public_capability_presence: std::sync::RwLock::new(None),
            public_catalog_refresh: tokio::sync::Notify::new(),
            alias_cid_cache: RwLock::new(HashMap::new()),
            model_peers_cache: RwLock::new(HashMap::new()),
            dht_publish_enabled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            dht_publish_locked_off: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            local_fit_limit_bytes: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            dht_allowed_models: Arc::new(std::sync::RwLock::new(None)),
            dht_publish_gate: Arc::new(Mutex::new(())),
        }
    }

    /// Create a registry with durable signed-alias replay protection.
    ///
    /// If `path` exists, the entire bounded file is decoded and validated
    /// before any loaded state is installed. If it does not exist, a private
    /// empty checkpoint is atomically created so configuration and permission
    /// failures are reported at startup instead of during the first query.
    /// [`Self::new`] remains the explicitly in-memory option.
    pub fn new_with_alias_replay_state(
        identity: NodeIdentity,
        transport: Arc<dyn DhtTransport>,
        path: impl Into<PathBuf>,
    ) -> Result<Self> {
        let path = path.into();
        let loaded = load_alias_replay_state(&path)?;
        let accepted = match loaded {
            Some(accepted) => accepted,
            None => {
                let accepted = HashMap::new();
                write_alias_replay_state(&path, &accepted)?;
                accepted
            }
        };
        let mut registry = Self::new(identity, transport);
        registry.accepted_alias_records = Arc::new(RwLock::new(accepted));
        // Cache hits require a stable file identity and change time in addition
        // to size and mtime. Standard Windows metadata does not guarantee both,
        // so always verify the bytes there.
        if cfg!(unix) {
            let mut cache_name = path
                .file_name()
                .context("missing registry state filename")?
                .to_os_string();
            cache_name.push(".gguf-hashes-v1.json");
            registry.gguf_hash_cache = Some(Arc::new(GgufHashCache::new(
                path.with_file_name(cache_name),
                registry.identity.clone(),
            )));
        }
        registry.alias_replay_state_path = Some(Arc::new(path));
        Ok(registry)
    }

    /// Test-only constructor: same as [`Self::new`] but with a
    /// caller-supplied refresh interval. Used by the unit tests to
    /// exercise the refresh path under `tokio::time::pause`.
    #[cfg(test)]
    pub fn with_refresh_interval(
        identity: NodeIdentity,
        transport: Arc<dyn DhtTransport>,
        refresh_interval: Duration,
    ) -> Self {
        Self {
            identity,
            transport,
            loaded: Arc::new(RwLock::new(HashMap::new())),
            installed: Arc::new(RwLock::new(HashMap::new())),
            install_registration: Arc::new(Mutex::new(())),
            refresh_tasks: Arc::new(Mutex::new(HashMap::new())),
            alias_refresh_tasks: Arc::new(Mutex::new(HashMap::new())),
            provider_refresh_tasks: Arc::new(Mutex::new(HashMap::new())),
            local_alias_sequences: Arc::new(Mutex::new(HashMap::new())),
            local_provider_sequences: Arc::new(Mutex::new(HashMap::new())),
            refresh_interval,
            peer_connect_republish_interval: PEER_CONNECT_REPUBLISH_INTERVAL,
            last_peer_connect_republish: Arc::new(Mutex::new(None)),
            accepted_alias_records: Arc::new(RwLock::new(HashMap::new())),
            alias_replay_state_path: None,
            gguf_hash_cache: None,
            alias_replay_update: Arc::new(Mutex::new(())),
            accepted_content_provider_records: Arc::new(RwLock::new(HashMap::new())),
            catalog_refresh_task: Mutex::new(None),
            catalog_publication: Arc::new(Mutex::new(())),
            catalog_provider_announced: Arc::new(Mutex::new(None)),
            catalog_query: Arc::new(Mutex::new(())),
            network_catalog: Arc::new(RwLock::new(NetworkCatalogCache::default())),
            catalog_sweep: Arc::new(Mutex::new(())),
            known_publishers: Arc::new(std::sync::RwLock::new(None)),
            public_text_placement: std::sync::RwLock::new(None),
            public_pool_catalog: std::sync::RwLock::new(HashMap::new()),
            public_capability_publishers: std::sync::RwLock::new(HashMap::new()),
            public_capability_presence: std::sync::RwLock::new(None),
            public_catalog_refresh: tokio::sync::Notify::new(),
            alias_cid_cache: RwLock::new(HashMap::new()),
            model_peers_cache: RwLock::new(HashMap::new()),
            dht_publish_enabled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            dht_publish_locked_off: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            local_fit_limit_bytes: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            dht_allowed_models: Arc::new(std::sync::RwLock::new(None)),
            dht_publish_gate: Arc::new(Mutex::new(())),
        }
    }

    /// Permanently lock DHT publication off for the lifetime of this registry
    /// (used for `ConsumeOnly` and `--tor-socks5` Join-Only nodes so live
    /// control toggles can never re-enable DHT publication).
    pub fn lock_dht_publish_disabled(&self) {
        self.dht_publish_locked_off
            .store(true, std::sync::atomic::Ordering::Release);
        self.dht_publish_enabled
            .store(false, std::sync::atomic::Ordering::Release);
    }

    /// Control whether locally loaded/installed models publish advertisements,
    /// signed aliases, and catalog records to the Kademlia DHT.
    pub fn set_dht_publish_enabled(&self, enabled: bool) {
        let effective = enabled
            && !self
                .dht_publish_locked_off
                .load(std::sync::atomic::Ordering::Acquire);
        self.dht_publish_enabled
            .store(effective, std::sync::atomic::Ordering::Release);
    }

    /// Returns whether DHT publication for local models is currently enabled.
    pub fn dht_publish_enabled(&self) -> bool {
        self.dht_publish_enabled
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// True only when publication is enabled and not permanently locked off.
    fn dht_publish_permitted(&self) -> bool {
        !self
            .dht_publish_locked_off
            .load(std::sync::atomic::Ordering::Acquire)
            && self.dht_publish_enabled()
    }

    /// Restrict DHT publication strictly to the given model aliases (or pass
    /// `None` to allow all loaded/installed models when publication is enabled).
    pub fn set_dht_allowed_models(&self, allowed_models: Option<&[String]>) {
        let normalized = allowed_models.map(|list| {
            list.iter()
                .filter_map(|m| normalize_model_alias(m).ok())
                .collect::<HashSet<String>>()
        });
        if let Ok(mut slot) = self.dht_allowed_models.write() {
            *slot = normalized;
        }
    }

    fn is_model_dht_publishable(&self, normalized_alias: &str) -> bool {
        if !self.dht_publish_enabled() {
            return false;
        }
        self.dht_allowed_models.read().ok().is_some_and(|slot| {
            slot.as_ref()
                .is_none_or(|set| set.contains(normalized_alias))
        })
    }

    /// Synchronize live DHT publication state when the operator toggles
    /// sharing (`providing_enabled`) at runtime.
    pub async fn sync_network_publication(&self, enabled: bool) -> Result<()> {
        self.sync_network_publication_for_models(enabled, None)
            .await
    }

    /// Synchronize live DHT publication state for a specific set of approved
    /// model aliases (or all loaded/installed models when `allowed_models` is
    /// `None`). Disabling cancels all active advertisement, alias, and catalog
    /// refresh tasks (publishing an empty catalog only if this node had
    /// previously advertised to the network). Enabling publishes only models
    /// permitted by `allowed_models`, persists that allowlist for all future
    /// imports, and stops advertising any non-approved models so enabling one
    /// model never leaks metadata for other local-only models.
    pub async fn sync_network_publication_for_models(
        &self,
        enabled: bool,
        allowed_models: Option<&[String]>,
    ) -> Result<()> {
        let _gate = self.dht_publish_gate.lock().await;
        self.set_dht_allowed_models(allowed_models);
        let normalized_allowed: Option<HashSet<String>> = self
            .dht_allowed_models
            .read()
            .ok()
            .and_then(|slot| slot.clone());
        let effective_enabled = enabled
            && !self
                .dht_publish_locked_off
                .load(std::sync::atomic::Ordering::Acquire)
            && normalized_allowed
                .as_ref()
                .is_none_or(|set| !set.is_empty());
        self.set_dht_publish_enabled(effective_enabled);
        if !effective_enabled {
            let had_ads = {
                let mut tasks = self.refresh_tasks.lock().await;
                let had = !tasks.is_empty();
                for (_, task) in tasks.drain() {
                    task.abort();
                }
                had
            };
            {
                let mut alias_tasks = self.alias_refresh_tasks.lock().await;
                for (_, task) in alias_tasks.drain() {
                    task.abort();
                }
            }
            if let Some(task) = self.catalog_refresh_task.lock().await.take() {
                task.abort();
            }
            if had_ads {
                if let Err(error) = publish_model_catalog(
                    &self.transport,
                    &self.identity,
                    &self.loaded,
                    &self.installed,
                    &self.refresh_tasks,
                    &self.catalog_publication,
                    &self.catalog_provider_announced,
                )
                .await
                {
                    if !error.is::<ProviderDiscoveryUnsupported>() {
                        warn!(%error, "model catalog withdrawal publication failed");
                    }
                }
            }
            return Ok(());
        }

        let is_allowed = |model_id: &str| {
            normalized_allowed
                .as_ref()
                .is_none_or(|set| set.contains(model_id))
        };

        // Stop advertising any loaded or installed models not in the approved set.
        let mut withdrew_any = false;
        {
            let loaded_map = self.loaded.read().await;
            let mut tasks = self.refresh_tasks.lock().await;
            let to_remove: Vec<ModelCid> = tasks
                .keys()
                .filter(|cid| {
                    loaded_map
                        .get(cid)
                        .is_none_or(|caps| !is_allowed(&caps.model_id))
                })
                .copied()
                .collect();
            for cid in to_remove {
                if let Some(task) = tasks.remove(&cid) {
                    task.abort();
                    withdrew_any = true;
                }
            }
        }
        {
            let mut alias_tasks = self.alias_refresh_tasks.lock().await;
            let to_remove: Vec<String> = alias_tasks
                .keys()
                .filter(|alias| !is_allowed(alias))
                .cloned()
                .collect();
            for alias in to_remove {
                if let Some(task) = alias_tasks.remove(&alias) {
                    task.abort();
                }
            }
        }

        let installed_snapshot: Vec<InstalledModel> = self
            .installed
            .read()
            .await
            .values()
            .filter(|installed| is_allowed(&installed.model_id))
            .cloned()
            .collect();
        for installed in installed_snapshot {
            let already_refreshing = self
                .alias_refresh_tasks
                .lock()
                .await
                .contains_key(&installed.model_id);
            if !already_refreshing {
                let sequence = {
                    let mut sequences = self.local_alias_sequences.lock().await;
                    next_local_sequence(&mut sequences, installed.model_id.clone())?
                };
                let alias_record = AliasRecord::new(
                    &installed.model_id,
                    installed.model_cid,
                    &installed.format,
                    installed.size_bytes,
                    sequence,
                )?;
                self.publish_alias(alias_record).await?;
                self.start_installed_alias_refresh(&installed).await?;
            }
        }

        // A model over the fit limit gets no model advertisement here, so
        // it must not count as "published" below. (Its alias record is
        // unchanged.)
        let unfit = self.local_unfit_cids().await;
        let loaded_snapshot: Vec<ModelCapabilities> = self
            .loaded
            .read()
            .await
            .values()
            .filter(|caps| is_allowed(&caps.model_id) && !unfit.contains(&caps.model_cid))
            .cloned()
            .collect();
        let mut published_any = false;
        for mut caps in loaded_snapshot {
            let already_advertising = self
                .refresh_tasks
                .lock()
                .await
                .contains_key(&caps.model_cid);
            if !already_advertising {
                caps.advertised_at = unix_ms_now();
                caps.valid_until = caps.advertised_at + ADVERTISEMENT_TTL.as_millis() as u64;
                self.advertise_loaded_inner(caps).await?;
                published_any = true;
            }
        }
        if withdrew_any && !published_any {
            self.refresh_network_catalog().await;
        }
        Ok(())
    }

    /// Test-only override for the connection-triggered re-announcement rate
    /// limit, mirroring [`Self::with_refresh_interval`].
    #[cfg(test)]
    pub fn with_peer_connect_republish_interval(mut self, interval: Duration) -> Self {
        self.peer_connect_republish_interval = interval;
        self
    }

    /// Re-publish every record this node already refreshes on its timer — its
    /// signed alias records, content-provider records, loaded-model
    /// advertisements, and signed catalog entry — so a hub that just learned
    /// of this node does not have to wait for the next `TTL_REFRESH_INTERVAL`
    /// tick.
    ///
    /// Callers of this function get at most one pass per
    /// [`PEER_CONNECT_REPUBLISH_INTERVAL`], regardless of how many peers
    /// connect; callers that arrive inside the window return immediately.
    /// (The [`PeerRepublisher::callback`] worker keeps its own spacing and
    /// calls the pass directly.)
    pub async fn republish_advertisements(&self) {
        if !self.dht_publish_permitted() || !self.has_active_publications().await {
            return;
        }
        let now = tokio::time::Instant::now();
        {
            let mut last = self.last_peer_connect_republish.lock().await;
            if last.is_some_and(|at| now.duration_since(at) < self.peer_connect_republish_interval)
            {
                return;
            }
            *last = Some(now);
        }
        self.republish_advertisements_now().await;
    }

    /// True when any periodic publication task is active: an alias,
    /// content-provider, or loaded-model advertisement refresh task, or the
    /// catalog refresh task.
    async fn has_active_publications(&self) -> bool {
        if !self.alias_refresh_tasks.lock().await.is_empty() {
            return true;
        }
        if !self.provider_refresh_tasks.lock().await.is_empty() {
            return true;
        }
        if !self.refresh_tasks.lock().await.is_empty() {
            return true;
        }
        self.catalog_refresh_task.lock().await.is_some()
    }

    async fn republish_advertisements_now(&self) -> bool {
        if !self.dht_publish_permitted() {
            return false;
        }
        let mut published_any = false;
        // Aliases currently refreshed on the timer.
        let aliases = self
            .alias_refresh_tasks
            .lock()
            .await
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for alias in aliases {
            // Re-check the publication gates right before this record is
            // signed, and never hold a registry map guard across the put.
            if !self.is_model_dht_publishable(&alias) {
                continue;
            }
            let still_active = self.alias_refresh_tasks.lock().await.contains_key(&alias);
            if !still_active {
                continue;
            }
            let model = self.installed.read().await.get(&alias).cloned();
            let Some(model) = model else {
                continue;
            };
            published_any = true;
            refresh_signed_alias(
                self.transport.as_ref(),
                &self.identity,
                &self.local_alias_sequences,
                &alias,
                model.model_cid,
                &model.format,
                model.size_bytes,
            )
            .await;
        }

        // Content-provider records that the operator explicitly opted into.
        // These serve content and are gated separately from compute ads.
        let provider_cids = self
            .provider_refresh_tasks
            .lock()
            .await
            .keys()
            .copied()
            .collect::<Vec<_>>();
        let provider = match peer_id_from_ed25519_pubkey(&self.identity.verifying_key().to_bytes())
        {
            Ok(provider) => provider,
            Err(error) => {
                warn!(%error, "model registry: re-announcement provider id failed");
                return published_any;
            }
        };
        for cid in provider_cids {
            if !self.dht_publish_permitted() {
                break;
            }
            let still_active = self.provider_refresh_tasks.lock().await.contains_key(&cid);
            if !still_active {
                continue;
            }
            let model = self
                .installed
                .read()
                .await
                .values()
                .find(|model| model.model_cid == cid)
                .cloned();
            let Some(model) = model else {
                continue;
            };
            published_any = true;
            refresh_signed_provider(
                self.transport.as_ref(),
                &self.identity,
                &self.local_provider_sequences,
                cid,
                &model.format,
                model.size_bytes,
                provider,
            )
            .await;
        }

        // Loaded-model advertisements that are still on the refresh timer.
        // Paused models have no entry in `refresh_tasks` and stay paused.
        let advertised_cids = self
            .refresh_tasks
            .lock()
            .await
            .keys()
            .copied()
            .collect::<Vec<_>>();
        for cid in advertised_cids {
            if !self.dht_publish_permitted() {
                break;
            }
            let caps = self.loaded.read().await.get(&cid).cloned();
            let Some(caps) = caps else {
                continue;
            };
            if !self.is_model_dht_publishable(&caps.model_id) {
                continue;
            }
            let still_active = self.refresh_tasks.lock().await.contains_key(&cid);
            if !still_active {
                continue;
            }
            published_any = true;
            refresh_signed_advertisement(self.transport.as_ref(), &self.identity, &caps).await;
        }

        // Signed catalog entry: mirror the periodic catalog refresh task,
        // which publishes the signed catalog (with an empty model list when
        // every loaded advertisement is paused or withdrawn) on each
        // CATALOG_REFRESH_INTERVAL tick. Publish only while that task is
        // running, so the connect-triggered pass does exactly what the timer
        // does and no more.
        let catalog_timer_running = self.catalog_refresh_task.lock().await.is_some();
        if !self.dht_publish_permitted() || !catalog_timer_running {
            return published_any;
        }
        published_any = true;
        if let Err(error) = publish_model_catalog(
            &self.transport,
            &self.identity,
            &self.loaded,
            &self.installed,
            &self.refresh_tasks,
            &self.catalog_publication,
            &self.catalog_provider_announced,
        )
        .await
        {
            if !error.is::<ProviderDiscoveryUnsupported>() {
                warn!(%error, "model registry: catalog re-announcement failed");
            }
        }
        published_any
    }

    /// Mark `caps.model_cid` as loaded and start advertising. Returns
    /// when the first publish has completed (so a caller that turns
    /// around and immediately queries the DHT won't race the first put).
    ///
    /// Calling twice for the same `model_cid` replaces the existing
    /// advertisement and restarts the refresh task — fine, since the
    /// new advertisement supersedes the old one anyway.
    pub async fn advertise_loaded(&self, caps: ModelCapabilities) -> Result<()> {
        let _gate = self.dht_publish_gate.lock().await;
        self.advertise_loaded_inner(caps).await
    }

    async fn advertise_loaded_inner(&self, caps: ModelCapabilities) -> Result<()> {
        if self
            .installed
            .read()
            .await
            .get(&caps.model_id)
            .is_some_and(|installed| installed.model_cid != caps.model_cid)
        {
            bail!(
                "loaded model alias '{}' conflicts with installed content",
                caps.model_id
            );
        }
        let cid = caps.model_cid;

        // A model file larger than the fit limit stays loaded (the local API
        // still lists it and local requests still run it) but is not offered
        // to the network: no advertisement, and the network catalogs leave it
        // out.
        let unfit_reason = self.local_unfit_reason(&cid).await;
        if !self.is_model_dht_publishable(&caps.model_id) || unfit_reason.is_some() {
            let mut loaded = self.loaded.write().await;
            let newly_loaded = loaded.insert(cid, caps).is_none();
            drop(loaded);
            // Say why once, when the model is first loaded, so the owner can
            // see why a model is not shared.
            if let (true, Some(reason)) = (newly_loaded, unfit_reason) {
                tracing::info!(%reason, "not offering this model to the network");
            }
            return Ok(());
        }

        // 1. Sign + publish the initial advertisement.
        let ad = SignedModelAdvertisement::sign(caps.clone(), &self.identity)?;
        let key = cid.dht_key();
        let value = ad.encode()?;
        self.transport
            .put_record(key.clone(), value)
            .await
            .context("initial advertisement put_record")?;

        // 2. Update the in-memory loaded set.
        {
            let mut loaded = self.loaded.write().await;
            loaded.insert(cid, caps.clone());
        }

        // 3. Spawn (or replace) the refresh task. The task owns clones
        //    of the bits it needs — registry doesn't have to live as
        //    long as the task.
        let transport = Arc::clone(&self.transport);
        let identity = self.identity.clone();
        let interval = self.refresh_interval;
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                // Re-sign with a fresh `advertised_at` so consumers see
                // refresh-rate freshness even if the wire payload is
                // otherwise unchanged.
                refresh_signed_advertisement(transport.as_ref(), &identity, &caps).await;
            }
        });

        let mut tasks = self.refresh_tasks.lock().await;
        if let Some(prev) = tasks.insert(cid, task) {
            prev.abort();
        }
        drop(tasks);
        // The fit limit can arrive while the first publish is in flight.
        if self.local_unfit_reason(&cid).await.is_some() {
            if let Some(task) = self.refresh_tasks.lock().await.remove(&cid) {
                task.abort();
            }
        }
        self.refresh_network_catalog().await;
        Ok(())
    }

    /// Tell the registry how much memory this computer has for one model.
    ///
    /// Only a node that runs every model by itself calls this: no slice
    /// quorum, no RPC offload and no manual split. On those nodes a model
    /// file larger than `limit_bytes` is not offered to the network: its
    /// advertisement is paused, the catalogs leave it out and inbound relay
    /// jobs for it are refused. The model stays in the loaded set and the
    /// owner's own local requests run exactly as before.
    /// `0` turns the check off and resumes the paused advertisements.
    pub async fn set_local_fit_limit(&self, limit_bytes: u64) {
        let before = self.local_unfit_cids().await;
        self.local_fit_limit_bytes
            .store(limit_bytes, std::sync::atomic::Ordering::Release);
        let after = self.local_unfit_cids().await;
        for cid in after.difference(&before) {
            if let Some(reason) = self.local_unfit_reason(cid).await {
                tracing::info!(%reason, "not offering this model to the network");
            }
            if let Err(error) = self.set_network_advertisement(cid, false).await {
                warn!(%error, "could not pause the advertisement of a model that does not fit");
            }
        }
        for cid in before.difference(&after) {
            if let Err(error) = self.set_network_advertisement(cid, true).await {
                warn!(%error, "could not resume the advertisement of a model that now fits");
            }
        }
        if before != after {
            {
                let _gate = self.dht_publish_gate.lock().await;
                if self.dht_publish_permitted() {
                    self.refresh_network_catalog().await;
                }
            }
            self.request_public_catalog_refresh();
        }
    }

    /// Why the fit limit keeps `model_cid` off the network, or `None` when
    /// the limit does not apply to it: the model fits, or the limit or the
    /// model's size is not known. (`None` does not mean the model is offered;
    /// sharing can be off for other reasons.) The answer is computed from the
    /// installed size each time, so it cannot go stale.
    pub async fn local_unfit_reason(&self, model_cid: &ModelCid) -> Option<String> {
        let limit = self
            .local_fit_limit_bytes
            .load(std::sync::atomic::Ordering::Acquire);
        if limit == 0 {
            return None;
        }
        let installed = self.installed.read().await;
        let model = installed
            .values()
            .find(|model| model.model_cid == *model_cid)?;
        (model.size_bytes > limit)
            .then(|| local_unfit_message(&model.model_id, model.size_bytes, limit))
    }

    /// The loaded models that [`Self::local_unfit_reason`] refuses.
    async fn local_unfit_cids(&self) -> std::collections::HashSet<ModelCid> {
        let limit = self
            .local_fit_limit_bytes
            .load(std::sync::atomic::Ordering::Acquire);
        if limit == 0 {
            return std::collections::HashSet::new();
        }
        let loaded: std::collections::HashSet<ModelCid> =
            self.loaded.read().await.keys().copied().collect();
        self.installed
            .read()
            .await
            .values()
            .filter(|model| model.size_bytes > limit && loaded.contains(&model.model_cid))
            .map(|model| model.model_cid)
            .collect()
    }

    /// Pause or resume the network advertisement of a loaded model while
    /// keeping it in the local loaded set, so this node still routes local
    /// requests to it. Used by slice-quorum clusters (a model is offered to
    /// the network only while all of its slices are online) and by
    /// [`Self::set_local_fit_limit`].
    ///
    /// Pausing stops the refresh task and excludes the model from the next
    /// catalog publication. Existing records lapse within [`ADVERTISEMENT_TTL`].
    /// Resuming republishes at once, unless publication is off, the model is
    /// not approved for it, or it is over the fit limit.
    /// Unknown CIDs are ignored.
    pub async fn set_network_advertisement(
        &self,
        model_cid: &ModelCid,
        advertised: bool,
    ) -> Result<()> {
        if advertised {
            if !self.dht_publish_enabled() {
                return Ok(());
            }
            let running = self.refresh_tasks.lock().await.contains_key(model_cid);
            if running {
                return Ok(());
            }
            let caps = self.loaded.read().await.get(model_cid).cloned();
            match caps {
                Some(mut caps) => {
                    // A long pause may have outlived the original validity.
                    caps.advertised_at = unix_ms_now();
                    caps.valid_until = caps.advertised_at + ADVERTISEMENT_TTL.as_millis() as u64;
                    self.advertise_loaded(caps).await
                }
                None => Ok(()),
            }
        } else {
            if let Some(task) = self.refresh_tasks.lock().await.remove(model_cid) {
                task.abort();
            }
            Ok(())
        }
    }

    /// Stop advertising `model_cid`. Cancels the refresh task and drops
    /// the entry from the loaded set.
    ///
    /// We deliberately do **not** publish a "tombstone" record: the
    /// existing advertisement will expire from the DHT on its own, and
    /// other peers will see `valid_until` slip into the past long
    /// before the libp2p TTL fires. A signed-withdrawal record may
    /// arrive in a later milestone if "phantom serving node" complaints
    /// turn out to be a real UX problem.
    pub async fn withdraw(&self, model_cid: &ModelCid) -> Result<()> {
        {
            let mut loaded = self.loaded.write().await;
            loaded.remove(model_cid);
        }
        let mut tasks = self.refresh_tasks.lock().await;
        let was_advertised = tasks.remove(model_cid).map(|task| task.abort()).is_some();
        drop(tasks);
        if was_advertised && self.dht_publish_enabled() {
            self.refresh_network_catalog().await;
        }
        Ok(())
    }

    /// All locally loaded models. Used by `/api/tags`. Returns a snapshot
    /// (clone) so the caller doesn't hold the read lock across an await.
    pub fn local_models(&self) -> Vec<ModelCapabilities> {
        // Read lock is held briefly; the registry is structured so this
        // never contends with a refresh task (which only ever writes its
        // own model under the write lock during advertise/withdraw).
        match self.loaded.try_read() {
            Ok(guard) => guard.values().cloned().collect(),
            Err(_) => {
                // A write is in flight — load/unload is rare, so a
                // momentary empty snapshot is acceptable. The caller
                // will see updated state on the next call.
                Vec::new()
            }
        }
    }

    /// Async variant of [`Self::local_models`] that waits for the read
    /// lock rather than returning an empty snapshot. Preferred from
    /// async code paths.
    pub async fn local_models_async(&self) -> Vec<ModelCapabilities> {
        self.loaded.read().await.values().cloned().collect()
    }

    /// Snapshot of content that has been verified and installed locally. This
    /// list is independent of [`Self::local_models`]: a consume-only node may
    /// expose these entries from `/api/tags` without advertising an inference
    /// worker. Results are deterministic by alias then CID.
    pub fn local_installed(&self) -> Vec<InstalledModel> {
        let Ok(installed) = self.installed.try_read() else {
            return Vec::new();
        };
        let mut records = installed.values().cloned().collect::<Vec<_>>();
        records.sort_by(|left, right| {
            left.model_id
                .cmp(&right.model_id)
                .then_with(|| left.model_cid.0.cmp(&right.model_cid.0))
        });
        records
    }

    /// Async variant of [`Self::local_installed`] that waits for the read lock.
    pub async fn local_installed_async(&self) -> Vec<InstalledModel> {
        let mut records = self
            .installed
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        records.sort_by(|left, right| {
            left.model_id
                .cmp(&right.model_id)
                .then_with(|| left.model_cid.0.cmp(&right.model_cid.0))
        });
        records
    }

    /// Resolve a request-facing alias to the exact immutable content CID.
    /// Direct CIDs and locally verified aliases take precedence; otherwise a
    /// signed network alias must resolve without publisher conflict. This API
    /// deliberately does not synthesize the legacy name-hash placeholder.
    pub async fn resolve_model_cid(&self, model: &str) -> Result<Option<ModelCid>> {
        if let Ok(cid) = ModelCid::from_hex(model) {
            return Ok(Some(cid));
        }
        let normalized = normalize_model_alias(model)?;
        // Check cached exact and `:latest` aliases before issuing any live DHT
        // lookup. Ollama-style HTTP routing strips `:latest`, whereas peers
        // frequently advertise `<model>:latest`; checking both caches first
        // avoids a ~4s WAN DHT miss on every repeat turn to a cached peer model
        // while preserving exact-name precedence and signed alias verification.
        if let Some(cid) = self.resolve_cached_normalized_alias_cid(&normalized).await {
            return Ok(Some(cid));
        }
        let with_latest = (!normalized.contains(':')).then(|| format!("{normalized}:latest"));
        if let Some(ref tagged) = with_latest {
            if let Some(cid) = self.resolve_cached_normalized_alias_cid(tagged).await {
                return Ok(Some(cid));
            }
        }
        if let Some(cid) = self.resolve_normalized_alias_cid(&normalized).await? {
            return Ok(Some(cid));
        }
        if let Some(ref tagged) = with_latest {
            if let Some(cid) = self.resolve_normalized_alias_cid(tagged).await? {
                return Ok(Some(cid));
            }
        }
        Ok(None)
    }

    async fn resolve_normalized_alias_cid(&self, normalized: &str) -> Result<Option<ModelCid>> {
        if let Some(cid) = self.resolve_cached_normalized_alias_cid(normalized).await {
            return Ok(Some(cid));
        }
        let resolved = self.resolve_alias_cid(normalized).await?;
        if let Some(cid) = resolved {
            let mut cache = self.alias_cid_cache.write().await;
            if cache.len() >= 256 {
                cache.retain(|_, (_, at)| at.elapsed() < CATALOG_REFRESH_INTERVAL);
                if cache.len() >= 256 {
                    cache.clear();
                }
            }
            cache.insert(normalized.to_string(), (cid, tokio::time::Instant::now()));
        }
        Ok(resolved)
    }

    /// Cache-only half of alias resolution. Public routing must never
    /// consult the primary swarm just to check for a private alternative.
    async fn resolve_cached_normalized_alias_cid(&self, normalized: &str) -> Option<ModelCid> {
        if let Some(installed) = self.installed.read().await.get(normalized) {
            return Some(installed.model_cid);
        }
        if let Some(caps) = self
            .loaded
            .read()
            .await
            .values()
            .find(|caps| caps.model_id == normalized)
        {
            return Some(caps.model_cid);
        }
        {
            let cache = self.alias_cid_cache.read().await;
            if let Some((cid, cached_at)) = cache.get(normalized) {
                if cached_at.elapsed() < CATALOG_REFRESH_INTERVAL {
                    return Some(*cid);
                }
            }
        }
        None
    }

    /// Import one GGUF into the verified content store and make it eligible
    /// for execution under its immutable SHA-256 CID.
    ///
    /// The source must resolve to a direct child of `source_root`; symlink
    /// escapes and nested paths are rejected. Bytes are streamed through the
    /// existing [`ArtifactStore`] verifier, then atomically hard-linked as
    /// `<verified_model_dir>/<cid>.gguf` so the worker can only open the exact
    /// content named in a signed manifest. The signed alias is published only
    /// after both publication steps succeed.
    #[allow(clippy::too_many_arguments)]
    pub async fn import_verified_gguf(
        &self,
        artifact_store: Arc<ArtifactStore>,
        source_root: PathBuf,
        source_path: PathBuf,
        verified_model_dir: PathBuf,
        alias: &str,
        context_length: u32,
        max_concurrent: u32,
        backend: &str,
    ) -> Result<ModelCapabilities> {
        let normalized_alias = normalize_model_alias(alias)?;
        let cache = self.gguf_hash_cache.clone();
        let (model_cid, size_bytes, embedding_only, supports_vision) =
            tokio::task::spawn_blocking(move || {
                let (cid, size) = import_gguf_bytes(
                    &artifact_store,
                    &source_root,
                    &source_path,
                    &verified_model_dir,
                    cache.as_deref(),
                )?;
                let path = verified_model_dir.join(format!("{}.gguf", cid.to_hex()));
                let embedding_only =
                    crate::shard_plan::inspect_gguf_embedding_only(&path).unwrap_or(false);
                let supports_vision = !embedding_only
                    && stage_companion_mmproj(&source_path, None, &verified_model_dir, &cid);
                Ok::<_, anyhow::Error>((cid, size, embedding_only, supports_vision))
            })
            .await
            .context("join verified GGUF import task")??;

        self.register_verified_alias(
            &normalized_alias,
            model_cid,
            size_bytes,
            context_length,
            max_concurrent,
            if embedding_only && backend == "llama.cpp" {
                LLAMA_CPP_EMBEDDING_BACKEND
            } else if supports_vision && backend == "llama.cpp" {
                LLAMA_CPP_VISION_BACKEND
            } else {
                backend
            },
        )
        .await
    }

    /// Import a verified local GGUF file (including nested LM Studio folders
    /// and Ollama content-addressed `sha256-*` blobs whose header starts with
    /// `GGUF`), verifying non-symlink containment inside `source_root`,
    /// hashing into `artifact_store`, and publishing the signed alias.
    #[allow(clippy::too_many_arguments)]
    pub async fn import_verified_gguf_file(
        &self,
        artifact_store: Arc<ArtifactStore>,
        source_root: PathBuf,
        source_path: PathBuf,
        mmproj_source: Option<PathBuf>,
        verified_model_dir: PathBuf,
        alias: &str,
        context_length: u32,
        max_concurrent: u32,
        backend: &str,
    ) -> Result<ModelCapabilities> {
        let normalized_alias = normalize_model_alias(alias)?;
        let cache = self.gguf_hash_cache.clone();
        let (model_cid, size_bytes, embedding_only, supports_vision) =
            tokio::task::spawn_blocking(move || {
                let (cid, size) = import_gguf_file_bytes(
                    &artifact_store,
                    &source_root,
                    &source_path,
                    &verified_model_dir,
                    cache.as_deref(),
                )?;
                let path = verified_model_dir.join(format!("{}.gguf", cid.to_hex()));
                let embedding_only =
                    crate::shard_plan::inspect_gguf_embedding_only(&path).unwrap_or(false);
                let supports_vision = !embedding_only
                    && stage_companion_mmproj(
                        &source_path,
                        mmproj_source.as_deref(),
                        &verified_model_dir,
                        &cid,
                    );
                Ok::<_, anyhow::Error>((cid, size, embedding_only, supports_vision))
            })
            .await
            .context("join verified GGUF file import task")??;

        self.register_verified_alias(
            &normalized_alias,
            model_cid,
            size_bytes,
            context_length,
            max_concurrent,
            if embedding_only && backend == "llama.cpp" {
                LLAMA_CPP_EMBEDDING_BACKEND
            } else if supports_vision && backend == "llama.cpp" {
                LLAMA_CPP_VISION_BACKEND
            } else {
                backend
            },
        )
        .await
    }

    /// Register a blob that a pull coordinator has already downloaded and
    /// committed through [`ArtifactStore::commit_staged_blob`]. The stored
    /// bytes are independently re-hashed before the worker-visible hard link,
    /// and signed alias are published.
    ///
    /// This is deliberately a content-only operation: it does not call
    /// [`Self::advertise_loaded`] and therefore cannot publish a
    /// [`SignedModelAdvertisement`] on a consume-only node.
    pub async fn register_verified_gguf_blob(
        &self,
        artifact_store: Arc<ArtifactStore>,
        verified_model_dir: PathBuf,
        alias: &str,
        model_cid: ModelCid,
        expected_size: u64,
    ) -> Result<InstalledModel> {
        let normalized_alias = normalize_model_alias(alias)?;
        let cid_hex = model_cid.to_hex();
        tokio::task::spawn_blocking(move || {
            let blob_id = BlobId::from_hex(&cid_hex).context("convert model CID to blob ID")?;
            let installed = artifact_store
                .get_blob(&blob_id)?
                .context("verified blob is not installed in the artifact store")?;
            if installed.size_bytes != expected_size {
                bail!(
                    "installed blob size mismatch: expected {expected_size}, got {}",
                    installed.size_bytes
                );
            }
            refuse_unusable_gguf(&installed.path)?;
            publish_worker_model_link(
                &installed.path,
                &verified_model_dir,
                model_cid,
                &blob_id,
                expected_size,
            )
        })
        .await
        .context("join verified blob registration task")??;

        self.register_installed_content(&normalized_alias, model_cid, "gguf", expected_size)
            .await
    }

    /// Test hook for sibling modules: record installed content of a given size.
    #[cfg(test)]
    pub(crate) async fn register_installed_content_for_tests(
        &self,
        alias: &str,
        model_cid: ModelCid,
        size_bytes: u64,
    ) -> Result<InstalledModel> {
        self.register_installed_content(alias, model_cid, "gguf", size_bytes)
            .await
    }

    /// Record verified local content, publish its signed alias, and return the
    /// local catalog entry. No inference or provider advertisement is emitted:
    /// only [`Self::advertise_loaded`] may publish under [`MODEL_KEY_PREFIX`],
    /// while content serving requires a separate explicit call to
    /// [`Self::publish_installed_content_provider`].
    async fn register_installed_content(
        &self,
        alias: &str,
        model_cid: ModelCid,
        format: &str,
        size_bytes: u64,
    ) -> Result<InstalledModel> {
        let _gate = self.dht_publish_gate.lock().await;
        let _registration = self.install_registration.lock().await;
        let normalized_alias = normalize_model_alias(alias)?;
        if let Some(existing) = self.installed.read().await.get(&normalized_alias) {
            if existing.model_cid != model_cid
                || existing.size_bytes != size_bytes
                || existing.format != format
            {
                bail!(
                    "alias '{}' is already bound to different installed content metadata (CID {}); refusing replacement with {}",
                    normalized_alias,
                    existing.model_cid.to_hex(),
                    model_cid.to_hex()
                );
            }
            return Ok(existing.clone());
        }
        if self.installed.read().await.values().any(|existing| {
            existing.model_cid == model_cid
                && (existing.size_bytes != size_bytes || existing.format != format)
        }) {
            bail!(
                "installed metadata conflicts with an existing record for CID {}",
                model_cid.to_hex()
            );
        }
        if let Some(existing) = self
            .loaded
            .read()
            .await
            .values()
            .find(|caps| caps.model_id == normalized_alias)
        {
            if existing.model_cid != model_cid {
                bail!(
                    "alias '{}' is already loaded from verified CID {}; refusing replacement with {}",
                    normalized_alias,
                    existing.model_cid.to_hex(),
                    model_cid.to_hex()
                );
            }
        }

        let installed_at = unix_ms_now().max(1);
        if model_cid.0.iter().all(|byte| *byte == 0) {
            bail!("installed content CID cannot be all zeroes");
        }
        if size_bytes == 0 || size_bytes > MAX_MODEL_SIZE_BYTES {
            bail!("installed content size is outside the supported range");
        }
        validate_capability_token(format, "content format")?;
        let publish_allowed = self.is_model_dht_publishable(&normalized_alias);
        if publish_allowed {
            {
                let tasks = self.alias_refresh_tasks.lock().await;
                if tasks.len() >= MAX_LOCAL_CONTENT_REFRESH_TASKS {
                    bail!(
                        "installed alias refresh task limit ({MAX_LOCAL_CONTENT_REFRESH_TASKS}) reached"
                    );
                }
            }
            let sequence = {
                let mut sequences = self.local_alias_sequences.lock().await;
                next_local_sequence(&mut sequences, normalized_alias.clone())?
            };
            let alias_record =
                AliasRecord::new(&normalized_alias, model_cid, format, size_bytes, sequence)?;

            self.publish_alias(alias_record).await?;
        }

        let installed = InstalledModel {
            model_id: normalized_alias.clone(),
            model_cid,
            format: format.to_string(),
            size_bytes,
            installed_at,
        };
        self.installed
            .write()
            .await
            .insert(normalized_alias, installed.clone());
        if publish_allowed {
            self.start_installed_alias_refresh(&installed).await?;
        }
        Ok(installed)
    }

    async fn start_installed_alias_refresh(&self, installed: &InstalledModel) -> Result<()> {
        let alias = installed.model_id.clone();
        let cid = installed.model_cid;
        let format = installed.format.clone();
        let size_bytes = installed.size_bytes;
        let transport = Arc::clone(&self.transport);
        let identity = self.identity.clone();
        let sequences = Arc::clone(&self.local_alias_sequences);
        let interval = self.refresh_interval;
        let alias_for_task = alias.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                if !refresh_signed_alias(
                    transport.as_ref(),
                    &identity,
                    &sequences,
                    &alias_for_task,
                    cid,
                    &format,
                    size_bytes,
                )
                .await
                {
                    break;
                }
            }
        });

        let mut tasks = self.alias_refresh_tasks.lock().await;
        if tasks.len() >= MAX_LOCAL_CONTENT_REFRESH_TASKS {
            task.abort();
            bail!("installed alias refresh task limit ({MAX_LOCAL_CONTENT_REFRESH_TASKS}) reached");
        }
        if let Some(previous) = tasks.insert(alias, task) {
            previous.abort();
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn register_verified_alias(
        &self,
        normalized_alias: &str,
        model_cid: ModelCid,
        size_bytes: u64,
        context_length: u32,
        max_concurrent: u32,
        backend: &str,
    ) -> Result<ModelCapabilities> {
        self.register_installed_content(normalized_alias, model_cid, "gguf", size_bytes)
            .await?;

        if let Some(existing) = self
            .loaded
            .read()
            .await
            .values()
            .find(|caps| caps.model_id == normalized_alias)
        {
            if existing.model_cid != model_cid {
                bail!(
                    "alias '{}' is already bound locally to verified CID {}; refusing replacement with {}",
                    normalized_alias,
                    existing.model_cid.to_hex(),
                    model_cid.to_hex()
                );
            }
            return Ok(existing.clone());
        }

        let caps = ModelCapabilities::now(
            normalized_alias,
            model_cid,
            "unknown",
            context_length,
            max_concurrent,
            backend,
        );
        self.advertise_loaded(caps.clone()).await?;
        Ok(caps)
    }

    /// Publish a signed human alias after the caller has verified and
    /// atomically installed the referenced content.
    pub async fn publish_alias(&self, record: AliasRecord) -> Result<()> {
        let alias_name = record.alias.clone();
        let key = alias_dht_key(&record.alias)?;
        let signed = SignedAliasRecord::sign(record, &self.identity)?;
        self.transport
            .put_record(key, signed.encode()?)
            .await
            .context("publish signed model alias")?;
        self.alias_cid_cache.write().await.remove(&alias_name);
        Ok(())
    }

    /// Explicitly opt one installed CID into content serving. Callers must only
    /// invoke this after the blob request handler is installed and reachable.
    /// Merely downloading or importing content never calls this method. A
    /// successful call starts (or replaces) the CID's periodic refresh task.
    pub async fn publish_installed_content_provider(&self, model_cid: &ModelCid) -> Result<()> {
        let _registration = self.install_registration.lock().await;
        let installed = self
            .installed
            .read()
            .await
            .values()
            .find(|record| record.model_cid == *model_cid)
            .cloned()
            .context("cannot publish provider claim for content that is not installed")?;

        {
            let mut tasks = self.provider_refresh_tasks.lock().await;
            if !tasks.contains_key(model_cid) && tasks.len() >= MAX_LOCAL_CONTENT_REFRESH_TASKS {
                bail!(
                    "content-provider refresh task limit ({MAX_LOCAL_CONTENT_REFRESH_TASKS}) reached"
                );
            }
            if let Some(previous) = tasks.remove(model_cid) {
                previous.abort();
            }
        }

        let provider = peer_id_from_ed25519_pubkey(&self.identity.verifying_key().to_bytes())?;
        let sequence = {
            let mut sequences = self.local_provider_sequences.lock().await;
            next_local_sequence(&mut sequences, *model_cid)?
        };
        let record = ContentProviderRecord::new(
            installed.model_cid,
            installed.size_bytes,
            installed.format.clone(),
            provider,
            sequence,
        )?;
        let key = content_provider_dht_key(&record.model_cid);
        let signed = SignedContentProviderRecord::sign(record, &self.identity)?;
        self.transport
            .put_record(key, signed.encode()?)
            .await
            .context("publish signed content-provider record")?;

        let transport = Arc::clone(&self.transport);
        let identity = self.identity.clone();
        let sequences = Arc::clone(&self.local_provider_sequences);
        let interval = self.refresh_interval;
        let cid = *model_cid;
        let format = installed.format;
        let size_bytes = installed.size_bytes;
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                if !refresh_signed_provider(
                    transport.as_ref(),
                    &identity,
                    &sequences,
                    cid,
                    &format,
                    size_bytes,
                    provider,
                )
                .await
                {
                    break;
                }
            }
        });

        self.provider_refresh_tasks
            .lock()
            .await
            .insert(*model_cid, task);
        Ok(())
    }

    /// Stop refreshing this node's content-provider claim without removing the
    /// installed catalog entry or affecting inference advertisements. The last
    /// signed claim remains harmlessly discoverable until its short TTL expires.
    pub async fn withdraw_content_provider(&self, model_cid: &ModelCid) -> Result<()> {
        let _registration = self.install_registration.lock().await;
        self.stop_content_provider_refresh(model_cid).await;
        Ok(())
    }

    async fn stop_content_provider_refresh(&self, model_cid: &ModelCid) {
        if let Some(task) = self.provider_refresh_tasks.lock().await.remove(model_cid) {
            task.abort();
        }
    }

    /// Remove one installed alias from the local catalog and stop its alias
    /// refresh. If it was the last alias for the CID, any provider refresh is
    /// also stopped; loaded inference state remains independently controlled by
    /// [`Self::withdraw`].
    pub async fn withdraw_installed_content(&self, alias: &str) -> Result<Option<InstalledModel>> {
        let normalized = normalize_model_alias(alias)?;
        let _registration = self.install_registration.lock().await;
        if let Some(task) = self.alias_refresh_tasks.lock().await.remove(&normalized) {
            task.abort();
        }
        let mut catalog = self.installed.write().await;
        let last_provider_cid = catalog.get(&normalized).and_then(|installed| {
            let alias_count = catalog
                .values()
                .filter(|candidate| candidate.model_cid == installed.model_cid)
                .count();
            (alias_count == 1).then_some(installed.model_cid)
        });
        if let Some(cid) = last_provider_cid {
            self.stop_content_provider_refresh(&cid).await;
        }
        let removed = catalog.remove(&normalized);
        Ok(removed)
    }

    /// Resolve every valid publisher candidate for an alias. Results are
    /// deterministic by publisher PeerId. Conflicting publishers remain
    /// visible to the caller; a publisher that emits two different records at
    /// the same sequence is rejected as equivocation.
    pub async fn resolve_alias(&self, alias: &str) -> Result<Vec<ResolvedAlias>> {
        let normalized = normalize_model_alias(alias)?;
        let raw_records = self
            .transport
            .get_record(alias_dht_key(&normalized)?)
            .await?;
        let now = unix_ms_now();
        let mut decoded_bytes = 0usize;
        let mut by_publisher: HashMap<[u8; 32], SignedAliasRecord> = HashMap::new();

        for (record_index, raw) in raw_records.into_iter().enumerate() {
            if record_index >= MAX_ALIAS_RECORDS_PER_QUERY {
                debug!(
                    alias = %normalized,
                    limit = MAX_ALIAS_RECORDS_PER_QUERY,
                    "registry: alias query record limit reached"
                );
                break;
            }
            if raw.len() > MAX_ALIAS_RECORD_BYTES {
                debug!(
                    alias = %normalized,
                    record_bytes = raw.len(),
                    "registry: drop oversized alias record"
                );
                continue;
            }
            let Some(next_decoded_bytes) = decoded_bytes.checked_add(raw.len()) else {
                debug!(alias = %normalized, "registry: alias query byte count overflow");
                break;
            };
            if next_decoded_bytes > MAX_ALIAS_DECODE_BYTES_PER_QUERY {
                debug!(
                    alias = %normalized,
                    limit = MAX_ALIAS_DECODE_BYTES_PER_QUERY,
                    "registry: alias query decode-byte limit reached"
                );
                break;
            }
            decoded_bytes = next_decoded_bytes;

            let signed = match SignedAliasRecord::decode_at(&raw, now) {
                Ok(record) if record.record.alias == normalized => record,
                Ok(_) => {
                    debug!(alias = %normalized, "registry: drop alias record for a different key");
                    continue;
                }
                Err(error) => {
                    debug!(alias = %normalized, %error, "registry: drop invalid alias record");
                    continue;
                }
            };

            match by_publisher.get(&signed.publisher_pubkey) {
                Some(current) if signed.record.sequence < current.record.sequence => continue,
                Some(current) if signed.record.sequence == current.record.sequence => {
                    if signed.record != current.record {
                        bail!(
                            "alias publisher equivocated at sequence {} for '{}'",
                            signed.record.sequence,
                            normalized
                        );
                    }
                    continue;
                }
                _ => {
                    by_publisher.insert(signed.publisher_pubkey, signed);
                }
            }
        }

        let _update = self.alias_replay_update.lock().await;
        let accepted = self.accepted_alias_records.read().await.clone();
        let new_state_count = by_publisher
            .keys()
            .filter(|pubkey| !accepted.contains_key(&(normalized.clone(), **pubkey)))
            .count();
        if accepted
            .len()
            .checked_add(new_state_count)
            .is_none_or(|count| count > MAX_TRACKED_ALIAS_RECORDS)
        {
            bail!(
                "alias replay state exceeds the {}-record limit",
                MAX_TRACKED_ALIAS_RECORDS
            );
        }

        let mut next_accepted = accepted;
        let mut state_changed = false;
        let mut resolved = Vec::with_capacity(by_publisher.len());
        for (pubkey, signed) in by_publisher {
            let sequence_key = (normalized.clone(), pubkey);
            let fingerprint = alias_record_fingerprint(&signed.record)?;
            if let Some(previous) = next_accepted.get(&sequence_key) {
                if signed.record.sequence < previous.sequence {
                    debug!(
                        alias = %normalized,
                        sequence = signed.record.sequence,
                        "registry: drop rolled-back alias sequence"
                    );
                    continue;
                }
                if signed.record.sequence == previous.sequence
                    && fingerprint != previous.fingerprint
                {
                    bail!(
                        "alias publisher equivocated at sequence {} for '{}'",
                        signed.record.sequence,
                        normalized
                    );
                }
            }

            let next = AcceptedAliasRecord {
                sequence: signed.record.sequence,
                fingerprint,
            };
            state_changed |= next_accepted.get(&sequence_key) != Some(&next);
            next_accepted.insert(sequence_key, next);
            resolved.push(ResolvedAlias {
                record: signed.record,
                publisher: peer_id_from_ed25519_pubkey(&pubkey)?,
            });
        }
        resolved.sort_by_key(|candidate| candidate.publisher.to_string());

        if state_changed {
            if let Some(path) = &self.alias_replay_state_path {
                let path = PathBuf::from(path.as_ref());
                let checkpoint = next_accepted.clone();
                tokio::task::spawn_blocking(move || write_alias_replay_state(&path, &checkpoint))
                    .await
                    .context("join alias replay-state checkpoint task")??;
            }
            *self.accepted_alias_records.write().await = next_accepted;
        }
        Ok(resolved)
    }

    /// Resolve an alias only when all valid publishers agree on the same
    /// immutable CID. Publisher disagreement is surfaced rather than resolved
    /// by DHT arrival order.
    pub async fn resolve_alias_cid(&self, alias: &str) -> Result<Option<ModelCid>> {
        let candidates = self.resolve_alias(alias).await?;
        let Some(first) = candidates.first() else {
            return Ok(None);
        };
        if candidates
            .iter()
            .any(|candidate| candidate.record.model_cid != first.record.model_cid)
        {
            let publishers = candidates
                .iter()
                .map(|candidate| candidate.publisher.to_string())
                .collect::<Vec<_>>()
                .join(",");
            bail!(
                "conflicting signed mappings for alias '{}'; publishers={publishers}",
                normalize_model_alias(alias)?
            );
        }
        Ok(Some(first.record.model_cid))
    }

    /// Find peers that claim they can transfer the exact bytes for
    /// `model_cid`. This reads only the content-provider namespace and never
    /// treats a provider as an inference worker.
    ///
    /// Invalid, expired, oversized, wrong-CID, and rolled-back records are
    /// discarded. Same-sequence conflicting records from one signing key are
    /// surfaced as equivocation. One newest candidate per provider is returned
    /// in deterministic PeerId order.
    pub async fn find_content_providers(
        &self,
        model_cid: &ModelCid,
    ) -> Result<Vec<ContentProviderCandidate>> {
        let raw_records = self
            .transport
            .get_record(content_provider_dht_key(model_cid))
            .await?;
        let now = unix_ms_now();
        let mut decoded_bytes = 0usize;
        let mut by_publisher: HashMap<[u8; 32], SignedContentProviderRecord> = HashMap::new();

        for (record_index, raw) in raw_records.into_iter().enumerate() {
            if record_index >= MAX_CONTENT_PROVIDER_RECORDS_PER_QUERY {
                debug!(
                    cid = %model_cid.to_hex(),
                    limit = MAX_CONTENT_PROVIDER_RECORDS_PER_QUERY,
                    "registry: content-provider query record limit reached"
                );
                break;
            }
            if raw.len() > MAX_CONTENT_PROVIDER_RECORD_BYTES {
                debug!(
                    cid = %model_cid.to_hex(),
                    record_bytes = raw.len(),
                    "registry: drop oversized content-provider record"
                );
                continue;
            }
            let Some(next_decoded_bytes) = decoded_bytes.checked_add(raw.len()) else {
                debug!(cid = %model_cid.to_hex(), "registry: provider query byte count overflow");
                break;
            };
            if next_decoded_bytes > MAX_CONTENT_PROVIDER_DECODE_BYTES_PER_QUERY {
                debug!(
                    cid = %model_cid.to_hex(),
                    limit = MAX_CONTENT_PROVIDER_DECODE_BYTES_PER_QUERY,
                    "registry: provider query decode-byte limit reached"
                );
                break;
            }
            decoded_bytes = next_decoded_bytes;

            let signed = match SignedContentProviderRecord::decode_at(&raw, now) {
                Ok(record) if record.record.model_cid == *model_cid => record,
                Ok(_) => {
                    debug!(
                        cid = %model_cid.to_hex(),
                        "registry: drop content-provider record stored under the wrong CID key"
                    );
                    continue;
                }
                Err(error) => {
                    debug!(
                        cid = %model_cid.to_hex(),
                        %error,
                        "registry: drop invalid content-provider record"
                    );
                    continue;
                }
            };

            match by_publisher.get(&signed.provider_pubkey) {
                Some(current) if signed.record.sequence < current.record.sequence => continue,
                Some(current) if signed.record.sequence == current.record.sequence => {
                    if signed.record != current.record {
                        bail!(
                            "content provider equivocated at sequence {} for CID {}",
                            signed.record.sequence,
                            model_cid.to_hex()
                        );
                    }
                    continue;
                }
                _ => {
                    by_publisher.insert(signed.provider_pubkey, signed);
                }
            }
        }

        let mut accepted = self.accepted_content_provider_records.write().await;
        let new_state_count = by_publisher
            .keys()
            .filter(|pubkey| !accepted.contains_key(&(*model_cid, **pubkey)))
            .count();
        if accepted
            .len()
            .checked_add(new_state_count)
            .is_none_or(|count| count > MAX_TRACKED_CONTENT_PROVIDER_RECORDS)
        {
            bail!(
                "content-provider replay state exceeds the {}-record limit",
                MAX_TRACKED_CONTENT_PROVIDER_RECORDS
            );
        }
        let mut candidates = Vec::with_capacity(by_publisher.len());
        for (pubkey, signed) in by_publisher {
            let fingerprint = content_provider_record_fingerprint(&signed.record)?;
            let state_key = (*model_cid, pubkey);
            if let Some(previous) = accepted.get(&state_key) {
                if signed.record.sequence < previous.sequence {
                    debug!(
                        cid = %model_cid.to_hex(),
                        sequence = signed.record.sequence,
                        "registry: drop rolled-back content-provider sequence"
                    );
                    continue;
                }
                if signed.record.sequence == previous.sequence
                    && fingerprint != previous.fingerprint
                {
                    bail!(
                        "content provider equivocated at sequence {} for CID {}",
                        signed.record.sequence,
                        model_cid.to_hex()
                    );
                }
            }

            accepted.insert(
                state_key,
                AcceptedContentProviderRecord {
                    sequence: signed.record.sequence,
                    fingerprint,
                },
            );
            candidates.push(ContentProviderCandidate {
                provider: peer_id_from_ed25519_pubkey(&pubkey)?,
                record: signed.record,
            });
        }
        candidates.sort_by_key(|candidate| candidate.provider.to_string());
        Ok(candidates)
    }

    /// Return still-valid, locally cached signed advertisements only. In
    /// particular, this never starts a stale-while-revalidate catalog sweep
    /// or queries the model key on the primary DHT.
    async fn cached_peers_for_model(
        &self,
        model_cid: &ModelCid,
    ) -> Vec<(PeerId, ModelCapabilities)> {
        let mut peers = self.cached_network_offers().await;
        peers.retain(|(_, caps)| caps.model_cid == *model_cid);
        let mut seen: HashSet<_> = peers.iter().map(|(peer, _)| *peer).collect();
        let now = unix_ms_now();
        let cache = self.model_peers_cache.read().await;
        if let Some((cached, cached_at)) = cache.get(model_cid) {
            if cached_at.elapsed() < CATALOG_REFRESH_INTERVAL {
                peers.extend(
                    cached
                        .iter()
                        .filter(|(peer, caps)| caps.validate_at(now).is_ok() && seen.insert(*peer))
                        .cloned(),
                );
            }
        }
        peers.sort_by_key(|(peer, _)| *peer);
        peers
    }

    /// Find only cached peers for a model or alias. Prefer exact immutable
    /// CIDs and existing local/verified alias mappings; signed cached model
    /// offers may also establish an unambiguous alias when no such mapping
    /// has been resolved yet. No persistent transport calls are made.
    pub(crate) async fn cached_peers_by_model_id(
        &self,
        model_id: &str,
    ) -> Result<Vec<(PeerId, ModelCapabilities)>> {
        if let Ok(cid) = ModelCid::from_hex(model_id) {
            return Ok(self.cached_peers_for_model(&cid).await);
        }
        let normalized = normalize_model_alias(model_id)?;
        let mut aliases = vec![normalized.clone()];
        if !normalized.contains(':') {
            aliases.push(format!("{normalized}:latest"));
        }
        let catalog = self.cached_network_offers().await;
        for alias in aliases {
            if let Some(cid) = self.resolve_cached_normalized_alias_cid(&alias).await {
                return Ok(self.cached_peers_for_model(&cid).await);
            }
            let mut cids: HashSet<_> = catalog
                .iter()
                .filter(|(_, caps)| caps.model_id == alias)
                .map(|(_, caps)| caps.model_cid)
                .collect();
            let now = unix_ms_now();
            {
                let cache = self.model_peers_cache.read().await;
                for (cid, (peers, cached_at)) in cache.iter() {
                    if cached_at.elapsed() < CATALOG_REFRESH_INTERVAL
                        && peers.iter().any(|(_, caps)| {
                            caps.model_id == alias && caps.validate_at(now).is_ok()
                        })
                    {
                        cids.insert(*cid);
                    }
                }
            }
            if cids.len() > 1 {
                bail!("conflicting cached signed mappings for alias '{alias}'");
            }
            if let Some(cid) = cids.into_iter().next() {
                return Ok(self.cached_peers_for_model(&cid).await);
            }
        }
        Ok(Vec::new())
    }

    /// Find peers advertising `model_cid` on the DHT. Returns one entry
    /// per valid, verified advertisement. Invalid signatures and
    /// unsupported schema versions are dropped silently (logged at
    /// `debug`).
    ///
    /// The `PeerId` is derived from the embedded Ed25519 pubkey — same
    /// derivation libp2p uses, so the returned `PeerId` is dial-able by
    /// any phase-net consumer.
    pub async fn find_peers_for_model(
        &self,
        model_cid: &ModelCid,
    ) -> Result<Vec<(PeerId, ModelCapabilities)>> {
        let lookup_cached = |cache: &NetworkCatalogCache| -> Vec<(PeerId, ModelCapabilities)> {
            let now = unix_ms_now();
            let mut candidates = cache
                .models
                .iter()
                .filter(|entry| {
                    entry.expires_at > now
                        && entry.model.caps.model_cid == *model_cid
                        && entry.model.caps.validate_at(now).is_ok()
                })
                .map(|entry| (entry.publisher, entry.model.caps.clone()))
                .collect::<Vec<_>>();
            // Preserve each publisher's own backend/precision/capacity claims
            // for routing and redundant-verification eligibility. The merged
            // model-list display summary is not a peer capability record.
            candidates.sort_by_key(|(peer, _)| *peer);
            candidates
        };
        let needs_catalog_refresh = {
            let cache = self.network_catalog.read().await;
            let candidates = lookup_cached(&cache);
            let due = cache
                .refreshed
                .is_none_or(|at| at.elapsed() >= CATALOG_REFRESH_INTERVAL);
            if !candidates.is_empty() {
                // Stale-while-revalidate: serve still-valid cached entries
                // immediately and refresh in the background instead of
                // blocking (or, worse, cancelling the sweep on a timeout).
                drop(cache);
                if due {
                    self.spawn_background_catalog_refresh();
                }
                return Ok(candidates);
            }
            due
        };
        // Check short-TTL verified single-key peer cache before hitting WAN DHT.
        {
            let now = unix_ms_now();
            let cache = self.model_peers_cache.read().await;
            if let Some((cached, cached_at)) = cache.get(model_cid) {
                if cached_at.elapsed() < CATALOG_REFRESH_INTERVAL {
                    let valid: Vec<_> = cached
                        .iter()
                        .filter(|(_, caps)| caps.validate_at(now).is_ok())
                        .cloned()
                        .collect();
                    if !valid.is_empty() {
                        return Ok(valid);
                    }
                }
            }
        }
        // Bound opportunistic multi-peer catalog refresh tightly so a slow or
        // unreachable peer never stalls live `/api/chat` routing for 8 seconds.
        if needs_catalog_refresh {
            // No valid cached entry yet: kick off (or join) a single-flight
            // background sweep and wait for it, bounded. The wait times out
            // without cancelling the sweep, which keeps running in its own
            // task and fills the catalog for later requests.
            self.spawn_background_catalog_refresh();
            let _ = tokio::time::timeout(
                Duration::from_millis(1500),
                self.catalog_sweep.clone().lock_owned(),
            )
            .await;
            let cache = self.network_catalog.read().await;
            let candidates = lookup_cached(&cache);
            if !candidates.is_empty() {
                return Ok(candidates);
            }
        }
        let key = model_cid.dht_key();
        let raw_records = self.transport.get_record(key).await?;
        let mut decoded_bytes = 0usize;
        let mut out =
            Vec::with_capacity(raw_records.len().min(MAX_ADVERTISEMENT_RECORDS_PER_QUERY));
        let now = unix_ms_now();
        for (record_index, record) in raw_records.into_iter().enumerate() {
            if record_index >= MAX_ADVERTISEMENT_RECORDS_PER_QUERY {
                debug!(
                    cid = %model_cid.to_hex(),
                    limit = MAX_ADVERTISEMENT_RECORDS_PER_QUERY,
                    "registry: model query record limit reached"
                );
                break;
            }
            if record.len() > MAX_ADVERTISEMENT_RECORD_BYTES {
                debug!(
                    cid = %model_cid.to_hex(),
                    record_bytes = record.len(),
                    "registry: drop oversized model advertisement"
                );
                continue;
            }
            let Some(next_decoded_bytes) = decoded_bytes.checked_add(record.len()) else {
                debug!(cid = %model_cid.to_hex(), "registry: model query byte count overflow");
                break;
            };
            if next_decoded_bytes > MAX_ADVERTISEMENT_DECODE_BYTES_PER_QUERY {
                debug!(
                    cid = %model_cid.to_hex(),
                    limit = MAX_ADVERTISEMENT_DECODE_BYTES_PER_QUERY,
                    "registry: model query decode-byte limit reached"
                );
                break;
            }
            decoded_bytes = next_decoded_bytes;

            match SignedModelAdvertisement::decode_at(&record, now) {
                Ok(ad) if ad.caps.model_cid != *model_cid => {
                    debug!(
                        queried_cid = %model_cid.to_hex(),
                        advertised_cid = %ad.caps.model_cid.to_hex(),
                        "registry: drop advertisement stored under the wrong CID key"
                    );
                }
                Ok(ad) => match peer_id_from_ed25519_pubkey(&ad.pubkey) {
                    Ok(peer_id) => out.push((peer_id, ad.caps)),
                    Err(e) => {
                        debug!("registry: drop record with bad pubkey: {e}");
                    }
                },
                Err(e) => {
                    debug!("registry: drop unverifiable record: {e}");
                }
            }
        }
        if !out.is_empty() {
            let mut cache = self.model_peers_cache.write().await;
            if cache.len() >= 256 {
                cache.retain(|_, (_, at)| at.elapsed() < CATALOG_REFRESH_INTERVAL);
                if cache.len() >= 256 {
                    cache.clear();
                }
            }
            cache.insert(*model_cid, (out.clone(), tokio::time::Instant::now()));
        }
        Ok(out)
    }

    /// Lookup by human-readable `model_id` rather than CID. The router
    /// uses this on `/api/chat` because Ollama clients name models by
    /// string, not by hash.
    ///
    /// Resolution order is a direct CID, local verified state, then the signed
    /// network alias index. A signed conflict is returned as an error; there is
    /// no name-derived production fallback.
    pub async fn find_peers_by_model_id(
        &self,
        model_id: &str,
    ) -> Result<Vec<(PeerId, ModelCapabilities)>> {
        let Some(cid) = self.resolve_model_cid(model_id).await? else {
            debug!(model = %model_id, "registry: no verified local or signed alias mapping");
            return Ok(Vec::new());
        };
        self.find_peers_for_model(&cid).await
    }
}

const MAX_GGUF_HASH_CACHE_ENTRIES: usize = 4096;
const MAX_GGUF_HASH_CACHE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct GgufFileStamp {
    file_size: u64,
    read_only: bool,
    mtime_secs: i64,
    mtime_nanos: u32,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    // Detect byte changes even if the original mtime is restored.
    #[cfg(unix)]
    ctime_secs: i64,
    #[cfg(unix)]
    ctime_nanos: i64,
    #[cfg(windows)]
    creation_time: u64,
}

impl GgufFileStamp {
    fn from_metadata(metadata: &fs::Metadata) -> Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;

        if !metadata.file_type().is_file() {
            bail!("expected a regular file; symlinks are not accepted");
        }
        let (mtime_secs, mtime_nanos) = match metadata.modified()?.duration_since(UNIX_EPOCH) {
            Ok(time) => (i64::try_from(time.as_secs())?, time.subsec_nanos()),
            Err(error) => {
                let time = error.duration();
                let seconds = i64::try_from(time.as_secs())?;
                match time.subsec_nanos() {
                    0 => (-seconds, 0),
                    nanos => (-seconds - 1, 1_000_000_000 - nanos),
                }
            }
        };
        Ok(Self {
            file_size: metadata.len(),
            read_only: metadata.permissions().readonly(),
            mtime_secs,
            mtime_nanos,
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(unix)]
            ctime_secs: metadata.ctime(),
            #[cfg(unix)]
            ctime_nanos: metadata.ctime_nsec(),
            #[cfg(windows)]
            creation_time: metadata.creation_time(),
        })
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct GgufFileKey {
    path: PathBuf,
    stamp: GgufFileStamp,
}

impl GgufFileKey {
    fn inspect(path: &Path) -> Result<Self> {
        let stamp = GgufFileStamp::from_metadata(&fs::symlink_metadata(path)?)?;
        let canonical = path.canonicalize()?;
        if GgufFileStamp::from_metadata(&fs::symlink_metadata(&canonical)?)? != stamp {
            bail!("file changed while resolving path {path:?}");
        }
        Ok(Self {
            path: canonical,
            stamp,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct GgufHashEntry {
    source: GgufFileKey,
    stored: GgufFileKey,
    worker_link: GgufFileKey,
    cid: String,
}

#[derive(Serialize, Deserialize)]
struct GgufHashCacheFile {
    entries: Vec<GgufHashEntry>,
    signature: String,
}

struct GgufHashCache {
    path: PathBuf,
    identity: NodeIdentity,
    write_lock: std::sync::Mutex<()>,
    #[cfg(test)]
    source_hashes: std::sync::atomic::AtomicUsize,
}

impl GgufHashCache {
    fn new(path: PathBuf, identity: NodeIdentity) -> Self {
        Self {
            path,
            identity,
            write_lock: std::sync::Mutex::new(()),
            #[cfg(test)]
            source_hashes: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn signing_bytes(entries: &[GgufHashEntry]) -> Result<Vec<u8>> {
        let mut bytes = b"lucidd.gguf-hash-cache.v1\0".to_vec();
        serde_json::to_writer(&mut bytes, entries)?;
        Ok(bytes)
    }

    fn read(&self) -> Result<Vec<GgufHashEntry>> {
        let metadata = fs::symlink_metadata(&self.path)?;
        let stamp = GgufFileStamp::from_metadata(&metadata)?;
        validate_alias_replay_permissions(&metadata)?;
        if stamp.file_size > MAX_GGUF_HASH_CACHE_BYTES {
            bail!("GGUF hash cache exceeds its byte limit");
        }
        let file = fs::File::open(&self.path)?;
        if GgufFileStamp::from_metadata(&file.metadata()?)? != stamp {
            bail!("GGUF hash cache changed while opening");
        }
        let mut bytes = Vec::with_capacity(stamp.file_size as usize);
        file.take(MAX_GGUF_HASH_CACHE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 != stamp.file_size
            || GgufFileStamp::from_metadata(&fs::symlink_metadata(&self.path)?)? != stamp
        {
            bail!("GGUF hash cache changed while reading");
        }
        let cache: GgufHashCacheFile = serde_json::from_slice(&bytes)?;
        if cache.entries.len() > MAX_GGUF_HASH_CACHE_ENTRIES {
            bail!("GGUF hash cache exceeds its entry limit");
        }
        let signature = Signature::from_slice(&hex::decode(cache.signature)?)?;
        self.identity
            .verifying_key()
            .verify_strict(&Self::signing_bytes(&cache.entries)?, &signature)?;
        Ok(cache.entries)
    }

    fn hit(
        &self,
        source: &GgufFileKey,
        store: &ArtifactStore,
        verified_model_dir: &Path,
    ) -> Option<ModelCid> {
        let entry = self
            .read()
            .ok()?
            .into_iter()
            .find(|entry| entry.source == *source)?;
        let blob_id = BlobId::from_hex(&entry.cid)?;
        let model_cid = ModelCid::from_hex(blob_id.as_str()).ok()?;
        let stored = GgufFileKey::inspect(&store.get_blob_path(&blob_id)?).ok()?;
        let worker_link =
            GgufFileKey::inspect(&verified_model_dir.join(format!("{}.gguf", blob_id.as_str())))
                .ok()?;
        if stored != entry.stored
            || worker_link != entry.worker_link
            || !stored.stamp.read_only
            || !worker_link.stamp.read_only
            || stored.stamp.file_size != source.stamp.file_size
            || worker_link.stamp.file_size != source.stamp.file_size
            || GgufFileKey::inspect(&source.path).ok()? != *source
        {
            return None;
        }
        Some(model_cid)
    }

    fn remember(&self, entry: GgufHashEntry) -> Result<()> {
        let _lock = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut entries = self.read().unwrap_or_default();
        entries.retain(|previous| previous.source.path != entry.source.path);
        if entries.len() >= MAX_GGUF_HASH_CACHE_ENTRIES {
            entries.remove(0);
        }
        entries.push(entry);
        let mut cache = GgufHashCacheFile {
            entries,
            signature: String::new(),
        };
        loop {
            cache.signature = hex::encode(
                self.identity
                    .signing_key()
                    .sign(&Self::signing_bytes(&cache.entries)?)
                    .to_bytes(),
            );
            let bytes = serde_json::to_vec(&cache)?;
            if bytes.len() as u64 <= MAX_GGUF_HASH_CACHE_BYTES {
                return write_private_registry_file(&self.path, &bytes);
            }
            if cache.entries.len() == 1 {
                bail!("GGUF hash cache entry exceeds its byte limit");
            }
            // Bound serialization work as well as the on-disk cache size.
            cache.entries.drain(..cache.entries.len() / 2);
        }
    }
}

fn materialize_gguf(
    artifact_store: &ArtifactStore,
    verified_model_dir: &Path,
    source: GgufFileKey,
    cache: Option<&GgufHashCache>,
) -> Result<(ModelCid, u64)> {
    let size_bytes = source.stamp.file_size;
    if size_bytes == 0 || size_bytes > MAX_MODEL_SIZE_BYTES {
        bail!("source GGUF must be non-empty and within the supported model size");
    }
    if let Some(cid) =
        cache.and_then(|cache| cache.hit(&source, artifact_store, verified_model_dir))
    {
        return Ok((cid, size_bytes));
    }

    let mut file = fs::File::open(&source.path)?;
    if GgufFileStamp::from_metadata(&file.metadata()?)? != source.stamp {
        bail!("source GGUF changed while opening");
    }
    #[cfg(test)]
    if let Some(cache) = cache {
        cache
            .source_hashes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let blob_id = hash_open_gguf(&mut file, size_bytes)?;
    let installed = artifact_store.install_blob_from_path(&source.path, &blob_id, size_bytes)?;
    if GgufFileStamp::from_metadata(&file.metadata()?)? != source.stamp
        || GgufFileKey::inspect(&source.path)? != source
    {
        bail!("source GGUF changed during verification");
    }
    let model_cid = ModelCid::from_hex(blob_id.as_str())?;
    publish_worker_model_link(
        &installed.path,
        verified_model_dir,
        model_cid,
        &blob_id,
        size_bytes,
    )?;

    if let Some(cache) = cache {
        let result = (|| -> Result<()> {
            cache.remember(GgufHashEntry {
                source,
                stored: GgufFileKey::inspect(&installed.path)?,
                worker_link: GgufFileKey::inspect(
                    &verified_model_dir.join(format!("{}.gguf", blob_id.as_str())),
                )?,
                cid: blob_id.as_str().to_owned(),
            })
        })();
        if let Err(error) = result {
            debug!(%error, "could not update the GGUF hash cache");
        }
    }
    Ok((model_cid, size_bytes))
}

fn hash_open_gguf(file: &mut fs::File, expected_size: u64) -> Result<BlobId> {
    let mut reader = file.take(expected_size + 1);
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    if reader.limit() != 1 {
        bail!("source GGUF size changed while hashing");
    }
    BlobId::from_hex(&hex::encode(hasher.finish().as_ref())).context("encode source GGUF SHA-256")
}

/// Refuse a GGUF that can never run as a model here, whichever way it arrived.
fn refuse_unusable_gguf(path: &Path) -> Result<()> {
    match crate::shard_plan::gguf_llama_cpp_incompatibility(path) {
        Some(reason) => bail!(reason),
        None => Ok(()),
    }
}

fn import_gguf_bytes(
    artifact_store: &ArtifactStore,
    source_root: &Path,
    source_path: &Path,
    verified_model_dir: &Path,
    cache: Option<&GgufHashCache>,
) -> Result<(ModelCid, u64)> {
    let canonical_root = source_root
        .canonicalize()
        .with_context(|| format!("canonicalize source model directory {source_root:?}"))?;
    let source = GgufFileKey::inspect(source_path)
        .with_context(|| format!("inspect source GGUF {source_path:?}"))?;
    let canonical_source = &source.path;
    if canonical_source.parent() != Some(canonical_root.as_path()) {
        bail!("source GGUF must be a direct child of the configured model directory");
    }
    if canonical_source
        .extension()
        .and_then(|value| value.to_str())
        != Some("gguf")
    {
        bail!("source model must have the .gguf extension");
    }

    refuse_unusable_gguf(canonical_source)?;
    materialize_gguf(artifact_store, verified_model_dir, source, cache)
}

fn import_gguf_file_bytes(
    artifact_store: &ArtifactStore,
    source_root: &Path,
    source_path: &Path,
    verified_model_dir: &Path,
    cache: Option<&GgufHashCache>,
) -> Result<(ModelCid, u64)> {
    let canonical_root = source_root
        .canonicalize()
        .with_context(|| format!("canonicalize source root {source_root:?}"))?;
    let source = GgufFileKey::inspect(source_path)
        .with_context(|| format!("inspect source GGUF {source_path:?}"))?;
    let canonical_source = &source.path;
    if !canonical_source.starts_with(&canonical_root) {
        bail!("source GGUF escapes its approved model root");
    }
    let has_gguf_ext = canonical_source
        .extension()
        .and_then(|value| value.to_str())
        == Some("gguf");
    if !has_gguf_ext && !crate::runtime_manager::has_gguf_magic(canonical_source) {
        bail!("source model must have .gguf extension or valid GGUF header");
    }

    refuse_unusable_gguf(canonical_source)?;
    materialize_gguf(artifact_store, verified_model_dir, source, cache)
}

fn publish_worker_model_link(
    installed_path: &Path,
    verified_model_dir: &Path,
    model_cid: ModelCid,
    blob_id: &BlobId,
    size_bytes: u64,
) -> Result<()> {
    fs::create_dir_all(verified_model_dir)
        .with_context(|| format!("create verified model directory {verified_model_dir:?}"))?;
    let worker_path = verified_model_dir.join(format!("{}.gguf", model_cid.to_hex()));
    match fs::hard_link(installed_path, &worker_path) {
        Ok(()) => {
            // `installed_path` was just verified by the caller and `worker_path`
            // is a brand-new hard link to the exact same inode; confirm size
            // matches without re-hashing multi-GB weights a second time.
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let src = fs::symlink_metadata(installed_path)?;
                let dst = fs::symlink_metadata(&worker_path)?;
                if dst.file_type().is_file()
                    && src.dev() == dst.dev()
                    && src.ino() == dst.ino()
                    && dst.len() == size_bytes
                {
                    return Ok(());
                }
            }
            verify_worker_model_link(&worker_path, blob_id, size_bytes)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if let (Ok(src), Ok(dst)) = (
                    fs::symlink_metadata(installed_path),
                    fs::symlink_metadata(&worker_path),
                ) {
                    if dst.file_type().is_file()
                        && src.dev() == dst.dev()
                        && src.ino() == dst.ino()
                        && dst.len() == size_bytes
                    {
                        return Ok(());
                    }
                }
            }
            verify_worker_model_link(&worker_path, blob_id, size_bytes)
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "publish verified worker model {:?} from {:?}",
                worker_path, installed_path
            )
        }),
    }
}

const MAX_MMPROJ_SIZE_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// Stage a verified companion multimodal projector (`mmproj`) GGUF next to the
/// content-addressed worker weights as `<verified_model_dir>/<cid>.mmproj.gguf`.
///
/// Fails closed (returns `false`) on symlinks, missing files, invalid GGUF
/// headers, or oversize projectors so the base text model still loads safely.
fn stage_companion_mmproj(
    source_path: &Path,
    explicit_mmproj: Option<&Path>,
    verified_model_dir: &Path,
    cid: &ModelCid,
) -> bool {
    let dst = verified_model_dir.join(format!("{}.mmproj.gguf", cid.to_hex()));
    let candidate = explicit_mmproj
        .map(Path::to_path_buf)
        .or_else(|| crate::runtime_manager::find_sibling_mmproj(source_path));
    let Some(candidate) = candidate else {
        return fs::symlink_metadata(&dst)
            .ok()
            .is_some_and(|meta| meta.file_type().is_file() && meta.len() > 0)
            && crate::runtime_manager::has_gguf_magic(&dst);
    };

    let Ok(src_meta) = fs::symlink_metadata(&candidate) else {
        return false;
    };
    if !src_meta.file_type().is_file()
        || src_meta.len() == 0
        || src_meta.len() > MAX_MMPROJ_SIZE_BYTES
        || !crate::runtime_manager::has_gguf_magic(&candidate)
    {
        warn!(
            mmproj = ?candidate,
            "ignoring invalid or non-GGUF companion mmproj projector"
        );
        return false;
    }

    if let Ok(dst_meta) = fs::symlink_metadata(&dst) {
        if dst_meta.file_type().is_file()
            && dst_meta.len() == src_meta.len()
            && crate::runtime_manager::has_gguf_magic(&dst)
        {
            return true;
        }
        let _ = fs::remove_file(&dst);
    }

    if fs::create_dir_all(verified_model_dir).is_err() {
        return false;
    }
    if fs::hard_link(&candidate, &dst).is_ok() {
        return true;
    }

    // Fallback for cross-filesystem installs: atomic temp copy + rename.
    let tmp = verified_model_dir.join(format!(
        ".{}.mmproj.tmp.{}",
        cid.to_hex(),
        std::process::id()
    ));
    match fs::copy(&candidate, &tmp).and_then(|_| fs::rename(&tmp, &dst)) {
        Ok(()) => true,
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            warn!(
                mmproj = ?candidate,
                dst = ?dst,
                %error,
                "failed to stage companion mmproj projector; model will run text-only"
            );
            false
        }
    }
}

fn verify_worker_model_link(path: &Path, expected_id: &BlobId, expected_size: u64) -> Result<()> {
    let (actual_id, actual_size) = ArtifactStore::compute_blob_id(path)?;
    if actual_size != expected_size || &actual_id != expected_id {
        bail!(
            "verified worker model mismatch at {:?}: expected {} bytes / {}, got {} bytes / {}",
            path,
            expected_size,
            expected_id,
            actual_size,
            actual_id
        );
    }
    Ok(())
}

impl Drop for ModelRegistry {
    fn drop(&mut self) {
        if let Ok(mut task) = self.catalog_refresh_task.try_lock() {
            if let Some(task) = task.take() {
                task.abort();
            }
        }
        // Best-effort: abort all refresh tasks. We can't `await` the
        // mutex in `Drop`, but `try_lock` is sufficient here — if the
        // mutex is contended at drop time, the tokio runtime is going
        // away anyway and the tasks will be torn down with it.
        if let Ok(mut tasks) = self.refresh_tasks.try_lock() {
            for (_, task) in tasks.drain() {
                task.abort();
            }
        }
        if let Ok(mut tasks) = self.alias_refresh_tasks.try_lock() {
            for (_, task) in tasks.drain() {
                task.abort();
            }
        }
        if let Ok(mut tasks) = self.provider_refresh_tasks.try_lock() {
            for (_, task) in tasks.drain() {
                task.abort();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Small helpers.
// ---------------------------------------------------------------------------

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn next_local_sequence<K>(sequences: &mut HashMap<K, u64>, key: K) -> Result<u64>
where
    K: Eq + std::hash::Hash,
{
    use std::collections::hash_map::Entry;

    let floor = unix_ms_now().max(1);
    match sequences.entry(key) {
        Entry::Occupied(mut entry) => {
            let next = entry
                .get()
                .checked_add(1)
                .context("local publication sequence exhausted")?
                .max(floor);
            entry.insert(next);
            Ok(next)
        }
        Entry::Vacant(entry) => {
            entry.insert(floor);
            Ok(floor)
        }
    }
}

fn content_provider_record_fingerprint(record: &ContentProviderRecord) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let bytes = postcard::to_allocvec(record).context("serialize content-provider fingerprint")?;
    let digest = Sha256::digest(bytes);
    let mut fingerprint = [0u8; 32];
    fingerprint.copy_from_slice(&digest);
    Ok(fingerprint)
}

fn alias_record_fingerprint(record: &AliasRecord) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};

    let bytes = postcard::to_allocvec(record).context("serialize alias replay fingerprint")?;
    let mut hasher = Sha256::new();
    hasher.update(b"phase:alias-replay-fingerprint:v1\0");
    hasher.update(bytes);
    Ok(hasher.finalize().into())
}

fn load_alias_replay_state(
    path: &Path,
) -> Result<Option<HashMap<AliasSequenceKey, AcceptedAliasRecord>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => metadata,
        Ok(_) => bail!("alias replay-state path is not a regular file"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("inspect alias replay-state path"),
    };
    validate_alias_replay_permissions(&metadata)?;
    if metadata.len() > MAX_ALIAS_REPLAY_STATE_BYTES {
        bail!("alias replay-state file exceeds its byte limit");
    }

    let mut file = fs::File::open(path).context("open alias replay-state file")?;
    let opened_metadata = file
        .metadata()
        .context("inspect opened alias replay-state file")?;
    if !opened_metadata.file_type().is_file() || opened_metadata.len() != metadata.len() {
        bail!("alias replay-state file changed while opening");
    }
    validate_alias_replay_permissions(&opened_metadata)?;
    if !fs::symlink_metadata(path)
        .context("reinspect alias replay-state path")?
        .file_type()
        .is_file()
    {
        bail!("alias replay-state path changed while opening");
    }

    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    (&mut file)
        .take(MAX_ALIAS_REPLAY_STATE_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("read alias replay-state file")?;
    if bytes.len() as u64 != metadata.len() || bytes.len() as u64 > MAX_ALIAS_REPLAY_STATE_BYTES {
        bail!("alias replay-state file changed or exceeded its byte limit while reading");
    }
    let state: AliasReplayStateFile =
        serde_json::from_slice(&bytes).context("decode alias replay-state file")?;
    if state.schema_version != ALIAS_REPLAY_STATE_SCHEMA_VERSION {
        bail!(
            "unsupported alias replay-state schema {}",
            state.schema_version
        );
    }
    if state.entries.len() > MAX_TRACKED_ALIAS_RECORDS {
        bail!("alias replay-state file exceeds its entry limit");
    }

    let mut accepted = HashMap::with_capacity(state.entries.len());
    for entry in state.entries {
        let normalized =
            normalize_model_alias(&entry.alias).context("validate alias replay-state alias")?;
        if normalized != entry.alias {
            bail!("alias replay-state alias is not in canonical normalized form");
        }
        if entry.sequence == 0 {
            bail!("alias replay-state sequence must be non-zero");
        }
        let publisher_pubkey =
            parse_canonical_hex_32("alias replay-state publisher key", &entry.publisher_pubkey)?;
        VerifyingKey::from_bytes(&publisher_pubkey)
            .context("decode alias replay-state publisher key")?;
        peer_id_from_ed25519_pubkey(&publisher_pubkey)
            .context("derive alias replay-state publisher PeerId")?;
        let fingerprint =
            parse_canonical_hex_32("alias replay-state fingerprint", &entry.fingerprint)?;
        if accepted
            .insert(
                (normalized, publisher_pubkey),
                AcceptedAliasRecord {
                    sequence: entry.sequence,
                    fingerprint,
                },
            )
            .is_some()
        {
            bail!("alias replay-state file contains a duplicate alias/publisher pair");
        }
    }
    Ok(Some(accepted))
}

fn write_alias_replay_state(
    path: &Path,
    accepted: &HashMap<AliasSequenceKey, AcceptedAliasRecord>,
) -> Result<()> {
    if accepted.len() > MAX_TRACKED_ALIAS_RECORDS {
        bail!("alias replay state exceeds its entry limit");
    }
    let mut entries = accepted
        .iter()
        .map(
            |((alias, publisher_pubkey), record)| AliasReplayStateEntry {
                alias: alias.clone(),
                publisher_pubkey: encode_hex_32(publisher_pubkey),
                sequence: record.sequence,
                fingerprint: encode_hex_32(&record.fingerprint),
            },
        )
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| {
        left.alias
            .cmp(&right.alias)
            .then_with(|| left.publisher_pubkey.cmp(&right.publisher_pubkey))
    });
    let bytes = serde_json::to_vec(&AliasReplayStateFile {
        schema_version: ALIAS_REPLAY_STATE_SCHEMA_VERSION,
        entries,
    })
    .context("serialize alias replay-state file")?;
    if bytes.len() as u64 > MAX_ALIAS_REPLAY_STATE_BYTES {
        bail!("alias replay-state file exceeds its byte limit");
    }

    write_private_registry_file(path, &bytes)
}

fn write_private_registry_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = alias_replay_parent(path);
    ensure_alias_replay_parent(parent)?;
    reject_non_regular_alias_replay_path(path, true)?;
    let temporary_path = alias_replay_temporary_path(path);
    let result = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary_path)
            .with_context(|| format!("create alias replay-state file {temporary_path:?}"))?;
        file.write_all(bytes)
            .context("write private registry file")?;
        file.sync_all().context("sync alias replay-state file")?;
        validate_alias_replay_permissions(
            &file
                .metadata()
                .context("inspect alias replay-state temporary file")?,
        )?;
        drop(file);

        reject_non_regular_alias_replay_path(path, true)?;
        fs::rename(&temporary_path, path)
            .with_context(|| format!("publish alias replay-state file {path:?}"))?;
        sync_alias_replay_directory(parent)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary_path);
    }
    result
}

fn alias_replay_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn ensure_alias_replay_parent(parent: &Path) -> Result<()> {
    match fs::symlink_metadata(parent) {
        Ok(metadata) if metadata.file_type().is_dir() => return Ok(()),
        Ok(_) => bail!("alias replay-state parent is not a directory"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("inspect alias replay-state parent"),
    }
    fs::create_dir_all(parent)
        .with_context(|| format!("create alias replay-state directory {parent:?}"))?;
    let metadata = fs::symlink_metadata(parent).context("inspect created replay-state parent")?;
    if !metadata.file_type().is_dir() {
        bail!("alias replay-state parent is not a directory");
    }
    Ok(())
}

fn reject_non_regular_alias_replay_path(path: &Path, absence_allowed: bool) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => {
            validate_alias_replay_permissions(&metadata)
        }
        Ok(_) => bail!("alias replay-state path is not a regular file"),
        Err(error) if absence_allowed && error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("inspect alias replay-state path"),
    }
}

#[cfg(unix)]
fn validate_alias_replay_permissions(metadata: &fs::Metadata) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        bail!("alias replay-state file permissions must not grant group or other access");
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_alias_replay_permissions(_metadata: &fs::Metadata) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn sync_alias_replay_directory(directory: &Path) -> Result<()> {
    fs::File::open(directory)
        .and_then(|directory| directory.sync_all())
        .context("sync alias replay-state directory")
}

#[cfg(not(unix))]
fn sync_alias_replay_directory(_directory: &Path) -> Result<()> {
    Ok(())
}

fn alias_replay_temporary_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| "alias-replay-state".into());
    name.push(format!(".tmp-{}", uuid::Uuid::new_v4()));
    path.with_file_name(name)
}

fn parse_canonical_hex_32(field: &str, value: &str) -> Result<[u8; 32]> {
    if value != value.to_ascii_lowercase() {
        bail!("{field} is not canonical lowercase hexadecimal");
    }
    ModelCid::from_hex(value)
        .map(|cid| cid.0)
        .with_context(|| format!("parse {field}"))
}

fn encode_hex_32(value: &[u8; 32]) -> String {
    let mut encoded = String::with_capacity(64);
    for byte in value {
        use std::fmt::Write as _;
        write!(&mut encoded, "{byte:02x}").expect("writing to a String cannot fail");
    }
    encoded
}

/// Derive a libp2p `PeerId` from a raw Ed25519 public key (32 bytes).
///
/// libp2p's `PublicKey::try_decode_protobuf` would want a protobuf-wrapped
/// representation; here we build the public key directly through the
/// `ed25519` submodule, which accepts the raw 32 bytes. This matches the
/// derivation `phase_net::Discovery` uses on the inbound side.
pub fn peer_id_from_ed25519_pubkey(pubkey: &[u8; 32]) -> Result<PeerId> {
    use phase_net::libp2p_identity::{ed25519, PublicKey};
    let ed = ed25519::PublicKey::try_from_bytes(pubkey)
        .map_err(|e| anyhow!("decode ed25519 pubkey: {e}"))?;
    let pk: PublicKey = ed.into();
    Ok(PeerId::from(pk))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod public_catalog_tests {
    use super::*;

    fn text_caps() -> ModelCapabilities {
        ModelCapabilities::now(
            "approved:latest",
            ModelCid([11; 32]),
            "Q4_K_M",
            8192,
            1,
            "llama.cpp",
        )
    }

    #[test]
    fn public_catalog_is_domain_separated_and_carries_no_content_metadata() {
        let identity = NodeIdentity::generate();
        let peer = peer_id_from_ed25519_pubkey(&identity.verifying_key().to_bytes()).unwrap();
        let model = CatalogModel {
            caps: text_caps(),
            size_bytes: None,
            format: None,
        };
        let private = SignedCatalog::sign(vec![model.clone()], &identity)
            .unwrap()
            .encode()
            .unwrap();
        let public = SignedCatalog::sign_for_domain(
            vec![model.clone()],
            &identity,
            PUBLIC_CATALOG_SIGNING_DOMAIN,
        )
        .unwrap()
        .encode()
        .unwrap();
        assert!(SignedCatalog::decode(&public, peer, unix_ms_now()).is_err());
        assert!(SignedCatalog::decode_for_domain(
            &private,
            peer,
            unix_ms_now(),
            PUBLIC_CATALOG_SIGNING_DOMAIN
        )
        .is_err());
        assert!(SignedCatalog::decode_for_domain(
            &public,
            peer,
            unix_ms_now(),
            PUBLIC_CATALOG_SIGNING_DOMAIN
        )
        .is_ok());

        let mut with_blob = model.clone();
        with_blob.size_bytes = Some(1024);
        with_blob.format = Some("gguf".into());
        assert!(SignedCatalog::sign_for_domain(
            vec![with_blob],
            &identity,
            PUBLIC_CATALOG_SIGNING_DOMAIN
        )
        .is_err());
        let mut embedding = model;
        embedding.caps.backend = LLAMA_CPP_EMBEDDING_BACKEND.into();
        assert!(SignedCatalog::sign_for_domain(
            vec![embedding],
            &identity,
            PUBLIC_CATALOG_SIGNING_DOMAIN
        )
        .is_err());
    }

    #[derive(Default)]
    struct CatalogTransport(std::sync::Mutex<HashMap<Vec<u8>, Vec<u8>>>);

    #[async_trait]
    impl DhtTransport for CatalogTransport {
        async fn put_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<()> {
            self.0.lock().unwrap().insert(key, value);
            Ok(())
        }

        async fn get_record(&self, key: Vec<u8>) -> Result<Vec<Vec<u8>>> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .into_iter()
                .collect())
        }
    }

    struct DelayedCatalogTransport {
        transport: Arc<dyn DhtTransport>,
        entered: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }

    #[async_trait]
    impl DhtTransport for DelayedCatalogTransport {
        async fn put_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<()> {
            self.transport.put_record(key, value).await
        }

        async fn get_record(&self, key: Vec<u8>) -> Result<Vec<Vec<u8>>> {
            self.entered.notify_one();
            self.resume.notified().await;
            self.transport.get_record(key).await
        }
    }

    #[tokio::test]
    async fn public_sweep_retains_only_bounded_catalog_verified_addresses() {
        let transport = Arc::new(CatalogTransport::default());
        let registry = ModelRegistry::new(NodeIdentity::generate(), transport.clone());
        let donor = NodeIdentity::generate();
        let peer = peer_id_from_ed25519_pubkey(&donor.verifying_key().to_bytes()).unwrap();
        let catalog = SignedCatalog::sign_for_domain(
            vec![CatalogModel {
                caps: text_caps(),
                size_bytes: None,
                format: None,
            }],
            &donor,
            PUBLIC_CATALOG_SIGNING_DOMAIN,
        )
        .unwrap();
        let encoded = catalog.encode().unwrap();
        transport
            .put_record(public_catalog_publisher_key(&peer), encoded.clone())
            .await
            .unwrap();
        let wrong_signer = PeerId::random();
        transport
            .put_record(public_catalog_publisher_key(&wrong_signer), encoded)
            .await
            .unwrap();

        let relay = PeerId::random();
        let relay_address: phase_net::Multiaddr =
            format!("/ip4/127.0.0.1/tcp/4001/p2p/{relay}/p2p-circuit/p2p/{peer}")
                .parse()
                .unwrap();
        let mut addresses = (0..MAX_PUBLIC_PROVIDER_ADDRESSES + 4)
            .map(|index| {
                format!("/ip4/127.0.0.1/tcp/{}/p2p/{peer}", 4010 + index)
                    .parse()
                    .unwrap()
            })
            .collect::<Vec<phase_net::Multiaddr>>();
        // A duplicate and a circuit address after many direct interfaces.
        addresses.push(addresses[0].clone());
        addresses.push(relay_address.clone());
        let registration = phase_net::discovery::RendezvousPeer {
            namespace: phase_net::discovery::PUBLIC_POOL_NAMESPACE.into(),
            peer_id: peer,
            addresses,
            ttl_seconds: CATALOG_TTL.as_secs() + 60,
        };
        let shorter_ttl = phase_net::discovery::RendezvousPeer {
            addresses: vec![relay_address.clone()],
            ttl_seconds: 30,
            ..registration.clone()
        };
        let unverified_registration = phase_net::discovery::RendezvousPeer {
            peer_id: wrong_signer,
            addresses: vec![format!("/ip4/127.0.0.1/tcp/4002/p2p/{wrong_signer}")
                .parse()
                .unwrap()],
            ..registration.clone()
        };
        let unknown_peer = PeerId::random();
        let missing_catalog = phase_net::discovery::RendezvousPeer {
            peer_id: unknown_peer,
            addresses: vec![format!("/ip4/127.0.0.1/tcp/4003/p2p/{unknown_peer}")
                .parse()
                .unwrap()],
            ..registration.clone()
        };
        let before = unix_ms_now();
        let (models, providers) = registry
            .collect_public_pool_sweep(
                vec![
                    registration,
                    shorter_ttl,
                    unverified_registration,
                    missing_catalog,
                ],
                transport,
            )
            .await;
        assert_eq!(models.len(), 1);
        assert_eq!(providers.len(), 1);
        let provider = &providers[0];
        assert_eq!(provider.peer_id, peer);
        assert!(provider.addresses.contains(&relay_address));
        assert_eq!(provider.addresses.len(), MAX_PUBLIC_PROVIDER_ADDRESSES);
        assert_eq!(
            provider.addresses.iter().collect::<HashSet<_>>().len(),
            MAX_PUBLIC_PROVIDER_ADDRESSES
        );
        assert!(provider.expires_at_ms >= before + 30_000);
        assert!(provider.expires_at_ms <= unix_ms_now() + 30_000);
        assert!(provider.expires_at_ms <= catalog.valid_until);
    }

    #[tokio::test]
    async fn stale_public_sweep_cannot_evict_live_publishers() {
        let transport = Arc::new(CatalogTransport::default());
        let consumer = ModelRegistry::new(NodeIdentity::generate(), transport.clone());
        let persistent_peer =
            peer_id_from_ed25519_pubkey(&consumer.identity.verifying_key().to_bytes()).unwrap();
        let donor = NodeIdentity::generate();
        let peer = peer_id_from_ed25519_pubkey(&donor.verifying_key().to_bytes()).unwrap();
        let catalog = SignedCatalog::sign_for_domain(
            vec![CatalogModel {
                caps: text_caps(),
                size_bytes: None,
                format: None,
            }],
            &donor,
            PUBLIC_CATALOG_SIGNING_DOMAIN,
        )
        .unwrap();
        transport
            .put_record(
                public_catalog_publisher_key(&peer),
                catalog.encode().unwrap(),
            )
            .await
            .unwrap();

        let relay = PeerId::random();
        let registration = phase_net::discovery::RendezvousPeer {
            namespace: phase_net::discovery::PUBLIC_POOL_NAMESPACE.into(),
            peer_id: peer,
            addresses: vec![format!("/ip4/127.0.0.1/tcp/4001/p2p/{peer}")
                .parse()
                .unwrap()],
            ttl_seconds: 120,
        };
        consumer
            .refresh_public_pool_peers(relay, vec![registration.clone()])
            .await;
        assert!(consumer.is_public_pool_peer(&peer));
        assert_eq!(consumer.public_capability_publishers(), vec![peer]);

        let controller = crate::public_guard::EphemeralPublicTransport::dedicated(persistent_peer);
        controller.reconcile(true).await.unwrap();
        let snapshot = controller.snapshot().await.unwrap();
        let discovery = snapshot.discovery.clone();
        let delayed = Arc::new(DelayedCatalogTransport {
            transport: Arc::new(crate::PhaseNetDhtTransport::new(discovery.clone())),
            entered: tokio::sync::Notify::new(),
            resume: tokio::sync::Notify::new(),
        });
        let mut sweep = Box::pin(consumer.refresh_public_pool_peers_fenced(
            relay,
            vec![registration.clone()],
            delayed.clone(),
            &controller,
            &snapshot,
        ));
        tokio::select! {
            () = delayed.entered.notified() => {}
            _ = &mut sweep => panic!("public sweep completed before rotation"),
        }
        controller.rotate().await.unwrap();
        assert!(!discovery.is_active());
        assert!(!Arc::ptr_eq(
            &discovery,
            &controller.discovery().await.unwrap()
        ));
        delayed.resume.notify_one();
        assert!(!sweep.await);
        assert!(consumer.is_public_pool_peer(&peer));
        assert_eq!(consumer.public_capability_publishers(), vec![peer]);
        controller.shutdown().await;

        // The explicitly ephemeral primary can survive a consent cycle even
        // though its public generation must not. A successful outdated sweep
        // may not repopulate the cache after the previous opt-out cleared it.
        let primary_identity = NodeIdentity::generate();
        let primary = Arc::new(
            phase_net::Discovery::new(phase_net::DiscoveryConfig {
                identity: Some(primary_identity.clone()),
                ..Default::default()
            })
            .unwrap(),
        );
        let controller = EphemeralPublicTransport::primary(primary.clone(), primary_identity);
        controller.reconcile(true).await.unwrap();
        let snapshot = controller.snapshot().await.unwrap();
        let delayed = Arc::new(DelayedCatalogTransport {
            transport: transport.clone(),
            entered: tokio::sync::Notify::new(),
            resume: tokio::sync::Notify::new(),
        });
        let mut sweep = Box::pin(consumer.refresh_public_pool_peers_fenced(
            relay,
            vec![registration],
            delayed.clone(),
            &controller,
            &snapshot,
        ));
        tokio::select! {
            () = delayed.entered.notified() => {}
            _ = &mut sweep => panic!("public sweep completed before consent cycle"),
        }
        controller.reconcile(false).await.unwrap();
        consumer.clear_public_pool();
        controller.reconcile(true).await.unwrap();
        assert!(Arc::ptr_eq(
            &snapshot.discovery,
            &controller.discovery().await.unwrap()
        ));
        delayed.resume.notify_one();
        assert!(!sweep.await);
        assert!(!consumer.is_public_pool_peer(&peer));
        assert!(consumer.public_capability_publishers().is_empty());
        controller.shutdown().await;
        primary.shutdown().await;
    }

    #[tokio::test]
    async fn donation_and_discovery_are_independent_of_private_publication() {
        let transport = Arc::new(CatalogTransport::default());
        let donor = ModelRegistry::new(NodeIdentity::generate(), transport.clone());
        let peer = peer_id_from_ed25519_pubkey(&donor.identity.verifying_key().to_bytes()).unwrap();
        donor.set_dht_publish_enabled(false);
        donor.advertise_loaded(text_caps()).await.unwrap();
        let mut private = text_caps();
        private.model_id = "unapproved".into();
        private.model_cid = ModelCid([12; 32]);
        donor.advertise_loaded(private).await.unwrap();

        let config = crate::node_config::NodeConfig {
            public_donate_enabled: true,
            approved_provide_models: vec!["approved".into()],
            ..Default::default()
        };
        assert!(donor.publish_public_catalog(&config).await.unwrap());
        assert!(!donor.dht_publish_enabled());
        assert_eq!(transport.0.lock().unwrap().len(), 1);
        assert!(transport
            .0
            .lock()
            .unwrap()
            .contains_key(&public_catalog_publisher_key(&peer)));

        let consumer = ModelRegistry::new(NodeIdentity::generate(), transport.clone());
        let relay = PeerId::random();
        let mut registration = phase_net::discovery::RendezvousPeer {
            namespace: "private".into(),
            peer_id: peer,
            addresses: vec!["/ip4/127.0.0.1/tcp/4001".parse().unwrap()],
            ttl_seconds: 120,
        };
        consumer
            .refresh_public_pool_peers(relay, vec![registration.clone()])
            .await;
        assert!(!consumer.is_public_pool_peer(&peer));
        registration.namespace = phase_net::discovery::PUBLIC_POOL_NAMESPACE.into();
        // A dual-role node must never consume its own public donation.
        donor
            .refresh_public_pool_peers(relay, vec![registration.clone()])
            .await;
        assert!(!donor.is_public_pool_peer(&peer));
        assert!(donor.public_capability_publishers().is_empty());
        consumer
            .refresh_public_pool_peers(relay, vec![registration.clone()])
            .await;
        assert!(consumer.is_public_pool_peer(&peer));
        assert_eq!(
            consumer
                .find_public_pool_peers_by_model_id("approved")
                .await
                .len(),
            1
        );
        assert!(consumer
            .find_public_pool_peers_by_model_id("unapproved")
            .await
            .is_empty());
        donor.withdraw_public_catalog().await.unwrap();
        consumer
            .refresh_public_pool_peers(relay, vec![registration])
            .await;
        assert!(!consumer.is_public_pool_peer(&peer));
    }

    #[tokio::test]
    async fn cluster_public_catalog_requires_separate_consent_and_live_readiness() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let identity = NodeIdentity::generate();
        let peer = peer_id_from_ed25519_pubkey(&identity.verifying_key().to_bytes()).unwrap();
        let transport = Arc::new(CatalogTransport::default());
        let donor = ModelRegistry::new(identity, transport.clone());
        donor.set_dht_publish_enabled(false);
        let caps = text_caps();
        let cid = caps.model_cid;
        donor.advertise_loaded(caps).await.unwrap();
        let ready = Arc::new(AtomicBool::new(true));
        let readiness = ready.clone();
        donor.set_public_text_placement_provider(Arc::new(move |_| {
            if readiness.load(Ordering::Acquire) {
                PublicTextPlacement::TrustedCluster
            } else {
                PublicTextPlacement::Unavailable
            }
        }));
        let mut config = crate::node_config::NodeConfig {
            public_donate_enabled: true,
            cluster_enabled: true,
            approved_provide_models: vec!["approved".into()],
            ..Default::default()
        };
        assert!(!donor.publish_public_catalog(&config).await.unwrap());
        config.public_donate_cluster_models = true;
        config.cluster_enabled = false;
        assert!(!donor.publish_public_catalog(&config).await.unwrap());
        config.cluster_enabled = true;
        assert!(donor.publish_public_catalog(&config).await.unwrap());
        let encoded = transport
            .0
            .lock()
            .unwrap()
            .get(&public_catalog_publisher_key(&peer))
            .unwrap()
            .clone();
        let published = SignedCatalog::decode_for_domain(
            &encoded,
            peer,
            unix_ms_now(),
            PUBLIC_CATALOG_SIGNING_DOMAIN,
        )
        .unwrap();
        assert_eq!(published.models.len(), 1);
        assert_eq!(published.models[0].caps.model_cid, cid);
        assert_eq!(published.models[0].size_bytes, None);
        assert_eq!(published.models[0].format, None);
        // No separate helper records, and only the coordinator signs the catalog.
        assert_eq!(transport.0.lock().unwrap().len(), 1);
        ready.store(false, Ordering::Release);
        assert!(!donor.publish_public_catalog(&config).await.unwrap());
        let encoded = transport
            .0
            .lock()
            .unwrap()
            .get(&public_catalog_publisher_key(&peer))
            .unwrap()
            .clone();
        assert!(SignedCatalog::decode_for_domain(
            &encoded,
            peer,
            unix_ms_now(),
            PUBLIC_CATALOG_SIGNING_DOMAIN
        )
        .unwrap()
        .models
        .is_empty());
    }

    #[test]
    fn discovery_window_is_bounded_and_uses_fresh_random_order() {
        let original = (0..128).map(|_| PeerId::random()).collect::<Vec<_>>();
        let mut candidates = original.clone();
        candidates.extend(original.iter().copied());
        randomize_peer_window(&mut candidates, 16);
        assert_eq!(candidates.len(), 16);
        assert_eq!(candidates.iter().copied().collect::<HashSet<_>>().len(), 16);
        assert!(candidates.iter().all(|peer| original.contains(peer)));
    }

    #[tokio::test]
    async fn resolve_model_cid_hits_cached_latest_without_dht_lookup() {
        #[derive(Default)]
        struct FailOnQueryTransport(std::sync::atomic::AtomicUsize);

        #[async_trait]
        impl DhtTransport for FailOnQueryTransport {
            async fn put_record(&self, _key: Vec<u8>, _value: Vec<u8>) -> Result<()> {
                Ok(())
            }

            async fn get_record(&self, _key: Vec<u8>) -> Result<Vec<Vec<u8>>> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                anyhow::bail!("unexpected live DHT query when :latest alias is cached")
            }
        }

        let identity = NodeIdentity::generate();
        let transport = Arc::new(FailOnQueryTransport::default());
        let registry = ModelRegistry::new(identity, transport.clone());
        let cid = ModelCid([7u8; 32]);
        registry.alias_cid_cache.write().await.insert(
            "qwen3.8-iq3xxs:latest".to_owned(),
            (cid, tokio::time::Instant::now()),
        );

        let resolved = registry
            .resolve_model_cid("qwen3.8-iq3xxs")
            .await
            .expect("bare alias should hit cached :latest without querying DHT");
        assert_eq!(resolved, Some(cid));
        assert_eq!(transport.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}

#[cfg(test)]
mod tests;
