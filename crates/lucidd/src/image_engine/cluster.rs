//! Leased diffusion RPC devices. Transport is the same bounded Phase tunnel,
//! but a signed, single-use, peer-bound lease selects a distinct runtime ABI.
use super::*;
use crate::{
    cluster::offer::{peer_id_of_key, HelperCapacity},
    shard_worker::{is_enrolled_shard_rpc_peer, shard_rpc_refusal, RpcWorkloadGate},
    worker_llama::{
        rpc_peers::{RpcPeerOffload, RpcPeerProxySet, RpcPeerTunnelConfig},
        RpcClusterGate,
    },
};
use ed25519_dalek::{Signature, VerifyingKey};
use phase_net::{
    CapacityOfferHandler, CapacityOfferReply, Discovery, PeerId, ShardRpcAdmission,
    ShardRpcHandler, ShardRpcLocalEndpoint, ShardRpcOpen,
};
use ring::rand::{SecureRandom, SystemRandom};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex as StdMutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpStream, process::Command, sync::watch};

const RPC_ABI: &str =
    "lumen/sd-f036d77-ggml-5db9ef67837ac4595b7d1470ef8070bf6c69b0f3/rpc10.0.3/name160";
const OFFER_DOMAIN: &[u8] = b"phase/lucid/image-capacity/v1\0";
const OFFER_TTL_MS: u64 = 60_000;
const MAX_PENDING: usize = 64;
const MAX_HELPERS: usize = 8;
const MAX_LEASE_MS: u64 = 900_000;
const GIB: u64 = 1 << 30;

pub type CapacitySource = Arc<dyn Fn() -> Option<HelperCapacity> + Send + Sync>;

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct HelperConfig {
    pub binary: PinnedFile,
    pub device: String,
}

pub struct ClusterContext {
    pub discovery: Arc<Discovery>,
    pub capacity: CapacitySource,
    pub workload_gate: RpcWorkloadGate,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OfferRequest {
    schema_version: u16,
    workload: String,
    nonce: String,
    model_cid: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    schema_version: u16,
    helper: String,
    coordinator: String,
    nonce: String,
    model_cid: String,
    issued_ms: u64,
    expires_ms: u64,
    abi: String,
    backend: String,
    usable_bytes: u64,
    helper_sha256: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedOffer {
    offer: Offer,
    key: String,
    signature: String,
}
#[derive(Clone)]
struct Pending {
    config: HelperConfig,
    expires_ms: u64,
    model_cid: String,
    usable_bytes: u64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}
fn random_token() -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("Random source unavailable"))?;
    Ok(bytes)
}
fn decode_token(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    hex::decode(value).ok()?.try_into().ok()
}
fn signing_bytes(offer: &Offer) -> Result<Vec<u8>> {
    let mut bytes = OFFER_DOMAIN.to_vec();
    serde_json::to_writer(&mut bytes, offer)?;
    Ok(bytes)
}
fn verify_offer(
    bytes: &[u8],
    peer: PeerId,
    coordinator: PeerId,
    request: &OfferRequest,
    now: u64,
) -> Result<Offer> {
    ensure!(bytes.len() <= 4096, "Offer exceeds limit");
    let signed: SignedOffer = serde_json::from_slice(bytes)?;
    let offer = signed.offer;
    let key_bytes: [u8; 32] = hex::decode(&signed.key)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("Invalid offer key"))?;
    let key = VerifyingKey::from_bytes(&key_bytes)?;
    ensure!(peer_id_of_key(&key) == Some(peer), "Offer signer mismatch");
    key.verify_strict(
        &signing_bytes(&offer)?,
        &Signature::from_slice(&hex::decode(signed.signature)?)?,
    )?;
    ensure!(
        offer.schema_version == 1
            && offer.helper == peer.to_string()
            && offer.coordinator == coordinator.to_string()
            && offer.nonce == request.nonce
            && offer.model_cid == request.model_cid
            && offer.abi == RPC_ABI
            && offer.issued_ms <= now.saturating_add(5000)
            && offer.expires_ms > now
            && offer.expires_ms.saturating_sub(offer.issued_ms) <= OFFER_TTL_MS
            && offer.expires_ms > offer.issued_ms
            && (GIB..=1024 * GIB).contains(&offer.usable_bytes)
            && decode_token(&offer.helper_sha256).is_some()
            && matches!(offer.backend.as_str(), "metal" | "cuda" | "vulkan" | "rocm"),
        "Invalid image capacity offer"
    );
    Ok(offer)
}

const MAX_LEASE_CONNECTIONS: usize = 4;
const LEASE_IDLE_GRACE: Duration = Duration::from_secs(15);
/// Hold the caller's GPU/workload permits until the child is confirmed
/// reaped. A failed kill/wait is not evidence that the GPU is free.
async fn confirm_helper_reap<T>(resource: &mut T, mut reap: impl AsyncFnMut(&mut T) -> Result<()>) {
    let mut retrying = false;
    loop {
        if matches!(
            tokio::time::timeout(Duration::from_secs(5), reap(resource)).await,
            Ok(Ok(()))
        ) {
            if retrying {
                tracing::info!("Image helper reaped; releasing GPU lease");
            }
            return;
        }
        if !retrying {
            tracing::error!("Image helper reap not confirmed; retaining GPU lease and retrying");
            retrying = true;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

struct ActiveLease {
    port: u16,
    sessions: StdMutex<(usize, std::time::Instant)>,
    done: watch::Receiver<bool>,
    stop: watch::Sender<bool>,
}
struct LeaseConnection(Arc<ActiveLease>);
impl Drop for LeaseConnection {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.sessions.lock() {
            state.0 = state.0.saturating_sub(1);
            state.1 = std::time::Instant::now();
        }
    }
}
impl ActiveLease {
    fn idle_expired(&self) -> bool {
        self.sessions
            .lock()
            .map(|state| state.0 == 0 && state.1.elapsed() > LEASE_IDLE_GRACE)
            .unwrap_or(true)
    }

    fn reserve(self: &Arc<Self>) -> Result<LeaseConnection> {
        let mut state = self
            .sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("Lease connection lock unavailable"))?;
        ensure!(
            !*self.done.borrow() && !*self.stop.borrow() && state.0 < MAX_LEASE_CONNECTIONS,
            "Lease unavailable"
        );
        state.0 += 1;
        state.1 = std::time::Instant::now();
        Ok(LeaseConnection(self.clone()))
    }
    fn endpoint(
        self: &Arc<Self>,
        stream: TcpStream,
        connection: LeaseConnection,
    ) -> ShardRpcLocalEndpoint {
        let mut done = self.done.clone();
        ShardRpcLocalEndpoint::new(stream).with_revocation(async move {
            let _connection = connection;
            let _ = done.wait_for(|done| *done).await;
        })
    }
}
type ActiveLeaseEntry = (PeerId, [u8; 32], Arc<ActiveLease>);
pub(super) struct ImageCluster {
    context: ClusterContext,
    pending: StdMutex<HashMap<(PeerId, [u8; 32]), Pending>>,
    active: StdMutex<Option<ActiveLeaseEntry>>,
    admission: tokio::sync::Mutex<()>,
}
impl ImageCluster {
    pub(super) fn new(context: ClusterContext) -> Self {
        Self {
            context,
            pending: StdMutex::new(HashMap::new()),
            active: StdMutex::new(None),
            admission: tokio::sync::Mutex::new(()),
        }
    }
    pub(super) fn gate(&self) -> &RpcWorkloadGate {
        &self.context.workload_gate
    }
    pub(super) fn capacity(&self) -> Option<HelperCapacity> {
        (self.context.capacity)()
    }

    pub(super) fn install(
        &self,
        owner: Arc<ImageEngine>,
        text: Option<CapacityOfferHandler>,
    ) -> Result<()> {
        let offer_engine = Arc::downgrade(&owner);
        let filter_engine = Arc::downgrade(&owner);
        let capacity = CapacityOfferHandler::new(move |peer, request| {
            let engine = offer_engine.upgrade();
            let text = text.clone();
            async move {
                let Some(engine) = engine else {
                    return CapacityOfferReply::Refused("Service unavailable".into());
                };
                if let Ok(request) = serde_json::from_slice::<OfferRequest>(&request) {
                    return match engine.cluster.offer(&engine, peer, request) {
                        Ok(bytes) => CapacityOfferReply::Offer(bytes),
                        Err(_) => CapacityOfferReply::Refused("Image capacity unavailable".into()),
                    };
                }
                match text {
                    Some(text) => text.respond(peer, request).await,
                    None => CapacityOfferReply::Refused("Text capacity unavailable".into()),
                }
            }
        })
        .with_peer_filter(move |peer| {
            filter_engine
                .upgrade()
                .is_some_and(|engine| is_enrolled_shard_rpc_peer(&engine.policy, peer))
        });
        self.context
            .discovery
            .set_capacity_offer_handler(Some(capacity))?;
        let admit_engine = Arc::downgrade(&owner);
        let filter_engine = Arc::downgrade(&owner);
        self.context.discovery.set_shard_rpc_leased_handler(Some(
            ShardRpcHandler::new(move |peer, open| {
                let engine = admit_engine.upgrade();
                async move {
                    let Some(engine) = engine else {
                        return ShardRpcAdmission::reject("Service unavailable");
                    };
                    match engine.cluster.admit(engine.clone(), peer, open).await {
                        Ok(endpoint) => ShardRpcAdmission::Accept(endpoint),
                        Err(_) => ShardRpcAdmission::reject("Image lease unavailable or expired"),
                    }
                }
            })
            .with_peer_filter(move |peer| {
                filter_engine
                    .upgrade()
                    .is_some_and(|engine| is_enrolled_shard_rpc_peer(&engine.policy, peer))
            }),
        ))?;
        Ok(())
    }

    fn offer(&self, engine: &ImageEngine, peer: PeerId, request: OfferRequest) -> Result<Vec<u8>> {
        if request.schema_version == 1 && request.workload == "image_release" {
            let token = decode_token(&request.nonce).context("Invalid lease token")?;
            ensure!(
                is_enrolled_shard_rpc_peer(&engine.policy, &peer),
                "Not authorized"
            );
            if let Ok(mut pending) = self.pending.lock() {
                pending.remove(&(peer, token));
            }
            if let Ok(active) = self.active.lock() {
                if let Some((owner, id, lease)) = active.as_ref() {
                    if *owner == peer && *id == token {
                        lease.stop.send_replace(true);
                    }
                }
            }
            return Ok(b"released".to_vec());
        }

        ensure!(
            request.schema_version == 1
                && request.workload == "image"
                && decode_token(&request.model_cid).is_some(),
            "Bad offer request"
        );
        let token = decode_token(&request.nonce).context("Invalid nonce")?;
        ensure!(
            shard_rpc_refusal(&engine.policy, &engine.node_config, &peer).is_none(),
            "Not authorized"
        );
        let config = read_config(&engine.state)?;
        ensure!(config.share_images, "Image sharing disabled");
        let helper = config.helper.context("No helper runtime")?;
        ensure!(
            matches!(
                engine.policy.should_serve("image", 0),
                PolicyDecision::Allow
            ),
            "Helper paused"
        );
        let capacity = self.capacity().context("No hardware measurement")?;
        ensure!(capacity.single_gpu(), "Single GPU required");
        let expected_device = match capacity.backend.as_str() {
            "metal" => "MTL0",
            "cuda" => "CUDA0",
            "vulkan" => "Vulkan0",
            "rocm" => "ROCm0",
            _ => bail!("Unsupported GPU"),
        };
        ensure!(
            helper.device.eq_ignore_ascii_case(expected_device),
            "Helper device does not match the probed GPU"
        );
        let usable = capacity
            .effective_budget(engine.node_config.snapshot().cluster_helper_budget_bytes)
            .min(u64::from(config.max_vram_gib) * GIB);
        ensure!(usable >= GIB, "No GPU capacity");
        let now = now_ms();
        let offer = Offer {
            schema_version: 1,
            helper: self.context.discovery.local_peer_id().to_string(),
            coordinator: peer.to_string(),
            nonce: request.nonce,
            model_cid: request.model_cid.clone(),
            issued_ms: now,
            expires_ms: now.saturating_add(OFFER_TTL_MS),
            abi: RPC_ABI.into(),
            backend: capacity.backend,
            usable_bytes: usable,
            helper_sha256: helper.binary.sha256.clone(),
        };
        let signed = SignedOffer {
            key: hex::encode(engine.identity.verifying_key().to_bytes()),
            signature: hex::encode(engine.identity.sign(&signing_bytes(&offer)?).to_bytes()),
            offer: offer.clone(),
        };
        let bytes = serde_json::to_vec(&signed)?;
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| anyhow::anyhow!("Lease lock unavailable"))?;
        pending.retain(|_, entry| entry.expires_ms > now);
        ensure!(
            pending.len() < MAX_PENDING && !pending.contains_key(&(peer, token)),
            "Lease limit"
        );
        pending.insert(
            (peer, token),
            Pending {
                config: helper,
                expires_ms: offer.expires_ms,
                model_cid: request.model_cid,
                usable_bytes: usable,
            },
        );
        Ok(bytes)
    }

    async fn admit(
        &self,
        engine: Arc<ImageEngine>,
        peer: PeerId,
        open: ShardRpcOpen,
    ) -> Result<ShardRpcLocalEndpoint> {
        ensure!(
            open.max_session_ms <= MAX_LEASE_MS && open.idle_timeout_ms <= 120_000,
            "Lease bounds exceeded"
        );
        ensure!(
            shard_rpc_refusal(&engine.policy, &engine.node_config, &peer).is_none(),
            "Not authorized"
        );
        let _admission = self.admission.lock().await;
        let existing = self
            .active
            .lock()
            .map_err(|_| anyhow::anyhow!("Active lease lock unavailable"))?
            .as_ref()
            .cloned();
        if let Some((owner, token, lease)) = existing {
            ensure!(
                owner == peer && token == open.session_id,
                "GPU lease belongs to a different job"
            );
            let connection = lease.reserve()?;
            let stream = tokio::time::timeout(
                Duration::from_secs(2),
                TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, lease.port)),
            )
            .await??;
            let _ = stream.set_nodelay(true);
            return Ok(lease.endpoint(stream, connection));
        }
        let pending = self
            .pending
            .lock()
            .map_err(|_| anyhow::anyhow!("Lease lock unavailable"))?
            .remove(&(peer, open.session_id))
            .context("Unknown lease")?;
        ensure!(
            pending.expires_ms > now_ms() && decode_token(&pending.model_cid).is_some(),
            "Lease expired"
        );
        let config = read_config(&engine.state)?;
        ensure!(
            config.share_images
                && config
                    .helper
                    .as_ref()
                    .is_some_and(|h| h.binary.sha256 == pending.config.binary.sha256
                        && h.device == pending.config.device)
                && pending.usable_bytes <= u64::from(config.max_vram_gib) * GIB,
            "Offer revoked"
        );
        ensure!(
            matches!(
                engine.policy.should_serve("image", 0),
                PolicyDecision::Allow
            ),
            "Policy refused"
        );
        let cap = self.capacity().context("Capacity unavailable")?;
        ensure!(
            cap.single_gpu()
                && pending.usable_bytes
                    <= cap.effective_budget(
                        engine.node_config.snapshot().cluster_helper_budget_bytes
                    ),
            "Capacity changed"
        );
        let workload = self.gate().try_image().context("GPU in use by text RPC")?;
        let permit = engine
            .queue
            .acquire_preempting_public(QueueCaller::Peer(peer), true, Duration::from_secs(3))
            .await
            .context("GPU busy")?;
        if let Some(activate) = &engine.text_activator {
            activate(ModelActivationOp::UnloadForImage).await?;
        }
        let pin = pending.config.binary.clone();
        tokio::task::spawn_blocking(move || {
            ensure!(
                pin.path.is_absolute() && fs::symlink_metadata(&pin.path)?.is_file(),
                "Invalid helper binary"
            );
            worker::verify_file(&pin.path, &pin.sha256)
        })
        .await??;
        ensure_private_dir(&engine.state)?;
        let scratch = engine.scratch_dir();
        ensure_private_dir(&scratch)?;
        let helper_dir = worker::private_tempdir_in(&scratch, "lumen-helper-")?;
        // Helper binary implements stdin-EOF lifetime supervision; ensure
        // the exact ABI before launching its single selected loopback device.
        let mut probe = Command::new(&pending.config.binary.path);
        probe
            .arg("--lumen-helper-version")
            .current_dir(helper_dir.path())
            .env_clear()
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let port = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?
            .local_addr()?
            .port();
        let mut command = Command::new(&pending.config.binary.path);
        command
            .args([
                port.to_string(),
                pending.config.device.clone(),
                pending.usable_bytes.to_string(),
            ])
            .current_dir(helper_dir.path())
            .env_clear()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.env("PATH", "/usr/bin:/bin");
        #[cfg(windows)]
        {
            command.creation_flags(0x0800_0000);
            for key in [
                "SystemRoot",
                "WINDIR",
                "TEMP",
                "TMP",
                "USERPROFILE",
                "LOCALAPPDATA",
            ] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
        }
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let activity_engine = engine.clone();
        tokio::spawn(async move {
            let (_permit, _workload, _helper_dir) = (permit, workload, helper_dir);
            let _activity = activity_engine.activity_guard("helper", "distributed");

            let mut ready_tx = ready_tx;
            // Keep the resource lease through the bounded ABI subprocess too;
            // a dropped peer admission must not detach its process.
            if ready_tx.is_closed()
                || worker::verify_runtime_abi(
                    probe,
                    b"LUCID_LUMEN_HELPER_V1\n",
                    Duration::from_secs(2),
                )
                .await
                .is_err()
                || ready_tx.is_closed()
            {
                return;
            }
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(_) => return,
            };
            let lifeline = child.stdin.take();
            let stream = tokio::select! {
                biased;
                _ = ready_tx.closed() => None,
                result = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if child.try_wait()?.is_some() {
                            bail!("Helper exited");
                        }
                        if let Ok(stream) = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await {
                            return Ok::<_, anyhow::Error>(stream);
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }) => result.ok().and_then(Result::ok),
            };
            let (stop_tx, mut stop_rx) = watch::channel(false);
            let (done_tx, done_rx) = watch::channel(false);
            let lease = Arc::new(ActiveLease {
                port,
                sessions: StdMutex::new((0, std::time::Instant::now())),
                done: done_rx,
                stop: stop_tx,
            });
            let serving = if let (Some(stream), Some(_)) = (stream, &lifeline) {
                let _ = stream.set_nodelay(true);
                if let Ok(connection) = lease.reserve() {
                    if let Ok(mut active) = activity_engine.cluster.active.lock() {
                        *active = Some((peer, open.session_id, lease.clone()));
                        drop(active);
                        ready_tx.send(lease.endpoint(stream, connection)).is_ok()
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };
            if serving {
                activity_engine.update_activity("serving", None, None);
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                let expiry = tokio::time::sleep(Duration::from_millis(open.max_session_ms));
                tokio::pin!(expiry);
                loop {
                    tokio::select! {
                        biased;
                        _=stop_rx.wait_for(|stop|*stop)=>break,
                        _=child.wait()=>break,
                        _=&mut expiry=>break,
                        _=interval.tick()=>{
                            if lease.idle_expired() ||
                               shard_rpc_refusal(&activity_engine.policy,&activity_engine.node_config,&peer).is_some() ||
                               !matches!(activity_engine.policy.should_serve("image",0),PolicyDecision::Allow) ||
                               !activity_engine.cluster.capacity().is_some_and(|cap|cap.single_gpu() && cap.effective_budget(activity_engine.node_config.snapshot().cluster_helper_budget_bytes)>=pending.usable_bytes) ||
                               !read_config(&activity_engine.state).is_ok_and(|c|c.share_images && c.helper.as_ref().is_some_and(|h|h.binary.sha256==pending.config.binary.sha256 && h.device==pending.config.device) && u64::from(c.max_vram_gib)*GIB>=pending.usable_bytes) {break;}
                        }
                    }
                }
            }
            done_tx.send_replace(true);
            drop(lifeline);
            if !matches!(
                tokio::time::timeout(Duration::from_secs(3), child.wait()).await,
                Ok(Ok(_))
            ) {
                activity_engine.update_activity("reaping", None, None);
                confirm_helper_reap(&mut child, worker::kill_and_reap).await;
            }
            if let Ok(mut active) = activity_engine.cluster.active.lock() {
                if active
                    .as_ref()
                    .is_some_and(|(_, _, active_lease)| Arc::ptr_eq(active_lease, &lease))
                {
                    *active = None;
                }
            }
        });
        ready_rx.await.context("Helper failed to start")
    }

    pub(super) async fn plan(
        &self,
        engine: &ImageEngine,
        config_budget: u32,
        model: &Model,
        width: u32,
        height: u32,
    ) -> Result<DistributedPlan> {
        ensure!(
            model.profile == Profile::QwenTurbo,
            "Distributed placement is currently qualified only for the Qwen transformer profile"
        );
        ensure!(
            engine.node_config.snapshot().cluster_enabled,
            "Trusted Circle cluster mode disabled"
        );
        let capacity = self.capacity().context("Local GPU probe is not ready")?;
        ensure!(capacity.single_gpu(), "One local GPU required");
        let local_budget = (capacity
            .max_budget_bytes
            .max(capacity.safe_working_set_bytes))
        .min(u64::from(config_budget) * GIB)
            / GIB
            * GIB;
        let local_device = match capacity.backend.as_str() {
            "metal" => "MTL0",
            "cuda" => "CUDA0",
            "vulkan" => "Vulkan0",
            "rocm" => "ROCm0",
            _ => bail!("Unsupported local GPU"),
        };
        let mut peers = Vec::new();
        for raw in &engine.node_config.snapshot().cluster_rpc_peers {
            if let Ok(peer) = raw.parse::<PeerId>() {
                if peer != *self.context.discovery.local_peer_id()
                    && !peers.contains(&peer)
                    && peers.len() < MAX_HELPERS
                    && is_enrolled_shard_rpc_peer(&engine.policy, &peer)
                {
                    peers.push(peer);
                }
            }
        }
        ensure!(!peers.is_empty(), "No authorized image helpers configured");
        // Match Phase's outbound capacity limit. Text quorum polling may
        // share the same per-peer rate bucket; make one bounded retry.
        let claims = futures_util::stream::iter(peers.iter().copied().map(|peer| async move {
            for attempt in 0..2 {
                let req = OfferRequest {
                    schema_version: 1,
                    workload: "image".into(),
                    nonce: hex::encode(random_token().ok()?),
                    model_cid: model.weights.sha256.clone(),
                };
                let payload = serde_json::to_vec(&req).ok()?;
                match self
                    .context
                    .discovery
                    .request_capacity_offer(peer, payload)
                    .await
                {
                    Ok(CapacityOfferReply::Offer(bytes)) => {
                        return verify_offer(
                            &bytes,
                            peer,
                            *self.context.discovery.local_peer_id(),
                            &req,
                            now_ms(),
                        )
                        .ok()
                        .map(|offer| (peer, offer))
                    }
                    Ok(CapacityOfferReply::Refused(reason))
                        if attempt == 0
                            && reason
                                == phase_net::discovery::CAPACITY_OFFER_RATE_LIMITED_REASON =>
                    {
                        tokio::time::sleep(
                            phase_net::discovery::CAPACITY_OFFER_MIN_INTERVAL
                                + Duration::from_millis(200),
                        )
                        .await;
                    }
                    _ => return None,
                }
            }
            None
        }))
        .buffer_unordered(phase_net::discovery::MAX_OUTBOUND_CAPACITY_OFFERS)
        .collect::<Vec<_>>()
        .await;
        let mut offers: Vec<_> = claims.into_iter().flatten().collect();
        offers.sort_by(|(a, oa), (b, ob)| {
            ob.usable_bytes
                .cmp(&oa.usable_bytes)
                .then_with(|| a.to_bytes().cmp(&b.to_bytes()))
        });
        ensure!(!offers.is_empty(), "Waiting for compatible image helpers");
        let weights = model.weights.path.clone();
        let layer_bytes = tokio::task::spawn_blocking(move || read_qwen_blocks(&weights)).await??;
        let other_bytes = [model.text_encoder.as_ref(), model.vae.as_ref()]
            .into_iter()
            .flatten()
            .try_fold(layer_bytes.fixed, |sum, file| -> Result<u64> {
                sum.checked_add(fs::metadata(&file.path)?.len())
                    .context("Component size overflow")
            })?;
        let scratch = 2 * GIB + u64::from(width) * u64::from(height) * 4096;
        let budgets = std::iter::once(local_budget)
            .chain(offers.iter().map(|(_, off)| off.usable_bytes / GIB * GIB))
            .collect::<Vec<_>>();
        let counts = pack_blocks(&layer_bytes.layers, other_bytes, scratch, &budgets)?;
        let selected: Vec<_> = offers
            .into_iter()
            .zip(counts.iter().skip(1))
            .filter_map(|(offer, &count)| (count > 0).then_some(offer))
            .collect();
        let peers = selected.iter().map(|(peer, _)| *peer).collect::<Vec<_>>();
        let leases = selected
            .iter()
            .map(|(peer, offer)| {
                Ok((
                    *peer,
                    decode_token(&offer.nonce).context("Invalid lease token")?,
                ))
            })
            .collect::<Result<HashMap<_, _>>>()?;
        let proxy_config = RpcPeerTunnelConfig {
            idle_timeout: Duration::from_secs(120),
            max_session: Duration::from_millis(MAX_LEASE_MS),
            max_connections_per_peer: MAX_LEASE_CONNECTIONS,
            ..Default::default()
        };
        let offload =
            RpcPeerOffload::new(self.context.discovery.clone(), peers.clone(), proxy_config)?;
        let node = engine.node_config.clone();
        let policy = engine.policy.clone();
        let gate = RpcClusterGate::new(move || {
            node.snapshot().cluster_enabled
                && !policy.config().manual_pause
                && peers.iter().all(|p| {
                    is_enrolled_shard_rpc_peer(&policy, p)
                        && node.snapshot().cluster_rpc_peers.contains(&p.to_string())
                })
        });
        let release_tokens = leases.clone();
        let proxy = offload.bind_leased(gate, leases).await?;
        let endpoints = proxy
            .rpc_endpoints()
            .into_iter()
            .map(|s| s.parse())
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let devices = std::iter::once(local_device.to_string())
            .chain((0..selected.len()).map(|i| format!("RPC{i}")))
            .collect::<Vec<_>>();
        let budgets = std::iter::once(local_budget)
            .chain(selected.iter().map(|(_, off)| off.usable_bytes))
            .collect::<Vec<_>>();
        let max_vram = devices
            .iter()
            .zip(&budgets)
            .map(|(dev, bytes)| format!("{dev}={}", bytes / GIB))
            .collect::<Vec<_>>()
            .join(",");
        let counts: Vec<u32> = counts.into_iter().filter(|n| *n > 0).collect();
        let fingerprint = BlobId::from_content(&serde_json::to_vec(&(
            RPC_ABI,
            &model.weights.sha256,
            model.text_encoder.as_ref().map(|file| &file.sha256),
            model.vae.as_ref().map(|file| &file.sha256),
            width,
            height,
            &counts,
            &budgets,
            selected
                .iter()
                .map(|(peer, _)| peer.to_string())
                .collect::<Vec<_>>(),
        ))?)
        .to_string();
        Ok(DistributedPlan {
            proxy,
            endpoints,
            backend: format!(
                "diffusion={},te={local_device},vae={local_device}",
                devices.join("&")
            ),
            max_vram,
            devices: devices.join(","),
            counts,
            fingerprint,
            discovery: self.context.discovery.clone(),
            release_tokens,
            model_cid: model.weights.sha256.clone(),
        })
    }
}

pub(super) struct DistributedPlan {
    pub proxy: RpcPeerProxySet,
    pub endpoints: Vec<std::net::SocketAddr>,
    pub backend: String,
    pub max_vram: String,
    pub counts: Vec<u32>,
    pub devices: String,
    pub fingerprint: String,
    discovery: Arc<Discovery>,
    release_tokens: HashMap<PeerId, [u8; 32]>,
    model_cid: String,
}
impl Drop for DistributedPlan {
    fn drop(&mut self) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            for (peer, token) in &self.release_tokens {
                let (peer, token) = (*peer, *token);
                let discovery = self.discovery.clone();
                let cid = self.model_cid.clone();
                runtime.spawn(async move {
                    let request = OfferRequest {
                        schema_version: 1,
                        workload: "image_release".into(),
                        nonce: hex::encode(token),
                        model_cid: cid,
                    };
                    if let Ok(bytes) = serde_json::to_vec(&request) {
                        let _ = discovery.request_capacity_offer(peer, bytes).await;
                    }
                });
            }
        }
    }
}

struct LayerBytes {
    layers: Vec<u64>,
    fixed: u64,
}
fn read_qwen_blocks(path: &Path) -> Result<LayerBytes> {
    use std::io::Read;
    let mut file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut header = [0; 8];
    file.read_exact(&mut header)?;
    let len = u64::from_le_bytes(header);
    ensure!(
        (2..=8 * 1024 * 1024).contains(&len) && len <= size.saturating_sub(8),
        "Invalid tensor header"
    );
    let mut bytes = vec![0; len as usize];
    file.read_exact(&mut bytes)?;
    let header: serde_json::Map<String, Value> = serde_json::from_slice(&bytes)?;
    ensure!(header.len() <= 8192, "Too many tensors");
    let mut blocks = BTreeMap::<u32, u64>::new();
    let mut fixed = 0u64;
    let mut ranges = Vec::new();
    for (key, val) in header {
        if key == "__metadata__" {
            continue;
        }
        let offsets = val["data_offsets"].as_array().context("Missing offsets")?;
        ensure!(offsets.len() == 2, "Invalid offsets");
        let a = offsets[0].as_u64().context("Invalid start")?;
        let b = offsets[1].as_u64().context("Invalid end")?;
        ensure!(a <= b && b <= size - 8 - len, "Tensor outside file");
        if a == b {
            continue;
        }
        ranges.push((a, b));
        let bytes = b - a;
        if let Some(rest) = key.strip_prefix("transformer_blocks.") {
            let (index, _) = rest.split_once('.').context("Invalid block name")?;
            let index = index.parse::<u32>()?;
            ensure!(index < 128, "Too many transformer blocks");
            let entry = blocks.entry(index).or_default();
            *entry = entry.checked_add(bytes).context("Block byte overflow")?;
        } else {
            fixed = fixed.checked_add(bytes).context("Fixed byte overflow")?;
        }
    }
    ranges.sort_unstable();
    ensure!(
        ranges.first().is_some_and(|r| r.0 == 0)
            && ranges.last().is_some_and(|r| r.1 == size - 8 - len)
            && ranges.windows(2).all(|p| p[0].1 == p[1].0),
        "Tensor table has gaps or overlaps"
    );
    ensure!(
        blocks.len() > 1 && blocks.keys().copied().eq(0..blocks.len() as u32),
        "Incomplete block table"
    );
    Ok(LayerBytes {
        layers: blocks.into_values().collect(),
        fixed,
    })
}

/// Ordered contiguous slices, mandatory positive local and remote work.
/// Reserve fixed weights and per-device activation headroom before packing.
fn pack_blocks(layers: &[u64], fixed: u64, scratch: u64, budgets: &[u64]) -> Result<Vec<u32>> {
    ensure!(
        layers.len() > 1 && budgets.len() > 1,
        "Need local and helper capacity"
    );
    let mut cursor = 0;
    let mut counts = Vec::new();
    for (i, budget) in budgets.iter().enumerate() {
        let mut remaining =
            budget
                .saturating_sub(scratch)
                .saturating_sub(if i == 0 { fixed } else { 0 });
        let cap = if i == 0 {
            layers.len() - 1
        } else {
            layers.len()
        };
        let start = cursor;
        while cursor < cap {
            // Weight expansion / allocator safety margin.
            let need = layers[cursor]
                .checked_mul(5)
                .context("Layer overflow")?
                .div_ceil(4);
            if need > remaining {
                break;
            }
            remaining -= need;
            cursor += 1;
        }
        counts.push((cursor - start) as u32);
    }
    ensure!(
        cursor == layers.len() && counts[0] > 0 && counts.iter().skip(1).any(|n| *n > 0),
        "Waiting for sufficient image slices"
    );
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn helper_reap_failure_retains_exclusive_slot_until_confirmed() {
        let queue = SlotQueue::new(Default::default(), || usize::MAX);
        let permit = queue.try_acquire_exclusive(QueueCaller::Local).unwrap();
        let (failed_tx, failed_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _permit = permit;
            let mut failure = Some(failed_tx);
            confirm_helper_reap(
                &mut failure,
                async |failure: &mut Option<tokio::sync::oneshot::Sender<()>>| {
                    if let Some(tx) = failure.take() {
                        let _ = tx.send(());
                        bail!("test-only reap failure");
                    }
                    Ok(())
                },
            )
            .await;
        });
        failed_rx.await.unwrap();
        assert!(queue.try_acquire_exclusive(QueueCaller::Local).is_none());
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        assert!(queue.try_acquire_exclusive(QueueCaller::Local).is_some());
    }

    #[test]
    fn helper_peer_disconnect_releases_connection_budget_and_bounded_idle_lease() {
        let (done_tx, done_rx) = watch::channel(false);
        let (stop_tx, _stop_rx) = watch::channel(false);
        let lease = Arc::new(ActiveLease {
            port: 1,
            sessions: StdMutex::new((0, std::time::Instant::now())),
            done: done_rx,
            stop: stop_tx,
        });
        let connections = (0..MAX_LEASE_CONNECTIONS)
            .map(|_| lease.reserve().unwrap())
            .collect::<Vec<_>>();
        assert!(lease.reserve().is_err());
        assert!(!lease.idle_expired());
        drop(connections);
        assert_eq!(lease.sessions.lock().unwrap().0, 0);
        lease.sessions.lock().unwrap().1 =
            std::time::Instant::now() - LEASE_IDLE_GRACE - Duration::from_secs(1);
        assert!(lease.idle_expired());
        done_tx.send_replace(true);
        assert!(lease.reserve().is_err());
    }

    #[test]
    fn offer_is_bound_to_signer_nonce_model_and_expiry() {
        let signer = NodeIdentity::generate();
        let coordinator = PeerId::random();
        let peer = crate::cluster::offer::peer_id_of(&signer);
        let req = OfferRequest {
            schema_version: 1,
            workload: "image".into(),
            nonce: "a".repeat(64),
            model_cid: "b".repeat(64),
        };
        let offer = Offer {
            schema_version: 1,
            helper: peer.to_string(),
            coordinator: coordinator.to_string(),
            nonce: req.nonce.clone(),
            model_cid: req.model_cid.clone(),
            issued_ms: 100,
            expires_ms: 1000,
            abi: RPC_ABI.into(),
            backend: "metal".into(),
            usable_bytes: 8 * GIB,
            helper_sha256: "c".repeat(64),
        };
        let mut signed = SignedOffer {
            key: hex::encode(signer.verifying_key().to_bytes()),
            signature: hex::encode(signer.sign(&signing_bytes(&offer).unwrap()).to_bytes()),
            offer,
        };
        let bytes = serde_json::to_vec(&signed).unwrap();
        assert!(verify_offer(&bytes, peer, coordinator, &req, 200).is_ok());
        assert!(verify_offer(&bytes, peer, coordinator, &req, 1000).is_err());
        assert!(verify_offer(&bytes, PeerId::random(), coordinator, &req, 200).is_err());
        assert!(verify_offer(&bytes, peer, PeerId::random(), &req, 200).is_err());
        let mut wrong = req.clone();
        wrong.nonce = "d".repeat(64);
        assert!(verify_offer(&bytes, peer, coordinator, &wrong, 200).is_err());
        signed.offer.usable_bytes = 1024 * GIB;
        assert!(verify_offer(
            &serde_json::to_vec(&signed).unwrap(),
            peer,
            coordinator,
            &req,
            200
        )
        .is_err());
    }
    #[test]
    fn tensor_table_rejects_overlap_missing_blocks_and_bad_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weights");
        let write = |header: Value| {
            let bytes = serde_json::to_vec(&header).unwrap();
            let mut data = (bytes.len() as u64).to_le_bytes().to_vec();
            data.extend(bytes);
            data.extend([0u8; 12]);
            fs::write(&path, data).unwrap();
        };
        write(
            json!({"fixed":{"data_offsets":[0,4]},"transformer_blocks.0.weight":{"data_offsets":[4,8]},"transformer_blocks.1.weight":{"data_offsets":[8,12]}}),
        );
        let parsed = read_qwen_blocks(&path).unwrap();
        assert_eq!(parsed.fixed, 4);
        assert_eq!(parsed.layers, vec![4, 4]);
        write(
            json!({"transformer_blocks.0.weight":{"data_offsets":[0,8]},"transformer_blocks.1.weight":{"data_offsets":[4,12]}}),
        );
        assert!(read_qwen_blocks(&path).is_err());
        write(
            json!({"transformer_blocks.0.weight":{"data_offsets":[0,4]},"transformer_blocks.2.weight":{"data_offsets":[4,12]}}),
        );
        assert!(read_qwen_blocks(&path).is_err());
    }

    #[test]
    fn contiguous_quorum_requires_real_remote_work() {
        let counts = pack_blocks(&[100; 8], 100, 100, &[700, 700]).unwrap();
        assert_eq!(counts, vec![4, 4]);
        assert!(pack_blocks(&[100; 8], 100, 100, &[1000, 150]).is_err());
        assert!(pack_blocks(&[100; 8], 100, 100, &[150, 2000]).is_err());
    }
}
