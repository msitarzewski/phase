// SPDX-License-Identifier: AGPL-3.0-or-later

//! Capability-specific dispatch over the existing signed JobRelay v2 plane.
//! A separate catalog operation avoids treating modality IDs as model CIDs or
//! weakening the public inference ingress. Binary artifacts are carried in
//! bounded, receipt-committed chunks; they are not exposed before verification.

use super::*;
use crate::{capability_bridge::BridgeRegistry, image_engine::ImageEngine};
use futures_util::{stream, StreamExt};
use phase_manifest::ManifestBuilder;
use phase_protocol::{
    CapabilityDescriptor, CapabilityJobSpec, CapabilityOffer, CapabilityOutput, CapabilityRequest,
    OutputChunk, ShareScope,
};
use phase_receipt::ReceiptBuilder;
use tokio::sync::mpsc;

const CATALOG_TIMEOUT: Duration = Duration::from_secs(5);
const CATALOG_MANIFEST_TTL: Duration = Duration::from_secs(30);
// Decoded input and serialized params share this budget. Reserve room for
// the signed JSON envelope, descriptor and Base64 padding.
const MAX_REMOTE_INPUT_BYTES: u64 = ((JOB_RELAY_STREAM_MAX_OPEN_BYTES - 16 * 1024) / 4 * 3) as u64;
const MAX_REMOTE_TEXT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_QUERY_PEERS: usize = 32;
const MAX_OFFERS_PER_PEER: usize = 128;
const MAX_CATALOG_BYTES: usize = 256 * 1024;
const CHUNK_BYTES: usize = 64 * 1024;
const CATALOG_KIND: &str = "capability_catalog";
const OUTPUT_KIND: &str = "capability_output";

fn is_text_output(descriptor: &CapabilityDescriptor) -> bool {
    descriptor.output_mime.starts_with("text/") || descriptor.output_mime == "application/json"
}

fn remote_descriptor(mut descriptor: CapabilityDescriptor) -> CapabilityDescriptor {
    descriptor.max_input_bytes = descriptor.max_input_bytes.min(MAX_REMOTE_INPUT_BYTES);
    if is_text_output(&descriptor) {
        descriptor.max_output_bytes = descriptor.max_output_bytes.min(MAX_REMOTE_TEXT_BYTES);
    }
    descriptor
}

fn remote_output_wire_cap(descriptor: &CapabilityDescriptor) -> usize {
    // JSON escaping can expand UTF-8 text output by up to six times.
    let bytes = if is_text_output(descriptor) {
        descriptor.max_output_bytes.min(MAX_REMOTE_TEXT_BYTES) * 6 + 4096
    } else {
        descriptor.max_output_bytes.div_ceil(3) * 4 + 4096
    };
    bytes as usize
}

fn signed_capability_job(
    identity: &NodeIdentity,
    operation: CapabilityJobSpec,
    ttl: Duration,
) -> Result<(SignedManifest<JobSpec>, Vec<u8>), String> {
    let job = ManifestBuilder::new(JobSpec::Capability(operation))
        .expires_at(
            chrono::Utc::now()
                + chrono::Duration::from_std(ttl).map_err(|_| "Invalid relay deadline")?,
        )
        .sign_with(identity)
        .map_err(|_| "Could not sign capability job")?;
    let payload = serde_json::to_vec(&job).map_err(|_| "Could not encode capability job")?;
    if payload.len() > JOB_RELAY_STREAM_MAX_OPEN_BYTES {
        return Err("Capability request exceeds relay size limit".into());
    }
    Ok((job, payload))
}

/// Candidate metadata for the local control API. Transport identity remains
/// internal and is never serialized to clients.
#[derive(Debug, Clone)]
pub struct RemoteCapability {
    pub descriptor: CapabilityDescriptor,
    pub provider_name: String,
    pub tier: PeerTier,
    pub(crate) peer: PeerId,
}

/// An unavailable public transport is not a malformed capability request.
/// Keep the distinction through the local HTTP error mapping.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CapabilityPreflightError {
    TransportUnavailable,
    InvalidInput,
}

fn scope_allows(descriptor: &CapabilityDescriptor, tier: PeerTier) -> bool {
    descriptor.validate().is_ok()
        && match tier {
            PeerTier::Local => true,
            PeerTier::TrustedCircle => descriptor.share_scope != ShareScope::LocalOnly,
            PeerTier::PublicPool => {
                descriptor.share_scope == ShareScope::PublicPool && descriptor.public_share_eligible
            }
        }
}

fn scope_for_tier(tier: PeerTier) -> ShareScope {
    match tier {
        PeerTier::Local => ShareScope::LocalOnly,
        PeerTier::TrustedCircle => ShareScope::TrustedCircle,
        PeerTier::PublicPool => ShareScope::PublicPool,
    }
}

fn scope_rank(tier: PeerTier) -> u8 {
    match tier {
        PeerTier::Local => 0,
        PeerTier::TrustedCircle => 1,
        PeerTier::PublicPool => 2,
    }
}

fn capability_rank_key(
    capability: &RemoteCapability,
    assessment: &crate::reputation::PeerAssessment,
    load: usize,
    metrics: Option<&phase_net::PeerTransportMetrics>,
) -> (u8, CandidateRankKey, String, String) {
    (
        scope_rank(capability.tier),
        candidate_rank_key(assessment, load, metrics, None),
        capability.descriptor.capability_id.clone(),
        capability.descriptor.model_id.clone(),
    )
}

impl Router {
    fn capability_trusted_peers(&self) -> HashSet<PeerId> {
        // Inbound submitter grants do not authorize sending our inputs to
        // that peer. Only active outbound grants authorize trusted routing.
        self.authorized_issuers()
    }

    fn capability_peer_tier(&self, peer: &PeerId) -> Option<PeerTier> {
        if peer == self.phase_net.local_peer_id() {
            return None;
        }
        let trusted = self.capability_trusted_peers();
        if trusted.contains(peer) && self.remote_peer_allowed(peer, &trusted, false) {
            return Some(PeerTier::TrustedCircle);
        }
        if self.public_consuming()
            && self.registry.public_capability_publishers().contains(peer)
            && self.remote_peer_allowed(peer, &trusted, true)
        {
            return Some(PeerTier::PublicPool);
        }
        None
    }

    /// Probe known circle members and signature-verified public rendezvous
    /// members with a bounded, metadata-only request. Live capability
    /// catalogs cannot outlive an expired bridge registration.
    pub async fn remote_capabilities(&self) -> Vec<RemoteCapability> {
        let mut peers = self.capability_trusted_peers();
        // Include reachable pinned peers; the actual tier filter rejects
        // all unpinned strangers outside the verified public namespace.
        peers.extend(self.phase_net.peer_transport_metrics().keys().copied());
        let public_transport_active = self.public_transport_active().await;
        if public_transport_active {
            peers.extend(self.registry.public_capability_publishers());
        }
        let mut eligible: Vec<_> = peers
            .into_iter()
            .filter_map(|peer| self.capability_peer_tier(&peer).map(|tier| (peer, tier)))
            .filter(|(_, tier)| *tier != PeerTier::PublicPool || public_transport_active)
            .collect();
        eligible.sort_by_key(|(peer, tier)| (scope_rank(*tier), peer.to_string()));
        eligible.truncate(MAX_QUERY_PEERS);
        let ids: Vec<_> = eligible.iter().map(|(peer, _)| *peer).collect();
        let assessments = if let Some(runtime) = &self.evidence {
            match runtime.assess_peers(&ids, unix_time_ms()).await {
                Ok(assessments) => assessments,
                Err(_) => return Vec::new(),
            }
        } else {
            ids.iter()
                .map(|peer| {
                    crate::reputation::assess_peer(
                        self.phase_net.local_peer_id(),
                        peer,
                        &[],
                        unix_time_ms(),
                        Default::default(),
                    )
                })
                .collect()
        };
        let assessments: HashMap<_, _> = ids.into_iter().zip(assessments).collect();
        eligible.retain(|(peer, _)| assessments.get(peer).is_some_and(|a| a.class.is_routable()));
        let mut capabilities: Vec<RemoteCapability> = stream::iter(eligible)
            .map(|(peer, tier)| async move {
                let operation = CapabilityJobSpec::Catalog {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    requested_scope: scope_for_tier(tier),
                };
                let bytes = self
                    .capability_round_trip(
                        peer,
                        tier,
                        operation,
                        CATALOG_TIMEOUT,
                        MAX_CATALOG_BYTES,
                        CATALOG_KIND,
                    )
                    .await;
                let Ok(bytes) = bytes else { return Vec::new() };
                let Ok(offers) = serde_json::from_slice::<Vec<CapabilityOffer>>(&bytes) else {
                    return Vec::new();
                };
                if offers.len() > MAX_OFFERS_PER_PEER
                    || self.capability_peer_tier(&peer) != Some(tier)
                {
                    return Vec::new();
                }
                let mut seen = HashSet::new();
                offers
                    .into_iter()
                    .filter(|offer| {
                        scope_allows(&offer.descriptor, tier)
                            && !offer.provider_name.is_empty()
                            && offer.provider_name.len() <= 160
                            && !offer.provider_name.chars().any(char::is_control)
                            && seen.insert((
                                offer.descriptor.capability_id.clone(),
                                offer.descriptor.model_id.clone(),
                            ))
                    })
                    .map(|offer| RemoteCapability {
                        descriptor: remote_descriptor(offer.descriptor),
                        provider_name: if tier == PeerTier::PublicPool {
                            "Public capability provider".into()
                        } else {
                            offer.provider_name
                        },
                        tier,
                        peer,
                    })
                    .collect::<Vec<_>>()
            })
            .buffer_unordered(8)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .flatten()
            .collect();
        let load = self
            .in_flight_by_peer
            .lock()
            .map(|load| load.clone())
            .unwrap_or_default();
        let metrics = self.phase_net.peer_transport_metrics();
        let public_metrics = self.public_transport_metrics().await;
        capabilities.sort_by_cached_key(|candidate| {
            capability_rank_key(
                candidate,
                &assessments[&candidate.peer],
                load.get(&candidate.peer).copied().unwrap_or(0),
                if candidate.tier == PeerTier::PublicPool {
                    public_metrics.get(&candidate.peer)
                } else {
                    metrics.get(&candidate.peer)
                },
            )
        });
        capabilities
    }

    fn remote_invoke_operation(
        &self,
        candidate: &RemoteCapability,
        mut request: CapabilityRequest,
    ) -> Result<CapabilityJobSpec, String> {
        if self.capability_peer_tier(&candidate.peer) != Some(candidate.tier)
            || !scope_allows(&candidate.descriptor, candidate.tier)
        {
            return Err("Capability provider is no longer eligible".into());
        }
        let descriptor = remote_descriptor(candidate.descriptor.clone());
        request.validate_remote_for(&descriptor)?;
        request.model_id = Some(descriptor.model_id.clone());
        // Consent is a local routing decision and must not be treated as
        // authority at the serving peer.
        request.allow_public_pool = None;
        Ok(CapabilityJobSpec::Invoke {
            request_id: uuid::Uuid::new_v4().to_string(),
            request,
            descriptor: Box::new(descriptor),
            requested_scope: scope_for_tier(candidate.tier),
        })
    }

    /// Check the same signed envelope and size cap used for dispatch before
    /// offering a public fallback decision to the operator.
    pub(crate) async fn preflight_remote_capability(
        &self,
        candidate: &RemoteCapability,
        request: &CapabilityRequest,
    ) -> Result<(), CapabilityPreflightError> {
        let transport = if candidate.tier == PeerTier::PublicPool {
            Some(
                self.acquire_public_background_transport()
                    .await
                    .map_err(|_| CapabilityPreflightError::TransportUnavailable)?,
            )
        } else {
            None
        };
        let identity = match (candidate.tier, transport.as_ref()) {
            (PeerTier::PublicPool, Some(transport)) => &transport.identity,
            (PeerTier::TrustedCircle, None) => &self.identity,
            _ => return Err(CapabilityPreflightError::InvalidInput),
        };
        let result = self
            .remote_invoke_operation(candidate, request.clone())
            .and_then(|operation| signed_capability_job(identity, operation, RELAY_TIMEOUT));
        // The transport can stop while the envelope is being validated and
        // signed. That failure must not be reported as invalid user input.
        if transport
            .as_ref()
            .is_some_and(|transport| !transport.discovery.is_active() || !self.public_consuming())
        {
            return Err(CapabilityPreflightError::TransportUnavailable);
        }
        result
            .map(|_| ())
            .map_err(|_| CapabilityPreflightError::InvalidInput)
    }

    pub async fn invoke_remote_capability(
        &self,
        candidate: &RemoteCapability,
        request: CapabilityRequest,
    ) -> Result<CapabilityOutput, String> {
        let operation = self.remote_invoke_operation(candidate, request)?;
        if let Some(runtime) = &self.evidence {
            let assessment = runtime
                .assess_peers(&[candidate.peer], unix_time_ms())
                .await
                .map_err(|_| "Capability provider assessment failed")?;
            if !assessment.first().is_some_and(|a| a.class.is_routable()) {
                return Err("Capability provider is not eligible".into());
            }
        }
        let max_wire = remote_output_wire_cap(&candidate.descriptor);
        let _in_flight = {
            if let Ok(mut load) = self.in_flight_by_peer.lock() {
                *load.entry(candidate.peer).or_default() += 1;
            }
            InFlightPeerGuard {
                peer_id: candidate.peer,
                counts: self.in_flight_by_peer.clone(),
            }
        };
        let bytes = self
            .capability_round_trip(
                candidate.peer,
                candidate.tier,
                operation,
                RELAY_TIMEOUT,
                max_wire,
                OUTPUT_KIND,
            )
            .await?;
        let output: CapabilityOutput =
            serde_json::from_slice(&bytes).map_err(|_| "Invalid capability result")?;
        output.validate_for(&remote_descriptor(candidate.descriptor.clone()))?;
        if self.capability_peer_tier(&candidate.peer) != Some(candidate.tier) {
            return Err("Capability provider is no longer eligible".into());
        }
        Ok(output)
    }

    async fn capability_round_trip(
        &self,
        peer: PeerId,
        tier: PeerTier,
        operation: CapabilityJobSpec,
        deadline_after: Duration,
        max_bytes: usize,
        kind: &'static str,
    ) -> Result<Vec<u8>, String> {
        if self.capability_peer_tier(&peer) != Some(tier) {
            return Err("Capability provider is no longer eligible".into());
        }
        let is_catalog = matches!(&operation, CapabilityJobSpec::Catalog { .. });
        let ttl = if is_catalog {
            CATALOG_MANIFEST_TTL
        } else {
            deadline_after
        };
        // The identity and wire transport are selected together and held for
        // the entire round-trip. A public call never reaches the primary swarm.
        let transport = if tier == PeerTier::PublicPool {
            // Only a real invocation renews the idle deadline. Desktop
            // catalog refreshes can run even during strictly local chats.
            let transport = if is_catalog {
                self.acquire_public_background_transport().await
            } else {
                self.acquire_public_transport().await
            };
            Some(transport.map_err(|e| e.to_string())?)
        } else {
            None
        };
        // Re-check tier after awaiting transport acquisition (consent may
        // have been revoked or the provider's registration may have expired).
        if self.capability_peer_tier(&peer) != Some(tier) {
            return Err("Capability provider is no longer eligible".into());
        }
        let (discovery, identity) = match (tier, transport.as_ref()) {
            (PeerTier::PublicPool, Some(transport)) => (&transport.discovery, &transport.identity),
            (PeerTier::TrustedCircle, None) => (&self.phase_net, &self.identity),
            _ => return Err("Capability transport is not available for this tier".into()),
        };
        let (job, payload) = signed_capability_job(identity, operation, ttl)?;
        let job_id = job
            .manifest_hash()
            .map_err(|_| "Could not hash capability job")?;
        let deadline = TokioInstant::now() + deadline_after;
        let run = async {
            let mut remote = discovery
                .open_job_relay_stream(
                    peer,
                    JobRelayStreamOpen {
                        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                        job_id,
                        payload,
                        deadline_unix_ms: unix_time_ms().saturating_add(ttl.as_millis() as u64),
                        idle_timeout_ms: deadline_after.as_millis().clamp(250, 30_000) as u64,
                    },
                )
                .await
                .map_err(|_| "Could not open capability relay")?;
            let mut accepted = false;
            let mut final_result = None;
            let mut commitment = CommitmentAccumulator::new();
            let mut data = Vec::new();
            let mut chunk_count = 0;
            while let Some(frame) = remote.next_frame().await {
                let frame = frame.map_err(|_| "Capability relay transport failed")?;
                match frame.kind {
                    JobRelayStreamFrameKind::Accepted if !accepted => {
                        accepted = true;
                    }
                    JobRelayStreamFrameKind::Event { payload, terminal }
                        if accepted && final_result.is_none() =>
                    {
                        match serde_json::from_slice::<JobEvent>(&payload)
                            .map_err(|_| "Invalid capability event")?
                        {
                            JobEvent::Output(chunk)
                                if !terminal
                                    && chunk.seq == chunk_count
                                    && chunk.kind == kind
                                    && !chunk.data.is_empty()
                                    && chunk.data.len() <= CHUNK_BYTES =>
                            {
                                if data.len().saturating_add(chunk.data.len()) > max_bytes {
                                    return Err("Capability result exceeds size cap".into());
                                }
                                commitment.update(&chunk);
                                data.extend_from_slice(&chunk.data);
                                chunk_count += 1;
                            }
                            JobEvent::Progress(_) if !terminal => {}
                            JobEvent::Final {
                                result,
                                error: None,
                            } if terminal
                                && result.completion == Completion::Stop
                                && result.resumption.is_none() =>
                            {
                                final_result = Some(result);
                            }
                            _ => return Err("Invalid capability event lifecycle".into()),
                        }
                    }
                    JobRelayStreamFrameKind::Receipt { payload } if final_result.is_some() => {
                        let (digest, count) = commitment.finalize();
                        verify_peer_receipt_evidence(
                            &payload,
                            job_id,
                            peer,
                            digest,
                            count,
                            final_result.as_ref().unwrap(),
                        )
                        .map_err(|_| "Capability receipt verification failed")?;
                        let _ = remote.acknowledge_receipt().await;
                        return Ok(data);
                    }
                    _ => return Err("Capability provider rejected or failed the request".into()),
                }
            }
            Err("Incomplete capability receipt".into())
        };
        timeout_at(deadline, run)
            .await
            .map_err(|_| "Capability relay deadline reached".to_string())?
    }
}

#[derive(Clone)]
struct CapabilityRelay {
    bridge: Arc<BridgeRegistry>,
    images: Option<Arc<ImageEngine>>,
    queue: Arc<SlotQueue>,
    identity: NodeIdentity,
    policy: Arc<PolicyEngine>,
    config: Arc<crate::node_config::NodeConfigStore>,
    trusted_replay: Arc<RemoteReplayCache>,
    public_replay: Arc<RemoteReplayCache>,
    trusted_gate: Arc<Semaphore>,
    public_gate: Arc<Semaphore>,
    active_peers: Arc<std::sync::Mutex<HashMap<PeerId, usize>>>,
}

impl CapabilityRelay {
    fn tier(&self, job: &SignedManifest<JobSpec>, peer: PeerId) -> Option<PeerTier> {
        if self.policy.remote_compute_paused() || !signer_matches_peer(&job.signer_pubkey, peer) {
            return None;
        }
        if self
            .policy
            .is_explicitly_enrolled_submitter(&job.signer_pubkey)
        {
            self.config
                .snapshot()
                .providing_enabled
                .then_some(PeerTier::TrustedCircle)
        } else if self.config.public_donate_enabled() {
            Some(PeerTier::PublicPool)
        } else {
            None
        }
    }

    fn offers(&self, tier: PeerTier) -> Vec<CapabilityOffer> {
        let mut offers = Vec::new();
        if let Some(images) = &self.images {
            offers.extend(
                images
                    .capability_descriptors()
                    .into_iter()
                    .map(|descriptor| CapabilityOffer {
                        descriptor,
                        provider_name: "LUMEN".into(),
                    }),
            );
        }
        if self.bridge_sharing_enabled(tier) {
            offers.extend(self.bridge.all_candidates().into_iter().map(|candidate| {
                CapabilityOffer {
                    descriptor: candidate.descriptor,
                    provider_name: candidate.provider_name,
                }
            }));
        }
        let mut unique = HashSet::new();
        offers.retain(|offer| {
            scope_allows(&offer.descriptor, tier)
                && unique.insert((
                    offer.descriptor.capability_id.clone(),
                    offer.descriptor.model_id.clone(),
                ))
        });
        for offer in &mut offers {
            offer.descriptor = remote_descriptor(offer.descriptor.clone());
        }
        offers.truncate(MAX_OFFERS_PER_PEER);
        if tier == PeerTier::PublicPool {
            for offer in &mut offers {
                offer.provider_name = "Public capability provider".into();
            }
        }
        offers
    }

    fn bridge_sharing_enabled(&self, tier: PeerTier) -> bool {
        let config = self.config.snapshot();
        match tier {
            PeerTier::TrustedCircle => config.providing_enabled,
            PeerTier::PublicPool => config.public_bridged_donation_enabled(),
            PeerTier::Local => true,
        }
    }

    async fn invoke(
        &self,
        tier: PeerTier,
        peer: PeerId,
        request: CapabilityRequest,
        expected: &CapabilityDescriptor,
    ) -> Result<CapabilityOutput, String> {
        let caller = match tier {
            PeerTier::TrustedCircle => QueueCaller::TrustedCircle(peer),
            PeerTier::PublicPool => QueueCaller::PublicPool(peer),
            PeerTier::Local => return Err("Invalid remote tier".into()),
        };
        let model = request
            .model_id
            .as_deref()
            .ok_or("Exact capability model is required")?;
        if let Some(images) = &self.images {
            if let Some(descriptor) =
                images
                    .capability_descriptors()
                    .into_iter()
                    .find(|descriptor| {
                        descriptor.capability_id == request.capability_id
                            && descriptor.model_id == model
                            && &remote_descriptor(descriptor.clone()) == expected
                            && scope_allows(descriptor, tier)
                    })
            {
                request.validate_remote_for(expected)?;
                let output = images
                    .invoke_capability(&descriptor, request, caller)
                    .await?;
                output.validate_for(expected)?;
                return Ok(output);
            }
        }
        if !self.bridge_sharing_enabled(tier) {
            return Err("Capability is not available to this caller".into());
        }
        if let Some(candidate) = self
            .bridge
            .candidates(&request.capability_id, Some(model))
            .into_iter()
            .find(|candidate| {
                &remote_descriptor(candidate.descriptor.clone()) == expected
                    && scope_allows(&candidate.descriptor, tier)
            })
        {
            request.validate_remote_for(expected)?;
            let output = self
                .bridge
                .invoke(
                    &candidate,
                    request.params,
                    request.input_mime,
                    request.input_base64,
                    &self.queue,
                    caller,
                )
                .await
                .map_err(|_| "Bridged capability execution failed")?;
            output.validate_for(expected)?;
            return Ok(output);
        }
        Err("Capability is not available to this caller".into())
    }

    async fn handle(
        &self,
        peer: PeerId,
        open: JobRelayStreamOpen,
        job: SignedManifest<JobSpec>,
        mut controls: mpsc::Receiver<phase_net::JobRelayStreamControl>,
        frames: mpsc::Sender<JobRelayStreamFrame>,
    ) {
        let deadline = TokioInstant::now()
            + Duration::from_millis(open.deadline_unix_ms.saturating_sub(unix_time_ms()))
                .min(RELAY_TIMEOUT);
        let frame = |sequence, kind| JobRelayStreamFrame {
            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
            job_id: open.job_id,
            sequence,
            kind,
        };
        // This gate is independent of any legacy developer policy flags and
        // checks the signer against the authenticated libp2p transport.
        let admit = async {
            job.verify_for_remote_execution().map_err(|_| ())?;
            if job.manifest_hash().map_err(|_| ())? != open.job_id {
                return Err(());
            }
            let tier = self.tier(&job, peer).ok_or(())?;
            let (gate, replay) = if tier == PeerTier::PublicPool {
                (&self.public_gate, &self.public_replay)
            } else {
                (&self.trusted_gate, &self.trusted_replay)
            };
            let gate = gate.clone().try_acquire_owned().map_err(|_| ())?;
            let peer_guard = {
                let mut active = self.active_peers.lock().map_err(|_| ())?;
                if active.contains_key(&peer) {
                    return Err(());
                }
                active.insert(peer, 1);
                InFlightPeerGuard {
                    peer_id: peer,
                    counts: self.active_peers.clone(),
                }
            };
            replay.admit(&job, open.job_id).await.map_err(|_| ())?;
            Ok((tier, gate, peer_guard))
        };
        let Ok(Ok((tier, _gate, _peer_guard))) = timeout_at(deadline, admit).await else {
            let _ = send_live_handler_frame_before(
                &frames,
                frame(
                    0,
                    JobRelayStreamFrameKind::Rejected {
                        reason: "Capability request not authorized or busy".into(),
                    },
                ),
                deadline,
            )
            .await;
            return;
        };
        let JobSpec::Capability(ref operation) = job.payload else {
            return;
        };
        let (req_id, kind, scope) = match operation {
            CapabilityJobSpec::Catalog {
                request_id,
                requested_scope,
            } => (request_id, CATALOG_KIND, *requested_scope),
            CapabilityJobSpec::Invoke {
                request_id,
                requested_scope,
                ..
            } => (request_id, OUTPUT_KIND, *requested_scope),
        };
        if uuid::Uuid::parse_str(req_id).is_err() || scope != scope_for_tier(tier) {
            let _ = send_live_handler_frame_before(
                &frames,
                frame(
                    0,
                    JobRelayStreamFrameKind::Rejected {
                        reason: "Invalid capability identifier".into(),
                    },
                ),
                deadline,
            )
            .await;
            return;
        }
        if !send_live_handler_frame_before(
            &frames,
            frame(0, JobRelayStreamFrameKind::Accepted),
            deadline,
        )
        .await
        {
            return;
        }
        let mut sequence = 1;
        let still_shared = || {
            self.tier(&job, peer) == Some(tier)
                && match operation {
                    CapabilityJobSpec::Catalog { .. } => true,
                    CapabilityJobSpec::Invoke { descriptor, .. } => self
                        .offers(tier)
                        .iter()
                        .any(|offer| &offer.descriptor == descriptor.as_ref()),
                }
        };
        let execute = async {
            match operation {
                CapabilityJobSpec::Catalog { .. } => serde_json::to_vec(&self.offers(tier))
                    .map_err(|_| "Capability catalog unavailable".to_owned()),
                CapabilityJobSpec::Invoke {
                    request,
                    descriptor,
                    ..
                } => {
                    let output = self.invoke(tier, peer, request.clone(), descriptor).await?;
                    serde_json::to_vec(&output)
                        .map_err(|_| "Capability output unavailable".to_owned())
                }
            }
        };
        tokio::pin!(execute);
        // Dropping the callback future on cancellation triggers the bridge
        // cancellation guard. Check live enrollment/consent while executing.
        let mut checks = tokio::time::interval(Duration::from_millis(250));
        let keepalive = Duration::from_millis((open.idle_timeout_ms / 2).max(1));
        let mut progress = tokio::time::interval_at(TokioInstant::now() + keepalive, keepalive);
        let bytes = loop {
            tokio::select! {
                biased;
                _ = controls.recv() => return,
                _ = frames.closed() => return,
                _ = tokio::time::sleep_until(deadline) => return,
                _ = checks.tick() => {
                    if !still_shared() {
                        let _ = send_live_handler_frame_before(&frames, frame(sequence, JobRelayStreamFrameKind::Failed { reason: "Capability sharing paused".into() }), deadline).await;
                        return;
                    }
                },
                result = &mut execute => match result {
                    Ok(bytes) if kind != CATALOG_KIND || bytes.len() <= MAX_CATALOG_BYTES => break bytes,
                    _ => {
                        let _ = send_live_handler_frame_before(&frames, frame(sequence, JobRelayStreamFrameKind::Failed { reason: "Capability execution failed".into() }), deadline).await;
                        return;
                    }
                },
                _ = progress.tick() => {
                    let event = JobEvent::Progress(ProgressUpdate { kind: "capability_running".into(), fraction: None, message: None });
                    let Ok(payload) = serde_json::to_vec(&event) else { return; };
                    if !send_live_handler_frame_before(&frames, frame(sequence, JobRelayStreamFrameKind::Event { payload, terminal: false }), deadline).await { return; }
                    sequence += 1;
                }
            }
        };
        let mut commitment = CommitmentAccumulator::new();
        for (seq, bytes) in bytes.chunks(CHUNK_BYTES).enumerate() {
            if !still_shared() {
                return;
            }
            let chunk = OutputChunk {
                kind: kind.into(),
                data: bytes.to_vec().into(),
                seq: seq as u64,
            };
            commitment.update(&chunk);
            let Ok(payload) = serde_json::to_vec(&JobEvent::Output(chunk)) else {
                return;
            };
            if !send_live_handler_frame_before(
                &frames,
                frame(
                    sequence,
                    JobRelayStreamFrameKind::Event {
                        payload,
                        terminal: false,
                    },
                ),
                deadline,
            )
            .await
            {
                return;
            }
            sequence += 1;
        }
        let (output_commitment, output_chunk_count) = commitment.finalize();
        let result = JobResult {
            job_spec_hash: open.job_id,
            output_commitment,
            output_chunk_count,
            completion: Completion::Stop,
            resumption: None,
            metrics: JobMetrics::default(),
        };
        let Ok(receipt) =
            ReceiptBuilder::new(result.clone(), open.job_id).sign_with(&self.identity)
        else {
            return;
        };
        let Ok(payload) = serde_json::to_vec(&JobEvent::Final {
            result,
            error: None,
        }) else {
            return;
        };
        if !send_live_handler_frame_before(
            &frames,
            frame(
                sequence,
                JobRelayStreamFrameKind::Event {
                    payload,
                    terminal: true,
                },
            ),
            deadline,
        )
        .await
        {
            return;
        }
        if !still_shared() {
            return;
        }
        let Ok(payload) = serde_json::to_vec(&receipt) else {
            return;
        };
        let _ = send_live_handler_frame_before(
            &frames,
            frame(sequence + 1, JobRelayStreamFrameKind::Receipt { payload }),
            deadline,
        )
        .await;
    }
}

/// Compose capability dispatch with existing inference and, at startup, the
/// PLASM workload router. Non-capability jobs never traverse this ingress.
pub fn make_capability_relay_handler(
    fallback: Option<JobRelayStreamHandler>,
    bridge: Arc<BridgeRegistry>,
    images: Option<Arc<ImageEngine>>,
    queue: Arc<SlotQueue>,
    identity: NodeIdentity,
    policy: Arc<PolicyEngine>,
    config: Arc<crate::node_config::NodeConfigStore>,
) -> JobRelayStreamHandler {
    let relay = CapabilityRelay {
        bridge,
        images,
        queue,
        identity,
        policy,
        config,
        trusted_replay: Arc::new(RemoteReplayCache::default()),
        public_replay: Arc::new(RemoteReplayCache::default()),
        trusted_gate: Arc::new(Semaphore::new(8)),
        public_gate: Arc::new(Semaphore::new(2)),
        active_peers: Arc::new(std::sync::Mutex::new(HashMap::new())),
    };
    Arc::new(move |peer, open, controls, frames| {
        let relay = relay.clone();
        let fallback = fallback.clone();
        Box::pin(async move {
            let decoded = serde_json::from_slice::<SignedManifest<JobSpec>>(&open.payload);
            if let Ok(job) = decoded {
                if matches!(job.payload, JobSpec::Capability(_)) {
                    return relay.handle(peer, open, job, controls, frames).await;
                }
            }
            if let Some(fallback) = fallback {
                return fallback(peer, open, controls, frames).await;
            }
            let _ = frames
                .send(JobRelayStreamFrame {
                    schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                    job_id: open.job_id,
                    sequence: 0,
                    kind: JobRelayStreamFrameKind::Rejected {
                        reason: "Unsupported job kind".into(),
                    },
                })
                .await;
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn large_descriptor() -> CapabilityDescriptor {
        CapabilityDescriptor {
            capability_id: "image.describe".into(),
            model_id: "vision-model".into(),
            display_name: "Vision".into(),
            input_mimes: vec!["image/png".into()],
            output_mime: "text/plain".into(),
            max_input_bytes: phase_protocol::MAX_CAPABILITY_INPUT_BYTES,
            max_output_bytes: phase_protocol::MAX_CAPABILITY_OUTPUT_BYTES,
            estimated_memory_mib: 1,
            public_share_eligible: true,
            share_scope: ShareScope::PublicPool,
        }
    }

    #[test]
    fn remote_input_budget_fits_open_frame_and_checks_exact_signed_manifest() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let identity = NodeIdentity::generate();
        let raw = large_descriptor();
        let descriptor = remote_descriptor(raw.clone());
        assert_eq!(descriptor.max_input_bytes, 180 * 1024);
        let make_request = |len| {
            let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
            png.resize(len, 0);
            CapabilityRequest {
                capability_id: descriptor.capability_id.clone(),
                model_id: Some(descriptor.model_id.clone()),
                params: serde_json::json!({}),
                input_mime: Some("image/png".into()),
                input_base64: Some(STANDARD.encode(png)),
                allow_public_pool: None,
            }
        };
        let operation = |request, descriptor| CapabilityJobSpec::Invoke {
            request_id: uuid::Uuid::new_v4().to_string(),
            request,
            descriptor: Box::new(descriptor),
            requested_scope: ShareScope::PublicPool,
        };
        let fits = make_request(MAX_REMOTE_INPUT_BYTES as usize);
        assert!(fits.validate_remote_for(&descriptor).is_ok());
        let (_, wire) = signed_capability_job(
            &identity,
            operation(fits, descriptor.clone()),
            RELAY_TIMEOUT,
        )
        .unwrap();
        assert!(wire.len() <= JOB_RELAY_STREAM_MAX_OPEN_BYTES);
        let exceeds = make_request(MAX_REMOTE_INPUT_BYTES as usize + 1);
        assert!(exceeds.validate_remote_for(&descriptor).is_err());
        let oversize_manifest = make_request(JOB_RELAY_STREAM_MAX_OPEN_BYTES);
        assert!(oversize_manifest.validate_remote_for(&raw).is_ok());
        assert!(
            signed_capability_job(&identity, operation(oversize_manifest, raw), RELAY_TIMEOUT,)
                .is_err()
        );
    }

    #[test]
    fn remote_text_output_buffer_and_decoded_artifact_are_locally_bounded() {
        let mut raw = large_descriptor();
        for mime in ["text/plain", "text/markdown", "application/json"] {
            raw.output_mime = mime.into();
            let descriptor = remote_descriptor(raw.clone());
            assert_eq!(descriptor.max_output_bytes, MAX_REMOTE_TEXT_BYTES);
            assert_eq!(
                remote_output_wire_cap(&raw),
                (MAX_REMOTE_TEXT_BYTES * 6 + 4096) as usize
            );
        }
        raw.output_mime = "text/plain".into();
        let output = CapabilityOutput::from_payload(
            &raw,
            raw.output_mime.clone(),
            Some("a".repeat(MAX_REMOTE_TEXT_BYTES as usize + 1)),
            None,
            1,
        )
        .unwrap();
        assert!(output.validate_for(&remote_descriptor(raw)).is_err());
    }

    #[test]
    fn catalog_expiry_tolerates_clock_skew_with_short_consumer_timeout() {
        let (job, _) = signed_capability_job(
            &NodeIdentity::generate(),
            CapabilityJobSpec::Catalog {
                request_id: uuid::Uuid::new_v4().to_string(),
                requested_scope: ShareScope::TrustedCircle,
            },
            CATALOG_MANIFEST_TTL,
        )
        .unwrap();
        let actual_ttl = job.expires_at.unwrap() - job.created_at;
        assert!(actual_ttl >= chrono::Duration::seconds(29));
        assert!(actual_ttl <= chrono::Duration::seconds(30));
        assert_eq!(CATALOG_TIMEOUT, Duration::from_secs(5));
    }

    #[test]
    fn capability_rank_prefers_scope_then_shared_candidate_rank_key() {
        let make = |tier| RemoteCapability {
            descriptor: CapabilityDescriptor {
                capability_id: "text.translate".into(),
                model_id: "translation-model".into(),
                display_name: "Translation".into(),
                input_mimes: vec![],
                output_mime: "text/plain".into(),
                max_input_bytes: 1024,
                max_output_bytes: 1024,
                estimated_memory_mib: 1,
                public_share_eligible: true,
                share_scope: ShareScope::PublicPool,
            },
            tier,
            peer: PeerId::random(),
            provider_name: "Provider".into(),
        };
        let observer = PeerId::random();
        let a = make(PeerTier::TrustedCircle);
        let b = make(PeerTier::TrustedCircle);
        let public = make(PeerTier::PublicPool);
        let assess = |candidate: &RemoteCapability| {
            crate::reputation::assess_peer(&observer, &candidate.peer, &[], 0, Default::default())
        };
        let aa = assess(&a);
        let ba = assess(&b);
        let pa = assess(&public);
        let direct = phase_net::PeerTransportMetrics {
            path: phase_net::ReachabilityPath::Direct,
            rtt_ms: Some(15),
        };
        let relay = phase_net::PeerTransportMetrics {
            path: phase_net::ReachabilityPath::Relayed,
            rtt_ms: Some(100),
        };
        assert!(
            capability_rank_key(&a, &aa, 100, Some(&relay))
                < capability_rank_key(&public, &pa, 0, Some(&direct))
        );
        assert!(
            capability_rank_key(&a, &aa, 0, Some(&relay))
                < capability_rank_key(&b, &ba, 1, Some(&direct))
        );
        assert!(
            capability_rank_key(&b, &ba, 0, Some(&direct))
                < capability_rank_key(&a, &aa, 0, Some(&relay))
        );
    }
}
