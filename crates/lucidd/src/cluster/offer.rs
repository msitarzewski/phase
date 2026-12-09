// SPDX-License-Identifier: AGPL-3.0-or-later

//! Signed helper capacity offers.
//!
//! A coordinator sends a [`CapacityOfferRequest`] carrying a fresh random
//! nonce, and nothing else: in particular no model identifier, so a helper
//! never learns what will run. An enrolled, active helper answers with a
//! [`SignedCapacityOffer`]: how many bytes it can hold, on which backend,
//! whether its RPC server is up, and which runtime build it runs, signed by
//! the helper's node identity.
//!
//! [`verify_capacity_offer`] accepts an offer only if all of these hold:
//!
//! - it fits the wire bound and parses with no unknown fields;
//! - its schema version is exactly the one this node speaks;
//! - it names the helper that answered and this coordinator as audience;
//! - the signing key derives to the answering helper's PeerId and the
//!   Ed25519 signature verifies (strict);
//! - it echoes this request's nonce (no replay of an older answer);
//! - it is currently valid, for at most [`CAPACITY_OFFER_TTL_MS`];
//! - its numbers and labels are within bounds (`usable_bytes` ≤ 1 TiB).
//!
//! The exchange already runs over the Noise-authenticated libp2p connection;
//! the signature additionally lets the coordinator keep and re-check what a
//! helper claimed.

use ed25519_dalek::{Signature, Signer as _, VerifyingKey};
use phase_identity::NodeIdentity;
use phase_net::PeerId;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Legacy payload schema v1 spoken inside `/phase/capacity-offer/1.0.0`.
pub const CAPACITY_OFFER_PAYLOAD_SCHEMA: u16 = 1;
/// Extended payload schema v2 spoken inside `/phase/capacity-offer/1.0.0`,
/// adding optional sanitized `device_name` and `hardware_summary` for
/// human-readable trusted-circle display while keeping v1 backward compatibility.
pub const CAPACITY_OFFER_PAYLOAD_SCHEMA_V2: u16 = 2;
/// Longest validity an offer may claim.
pub const CAPACITY_OFFER_TTL_MS: u64 = 60_000;
/// Clock skew tolerated between helper and coordinator.
pub const CAPACITY_OFFER_MAX_CLOCK_SKEW_MS: u64 = 5_000;
/// Largest memory a helper may offer (1 TiB).
pub const MAX_OFFER_USABLE_BYTES: u64 = 1 << 40;
/// Largest encoded offer (the transport's payload bound).
pub const MAX_OFFER_WIRE_BYTES: usize = phase_net::CAPACITY_OFFER_MAX_PAYLOAD_BYTES;
/// Largest encoded request.
pub const MAX_REQUEST_WIRE_BYTES: usize = phase_net::CAPACITY_OFFER_MAX_REQUEST_BYTES;
/// Devices one helper may expose. Wave 4 plans one device per helper.
pub const MAX_OFFER_DEVICES: u8 = 16;
/// Memory a helper always keeps back from its measured safe working set.
pub const HELPER_HEADROOM_BYTES: u64 = 1 << 30;
/// Backends an offer may name (the hardware probe's labels).
pub const OFFER_BACKENDS: [&str; 5] = ["metal", "cuda", "vulkan", "rocm", "cpu"];
const MAX_VERSION_TAG_BYTES: usize = 64;
const SIGNING_DOMAIN: &[u8] = b"phase/lucid-capacity-offer/v1\0";

/// Why an offer (or request) was refused.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CapacityOfferError {
    #[error("capacity offer exceeds {maximum} bytes")]
    Oversize { maximum: usize },
    #[error("capacity offer is malformed")]
    Malformed,
    #[error("capacity offer schema {actual} is not the supported schema {expected}")]
    VersionMismatch { actual: u16, expected: u16 },
    #[error("capacity offer names a different helper")]
    WrongHelper,
    #[error("capacity offer is addressed to a different coordinator")]
    WrongCoordinator,
    #[error("capacity offer was not signed by the answering helper")]
    SignerMismatch,
    #[error("capacity offer signature is invalid")]
    BadSignature,
    #[error("capacity offer does not answer this request")]
    NonceMismatch,
    #[error("capacity offer has expired")]
    Expired,
    #[error("capacity offer is not yet valid")]
    NotYetValid,
    #[error("capacity offer validity exceeds {CAPACITY_OFFER_TTL_MS} ms")]
    ValidityTooLong,
    #[error("capacity offer usable_bytes exceeds {MAX_OFFER_USABLE_BYTES}")]
    UsableBytesTooLarge,
    #[error("capacity offer names an unsupported backend")]
    InvalidBackend,
    #[error("capacity offer device count is outside 1..={MAX_OFFER_DEVICES}")]
    InvalidDevices,
    #[error("capacity offer version tags are malformed")]
    InvalidVersionTag,
}

/// What a coordinator asks. Only a nonce: no model, no context size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityOfferRequest {
    pub schema_version: u16,
    /// Lowercase hex of 32 random bytes; the offer must echo it.
    pub nonce_hex: String,
}

impl CapacityOfferRequest {
    /// A v1 request with a fresh random nonce (for backward-compatible peers).
    pub fn random() -> anyhow::Result<Self> {
        Self::random_with_schema(CAPACITY_OFFER_PAYLOAD_SCHEMA)
    }

    /// A v2 request with a fresh random nonce (asks for optional human-readable
    /// `device_name` and `hardware_summary` alongside capacity).
    pub fn random_v2() -> anyhow::Result<Self> {
        Self::random_with_schema(CAPACITY_OFFER_PAYLOAD_SCHEMA_V2)
    }

    fn random_with_schema(schema_version: u16) -> anyhow::Result<Self> {
        use ring::rand::SecureRandom as _;
        let mut nonce = [0_u8; 32];
        ring::rand::SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("system RNG failed while creating an offer nonce"))?;
        Ok(Self::with_nonce_and_schema(nonce, schema_version))
    }

    pub fn with_nonce(nonce: [u8; 32]) -> Self {
        Self::with_nonce_and_schema(nonce, CAPACITY_OFFER_PAYLOAD_SCHEMA)
    }

    pub fn with_nonce_and_schema(nonce: [u8; 32], schema_version: u16) -> Self {
        Self {
            schema_version,
            nonce_hex: hex::encode(nonce),
        }
    }

    pub fn encode(&self) -> anyhow::Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }

    /// Strictly parse a request a peer sent (supports v1 and v2).
    pub fn decode(bytes: &[u8]) -> Result<Self, CapacityOfferError> {
        if bytes.len() > MAX_REQUEST_WIRE_BYTES {
            return Err(CapacityOfferError::Oversize {
                maximum: MAX_REQUEST_WIRE_BYTES,
            });
        }
        let request: Self =
            serde_json::from_slice(bytes).map_err(|_| CapacityOfferError::Malformed)?;
        if request.schema_version != CAPACITY_OFFER_PAYLOAD_SCHEMA
            && request.schema_version != CAPACITY_OFFER_PAYLOAD_SCHEMA_V2
        {
            return Err(CapacityOfferError::VersionMismatch {
                actual: request.schema_version,
                expected: CAPACITY_OFFER_PAYLOAD_SCHEMA_V2,
            });
        }
        if !is_lower_hex(&request.nonce_hex, 64) {
            return Err(CapacityOfferError::Malformed);
        }
        Ok(request)
    }
}

/// What a helper offers one coordinator, for one request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityOffer {
    pub schema_version: u16,
    pub helper_peer_id: String,
    /// The coordinator this answer is for; another coordinator cannot reuse it.
    pub coordinator_peer_id: String,
    /// The request's nonce, echoed.
    pub nonce_hex: String,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
    /// Hardware backend label (`metal`, `cuda`, `vulkan`, `rocm`, `cpu`).
    pub backend: String,
    /// Bytes of device memory the helper can hold for slices.
    pub usable_bytes: u64,
    /// Devices behind the helper's RPC server.
    pub devices: u8,
    /// Whether the helper's RPC server is running right now.
    pub serving: bool,
    /// Explicit permission to use this helper for public whole-model work.
    /// Omit false so older signed offers retain their original canonical bytes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub public_cluster_work: bool,
    /// The helper's `lucidd` version.
    pub lucid_version: String,
    /// SHA-256 of the helper's pinned RPC server binary, when lucidd manages
    /// it. A coordinator only plans with helpers on its own runtime build.
    pub rpc_runtime_sha256: Option<String>,
    /// Schema v2 only: sanitized human-readable device name (e.g. "Michael's iMac").
    /// Always omitted in v1 wire serialization for strict `deny_unknown_fields`
    /// compatibility with v1 coordinators.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    /// Schema v2 only: sanitized compact hardware summary (e.g. "Apple M1 · 16 GB").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_summary: Option<String>,
}

/// A [`CapacityOffer`] signed by the helper's node identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedCapacityOffer {
    pub offer: CapacityOffer,
    pub signer_pubkey_hex: String,
    pub signature_hex: String,
}

impl SignedCapacityOffer {
    /// Encode for the wire, refusing anything over [`MAX_OFFER_WIRE_BYTES`].
    pub fn encode(&self) -> anyhow::Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > MAX_OFFER_WIRE_BYTES {
            anyhow::bail!("capacity offer exceeds {MAX_OFFER_WIRE_BYTES} bytes");
        }
        Ok(bytes)
    }
}

/// An offer that passed [`verify_capacity_offer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCapacityOffer(CapacityOffer);

impl VerifiedCapacityOffer {
    pub fn offer(&self) -> &CapacityOffer {
        &self.0
    }

    pub fn usable_bytes(&self) -> u64 {
        self.0.usable_bytes
    }

    pub fn expires_at_ms(&self) -> u64 {
        self.0.expires_at_ms
    }
}

/// Live inputs a helper builds its offer from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperCapacity {
    /// Hardware backend label from the probe.
    pub backend: String,
    /// The probe's conservative safe working set (`recommended_max_model_bytes`,
    /// e.g. 65% unified RAM on Metal or 80% VRAM on CUDA). Used as the `Auto`
    /// budget baseline (less [`HELPER_HEADROOM_BYTES`]).
    pub safe_working_set_bytes: u64,
    /// Upper ceiling an explicit operator Allocation / Helper Budget may reach
    /// (`max_memory_budget_bytes`, e.g. 75% unified RAM on Metal or 90% VRAM
    /// on CUDA). When `0`, falls back to `safe_working_set_bytes - HEADROOM`.
    pub max_budget_bytes: u64,
    /// GPU devices the probe found (`0` without a GPU). A helper's RPC
    /// server serves every device it sees; slice planning requires exactly
    /// one GPU per participant.
    pub devices: u8,
}

impl HelperCapacity {
    /// One GPU device and a GPU backend: what a sliced plan's
    /// `--tensor-split` assumes for every participant (one weight each).
    pub fn single_gpu(&self) -> bool {
        self.devices == 1 && !self.backend.eq_ignore_ascii_case("cpu")
    }

    /// Usable bytes for this node given an optional explicit operator budget.
    /// `Auto` (`None`) uses the conservative `safe_working_set_bytes - 1 GiB`
    /// baseline; an explicit budget may raise up to `max_budget_bytes` (the
    /// Allocation slider ceiling) without exceeding hardware safety bounds.
    pub fn effective_budget(&self, operator_budget: Option<u64>) -> u64 {
        effective_helper_budget_with_ceiling(
            operator_budget,
            self.safe_working_set_bytes,
            self.max_budget_bytes,
        )
    }
}

/// The most memory a helper offers when no separate explicit ceiling is given:
/// the operator's budget when set, never more than `safe_working_set_bytes`
/// less [`HELPER_HEADROOM_BYTES`], and never more than 1 TiB.
pub fn effective_helper_budget(operator_budget: Option<u64>, safe_working_set_bytes: u64) -> u64 {
    effective_helper_budget_with_ceiling(operator_budget, safe_working_set_bytes, 0)
}

/// Single source of truth for local/helper memory budgets:
/// - `Auto` (`None`): conservative `safe_working_set_bytes - HELPER_HEADROOM_BYTES`.
/// - Explicit (`Some(budget)`): honored up to `max_budget_bytes.max(auto_budget)`.
///
/// Both are always bounded by [`MAX_OFFER_USABLE_BYTES`] (1 TiB).
pub fn effective_helper_budget_with_ceiling(
    operator_budget: Option<u64>,
    safe_working_set_bytes: u64,
    max_budget_bytes: u64,
) -> u64 {
    let auto_budget = safe_working_set_bytes.saturating_sub(HELPER_HEADROOM_BYTES);
    let explicit_ceiling = max_budget_bytes.max(auto_budget);
    operator_budget
        .map_or(auto_budget, |budget| budget.min(explicit_ceiling))
        .min(MAX_OFFER_USABLE_BYTES)
}

/// Everything a helper needs to answer one request.
#[derive(Debug, Clone)]
pub struct OfferContext<'a> {
    pub coordinator: PeerId,
    pub request: &'a CapacityOfferRequest,
    pub capacity: &'a HelperCapacity,
    pub operator_budget: Option<u64>,
    pub serving: bool,
    pub public_cluster_work: bool,
    pub rpc_runtime_sha256: Option<String>,
    pub device_name: Option<String>,
    pub hardware_summary: Option<String>,
    pub now_ms: u64,
}

/// Build and sign this helper's answer to `context.request`.
pub fn build_capacity_offer(
    identity: &NodeIdentity,
    context: OfferContext<'_>,
) -> anyhow::Result<SignedCapacityOffer> {
    let schema_version = if context.request.schema_version == CAPACITY_OFFER_PAYLOAD_SCHEMA_V2 {
        CAPACITY_OFFER_PAYLOAD_SCHEMA_V2
    } else {
        CAPACITY_OFFER_PAYLOAD_SCHEMA
    };
    let (device_name, hardware_summary) = if schema_version == CAPACITY_OFFER_PAYLOAD_SCHEMA_V2 {
        (
            context
                .device_name
                .as_deref()
                .and_then(crate::node_config::sanitize_device_name),
            context
                .hardware_summary
                .as_deref()
                .and_then(crate::node_config::sanitize_hardware_summary),
        )
    } else {
        (None, None)
    };
    let offer = CapacityOffer {
        schema_version,
        helper_peer_id: peer_id_of(identity).to_string(),
        coordinator_peer_id: context.coordinator.to_string(),
        nonce_hex: context.request.nonce_hex.clone(),
        issued_at_ms: context.now_ms,
        expires_at_ms: context.now_ms.saturating_add(CAPACITY_OFFER_TTL_MS),
        backend: context.capacity.backend.to_ascii_lowercase(),
        usable_bytes: context.capacity.effective_budget(context.operator_budget),
        // Devices behind the RPC server (a CPU-only server still serves one).
        devices: context.capacity.devices.clamp(1, MAX_OFFER_DEVICES),
        serving: context.serving,
        public_cluster_work: context.public_cluster_work,
        lucid_version: env!("CARGO_PKG_VERSION").to_string(),
        rpc_runtime_sha256: context.rpc_runtime_sha256,
        device_name,
        hardware_summary,
    };
    validate_offer_fields(&offer)?;
    sign_capacity_offer(identity, offer)
}

/// Sign `offer` with the helper's node identity.
pub fn sign_capacity_offer(
    identity: &NodeIdentity,
    offer: CapacityOffer,
) -> anyhow::Result<SignedCapacityOffer> {
    let signature = identity.signing_key().sign(&signing_bytes(&offer)?);
    Ok(SignedCapacityOffer {
        offer,
        signer_pubkey_hex: hex::encode(identity.verifying_key().to_bytes()),
        signature_hex: hex::encode(signature.to_bytes()),
    })
}

/// Verify a helper's answer to `request`. See the module docs for the rules.
pub fn verify_capacity_offer(
    bytes: &[u8],
    helper: &PeerId,
    coordinator: &PeerId,
    request: &CapacityOfferRequest,
    now_ms: u64,
) -> Result<VerifiedCapacityOffer, CapacityOfferError> {
    if bytes.len() > MAX_OFFER_WIRE_BYTES {
        return Err(CapacityOfferError::Oversize {
            maximum: MAX_OFFER_WIRE_BYTES,
        });
    }
    let signed: SignedCapacityOffer =
        serde_json::from_slice(bytes).map_err(|_| CapacityOfferError::Malformed)?;
    let offer = &signed.offer;
    let expected_schema = request.schema_version;
    if (expected_schema != CAPACITY_OFFER_PAYLOAD_SCHEMA
        && expected_schema != CAPACITY_OFFER_PAYLOAD_SCHEMA_V2)
        || offer.schema_version != expected_schema
    {
        return Err(CapacityOfferError::VersionMismatch {
            actual: offer.schema_version,
            expected: expected_schema,
        });
    }
    if offer.helper_peer_id != helper.to_string() {
        return Err(CapacityOfferError::WrongHelper);
    }
    if offer.coordinator_peer_id != coordinator.to_string() {
        return Err(CapacityOfferError::WrongCoordinator);
    }
    let key = verifying_key_from_hex(&signed.signer_pubkey_hex)
        .ok_or(CapacityOfferError::SignerMismatch)?;
    if peer_id_of_key(&key).as_ref() != Some(helper) {
        return Err(CapacityOfferError::SignerMismatch);
    }
    let signature = hex::decode(&signed.signature_hex)
        .ok()
        .and_then(|bytes| Signature::from_slice(&bytes).ok())
        .ok_or(CapacityOfferError::BadSignature)?;
    key.verify_strict(
        &signing_bytes(offer).map_err(|_| CapacityOfferError::Malformed)?,
        &signature,
    )
    .map_err(|_| CapacityOfferError::BadSignature)?;
    if offer.nonce_hex != request.nonce_hex {
        return Err(CapacityOfferError::NonceMismatch);
    }
    if offer.issued_at_ms > now_ms.saturating_add(CAPACITY_OFFER_MAX_CLOCK_SKEW_MS) {
        return Err(CapacityOfferError::NotYetValid);
    }
    if offer.expires_at_ms <= now_ms {
        return Err(CapacityOfferError::Expired);
    }
    if offer.expires_at_ms <= offer.issued_at_ms
        || offer.expires_at_ms - offer.issued_at_ms > CAPACITY_OFFER_TTL_MS
    {
        return Err(CapacityOfferError::ValidityTooLong);
    }
    validate_offer_fields(offer)?;
    Ok(VerifiedCapacityOffer(signed.offer))
}

fn validate_offer_fields(offer: &CapacityOffer) -> Result<(), CapacityOfferError> {
    if offer.usable_bytes > MAX_OFFER_USABLE_BYTES {
        return Err(CapacityOfferError::UsableBytesTooLarge);
    }
    if !OFFER_BACKENDS.contains(&offer.backend.as_str()) {
        return Err(CapacityOfferError::InvalidBackend);
    }
    if !(1..=MAX_OFFER_DEVICES).contains(&offer.devices) {
        return Err(CapacityOfferError::InvalidDevices);
    }
    let version_ok = !offer.lucid_version.is_empty()
        && offer.lucid_version.len() <= MAX_VERSION_TAG_BYTES
        && offer
            .lucid_version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b));
    let runtime_ok = offer
        .rpc_runtime_sha256
        .as_deref()
        .is_none_or(|sha| is_lower_hex(sha, 64));
    let metadata_ok = if offer.schema_version == CAPACITY_OFFER_PAYLOAD_SCHEMA {
        offer.device_name.is_none() && offer.hardware_summary.is_none()
    } else {
        let name_ok = offer.device_name.as_deref().is_none_or(|name| {
            !name.is_empty()
                && name.chars().count() <= crate::node_config::MAX_DEVICE_NAME_LEN
                && !name.chars().any(char::is_control)
        });
        let hw_ok = offer.hardware_summary.as_deref().is_none_or(|hw| {
            !hw.is_empty()
                && hw.chars().count() <= crate::node_config::MAX_HARDWARE_SUMMARY_LEN
                && !hw.chars().any(char::is_control)
        });
        name_ok && hw_ok
    };
    if !version_ok || !runtime_ok || !metadata_ok || !is_lower_hex(&offer.nonce_hex, 64) {
        return Err(CapacityOfferError::InvalidVersionTag);
    }
    Ok(())
}

fn signing_bytes(offer: &CapacityOffer) -> anyhow::Result<Vec<u8>> {
    let mut bytes = SIGNING_DOMAIN.to_vec();
    serde_json::to_writer(&mut bytes, offer)?;
    Ok(bytes)
}

fn is_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn verifying_key_from_hex(hex_key: &str) -> Option<VerifyingKey> {
    let bytes: [u8; 32] = hex::decode(hex_key).ok()?.try_into().ok()?;
    VerifyingKey::from_bytes(&bytes).ok()
}

pub(crate) fn peer_id_of_key(key: &VerifyingKey) -> Option<PeerId> {
    use phase_net::libp2p_identity::{ed25519, PublicKey};
    let public = ed25519::PublicKey::try_from_bytes(&key.to_bytes()).ok()?;
    Some(PeerId::from(PublicKey::from(public)))
}

/// The libp2p PeerId of a node identity.
pub fn peer_id_of(identity: &NodeIdentity) -> PeerId {
    peer_id_of_key(&identity.verifying_key())
        .expect("NodeIdentity always holds a valid Ed25519 public key")
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000_000;

    fn capacity() -> HelperCapacity {
        HelperCapacity {
            backend: "cuda".to_string(),
            safe_working_set_bytes: 13 << 30,
            max_budget_bytes: 0,
            devices: 1,
        }
    }

    struct Exchange {
        helper: NodeIdentity,
        coordinator: PeerId,
        request: CapacityOfferRequest,
    }

    fn exchange() -> Exchange {
        Exchange {
            helper: NodeIdentity::generate(),
            coordinator: peer_id_of(&NodeIdentity::generate()),
            request: CapacityOfferRequest::with_nonce([7; 32]),
        }
    }

    fn answer(exchange: &Exchange) -> SignedCapacityOffer {
        build_capacity_offer(
            &exchange.helper,
            OfferContext {
                coordinator: exchange.coordinator,
                request: &exchange.request,
                capacity: &capacity(),
                operator_budget: None,
                serving: true,
                public_cluster_work: false,
                rpc_runtime_sha256: Some("ab".repeat(32)),
                device_name: Some("Helper Box".to_string()),
                hardware_summary: Some("RTX 5060 Ti · 16 GB".to_string()),
                now_ms: NOW,
            },
        )
        .unwrap()
    }

    fn verify(
        exchange: &Exchange,
        signed: &SignedCapacityOffer,
        now_ms: u64,
    ) -> Result<VerifiedCapacityOffer, CapacityOfferError> {
        verify_capacity_offer(
            &serde_json::to_vec(signed).unwrap(),
            &peer_id_of(&exchange.helper),
            &exchange.coordinator,
            &exchange.request,
            now_ms,
        )
    }

    /// Re-sign a tampered offer with the helper's real key, so only the
    /// field under test is wrong.
    fn resigned(
        exchange: &Exchange,
        mutate: impl FnOnce(&mut CapacityOffer),
    ) -> SignedCapacityOffer {
        let mut offer = answer(exchange).offer;
        mutate(&mut offer);
        sign_capacity_offer(&exchange.helper, offer).unwrap()
    }

    #[test]
    fn a_fresh_signed_offer_verifies() {
        let exchange = exchange();
        let signed = answer(&exchange);
        assert!(signed.encode().unwrap().len() <= MAX_OFFER_WIRE_BYTES);
        let verified = verify(&exchange, &signed, NOW + 1_000).expect("valid offer");
        // 13 GiB safe working set minus 1 GiB headroom.
        assert_eq!(verified.usable_bytes(), 12 << 30);
        assert_eq!(verified.offer().backend, "cuda");
        assert_eq!(verified.offer().devices, 1);
        assert!(verified.offer().serving);
        assert_eq!(verified.expires_at_ms(), NOW + CAPACITY_OFFER_TTL_MS);
    }

    #[test]
    fn public_cluster_consent_is_signed_and_legacy_absence_is_false() {
        let exchange = exchange();
        let legacy = answer(&exchange);
        assert!(!String::from_utf8(legacy.encode().unwrap())
            .unwrap()
            .contains("public_cluster_work"));
        assert!(
            !verify(&exchange, &legacy, NOW)
                .unwrap()
                .offer()
                .public_cluster_work
        );
        let mut consenting = resigned(&exchange, |offer| offer.public_cluster_work = true);
        assert!(
            verify(&exchange, &consenting, NOW)
                .unwrap()
                .offer()
                .public_cluster_work
        );
        consenting.offer.public_cluster_work = false;
        assert_eq!(
            verify(&exchange, &consenting, NOW),
            Err(CapacityOfferError::BadSignature)
        );
    }

    #[test]
    fn an_answer_to_another_request_is_a_replay() {
        let exchange = exchange();
        let signed = answer(&exchange);
        let other = CapacityOfferRequest::with_nonce([8; 32]);
        assert_eq!(
            verify_capacity_offer(
                &serde_json::to_vec(&signed).unwrap(),
                &peer_id_of(&exchange.helper),
                &exchange.coordinator,
                &other,
                NOW,
            ),
            Err(CapacityOfferError::NonceMismatch)
        );
    }

    #[test]
    fn expired_future_and_overlong_offers_are_refused() {
        let exchange = exchange();
        let signed = answer(&exchange);
        assert_eq!(
            verify(&exchange, &signed, NOW + CAPACITY_OFFER_TTL_MS),
            Err(CapacityOfferError::Expired)
        );
        assert_eq!(
            verify(
                &exchange,
                &signed,
                NOW - CAPACITY_OFFER_MAX_CLOCK_SKEW_MS - 1
            ),
            Err(CapacityOfferError::NotYetValid)
        );
        let overlong = resigned(&exchange, |offer| {
            offer.expires_at_ms = offer.issued_at_ms + CAPACITY_OFFER_TTL_MS + 1;
        });
        assert_eq!(
            verify(&exchange, &overlong, NOW),
            Err(CapacityOfferError::ValidityTooLong)
        );
    }

    #[test]
    fn offers_from_the_wrong_helper_or_signer_are_refused() {
        let exchange = exchange();
        let signed = answer(&exchange);
        // Answered by someone else.
        let stranger = peer_id_of(&NodeIdentity::generate());
        assert_eq!(
            verify_capacity_offer(
                &serde_json::to_vec(&signed).unwrap(),
                &stranger,
                &exchange.coordinator,
                &exchange.request,
                NOW,
            ),
            Err(CapacityOfferError::WrongHelper)
        );
        // Addressed to another coordinator.
        assert_eq!(
            verify_capacity_offer(
                &serde_json::to_vec(&signed).unwrap(),
                &peer_id_of(&exchange.helper),
                &stranger,
                &exchange.request,
                NOW,
            ),
            Err(CapacityOfferError::WrongCoordinator)
        );
        // Claims to be the helper but is signed by another key.
        let impostor =
            sign_capacity_offer(&NodeIdentity::generate(), signed.offer.clone()).unwrap();
        assert_eq!(
            verify(&exchange, &impostor, NOW),
            Err(CapacityOfferError::SignerMismatch)
        );
        // Tampered after signing.
        let mut tampered = signed.clone();
        tampered.offer.usable_bytes += 1;
        assert_eq!(
            verify(&exchange, &tampered, NOW),
            Err(CapacityOfferError::BadSignature)
        );
        let mut garbage = signed;
        garbage.signature_hex = "00".repeat(64);
        assert_eq!(
            verify(&exchange, &garbage, NOW),
            Err(CapacityOfferError::BadSignature)
        );
    }

    #[test]
    fn oversized_and_malformed_payloads_are_refused() {
        let exchange = exchange();
        let oversized = vec![b' '; MAX_OFFER_WIRE_BYTES + 1];
        assert_eq!(
            verify_capacity_offer(
                &oversized,
                &peer_id_of(&exchange.helper),
                &exchange.coordinator,
                &exchange.request,
                NOW,
            ),
            Err(CapacityOfferError::Oversize {
                maximum: MAX_OFFER_WIRE_BYTES
            })
        );
        let mut value = serde_json::to_value(answer(&exchange)).unwrap();
        value["offer"]["unexpected"] = serde_json::json!(true);
        assert_eq!(
            verify_capacity_offer(
                &serde_json::to_vec(&value).unwrap(),
                &peer_id_of(&exchange.helper),
                &exchange.coordinator,
                &exchange.request,
                NOW,
            ),
            Err(CapacityOfferError::Malformed)
        );
        // A bloated runtime tag cannot be signed into a valid offer either.
        let mut offer = answer(&exchange).offer;
        offer.lucid_version = "v".repeat(4_000);
        let signed = sign_capacity_offer(&exchange.helper, offer).unwrap();
        assert!(signed.encode().is_err());
    }

    #[test]
    fn usable_bytes_over_one_tebibyte_are_refused() {
        let exchange = exchange();
        let greedy = resigned(&exchange, |offer| {
            offer.usable_bytes = MAX_OFFER_USABLE_BYTES + 1;
        });
        assert_eq!(
            verify(&exchange, &greedy, NOW),
            Err(CapacityOfferError::UsableBytesTooLarge)
        );
        let exactly = resigned(&exchange, |offer| {
            offer.usable_bytes = MAX_OFFER_USABLE_BYTES
        });
        assert!(verify(&exchange, &exactly, NOW).is_ok());
    }

    #[test]
    fn schema_mismatches_are_refused_for_offers_and_requests() {
        let exchange = exchange();
        let future = resigned(&exchange, |offer| offer.schema_version += 1);
        assert_eq!(
            verify(&exchange, &future, NOW),
            Err(CapacityOfferError::VersionMismatch {
                actual: CAPACITY_OFFER_PAYLOAD_SCHEMA + 1,
                expected: CAPACITY_OFFER_PAYLOAD_SCHEMA,
            })
        );
        let mut request = CapacityOfferRequest::with_nonce([1; 32]);
        assert_eq!(
            CapacityOfferRequest::decode(&request.encode().unwrap()),
            Ok(request.clone())
        );
        request.schema_version = CAPACITY_OFFER_PAYLOAD_SCHEMA_V2 + 1;
        assert!(matches!(
            CapacityOfferRequest::decode(&request.encode().unwrap()),
            Err(CapacityOfferError::VersionMismatch { .. })
        ));
        for bad in [
            br#"{"schema_version":1,"nonce_hex":"zz"}"#.to_vec(),
            br#"{"schema_version":1,"nonce_hex":"00","model":"x"}"#.to_vec(),
            vec![b' '; MAX_REQUEST_WIRE_BYTES + 1],
        ] {
            assert!(CapacityOfferRequest::decode(&bad).is_err());
        }
    }

    #[test]
    fn bounded_fields_are_enforced() {
        let exchange = exchange();
        for (mutate, expected) in [
            (
                Box::new(|offer: &mut CapacityOffer| offer.backend = "quantum".into())
                    as Box<dyn Fn(&mut CapacityOffer)>,
                CapacityOfferError::InvalidBackend,
            ),
            (
                Box::new(|offer: &mut CapacityOffer| offer.devices = 0),
                CapacityOfferError::InvalidDevices,
            ),
            (
                Box::new(|offer: &mut CapacityOffer| {
                    offer.rpc_runtime_sha256 = Some("not-a-digest".into())
                }),
                CapacityOfferError::InvalidVersionTag,
            ),
        ] {
            let signed = resigned(&exchange, mutate);
            assert_eq!(verify(&exchange, &signed, NOW), Err(expected));
        }
        assert!(CapacityOfferRequest::random().unwrap().nonce_hex.len() == 64);
    }

    #[test]
    fn the_helper_budget_never_exceeds_the_measured_safe_working_set() {
        let safe = 16_u64 << 30;
        assert_eq!(effective_helper_budget(None, safe), 15 << 30);
        assert_eq!(effective_helper_budget(Some(8 << 30), safe), 8 << 30);
        assert_eq!(
            effective_helper_budget(Some(64 << 30), safe),
            15 << 30,
            "an operator cannot offer more than the hardware holds"
        );
        assert_eq!(effective_helper_budget(None, 512 << 20), 0);
        assert_eq!(
            effective_helper_budget(None, u64::MAX),
            MAX_OFFER_USABLE_BYTES
        );
    }

    #[test]
    fn explicit_budget_honors_max_memory_ceiling_while_auto_stays_conservative() {
        // 128 GiB Metal host: Auto = 65% (83 GiB) - 1 GiB = 82 GiB;
        // explicit slider may go up to 75% (96 GiB).
        let cap = HelperCapacity {
            backend: "metal".to_string(),
            safe_working_set_bytes: 83 << 30,
            max_budget_bytes: 96 << 30,
            devices: 1,
        };
        assert_eq!(cap.effective_budget(None), 82 << 30);
        assert_eq!(cap.effective_budget(Some(70 << 30)), 70 << 30);
        assert_eq!(cap.effective_budget(Some(90 << 30)), 90 << 30);
        assert_eq!(cap.effective_budget(Some(120 << 30)), 96 << 30);
    }

    #[test]
    fn v2_offers_carry_sanitized_device_metadata_while_v1_omits_it_for_compatibility() {
        let mut ex = exchange();
        let v1_signed = answer(&ex);
        let v1_json = String::from_utf8(v1_signed.encode().unwrap()).unwrap();
        assert!(!v1_json.contains("device_name"));
        assert!(!v1_json.contains("hardware_summary"));
        let v1_verified = verify(&ex, &v1_signed, NOW).unwrap();
        assert_eq!(
            v1_verified.offer().schema_version,
            CAPACITY_OFFER_PAYLOAD_SCHEMA
        );
        assert_eq!(v1_verified.offer().device_name, None);
        assert_eq!(v1_verified.offer().hardware_summary, None);

        ex.request =
            CapacityOfferRequest::with_nonce_and_schema([9; 32], CAPACITY_OFFER_PAYLOAD_SCHEMA_V2);
        let v2_signed = answer(&ex);
        let v2_verified = verify(&ex, &v2_signed, NOW).unwrap();
        assert_eq!(
            v2_verified.offer().schema_version,
            CAPACITY_OFFER_PAYLOAD_SCHEMA_V2
        );
        assert_eq!(
            v2_verified.offer().device_name.as_deref(),
            Some("Helper Box")
        );
        assert_eq!(
            v2_verified.offer().hardware_summary.as_deref(),
            Some("RTX 5060 Ti · 16 GB")
        );

        // Control chars in v2 metadata must fail strict verification.
        let mut bad = v2_signed.offer.clone();
        bad.device_name = Some("Bad\x07Name".to_string());
        let bad_signed = sign_capacity_offer(&ex.helper, bad).unwrap();
        assert_eq!(
            verify(&ex, &bad_signed, NOW),
            Err(CapacityOfferError::InvalidVersionTag)
        );
    }
}
