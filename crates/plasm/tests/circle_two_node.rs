//! Trusted Circle WASM qualification over real loopback libp2p.
//!
//! Every test stands up independent `Discovery` swarms with persistent
//! Ed25519 identities and runs jobs over the workload-neutral
//! `/phase/job-relay/2.0.0` live relay, Noise-authenticated end to end. No
//! frame is synthesized in process: requests, refusals, transcripts and
//! signed receipts all cross a real libp2p connection.
//!
//! Unix only: serving is withheld elsewhere until Windows owner-private ACL
//! verification is qualified (`sharing_platform_supported`).

#![cfg(unix)]
#![deny(unsafe_code)]

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures_util::StreamExt;
use phase_artifact_server::{ArtifactStore, BlobId};
use phase_identity::NodeIdentity;
use phase_manifest::ManifestBuilder;
use phase_net::{
    JobRelayStreamFrameKind, JobRelayStreamOpen, ReachabilityConfig, TorSocks5Config,
    JOB_RELAY_STREAM_SCHEMA_VERSION,
};
use phase_protocol::{CommitmentAccumulator, JobEvent, JobSpec, WasmJobSpec, Worker};
use plasm::network::circle::{
    fixtures, peer_id_of, submit_circle_wasm, CircleWasmError, CircleWasmGrants, CircleWasmPolicy,
    CircleWasmReport, CircleWasmRequest, CircleWasmServer, BUSY_REASON, PRIVACY_MODE_REASON,
    REPLAY_REASON, REVOKED_REASON, UNAVAILABLE_REASON,
};
use plasm::network::execution::{LiveJobRefusal, WasmOutcome};
use plasm::network::{Discovery, DiscoveryConfig};
use plasm::worker::{WasmtimeWorker, WorkerSecurityConfig};
use tempfile::TempDir;
use tokio::sync::oneshot;

const SCENARIO_TIMEOUT: Duration = Duration::from_secs(60);

/// Swarms per test are heavyweight; run the scenarios one at a time so a
/// small CI runner cannot starve protocol negotiation.
async fn loopback_gate() -> tokio::sync::SemaphorePermit<'static> {
    static GATE: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    GATE.get_or_init(|| tokio::sync::Semaphore::new(1))
        .acquire()
        .await
        .expect("loopback gate stays open")
}

fn key_hex(identity: &NodeIdentity) -> String {
    hex::encode(identity.verifying_key().to_bytes())
}

fn swarm(identity: &NodeIdentity) -> Discovery {
    Discovery::new(DiscoveryConfig {
        listen_addr: "/ip4/127.0.0.1/tcp/0".to_string(),
        identity: Some(identity.clone()),
        ..DiscoveryConfig::default()
    })
    .expect("discovery swarm")
}

/// A serving node. `sum` and `spin` are approved and stored, `echo` is
/// stored but not approved, and `missing` is approved but not stored.
struct Provider {
    _artifacts: TempDir,
    identity: NodeIdentity,
    discovery: Discovery,
    grants: CircleWasmGrants,
    server: Arc<CircleWasmServer>,
    sum: BlobId,
    spin: BlobId,
    echo: BlobId,
    missing: BlobId,
}

impl Provider {
    async fn start(share: bool, submitters: &[&NodeIdentity]) -> Self {
        let artifacts = tempfile::tempdir().unwrap();
        let store = Arc::new(ArtifactStore::new(artifacts.path().to_path_buf()).unwrap());
        let stored = |source| {
            store
                .add_blob(&fixtures::assemble(source).unwrap())
                .unwrap()
        };
        let (sum, spin, echo) = (
            stored(fixtures::SUM_WAT),
            stored(fixtures::SPIN_WAT),
            stored(fixtures::ECHO_WAT),
        );
        let missing = BlobId::from_content(b"approved but never imported on this node");
        let identity = NodeIdentity::generate();
        let grants = CircleWasmGrants::new(CircleWasmPolicy {
            share_wasm: share,
            submitters: submitters.iter().map(|id| key_hex(id)).collect(),
            approved_module_cids: vec![sum.clone(), spin.clone(), missing.clone()],
            max_memory_bytes: 64 * 1024 * 1024,
            max_duration: Duration::from_secs(60),
        });
        // One CPU slot makes pool exhaustion and slot release observable.
        let worker = WasmtimeWorker::new(identity.clone())
            .with_capacity_hint(1)
            .with_artifact_store(store);
        let server = Arc::new(CircleWasmServer::new(worker, grants.clone()));
        let discovery = swarm(&identity);
        discovery.listen("/ip4/127.0.0.1/tcp/0").await.unwrap();
        server.install(&discovery).await.expect("install server");
        Self {
            _artifacts: artifacts,
            identity,
            discovery,
            grants,
            server,
            sum,
            spin,
            echo,
            missing,
        }
    }

    fn peer(&self) -> phase_net::PeerId {
        *self.discovery.local_peer_id()
    }

    async fn wait_active(&self, jobs: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.server.activity().active_jobs != jobs {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("server never reached {jobs} active jobs"));
    }
}

struct Requester {
    identity: NodeIdentity,
    discovery: Discovery,
}

impl Requester {
    async fn connect_to(provider: &Provider) -> Self {
        let identity = NodeIdentity::generate();
        let discovery = swarm(&identity);
        connect(&discovery, &provider.discovery).await;
        Self {
            identity,
            discovery,
        }
    }

    async fn submit(
        &self,
        provider: &Provider,
        request: &CircleWasmRequest,
    ) -> Result<CircleWasmReport, CircleWasmError> {
        self.submit_until(provider, request, std::future::pending())
            .await
    }

    async fn submit_until(
        &self,
        provider: &Provider,
        request: &CircleWasmRequest,
        cancel: impl std::future::Future<Output = ()>,
    ) -> Result<CircleWasmReport, CircleWasmError> {
        submit_circle_wasm(
            &self.discovery,
            provider.peer(),
            &self.identity,
            request,
            cancel,
        )
        .await
    }
}

async fn connect(dialer: &Discovery, listener: &Discovery) {
    let peer = *listener.local_peer_id();
    let mut addr = None;
    for _ in 0..100 {
        addr = listener.listen_addrs().await.unwrap().into_iter().next();
        if addr.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut addr = addr.expect("listener reports a loopback address");
    addr.push(libp2p::multiaddr::Protocol::P2p(peer));
    dialer.dial_peer(&addr.to_string()).await.unwrap();
    for _ in 0..250 {
        let snapshot = dialer.reachability_snapshot().await.unwrap();
        if snapshot.connections.iter().any(|c| c.peer_id == peer) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("loopback connection never established");
}

fn sum_request(provider: &Provider, input: &str) -> CircleWasmRequest {
    let mut request = CircleWasmRequest::new(provider.sum.clone(), input.as_bytes().to_vec());
    request.max_duration = Duration::from_secs(10);
    request
}

fn spin_request(provider: &Provider) -> CircleWasmRequest {
    let mut request = CircleWasmRequest::new(provider.spin.clone(), Vec::new());
    request.max_duration = Duration::from_secs(60);
    request.idle_timeout = Duration::from_secs(2);
    request
}

/// Withdrawing authority ends the job either way: `Refused` when it lands
/// before the first reply frame, `Failed` after it.
fn assert_revoked<T: std::fmt::Debug>(result: Result<T, CircleWasmError>) {
    match result {
        Err(CircleWasmError::Refused(reason) | CircleWasmError::Failed(reason)) => {
            assert_eq!(reason, REVOKED_REASON);
        }
        other => panic!("expected a revoked job, got {other:?}"),
    }
}

fn refusal(result: Result<CircleWasmReport, CircleWasmError>) -> String {
    match result {
        Err(CircleWasmError::Refused(reason)) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Run `wasm` locally on the requester's own worker and return the
/// commitment of its output, for parity with a remote result.
async fn local_commitment(wasm: &[u8], input: &[u8]) -> [u8; 32] {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(ArtifactStore::new(dir.path().to_path_buf()).unwrap());
    let cid = store.add_blob(wasm).unwrap();
    let identity = NodeIdentity::generate();
    let worker = WasmtimeWorker::new(identity.clone())
        .with_artifact_store(store)
        .with_security(WorkerSecurityConfig {
            authorized_submitters: vec![key_hex(&identity)],
            approved_module_cids: vec![cid.clone()],
            ..WorkerSecurityConfig::default()
        });
    let now = Utc::now();
    let manifest = ManifestBuilder::new(JobSpec::Wasm(WasmJobSpec {
        module_cid: cid.to_string(),
        input: input.to_vec(),
        max_duration_ms: Some(10_000),
        max_memory_bytes: Some(64 * 1024 * 1024),
    }))
    .created_at(now)
    .expires_at(now + chrono::Duration::minutes(2))
    .sign_with(&identity)
    .unwrap();
    let (handle, mut stream) = worker.execute(manifest).await.unwrap();
    let mut commitment = CommitmentAccumulator::new();
    while let Some(event) = stream.next().await {
        if let JobEvent::Output(chunk) = event {
            commitment.update(&chunk);
        }
    }
    let receipt = handle.finish().await.unwrap();
    let (local, _) = commitment.finalize();
    assert_eq!(local, receipt.result.output_commitment);
    local
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn default_deny_refuses_until_shared_and_consuming_never_serves() {
    let _gate = loopback_gate().await;
    tokio::time::timeout(SCENARIO_TIMEOUT, async {
        let enrolled = NodeIdentity::generate();
        let provider = Provider::start(false, &[&enrolled]).await;
        let requester = Requester::connect_to(&provider).await;

        let reason = refusal(
            requester
                .submit(&provider, &sum_request(&provider, "1 2"))
                .await,
        );
        // Indistinguishable from "sharing on, you hold no grant".
        assert_eq!(reason, LiveJobRefusal::Unauthorized.to_string());
        let activity = provider.server.activity();
        assert!(!activity.sharing_enabled);
        assert_eq!((activity.refused_jobs, activity.accepted_jobs), (1, 0));

        // A node that only consumes installs no handler, so phase-net drops
        // the provider's attempt to run work on it before reading a byte.
        let mut reverse = CircleWasmRequest::new(provider.sum.clone(), b"1 2".to_vec());
        reverse.max_duration = Duration::from_secs(5);
        let back = submit_circle_wasm(
            &provider.discovery,
            *requester.discovery.local_peer_id(),
            &provider.identity,
            &reverse,
            std::future::pending(),
        )
        .await;
        assert!(
            matches!(back, Err(CircleWasmError::Transport(_))),
            "consumer served work: {back:?}"
        );
    })
    .await
    .expect("scenario finished in time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enrolled_peer_gets_verified_receipt_with_commitment_parity() {
    let _gate = loopback_gate().await;
    tokio::time::timeout(SCENARIO_TIMEOUT, async {
        let requester_identity = NodeIdentity::generate();
        let provider = Provider::start(true, &[&requester_identity]).await;
        let discovery = swarm(&requester_identity);
        connect(&discovery, &provider.discovery).await;
        let requester = Requester {
            identity: requester_identity,
            discovery,
        };

        let report = requester
            .submit(&provider, &sum_request(&provider, "19 23"))
            .await
            .expect("verified remote result");
        assert_eq!(report.outcome, WasmOutcome::Succeeded);
        assert_eq!(report.stdout.as_deref(), Some(&b"42"[..]));
        assert_eq!(report.stderr.as_deref(), Some(&b""[..]));

        // The receipt is a strict Ed25519 signature by the provider's
        // identity, which is also the Noise-authenticated PeerId.
        report.receipt.verify().expect("receipt verify_strict");
        assert_eq!(report.receipt.worker_pubkey, key_hex(&provider.identity));
        assert_eq!(peer_id_of(&provider.identity), Some(provider.peer()));
        assert_eq!(report.receipt.job_id_bytes(), Some(report.job_id));

        // The signed SHA-256 output commitment equals the commitment of
        // the same module and input executed locally.
        let local =
            local_commitment(&fixtures::assemble(fixtures::SUM_WAT).unwrap(), b"19 23").await;
        assert_eq!(report.output_commitment(), local);

        let activity = provider.server.activity();
        assert!(activity.sharing_enabled);
        assert_eq!((activity.accepted_jobs, activity.completed_jobs), (1, 1));
        assert_eq!(activity.active_jobs, 0);
        // Telemetry is counts only: no keys, PeerIds or module CIDs.
        let telemetry = serde_json::to_string(&activity).unwrap();
        for secret in [
            key_hex(&requester.identity),
            requester.discovery.local_peer_id().to_string(),
            provider.sum.to_string(),
        ] {
            assert!(!telemetry.contains(&secret));
        }
    })
    .await
    .expect("scenario finished in time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unapproved_unavailable_unenrolled_and_oversized_requests_are_refused() {
    let _gate = loopback_gate().await;
    tokio::time::timeout(SCENARIO_TIMEOUT, async {
        let requester_identity = NodeIdentity::generate();
        let provider = Provider::start(true, &[&requester_identity]).await;
        let discovery = swarm(&requester_identity);
        connect(&discovery, &provider.discovery).await;
        let requester = Requester {
            identity: requester_identity,
            discovery,
        };
        let not_approved = LiveJobRefusal::ModuleNotApproved.to_string();

        // Stored on the provider but never approved by its operator.
        let stored = CircleWasmRequest::new(provider.echo.clone(), b"hi".to_vec());
        assert_eq!(
            refusal(requester.submit(&provider, &stored).await),
            not_approved
        );
        // A module the provider has never seen.
        let unknown = CircleWasmRequest::new(BlobId::from_content(b"elsewhere"), Vec::new());
        assert_eq!(
            refusal(requester.submit(&provider, &unknown).await),
            not_approved
        );
        // Approved, but the bytes are not local: refused, never fetched.
        let absent = CircleWasmRequest::new(provider.missing.clone(), Vec::new());
        assert_eq!(
            refusal(requester.submit(&provider, &absent).await),
            UNAVAILABLE_REASON
        );
        // Budgets above the operator's ceilings are refused, not clamped.
        let mut greedy = sum_request(&provider, "1 2");
        greedy.max_memory_bytes = 128 * 1024 * 1024;
        assert_eq!(
            refusal(requester.submit(&provider, &greedy).await),
            LiveJobRefusal::ResourceLimits.to_string()
        );

        // A connected peer that holds no grant.
        let stranger = Requester::connect_to(&provider).await;
        assert_eq!(
            refusal(
                stranger
                    .submit(&provider, &sum_request(&provider, "1 2"))
                    .await
            ),
            LiveJobRefusal::Unauthorized.to_string()
        );
        // Nor can it learn which modules the provider approved.
        let probe = CircleWasmRequest::new(provider.echo.clone(), b"hi".to_vec());
        assert_eq!(
            refusal(stranger.submit(&provider, &probe).await),
            LiveJobRefusal::Unauthorized.to_string()
        );
        let activity = provider.server.activity();
        assert_eq!((activity.refused_jobs, activity.accepted_jobs), (6, 0));
    })
    .await
    .expect("scenario finished in time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_revocation_stops_in_flight_guest_and_reenable_recovers() {
    let _gate = loopback_gate().await;
    tokio::time::timeout(SCENARIO_TIMEOUT, async {
        let requester_identity = NodeIdentity::generate();
        // A second circle member keeps the grant list nonempty after this
        // requester's own grant is withdrawn.
        let other_member = NodeIdentity::generate();
        let provider = Provider::start(true, &[&requester_identity, &other_member]).await;
        let discovery = swarm(&requester_identity);
        connect(&discovery, &provider.discovery).await;
        let requester = Requester {
            identity: requester_identity,
            discovery,
        };

        // 1. Operator turns sharing off while a guest is spinning.
        let spin = spin_request(&provider);
        let (result, revoked_in) = tokio::join!(requester.submit(&provider, &spin), async {
            provider.wait_active(1).await;
            let started = std::time::Instant::now();
            provider.grants.set_sharing(false);
            started
        });
        assert_revoked(result);
        assert!(revoked_in.elapsed() < Duration::from_secs(5));
        provider.wait_active(0).await;
        assert_eq!(
            refusal(
                requester
                    .submit(&provider, &sum_request(&provider, "1 2"))
                    .await
            ),
            LiveJobRefusal::Unauthorized.to_string()
        );

        // 2. Re-enable: the single CPU slot was released, work resumes.
        provider.grants.set_sharing(true);
        let report = requester
            .submit(&provider, &sum_request(&provider, "40 2"))
            .await
            .expect("recovered after re-enable");
        assert_eq!(report.stdout.as_deref(), Some(&b"42"[..]));

        // 3. Operator withdraws this one peer's grant mid-run.
        let (result, _) = tokio::join!(requester.submit(&provider, &spin), async {
            provider.wait_active(1).await;
            assert!(provider
                .grants
                .revoke_submitter(&key_hex(&requester.identity)));
        });
        assert_revoked(result);
        provider.wait_active(0).await;
        assert_eq!(
            refusal(
                requester
                    .submit(&provider, &sum_request(&provider, "1 2"))
                    .await
            ),
            LiveJobRefusal::Unauthorized.to_string()
        );

        // 4. Re-enrolling restores service.
        provider
            .grants
            .enroll_submitter(&key_hex(&requester.identity))
            .unwrap();
        let report = requester
            .submit(&provider, &sum_request(&provider, "20 22"))
            .await
            .expect("recovered after re-enrollment");
        assert_eq!(report.outcome, WasmOutcome::Succeeded);

        let activity = provider.server.activity();
        assert_eq!(activity.revoked_jobs, 2);
        assert_eq!(activity.completed_jobs, 2);
        assert_eq!(activity.active_jobs, 0);
    })
    .await
    .expect("scenario finished in time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cpu_pool_is_bounded_and_requester_cancel_yields_signed_cancelled_receipt() {
    let _gate = loopback_gate().await;
    tokio::time::timeout(SCENARIO_TIMEOUT, async {
        let requester_identity = NodeIdentity::generate();
        let provider = Provider::start(true, &[&requester_identity]).await;
        let discovery = swarm(&requester_identity);
        connect(&discovery, &provider.discovery).await;
        let requester = Requester {
            identity: requester_identity,
            discovery,
        };

        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        let spin = spin_request(&provider);
        let (cancelled, ()) = tokio::join!(
            requester.submit_until(&provider, &spin, async {
                let _ = cancel_rx.await;
            }),
            async {
                provider.wait_active(1).await;
                // The pool's only slot is taken: further work is refused.
                let busy = requester
                    .submit(&provider, &sum_request(&provider, "1 2"))
                    .await;
                assert_eq!(refusal(busy), BUSY_REASON);
                cancel_tx.send(()).unwrap();
            }
        );
        let report = cancelled.expect("cancelled job still returns a verified receipt");
        assert_eq!(report.outcome, WasmOutcome::Cancelled);
        report.receipt.verify().unwrap();
        provider.wait_active(0).await;

        // A refused-as-busy request did not burn its slot or the pool.
        let report = requester
            .submit(&provider, &sum_request(&provider, "2 3"))
            .await
            .expect("slot released after cancellation");
        assert_eq!(report.stdout.as_deref(), Some(&b"5"[..]));
        assert_eq!(provider.server.activity().cancelled_jobs, 1);
    })
    .await
    .expect("scenario finished in time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replayed_signed_manifest_is_refused_over_the_wire() {
    let _gate = loopback_gate().await;
    tokio::time::timeout(SCENARIO_TIMEOUT, async {
        let requester_identity = NodeIdentity::generate();
        let provider = Provider::start(true, &[&requester_identity]).await;
        let discovery = swarm(&requester_identity);
        connect(&discovery, &provider.discovery).await;

        let now = Utc::now();
        let manifest = ManifestBuilder::new(JobSpec::Wasm(WasmJobSpec {
            module_cid: provider.sum.to_string(),
            input: b"3 4".to_vec(),
            max_duration_ms: Some(5_000),
            max_memory_bytes: Some(16 * 1024 * 1024),
        }))
        .created_at(now)
        .expires_at(now + chrono::Duration::minutes(2))
        .sign_with(&requester_identity)
        .unwrap();
        let open = || JobRelayStreamOpen {
            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
            job_id: manifest.manifest_hash().unwrap(),
            payload: serde_json::to_vec(&manifest).unwrap(),
            deadline_unix_ms: Utc::now().timestamp_millis() as u64 + 30_000,
            idle_timeout_ms: 5_000,
        };

        let mut first = discovery
            .open_job_relay_stream(provider.peer(), open())
            .await
            .unwrap();
        let mut receipt = false;
        while let Some(frame) = first.next_frame().await {
            if matches!(frame.unwrap().kind, JobRelayStreamFrameKind::Receipt { .. }) {
                receipt = true;
                break;
            }
        }
        assert!(receipt, "first delivery executes");

        let mut replay = discovery
            .open_job_relay_stream(provider.peer(), open())
            .await
            .unwrap();
        match replay.next_frame().await.unwrap().unwrap().kind {
            JobRelayStreamFrameKind::Rejected { reason } => assert_eq!(reason, REPLAY_REASON),
            other => panic!("replay was not refused: {other:?}"),
        }
        assert_eq!(provider.server.activity().accepted_jobs, 1);
    })
    .await
    .expect("scenario finished in time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tor_and_privacy_modes_fail_closed() {
    let _gate = loopback_gate().await;
    tokio::time::timeout(SCENARIO_TIMEOUT, async {
        let requester_identity = NodeIdentity::generate();
        let grants = CircleWasmGrants::new(CircleWasmPolicy {
            share_wasm: true,
            submitters: vec![key_hex(&requester_identity)],
            ..CircleWasmPolicy::default()
        });
        let artifacts = tempfile::tempdir().unwrap();
        let store = Arc::new(ArtifactStore::new(artifacts.path().to_path_buf()).unwrap());
        let worker =
            |id: &NodeIdentity| WasmtimeWorker::new(id.clone()).with_artifact_store(store.clone());

        // Tor SOCKS5 mode: the swarm itself reports it and install refuses.
        let tor_identity = NodeIdentity::generate();
        let tor = Discovery::new_with_reachability(
            DiscoveryConfig {
                identity: Some(tor_identity.clone()),
                ..DiscoveryConfig::default()
            },
            ReachabilityConfig {
                outbound_only: true,
                tor_socks5: Some(TorSocks5Config::new("127.0.0.1:9".parse().unwrap())),
                ..ReachabilityConfig::default()
            },
        )
        .unwrap();
        let server = Arc::new(CircleWasmServer::new(worker(&tor_identity), grants.clone()));
        let error = server.install(&tor).await.unwrap_err();
        assert!(error.to_string().contains(PRIVACY_MODE_REASON));

        // Privacy mode (Phase Boot Private / Tails): install refuses, and a
        // handler wired around the guard still refuses every job.
        let provider = Provider::start(true, &[&requester_identity]).await;
        let private = Arc::new(
            CircleWasmServer::new(worker(&provider.identity), grants).with_privacy_mode(true),
        );
        assert!(private.install(&provider.discovery).await.is_err());
        provider
            .discovery
            .set_job_relay_stream_handler(Some(private.relay_stream_handler()))
            .unwrap();
        let discovery = swarm(&requester_identity);
        connect(&discovery, &provider.discovery).await;
        let requester = Requester {
            identity: requester_identity,
            discovery,
        };
        let reason = refusal(
            requester
                .submit(&provider, &sum_request(&provider, "1 2"))
                .await,
        );
        assert_eq!(reason, PRIVACY_MODE_REASON);
        assert!(!private.activity().sharing_enabled);

        // A Tor-routed host never dials a circle peer as a requester either,
        // whichever caller asks: nothing is signed or sent.
        let outcome = submit_circle_wasm(
            &tor,
            *provider.discovery.local_peer_id(),
            &tor_identity,
            &sum_request(&provider, "1 2"),
            std::future::pending::<()>(),
        )
        .await;
        assert_eq!(outcome.unwrap_err(), CircleWasmError::PrivacyMode);
        assert_eq!(private.activity().refused_jobs, 1);
    })
    .await
    .expect("scenario finished in time");
}
