// SPDX-License-Identifier: AGPL-3.0-or-later

//! Private local control and delegated enrollment for LUCID consumers.
//!
//! Invitations are explicit operator grants. The invitation's delegation seed
//! is given privately to its recipient; only public keys and signed requests
//! cross the existing DHT. Enrollment never enables anonymous execution and
//! never bypasses the router's signer/transport, model, or resource checks.

use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use futures::stream::{self, StreamExt};
use phase_identity::NodeIdentity;
use phase_net::PeerId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::task::JoinHandle;

use crate::policy::PolicyEngine;
use crate::registry::{peer_id_from_ed25519_pubkey, DhtTransport};

const SCHEMA: u32 = 1;
const MAX_INVITATION_BYTES: usize = 8 * 1024;
const MAX_RECORD_BYTES: usize = 8 * 1024;
const MAX_RECORDS: usize = 8;
const MAX_PENDING_INVITES: usize = 8;
const MAX_GRANTS: usize = 1024;
const MAX_STORE_BYTES: usize = 1024 * 1024;
const MAX_INVITE_TTL_SECS: u64 = 3600;
const GRANT_TTL_SECS: u64 = 30 * 24 * 3600;
/// Bounded clock-skew tolerance for interactive pairing grants so a freshly
/// booted peer whose clock is slightly ahead of NTP does not fail post-SAS
/// verification relative to the 30-day `GRANT_TTL_SECS`.
const PAIR_GRANT_CLOCK_SKEW_SECS: u64 = 300;
// Must exceed phase-net's 10s DISCOVERY_OPERATION_TIMEOUT so WAN Kademlia
// PutRecord/GetRecord calls across NATted or --outbound-only fleets flush
// collected records rather than timing out prematurely.
const QUERY_DEADLINE: Duration = Duration::from_secs(15);
const ENROLLMENT_DEADLINE: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const INVITE_DOMAIN: &str = "phase/lucid-enrollment/invitation/v1";
const REQUEST_DOMAIN: &str = "phase/lucid-enrollment/request/v1";
const APPROVAL_DOMAIN: &str = "phase/lucid-enrollment/approval/v1";
const RECENT_JOINS_CAP: usize = 10;
const UNIVERSAL_JOIN_URL: &str = "https://phasebased.net/join";
/// Every accepted link form carries the same base64url token. A web link keeps
/// it in the fragment, which browsers never send to the server; parsing here is
/// purely local and never fetches anything.
const INVITATION_LINK_PREFIXES: [&str; 4] = [
    "lucid://join/",
    "https://phasebased.net/join#",
    "https://phasebased.net/join/#",
    "https://phasebased.net/join.html#",
];

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InvitationDescriptor {
    schema: u32,
    issuer: String,
    id: String,
    delegation_key: String,
    expires_at: u64,
    grant_expires_at: u64,
    /// The issuer's signed offer to also join the recipient's circle. Omitted
    /// when false, so v0.3.1 descriptors and their signatures are unchanged and
    /// a relay cannot turn a one-way invitation into a mutual one.
    #[serde(default, skip_serializing_if = "is_false")]
    mutual: bool,
}

// No Debug implementation: this value contains the private delegation seed.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Invitation {
    descriptor: InvitationDescriptor,
    issuer_signature: String,
    delegation_seed: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestBody {
    schema: u32,
    issuer: String,
    invitation_id: String,
    requester: String,
    expires_at: u64,
    /// The joiner's consent to a mutual circle, signed by both request keys.
    /// It fixes whether `reciprocal_approval` must be present, so a relay can
    /// neither strip the joiner's grant nor graft one onto a one-way request.
    #[serde(default, skip_serializing_if = "is_false")]
    mutual: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollmentRequest {
    body: RequestBody,
    delegation_signature: String,
    requester_signature: String,
    /// The joiner's own grant back to the issuer, bound to this invitation and
    /// to the request above. Present only on an accepted mutual invitation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reciprocal_approval: Option<Approval>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalBody {
    schema: u32,
    issuer: String,
    invitation_id: String,
    requester: String,
    request_hash: String,
    expires_at: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Approval {
    body: ApprovalBody,
    issuer_signature: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IssuedInvitation {
    descriptor: InvitationDescriptor,
    claimed_requester: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    schema: u32,
    owner: String,
    issued: Vec<IssuedInvitation>,
    grants: Vec<ApprovalBody>,
    received: Vec<Approval>,
}

impl Ledger {
    fn active_issued_grants(&self) -> impl Iterator<Item = &ApprovalBody> {
        let now = unix_seconds();
        self.grants
            .iter()
            .filter(move |grant| grant.issuer == self.owner && grant.expires_at > now)
    }
}

/// Keep one approval per issuer: a newer approval replaces the older one.
fn push_received(ledger: &mut Ledger, approval: Approval, now: u64) -> Result<()> {
    ledger.received.retain(|x| x.body.expires_at > now);
    ledger
        .received
        .retain(|x| x.body.issuer != approval.body.issuer);
    if ledger.received.len() >= MAX_GRANTS {
        bail!("enrollment grant limit reached")
    }
    ledger.received.push(approval);
    Ok(())
}

/// The outcome of [`EnrollmentStore::claim`]. `newly_granted` is false when a
/// re-polled request matches a grant that was already issued.
struct Claim {
    grant: ApprovalBody,
    newly_granted: bool,
    mutual: bool,
}

/// One atomic ledger holds invitation consumption and its resulting grant.
/// Policy readers consult only grants issued by this ledger's own node.
pub struct EnrollmentStore {
    path: PathBuf,
    ledger: Mutex<Ledger>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct RevokePeerSummary {
    pub removed_issued_grants: usize,
    pub removed_received_grants: usize,
    pub removed_pending_invitations: usize,
}

impl EnrollmentStore {
    fn open(path: PathBuf, owner: String) -> Result<Self> {
        ensure_parent(&path)?;
        let ledger = match read_private(&path, MAX_STORE_BYTES)? {
            Some(bytes) => {
                let ledger: Ledger =
                    serde_json::from_slice(&bytes).context("invalid enrollment ledger")?;
                if ledger.schema != SCHEMA || ledger.owner != owner {
                    bail!("enrollment ledger does not match the node identity");
                }
                validate_ledger(&ledger)?;
                ledger
            }
            None => Ledger {
                schema: SCHEMA,
                owner,
                issued: Vec::new(),
                grants: Vec::new(),
                received: Vec::new(),
            },
        };
        Ok(Self {
            path,
            ledger: Mutex::new(ledger),
        })
    }

    /// Expired grants cannot authorize a request, including after restart.
    pub fn is_authorized(&self, requester: &str) -> bool {
        let Ok(ledger) = self.ledger.lock() else {
            return false;
        };
        let mut grants = ledger.active_issued_grants();
        grants.any(|grant| grant.requester.eq_ignore_ascii_case(requester))
    }

    /// Durable per-peer revocation: removes all issued grants, received grants,
    /// and claimed invitations belonging to `target_peer` and persists atomically.
    pub fn revoke_peer(&self, target_peer: &PeerId) -> Result<RevokePeerSummary> {
        let peer_matches_hex = |key_hex: &str| -> bool {
            decode_key(key_hex)
                .ok()
                .and_then(|raw| peer_id_from_ed25519_pubkey(&raw).ok())
                .is_some_and(|peer| &peer == target_peer)
        };
        let mut ledger = self
            .ledger
            .lock()
            .map_err(|_| anyhow!("enrollment ledger unavailable"))?;
        let mut next = ledger.clone();
        let before_grants = next.grants.len();
        next.grants.retain(|g| !peer_matches_hex(&g.requester));
        let removed_issued_grants = before_grants.saturating_sub(next.grants.len());

        let before_received = next.received.len();
        next.received.retain(|a| !peer_matches_hex(&a.body.issuer));
        let removed_received_grants = before_received.saturating_sub(next.received.len());

        let before_issued = next.issued.len();
        next.issued.retain(|inv| {
            !inv.claimed_requester
                .as_deref()
                .is_some_and(peer_matches_hex)
        });
        let removed_pending_invitations = before_issued.saturating_sub(next.issued.len());

        self.persist(&next)?;
        *ledger = next;
        Ok(RevokePeerSummary {
            removed_issued_grants,
            removed_received_grants,
            removed_pending_invitations,
        })
    }

    fn persist(&self, ledger: &Ledger) -> Result<()> {
        let bytes = serde_json::to_vec(ledger)?;
        if bytes.len() > MAX_STORE_BYTES {
            bail!("enrollment ledger size limit reached")
        }
        atomic_private_write(&self.path, &bytes)
    }

    fn register_invitation(&self, descriptor: InvitationDescriptor) -> Result<()> {
        let mut ledger = self
            .ledger
            .lock()
            .map_err(|_| anyhow!("enrollment ledger unavailable"))?;
        let mut next = ledger.clone();
        let now = unix_seconds();
        next.issued.retain(|x| x.descriptor.expires_at > now);
        next.grants.retain(|x| x.expires_at > now);
        next.received.retain(|x| x.body.expires_at > now);
        if next.issued.len() >= MAX_PENDING_INVITES {
            bail!("outstanding invitation limit reached")
        }
        next.issued.push(IssuedInvitation {
            descriptor,
            claimed_requester: None,
        });
        self.persist(&next)?;
        *ledger = next;
        Ok(())
    }

    fn pending_invitations(&self) -> Vec<InvitationDescriptor> {
        let Ok(ledger) = self.ledger.lock() else {
            return Vec::new();
        };
        let now = unix_seconds();
        ledger
            .issued
            .iter()
            .filter(|x| x.descriptor.expires_at > now)
            .take(MAX_PENDING_INVITES)
            .map(|x| x.descriptor.clone())
            .collect()
    }

    /// Consume an invitation for one requester. A mutual request's reciprocal
    /// grant is validated first and stored in the same atomic write as the
    /// issued grant, so either both directions persist or neither does.
    fn claim(&self, request: &EnrollmentRequest, now: u64) -> Result<Claim> {
        let mut ledger = self
            .ledger
            .lock()
            .map_err(|_| anyhow!("enrollment ledger unavailable"))?;
        let mut next = ledger.clone();
        let owner = next.owner.clone();
        let invitation = next
            .issued
            .iter_mut()
            .find(|x| x.descriptor.id == request.body.invitation_id)
            .ok_or_else(|| anyhow!("invitation is not recognized"))?;
        validate_request(request, &invitation.descriptor, now)?;
        let reciprocal = validate_reciprocal(request, &invitation.descriptor, &owner, now)?;
        if invitation
            .claimed_requester
            .as_ref()
            .is_some_and(|key| key != &request.body.requester)
        {
            bail!("invitation has already been claimed");
        }
        let request_hash = request_hash(request)?;
        if let Some(grant) = next.grants.iter().find(|g| g.request_hash == request_hash) {
            return Ok(Claim {
                grant: grant.clone(),
                newly_granted: false,
                mutual: reciprocal.is_some(),
            });
        }
        next.grants.retain(|x| x.expires_at > now);
        if next.grants.len() >= MAX_GRANTS {
            bail!("enrollment grant limit reached")
        }
        invitation.claimed_requester = Some(request.body.requester.clone());
        let grant = ApprovalBody {
            schema: SCHEMA,
            issuer: invitation.descriptor.issuer.clone(),
            invitation_id: invitation.descriptor.id.clone(),
            requester: request.body.requester.clone(),
            request_hash,
            expires_at: invitation.descriptor.grant_expires_at,
        };
        next.grants.push(grant.clone());
        if let Some(reciprocal) = reciprocal {
            push_received(&mut next, reciprocal.clone(), now)?;
        }
        self.persist(&next)?;
        *ledger = next;
        Ok(Claim {
            grant,
            newly_granted: true,
            mutual: reciprocal.is_some(),
        })
    }

    /// Store the issuer's approval. On a mutual enrollment, this device's own
    /// grant back to the issuer is recorded here, in the same atomic write and
    /// only once the issuer has approved: a failed or timed-out mutual
    /// enrollment never leaves a dangling grant.
    fn accept_approval(&self, approval: Approval, reciprocal: Option<ApprovalBody>) -> Result<()> {
        self.store_approvals(Some(approval), reciprocal)
    }

    fn store_approvals(
        &self,
        received: Option<Approval>,
        issued: Option<ApprovalBody>,
    ) -> Result<()> {
        let mut ledger = self
            .ledger
            .lock()
            .map_err(|_| anyhow!("enrollment ledger unavailable"))?;
        let mut next = ledger.clone();
        let now = unix_seconds();
        if let Some(approval) = received {
            push_received(&mut next, approval, now)?;
        }
        if let Some(grant) = issued {
            next.grants.retain(|x| x.expires_at > now);
            if !next
                .grants
                .iter()
                .any(|g| g.request_hash == grant.request_hash)
            {
                if next.grants.len() >= MAX_GRANTS {
                    bail!("enrollment grant limit reached")
                }
                next.grants.push(grant);
            }
        }
        self.persist(&next)?;
        *ledger = next;
        Ok(())
    }

    fn has_received_grant(&self) -> bool {
        self.ledger.lock().ok().is_some_and(|l| {
            l.received
                .iter()
                .any(|a| a.body.expires_at > unix_seconds())
        })
    }

    /// A client may distinguish verified membership from mere discovery.
    pub fn authorized_publisher(&self, public_key: &[u8; 32]) -> bool {
        let issuer = hex(public_key);
        self.ledger.lock().ok().is_some_and(|l| {
            l.received
                .iter()
                .any(|a| a.body.issuer == issuer && a.body.expires_at > unix_seconds())
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct EnrollmentStatus {
    pub state: String,
    pub message: String,
}

impl EnrollmentStatus {
    fn new(state: &str, message: &str) -> Self {
        Self {
            state: state.into(),
            message: message.into(),
        }
    }
}

#[derive(Serialize)]
pub struct InvitationResponse {
    /// Non-secret 32-char hex invitation identifier used to correlate join confirmations.
    pub invitation_id: String,
    /// Sensitive bearer invitation: only return to an authenticated local operator.
    pub invitation: String,
    /// The same bearer token as a web link. It travels in the URL fragment,
    /// which browsers never send to phasebased.net.
    pub universal_url: String,
    pub expires_at: u64,
    pub grant_expires_at: u64,
    pub mutual: bool,
}

/// Read-only result of checking an invitation before joining. Carries no
/// secret material: only a short fingerprint of the issuer's public key.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct InviteInspection {
    pub valid: bool,
    pub error: Option<String>,
    pub mutual: bool,
    pub expires_at: Option<u64>,
    pub issuer_fingerprint: Option<String>,
    pub issuer_peer_id: Option<String>,
}

/// A device that enrolled through one of this node's invitations.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct RecentJoinEvent {
    pub invitation_id: String,
    pub peer_id: String,
    pub mutual: bool,
    pub joined_at: u64,
}

/// Local app-control state. Tokens and invitation seeds have no Debug output.
pub struct ConsumerControl {
    identity: NodeIdentity,
    transport: Arc<dyn DhtTransport>,
    store: Arc<EnrollmentStore>,
    token: String,
    bridge_token: String,
    bridge_registry: Arc<crate::capability_bridge::BridgeRegistry>,
    enrollment: RwLock<EnrollmentStatus>,
    enrolling: std::sync::atomic::AtomicBool,
    /// In memory only, oldest first, at most `RECENT_JOINS_CAP` entries.
    recent_joins: Mutex<VecDeque<RecentJoinEvent>>,
}

/// One permit owns the in-flight flag, including across cancelled futures.
/// It moves from the publishing future into the approval task on success.
struct EnrollmentPermit(std::sync::Weak<ConsumerControl>);

impl Drop for EnrollmentPermit {
    fn drop(&mut self) {
        if let Some(control) = self.0.upgrade() {
            control
                .enrolling
                .store(false, std::sync::atomic::Ordering::Release);
        }
    }
}

impl ConsumerControl {
    /// Load private control state and attach this node's durable operator grants.
    pub fn open(
        identity: NodeIdentity,
        transport: Arc<dyn DhtTransport>,
        policy: Arc<PolicyEngine>,
        ledger_path: PathBuf,
        token_path: PathBuf,
    ) -> Result<Arc<Self>> {
        let bridge_token_path = token_path.with_file_name("bridge.token");
        Self::open_with_bridge_token(
            identity,
            transport,
            policy,
            ledger_path,
            token_path,
            bridge_token_path,
        )
    }

    /// The bridge credential has a distinct file, secret, and authorizer.
    pub fn open_with_bridge_token(
        identity: NodeIdentity,
        transport: Arc<dyn DhtTransport>,
        policy: Arc<PolicyEngine>,
        ledger_path: PathBuf,
        token_path: PathBuf,
        bridge_token_path: PathBuf,
    ) -> Result<Arc<Self>> {
        let token = control_token(&token_path)?;
        let bridge_token = control_token(&bridge_token_path)?;
        if token_matches(&bridge_token, &token)
            || bool::from(decode_key(&bridge_token)?.ct_eq(&identity.signing_key().to_bytes()))
        {
            bail!("bridge token must not reuse the control credential or identity secret");
        }
        let bridge_registry = Arc::new(crate::capability_bridge::BridgeRegistry::new()?);
        let store = Arc::new(EnrollmentStore::open(
            ledger_path,
            hex(&identity.peer_id_bytes()),
        )?);
        let initial = if store.has_received_grant() {
            EnrollmentStatus::new("authorized", "Enrollment is active.")
        } else {
            EnrollmentStatus::new(
                "idle",
                "Join with an operator invitation to request access.",
            )
        };
        policy.attach_enrollment_store(Arc::clone(&store));
        Ok(Arc::new(Self {
            identity,
            transport,
            store,
            token,
            bridge_token,
            bridge_registry,
            enrollment: RwLock::new(initial),
            enrolling: std::sync::atomic::AtomicBool::new(false),
            recent_joins: Mutex::new(VecDeque::with_capacity(RECENT_JOINS_CAP)),
        }))
    }

    /// Prove possession of the control token without exposing it to the HTTP layer.
    pub(crate) fn readiness_hmac(&self, nonce: &str) -> String {
        use ring::hmac;
        let key = hmac::Key::new(hmac::HMAC_SHA256, self.token.as_bytes());
        let message = format!("phase-lucid-ready-v1:{nonce}");
        hex(hmac::sign(&key, message.as_bytes()).as_ref())
    }

    /// The token is compared without an early per-byte mismatch return.
    pub fn authorize_bearer(&self, authorization: &str) -> bool {
        let Some(value) = authorization.strip_prefix("Bearer ") else {
            return false;
        };
        token_matches(value, &self.token)
    }

    /// Bridge bearer recognition is separate from full control authorization.
    /// Recognize case-insensitive bearer schemes so other, unauthenticated
    /// routes can explicitly reject the scoped credential as well.
    pub fn authorize_bridge_bearer(&self, authorization: &str) -> bool {
        let mut parts = authorization.split_ascii_whitespace();
        matches!((parts.next(), parts.next(), parts.next()), (Some(scheme), Some(value), None)
            if scheme.eq_ignore_ascii_case("Bearer") && token_matches(value, &self.bridge_token))
    }

    /// Detect a scoped credential even in a malformed or comma-combined
    /// Authorization header so it cannot reach another handler that ignores
    /// authentication (e.g. local chat).
    pub fn contains_bridge_credential(&self, authorization: &[u8]) -> bool {
        authorization
            .split(|byte| !byte.is_ascii_alphanumeric())
            .any(|part| token_matches_bytes(part, self.bridge_token.as_bytes()))
    }

    pub fn bridge_registry(&self) -> &Arc<crate::capability_bridge::BridgeRegistry> {
        &self.bridge_registry
    }

    pub fn enrollment_status(&self) -> EnrollmentStatus {
        let mut status = self
            .enrollment
            .read()
            .map(|s| s.clone())
            .unwrap_or_else(|_| {
                EnrollmentStatus::new("failed", "Enrollment state is unavailable.")
            });
        if status.state == "authorized" && !self.store.has_received_grant() {
            status =
                EnrollmentStatus::new("failed", "Enrollment expired. Request a new invitation.");
        }
        status
    }

    pub fn is_enrolled_with(&self, publisher: &[u8; 32]) -> bool {
        self.store.authorized_publisher(publisher)
    }

    pub fn authorized_issuers(&self) -> Vec<[u8; 32]> {
        let Ok(ledger) = self.store.ledger.lock() else {
            return Vec::new();
        };
        let now = unix_seconds();
        ledger
            .received
            .iter()
            .filter(|a| a.body.expires_at > now)
            .filter_map(|a| decode_key(&a.body.issuer).ok())
            .collect()
    }

    /// Network peers identified by the current, persisted enrollment grants.
    pub(crate) fn authorized_issuer_peers(&self) -> impl Iterator<Item = PeerId> {
        self.authorized_issuers()
            .into_iter()
            .filter_map(|issuer| peer_id_from_ed25519_pubkey(&issuer).ok())
    }

    /// Circle membership includes active invitations and explicit submitter
    /// allowlist entries. The development override does not enroll a peer.
    pub fn authorized_circle_peers(&self, policy: &PolicyEngine) -> HashSet<PeerId> {
        let mut peers: HashSet<_> = self.authorized_issuer_peers().collect();
        let peer_from_key = |key: &str| {
            // The operator's allowlist accepts either case. Signed enrollment
            // data still goes through the ledger's canonical decoder.
            let mut raw = [0; 32];
            hex::decode_to_slice(key, &mut raw).ok()?;
            peer_id_from_ed25519_pubkey(&raw).ok()
        };
        peers.extend(
            policy
                .config()
                .authorized_submitters
                .iter()
                .filter_map(|key| peer_from_key(key)),
        );
        if let Ok(ledger) = self.store.ledger.lock() {
            peers.extend(
                ledger
                    .active_issued_grants()
                    .filter_map(|grant| peer_from_key(&grant.requester)),
            );
        }
        peers
    }

    /// Directional enrollment classification from this device's perspective:
    /// - `"mutual"`: both devices can route to / pool with each other.
    /// - `"outbound_only"`: this device holds a grant from `peer`, but has not
    ///   granted `peer` access back (this device can mint a return invite).
    /// - `"inbound_only"`: this device granted `peer` access (via invite or
    ///   manual allowlist), but holds no grant from `peer` (the other device
    ///   must mint a return invite).
    /// - `"none"`: neither direction is enrolled.
    pub fn peer_enrollment_direction(&self, peer: &PeerId, policy: &PolicyEngine) -> &'static str {
        let peer_from_key = |key: &str| {
            let mut raw = [0; 32];
            hex::decode_to_slice(key, &mut raw).ok()?;
            peer_id_from_ed25519_pubkey(&raw).ok()
        };
        let has_outbound = self.authorized_issuer_peers().any(|p| &p == peer);
        let has_manual_inbound = policy
            .config()
            .authorized_submitters
            .iter()
            .filter_map(|key| peer_from_key(key))
            .any(|p| &p == peer);
        let has_issued_inbound = self.store.ledger.lock().ok().is_some_and(|ledger| {
            ledger
                .active_issued_grants()
                .filter_map(|grant| peer_from_key(&grant.requester))
                .any(|p| &p == peer)
        });
        let has_inbound = has_manual_inbound || has_issued_inbound;
        match (has_outbound, has_inbound) {
            (true, true) => "mutual",
            (true, false) => "outbound_only",
            (false, true) => "inbound_only",
            (false, false) => "none",
        }
    }

    /// Revoke all persisted enrollment grants (issued and received) for `peer`.
    pub fn revoke_peer(&self, peer: &PeerId) -> Result<RevokePeerSummary> {
        let summary = self.store.revoke_peer(peer)?;
        if !self.store.has_received_grant() {
            if let Ok(mut status) = self.enrollment.write() {
                if status.state == "authorized" {
                    *status = EnrollmentStatus::new("idle", "No active enrollment.");
                }
            }
        }
        Ok(summary)
    }

    /// Whether `peer` is an enrolled or operator-approved member of the local
    /// circle. Used to gate connection-triggered re-announcements.
    pub fn is_authorized_peer(&self, policy: &PolicyEngine, peer: &PeerId) -> bool {
        self.authorized_circle_peers(policy).contains(peer)
    }

    fn set_status(&self, state: &str, message: &str) {
        if let Ok(mut status) = self.enrollment.write() {
            *status = EnrollmentStatus::new(state, message);
        }
    }

    /// Create a one-way invitation. See [`Self::create_invitation_with`].
    pub async fn create_invitation(&self, ttl_seconds: u64) -> Result<InvitationResponse> {
        self.create_invitation_with(ttl_seconds, false).await
    }

    /// Create an invitation only on an authenticated local operator action.
    /// No delegation seed is retained in the ledger. `mutual` is signed into
    /// the descriptor: an offer that the recipient must still accept.
    pub async fn create_invitation_with(
        &self,
        ttl_seconds: u64,
        mutual: bool,
    ) -> Result<InvitationResponse> {
        if !(1..=MAX_INVITE_TTL_SECS).contains(&ttl_seconds) {
            bail!("invitation lifetime must be within 1..=3600 seconds");
        }
        let now = unix_seconds();
        let delegation = NodeIdentity::generate();
        let descriptor = InvitationDescriptor {
            schema: SCHEMA,
            issuer: hex(&self.identity.peer_id_bytes()),
            id: uuid::Uuid::new_v4().simple().to_string(),
            delegation_key: hex(&delegation.peer_id_bytes()),
            expires_at: now + ttl_seconds,
            grant_expires_at: now + GRANT_TTL_SECS,
            mutual,
        };
        let invitation = Invitation {
            issuer_signature: sign(&self.identity, INVITE_DOMAIN, &descriptor)?,
            descriptor: descriptor.clone(),
            delegation_seed: hex(&delegation.signing_key().to_bytes()),
        };
        self.store.register_invitation(descriptor)?;
        let token = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&invitation)?);
        Ok(InvitationResponse {
            invitation_id: invitation.descriptor.id.clone(),
            expires_at: invitation.descriptor.expires_at,
            grant_expires_at: invitation.descriptor.grant_expires_at,
            invitation: format!("lucid://join/{token}"),
            universal_url: universal_join_url(&token),
            mutual,
        })
    }

    /// Check an invitation locally: signature, delegation key, and expiry.
    /// Never publishes, enrolls, or touches the ledger.
    pub fn inspect_invitation(&self, encoded: &str) -> InviteInspection {
        match parse_invitation(encoded, unix_seconds()) {
            Ok((invitation, _)) => {
                let issuer_peer_id = decode_key(&invitation.descriptor.issuer)
                    .ok()
                    .and_then(|raw| peer_id_from_ed25519_pubkey(&raw).ok())
                    .map(|peer| peer.to_string());
                InviteInspection {
                    valid: true,
                    error: None,
                    mutual: invitation.descriptor.mutual,
                    expires_at: Some(invitation.descriptor.expires_at),
                    issuer_fingerprint: issuer_fingerprint(&invitation.descriptor.issuer).ok(),
                    issuer_peer_id,
                }
            }
            Err(error) => InviteInspection {
                valid: false,
                error: Some(error.to_string()),
                mutual: false,
                expires_at: None,
                issuer_fingerprint: None,
                issuer_peer_id: None,
            },
        }
    }

    pub(crate) fn sign_pair_pointer<T: Serialize>(&self, domain: &str, body: &T) -> Result<String> {
        sign(&self.identity, domain, body)
    }

    /// Construct an approval without changing enrollment or notifying policy.
    pub(crate) fn sign_pair_grant(
        &self,
        peer: &PeerId,
        session_id: &str,
        transcript: &[u8; 32],
    ) -> Result<Approval> {
        let body = ApprovalBody {
            schema: SCHEMA,
            issuer: hex(&self.identity.peer_id_bytes()),
            invitation_id: session_id.to_owned(),
            requester: pair_peer_key(peer)?,
            request_hash: hex(transcript),
            expires_at: unix_seconds() + GRANT_TTL_SECS,
        };
        Ok(Approval {
            issuer_signature: sign(&self.identity, APPROVAL_DOMAIN, &body)?,
            body,
        })
    }

    pub(crate) fn verify_pair_grant(
        &self,
        peer: &PeerId,
        session_id: &str,
        transcript: &[u8; 32],
        approval: &Approval,
    ) -> Result<()> {
        validate_pair_grant(
            approval,
            &pair_peer_key(peer)?,
            &hex(&self.identity.peer_id_bytes()),
            session_id,
            transcript,
        )
    }

    /// Commit both directions in one ledger write once the pairing handshake
    /// has agreed to proceed. Verify again at the boundary that changes policy.
    pub(crate) fn complete_pair_grants(
        &self,
        peer: &PeerId,
        session_id: &str,
        transcript: &[u8; 32],
        issued: Option<Approval>,
        received: Option<Approval>,
    ) -> Result<()> {
        if issued.is_none() && received.is_none() {
            bail!("pairing has no approval to persist");
        }
        let peer_key = pair_peer_key(peer)?;
        if let Some(approval) = &issued {
            validate_pair_grant(
                approval,
                &hex(&self.identity.peer_id_bytes()),
                &peer_key,
                session_id,
                transcript,
            )?;
        }
        if let Some(approval) = &received {
            self.verify_pair_grant(peer, session_id, transcript, approval)?;
        }
        let mutual = issued.is_some() && received.is_some();
        let has_received_grant = received.is_some();
        self.store
            .store_approvals(received, issued.map(|approval| approval.body))?;
        if has_received_grant {
            self.set_status("authorized", "Pairing approved. Enrollment is active.");
        }
        self.record_join(session_id, &peer_key, mutual, unix_seconds());
        Ok(())
    }

    /// Devices that joined through this node's invitations, newest first.
    pub fn recent_joins(&self) -> Vec<RecentJoinEvent> {
        self.recent_joins
            .lock()
            .map(|joins| joins.iter().rev().cloned().collect())
            .unwrap_or_default()
    }

    fn record_join(&self, invitation_id: &str, requester: &str, mutual: bool, joined_at: u64) {
        let Some(peer) = decode_key(requester)
            .ok()
            .and_then(|raw| peer_id_from_ed25519_pubkey(&raw).ok())
        else {
            return;
        };
        if let Ok(mut joins) = self.recent_joins.lock() {
            if joins.len() >= RECENT_JOINS_CAP {
                joins.pop_front();
            }
            joins.push_back(RecentJoinEvent {
                invitation_id: invitation_id.to_string(),
                peer_id: peer.to_string(),
                mutual,
                joined_at,
            });
        }
    }

    /// Enroll one-way. See [`Self::enroll_with`].
    pub async fn enroll(self: &Arc<Self>, encoded: &str) -> Result<EnrollmentStatus> {
        self.enroll_with(encoded, false).await
    }

    /// Publish a doubly signed request, return pending promptly, and wait for
    /// the pinned issuer's exact-request approval in a bounded background task.
    ///
    /// Only when the issuer offered a mutual circle and this operator accepted
    /// it does the request carry this device's signed grant back to the issuer.
    /// That grant is persisted locally only when the issuer's approval arrives.
    pub async fn enroll_with(
        self: &Arc<Self>,
        encoded: &str,
        accept_mutual: bool,
    ) -> Result<EnrollmentStatus> {
        let (invitation, delegation) = parse_invitation(encoded, unix_seconds())?;
        let (request, reciprocal) = build_request(
            &self.identity,
            &invitation,
            &delegation,
            invitation.descriptor.mutual && accept_mutual,
        )?;
        use std::sync::atomic::Ordering;
        if self
            .enrolling
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            bail!("an enrollment request is already pending");
        }
        let permit = EnrollmentPermit(Arc::downgrade(self));
        let value = serde_json::to_vec(&request)?;
        let key = request_key(&request.body.issuer, &request.body.invitation_id);
        let published =
            tokio::time::timeout(QUERY_DEADLINE, self.transport.put_record(key, value)).await;
        if !matches!(published, Ok(Ok(()))) {
            self.set_status(
                "failed",
                "Could not publish enrollment. Check the network connection.",
            );
            bail!("could not publish enrollment request");
        }
        self.set_status(
            "pending",
            "Waiting for the invitation issuer to approve this device.",
        );
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let _permit = permit;
            let started = tokio::time::Instant::now();
            let key = approval_key(
                &request.body.issuer,
                &request.body.invitation_id,
                &request.body.requester,
            );
            loop {
                let Some(control) = weak.upgrade() else { break };
                let now = unix_seconds();
                if started.elapsed() >= ENROLLMENT_DEADLINE || now >= request.body.expires_at {
                    control.set_status(
                        "failed",
                        "Enrollment timed out. Request a new invitation or retry.",
                    );
                    break;
                }
                let records =
                    tokio::time::timeout(QUERY_DEADLINE, control.transport.get_record(key.clone()))
                        .await;
                if let Ok(Ok(records)) = records {
                    for bytes in records.into_iter().take(MAX_RECORDS) {
                        if bytes.len() > MAX_RECORD_BYTES {
                            continue;
                        }
                        let Ok(approval) = serde_json::from_slice::<Approval>(&bytes) else {
                            continue;
                        };
                        if validate_approval(&approval, &request, &invitation.descriptor, now)
                            .is_err()
                        {
                            continue;
                        }
                        if control
                            .store
                            .accept_approval(approval, reciprocal.clone())
                            .is_ok()
                        {
                            control.set_status("authorized", "Enrollment approved. Available models can now accept your requests.");
                        } else {
                            control.set_status(
                                "failed",
                                "Could not save enrollment. Check private application storage.",
                            );
                        }
                        return;
                    }
                }
                drop(control);
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        });
        Ok(self.enrollment_status())
    }

    /// Poll only bounded, operator-created invitation mailboxes. A weak
    /// reference prevents the task from keeping a stopped control alive.
    pub fn spawn_server(self: &Arc<Self>) -> JoinHandle<()> {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let Some(control) = weak.upgrade() else { break };
                control.poll_issued_invitations().await;
                drop(control);
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
    }

    async fn poll_issued_invitations(&self) {
        let invites = self.store.pending_invitations();
        stream::iter(invites)
            .for_each_concurrent(4, |descriptor| async move {
                let key = request_key(&descriptor.issuer, &descriptor.id);
                let records =
                    tokio::time::timeout(QUERY_DEADLINE, self.transport.get_record(key)).await;
                let Ok(Ok(records)) = records else { return };
                for bytes in records.into_iter().take(MAX_RECORDS) {
                    if bytes.len() > MAX_RECORD_BYTES {
                        continue;
                    }
                    let Ok(request) = serde_json::from_slice::<EnrollmentRequest>(&bytes) else {
                        continue;
                    };
                    let now = unix_seconds();
                    let Ok(claim) = self.store.claim(&request, now) else {
                        continue;
                    };
                    if claim.newly_granted {
                        self.record_join(
                            &request.body.invitation_id,
                            &request.body.requester,
                            claim.mutual,
                            now,
                        );
                        // The joiner's reciprocal grant is now this device's own
                        // enrollment; leave an in-flight enrollment's status alone.
                        if claim.mutual {
                            if let Ok(mut status) = self.enrollment.write() {
                                if status.state != "pending" {
                                    *status = EnrollmentStatus::new(
                                        "authorized",
                                        "Mutual circle active. Available models can now accept your requests.",
                                    );
                                }
                            }
                        }
                    }
                    let body = claim.grant;
                    let Ok(approval) = (|| -> Result<Approval> {
                        Ok(Approval {
                            issuer_signature: sign(&self.identity, APPROVAL_DOMAIN, &body)?,
                            body,
                        })
                    })() else {
                        continue;
                    };
                    let Ok(value) = serde_json::to_vec(&approval) else {
                        continue;
                    };
                    let key = approval_key(
                        &request.body.issuer,
                        &request.body.invitation_id,
                        &request.body.requester,
                    );
                    let _ =
                        tokio::time::timeout(QUERY_DEADLINE, self.transport.put_record(key, value))
                            .await;
                }
            })
            .await;
    }
}

fn validate_descriptor(descriptor: &InvitationDescriptor, now: u64) -> Result<()> {
    if descriptor.schema != SCHEMA
        || descriptor.id.len() != 32
        || !descriptor
            .id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        bail!("invalid invitation descriptor");
    }
    decode_key(&descriptor.issuer)?;
    decode_key(&descriptor.delegation_key)?;
    if descriptor.expires_at <= now
        || descriptor.expires_at
            > now
                .saturating_add(MAX_INVITE_TTL_SECS)
                .saturating_add(PAIR_GRANT_CLOCK_SKEW_SECS)
        || descriptor.grant_expires_at < descriptor.expires_at
        || descriptor.grant_expires_at
            > now
                .saturating_add(GRANT_TTL_SECS)
                .saturating_add(PAIR_GRANT_CLOCK_SKEW_SECS)
    {
        bail!("invitation is expired or outside permitted time bounds");
    }
    Ok(())
}

/// The web form of an invitation token (`lucid://join/<token>`'s payload).
pub fn universal_join_url(token: &str) -> String {
    format!("{UNIVERSAL_JOIN_URL}#{token}")
}

/// A short, non-secret label for an issuer: SHA-256 of its public key,
/// first four bytes as lowercase hex.
pub(crate) fn issuer_fingerprint(issuer: &str) -> Result<String> {
    Ok(hex(&Sha256::digest(decode_key(issuer)?)[..4]))
}

fn parse_invitation(encoded: &str, now: u64) -> Result<(Invitation, SigningKey)> {
    if encoded.len() > MAX_INVITATION_BYTES {
        bail!("invitation exceeds size limit")
    }
    let text = encoded.trim();
    let token = INVITATION_LINK_PREFIXES
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix));
    let bytes = if let Some(token) = token {
        URL_SAFE_NO_PAD
            .decode(token)
            .map_err(|_| anyhow!("invalid invitation encoding"))?
    } else if text.starts_with('{') {
        text.as_bytes().to_vec()
    } else {
        bail!("unrecognized invitation link")
    };
    let invitation: Invitation =
        serde_json::from_slice(&bytes).map_err(|_| anyhow!("invalid invitation document"))?;
    validate_descriptor(&invitation.descriptor, now)?;
    verify(
        &invitation.descriptor.issuer,
        INVITE_DOMAIN,
        &invitation.descriptor,
        &invitation.issuer_signature,
    )?;
    let delegation = SigningKey::from_bytes(&decode_key(&invitation.delegation_seed)?);
    if hex(&delegation.verifying_key().to_bytes()) != invitation.descriptor.delegation_key {
        bail!("invitation credential does not match its delegation key");
    }
    Ok((invitation, delegation))
}

/// A request signed by the invitation's delegation key and the requester's
/// identity. With `mutual`, it also carries the requester's signed grant back
/// to the issuer, bound to this invitation and to the request; that grant is
/// returned so the caller can persist it once the issuer approves.
fn build_request(
    identity: &NodeIdentity,
    invitation: &Invitation,
    delegation: &SigningKey,
    mutual: bool,
) -> Result<(EnrollmentRequest, Option<ApprovalBody>)> {
    let body = RequestBody {
        schema: SCHEMA,
        issuer: invitation.descriptor.issuer.clone(),
        invitation_id: invitation.descriptor.id.clone(),
        requester: hex(&identity.peer_id_bytes()),
        expires_at: invitation.descriptor.expires_at,
        mutual,
    };
    let bytes = domain_bytes(REQUEST_DOMAIN, &body)?;
    let mut request = EnrollmentRequest {
        body,
        delegation_signature: hex(&delegation.sign(&bytes).to_bytes()),
        requester_signature: hex(&identity.sign(&bytes).to_bytes()),
        reciprocal_approval: None,
    };
    if !mutual {
        return Ok((request, None));
    }
    let grant = ApprovalBody {
        schema: SCHEMA,
        issuer: request.body.requester.clone(),
        invitation_id: invitation.descriptor.id.clone(),
        requester: invitation.descriptor.issuer.clone(),
        request_hash: request_hash(&request)?,
        expires_at: invitation.descriptor.grant_expires_at,
    };
    request.reciprocal_approval = Some(Approval {
        issuer_signature: sign(identity, APPROVAL_DOMAIN, &grant)?,
        body: grant.clone(),
    });
    Ok((request, Some(grant)))
}

fn validate_request(
    request: &EnrollmentRequest,
    descriptor: &InvitationDescriptor,
    now: u64,
) -> Result<()> {
    validate_descriptor(descriptor, now)?;
    if request.body.schema != SCHEMA
        || request.body.issuer != descriptor.issuer
        || request.body.invitation_id != descriptor.id
        || request.body.expires_at != descriptor.expires_at
        || (request.body.mutual && !descriptor.mutual)
    {
        bail!("enrollment request does not match invitation");
    }
    decode_key(&request.body.requester)?;
    verify(
        &descriptor.delegation_key,
        REQUEST_DOMAIN,
        &request.body,
        &request.delegation_signature,
    )?;
    verify(
        &request.body.requester,
        REQUEST_DOMAIN,
        &request.body,
        &request.requester_signature,
    )?;
    Ok(())
}

/// Fail closed on the joiner's grant back to this issuer (`owner`). It is
/// honoured only when the request's signed `mutual` consent asks for it, the
/// invitation offered a mutual circle, it is signed by the requester for this
/// node, it is bound to this one-time invitation and this exact request, and
/// its lifetime matches the invitation's grant. Any mismatch rejects the whole
/// request; an absent grant on a one-way request is ordinary enrollment.
fn validate_reciprocal<'a>(
    request: &'a EnrollmentRequest,
    descriptor: &InvitationDescriptor,
    owner: &str,
    now: u64,
) -> Result<Option<&'a Approval>> {
    let reciprocal = match (&request.reciprocal_approval, request.body.mutual) {
        (None, false) => return Ok(None),
        (Some(reciprocal), true) => reciprocal,
        _ => bail!("reciprocal approval does not match the enrollment request"),
    };
    let body = &reciprocal.body;
    if !descriptor.mutual
        || body.schema != SCHEMA
        || body.issuer != request.body.requester
        || body.requester != owner
        || body.requester != descriptor.issuer
        || body.invitation_id != descriptor.id
        || body.request_hash != base_request_hash(request)?
        || body.expires_at != descriptor.grant_expires_at
        || body.expires_at <= now
        || body.expires_at
            > now
                .saturating_add(GRANT_TTL_SECS)
                .saturating_add(PAIR_GRANT_CLOCK_SKEW_SECS)
    {
        bail!("reciprocal approval does not match the invitation");
    }
    verify(
        &body.issuer,
        APPROVAL_DOMAIN,
        body,
        &reciprocal.issuer_signature,
    )?;
    Ok(Some(reciprocal))
}

fn validate_approval(
    approval: &Approval,
    request: &EnrollmentRequest,
    descriptor: &InvitationDescriptor,
    now: u64,
) -> Result<()> {
    let body = &approval.body;
    if body.schema != SCHEMA
        || body.issuer != descriptor.issuer
        || body.invitation_id != descriptor.id
        || body.requester != request.body.requester
        || body.request_hash != request_hash(request)?
        || body.expires_at != descriptor.grant_expires_at
        || body.expires_at <= now
    {
        bail!("approval does not match enrollment request");
    }
    verify(
        &body.issuer,
        APPROVAL_DOMAIN,
        body,
        &approval.issuer_signature,
    )
}

fn pair_peer_key(peer: &PeerId) -> Result<String> {
    crate::shard_worker::ed25519_pubkey_hex_for_peer(peer)
        .ok_or_else(|| anyhow!("pairing peer does not have an Ed25519 identity"))
}

fn validate_pair_grant(
    approval: &Approval,
    issuer: &str,
    requester: &str,
    session_id: &str,
    transcript: &[u8; 32],
) -> Result<()> {
    let body = &approval.body;
    let now = unix_seconds();
    if body.schema != SCHEMA
        || body.issuer != issuer
        || body.requester != requester
        || body.invitation_id != session_id
        || body.request_hash != hex(transcript)
        || body.expires_at <= now
        || body.expires_at
            > now
                .saturating_add(GRANT_TTL_SECS)
                .saturating_add(PAIR_GRANT_CLOCK_SKEW_SECS)
    {
        bail!("approval does not match pairing session");
    }
    verify(issuer, APPROVAL_DOMAIN, body, &approval.issuer_signature)
}

fn validate_ledger(ledger: &Ledger) -> Result<()> {
    if ledger.issued.len() > MAX_PENDING_INVITES
        || ledger.grants.len() > MAX_GRANTS
        || ledger.received.len() > MAX_GRANTS
    {
        bail!("enrollment ledger count limit exceeded");
    }
    decode_key(&ledger.owner)?;
    for issued in &ledger.issued {
        if issued.descriptor.issuer != ledger.owner {
            bail!("foreign invitation in local ledger")
        }
        decode_key(&issued.descriptor.delegation_key)?;
        if let Some(requester) = &issued.claimed_requester {
            decode_key(requester)?;
        }
    }
    for grant in &ledger.grants {
        if grant.schema != SCHEMA
            || grant.issuer != ledger.owner
            || grant.expires_at
                > unix_seconds()
                    .saturating_add(GRANT_TTL_SECS)
                    .saturating_add(PAIR_GRANT_CLOCK_SKEW_SECS)
        {
            bail!("invalid enrollment grant");
        }
        decode_hex(&grant.request_hash, 32)?;
        decode_key(&grant.requester)?;
    }
    for approval in &ledger.received {
        if approval.body.schema != SCHEMA
            || approval.body.requester != ledger.owner
            || approval.body.expires_at
                > unix_seconds()
                    .saturating_add(GRANT_TTL_SECS)
                    .saturating_add(PAIR_GRANT_CLOCK_SKEW_SECS)
        {
            bail!("invalid received enrollment grant");
        }
        verify(
            &approval.body.issuer,
            APPROVAL_DOMAIN,
            &approval.body,
            &approval.issuer_signature,
        )?;
    }
    Ok(())
}

fn request_key(issuer: &str, id: &str) -> Vec<u8> {
    format!("phase/lucid-enrollment/request/v1/{issuer}/{id}").into_bytes()
}
fn approval_key(issuer: &str, id: &str, requester: &str) -> Vec<u8> {
    format!("phase/lucid-enrollment/approval/v1/{issuer}/{id}/{requester}").into_bytes()
}
fn request_hash(request: &EnrollmentRequest) -> Result<String> {
    Ok(hex(&Sha256::digest(domain_bytes(REQUEST_DOMAIN, request)?)))
}
/// The hash a reciprocal grant binds to: the signed request without the grant
/// itself (identical to `request_hash` for a request that carries none).
fn base_request_hash(request: &EnrollmentRequest) -> Result<String> {
    let mut base = request.clone();
    base.reciprocal_approval = None;
    request_hash(&base)
}
fn domain_bytes<T: Serialize>(domain: &str, value: &T) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(domain, value))?)
}
pub(crate) fn sign<T: Serialize>(
    identity: &NodeIdentity,
    domain: &str,
    value: &T,
) -> Result<String> {
    Ok(hex(&identity
        .sign(&domain_bytes(domain, value)?)
        .to_bytes()))
}
pub(crate) fn verify<T: Serialize>(
    public_key: &str,
    domain: &str,
    value: &T,
    signature: &str,
) -> Result<()> {
    let key = VerifyingKey::from_bytes(&decode_key(public_key)?)
        .map_err(|_| anyhow!("invalid enrollment public key"))?;
    let signature = Signature::from_slice(&decode_hex(signature, 64)?)
        .map_err(|_| anyhow!("invalid enrollment signature"))?;
    key.verify_strict(&domain_bytes(domain, value)?, &signature)
        .map_err(|_| anyhow!("enrollment signature verification failed"))
}
fn decode_key(value: &str) -> Result<[u8; 32]> {
    decode_hex(value, 32)?
        .try_into()
        .map_err(|_| anyhow!("invalid enrollment key"))
}
fn decode_hex(value: &str, bytes: usize) -> Result<Vec<u8>> {
    if value.len() != bytes * 2
        || !value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        bail!("invalid enrollment hexadecimal value");
    }
    (0..bytes)
        .map(|i| {
            u8::from_str_radix(&value[i * 2..i * 2 + 2], 16)
                .map_err(|_| anyhow!("invalid enrollment hexadecimal value"))
        })
        .collect()
}
fn hex(value: &[u8]) -> String {
    value.iter().map(|b| format!("{b:02x}")).collect()
}
pub(crate) fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn ensure_parent(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(parent)
            .context("create private control directory")?;
    }
    if !fs::symlink_metadata(parent)?.file_type().is_dir() {
        bail!("control directory must not be a symlink")
    }
    Ok(())
}
fn read_private(path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !metadata.file_type().is_file() || metadata.len() > limit as u64 {
        bail!("invalid private control file")
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            bail!("private control file permissions must be 0600")
        }
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        bail!("private control file exceeds size limit")
    }
    Ok(Some(bytes))
}
pub(crate) fn atomic_private_write(path: &Path, bytes: &[u8]) -> Result<()> {
    ensure_parent(path)?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.file_type().is_file() {
            bail!("private control path must be a regular file")
        }
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temporary = parent.join(format!(
        ".lucid-control-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        #[cfg(unix)]
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}
fn token_matches(value: &str, secret: &str) -> bool {
    token_matches_bytes(value.as_bytes(), secret.as_bytes())
}

fn token_matches_bytes(value: &[u8], secret: &[u8]) -> bool {
    bool::from(value.ct_eq(secret))
}

fn control_token(path: &Path) -> Result<String> {
    ensure_parent(path)?;
    if let Some(bytes) = read_private(path, 64)? {
        let token = String::from_utf8(bytes).context("invalid control token encoding")?;
        decode_key(&token)?;
        return Ok(token);
    }
    // A separate fresh OS-random seed; never reuse the node identity as a bearer.
    let token = hex(&NodeIdentity::generate().signing_key().to_bytes());
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temporary = parent.join(format!(
        ".lucid-token-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(token.as_bytes())?;
    file.sync_all()?;
    // Publish a complete token exclusively, like phase-identity's identity
    // storage. A racing reader never observes an empty/partially written file.
    let published = fs::hard_link(&temporary, path);
    let _ = fs::remove_file(&temporary);
    match published {
        Ok(()) => {
            #[cfg(unix)]
            fs::File::open(parent)?.sync_all()?;
            Ok(token)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let bytes =
                read_private(path, 64)?.ok_or_else(|| anyhow!("control token unavailable"))?;
            let token = String::from_utf8(bytes).context("invalid control token encoding")?;
            decode_key(&token)?;
            Ok(token)
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PolicyConfig, PolicyState};
    use async_trait::async_trait;
    use std::collections::HashMap;
    use tempfile::TempDir;

    #[derive(Default)]
    struct MemoryDht(Mutex<HashMap<Vec<u8>, Vec<u8>>>);
    #[async_trait]
    impl DhtTransport for MemoryDht {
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
    fn setup(
        identity: NodeIdentity,
        dht: Arc<MemoryDht>,
        dir: &Path,
    ) -> (Arc<ConsumerControl>, Arc<PolicyEngine>) {
        let policy = Arc::new(PolicyEngine::new_for_tests(
            PolicyConfig::default(),
            PolicyState::default(),
        ));
        let control = ConsumerControl::open(
            identity,
            dht,
            Arc::clone(&policy),
            dir.join("enrollment.json"),
            dir.join("control.token"),
        )
        .unwrap();
        (control, policy)
    }
    #[test]
    fn direct_pair_grants_fail_closed_on_peer_session_signature_and_ttl() {
        let dht = Arc::new(MemoryDht::default());
        let directory = tempfile::tempdir().unwrap();
        let issuer_identity = NodeIdentity::generate();
        let requester_identity = NodeIdentity::generate();
        let issuer_peer = peer_id_from_ed25519_pubkey(&issuer_identity.peer_id_bytes()).unwrap();
        let requester_peer =
            peer_id_from_ed25519_pubkey(&requester_identity.peer_id_bytes()).unwrap();
        let other_peer =
            peer_id_from_ed25519_pubkey(&NodeIdentity::generate().peer_id_bytes()).unwrap();
        let (issuer, _) = setup(
            issuer_identity.clone(),
            dht.clone(),
            &directory.path().join("issuer"),
        );
        let (joiner, _) = setup(requester_identity, dht, &directory.path().join("joiner"));
        let transcript = [41; 32];
        let session = "a1b2";
        let valid = issuer
            .sign_pair_grant(&requester_peer, session, &transcript)
            .unwrap();
        assert!(joiner
            .verify_pair_grant(&issuer_peer, session, &transcript, &valid)
            .is_ok());
        assert!(joiner
            .verify_pair_grant(&other_peer, session, &transcript, &valid)
            .is_err());
        assert!(joiner
            .verify_pair_grant(&issuer_peer, "different", &transcript, &valid)
            .is_err());
        assert!(joiner
            .verify_pair_grant(&issuer_peer, session, &[42; 32], &valid)
            .is_err());
        let for_other = issuer
            .sign_pair_grant(&other_peer, session, &transcript)
            .unwrap();
        assert!(joiner
            .verify_pair_grant(&issuer_peer, session, &transcript, &for_other)
            .is_err());
        for expires_at in [
            unix_seconds(),
            unix_seconds() + GRANT_TTL_SECS + PAIR_GRANT_CLOCK_SKEW_SECS + 60,
        ] {
            let mut invalid = valid.clone();
            invalid.body.expires_at = expires_at;
            invalid.issuer_signature =
                sign(&issuer_identity, APPROVAL_DOMAIN, &invalid.body).unwrap();
            assert!(joiner
                .verify_pair_grant(&issuer_peer, session, &transcript, &invalid)
                .is_err());
        }
        let mut bad_signature = valid;
        bad_signature.issuer_signature = "00".repeat(64);
        assert!(joiner
            .complete_pair_grants(
                &issuer_peer,
                session,
                &transcript,
                None,
                Some(bad_signature)
            )
            .is_err());
        assert!(!directory.path().join("joiner/enrollment.json").exists());
        assert!(joiner.recent_joins().is_empty());
    }

    #[test]
    fn validate_pair_grant_tolerates_bounded_clock_skew_and_survives_reload() {
        let dht = Arc::new(MemoryDht::default());
        let directory = tempfile::tempdir().unwrap();
        let issuer_identity = NodeIdentity::generate();
        let joiner_identity = NodeIdentity::generate();
        let issuer_peer = peer_id_from_ed25519_pubkey(&issuer_identity.peer_id_bytes()).unwrap();
        let joiner_peer = peer_id_from_ed25519_pubkey(&joiner_identity.peer_id_bytes()).unwrap();
        let (issuer, _) = setup(
            issuer_identity.clone(),
            dht.clone(),
            &directory.path().join("issuer"),
        );
        let joiner_dir = directory.path().join("joiner");
        let (joiner, _) = setup(joiner_identity.clone(), dht.clone(), &joiner_dir);
        let session = "sas-clock-skew-session";
        let transcript = [17u8; 32];
        let base = issuer
            .sign_pair_grant(&joiner_peer, session, &transcript)
            .unwrap();
        let now = unix_seconds();

        // A peer whose clock is +120s ahead (within PAIR_GRANT_CLOCK_SKEW_SECS)
        // must pass verification and remain valid after reloading the ledger,
        // including when a small local NTP clock step makes an issued grant
        // appear slightly ahead of local `now + GRANT_TTL_SECS`.
        let mut skewed = base.clone();
        skewed.body.expires_at = now.saturating_add(GRANT_TTL_SECS).saturating_add(120);
        skewed.issuer_signature = sign(&issuer_identity, APPROVAL_DOMAIN, &skewed.body).unwrap();
        assert!(joiner
            .verify_pair_grant(&issuer_peer, session, &transcript, &skewed)
            .is_ok());
        let mut issued_skewed = joiner
            .sign_pair_grant(&issuer_peer, session, &transcript)
            .unwrap();
        issued_skewed.body.expires_at = now.saturating_add(GRANT_TTL_SECS).saturating_add(120);
        issued_skewed.issuer_signature =
            sign(&joiner_identity, APPROVAL_DOMAIN, &issued_skewed.body).unwrap();
        joiner
            .complete_pair_grants(
                &issuer_peer,
                session,
                &transcript,
                Some(issued_skewed),
                Some(skewed),
            )
            .unwrap();
        let (reloaded, reloaded_policy) = setup(joiner_identity, dht, &joiner_dir);
        assert_eq!(
            reloaded.peer_enrollment_direction(&issuer_peer, &reloaded_policy),
            "mutual"
        );

        // A grant exceeding GRANT_TTL_SECS + PAIR_GRANT_CLOCK_SKEW_SECS fails closed.
        let mut too_far = base.clone();
        too_far.body.expires_at = now
            .saturating_add(GRANT_TTL_SECS)
            .saturating_add(PAIR_GRANT_CLOCK_SKEW_SECS)
            .saturating_add(10);
        too_far.issuer_signature = sign(&issuer_identity, APPROVAL_DOMAIN, &too_far.body).unwrap();
        assert!(reloaded
            .verify_pair_grant(&issuer_peer, session, &transcript, &too_far)
            .is_err());

        // Expired grants (at or before now) still fail closed.
        for expired_at in [now, now.saturating_sub(1)] {
            let mut expired = base.clone();
            expired.body.expires_at = expired_at;
            expired.issuer_signature =
                sign(&issuer_identity, APPROVAL_DOMAIN, &expired.body).unwrap();
            assert!(reloaded
                .verify_pair_grant(&issuer_peer, session, &transcript, &expired)
                .is_err());
        }
    }

    fn request_from(
        invitation: &str,
        identity: &NodeIdentity,
    ) -> (EnrollmentRequest, InvitationDescriptor) {
        signed_request(invitation, identity, false)
    }
    /// The production builder; `mutual` is not gated on the descriptor here,
    /// so tests can also forge a mutual request against a one-way invitation.
    fn signed_request(
        invitation: &str,
        identity: &NodeIdentity,
        mutual: bool,
    ) -> (EnrollmentRequest, InvitationDescriptor) {
        let (invitation, delegation) = parse_invitation(invitation, unix_seconds()).unwrap();
        let (request, _) = build_request(identity, &invitation, &delegation, mutual).unwrap();
        (request, invitation.descriptor)
    }

    #[tokio::test]
    async fn invitation_is_one_use_idempotent_for_same_request_and_durable() {
        let tmp = TempDir::new().unwrap();
        let dht = Arc::new(MemoryDht::default());
        let issuer = NodeIdentity::generate();
        let (control, policy) = setup(issuer.clone(), Arc::clone(&dht), tmp.path());
        let invitation = control.create_invitation(900).await.unwrap();
        let client = NodeIdentity::generate();
        let (request, descriptor) = request_from(&invitation.invitation, &client);
        assert!(descriptor.grant_expires_at > descriptor.expires_at);
        assert!(!policy.is_authorized_submitter(&request.body.requester));
        let grant = control.store.claim(&request, unix_seconds()).unwrap().grant;
        assert!(policy.is_authorized_submitter(&request.body.requester));
        let client_peer = peer_id_from_ed25519_pubkey(&client.peer_id_bytes()).unwrap();
        assert_eq!(
            control.authorized_circle_peers(&policy),
            HashSet::from([client_peer])
        );
        assert_eq!(
            control
                .store
                .claim(&request, unix_seconds())
                .unwrap()
                .grant
                .request_hash,
            grant.request_hash
        );
        let other = NodeIdentity::generate();
        let (other_request, _) = request_from(&invitation.invitation, &other);
        assert!(control.store.claim(&other_request, unix_seconds()).is_err());
        assert!(!policy.is_authorized_submitter(&other_request.body.requester));
        drop(control);
        drop(policy);
        let (_, reopened_policy) = setup(issuer, dht, tmp.path());
        assert!(reopened_policy.is_authorized_submitter(&request.body.requester));
    }

    #[tokio::test]
    async fn forged_and_expired_enrollment_requests_never_authorize() {
        let tmp = TempDir::new().unwrap();
        let (control, policy) = setup(
            NodeIdentity::generate(),
            Arc::new(MemoryDht::default()),
            tmp.path(),
        );
        let invitation = control.create_invitation(60).await.unwrap();
        let client = NodeIdentity::generate();
        let (request, descriptor) = request_from(&invitation.invitation, &client);
        let mut forged = request.clone();
        forged.body.requester = hex(&NodeIdentity::generate().peer_id_bytes());
        assert!(control.store.claim(&forged, unix_seconds()).is_err());
        let mut forged = request.clone();
        forged.requester_signature = "00".repeat(64);
        assert!(control.store.claim(&forged, unix_seconds()).is_err());
        let mut forged = request.clone();
        forged.delegation_signature = "00".repeat(64);
        assert!(control.store.claim(&forged, unix_seconds()).is_err());
        assert!(control
            .store
            .claim(&request, descriptor.expires_at)
            .is_err());
        assert!(parse_invitation(&invitation.invitation, descriptor.expires_at).is_err());
        assert!(!policy.is_authorized_submitter(&request.body.requester));
        assert!(control.create_invitation(0).await.is_err());
        assert!(control
            .create_invitation(MAX_INVITE_TTL_SECS + 1)
            .await
            .is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn enrollment_completes_over_public_records_without_publishing_seed_and_survives_client_restart(
    ) {
        let tmp = TempDir::new().unwrap();
        let dht = Arc::new(MemoryDht::default());
        let issuer = NodeIdentity::generate();
        let client = NodeIdentity::generate();
        let (server, policy) = setup(issuer.clone(), Arc::clone(&dht), &tmp.path().join("server"));
        let (consumer, _) = setup(client.clone(), Arc::clone(&dht), &tmp.path().join("client"));
        let response = server.create_invitation(900).await.unwrap();
        let (private_invitation, _) =
            parse_invitation(&response.invitation, unix_seconds()).unwrap();
        assert_eq!(
            consumer.enroll(&response.invitation).await.unwrap().state,
            "pending"
        );
        server.poll_issued_invitations().await;
        for _ in 0..10 {
            if consumer.enrollment_status().state == "authorized" {
                break;
            }
            tokio::time::advance(Duration::from_secs(2)).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(consumer.enrollment_status().state, "authorized");
        assert!(consumer.is_enrolled_with(&issuer.peer_id_bytes()));
        assert!(policy.is_authorized_submitter(&hex(&client.peer_id_bytes())));
        for bytes in dht.0.lock().unwrap().values() {
            let text = String::from_utf8_lossy(bytes);
            assert!(!text.contains(&private_invitation.delegation_seed));
            assert!(!text.contains("delegation_seed"));
        }
        let ledger = fs::read_to_string(tmp.path().join("server/enrollment.json")).unwrap();
        assert!(!ledger.contains(&private_invitation.delegation_seed));
        assert!(!ledger.contains("delegation_seed"));
        drop(consumer);
        let (reopened, reopened_policy) =
            setup(client, Arc::clone(&dht), &tmp.path().join("client"));
        assert_eq!(reopened.enrollment_status().state, "authorized");
        assert_eq!(reopened.authorized_issuers(), vec![issuer.peer_id_bytes()]);
        assert_eq!(
            reopened.authorized_issuer_peers().collect::<Vec<_>>(),
            vec![peer_id_from_ed25519_pubkey(&issuer.peer_id_bytes()).unwrap()]
        );
        assert_eq!(
            reopened.authorized_circle_peers(&reopened_policy),
            HashSet::from([peer_id_from_ed25519_pubkey(&issuer.peer_id_bytes()).unwrap()])
        );
    }

    #[tokio::test]
    async fn expired_grants_fail_closed_after_restart() {
        let tmp = TempDir::new().unwrap();
        let dht = Arc::new(MemoryDht::default());
        let issuer = NodeIdentity::generate();
        let (control, policy) = setup(issuer.clone(), Arc::clone(&dht), tmp.path());
        let invitation = control.create_invitation(60).await.unwrap();
        let client = NodeIdentity::generate();
        let (request, _) = request_from(&invitation.invitation, &client);
        control.store.claim(&request, unix_seconds()).unwrap();
        {
            let mut ledger = control.store.ledger.lock().unwrap();
            ledger.grants[0].expires_at = unix_seconds() - 1;
            control.store.persist(&ledger).unwrap();
        }
        assert!(!policy.is_authorized_submitter(&request.body.requester));
        assert!(control.authorized_circle_peers(&policy).is_empty());
        let (control, reopened) = setup(issuer, dht, tmp.path());
        assert!(!reopened.is_authorized_submitter(&request.body.requester));
        assert!(control.authorized_circle_peers(&reopened).is_empty());
    }

    #[tokio::test]
    async fn failed_atomic_persistence_does_not_consume_or_authorize_invitation() {
        let tmp = TempDir::new().unwrap();
        let (control, policy) = setup(
            NodeIdentity::generate(),
            Arc::new(MemoryDht::default()),
            tmp.path(),
        );
        let invitation = control.create_invitation(60).await.unwrap();
        let client = NodeIdentity::generate();
        let (request, _) = request_from(&invitation.invitation, &client);
        let path = &control.store.path;
        let backup = tmp.path().join("saved-ledger.json");
        fs::rename(path, &backup).unwrap();
        fs::create_dir(path).unwrap();
        assert!(control.store.claim(&request, unix_seconds()).is_err());
        assert!(!policy.is_authorized_submitter(&request.body.requester));
        fs::remove_dir(path).unwrap();
        fs::rename(backup, path).unwrap();
        assert!(control.store.claim(&request, unix_seconds()).is_ok());
        assert!(policy.is_authorized_submitter(&request.body.requester));
    }

    #[tokio::test]
    async fn control_token_auth_and_input_bounds_are_enforced() {
        let tmp = TempDir::new().unwrap();
        let identity = NodeIdentity::generate();
        let dht = Arc::new(MemoryDht::default());
        let (control, _) = setup(identity.clone(), Arc::clone(&dht), tmp.path());
        let token = fs::read_to_string(tmp.path().join("control.token")).unwrap();
        assert_eq!(token.len(), 64);
        assert!(control.authorize_bearer(&format!("Bearer {token}")));
        assert!(!control.authorize_bearer(&token));
        assert!(!control.authorize_bearer("Bearer wrong"));
        assert!(control
            .enroll(&"x".repeat(MAX_INVITATION_BYTES + 1))
            .await
            .is_err());
        let (reopened, _) = setup(identity, dht, tmp.path());
        assert!(reopened.authorize_bearer(&format!("Bearer {token}")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(tmp.path().join("control.token"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            fs::set_permissions(
                tmp.path().join("control.token"),
                fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            assert!(ConsumerControl::open(
                NodeIdentity::generate(),
                Arc::new(MemoryDht::default()),
                Arc::new(PolicyEngine::new_for_tests(
                    PolicyConfig::default(),
                    PolicyState::default()
                )),
                tmp.path().join("other.json"),
                tmp.path().join("control.token")
            )
            .is_err());
        }
    }

    #[test]
    fn bridge_token_path_is_private_and_must_be_independent() {
        let tmp = TempDir::new().unwrap();
        let token_path = tmp.path().join("control.token");
        let bridge_path = tmp.path().join("custom-bridge.token");
        let identity = NodeIdentity::generate();
        let open = |path: PathBuf| {
            ConsumerControl::open_with_bridge_token(
                identity.clone(),
                Arc::new(MemoryDht::default()),
                Arc::new(PolicyEngine::new_for_tests(
                    PolicyConfig::default(),
                    PolicyState::default(),
                )),
                tmp.path().join("enrollment.json"),
                token_path.clone(),
                path,
            )
        };
        // An explicit override cannot alias the control token, either as the
        // same path or as a second path containing the same secret.
        assert!(open(token_path.clone()).is_err());
        let control = fs::read_to_string(&token_path).unwrap();
        atomic_private_write(&bridge_path, control.as_bytes()).unwrap();
        assert!(open(bridge_path.clone()).is_err());
        atomic_private_write(&bridge_path, control.to_ascii_uppercase().as_bytes()).unwrap();
        assert!(open(bridge_path.clone()).is_err());
        atomic_private_write(
            &bridge_path,
            hex(&identity.signing_key().to_bytes()).as_bytes(),
        )
        .unwrap();
        assert!(open(bridge_path.clone()).is_err());
        fs::remove_file(&bridge_path).unwrap();
        let opened = open(bridge_path.clone()).unwrap();
        let bridge = fs::read_to_string(&bridge_path).unwrap();
        assert!(opened.authorize_bridge_bearer(&format!("Bearer {bridge}")));
        assert!(!opened.authorize_bearer(&format!("Bearer {bridge}")));
        assert!(!opened.authorize_bridge_bearer(&format!("Bearer {control}")));
        assert!(!opened.authorize_bridge_bearer(&format!("Bearer {bridge}, Bearer {control}")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&bridge_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            fs::set_permissions(&bridge_path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(open(bridge_path).is_err());
        }
    }

    #[tokio::test]
    async fn invitation_count_is_bounded() {
        let tmp = TempDir::new().unwrap();
        let (control, _) = setup(
            NodeIdentity::generate(),
            Arc::new(MemoryDht::default()),
            tmp.path(),
        );
        for _ in 0..MAX_PENDING_INVITES {
            control.create_invitation(60).await.unwrap();
        }
        assert!(control.create_invitation(60).await.is_err());
    }

    #[tokio::test]
    async fn forged_approval_and_cross_request_approval_are_rejected() {
        let tmp = TempDir::new().unwrap();
        let issuer = NodeIdentity::generate();
        let (control, _) = setup(issuer.clone(), Arc::new(MemoryDht::default()), tmp.path());
        let invitation = control.create_invitation(60).await.unwrap();
        let client = NodeIdentity::generate();
        let (request, descriptor) = request_from(&invitation.invitation, &client);
        let body = control.store.claim(&request, unix_seconds()).unwrap().grant;
        let approval = Approval {
            issuer_signature: sign(&issuer, APPROVAL_DOMAIN, &body).unwrap(),
            body,
        };
        assert!(validate_approval(&approval, &request, &descriptor, unix_seconds()).is_ok());
        let mut forged = approval.clone();
        forged.issuer_signature = "00".repeat(64);
        assert!(validate_approval(&forged, &request, &descriptor, unix_seconds()).is_err());
        let mut substituted = request.clone();
        substituted.body.requester = hex(&NodeIdentity::generate().peer_id_bytes());
        assert!(validate_approval(&approval, &substituted, &descriptor, unix_seconds()).is_err());
        let mut extended = approval.clone();
        extended.body.expires_at += 1;
        extended.issuer_signature = sign(&issuer, APPROVAL_DOMAIN, &extended.body).unwrap();
        assert!(validate_approval(&extended, &request, &descriptor, unix_seconds()).is_err());
    }

    #[test]
    fn concurrent_control_token_creators_publish_one_complete_private_token() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("token");
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let handles = (0..8)
            .map(|_| {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    control_token(&path).unwrap()
                })
            })
            .collect::<Vec<_>>();
        let values = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>();
        assert!(values.iter().all(|t| t == &values[0] && t.len() == 64));
        assert_eq!(fs::read_to_string(path).unwrap(), values[0]);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn control_files_reject_symlink_destinations() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        fs::write(&real, "f".repeat(64)).unwrap();
        let link = tmp.path().join("link");
        symlink(&real, &link).unwrap();
        assert!(control_token(&link).is_err());
        assert!(atomic_private_write(&link, b"private").is_err());
        assert_eq!(fs::read_to_string(real).unwrap(), "f".repeat(64));
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_initial_publish_releases_enrollment_and_retry_completes() {
        #[derive(Default)]
        struct CancelFirstPublish {
            data: MemoryDht,
            attempts: std::sync::atomic::AtomicUsize,
            entered: tokio::sync::Notify,
        }
        #[async_trait]
        impl DhtTransport for CancelFirstPublish {
            async fn put_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<()> {
                if self
                    .attempts
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                    == 0
                {
                    self.entered.notify_one();
                    std::future::pending::<()>().await;
                }
                self.data.put_record(key, value).await
            }
            async fn get_record(&self, key: Vec<u8>) -> Result<Vec<Vec<u8>>> {
                self.data.get_record(key).await
            }
        }
        let tmp = TempDir::new().unwrap();
        let dht = Arc::new(CancelFirstPublish::default());
        let issuer = NodeIdentity::generate();
        let client = NodeIdentity::generate();
        let make_control = |identity: NodeIdentity, dir: &Path| {
            let policy = Arc::new(PolicyEngine::new_for_tests(
                PolicyConfig::default(),
                PolicyState::default(),
            ));
            ConsumerControl::open(
                identity,
                dht.clone(),
                policy,
                dir.join("enrollment.json"),
                dir.join("control.token"),
            )
            .unwrap()
        };
        let server = make_control(issuer.clone(), &tmp.path().join("server"));
        let consumer = make_control(client, &tmp.path().join("consumer"));
        let invitation = server.create_invitation(900).await.unwrap().invitation;
        let cancelled_consumer = Arc::clone(&consumer);
        let cancelled_invitation = invitation.clone();
        let cancelled =
            tokio::spawn(async move { cancelled_consumer.enroll(&cancelled_invitation).await });
        dht.entered.notified().await;
        assert!(consumer
            .enrolling
            .load(std::sync::atomic::Ordering::Acquire));
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());
        assert!(!consumer
            .enrolling
            .load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(consumer.enroll(&invitation).await.unwrap().state, "pending");
        // The permit must remain owned by the background task after returning
        // the pending HTTP response, so a second live enrollment still refuses.
        assert!(consumer.enroll(&invitation).await.is_err());
        server.poll_issued_invitations().await;
        for _ in 0..10 {
            if consumer.enrollment_status().state == "authorized" {
                break;
            }
            tokio::time::advance(Duration::from_secs(2)).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(consumer.enrollment_status().state, "authorized");
        assert!(consumer.is_enrolled_with(&issuer.peer_id_bytes()));
        assert!(!consumer
            .enrolling
            .load(std::sync::atomic::Ordering::Acquire));

        // Verify directional classification and durable revocation.
        let empty_policy =
            PolicyEngine::new_for_tests(PolicyConfig::default(), PolicyState::default());
        let issuer_peer = peer_id_from_ed25519_pubkey(&issuer.peer_id_bytes()).unwrap();
        let client_peer = peer_id_from_ed25519_pubkey(&consumer.identity.peer_id_bytes()).unwrap();
        assert_eq!(
            consumer.peer_enrollment_direction(&issuer_peer, &empty_policy),
            "outbound_only"
        );
        assert_eq!(
            server.peer_enrollment_direction(&client_peer, &empty_policy),
            "inbound_only"
        );
        let revoked = server.revoke_peer(&client_peer).unwrap();
        assert_eq!(revoked.removed_issued_grants, 1);
        assert!(!server
            .store
            .is_authorized(&hex::encode(consumer.identity.peer_id_bytes())));
        assert_eq!(
            server.peer_enrollment_direction(&client_peer, &empty_policy),
            "none"
        );
    }

    fn peer(identity: &NodeIdentity) -> PeerId {
        peer_id_from_ed25519_pubkey(&identity.peer_id_bytes()).unwrap()
    }

    fn token_of(invitation: &str) -> &str {
        invitation.strip_prefix("lucid://join/").unwrap()
    }

    /// Drive the joiner's background approval task on a paused clock.
    async fn wait_for_state(control: &ConsumerControl, state: &str, steps: usize) {
        for _ in 0..steps {
            if control.enrollment_status().state == state {
                return;
            }
            tokio::time::advance(POLL_INTERVAL).await;
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn universal_links_parse_locally_and_reject_bad_input() {
        let tmp = TempDir::new().unwrap();
        let dht = Arc::new(MemoryDht::default());
        let (control, _) = setup(NodeIdentity::generate(), Arc::clone(&dht), tmp.path());
        let response = control.create_invitation(900).await.unwrap();
        let token = token_of(&response.invitation);
        assert_eq!(response.universal_url, universal_join_url(token));
        assert_eq!(
            response.universal_url,
            format!("https://phasebased.net/join#{token}")
        );
        assert!(!response.mutual);
        let (expected, _) = parse_invitation(&response.invitation, unix_seconds()).unwrap();
        for link in [
            format!("lucid://join/{token}"),
            format!("https://phasebased.net/join#{token}"),
            format!("https://phasebased.net/join/#{token}"),
            format!("https://phasebased.net/join.html#{token}"),
            format!("  https://phasebased.net/join#{token}\n"),
        ] {
            let (parsed, _) =
                parse_invitation(&link, unix_seconds()).unwrap_or_else(|e| panic!("{link}: {e}"));
            assert_eq!(parsed.descriptor.id, expected.descriptor.id);
        }
        let oversized = format!(
            "https://phasebased.net/join#{}",
            "A".repeat(MAX_INVITATION_BYTES)
        );
        for bad in [
            format!("https://evil.example/join#{token}"),
            format!("http://phasebased.net/join#{token}"),
            format!("https://phasebased.net.evil.example/join#{token}"),
            format!("https://phasebased.net/join?x=1#{token}"),
            format!("https://phasebased.net/joinx#{token}"),
            format!("https://phasebased.net/join#{token}&x"),
            format!("https://phasebased.net/join#{token}="),
            format!("https://phasebased.net/join#%20{token}"),
            format!(
                "https://phasebased.net/join#{}",
                token.replacen('A', "+", 1)
            ),
            format!(
                "https://phasebased.net/join#{}",
                token.replacen('A', "/", 1)
            ),
            format!("https://phasebased.net/join#{} ", &token[..token.len() / 2]),
            "https://phasebased.net/join#".to_string(),
            "lucid://join/".to_string(),
            "not an invitation".to_string(),
            oversized,
        ] {
            assert!(parse_invitation(&bad, unix_seconds()).is_err(), "{bad}");
        }
        let error = parse_invitation(
            &format!(
                "https://phasebased.net/join#{}",
                "A".repeat(MAX_INVITATION_BYTES)
            ),
            unix_seconds(),
        )
        .err()
        .unwrap();
        assert_eq!(error.to_string(), "invitation exceeds size limit");
        // Parsing is local: nothing was published while checking any link.
        assert!(dht.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn legacy_descriptor_without_mutual_deserializes_as_one_way() {
        #[derive(Serialize)]
        struct LegacyDescriptor<'a> {
            schema: u32,
            issuer: &'a str,
            id: &'a str,
            delegation_key: &'a str,
            expires_at: u64,
            grant_expires_at: u64,
        }
        let issuer = NodeIdentity::generate();
        let delegation = NodeIdentity::generate();
        let now = unix_seconds();
        let issuer_hex = hex(&issuer.peer_id_bytes());
        let delegation_hex = hex(&delegation.peer_id_bytes());
        let id = uuid::Uuid::new_v4().simple().to_string();
        let legacy = LegacyDescriptor {
            schema: SCHEMA,
            issuer: &issuer_hex,
            id: &id,
            delegation_key: &delegation_hex,
            expires_at: now + 600,
            grant_expires_at: now + GRANT_TTL_SECS,
        };
        // A v0.3.1 issuer signed exactly these bytes.
        let signature = sign(&issuer, INVITE_DOMAIN, &legacy).unwrap();
        let document = serde_json::json!({
            "descriptor": legacy,
            "issuer_signature": signature,
            "delegation_seed": hex(&delegation.signing_key().to_bytes()),
        });
        assert!(!document.to_string().contains("mutual"));
        let link = format!(
            "lucid://join/{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&document).unwrap())
        );
        let (invitation, _) = parse_invitation(&link, now).unwrap();
        assert!(!invitation.descriptor.mutual);
        // A one-way descriptor still serializes byte-for-byte as v0.3.1 did.
        assert_eq!(
            domain_bytes(INVITE_DOMAIN, &invitation.descriptor).unwrap(),
            domain_bytes(INVITE_DOMAIN, &legacy).unwrap()
        );
        let tmp = TempDir::new().unwrap();
        let (control, _) = setup(
            NodeIdentity::generate(),
            Arc::new(MemoryDht::default()),
            tmp.path(),
        );
        let inspection = control.inspect_invitation(&link);
        assert!(inspection.valid, "{:?}", inspection.error);
        assert!(!inspection.mutual);
    }

    #[tokio::test]
    async fn mutual_flag_is_signed_and_cannot_be_flipped_in_transit() {
        let tmp = TempDir::new().unwrap();
        let (control, _) = setup(
            NodeIdentity::generate(),
            Arc::new(MemoryDht::default()),
            tmp.path(),
        );
        for mutual in [false, true] {
            let response = control.create_invitation_with(900, mutual).await.unwrap();
            assert_eq!(response.mutual, mutual);
            let (invitation, _) = parse_invitation(&response.invitation, unix_seconds()).unwrap();
            assert_eq!(invitation.descriptor.mutual, mutual);
            let mut document: serde_json::Value = serde_json::from_slice(
                &URL_SAFE_NO_PAD
                    .decode(token_of(&response.invitation))
                    .unwrap(),
            )
            .unwrap();
            document["descriptor"]["mutual"] = serde_json::json!(!mutual);
            let flipped = format!(
                "lucid://join/{}",
                URL_SAFE_NO_PAD.encode(serde_json::to_vec(&document).unwrap())
            );
            assert!(parse_invitation(&flipped, unix_seconds()).is_err());
            assert!(!control.inspect_invitation(&flipped).valid);
        }
    }

    #[tokio::test]
    async fn inspect_invitation_is_read_only_and_reveals_no_secrets() {
        let tmp = TempDir::new().unwrap();
        let dht = Arc::new(MemoryDht::default());
        let issuer = NodeIdentity::generate();
        let (server, _) = setup(issuer.clone(), Arc::clone(&dht), &tmp.path().join("server"));
        let (joiner, _) = setup(
            NodeIdentity::generate(),
            Arc::clone(&dht),
            &tmp.path().join("joiner"),
        );
        let response = server.create_invitation_with(600, true).await.unwrap();
        let (private_invitation, _) =
            parse_invitation(&response.invitation, unix_seconds()).unwrap();
        let ledger_before = fs::read(tmp.path().join("server/enrollment.json")).unwrap();
        for link in [&response.invitation, &response.universal_url] {
            let inspection = joiner.inspect_invitation(link);
            let expected_fingerprint = hex(&Sha256::digest(issuer.peer_id_bytes())[..4]);
            let expected_peer_id = peer_id_from_ed25519_pubkey(&issuer.peer_id_bytes())
                .unwrap()
                .to_string();
            assert_eq!(
                inspection,
                InviteInspection {
                    valid: true,
                    error: None,
                    mutual: true,
                    expires_at: Some(response.expires_at),
                    issuer_fingerprint: Some(expected_fingerprint.clone()),
                    issuer_peer_id: Some(expected_peer_id),
                }
            );
            assert_eq!(expected_fingerprint.len(), 8);
            assert!(expected_fingerprint
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
            let json = serde_json::to_string(&inspection).unwrap();
            assert!(!json.contains(&private_invitation.delegation_seed));
            assert!(!json.contains(&private_invitation.issuer_signature));
            assert!(!json.contains(&private_invitation.descriptor.issuer));
        }
        // No DHT record, no ledger write, no enrollment state change.
        assert!(dht.0.lock().unwrap().is_empty());
        assert!(!tmp.path().join("joiner/enrollment.json").exists());
        assert_eq!(
            fs::read(tmp.path().join("server/enrollment.json")).unwrap(),
            ledger_before
        );
        assert_eq!(joiner.enrollment_status().state, "idle");
        assert!(!joiner.enrolling.load(std::sync::atomic::Ordering::Acquire));
        let invalid = joiner.inspect_invitation("https://phasebased.net/join#not-a-token");
        assert!(!invalid.valid);
        assert!(invalid.error.is_some());
        assert_eq!(
            (
                invalid.mutual,
                invalid.expires_at,
                invalid.issuer_fingerprint,
                invalid.issuer_peer_id,
            ),
            (false, None, None, None)
        );
        let expired = joiner.inspect_invitation(&{
            let (mut invitation, _) =
                parse_invitation(&response.invitation, unix_seconds()).unwrap();
            invitation.descriptor.expires_at = unix_seconds() - 1;
            format!(
                "lucid://join/{}",
                URL_SAFE_NO_PAD.encode(serde_json::to_vec(&invitation).unwrap())
            )
        });
        assert!(!expired.valid);
    }

    #[tokio::test(start_paused = true)]
    async fn mutual_enrollment_grants_both_directions_in_one_step() {
        let tmp = TempDir::new().unwrap();
        let dht = Arc::new(MemoryDht::default());
        let issuer = NodeIdentity::generate();
        let client = NodeIdentity::generate();
        let (server, server_policy) =
            setup(issuer.clone(), Arc::clone(&dht), &tmp.path().join("server"));
        let (consumer, consumer_policy) =
            setup(client.clone(), Arc::clone(&dht), &tmp.path().join("client"));
        let response = server.create_invitation_with(900, true).await.unwrap();
        assert!(response.mutual);
        let status = consumer
            .enroll_with(&response.universal_url, true)
            .await
            .unwrap();
        assert_eq!(status.state, "pending");
        // The joiner's grant back is not persisted before the issuer approves.
        assert!(consumer.store.ledger.lock().unwrap().grants.is_empty());
        assert!(!consumer_policy.is_authorized_submitter(&hex(&issuer.peer_id_bytes())));

        server.poll_issued_invitations().await;
        // The issuer records both directions atomically as soon as it claims.
        assert_eq!(
            server.peer_enrollment_direction(&peer(&client), &server_policy),
            "mutual"
        );
        assert!(server.is_enrolled_with(&client.peer_id_bytes()));
        assert_eq!(server.enrollment_status().state, "authorized");
        let joins = server.recent_joins();
        assert_eq!(joins.len(), 1);
        assert_eq!(joins[0].invitation_id, response.invitation_id);
        assert_eq!(joins[0].peer_id, peer(&client).to_string());
        assert!(joins[0].mutual);
        assert!(joins[0].joined_at > 0);

        wait_for_state(&consumer, "authorized", 10).await;
        assert_eq!(consumer.enrollment_status().state, "authorized");
        assert_eq!(
            consumer.peer_enrollment_direction(&peer(&issuer), &consumer_policy),
            "mutual"
        );
        assert!(consumer_policy.is_authorized_submitter(&hex(&issuer.peer_id_bytes())));
        assert!(server_policy.is_authorized_submitter(&hex(&client.peer_id_bytes())));

        // Re-polling the same request is idempotent and records no second join.
        server.poll_issued_invitations().await;
        assert_eq!(server.recent_joins().len(), 1);
        assert_eq!(server.store.ledger.lock().unwrap().grants.len(), 1);

        // Both directions survive a restart on both devices.
        drop(server);
        drop(consumer);
        let (server, server_policy) =
            setup(issuer.clone(), Arc::clone(&dht), &tmp.path().join("server"));
        let (consumer, consumer_policy) =
            setup(client.clone(), Arc::clone(&dht), &tmp.path().join("client"));
        assert_eq!(
            server.peer_enrollment_direction(&peer(&client), &server_policy),
            "mutual"
        );
        assert_eq!(
            consumer.peer_enrollment_direction(&peer(&issuer), &consumer_policy),
            "mutual"
        );
        assert_eq!(server.enrollment_status().state, "authorized");
        // Revocation on the joiner removes both directions for that peer.
        let summary = consumer.revoke_peer(&peer(&issuer)).unwrap();
        assert_eq!(summary.removed_issued_grants, 1);
        assert_eq!(summary.removed_received_grants, 1);
        assert_eq!(
            consumer.peer_enrollment_direction(&peer(&issuer), &consumer_policy),
            "none"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn declining_mutual_or_one_way_invitation_enrolls_one_way() {
        for (offer_mutual, accept_mutual) in [(true, false), (false, true), (false, false)] {
            let tmp = TempDir::new().unwrap();
            let dht = Arc::new(MemoryDht::default());
            let issuer = NodeIdentity::generate();
            let client = NodeIdentity::generate();
            let (server, server_policy) =
                setup(issuer.clone(), Arc::clone(&dht), &tmp.path().join("server"));
            let (consumer, consumer_policy) =
                setup(client.clone(), Arc::clone(&dht), &tmp.path().join("client"));
            let response = server
                .create_invitation_with(900, offer_mutual)
                .await
                .unwrap();
            consumer
                .enroll_with(&response.invitation, accept_mutual)
                .await
                .unwrap();
            server.poll_issued_invitations().await;
            wait_for_state(&consumer, "authorized", 10).await;
            let case = format!("offer={offer_mutual} accept={accept_mutual}");
            assert_eq!(consumer.enrollment_status().state, "authorized", "{case}");
            assert_eq!(
                server.peer_enrollment_direction(&peer(&client), &server_policy),
                "inbound_only",
                "{case}"
            );
            assert_eq!(
                consumer.peer_enrollment_direction(&peer(&issuer), &consumer_policy),
                "outbound_only",
                "{case}"
            );
            assert!(
                consumer.store.ledger.lock().unwrap().grants.is_empty(),
                "{case}"
            );
            assert!(
                server.store.ledger.lock().unwrap().received.is_empty(),
                "{case}"
            );
            assert_eq!(server.enrollment_status().state, "idle", "{case}");
            let joins = server.recent_joins();
            assert_eq!(joins.len(), 1, "{case}");
            assert!(!joins[0].mutual, "{case}");
        }
    }

    #[tokio::test]
    async fn forged_reciprocal_approvals_fail_closed() {
        let tmp = TempDir::new().unwrap();
        let issuer = NodeIdentity::generate();
        let (control, policy) = setup(issuer.clone(), Arc::new(MemoryDht::default()), tmp.path());
        let mutual = control.create_invitation_with(900, true).await.unwrap();
        let other_mutual = control.create_invitation_with(900, true).await.unwrap();
        let one_way = control.create_invitation(900).await.unwrap();
        let client = NodeIdentity::generate();
        let stranger = NodeIdentity::generate();
        let now = unix_seconds();
        let (valid, _) = signed_request(&mutual.invitation, &client, true);
        let (other_descriptor_request, other_descriptor) =
            signed_request(&other_mutual.invitation, &client, true);
        let reciprocal = valid.reciprocal_approval.clone().unwrap();
        let forge = |mutate: &dyn Fn(&mut ApprovalBody), signer: &NodeIdentity| {
            let mut request = valid.clone();
            let approval = request.reciprocal_approval.as_mut().unwrap();
            mutate(&mut approval.body);
            approval.issuer_signature = sign(signer, APPROVAL_DOMAIN, &approval.body).unwrap();
            request
        };
        let mut cases: Vec<(&str, EnrollmentRequest)> = Vec::new();
        // 1. The invitation did not offer a mutual circle.
        cases.push(("one-way invitation, mutual request", {
            signed_request(&one_way.invitation, &client, true).0
        }));
        cases.push(("one-way invitation, grafted grant", {
            let mut request = signed_request(&one_way.invitation, &client, false).0;
            request.reciprocal_approval = Some(reciprocal.clone());
            request
        }));
        // 2. Wrong issuer, requester, or schema.
        cases.push((
            "issuer is not the requester",
            forge(&|b| b.issuer = hex(&stranger.peer_id_bytes()), &stranger),
        ));
        cases.push((
            "grant is not for this node",
            forge(&|b| b.requester = hex(&stranger.peer_id_bytes()), &client),
        ));
        cases.push(("wrong schema", forge(&|b| b.schema = SCHEMA + 1, &client)));
        // 3. Bound to another invitation or request (replay).
        cases.push((
            "other invitation id",
            forge(&|b| b.invitation_id = other_descriptor.id.clone(), &client),
        ));
        cases.push(("replayed grant from another invitation", {
            let mut request = valid.clone();
            request.reciprocal_approval = other_descriptor_request.reciprocal_approval.clone();
            request
        }));
        cases.push((
            "other request hash",
            forge(&|b| b.request_hash = "00".repeat(32), &client),
        ));
        // 4. Lifetime outside the invitation's grant window.
        cases.push((
            "excessive lifetime",
            forge(&|b| b.expires_at = now + GRANT_TTL_SECS + 3600, &client),
        ));
        cases.push((
            "longer than the invitation's grant",
            forge(&|b| b.expires_at += 1, &client),
        ));
        cases.push((
            "already expired",
            forge(&|b| b.expires_at = now - 1, &client),
        ));
        // 5. Signature does not verify under the requester's key.
        cases.push(("zero signature", {
            let mut request = valid.clone();
            request
                .reciprocal_approval
                .as_mut()
                .unwrap()
                .issuer_signature = "00".repeat(64);
            request
        }));
        cases.push(("signed by another key", forge(&|_| {}, &stranger)));
        cases.push(("signed under another domain", {
            let mut request = valid.clone();
            let approval = request.reciprocal_approval.as_mut().unwrap();
            approval.issuer_signature = sign(&client, INVITE_DOMAIN, &approval.body).unwrap();
            request
        }));
        // The signed request consent and the grant must agree.
        cases.push(("stripped grant", {
            let mut request = valid.clone();
            request.reciprocal_approval = None;
            request
        }));
        cases.push(("grant grafted onto a one-way request", {
            let mut request = signed_request(&mutual.invitation, &client, false).0;
            request.reciprocal_approval = Some(reciprocal.clone());
            request
        }));
        for (label, request) in &cases {
            assert!(control.store.claim(request, now).is_err(), "{label}");
        }
        let client_hex = hex(&client.peer_id_bytes());
        assert!(!policy.is_authorized_submitter(&client_hex));
        {
            let ledger = control.store.ledger.lock().unwrap();
            assert!(ledger.grants.is_empty());
            assert!(ledger.received.is_empty());
            assert!(ledger.issued.iter().all(|x| x.claimed_requester.is_none()));
        }
        // The untampered request still succeeds afterwards: none was consumed.
        let claim = control.store.claim(&valid, now).unwrap();
        assert!(claim.newly_granted && claim.mutual);
        assert!(policy.is_authorized_submitter(&client_hex));
        assert!(control.is_enrolled_with(&client.peer_id_bytes()));
        assert_eq!(
            control.peer_enrollment_direction(&peer(&client), &policy),
            "mutual"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_mutual_enrollment_leaves_no_dangling_grant() {
        let tmp = TempDir::new().unwrap();
        let dht = Arc::new(MemoryDht::default());
        let issuer = NodeIdentity::generate();
        let client = NodeIdentity::generate();
        let (server, _) = setup(issuer.clone(), Arc::clone(&dht), &tmp.path().join("server"));
        let (consumer, consumer_policy) =
            setup(client.clone(), Arc::clone(&dht), &tmp.path().join("client"));
        let response = server.create_invitation_with(900, true).await.unwrap();
        // The issuer never comes online to approve.
        consumer
            .enroll_with(&response.invitation, true)
            .await
            .unwrap();
        let steps = (ENROLLMENT_DEADLINE.as_secs() / POLL_INTERVAL.as_secs()) as usize + 5;
        wait_for_state(&consumer, "failed", steps).await;
        assert_eq!(consumer.enrollment_status().state, "failed");
        assert!(!consumer
            .enrolling
            .load(std::sync::atomic::Ordering::Acquire));
        let issuer_hex = hex(&issuer.peer_id_bytes());
        assert!(!consumer_policy.is_authorized_submitter(&issuer_hex));
        assert_eq!(
            consumer.peer_enrollment_direction(&peer(&issuer), &consumer_policy),
            "none"
        );
        let ledger = consumer.store.ledger.lock().unwrap();
        assert!(ledger.grants.is_empty());
        assert!(ledger.received.is_empty());
        drop(ledger);
        assert!(!tmp.path().join("client/enrollment.json").exists());
    }

    #[tokio::test]
    async fn failed_persistence_of_approval_stores_neither_direction() {
        let tmp = TempDir::new().unwrap();
        let issuer = NodeIdentity::generate();
        let client = NodeIdentity::generate();
        let (server, _) = setup(
            issuer.clone(),
            Arc::new(MemoryDht::default()),
            &tmp.path().join("server"),
        );
        let (consumer, consumer_policy) = setup(
            client.clone(),
            Arc::new(MemoryDht::default()),
            &tmp.path().join("client"),
        );
        let response = server.create_invitation_with(900, true).await.unwrap();
        let (invitation, delegation) =
            parse_invitation(&response.invitation, unix_seconds()).unwrap();
        let (request, reciprocal) = build_request(&client, &invitation, &delegation, true).unwrap();
        let body = server.store.claim(&request, unix_seconds()).unwrap().grant;
        let approval = Approval {
            issuer_signature: sign(&issuer, APPROVAL_DOMAIN, &body).unwrap(),
            body,
        };
        validate_approval(&approval, &request, &invitation.descriptor, unix_seconds()).unwrap();
        // Make the joiner's atomic write fail: the ledger path is a directory.
        fs::create_dir_all(&consumer.store.path).unwrap();
        assert!(consumer
            .store
            .accept_approval(approval.clone(), reciprocal.clone())
            .is_err());
        assert!(!consumer.store.has_received_grant());
        assert!(!consumer_policy.is_authorized_submitter(&hex(&issuer.peer_id_bytes())));
        assert!(consumer.store.ledger.lock().unwrap().grants.is_empty());
        fs::remove_dir(&consumer.store.path).unwrap();
        consumer
            .store
            .accept_approval(approval, reciprocal)
            .unwrap();
        assert_eq!(
            consumer.peer_enrollment_direction(&peer(&issuer), &consumer_policy),
            "mutual"
        );
    }

    #[tokio::test]
    async fn recent_joins_are_bounded_and_newest_first() {
        let tmp = TempDir::new().unwrap();
        let (control, _) = setup(
            NodeIdentity::generate(),
            Arc::new(MemoryDht::default()),
            tmp.path(),
        );
        let joiners: Vec<_> = (0..RECENT_JOINS_CAP + 3)
            .map(|_| NodeIdentity::generate())
            .collect();
        for (i, joiner) in joiners.iter().enumerate() {
            let invite_id = format!("{i:032x}");
            control.record_join(
                &invite_id,
                &hex(&joiner.peer_id_bytes()),
                i % 2 == 0,
                i as u64,
            );
        }
        control.record_join("bad-invite", "not-a-key", true, 99);
        let joins = control.recent_joins();
        assert_eq!(joins.len(), RECENT_JOINS_CAP);
        assert_eq!(
            joins[0].invitation_id,
            format!("{:032x}", RECENT_JOINS_CAP + 2)
        );
        assert_eq!(joins[0].peer_id, peer(joiners.last().unwrap()).to_string());
        assert_eq!(joins[0].joined_at, (RECENT_JOINS_CAP + 2) as u64);
        assert_eq!(joins.last().unwrap().invitation_id, format!("{:032x}", 3));
        assert_eq!(joins.last().unwrap().peer_id, peer(&joiners[3]).to_string());
    }
}
