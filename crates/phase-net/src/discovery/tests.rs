// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::protocol::{read_pair_frame, write_pair_frame};

#[test]
fn inbound_stream_admission_is_combined_global_and_per_peer_bounded() {
    let admission = InboundStreamAdmission::new(2, 1);
    let peer_a = PeerId::random();
    let peer_b = PeerId::random();
    let peer_c = PeerId::random();

    let a = admission.try_acquire(peer_a).expect("first peer admitted");
    assert!(
        admission.try_acquire(peer_a).is_none(),
        "same peer cannot exceed its cross-protocol stream budget"
    );
    let b = admission.try_acquire(peer_b).expect("second peer admitted");
    assert!(
        admission.try_acquire(peer_c).is_none(),
        "relay and blob streams share the same global budget"
    );

    drop(a);
    let c = admission
        .try_acquire(peer_c)
        .expect("dropping a task releases global and per-peer state");
    drop((b, c));
    assert!(admission.per_peer.lock().unwrap().is_empty());
    assert_eq!(admission.global.available_permits(), 2);
}

#[tokio::test]
async fn blob_bandwidth_budget_is_shared_across_same_peer_streams() {
    let admission = InboundStreamAdmission::new(4, 2);
    let peer = PeerId::random();
    let first = admission.try_acquire(peer).expect("first blob stream");
    let second = admission.try_acquire(peer).expect("second blob stream");

    first
        .wait_for_blob_budget(BLOB_STREAM_MAX_CHUNK_BYTES)
        .await;
    second
        .wait_for_blob_budget(BLOB_STREAM_MAX_CHUNK_BYTES)
        .await;

    let windows = admission.blob_bandwidth.lock().expect("bandwidth state");
    let window = windows.get(&peer).expect("shared peer window");
    assert_eq!(window.bytes, BLOB_STREAM_MAX_CHUNK_BYTES * 2);
    drop(windows);
    drop((first, second));
    assert!(admission.blob_bandwidth.lock().unwrap().is_empty());
}

struct PendingAfterBytes {
    bytes: Vec<u8>,
    offset: usize,
}

impl PendingAfterBytes {
    fn silent() -> Self {
        Self {
            bytes: Vec::new(),
            offset: 0,
        }
    }

    fn with_frame(frame: &JobRelayStreamFrame) -> Self {
        let encoded = postcard::to_stdvec(frame).expect("encode test frame");
        let mut bytes = Vec::with_capacity(4 + encoded.len());
        bytes.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&encoded);
        Self { bytes, offset: 0 }
    }
}

impl AsyncRead for PendingAfterBytes {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        output: &mut [u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if self.offset == self.bytes.len() {
            return std::task::Poll::Pending;
        }
        let count = output.len().min(self.bytes.len() - self.offset);
        output[..count].copy_from_slice(&self.bytes[self.offset..self.offset + count]);
        self.offset += count;
        std::task::Poll::Ready(Ok(count))
    }
}

#[derive(Clone)]
struct RecordingWriter(Arc<std::sync::Mutex<Vec<u8>>>);

impl AsyncWrite for RecordingWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        std::task::Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_close(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

fn recording_writer() -> (RecordingWriter, Arc<std::sync::Mutex<Vec<u8>>>) {
    let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
    (RecordingWriter(bytes.clone()), bytes)
}

fn recorded_control(bytes: &Arc<std::sync::Mutex<Vec<u8>>>) -> JobRelayStreamControl {
    let bytes = bytes.lock().unwrap();
    assert!(bytes.len() >= 4, "recorded control has a length prefix");
    let length = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
    assert_eq!(bytes.len(), 4 + length);
    postcard::from_bytes(&bytes[4..]).expect("decode recorded control")
}

#[tokio::test]
async fn outbound_live_relay_keeps_fragmented_frames_across_control_writes() {
    use futures::TryStreamExt;

    let job_id = [0x58; 32];
    let accepted = JobRelayStreamFrame {
        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
        job_id,
        sequence: 0,
        kind: JobRelayStreamFrameKind::Accepted,
    };
    let failed = JobRelayStreamFrame {
        sequence: 1,
        kind: JobRelayStreamFrameKind::Failed {
            reason: "cancelled".into(),
        },
        ..accepted.clone()
    };
    let cancel = JobRelayStreamControl {
        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
        job_id,
        kind: JobRelayStreamControlKind::Cancel {
            reason: "stop".into(),
        },
    };
    let mut wire = PendingAfterBytes::with_frame(&accepted).bytes;
    wire.extend(PendingAfterBytes::with_frame(&failed).bytes);
    for split in [2, 11] {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let (writer, recorded) = recording_writer();
        let (frames_tx, mut frames_rx) = mpsc::channel(2);
        let (controls_tx, controls_rx) = mpsc::channel(1);
        let driver = drive_outbound_job_relay_stream(
            rx.into_async_read(),
            writer,
            job_id,
            frames_tx,
            controls_rx,
            Duration::from_secs(10),
            tokio::time::Instant::now() + Duration::from_secs(30),
        );
        tokio::pin!(driver);

        // Poll to Pending at a known byte of the prefix or payload. The only
        // ready branch on the next poll is the outgoing control.
        tx.unbounded_send(Ok(wire[..split].to_vec())).unwrap();
        assert!(futures::poll!(&mut driver).is_pending());
        controls_tx.try_send(cancel.clone()).unwrap();
        assert!(futures::poll!(&mut driver).is_pending());
        assert_eq!(recorded_control(&recorded), cancel);
        tx.unbounded_send(Ok(wire[split..].to_vec())).unwrap();
        drop(tx);
        driver.await;
        assert_eq!(frames_rx.try_recv().unwrap().unwrap(), accepted);
        assert_eq!(frames_rx.try_recv().unwrap().unwrap(), failed);
        assert!(frames_rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn outbound_live_relay_silence_fails_and_sends_cancel() {
    let reader = PendingAfterBytes::silent();
    let (writer, recorded) = recording_writer();
    let (frames_tx, mut frames_rx) = mpsc::channel(2);
    let (_controls_tx, controls_rx) = mpsc::channel(1);
    let job_id = [0x51; 32];

    let task = tokio::spawn(drive_outbound_job_relay_stream(
        reader,
        writer,
        job_id,
        frames_tx,
        controls_rx,
        Duration::from_millis(30),
        tokio::time::Instant::now() + Duration::from_secs(1),
    ));

    let failure = tokio::time::timeout(Duration::from_secs(1), frames_rx.recv())
        .await
        .expect("silent peer must fail within its idle budget")
        .expect("driver must report a terminal error")
        .expect_err("silence cannot be a successful EOF");
    assert_eq!(failure, "live relay idle timeout reached");

    task.await.expect("driver exits and releases its resources");
    let cancel = recorded_control(&recorded);
    assert_eq!(cancel.job_id, job_id);
    assert!(matches!(
        cancel.kind,
        JobRelayStreamControlKind::Cancel { ref reason }
            if reason == "live relay idle timeout reached"
    ));
}

#[tokio::test]
async fn outbound_live_relay_total_deadline_wins_over_idle_budget() {
    let reader = PendingAfterBytes::silent();
    let (writer, recorded) = recording_writer();
    let (frames_tx, mut frames_rx) = mpsc::channel(2);
    let (_controls_tx, controls_rx) = mpsc::channel(1);
    let job_id = [0x52; 32];

    let task = tokio::spawn(drive_outbound_job_relay_stream(
        reader,
        writer,
        job_id,
        frames_tx,
        controls_rx,
        Duration::from_secs(1),
        tokio::time::Instant::now() + Duration::from_millis(30),
    ));

    let failure = tokio::time::timeout(Duration::from_secs(1), frames_rx.recv())
        .await
        .expect("silent peer must fail at the total deadline")
        .expect("driver must report a terminal error")
        .expect_err("deadline cannot be a successful EOF");
    assert_eq!(failure, "live relay deadline reached");

    task.await.expect("driver exits and releases its resources");
    let cancel = recorded_control(&recorded);
    assert!(matches!(
        cancel.kind,
        JobRelayStreamControlKind::Cancel { ref reason }
            if reason == "live relay deadline reached"
    ));
}

#[tokio::test]
async fn outbound_live_relay_enforces_idle_timeout_after_acceptance() {
    let (frames_tx, mut frames_rx) = mpsc::channel(2);
    let (_controls_tx, controls_rx) = mpsc::channel(1);
    let job_id = [0x53; 32];
    let reader = PendingAfterBytes::with_frame(&JobRelayStreamFrame {
        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
        job_id,
        sequence: 0,
        kind: JobRelayStreamFrameKind::Accepted,
    });
    let (writer, recorded) = recording_writer();

    let task = tokio::spawn(drive_outbound_job_relay_stream(
        reader,
        writer,
        job_id,
        frames_tx,
        controls_rx,
        Duration::from_millis(30),
        tokio::time::Instant::now() + Duration::from_secs(1),
    ));

    let accepted = frames_rx
        .recv()
        .await
        .expect("accepted frame")
        .expect("valid accepted frame");
    assert!(matches!(accepted.kind, JobRelayStreamFrameKind::Accepted));
    let failure = tokio::time::timeout(Duration::from_secs(1), frames_rx.recv())
        .await
        .expect("accepted-but-silent peer must hit idle timeout")
        .expect("driver reports timeout")
        .expect_err("silence after acceptance cannot succeed");
    assert_eq!(failure, "live relay idle timeout reached");

    task.await.expect("driver exits");
    let cancel = recorded_control(&recorded);
    assert!(matches!(
        cancel.kind,
        JobRelayStreamControlKind::Cancel { .. }
    ));
}

#[tokio::test]
async fn outbound_live_relay_enforces_total_deadline_after_acceptance() {
    let (frames_tx, mut frames_rx) = mpsc::channel(2);
    let (_controls_tx, controls_rx) = mpsc::channel(1);
    let job_id = [0x54; 32];
    let reader = PendingAfterBytes::with_frame(&JobRelayStreamFrame {
        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
        job_id,
        sequence: 0,
        kind: JobRelayStreamFrameKind::Accepted,
    });
    let (writer, recorded) = recording_writer();

    let task = tokio::spawn(drive_outbound_job_relay_stream(
        reader,
        writer,
        job_id,
        frames_tx,
        controls_rx,
        Duration::from_secs(1),
        tokio::time::Instant::now() + Duration::from_millis(30),
    ));

    let accepted = frames_rx
        .recv()
        .await
        .expect("accepted frame")
        .expect("valid accepted frame");
    assert!(matches!(accepted.kind, JobRelayStreamFrameKind::Accepted));
    let failure = tokio::time::timeout(Duration::from_secs(1), frames_rx.recv())
        .await
        .expect("accepted peer must hit the total deadline")
        .expect("driver reports deadline")
        .expect_err("post-acceptance deadline cannot succeed");
    assert_eq!(failure, "live relay deadline reached");

    task.await.expect("driver exits");
    let cancel = recorded_control(&recorded);
    assert!(matches!(
        cancel.kind,
        JobRelayStreamControlKind::Cancel { ref reason }
            if reason == "live relay deadline reached"
    ));
}

#[test]
fn kad_record_accumulator_bounds_count_bytes_values_and_keys() {
    assert!(validate_kad_record_key(&[]).is_err());
    assert!(validate_kad_record_key(&vec![0; MAX_KAD_RECORD_KEY_BYTES + 1]).is_err());
    assert!(validate_kad_record_key(&[1]).is_ok());

    let (reply, _receiver) = oneshot::channel();
    let mut by_count = PendingGetRecord {
        reply,
        values: Vec::new(),
        total_bytes: 0,
        truncated: false,
        deadline: tokio::time::Instant::now() + KAD_GET_RECORD_TIMEOUT,
    };
    for index in 0..=MAX_KAD_RECORD_VALUES_PER_QUERY {
        by_count.insert_bounded((index as u32).to_be_bytes().to_vec());
    }
    assert_eq!(by_count.values.len(), MAX_KAD_RECORD_VALUES_PER_QUERY);
    assert!(by_count.truncated);

    let (reply, _receiver) = oneshot::channel();
    let mut by_bytes = PendingGetRecord {
        reply,
        values: Vec::new(),
        total_bytes: 0,
        truncated: false,
        deadline: tokio::time::Instant::now() + KAD_GET_RECORD_TIMEOUT,
    };
    for index in 0..=MAX_KAD_RECORD_BYTES_PER_QUERY / MAX_KAD_RECORD_VALUE_BYTES {
        let mut value = vec![0_u8; MAX_KAD_RECORD_VALUE_BYTES];
        value[..8].copy_from_slice(&(index as u64).to_be_bytes());
        by_bytes.insert_bounded(value);
    }
    assert_eq!(by_bytes.total_bytes, MAX_KAD_RECORD_BYTES_PER_QUERY);
    assert!(by_bytes.truncated);

    let (reply, _receiver) = oneshot::channel();
    let mut oversized = PendingGetRecord {
        reply,
        values: Vec::new(),
        total_bytes: 0,
        truncated: false,
        deadline: tokio::time::Instant::now() + KAD_GET_RECORD_TIMEOUT,
    };
    oversized.insert_bounded(vec![0; MAX_KAD_RECORD_VALUE_BYTES + 1]);
    assert!(oversized.values.is_empty());
    assert!(oversized.truncated);
}

async fn loopback_dial_addr(discovery: &Discovery) -> Multiaddr {
    for _ in 0..50 {
        if let Some(addr) = discovery.listen_addrs().await.unwrap().into_iter().next() {
            return addr;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("swarm never reported its loopback listen address")
}

async fn wait_for_peer_path(
    discovery: &Discovery,
    peer_id: PeerId,
    accepted: &[ReachabilityPath],
) -> ReachabilitySnapshot {
    for _ in 0..250 {
        let snapshot = discovery.reachability_snapshot().await.unwrap();
        if snapshot
            .connections
            .iter()
            .any(|connection| connection.peer_id == peer_id && accepted.contains(&connection.path))
        {
            return snapshot;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("peer {peer_id} never reached one of the expected paths: {accepted:?}")
}

/// The loopback integration tests each build several independent
/// multi-threaded swarms. Running all of them concurrently on a bounded
/// four-CPU service creates artificial protocol-negotiation starvation
/// that cannot occur within one daemon. Serialize only these heavyweight
/// tests; unit tests remain fully parallel.
async fn acquire_loopback_test_gate() -> tokio::sync::SemaphorePermit<'static> {
    static GATE: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    GATE.get_or_init(|| tokio::sync::Semaphore::new(1))
        .acquire()
        .await
        .expect("loopback test gate remains open")
}

fn blob_request(
    content_id: [u8; 32],
    offset: u64,
    metadata: impl Into<Vec<u8>>,
) -> BlobStreamRequest {
    BlobStreamRequest {
        schema_version: crate::protocol::BLOB_STREAM_SCHEMA_VERSION,
        content_id,
        offset,
        deadline_unix_ms: unix_time_ms() + 5_000,
        idle_timeout_ms: 1_000,
        metadata: metadata.into(),
    }
}

fn blob_frame(content_id: [u8; 32], kind: BlobStreamFrameKind) -> BlobStreamFrame {
    BlobStreamFrame {
        schema_version: crate::protocol::BLOB_STREAM_SCHEMA_VERSION,
        content_id,
        kind,
    }
}

#[tokio::test]
async fn test_discovery_creation() {
    let config = DiscoveryConfig::default();
    let discovery = Discovery::new(config);

    // mDNS may fail in restricted test environments due to netlink
    // permissions. That's expected; the daemon still works in production.
    match discovery {
        Ok(_) => {
            // Success — full functionality available.
        }
        Err(e) => {
            let error_msg = format!("{:?}", e);
            if error_msg.contains("Permission denied") {
                eprintln!("Note: mDNS disabled in test (needs network permissions)");
            } else {
                panic!("Unexpected error creating discovery: {:?}", e);
            }
        }
    }
}

#[test]
fn classify_runtime_recognises_wasmtime_prefix() {
    use phase_protocol::JobSpecKind;
    assert_eq!(classify_runtime("wasmtime-27"), Some(JobSpecKind::Wasm));
    assert_eq!(classify_runtime("wasmtime"), Some(JobSpecKind::Wasm));
    assert_eq!(classify_runtime("wasm3-0.5"), Some(JobSpecKind::Wasm));
    assert_eq!(classify_runtime("wasm"), Some(JobSpecKind::Wasm));
    assert_eq!(classify_runtime("python-3.11"), None);
    assert_eq!(classify_runtime(""), None);
}

#[test]
fn classify_runtime_uses_workload_kinds_not_backend_names() {
    use phase_protocol::JobSpecKind;
    // Substrate neutrality: kinds come from the protocol vocabulary.
    assert_eq!(classify_runtime("inference"), Some(JobSpecKind::Inference));
    assert_eq!(
        classify_runtime("inference-v1"),
        Some(JobSpecKind::Inference)
    );
    assert_eq!(classify_runtime("embedding"), Some(JobSpecKind::Embedding));
    // Backend product names are not workload kinds and are not recognised.
    for backend in [
        "llama-cpp-b3000",
        "mlx-0.31",
        "ollama",
        "Inference",
        "-inference",
    ] {
        assert_eq!(classify_runtime(backend), None, "{backend}");
    }
}

#[test]
fn ordinary_reachability_role_never_enables_servers() {
    let config = ReachabilityConfig::default();
    assert_eq!(config.role, ReachabilityRole::Peer);
    assert!(config.relay_client);
    assert!(config.dcutr);
    assert!(config.identify);
    assert!(config.autonat_client);
    assert!(config.rendezvous_client);
    assert!(!config.autonat_server);
    assert!(config.relay_server.is_none());
    assert!(config.rendezvous_server.is_none());
    config.validate().unwrap();

    let peer_server = ReachabilityConfig {
        relay_server: Some(RelayServerLimits::default()),
        ..config.clone()
    };
    assert!(peer_server.validate().is_err());

    let missing_dcutr_dependency = ReachabilityConfig {
        relay_client: false,
        ..config
    };
    assert!(missing_dcutr_dependency.validate().is_err());
}

#[test]
fn infrastructure_limits_reject_unbounded_values() {
    let default_relay = RelayServerLimits::default();
    assert_eq!(default_relay.max_reservations, 512);
    assert_eq!(default_relay.max_reservations_per_peer, 4);
    assert_eq!(default_relay.max_circuits, 1_024);
    assert_eq!(default_relay.max_circuits_per_peer, 8);
    assert_eq!(
        default_relay.max_circuit_duration,
        Duration::from_secs(15 * 60)
    );
    assert_eq!(default_relay.max_circuit_bytes, 256 * 1024 * 1024);
    ReachabilityConfig {
        role: ReachabilityRole::Infrastructure,
        relay_server: Some(default_relay),
        ..ReachabilityConfig::default()
    }
    .validate()
    .expect("default relay limits must validate");

    let config = ReachabilityConfig {
        role: ReachabilityRole::Infrastructure,
        relay_server: Some(RelayServerLimits {
            max_circuits: MAX_RELAY_CIRCUITS + 1,
            ..RelayServerLimits::default()
        }),
        ..ReachabilityConfig::default()
    };
    assert!(config.validate().is_err());

    let config = ReachabilityConfig {
        role: ReachabilityRole::Infrastructure,
        rendezvous_server: Some(RendezvousServerLimits {
            min_ttl_seconds: rendezvous::MIN_TTL,
            max_ttl_seconds: rendezvous::MAX_TTL + 1,
        }),
        ..ReachabilityConfig::default()
    };
    assert!(config.validate().is_err());
}

#[test]
fn observable_address_filter_accepts_real_loopback_and_relay_transports() {
    for address in [
        "/ip4/127.0.0.1/tcp/4001",
        "/ip4/192.168.1.8/udp/4001/quic-v1",
        "/ip6/::1/tcp/4001",
        "/dns4/relay.example/tcp/443/p2p/12D3KooWJwbyF4d4so1sqd1qsSF24dTDtc3DduLYX7v9VruBfpH7/p2p-circuit",
    ] {
        let address: Multiaddr = address.parse().unwrap();
        assert!(is_observable_address(&address), "rejected {address}");
    }

    for address in [
        "/ip4/0.0.0.0/tcp/4001",
        "/ip4/224.0.0.1/tcp/4001",
        "/ip6/::/tcp/4001",
        "/ip6/ff02::1/tcp/4001",
        "/ip4/127.0.0.1/tcp/0",
        "/ip4/127.0.0.1/udp/4001",
        "/ip4/127.0.0.1",
        "/memory/42",
    ] {
        let address: Multiaddr = address.parse().unwrap();
        assert!(!is_observable_address(&address), "accepted {address}");
    }
}

#[test]
fn rendezvous_namespaces_are_bounded_and_nonempty() {
    assert!(parse_rendezvous_namespace("phase-workers").is_ok());
    assert!(parse_rendezvous_namespace("").is_err());
    assert!(parse_rendezvous_namespace(&"x".repeat(rendezvous::MAX_NAMESPACE + 1)).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_loopback_connection_is_reported_from_swarm_state() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let node_a = Discovery::new(DiscoveryConfig::default()).expect("node A");
    let node_b = Discovery::new(DiscoveryConfig::default()).expect("node B");
    let b_peer = *node_b.local_peer_id();

    node_b
        .listen("/ip4/127.0.0.1/tcp/0")
        .await
        .expect("node B listen");
    let mut address = loopback_dial_addr(&node_b).await;
    address.push(Protocol::P2p(b_peer));
    node_a
        .dial_peer(&address.to_string())
        .await
        .expect("node A dial node B");

    let snapshot = wait_for_peer_path(&node_a, b_peer, &[ReachabilityPath::Direct]).await;
    assert_eq!(snapshot.role, ReachabilityRole::Peer);
    assert_eq!(snapshot.active_path, ReachabilityPath::Direct);
    assert_eq!(snapshot.nat, NatReachability::Unknown);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_pinned_manual_dials_are_idempotent() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let provider = Discovery::new(DiscoveryConfig::default()).unwrap();
    provider.listen("/ip4/127.0.0.1/tcp/0").await.unwrap();
    let peer = *provider.local_peer_id();
    let address = loopback_dial_addr(&provider)
        .await
        .with_p2p(peer)
        .unwrap()
        .to_string();
    let client = Discovery::new_with_reachability(
        DiscoveryConfig::default(),
        ReachabilityConfig {
            outbound_only: true,
            public_consumer_only: true,
            ..ReachabilityConfig::default()
        },
    )
    .unwrap();

    // Dispatch multiple manual dial commands in one driver inspection, with
    // no swarm polling in between. This deterministically exercises the
    // in-progress branch rather than depending on handshake timing.
    let initial_address = address.clone();
    let (pending, established) = inspect_kademlia(&client, move |driver| {
        for _ in 0..8 {
            let (reply, mut result) = oneshot::channel();
            driver.handle_command(Command::Dial {
                addr: initial_address.clone(),
                reply,
            });
            result.try_recv().unwrap().unwrap();
        }
        let info = driver.swarm.network_info();
        let counters = info.connection_counters();
        (counters.num_pending_outgoing(), counters.num_established())
    })
    .await;
    assert_eq!(established, 0);
    assert_eq!(
        pending, 1,
        "only the first pinned dial may start a connection"
    );

    wait_for_peer_path(&client, peer, &[ReachabilityPath::Direct]).await;
    for _ in 0..8 {
        client.dial_peer(&address).await.unwrap();
    }
    let (pending, established, peer_connections) = inspect_kademlia(&client, move |driver| {
        let info = driver.swarm.network_info();
        let counters = info.connection_counters();
        (
            counters.num_pending_outgoing(),
            counters.num_established(),
            driver
                .connection_paths
                .values()
                .filter(|conn| conn.peer_id == peer)
                .count(),
        )
    })
    .await;
    assert_eq!(
        pending, 0,
        "maintenance dials may not start duplicate connections"
    );
    assert_eq!(established, 1);
    assert_eq!(peer_connections, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_connect_handler_fires_for_established_connection() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let node_a = Discovery::new(DiscoveryConfig::default()).expect("node A");
    let node_b = Discovery::new(DiscoveryConfig::default()).expect("node B");
    let a_peer = *node_a.local_peer_id();

    let connected = Arc::new(std::sync::Mutex::new(Vec::<PeerId>::new()));
    let connected_for_handler = connected.clone();
    node_b
        .set_peer_connect_handler(Some(Arc::new(move |peer| {
            connected_for_handler.lock().unwrap().push(peer);
        })))
        .expect("install handler");

    node_b
        .listen("/ip4/127.0.0.1/tcp/0")
        .await
        .expect("node B listen");
    let mut address = loopback_dial_addr(&node_b).await;
    address.push(Protocol::P2p(*node_b.local_peer_id()));
    node_a
        .dial_peer(&address.to_string())
        .await
        .expect("node A dial node B");

    for _ in 0..250 {
        if connected.lock().unwrap().contains(&a_peer) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("peer connect handler never reported {a_peer}");
}

#[tokio::test]
async fn peer_connect_handler_fires_after_identify_registers_peer() {
    let discovery = Discovery::new(DiscoveryConfig::default()).expect("discovery");
    let key = Keypair::generate_ed25519().public();
    let peer = key.to_peer_id();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<PeerId>::new()));
    let seen_for_handler = seen.clone();
    discovery
        .set_peer_connect_handler(Some(Arc::new(move |peer| {
            seen_for_handler.lock().unwrap().push(peer);
        })))
        .expect("install handler");
    let listen_address: Multiaddr = "/ip4/8.8.8.8/tcp/443".parse().unwrap();
    let expected_address = listen_address.clone().with_p2p(peer).unwrap();

    let kademlia_addresses = inspect_kademlia(&discovery, move |driver| {
        driver.handle_identify_event(identify::Event::Received {
            peer_id: peer,
            connection_id: ConnectionId::new_unchecked(1),
            info: identify::Info {
                public_key: key,
                protocol_version: String::new(),
                agent_version: String::new(),
                listen_addrs: vec![listen_address],
                protocols: Vec::new(),
                observed_addr: "/ip4/127.0.0.1/tcp/1234".parse().unwrap(),
                signed_peer_record: None,
            },
        });
        kademlia_peer_addresses(driver, peer)
    })
    .await;

    // This test checks the two results of one Identify: the address is in
    // Kademlia and the handler fired. It does not observe their order.
    assert!(
        kademlia_addresses.contains(&expected_address),
        "Identify must register the peer's address with Kademlia: {kademlia_addresses:?}"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec![peer],
        "handler must fire for the Identify that registers the peer with Kademlia"
    );
}

fn identify_received_event(
    peer_id: PeerId,
    connection_id: ConnectionId,
    key: &libp2p::identity::PublicKey,
) -> identify::Event {
    identify::Event::Received {
        peer_id,
        connection_id,
        info: identify::Info {
            public_key: key.clone(),
            protocol_version: String::new(),
            agent_version: String::new(),
            listen_addrs: vec!["/ip4/8.8.8.8/tcp/443".parse().unwrap()],
            protocols: Vec::new(),
            observed_addr: "/ip4/127.0.0.1/tcp/1234".parse().unwrap(),
            signed_peer_record: None,
        },
    }
}

fn close_driver_connection(driver: &mut Driver, peer_id: PeerId, connection_id: ConnectionId) {
    futures::executor::block_on(driver.handle_swarm_event(SwarmEvent::ConnectionClosed {
        peer_id,
        connection_id,
        endpoint: libp2p::core::ConnectedPoint::Listener {
            local_addr: "/ip4/127.0.0.1/tcp/4001".parse().unwrap(),
            send_back_addr: "/ip4/127.0.0.1/tcp/4002".parse().unwrap(),
        },
        num_established: 0,
        cause: None,
    }));
}

#[tokio::test]
async fn peer_connect_handler_fires_only_once_per_connection() {
    let discovery = Discovery::new(DiscoveryConfig::default()).expect("discovery");
    let key = Keypair::generate_ed25519().public();
    let peer = key.to_peer_id();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<PeerId>::new()));
    let seen_for_handler = seen.clone();
    discovery
        .set_peer_connect_handler(Some(Arc::new(move |peer| {
            seen_for_handler.lock().unwrap().push(peer);
        })))
        .expect("install handler");
    let connection_id = ConnectionId::new_unchecked(1);

    inspect_kademlia(&discovery, move |driver| {
        driver.handle_identify_event(identify_received_event(peer, connection_id, &key));
        // libp2p-identify re-sends Identify on an interval and on pushes.
        // A second Identify on the same connection must not re-fire.
        driver.handle_identify_event(identify_received_event(peer, connection_id, &key));
    })
    .await;

    assert_eq!(
        *seen.lock().unwrap(),
        vec![peer],
        "repeated Identify on the same connection must notify only once"
    );
}

#[tokio::test]
async fn peer_connect_handler_fires_once_for_each_new_connection() {
    let discovery = Discovery::new(DiscoveryConfig::default()).expect("discovery");
    let key = Keypair::generate_ed25519().public();
    let peer = key.to_peer_id();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<PeerId>::new()));
    let seen_for_handler = seen.clone();
    discovery
        .set_peer_connect_handler(Some(Arc::new(move |peer| {
            seen_for_handler.lock().unwrap().push(peer);
        })))
        .expect("install handler");
    let first = ConnectionId::new_unchecked(1);
    let second = ConnectionId::new_unchecked(2);
    let third = ConnectionId::new_unchecked(3);

    inspect_kademlia(&discovery, move |driver| {
        driver.connection_paths.insert(
            first,
            ReachabilityConnection {
                peer_id: peer,
                path: ReachabilityPath::Direct,
            },
        );
        driver.handle_identify_event(identify_received_event(peer, first, &key));

        // A second connection to the same peer identifies: it is a new
        // connection (a restarted peer can reconnect while its dead
        // connection still looks open), so it notifies.
        driver.connection_paths.insert(
            second,
            ReachabilityConnection {
                peer_id: peer,
                path: ReachabilityPath::Direct,
            },
        );
        driver.handle_identify_event(identify_received_event(peer, second, &key));

        // Closing the other connection does not make this one new again.
        close_driver_connection(driver, peer, first);
        driver.handle_identify_event(identify_received_event(peer, second, &key));

        // After the last connection closes, a reconnect notifies again.
        close_driver_connection(driver, peer, second);
        driver.connection_paths.insert(
            third,
            ReachabilityConnection {
                peer_id: peer,
                path: ReachabilityPath::Direct,
            },
        );
        driver.handle_identify_event(identify_received_event(peer, third, &key));
    })
    .await;

    assert_eq!(
        *seen.lock().unwrap(),
        vec![peer, peer, peer],
        "each of the three connections notifies once; a repeated Identify on an open connection does not"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rendezvous_loopback_registers_and_discovers_signed_peer_record() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let server = Discovery::new_with_reachability(
        DiscoveryConfig::default(),
        ReachabilityConfig {
            role: ReachabilityRole::Infrastructure,
            rendezvous_server: Some(RendezvousServerLimits::default()),
            ..ReachabilityConfig::default()
        },
    )
    .expect("rendezvous server");
    let registrant = Discovery::new(DiscoveryConfig::default()).expect("registrant");
    let discoverer = Discovery::new(DiscoveryConfig::default()).expect("discoverer");
    let server_peer = *server.local_peer_id();
    let registrant_peer = *registrant.local_peer_id();

    server
        .listen("/ip4/127.0.0.1/tcp/0")
        .await
        .expect("server listen");
    registrant
        .listen("/ip4/127.0.0.1/tcp/0")
        .await
        .expect("registrant listen");
    let registrant_addr = loopback_dial_addr(&registrant).await;
    registrant
        .add_external_address(registrant_addr.clone())
        .await
        .expect("confirm registrant address");

    let mut server_addr = loopback_dial_addr(&server).await;
    server_addr.push(Protocol::P2p(server_peer));
    registrant
        .dial_peer(&server_addr.to_string())
        .await
        .expect("registrant dial rendezvous server");
    discoverer
        .dial_peer(&server_addr.to_string())
        .await
        .expect("discoverer dial rendezvous server");
    wait_for_peer_path(&registrant, server_peer, &[ReachabilityPath::Direct]).await;
    wait_for_peer_path(&discoverer, server_peer, &[ReachabilityPath::Direct]).await;

    tokio::time::timeout(
        Duration::from_secs(5),
        registrant.register_rendezvous(server_peer, "phase-workers", Some(rendezvous::DEFAULT_TTL)),
    )
    .await
    .expect("rendezvous register timed out")
    .expect("rendezvous register failed");

    let peers = tokio::time::timeout(
        Duration::from_secs(5),
        discoverer.discover_rendezvous(server_peer, Some("phase-workers"), 16),
    )
    .await
    .expect("rendezvous discover timed out")
    .expect("rendezvous discover failed");
    let discovered = peers
        .iter()
        .find(|peer| peer.peer_id == registrant_peer)
        .expect("registered peer missing from discovery response");
    assert_eq!(discovered.namespace, "phase-workers");
    assert!(discovered.addresses.contains(&registrant_addr));
    assert_eq!(discovered.ttl_seconds, rendezvous::DEFAULT_TTL);
}

#[tokio::test]
async fn outbound_only_refuses_direct_tcp_and_udp_listeners() {
    let node = Discovery::new_with_reachability(
        DiscoveryConfig::default(),
        ReachabilityConfig {
            outbound_only: true,
            ..ReachabilityConfig::default()
        },
    )
    .unwrap();
    for address in [
        "/ip4/0.0.0.0/tcp/0",
        "/ip6/::/tcp/0",
        "/ip4/0.0.0.0/udp/0/quic-v1",
        "/ip6/::/udp/0/quic-v1",
    ] {
        assert!(node
            .listen(address)
            .await
            .unwrap_err()
            .to_string()
            .contains("outbound-only"));
    }
    let snapshot = node.reachability_snapshot().await.unwrap();
    assert!(snapshot.outbound_only);
    assert!(snapshot.listen_addresses.is_empty());
    assert!(ReachabilityConfig {
        role: ReachabilityRole::Infrastructure,
        outbound_only: true,
        ..ReachabilityConfig::default()
    }
    .validate()
    .is_err());
}

#[test]
fn dedicated_public_consumer_requires_outbound_clearnet_peer_mode() {
    let config = ReachabilityConfig {
        public_consumer_only: true,
        outbound_only: true,
        ..ReachabilityConfig::default()
    };
    config.validate().unwrap();
    assert!(ReachabilityConfig {
        outbound_only: false,
        ..config.clone()
    }
    .validate()
    .is_err());
    assert!(ReachabilityConfig {
        tor_socks5: Some(TorSocks5Config::new("127.0.0.1:9050".parse().unwrap())),
        ..config.clone()
    }
    .validate()
    .is_err());
    assert!(ReachabilityConfig {
        role: ReachabilityRole::Infrastructure,
        ..config
    }
    .validate()
    .is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dedicated_public_consumer_discovers_only_other_public_peers_and_never_serves() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let server = Discovery::new_with_reachability(
        DiscoveryConfig::default(),
        ReachabilityConfig {
            role: ReachabilityRole::Infrastructure,
            rendezvous_server: Some(RendezvousServerLimits::default()),
            ..ReachabilityConfig::default()
        },
    )
    .unwrap();
    let persistent = Discovery::new(DiscoveryConfig::default()).unwrap();
    let donor = Discovery::new(DiscoveryConfig::default()).unwrap();
    let own_peer = *persistent.local_peer_id();
    let donor_peer = *donor.local_peer_id();
    let server_peer = *server.local_peer_id();
    server.listen("/ip4/127.0.0.1/tcp/0").await.unwrap();
    let mut server_addr = loopback_dial_addr(&server).await;
    server_addr.push(Protocol::P2p(server_peer));

    for registrant in [&persistent, &donor] {
        registrant.listen("/ip4/127.0.0.1/tcp/0").await.unwrap();
        let address = loopback_dial_addr(registrant).await;
        registrant.add_external_address(address).await.unwrap();
        registrant
            .dial_peer(&server_addr.to_string())
            .await
            .unwrap();
        wait_for_peer_path(registrant, server_peer, &[ReachabilityPath::Direct]).await;
        tokio::time::timeout(
            Duration::from_secs(5),
            registrant.register_rendezvous(
                server_peer,
                PUBLIC_POOL_NAMESPACE,
                Some(rendezvous::DEFAULT_TTL),
            ),
        )
        .await
        .unwrap()
        .unwrap();
    }

    let consumer = Arc::new(
        Discovery::new_with_reachability(
            DiscoveryConfig {
                bootstrap_peers: vec![server_addr.to_string()],
                ..DiscoveryConfig::default()
            },
            ReachabilityConfig {
                outbound_only: true,
                public_consumer_only: true,
                public_consumer_excluded_peer: Some(own_peer),
                ..ReachabilityConfig::default()
            },
        )
        .unwrap(),
    );
    assert_ne!(*consumer.local_peer_id(), own_peer);
    wait_for_peer_path(&consumer, server_peer, &[ReachabilityPath::Direct]).await;
    let mut reservation = server_addr.clone();
    reservation.push(Protocol::P2pCircuit);
    assert!(consumer.listen(&reservation.to_string()).await.is_err());
    assert!(consumer.listen("/ip4/127.0.0.1/tcp/0").await.is_err());
    assert!(consumer.listen_addrs().await.unwrap().is_empty());
    assert!(consumer
        .add_external_address(server_addr.clone())
        .await
        .is_err());
    assert!(consumer.advertise_capabilities().await.is_err());
    assert!(consumer
        .publish_kad_record(b"public".to_vec(), vec![1])
        .await
        .is_err());
    assert!(consumer
        .start_providing_key(b"public".to_vec())
        .await
        .is_err());
    assert!(consumer
        .register_rendezvous(server_peer, PUBLIC_POOL_NAMESPACE, None)
        .await
        .is_err());
    assert!(consumer
        .unregister_rendezvous(server_peer, PUBLIC_POOL_NAMESPACE)
        .await
        .is_err());
    assert!(consumer
        .discover_rendezvous(server_peer, None, 16)
        .await
        .is_err());
    assert!(consumer
        .discover_rendezvous(server_peer, Some("phase-workers"), 16)
        .await
        .is_err());

    let peers = tokio::time::timeout(
        Duration::from_secs(5),
        consumer.discover_rendezvous(server_peer, Some(PUBLIC_POOL_NAMESPACE), 16),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(peers.iter().any(|peer| peer.peer_id == donor_peer));
    assert!(!peers.iter().any(|peer| peer.peer_id == own_peer));
    inspect_kademlia(&consumer, move |driver| {
        assert!(kademlia_peer_addresses(driver, own_peer).is_empty());
        let behaviour = driver.swarm.behaviour();
        assert_eq!(behaviour.kademlia.mode(), KademliaMode::Client);
        assert!(!behaviour.mdns.is_enabled());
        assert!(!behaviour.dcutr.is_enabled());
        assert!(!behaviour.autonat_client.is_enabled());
        assert!(behaviour.blocked_peers.blocked_peers().contains(&own_peer));
    })
    .await;
    let mut own_addr = loopback_dial_addr(&persistent).await;
    own_addr.push(Protocol::P2p(own_peer));
    assert!(consumer.dial_peer(&own_addr.to_string()).await.is_err());

    let old = consumer.clone();
    // Concurrent shutdown callers await a single actual teardown. An Arc to
    // the retired consumer cannot reactivate or dispatch further commands.
    tokio::join!(consumer.shutdown(), old.shutdown());
    assert!(!old.is_active());
    assert!(old.listen_addrs().await.is_err());
    assert!(old
        .discover_rendezvous(server_peer, Some(PUBLIC_POOL_NAMESPACE), 16)
        .await
        .is_err());
    assert!(old.outbound_stream_tasks.lock().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_shutdown_releases_bound_socket_even_with_other_arc_holders() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let discovery = Arc::new(Discovery::new(DiscoveryConfig::default()).unwrap());
    discovery.listen("/ip4/127.0.0.1/tcp/0").await.unwrap();
    let addr = loopback_dial_addr(&discovery).await;
    let port = addr
        .iter()
        .find_map(|p| match p {
            Protocol::Tcp(port) => Some(port),
            _ => None,
        })
        .unwrap();
    let other = discovery.clone();
    discovery.shutdown().await;
    assert!(!other.is_active());
    assert!(other.reachability_snapshot().await.is_err());
    let rebound = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    assert_eq!(rebound.local_addr().unwrap().port(), port);
}

#[tokio::test]
async fn provider_lookup_deduplicates_and_bounds_untrusted_results() {
    let (reply, receiver) = oneshot::channel();
    let mut pending = PendingProviderQuery {
        reply: ProviderReply::Lookup(reply),
        peers: Vec::new(),
        deadline: tokio::time::Instant::now() + DISCOVERY_OPERATION_TIMEOUT,
    };
    let peer = PeerId::random();
    pending.insert(peer);
    pending.insert(peer);
    assert_eq!(pending.peers.len(), 1);
    for _ in 0..MAX_PROVIDER_PEERS_PER_QUERY * 2 {
        pending.insert(PeerId::random());
    }
    assert_eq!(pending.peers.len(), MAX_PROVIDER_PEERS_PER_QUERY);
    pending.complete(None);
    let peers = receiver.await.unwrap().unwrap();
    assert_eq!(peers.len(), MAX_PROVIDER_PEERS_PER_QUERY);
    assert!(peers.windows(2).all(|peers| peers[0] < peers[1]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opaque_provider_keys_find_a_real_peer_without_model_semantics() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let provider = Discovery::new(DiscoveryConfig::default()).unwrap();
    provider.listen("/ip4/127.0.0.1/tcp/0").await.unwrap();
    let peer = *provider.local_peer_id();
    let mut address = loopback_dial_addr(&provider).await;
    address.push(Protocol::P2p(peer));
    let requester = Discovery::new_with_reachability(
        DiscoveryConfig {
            bootstrap_peers: vec![address.to_string()],
            ..DiscoveryConfig::default()
        },
        ReachabilityConfig {
            outbound_only: true,
            ..ReachabilityConfig::default()
        },
    )
    .unwrap();
    wait_for_peer_path(&requester, peer, &[ReachabilityPath::Direct]).await;
    let key = b"test/opaque-directory/v1".to_vec();
    provider.start_providing_key(key.clone()).await.unwrap();
    let peers = requester.get_provider_peers(key).await.unwrap();
    assert!(peers.contains(&peer), "provider missing from {peers:?}");
    assert!(requester.get_provider_peers(Vec::new()).await.is_err());
    assert!(provider
        .start_providing_key(vec![0; MAX_KAD_RECORD_KEY_BYTES + 1])
        .await
        .is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn circuit_relay_survives_bootstrap_dial_with_outbound_only_destination() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let relay_node = Discovery::new_with_reachability(
        DiscoveryConfig::default(),
        ReachabilityConfig {
            role: ReachabilityRole::Infrastructure,
            relay_server: Some(RelayServerLimits::default()),
            ..ReachabilityConfig::default()
        },
    )
    .expect("relay node");
    // This test proves the relay circuit itself. Disable DCUtR so an
    // immediate direct-path upgrade cannot replace the relayed connection
    // before the assertion observes it; DCUtR has separate behavior tests.
    let relay_only_peer = ReachabilityConfig {
        dcutr: false,
        ..ReachabilityConfig::default()
    };
    let dialer = Discovery::new_with_reachability(DiscoveryConfig::default(), relay_only_peer)
        .expect("dialer");
    let relay_peer = *relay_node.local_peer_id();

    relay_node
        .listen("/ip4/127.0.0.1/tcp/0")
        .await
        .expect("relay listen");
    let relay_addr = loopback_dial_addr(&relay_node).await;
    relay_node
        .add_external_address(relay_addr.clone())
        .await
        .expect("confirm relay address");
    let mut bootstrap = relay_addr.clone();
    bootstrap.push(Protocol::P2p(relay_peer));
    // This is the production startup order that lost its reservation:
    // the constructor starts a bootstrap dial, then listen() asks the
    // relay transport for a circuit before that dial has completed.
    let destination = Discovery::new_with_reachability(
        DiscoveryConfig {
            bootstrap_peers: vec![bootstrap.to_string()],
            ..DiscoveryConfig::default()
        },
        ReachabilityConfig {
            outbound_only: true,
            dcutr: false,
            ..ReachabilityConfig::default()
        },
    )
    .expect("outbound-only destination");
    let destination_peer = *destination.local_peer_id();
    let mut reservation_addr = relay_addr.clone();
    reservation_addr.push(Protocol::P2p(relay_peer));
    reservation_addr.push(Protocol::P2pCircuit);
    destination
        .listen(&reservation_addr.to_string())
        .await
        .expect("destination relay reservation");

    let relayed_listen_addr = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(address) =
                destination
                    .listen_addrs()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|address| {
                        address
                            .iter()
                            .any(|protocol| matches!(protocol, Protocol::P2pCircuit))
                    })
            {
                break address;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("relay reservation timed out");
    assert!(destination
        .listen_addrs()
        .await
        .unwrap()
        .iter()
        .all(|address| {
            address
                .iter()
                .any(|protocol| matches!(protocol, Protocol::P2pCircuit))
        }));

    // Establish and observe the dialer's control connection to the relay
    // before asking libp2p to negotiate the circuit. This separates relay
    // readiness from the behavior under test (the relayed destination
    // path) instead of racing both handshakes in one dial command.
    let mut relay_dial_addr = relay_addr;
    relay_dial_addr.push(Protocol::P2p(relay_peer));
    dialer
        .dial_peer(&relay_dial_addr.to_string())
        .await
        .expect("dialer connects to relay");
    wait_for_peer_path(&dialer, relay_peer, &[ReachabilityPath::Direct]).await;

    dialer
        .dial_peer(&relayed_listen_addr.to_string())
        .await
        .expect("dial destination through relay");
    let snapshot =
        wait_for_peer_path(&dialer, destination_peer, &[ReachabilityPath::Relayed]).await;
    assert!(snapshot.connections.iter().any(|connection| {
        connection.peer_id == destination_peer && connection.path == ReachabilityPath::Relayed
    }));

    let relay_snapshot = relay_node.reachability_snapshot().await.unwrap();
    assert_eq!(relay_snapshot.role, ReachabilityRole::Infrastructure);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blob_transfers_reach_only_their_peer_and_leave_general_serving_alone() {
    let _loopback_test = acquire_loopback_test_gate().await;
    use std::sync::atomic::{AtomicBool, Ordering};

    let requester = Discovery::new(DiscoveryConfig::default()).expect("requester");
    let server = Discovery::new(DiscoveryConfig::default()).expect("server");
    let requester_peer = *requester.local_peer_id();
    let server_peer = *server.local_peer_id();
    server
        .listen("/ip4/127.0.0.1/tcp/0")
        .await
        .expect("server listen");
    let mut server_addr = loopback_dial_addr(&server).await;
    server_addr.push(Protocol::P2p(server_peer));
    requester
        .dial_peer(&server_addr.to_string())
        .await
        .expect("requester dial server");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !server
            .reachability_snapshot()
            .await
            .unwrap()
            .local_network_peers
            .contains(&requester_peer)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a loopback connection counts as local on both ends");
    assert_eq!(
        requester
            .reachability_snapshot()
            .await
            .unwrap()
            .local_network_peers,
        vec![server_peer]
    );

    // Each handler answers with its own name as the rejection reason.
    let named = |name: &'static str| -> BlobStreamHandler {
        Arc::new(move |_peer, request, frames| {
            Box::pin(async move {
                let _ = frames
                    .send(blob_frame(
                        request.content_id,
                        BlobStreamFrameKind::Rejected {
                            reason: name.to_string(),
                        },
                    ))
                    .await;
            })
        })
    };
    let ask = |metadata: &'static [u8]| {
        let requester = &requester;
        async move {
            let mut stream = requester
                .open_blob_stream(server_peer, blob_request([9; 32], 0, metadata.to_vec()))
                .await?;
            match stream.next_frame().await?.kind {
                BlobStreamFrameKind::Rejected { reason } => anyhow::Ok(reason),
                other => panic!("unexpected frame {other:?}"),
            }
        }
    };

    let open = Arc::new(AtomicBool::new(false));
    let peer_open = open.clone();
    server
        .set_blob_transfer_handler(Some(BlobTransferHandler::new(
            move |peer| *peer == requester_peer && peer_open.load(Ordering::Acquire),
            |_, request| request.metadata == b"transfer",
            named("transfer"),
        )))
        .unwrap();
    // No transfer for this peer and no general serving: nothing is read.
    assert!(ask(b"transfer").await.is_err());
    open.store(true, Ordering::Release);
    assert_eq!(ask(b"transfer").await.unwrap(), "transfer");
    // Other requests from that peer do not turn general serving on.
    assert_eq!(ask(b"").await.unwrap(), "no blob stream handler installed");

    server
        .set_blob_stream_handler(Some(named("general")))
        .unwrap();
    assert_eq!(ask(b"").await.unwrap(), "general");
    assert_eq!(ask(b"transfer").await.unwrap(), "transfer");
    open.store(false, Ordering::Release);
    assert_eq!(ask(b"transfer").await.unwrap(), "general");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blob_stream_loopback_resumes_streams_rejects_and_bounds_frames() {
    let _loopback_test = acquire_loopback_test_gate().await;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct CancellationNotice(Arc<AtomicBool>);
    impl Drop for CancellationNotice {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let requester = Discovery::new(DiscoveryConfig::default()).expect("requester");
    let server = Discovery::new(DiscoveryConfig::default()).expect("server");
    let requester_peer = *requester.local_peer_id();
    let server_peer = *server.local_peer_id();
    let content_id = [41; 32];
    let content = Arc::new(b"0123456789".to_vec());
    let cancellation_seen = Arc::new(AtomicBool::new(false));
    let resume_release = Arc::new(tokio::sync::Semaphore::new(0));
    let waiting_after_first_chunk = Arc::new(AtomicBool::new(false));

    server
        .listen("/ip4/127.0.0.1/tcp/0")
        .await
        .expect("server listen");
    let mut server_addr = loopback_dial_addr(&server).await;
    server_addr.push(Protocol::P2p(server_peer));
    requester
        .dial_peer(&server_addr.to_string())
        .await
        .expect("requester dial server");
    wait_for_peer_path(&requester, server_peer, &[ReachabilityPath::Direct]).await;

    let served_content = content.clone();
    let handler_cancellation = cancellation_seen.clone();
    let handler_resume_release = resume_release.clone();
    let handler_waiting = waiting_after_first_chunk.clone();
    server
        .set_blob_stream_handler(Some(Arc::new(move |peer, request, frames| {
            let content = served_content.clone();
            let cancellation = handler_cancellation.clone();
            let resume_release = handler_resume_release.clone();
            let waiting_after_first_chunk = handler_waiting.clone();
            Box::pin(async move {
                assert_eq!(peer, requester_peer);
                if request.metadata == b"wrong-offset" {
                    let _ = frames
                        .send(blob_frame(
                            request.content_id,
                            BlobStreamFrameKind::Accepted {
                                total_size: content.len() as u64,
                                offset: request.offset + 1,
                            },
                        ))
                        .await;
                    return;
                }
                if request.metadata == b"oversized" {
                    let _ = frames
                        .send(blob_frame(
                            request.content_id,
                            BlobStreamFrameKind::Accepted {
                                total_size: (BLOB_STREAM_MAX_CHUNK_BYTES + 1) as u64,
                                offset: request.offset,
                            },
                        ))
                        .await;
                    let _ = frames
                        .send(blob_frame(
                            request.content_id,
                            BlobStreamFrameKind::Chunk {
                                offset: request.offset,
                                bytes: vec![0; BLOB_STREAM_MAX_CHUNK_BYTES + 1],
                            },
                        ))
                        .await;
                    return;
                }
                if request.offset > content.len() as u64 {
                    frames
                        .send(blob_frame(
                            request.content_id,
                            BlobStreamFrameKind::Rejected {
                                reason: "requested offset exceeds content size".to_string(),
                            },
                        ))
                        .await
                        .unwrap();
                    return;
                }

                frames
                    .send(blob_frame(
                        request.content_id,
                        BlobStreamFrameKind::Accepted {
                            total_size: content.len() as u64,
                            offset: request.offset,
                        },
                    ))
                    .await
                    .unwrap();
                if request.metadata == b"cancel" {
                    let _notice = CancellationNotice(cancellation);
                    futures::future::pending::<()>().await;
                    return;
                }

                let start = request.offset as usize;
                let first_end = (start + 3).min(content.len());
                if start < first_end {
                    frames
                        .send(blob_frame(
                            request.content_id,
                            BlobStreamFrameKind::Chunk {
                                offset: request.offset,
                                bytes: content[start..first_end].to_vec(),
                            },
                        ))
                        .await
                        .unwrap();
                }
                waiting_after_first_chunk.store(true, Ordering::Release);
                let _permit = resume_release
                    .acquire()
                    .await
                    .expect("test gate remains open");
                if first_end < content.len() {
                    frames
                        .send(blob_frame(
                            request.content_id,
                            BlobStreamFrameKind::Chunk {
                                offset: first_end as u64,
                                bytes: content[first_end..].to_vec(),
                            },
                        ))
                        .await
                        .unwrap();
                }
                frames
                    .send(blob_frame(
                        request.content_id,
                        BlobStreamFrameKind::Eof {
                            offset: content.len() as u64,
                        },
                    ))
                    .await
                    .unwrap();
            })
        })))
        .unwrap();

    let mut resume_request = blob_request(content_id, 3, b"resume".to_vec());
    resume_request.idle_timeout_ms = crate::protocol::BLOB_STREAM_MIN_IDLE_TIMEOUT_MS;
    // That the minimum idle timeout never bounds negotiation itself is
    // covered against a genuinely stalled peer in
    // `stalled_peer_negotiation_does_not_block_streams_to_healthy_peers`.
    let mut resumed = requester
        .open_blob_stream(server_peer, resume_request)
        .await
        .expect("open resumed blob");
    assert_eq!(resumed.content_id(), &content_id);
    assert!(matches!(
        resumed.next_frame().await.unwrap().kind,
        BlobStreamFrameKind::Accepted {
            total_size: 10,
            offset: 3,
        }
    ));
    let first = resumed.next_frame().await.unwrap();
    assert_eq!(
        first.kind,
        BlobStreamFrameKind::Chunk {
            offset: 3,
            bytes: b"345".to_vec(),
        }
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !waiting_after_first_chunk.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("server reaches deterministic post-chunk gate");
    assert_eq!(resume_release.available_permits(), 0);
    resume_release.add_permits(1);
    assert_eq!(
        resumed.next_frame().await.unwrap().kind,
        BlobStreamFrameKind::Chunk {
            offset: 6,
            bytes: b"6789".to_vec(),
        }
    );
    assert_eq!(
        resumed.next_frame().await.unwrap().kind,
        BlobStreamFrameKind::Eof { offset: 10 }
    );

    let mut rejected = requester
        .open_blob_stream(server_peer, blob_request(content_id, 11, Vec::new()))
        .await
        .expect("open out-of-range request");
    assert!(matches!(
        rejected.next_frame().await.unwrap().kind,
        BlobStreamFrameKind::Rejected { .. }
    ));

    let mut wrong_offset = requester
        .open_blob_stream(
            server_peer,
            blob_request(content_id, 0, b"wrong-offset".to_vec()),
        )
        .await
        .expect("open wrong-offset stream");
    assert!(wrong_offset.next_frame().await.is_err());

    let mut oversized = requester
        .open_blob_stream(
            server_peer,
            blob_request(content_id, 0, b"oversized".to_vec()),
        )
        .await
        .expect("open malformed stream");
    assert!(matches!(
        oversized.next_frame().await.unwrap().kind,
        BlobStreamFrameKind::Accepted { .. }
    ));
    assert!(oversized.next_frame().await.is_err());

    let mut cancelled = requester
        .open_blob_stream(server_peer, blob_request(content_id, 0, b"cancel".to_vec()))
        .await
        .expect("open cancellable stream");
    assert!(matches!(
        cancelled.next_frame().await.unwrap().kind,
        BlobStreamFrameKind::Accepted { .. }
    ));
    cancelled.cancel().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !cancellation_seen.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("server handler was not cancelled after stream close");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_relay_is_real_ordered_substream_with_cancellation() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let node_a = Discovery::new(DiscoveryConfig::default()).expect("node A");
    let node_b = Discovery::new(DiscoveryConfig::default()).expect("node B");
    let a_peer = *node_a.local_peer_id();
    let b_peer = *node_b.local_peer_id();

    node_b
        .listen("/ip4/127.0.0.1/tcp/0")
        .await
        .expect("node B listen");
    let mut b_addr = loopback_dial_addr(&node_b).await;
    b_addr.push(libp2p::multiaddr::Protocol::P2p(b_peer));
    node_a
        .dial_peer(&b_addr.to_string())
        .await
        .expect("node A dials node B");
    wait_for_peer_path(&node_a, b_peer, &[ReachabilityPath::Direct]).await;

    let terminal_release = Arc::new(tokio::sync::Semaphore::new(0));
    let waiting_before_terminal = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handler_release = terminal_release.clone();
    let handler_waiting = waiting_before_terminal.clone();
    node_b
        .set_job_relay_stream_handler(Some(Arc::new(move |peer, open, mut controls, frames| {
            let release = handler_release.clone();
            let waiting = handler_waiting.clone();
            Box::pin(async move {
                assert_eq!(peer, a_peer);
                frames
                    .send(JobRelayStreamFrame {
                        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                        job_id: open.job_id,
                        sequence: 0,
                        kind: JobRelayStreamFrameKind::Accepted,
                    })
                    .await
                    .unwrap();
                frames
                    .send(JobRelayStreamFrame {
                        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                        job_id: open.job_id,
                        sequence: 1,
                        kind: JobRelayStreamFrameKind::Event {
                            payload: b"first".to_vec(),
                            terminal: false,
                        },
                    })
                    .await
                    .unwrap();
                waiting.store(true, std::sync::atomic::Ordering::Release);
                let _permit = release.acquire().await.expect("test gate remains open");
                frames
                    .send(JobRelayStreamFrame {
                        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                        job_id: open.job_id,
                        sequence: 2,
                        kind: JobRelayStreamFrameKind::Event {
                            payload: b"final".to_vec(),
                            terminal: true,
                        },
                    })
                    .await
                    .unwrap();
                frames
                    .send(JobRelayStreamFrame {
                        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                        job_id: open.job_id,
                        sequence: 3,
                        kind: JobRelayStreamFrameKind::Receipt {
                            payload: b"signed-receipt".to_vec(),
                        },
                    })
                    .await
                    .unwrap();
                let _ = controls.recv().await;
            })
        })))
        .unwrap();

    let job_id = [21; 32];
    // That the minimum idle timeout never bounds negotiation itself is
    // covered against a genuinely stalled peer in
    // `stalled_peer_negotiation_does_not_block_streams_to_healthy_peers`.
    let mut stream = node_a
        .open_job_relay_stream(
            b_peer,
            JobRelayStreamOpen {
                schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                job_id,
                payload: b"signed-manifest".to_vec(),
                deadline_unix_ms: unix_time_ms() + 5_000,
                idle_timeout_ms: crate::protocol::JOB_RELAY_STREAM_MIN_IDLE_TIMEOUT_MS,
            },
        )
        .await
        .expect("open live relay stream");

    assert!(matches!(
        stream.next_frame().await.unwrap().unwrap().kind,
        JobRelayStreamFrameKind::Accepted
    ));
    assert!(matches!(
        stream.next_frame().await.unwrap().unwrap().kind,
        JobRelayStreamFrameKind::Event {
            terminal: false,
            ..
        }
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !waiting_before_terminal.load(std::sync::atomic::Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("server reaches deterministic pre-terminal gate");
    assert_eq!(terminal_release.available_permits(), 0);
    terminal_release.add_permits(1);
    assert!(matches!(
        stream.next_frame().await.unwrap().unwrap().kind,
        JobRelayStreamFrameKind::Event { terminal: true, .. }
    ));
    assert!(matches!(
        stream.next_frame().await.unwrap().unwrap().kind,
        JobRelayStreamFrameKind::Receipt { .. }
    ));
    stream.acknowledge_receipt().await.unwrap();

    node_b
        .set_job_relay_stream_handler(Some(Arc::new(move |_peer, open, mut controls, frames| {
            Box::pin(async move {
                frames
                    .send(JobRelayStreamFrame {
                        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                        job_id: open.job_id,
                        sequence: 0,
                        kind: JobRelayStreamFrameKind::Accepted,
                    })
                    .await
                    .unwrap();
                let control = controls.recv().await.expect("cancel control");
                assert!(matches!(
                    control.kind,
                    JobRelayStreamControlKind::Cancel { .. }
                ));
                frames
                    .send(JobRelayStreamFrame {
                        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                        job_id: open.job_id,
                        sequence: 1,
                        kind: JobRelayStreamFrameKind::Failed {
                            reason: "cancelled".to_string(),
                        },
                    })
                    .await
                    .unwrap();
            })
        })))
        .unwrap();

    let mut cancelled = node_a
        .open_job_relay_stream(
            b_peer,
            JobRelayStreamOpen {
                schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                job_id: [22; 32],
                payload: b"signed-manifest".to_vec(),
                deadline_unix_ms: unix_time_ms() + 5_000,
                idle_timeout_ms: 1_000,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        cancelled.next_frame().await.unwrap().unwrap().kind,
        JobRelayStreamFrameKind::Accepted
    ));
    cancelled.cancel("test cancellation").await.unwrap();
    assert!(matches!(
        cancelled.next_frame().await.unwrap().unwrap().kind,
        JobRelayStreamFrameKind::Failed { .. }
    ));

    let (cancel_seen_tx, cancel_seen_rx) = oneshot::channel();
    let cancel_seen_tx = Arc::new(std::sync::Mutex::new(Some(cancel_seen_tx)));
    node_b
        .set_job_relay_stream_handler(Some(Arc::new({
            let cancel_seen_tx = cancel_seen_tx.clone();
            move |_peer, open, mut controls, frames| {
                let cancel_seen_tx = cancel_seen_tx.clone();
                Box::pin(async move {
                    frames
                        .send(JobRelayStreamFrame {
                            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                            job_id: open.job_id,
                            sequence: 0,
                            kind: JobRelayStreamFrameKind::Accepted,
                        })
                        .await
                        .unwrap();
                    let control = controls.recv().await.expect("idle cancel control");
                    assert!(matches!(
                        control.kind,
                        JobRelayStreamControlKind::Cancel { .. }
                    ));
                    if let Some(tx) = cancel_seen_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                })
            }
        })))
        .unwrap();

    let mut silent_after_acceptance = node_a
        .open_job_relay_stream(
            b_peer,
            JobRelayStreamOpen {
                schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                job_id: [23; 32],
                payload: b"signed-manifest".to_vec(),
                deadline_unix_ms: unix_time_ms() + 5_000,
                idle_timeout_ms: 250,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        silent_after_acceptance
            .next_frame()
            .await
            .unwrap()
            .unwrap()
            .kind,
        JobRelayStreamFrameKind::Accepted
    ));
    let liveness_failure =
        tokio::time::timeout(Duration::from_secs(2), silent_after_acceptance.next_frame())
            .await
            .expect("silence after Accepted must terminate deterministically");
    // Either endpoint may reach its idle deadline first. The requester
    // reports a transport error, while the serving peer sends a validated
    // Failed frame. Both paths must terminate without successful output.
    if let Some(Ok(frame)) = liveness_failure {
        assert!(matches!(
            frame.kind,
            JobRelayStreamFrameKind::Failed { ref reason }
                if reason == "live relay idle timeout reached"
        ));
        assert!(
            tokio::time::timeout(Duration::from_secs(2), silent_after_acceptance.next_frame(),)
                .await
                .expect("failed peer stream must close")
                .is_none()
        );
    }
    tokio::time::timeout(Duration::from_secs(2), cancel_seen_rx)
        .await
        .expect("server handler receives cancellation and releases resources")
        .expect("cancel signal sender remains live");
}

/// A4: outbound stream negotiation must not be serialized across peers. A
/// peer whose transport handshake stalls (here: a TCP listener that accepts
/// and never speaks) must not delay opening a stream to a healthy peer.
#[tokio::test]
async fn stalled_peer_negotiation_does_not_block_streams_to_healthy_peers() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let node_a = Arc::new(Discovery::new(DiscoveryConfig::default()).expect("node A"));
    let node_b = Discovery::new(DiscoveryConfig::default()).expect("node B");
    let b_peer = *node_b.local_peer_id();

    node_b
        .listen("/ip4/127.0.0.1/tcp/0")
        .await
        .expect("node B listen");
    let mut b_addr = loopback_dial_addr(&node_b).await;
    b_addr.push(libp2p::multiaddr::Protocol::P2p(b_peer));
    node_a
        .dial_peer(&b_addr.to_string())
        .await
        .expect("node A dials node B");
    wait_for_peer_path(&node_a, b_peer, &[ReachabilityPath::Direct]).await;
    node_b
        .set_job_relay_stream_handler(Some(Arc::new(move |_peer, open, _controls, frames| {
            Box::pin(async move {
                let _ = frames
                    .send(JobRelayStreamFrame {
                        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                        job_id: open.job_id,
                        sequence: 0,
                        kind: JobRelayStreamFrameKind::Accepted,
                    })
                    .await;
            })
        })))
        .unwrap();

    // A "dead" peer: TCP connects, but the security handshake never answers.
    let blackhole = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind blackhole");
    let blackhole_port = blackhole.local_addr().unwrap().port();
    let held = tokio::spawn(async move {
        let mut sockets = Vec::new();
        while let Ok((socket, _)) = blackhole.accept().await {
            sockets.push(socket);
        }
    });
    let dead_peer = PeerId::random();
    node_a
        .dial_peer(&format!(
            "/ip4/127.0.0.1/tcp/{blackhole_port}/p2p/{dead_peer}"
        ))
        .await
        .expect("dial starts");

    let open = |job_id: [u8; 32]| JobRelayStreamOpen {
        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
        job_id,
        payload: b"signed-manifest".to_vec(),
        deadline_unix_ms: unix_time_ms() + 6_000,
        idle_timeout_ms: crate::protocol::JOB_RELAY_STREAM_MIN_IDLE_TIMEOUT_MS,
    };
    let stalled_node = node_a.clone();
    let stalled = tokio::spawn(async move {
        stalled_node
            .open_job_relay_stream(dead_peer, open([31; 32]))
            .await
    });
    let stalled_blob_node = node_a.clone();
    let stalled_blob = tokio::spawn(async move {
        let mut request = blob_request([33; 32], 0, b"stalled".to_vec());
        request.idle_timeout_ms = crate::protocol::BLOB_STREAM_MIN_IDLE_TIMEOUT_MS;
        stalled_blob_node.open_blob_stream(dead_peer, request).await
    });
    // Let the stalled negotiations get in first. Both use the minimum idle
    // timeout, so still being pending here also proves the idle budget does
    // not bound negotiation (that is the total deadline's job).
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !stalled.is_finished() && !stalled_blob.is_finished(),
        "precondition: negotiation with the dead peer must still be pending"
    );

    let healthy = tokio::time::timeout(
        Duration::from_secs(2),
        node_a.open_job_relay_stream(b_peer, open([32; 32])),
    )
    .await
    .expect("a stalled peer must not hold up negotiation with a healthy peer")
    .expect("healthy stream opens");
    drop(healthy);

    assert!(
        !stalled.is_finished(),
        "the healthy open completed while the dead peer was still negotiating"
    );
    stalled.abort();
    stalled_blob.abort();
    held.abort();
}

// ---------------------------------------------------------------------------
// /phase/shard-rpc/1.0.0 — authorized opaque byte tunnel over real swarms.
// ---------------------------------------------------------------------------

/// Two real swarms over loopback TCP (Noise + yamux), `requester` dialled
/// into `server`.
async fn connected_shard_rpc_pair() -> (Arc<Discovery>, Arc<Discovery>) {
    let requester = Arc::new(Discovery::new(DiscoveryConfig::default()).expect("requester"));
    let server = Arc::new(Discovery::new(DiscoveryConfig::default()).expect("server"));
    let server_peer = *server.local_peer_id();
    server
        .listen("/ip4/127.0.0.1/tcp/0")
        .await
        .expect("server listen");
    let mut server_addr = loopback_dial_addr(&server).await;
    server_addr.push(Protocol::P2p(server_peer));
    requester
        .dial_peer(&server_addr.to_string())
        .await
        .expect("requester dials server");
    wait_for_peer_path(&requester, server_peer, &[ReachabilityPath::Direct]).await;
    (requester, server)
}

#[tokio::test]
async fn pair_stream_closes_without_a_handler() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let (requester, server) = connected_shard_rpc_pair().await;
    let mut stream = requester
        .open_pair_stream(*server.local_peer_id(), Vec::new())
        .await
        .unwrap();
    let mut byte = [0_u8];
    let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut byte))
        .await
        .expect("unhandled stream should close promptly");
    assert_eq!(read.unwrap(), 0);
}

#[tokio::test]
async fn pair_stream_dials_seeded_address_and_exchanges_frames() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let requester = Discovery::new_with_reachability(
        DiscoveryConfig::default(),
        ReachabilityConfig {
            outbound_only: true,
            ..ReachabilityConfig::default()
        },
    )
    .unwrap();
    let server = Discovery::new(DiscoveryConfig::default()).unwrap();
    let requester_peer = *requester.local_peer_id();
    server
        .set_pair_handler(Some(Arc::new(move |peer, mut stream| {
            Box::pin(async move {
                assert_eq!(peer, requester_peer);
                let request = read_pair_frame(&mut stream).await.unwrap();
                assert_eq!(request, b"pairing request");
                write_pair_frame(&mut stream, b"pairing response")
                    .await
                    .unwrap();
                stream.close().await.unwrap();
            })
        })))
        .unwrap();
    server.listen("/ip4/127.0.0.1/tcp/0").await.unwrap();
    let address = loopback_dial_addr(&server).await;

    let mut stream = requester
        .open_pair_stream(*server.local_peer_id(), vec![address])
        .await
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(3), async {
        write_pair_frame(&mut stream, b"pairing request")
            .await
            .unwrap();
        read_pair_frame(&mut stream).await.unwrap()
    })
    .await
    .expect("framed exchange should complete promptly");
    assert_eq!(response, b"pairing response");
}

#[tokio::test]
async fn pair_stream_limit_drops_excess_and_timeout_releases_slots() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let (requester, server) = connected_shard_rpc_pair().await;
    let server_peer = *server.local_peer_id();
    let server_addrs = server.listen_addrs().await.unwrap();
    let other_peer = Discovery::new(DiscoveryConfig::default()).unwrap();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    server
        .set_pair_handler(Some(Arc::new(move |peer, mut stream| {
            let started_tx = started_tx.clone();
            Box::pin(async move {
                started_tx.send(peer).unwrap();
                let _ = read_pair_frame(&mut stream).await;
            })
        })))
        .unwrap();

    // One peer may hold at most MAX_INBOUND_PAIR_PER_PEER concurrent streams.
    let mut held = Vec::new();
    for _ in 0..MAX_INBOUND_PAIR_PER_PEER {
        held.push(
            requester
                .open_pair_stream(server_peer, Vec::new())
                .await
                .unwrap(),
        );
        let admitted = tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(admitted, *requester.local_peer_id());
    }
    let mut excess = requester
        .open_pair_stream(server_peer, Vec::new())
        .await
        .unwrap();
    let mut byte = [0_u8];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), excess.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(started_rx.try_recv().is_err());

    // A second distinct peer is NOT starved while peer 1 holds its per-peer cap.
    let other_stream = other_peer
        .open_pair_stream(server_peer, server_addrs)
        .await
        .unwrap();
    let admitted_other = tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(admitted_other, *other_peer.local_peer_id());
    held.push(other_stream);

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(PAIR_STREAM_TIMEOUT_SECS)).await;
    tokio::time::resume();
    for mut stream in held {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), stream.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
    let _stream = requester
        .open_pair_stream(server_peer, Vec::new())
        .await
        .unwrap();
    let recovered = tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered, *requester.local_peer_id());
}

fn shard_rpc_open(session: u8, idle_timeout_ms: u64, max_session_ms: u64) -> ShardRpcOpen {
    ShardRpcOpen {
        schema_version: crate::protocol::SHARD_RPC_SCHEMA_VERSION,
        session_id: [session; 32],
        idle_timeout_ms,
        max_session_ms,
    }
}

/// Server handler that admits every caller onto a fresh in-memory duplex and
/// hands the far end of that duplex (plus the authenticated caller) to the
/// test, so the test plays the server-side local endpoint.
fn duplex_shard_rpc_handler(
    revoked: Option<Arc<tokio::sync::Notify>>,
) -> (
    ShardRpcHandler,
    mpsc::UnboundedReceiver<(PeerId, ShardRpcOpen, tokio::io::DuplexStream)>,
) {
    let (admitted_tx, admitted_rx) = mpsc::unbounded_channel();
    let handler = ShardRpcHandler::new(move |peer, open| {
        let admitted_tx = admitted_tx.clone();
        let revoked = revoked.clone();
        async move {
            let (endpoint_io, test_io) = tokio::io::duplex(256 * 1024);
            admitted_tx
                .send((peer, open, test_io))
                .expect("test keeps the admission channel open");
            let endpoint = ShardRpcLocalEndpoint::new(endpoint_io);
            ShardRpcAdmission::Accept(match revoked {
                Some(revoked) => endpoint.with_revocation(async move { revoked.notified().await }),
                None => endpoint,
            })
        }
    });
    (handler, admitted_rx)
}

fn pseudo_random_bytes(len: usize, seed: u32) -> Vec<u8> {
    let mut state = seed.max(1);
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state & 0xff) as u8
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leased_rpc_never_falls_back_to_unleased_handler() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let (requester, server) = connected_shard_rpc_pair().await;
    let peer = *server.local_peer_id();
    let (text, mut raw) = duplex_shard_rpc_handler(None);
    server.set_shard_rpc_handler(Some(text)).unwrap();
    let open = shard_rpc_open(55, 30_000, 60_000);
    assert!(requester
        .open_shard_rpc_leased_tunnel(peer, open.clone())
        .await
        .is_err());
    assert!(raw.try_recv().is_err());
    let token = open.session_id;
    let (accepted, mut admission) = duplex_shard_rpc_handler(None);
    server
        .set_shard_rpc_leased_handler(Some(ShardRpcHandler::new(move |peer, open| {
            let accepted = accepted.clone();
            async move {
                if open.session_id != token {
                    return ShardRpcAdmission::reject("invalid lease");
                }
                accepted.admit(peer, open).await
            }
        })))
        .unwrap();
    assert!(requester
        .open_shard_rpc_leased_tunnel(peer, shard_rpc_open(56, 30_000, 60_000))
        .await
        .is_err());
    let tunnel = requester
        .open_shard_rpc_leased_tunnel(peer, open)
        .await
        .unwrap();
    let (_, admitted, _io) = admission.recv().await.unwrap();
    assert_eq!(admitted.session_id, token);
    assert!(raw.try_recv().is_err());
    drop(tunnel);
    server.set_shard_rpc_leased_handler(None).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shard_rpc_tunnel_carries_bidirectional_bytes_between_real_peers() {
    let _loopback_test = acquire_loopback_test_gate().await;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let (requester, server) = connected_shard_rpc_pair().await;
    let requester_peer = *requester.local_peer_id();
    let server_peer = *server.local_peer_id();
    let (handler, mut admitted) = duplex_shard_rpc_handler(None);
    server.set_shard_rpc_handler(Some(handler)).unwrap();

    let open = shard_rpc_open(1, 30_000, 60_000);
    let tunnel = requester
        .open_shard_rpc_tunnel(server_peer, open.clone())
        .await
        .expect("enrolled requester is admitted");
    assert_eq!(tunnel.peer(), server_peer);
    assert_eq!(tunnel.session_id(), open.session_id);
    let (caller, admitted_open, mut server_side) = admitted.recv().await.expect("admission");
    assert_eq!(
        caller, requester_peer,
        "handler sees the authenticated PeerId"
    );
    assert_eq!(admitted_open, open);

    let (splice_io, mut requester_side) = tokio::io::duplex(256 * 1024);
    let requester_session = tokio::spawn(tunnel.splice(splice_io, None));

    // Multi-MiB in both directions at once proves streaming with backpressure
    // (neither duplex nor the yamux window can hold the whole payload).
    let upload = pseudo_random_bytes(3 * 1024 * 1024 + 17, 0x5eed);
    let download = pseudo_random_bytes(2 * 1024 * 1024 + 5, 0xfeed);
    let (upload_len, download_len) = (upload.len(), download.len());
    let (mut requester_read, mut requester_write) = tokio::io::split(requester_side);
    let (mut server_read, mut server_write) = tokio::io::split(server_side);
    let expected_upload = upload.clone();
    let expected_download = download.clone();
    let (sent_up, sent_down, got_up, got_down) =
        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(
                async move {
                    requester_write.write_all(&upload).await.unwrap();
                    requester_write
                },
                async move {
                    server_write.write_all(&download).await.unwrap();
                    server_write
                },
                async move {
                    let mut got = vec![0_u8; upload_len];
                    server_read.read_exact(&mut got).await.unwrap();
                    (server_read, got)
                },
                async move {
                    let mut got = vec![0_u8; download_len];
                    requester_read.read_exact(&mut got).await.unwrap();
                    (requester_read, got)
                },
            )
        })
        .await
        .expect("bidirectional transfer completes");
    assert!(
        got_up.1 == expected_upload,
        "requester -> server bytes arrive intact and in order"
    );
    assert!(
        got_down.1 == expected_download,
        "server -> requester bytes arrive intact and in order"
    );

    // Small request/response round trips after the bulk transfer.
    requester_side = got_down.0.unsplit(sent_up);
    server_side = got_up.0.unsplit(sent_down);
    for round in 0_u8..8 {
        requester_side.write_all(&[round; 9]).await.unwrap();
        let mut request = [0_u8; 9];
        server_side.read_exact(&mut request).await.unwrap();
        assert_eq!(request, [round; 9]);
        server_side.write_all(&[round ^ 0xff; 3]).await.unwrap();
        let mut response = [0_u8; 3];
        requester_side.read_exact(&mut response).await.unwrap();
        assert_eq!(response, [round ^ 0xff; 3]);
    }

    // Closing the requester's local endpoint half-closes the tunnel: the
    // server-side endpoint sees EOF, then closes in turn, ending both sessions.
    requester_side.shutdown().await.unwrap();
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), server_side.read_to_end(&mut rest))
        .await
        .expect("server endpoint observes EOF")
        .unwrap();
    assert!(rest.is_empty());
    drop(server_side);
    let report = tokio::time::timeout(Duration::from_secs(5), requester_session)
        .await
        .expect("requester session ends")
        .unwrap();
    assert_eq!(report.end, ShardRpcSessionEnd::LocalClosed, "{report:?}");
    assert_eq!(report.bytes_to_remote, upload_len as u64 + 8 * 9);
    assert_eq!(report.bytes_from_remote, download_len as u64 + 8 * 3);
    assert_eq!(report.error, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shard_rpc_tunnel_fails_closed_without_handler_or_on_rejection() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let (requester, server) = connected_shard_rpc_pair().await;
    let server_peer = *server.local_peer_id();

    // No handler installed: the stream is dropped before any handshake, so
    // no tunnel can ever be established.
    let error = requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(2, 30_000, 60_000))
        .await
        .expect_err("no handler means no tunnel");
    assert!(
        error.to_string().contains("shard rpc"),
        "unexpected error: {error:#}"
    );

    // A refusing handler: the requester gets the bounded reason and no bytes
    // ever reach a local endpoint.
    let handler = ShardRpcHandler::new(|_peer, _open| async {
        ShardRpcAdmission::reject("caller is not enrolled")
    });
    server.set_shard_rpc_handler(Some(handler)).unwrap();
    let error = requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(3, 30_000, 60_000))
        .await
        .expect_err("rejected caller gets no tunnel");
    assert!(
        error.to_string().contains("rejected")
            && error.to_string().contains("caller is not enrolled"),
        "unexpected error: {error:#}"
    );

    // Out-of-bounds limits are refused locally, before any stream is opened.
    let error = requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(4, 0, 60_000))
        .await
        .expect_err("invalid idle bound");
    assert!(error.to_string().contains("idle timeout"), "{error:#}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shard_rpc_revocation_and_handler_withdrawal_drop_active_sessions() {
    let _loopback_test = acquire_loopback_test_gate().await;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let (requester, server) = connected_shard_rpc_pair().await;
    let server_peer = *server.local_peer_id();
    let revoke = Arc::new(tokio::sync::Notify::new());
    let (handler, mut admitted) = duplex_shard_rpc_handler(Some(revoke.clone()));
    server.set_shard_rpc_handler(Some(handler)).unwrap();

    // 1. The admitting handler's revocation signal fires mid-session.
    let tunnel = requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(5, 30_000, 60_000))
        .await
        .unwrap();
    let (_, _, mut server_side) = admitted.recv().await.unwrap();
    let (splice_io, mut requester_side) = tokio::io::duplex(64 * 1024);
    let session = tokio::spawn(tunnel.splice(splice_io, None));
    requester_side.write_all(b"ping").await.unwrap();
    let mut ping = [0_u8; 4];
    server_side.read_exact(&mut ping).await.unwrap();
    assert_eq!(&ping, b"ping");

    revoke.notify_waiters();
    // The server-side endpoint is closed and the requester's endpoint sees
    // EOF; a real local endpoint then closes, which ends the session at once.
    let mut server_rest = Vec::new();
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        server_side.read_to_end(&mut server_rest),
    )
    .await
    .expect("server endpoint is closed on revocation");
    let mut rest = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        requester_side.read_to_end(&mut rest),
    )
    .await
    .expect("requester endpoint observes the end of the tunnel")
    .unwrap();
    assert!(rest.is_empty());
    drop(requester_side);
    let report = tokio::time::timeout(Duration::from_secs(5), session)
        .await
        .expect("revocation tears the requester session down promptly")
        .unwrap();
    assert_eq!(report.end, ShardRpcSessionEnd::RemoteClosed, "{report:?}");
    assert_eq!(report.bytes_to_remote, 4);

    // 2. Withdrawing the handler revokes every session it admitted, and new
    //    tunnels are refused.
    let tunnel = requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(6, 30_000, 60_000))
        .await
        .unwrap();
    let (_, _, _server_side) = admitted.recv().await.unwrap();
    let (splice_io, _requester_side) = tokio::io::duplex(64 * 1024);
    let session = tokio::spawn(tunnel.splice(splice_io, None));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!session.is_finished(), "precondition: session is live");
    server.set_shard_rpc_handler(None).unwrap();
    // Even if the local endpoint never closes, the half-close linger bounds
    // how long the remote teardown takes to end this session.
    let report = tokio::time::timeout(Duration::from_secs(5), session)
        .await
        .expect("handler withdrawal ends the session")
        .unwrap();
    assert_eq!(report.end, ShardRpcSessionEnd::RemoteClosed, "{report:?}");
    assert!(requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(7, 30_000, 60_000))
        .await
        .is_err());

    // 3. A requester-side revocation ends the session from that end too.
    let (handler, mut admitted) = duplex_shard_rpc_handler(None);
    server.set_shard_rpc_handler(Some(handler)).unwrap();
    let tunnel = requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(8, 30_000, 60_000))
        .await
        .unwrap();
    let (_, _, mut server_side) = admitted.recv().await.unwrap();
    let local_revoke = Arc::new(tokio::sync::Notify::new());
    let waiter = local_revoke.clone();
    let (splice_io, _requester_side) = tokio::io::duplex(64 * 1024);
    let session = tokio::spawn(tunnel.splice(
        splice_io,
        Some(Box::pin(async move { waiter.notified().await })),
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    local_revoke.notify_waiters();
    let report = tokio::time::timeout(Duration::from_secs(5), session)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.end, ShardRpcSessionEnd::Revoked);
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), server_side.read_to_end(&mut rest))
        .await
        .expect("server endpoint sees the requester-side revocation")
        .unwrap();
}

/// `true` once `stream` reports EOF or an error within `within`.
async fn raw_stream_closed(stream: &mut libp2p::swarm::Stream, within: Duration) -> bool {
    let mut byte = [0_u8; 1];
    matches!(
        tokio::time::timeout(within, stream.read(&mut byte)).await,
        Ok(Ok(0)) | Ok(Err(_))
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shard_rpc_serving_side_enforces_bounds_without_requester_cooperation() {
    let _loopback_test = acquire_loopback_test_gate().await;
    use tokio::io::AsyncReadExt as _;

    let (requester, server) = connected_shard_rpc_pair().await;
    let server_peer = *server.local_peer_id();
    let (handler, mut admitted) = duplex_shard_rpc_handler(None);
    server.set_shard_rpc_handler(Some(handler)).unwrap();

    // Idle bound. The requester takes the raw substream and never runs a
    // splice (so it enforces nothing): the server alone must reap the silent
    // tunnel, closing both its local endpoint and the substream.
    let idle_ms = crate::protocol::SHARD_RPC_MIN_IDLE_TIMEOUT_MS;
    let tunnel = requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(9, idle_ms, 60_000))
        .await
        .unwrap();
    let mut raw = tunnel.stream;
    let (_, _, mut server_side) = admitted.recv().await.unwrap();
    let started = tokio::time::Instant::now();
    let mut sink = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), server_side.read_to_end(&mut sink))
        .await
        .expect("server reaps the idle tunnel's local endpoint")
        .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(idle_ms - 50));
    assert!(
        raw_stream_closed(&mut raw, Duration::from_secs(5)).await,
        "server closes the idle substream"
    );

    // Session bound. The raw requester keeps the tunnel busy; the server must
    // still end it at the lifetime bound.
    let session_ms = crate::protocol::SHARD_RPC_MIN_SESSION_MS;
    let tunnel = requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(10, 30_000, session_ms))
        .await
        .unwrap();
    let raw = tunnel.stream;
    let (_, _, server_side) = admitted.recv().await.unwrap();
    let started = tokio::time::Instant::now();
    let drain = tokio::spawn(async move {
        let mut server_side = server_side;
        let mut sink = Vec::new();
        let _ = server_side.read_to_end(&mut sink).await;
        sink.len()
    });
    let chatter = tokio::spawn(async move {
        let mut raw = raw;
        while raw.write_all(b"busy").await.is_ok() && raw.flush().await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let drained = tokio::time::timeout(Duration::from_secs(5), drain)
        .await
        .expect("server ends a busy tunnel at its session bound")
        .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(session_ms - 50));
    assert!(
        drained > 0,
        "the tunnel was carrying traffic when it expired"
    );
    tokio::time::timeout(Duration::from_secs(5), chatter)
        .await
        .expect("requester writes fail once the server has ended the session")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shard_rpc_traffic_in_either_direction_postpones_the_idle_bound() {
    let _loopback_test = acquire_loopback_test_gate().await;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let (requester, server) = connected_shard_rpc_pair().await;
    let server_peer = *server.local_peer_id();
    let (handler, mut admitted) = duplex_shard_rpc_handler(None);
    server.set_shard_rpc_handler(Some(handler)).unwrap();
    let idle_ms = crate::protocol::SHARD_RPC_MIN_IDLE_TIMEOUT_MS;
    let tunnel = requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(11, idle_ms, 60_000))
        .await
        .unwrap();
    let (_, _, mut server_side) = admitted.recv().await.unwrap();
    let (splice_io, mut requester_side) = tokio::io::duplex(64 * 1024);
    let session = tokio::spawn(tunnel.splice(splice_io, None));

    // 2.5 idle bounds of steady traffic, alternating direction.
    let started = tokio::time::Instant::now();
    let mut round = 0_u8;
    while started.elapsed() < Duration::from_millis(idle_ms * 5 / 2) {
        let mut byte = [0_u8; 1];
        if round.is_multiple_of(2) {
            requester_side.write_all(&[round]).await.unwrap();
            server_side.read_exact(&mut byte).await.unwrap();
        } else {
            server_side.write_all(&[round]).await.unwrap();
            requester_side.read_exact(&mut byte).await.unwrap();
        }
        assert_eq!(byte[0], round);
        round = round.wrapping_add(1);
        tokio::time::sleep(Duration::from_millis(idle_ms / 4)).await;
    }
    assert!(
        !session.is_finished(),
        "an active tunnel must outlive its idle bound"
    );

    // Silence: now it is reaped.
    let report = tokio::time::timeout(Duration::from_secs(5), session)
        .await
        .expect("tunnel is reaped once traffic stops")
        .unwrap();
    assert!(
        matches!(
            report.end,
            ShardRpcSessionEnd::IdleTimeout | ShardRpcSessionEnd::RemoteClosed
        ),
        "{report:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shard_rpc_global_session_and_outbound_caps_fail_closed() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let (requester, server) = connected_shard_rpc_pair().await;
    let server_peer = *server.local_peer_id();
    let (handler, mut admitted) = duplex_shard_rpc_handler(None);
    server.set_shard_rpc_handler(Some(handler)).unwrap();

    // Global inbound session cap: other peers hold every session slot. The
    // caller is admitted by the handler but refused a session, and the
    // endpoint the handler produced is dropped.
    let held: Vec<_> = (0..MAX_INBOUND_SHARD_RPC_SESSIONS)
        .map(|_| {
            server
                .shard_rpc_sessions
                .try_acquire(PeerId::random())
                .expect("slot")
        })
        .collect();
    let refused = requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(12, 30_000, 60_000))
        .await
        .expect_err("no session slot left");
    assert!(
        refused.to_string().contains("session limit reached"),
        "{refused:#}"
    );
    let (_, _, mut orphan) = admitted.recv().await.unwrap();
    let mut rest = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        tokio::io::AsyncReadExt::read_to_end(&mut orphan, &mut rest),
    )
    .await
    .expect("refused endpoint is dropped")
    .unwrap();
    drop(held);
    requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(13, 30_000, 60_000))
        .await
        .expect("a freed slot admits the session");

    // Outbound cap: with every outbound slot taken, no stream is opened.
    let all = requester
        .outbound_shard_rpc_sessions
        .clone()
        .try_acquire_many_owned(MAX_OUTBOUND_SHARD_RPC_SESSIONS as u32)
        .expect("drain outbound slots");
    let error = requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(14, 30_000, 60_000))
        .await
        .expect_err("outbound cap");
    assert!(
        error
            .to_string()
            .contains("outbound shard rpc session limit"),
        "{error:#}"
    );
    drop(all);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shard_rpc_withdrawal_during_admission_and_peer_filter_fail_closed() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let (requester, server) = connected_shard_rpc_pair().await;
    let server_peer = *server.local_peer_id();

    // A handler that admits only after the test releases it; the handler is
    // withdrawn in between, so the admitted endpoint must not be used.
    let release = Arc::new(tokio::sync::Notify::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let (gate_release, gate_entered) = (release.clone(), entered.clone());
    server
        .set_shard_rpc_handler(Some(ShardRpcHandler::new(move |_peer, _open| {
            let (release, entered) = (gate_release.clone(), gate_entered.clone());
            async move {
                entered.notify_one();
                release.notified().await;
                ShardRpcAdmission::Accept(ShardRpcLocalEndpoint::new(tokio::io::duplex(1024).0))
            }
        })))
        .unwrap();
    let opening = {
        let requester = requester.clone();
        tokio::spawn(async move {
            requester
                .open_shard_rpc_tunnel(server_peer, shard_rpc_open(15, 30_000, 60_000))
                .await
        })
    };
    entered.notified().await;
    let (replacement, _replacement_admitted) = duplex_shard_rpc_handler(None);
    server.set_shard_rpc_handler(Some(replacement)).unwrap();
    release.notify_one();
    let error = opening
        .await
        .unwrap()
        .expect_err("withdrawn handler's admission must not stand");
    assert!(
        error.to_string().contains("withdrawn during admission"),
        "{error:#}"
    );

    // Peer filter: a filtered peer is dropped before anything is read, so the
    // admission callback never runs and nothing is revealed.
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = calls.clone();
    let requester_peer = *requester.local_peer_id();
    server
        .set_shard_rpc_handler(Some(
            ShardRpcHandler::new(move |_peer, _open| {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { ShardRpcAdmission::reject("unreachable") }
            })
            .with_peer_filter(move |peer| *peer != requester_peer),
        ))
        .unwrap();
    let error = requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(16, 30_000, 60_000))
        .await
        .expect_err("filtered peer gets no tunnel");
    assert!(
        !error.to_string().contains("unreachable"),
        "filtered peers never reach admission: {error:#}"
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shard_rpc_inbound_sessions_are_bounded_per_peer() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let (requester, server) = connected_shard_rpc_pair().await;
    let server_peer = *server.local_peer_id();
    let (handler, mut admitted) = duplex_shard_rpc_handler(None);
    server.set_shard_rpc_handler(Some(handler)).unwrap();

    let mut sessions = Vec::new();
    for index in 0..MAX_INBOUND_SHARD_RPC_SESSIONS_PER_PEER {
        let tunnel = requester
            .open_shard_rpc_tunnel(
                server_peer,
                shard_rpc_open(20 + index as u8, 30_000, 60_000),
            )
            .await
            .unwrap_or_else(|error| panic!("session {index} within the cap: {error:#}"));
        let (_, _, server_side) = admitted.recv().await.unwrap();
        let (splice_io, requester_side) = tokio::io::duplex(1024);
        sessions.push((
            tokio::spawn(tunnel.splice(splice_io, None)),
            requester_side,
            server_side,
        ));
    }
    let over_cap = requester
        .open_shard_rpc_tunnel(server_peer, shard_rpc_open(99, 30_000, 60_000))
        .await;
    assert!(
        over_cap.is_err(),
        "the per-peer inbound cap admits no extra session"
    );

    // Releasing one session frees exactly one slot.
    let (session, requester_side, server_side) = sessions.pop().unwrap();
    drop(requester_side);
    drop(server_side);
    tokio::time::timeout(Duration::from_secs(5), session)
        .await
        .expect("released session ends")
        .unwrap();
    let mut reopened = None;
    for _ in 0..50 {
        match requester
            .open_shard_rpc_tunnel(server_peer, shard_rpc_open(98, 30_000, 60_000))
            .await
        {
            Ok(tunnel) => {
                reopened = Some(tunnel);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    assert!(reopened.is_some(), "a freed slot admits a new session");
    for (session, _, _) in sessions {
        session.abort();
    }
}

/// `phase-net` stays a workload-neutral substrate: no inference-backend or
/// model-format names in its non-test sources, and unsafe code stays denied.
#[test]
fn phase_net_sources_stay_workload_neutral_and_deny_unsafe_code() {
    let sources = [
        ("lib.rs", include_str!("../lib.rs")),
        ("peer.rs", include_str!("../peer.rs")),
        ("protocol.rs", include_str!("../protocol.rs")),
        ("discovery/mod.rs", include_str!("mod.rs")),
    ];
    // Assembled at runtime so this file does not itself contain the needles.
    let forbidden: Vec<String> = [["lla", "ma"], ["gg", "ml"], ["ml", "x"], ["gg", "uf"]]
        .iter()
        .map(|parts| parts.concat())
        .collect();
    for (name, source) in sources {
        let lowered = source.to_ascii_lowercase();
        for needle in &forbidden {
            assert!(
                !lowered.contains(needle.as_str()),
                "phase-net/src/{name} names workload backend {needle:?}"
            );
        }
    }
    assert!(
        include_str!("../lib.rs").contains("#![deny(unsafe_code)]"),
        "phase-net must keep #![deny(unsafe_code)]"
    );
}

#[test]
fn wan_kademlia_rejects_local_ip_ranges_and_local_dns_names() {
    for addr in [
        "/ip4/127.1.2.3/tcp/443",
        "/ip4/10.1.2.3/tcp/443",
        "/ip4/172.16.1.2/tcp/443",
        "/ip4/172.31.1.2/tcp/443",
        "/ip4/192.168.1.2/tcp/443",
        "/ip4/169.254.1.2/tcp/443",
        "/ip4/100.64.1.2/tcp/443",
        "/ip4/100.127.1.2/tcp/443",
        "/ip6/::1/tcp/443",
        "/ip6/fe80::42/tcp/443",
        "/ip6/fc00::42/tcp/443",
        "/ip6/fd00::42/udp/443/quic-v1",
        "/ip6/::ffff:192.168.1.2/tcp/443",
        "/dns4/localhost/tcp/443",
        "/dns4/host.local/tcp/443",
        "/dns4/HOST.INTERNAL./tcp/443",
        "/dns/host.lan/tcp/443",
        "/dns4/host.home.arpa/tcp/443",
        "/dns6/host.localhost/tcp/443",
        "/dns/home.arpa/tcp/443",
        "/ip4/0.1.2.3/tcp/443",
        "/ip4/192.0.2.1/tcp/443",
        "/ip4/198.18.0.1/tcp/443",
        "/ip4/198.19.255.254/tcp/443",
        "/ip4/198.51.100.1/tcp/443",
        "/ip4/203.0.113.1/tcp/443",
        "/ip4/240.0.0.1/tcp/443",
        "/ip6/2001:db8:ffff::1/tcp/443",
        "/ip6/::ffff:192.0.2.1/tcp/443",
        "/dns4/203.0.113.1/tcp/443",
    ] {
        let addr = addr.parse().unwrap();
        assert!(!is_kademlia_routable_addr(&addr, false), "{addr}");
        assert!(is_kademlia_routable_addr(&addr, true), "{addr}");
    }
    for addr in [
        "/ip4/0.0.0.0/tcp/443",
        "/ip4/224.0.0.1/tcp/443",
        "/ip4/255.255.255.255/tcp/443",
        "/ip6/::/tcp/443",
        "/ip6/ff02::1/tcp/443",
        "/ip6/::ffff:0.0.0.0/tcp/443",
    ] {
        let addr = addr.parse().unwrap();
        assert!(!is_kademlia_routable_addr(&addr, false), "{addr}");
        assert!(!is_kademlia_routable_addr(&addr, true), "{addr}");
    }
}

#[test]
fn wan_kademlia_accepts_public_ips_and_checks_the_outer_relay_hop() {
    for addr in [
        "/ip4/8.8.8.8/tcp/443",
        "/ip6/2606:4700::1111/udp/443/quic-v1",
        "/ip4/172.32.0.1/tcp/443",
        "/ip4/100.128.0.1/tcp/443",
        "/dns4/relay.example/tcp/443",
        "/dns4/internal.example.net/tcp/443",
        "/dns4/host.notlan/tcp/443",
    ] {
        assert!(
            is_kademlia_routable_addr(&addr.parse().unwrap(), false),
            "{addr}"
        );
    }
    let relay = PeerId::random();
    let target = PeerId::random();
    for (host, public) in [
        ("/ip4/8.8.8.8", true),
        ("/ip4/10.0.0.2", false),
        ("/ip6/2606:4700::1111", true),
        ("/ip6/fd00::42", false),
    ] {
        let addr = format!("{host}/tcp/443/p2p/{relay}/p2p-circuit/p2p/{target}")
            .parse()
            .unwrap();
        assert_eq!(is_kademlia_routable_addr(&addr, false), public, "{addr}");
        assert!(is_kademlia_routable_addr(&addr, true), "{addr}");
    }
}

async fn inspect_kademlia<T: Send + 'static>(
    discovery: &Discovery,
    inspect: impl FnOnce(&mut Driver) -> T + Send + 'static,
) -> T {
    let (tx, rx) = oneshot::channel();
    assert!(discovery
        .cmd_tx
        .send(Command::InspectDriver(Box::new(move |driver| {
            let result = inspect(driver);
            let _ = tx.send(result);
        })))
        .await
        .is_ok());
    rx.await.expect("discovery driver returned the inspection")
}

fn kademlia_peer_addresses(driver: &mut Driver, peer: PeerId) -> Vec<Multiaddr> {
    driver
        .swarm
        .behaviour_mut()
        .kademlia
        .kbuckets()
        .find_map(|bucket| {
            bucket.iter().find_map(|entry| {
                (*entry.node.key.preimage() == peer)
                    .then(|| entry.node.value.iter().cloned().collect())
            })
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn wildcard_listener_preserves_private_bootstrap_route() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let seed = Discovery::new(DiscoveryConfig::default()).unwrap();
    seed.listen("/ip4/127.0.0.1/tcp/0").await.unwrap();
    let peer = *seed.local_peer_id();
    let address = loopback_dial_addr(&seed).await.with_p2p(peer).unwrap();
    let discovery = Discovery::new(DiscoveryConfig {
        bootstrap_peers: vec![address.to_string()],
        ..DiscoveryConfig::default()
    })
    .unwrap();
    discovery.listen("/ip4/0.0.0.0/tcp/0").await.unwrap();

    let (allow_local, addresses) = inspect_kademlia(&discovery, move |driver| {
        assert!(
            driver.direct_listeners.is_empty(),
            "wildcard binds are neutral"
        );
        (
            driver.allow_local_kademlia_addresses(),
            kademlia_peer_addresses(driver, peer),
        )
    })
    .await;
    assert!(allow_local);
    assert!(addresses.contains(&address), "{addresses:?}");
}

#[tokio::test]
async fn wildcard_node_keeps_only_first_hand_lan_routes_in_wan_kademlia() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let discovery = Discovery::new(DiscoveryConfig::default()).unwrap();
    discovery.listen("/ip4/0.0.0.0/tcp/0").await.unwrap();

    inspect_kademlia(&discovery, |driver| {
        assert!(!driver.allow_local_kademlia_addresses());
        let key = Keypair::generate_ed25519().public();
        let peer = key.to_peer_id();
        let local: Multiaddr = "/ip4/192.168.8.2/tcp/443".parse().unwrap();
        let local_route = local.clone().with_p2p(peer).unwrap();
        let public: Multiaddr = "/ip4/8.8.8.8/tcp/443".parse().unwrap();
        let public_route = public.clone().with_p2p(peer).unwrap();
        driver.handle_mdns_event(mdns::Event::Discovered(vec![(peer, local.clone())]));
        driver.handle_identify_event(identify::Event::Received {
            peer_id: peer,
            connection_id: ConnectionId::new_unchecked(1),
            info: identify::Info {
                public_key: key,
                protocol_version: String::new(),
                agent_version: String::new(),
                listen_addrs: vec![
                    "/ip4/192.168.9.9/tcp/443".parse().unwrap(),
                    "/ip4/100.64.1.2/tcp/443".parse().unwrap(),
                    public,
                ],
                protocols: Vec::new(),
                observed_addr: "/ip4/127.0.0.1/tcp/1234".parse().unwrap(),
                signed_peer_record: None,
            },
        });
        driver.prune_local_kademlia_addresses();
        let addresses = kademlia_peer_addresses(driver, peer);
        assert_eq!(addresses.len(), 2, "{addresses:?}");
        assert!(addresses.contains(&local_route));
        assert!(addresses.contains(&public_route));

        driver.handle_mdns_event(mdns::Event::Expired(vec![(peer, local)]));
        assert_eq!(kademlia_peer_addresses(driver, peer), [public_route]);
    })
    .await;
}

#[tokio::test]
async fn nearby_mdns_peers_groups_routes_and_tracks_expiry() {
    let discovery = Discovery::new(DiscoveryConfig::default()).unwrap();
    assert!(discovery.mdns_enabled());
    let peer_a = PeerId::random();
    let peer_b = PeerId::random();
    let self_peer = *discovery.local_peer_id();
    let first: Multiaddr = "/ip4/192.168.8.2/tcp/443".parse().unwrap();
    let second: Multiaddr = "/ip4/192.168.8.3/tcp/443".parse().unwrap();
    let (first, second) = inspect_kademlia(&discovery, move |driver| {
        driver.handle_mdns_event(mdns::Event::Discovered(vec![
            (peer_a, second.clone()),
            (peer_b, first.clone()),
            (peer_a, first.clone()),
            (peer_a, first.clone()),
            (self_peer, second.clone()),
        ]));
        (first, second)
    })
    .await;

    let snapshot = discovery.nearby_mdns_peers().await.unwrap();
    assert!(!snapshot.iter().any(|peer| peer.peer_id == self_peer));
    let first_route = first.clone().with_p2p(peer_a).unwrap();
    let second_route = second.clone().with_p2p(peer_a).unwrap();
    assert_eq!(
        snapshot
            .iter()
            .find(|peer| peer.peer_id == peer_a)
            .unwrap()
            .addresses,
        [first_route, second_route.clone()]
    );
    assert_eq!(
        snapshot
            .iter()
            .find(|peer| peer.peer_id == peer_b)
            .unwrap()
            .addresses,
        [first.clone().with_p2p(peer_b).unwrap()]
    );

    inspect_kademlia(&discovery, move |driver| {
        driver.handle_mdns_event(mdns::Event::Expired(vec![(peer_a, first)]));
    })
    .await;
    let snapshot = discovery.nearby_mdns_peers().await.unwrap();
    assert_eq!(
        snapshot
            .iter()
            .find(|peer| peer.peer_id == peer_a)
            .unwrap()
            .addresses,
        [second_route]
    );

    inspect_kademlia(&discovery, move |driver| {
        driver.handle_mdns_event(mdns::Event::Expired(vec![(peer_a, second)]));
    })
    .await;
    let snapshot = discovery.nearby_mdns_peers().await.unwrap();
    assert!(!snapshot.iter().any(|peer| peer.peer_id == peer_a));
    assert!(snapshot.iter().any(|peer| peer.peer_id == peer_b));
}

#[tokio::test]
async fn nearby_mdns_peers_is_disabled_for_outbound_only_and_tor() {
    let tor = TorSocks5Config::new("127.0.0.1:9050".parse().unwrap());
    for tor_socks5 in [None, Some(tor)] {
        let discovery = Discovery::new_with_reachability(
            DiscoveryConfig::default(),
            ReachabilityConfig {
                outbound_only: true,
                tor_socks5,
                ..ReachabilityConfig::default()
            },
        )
        .unwrap();
        assert!(!discovery.mdns_enabled());
        assert!(discovery.nearby_mdns_peers().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn nearby_mdns_peers_is_disabled_when_mdns_enabled_is_false() {
    let discovery = Discovery::new_with_reachability(
        DiscoveryConfig::default(),
        ReachabilityConfig {
            mdns_enabled: false,
            ..ReachabilityConfig::default()
        },
    )
    .unwrap();
    assert!(!discovery.mdns_enabled());
    assert!(discovery.nearby_mdns_peers().await.unwrap().is_empty());
}

// --- Point-to-point capacity offers ---------------------------------------

/// Every `(authenticated caller, request)` a test responder saw.
type SeenCapacityOfferRequests = Arc<StdMutex<Vec<(PeerId, Vec<u8>)>>>;

/// A responder that records every authenticated caller and request, and
/// answers with `reply(request)`.
fn recording_capacity_offer_handler(
    reply: impl Fn(&[u8]) -> CapacityOfferReply + Send + Sync + 'static,
) -> (CapacityOfferHandler, SeenCapacityOfferRequests) {
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let recorded = seen.clone();
    let reply = Arc::new(reply);
    let handler = CapacityOfferHandler::new(move |peer, request: Vec<u8>| {
        let recorded = recorded.clone();
        let reply = reply.clone();
        async move {
            let answer = reply(&request);
            recorded.lock().unwrap().push((peer, request));
            answer
        }
    });
    (handler, seen)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capacity_offer_round_trips_point_to_point_with_the_authenticated_peer() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let (requester, server) = connected_shard_rpc_pair().await;
    let (handler, seen) =
        recording_capacity_offer_handler(|request| CapacityOfferReply::Offer(request.repeat(2)));
    server.set_capacity_offer_handler(Some(handler)).unwrap();

    let reply = requester
        .request_capacity_offer(*server.local_peer_id(), b"nonce-1".to_vec())
        .await
        .expect("offer exchange");
    assert_eq!(reply, CapacityOfferReply::Offer(b"nonce-1nonce-1".to_vec()));
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        [(*requester.local_peer_id(), b"nonce-1".to_vec())],
        "the responder sees the Noise-authenticated PeerId and the exact request"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capacity_offers_are_dropped_before_reading_for_unaccepted_peers() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let (requester, server) = connected_shard_rpc_pair().await;
    let server_peer = *server.local_peer_id();

    // No responder installed: the stream is dropped unread.
    assert!(requester
        .request_capacity_offer(server_peer, b"hello".to_vec())
        .await
        .is_err());

    let (handler, seen) =
        recording_capacity_offer_handler(|_| CapacityOfferReply::Offer(b"secret".to_vec()));
    server
        .set_capacity_offer_handler(Some(handler.with_peer_filter(|_| false)))
        .unwrap();
    let error = requester
        .request_capacity_offer(server_peer, b"hello".to_vec())
        .await
        .expect_err("a filtered peer gets no answer");
    assert!(!error.to_string().contains("secret"));
    assert!(
        seen.lock().unwrap().is_empty(),
        "the responder never runs for a filtered peer"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capacity_offer_sizes_are_bounded_in_both_directions() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let (requester, server) = connected_shard_rpc_pair().await;
    let server_peer = *server.local_peer_id();

    // An oversized request never leaves the requester.
    let error = requester
        .request_capacity_offer(server_peer, vec![7; CAPACITY_OFFER_MAX_REQUEST_BYTES + 1])
        .await
        .expect_err("oversized request");
    assert!(error.to_string().contains("request size"), "{error}");
    assert!(requester
        .request_capacity_offer(server_peer, Vec::new())
        .await
        .is_err());

    // An oversized offer is replaced by a refusal on the serving side.
    let (handler, seen) = recording_capacity_offer_handler(|_| {
        CapacityOfferReply::Offer(vec![1; CAPACITY_OFFER_MAX_PAYLOAD_BYTES + 1])
    });
    server.set_capacity_offer_handler(Some(handler)).unwrap();
    let reply = requester
        .request_capacity_offer(server_peer, b"x".to_vec())
        .await
        .expect("refusal frame");
    assert_eq!(
        reply,
        CapacityOfferReply::Refused("capacity offer exceeds its size limit".to_string())
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_capacity_offer_responder_times_out_into_a_refusal() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let (requester, server) = connected_shard_rpc_pair().await;
    server
        .set_capacity_offer_handler(Some(CapacityOfferHandler::new(|_, _| async {
            std::future::pending::<CapacityOfferReply>().await
        })))
        .unwrap();
    let started = std::time::Instant::now();
    let reply = requester
        .request_capacity_offer(*server.local_peer_id(), b"x".to_vec())
        .await
        .expect("refusal frame");
    assert_eq!(
        reply,
        CapacityOfferReply::Refused("capacity offer timed out".to_string())
    );
    assert!(started.elapsed() < CAPACITY_OFFER_REQUEST_TIMEOUT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capacity_offers_are_rate_limited_per_peer() {
    let _loopback_test = acquire_loopback_test_gate().await;
    let (requester, server) = connected_shard_rpc_pair().await;
    let (handler, seen) =
        recording_capacity_offer_handler(|_| CapacityOfferReply::Offer(b"ok".to_vec()));
    server.set_capacity_offer_handler(Some(handler)).unwrap();
    let server_peer = *server.local_peer_id();

    assert_eq!(
        requester
            .request_capacity_offer(server_peer, b"first".to_vec())
            .await
            .unwrap(),
        CapacityOfferReply::Offer(b"ok".to_vec())
    );
    assert_eq!(
        requester
            .request_capacity_offer(server_peer, b"second".to_vec())
            .await
            .unwrap(),
        CapacityOfferReply::Refused(CAPACITY_OFFER_RATE_LIMITED_REASON.to_string())
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "a rate-limited request never reaches the responder"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_malformed_capacity_offer_frame_costs_the_same_rate_budget() {
    use futures::{AsyncReadExt as _, AsyncWriteExt as _};

    let _loopback_test = acquire_loopback_test_gate().await;
    let (requester, server) = connected_shard_rpc_pair().await;
    let (handler, seen) =
        recording_capacity_offer_handler(|_| CapacityOfferReply::Offer(b"ok".to_vec()));
    server.set_capacity_offer_handler(Some(handler)).unwrap();
    let server_peer = *server.local_peer_id();

    // A frame that never decodes, sent on a raw stream.
    let mut control = requester.job_relay_stream_control.clone();
    let mut raw = control
        .open_stream(server_peer, StreamProtocol::new(CAPACITY_OFFER_PROTOCOL))
        .await
        .unwrap();
    raw.write_all(&[0xff; 16]).await.unwrap();
    raw.flush().await.unwrap();
    // The server gives up on it and closes the stream.
    let mut sink = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), raw.read_to_end(&mut sink)).await;

    assert_eq!(
        requester
            .request_capacity_offer(server_peer, b"valid".to_vec())
            .await
            .unwrap(),
        CapacityOfferReply::Refused(CAPACITY_OFFER_RATE_LIMITED_REASON.to_string()),
        "the malformed frame already used this interval's budget"
    );
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn capacity_offer_rate_limiter_is_per_peer_and_bounded() {
    let limiter = CapacityOfferRateLimiter::new(Duration::from_secs(60));
    let first = PeerId::random();
    assert!(limiter.allow(first));
    assert!(!limiter.allow(first));
    assert!(
        limiter.allow(PeerId::random()),
        "other peers are unaffected"
    );
    // The table never grows past its bound with live entries.
    for _ in 0..MAX_CAPACITY_OFFER_RATE_ENTRIES {
        limiter.allow(PeerId::random());
    }
    assert!(limiter.last_served.lock().unwrap().len() <= MAX_CAPACITY_OFFER_RATE_ENTRIES);
}

#[test]
fn capacity_offer_frames_validate_schema_and_bounds() {
    use crate::protocol::{
        CapacityOfferError, CapacityOfferRequestFrame, CapacityOfferResponseFrame,
        CAPACITY_OFFER_MAX_REASON_BYTES, CAPACITY_OFFER_SCHEMA_VERSION,
    };
    assert!(CapacityOfferRequestFrame::new(b"n".to_vec())
        .validate()
        .is_ok());
    let mut future = CapacityOfferRequestFrame::new(b"n".to_vec());
    future.schema_version = CAPACITY_OFFER_SCHEMA_VERSION + 1;
    assert!(matches!(
        future.validate(),
        Err(CapacityOfferError::UnsupportedSchema { .. })
    ));
    assert!(CapacityOfferResponseFrame::offer(Vec::new())
        .validate()
        .is_err());
    let long = CapacityOfferResponseFrame::refused("é".repeat(CAPACITY_OFFER_MAX_REASON_BYTES));
    assert!(
        long.validate().is_ok(),
        "reasons are clamped on a char boundary"
    );
    assert!(CapacityOfferResponseFrame::refused("").validate().is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tor_socks5_swarm_connects_over_onion3_through_proxy_and_fails_closed() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let _loopback_test = acquire_loopback_test_gate().await;

    // 1. Spin up a real phase-net server listening on loopback TCP.
    let server = Discovery::new(DiscoveryConfig::default()).expect("server discovery");
    server.listen("/ip4/127.0.0.1/tcp/0").await.unwrap();
    let (handler, seen_requests) =
        recording_capacity_offer_handler(|payload| CapacityOfferReply::Offer(payload.to_vec()));
    server.set_capacity_offer_handler(Some(handler)).unwrap();
    let server_peer = *server.local_peer_id();
    let server_addr = loopback_dial_addr(&server).await;
    let server_port = server_addr
        .iter()
        .find_map(|p| match p {
            Protocol::Tcp(port) => Some(port),
            _ => None,
        })
        .expect("server TCP port");

    // 2. Spin up an in-process forwarding SOCKS5 proxy supporting RFC 1928 +
    // RFC 1929 (IsolateSOCKSAuth) that maps `.onion` CONNECT targets to the
    // local server TCP port, recording every target & credential seen.
    let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    type ObservedSocksTarget = (String, u16, String, String);
    let proxy_connections = Arc::new(AtomicUsize::new(0));
    let observed_targets: Arc<Mutex<Vec<ObservedSocksTarget>>> = Arc::new(Mutex::new(Vec::new()));
    let proxy_conns_bg = Arc::clone(&proxy_connections);
    let observed_bg = Arc::clone(&observed_targets);
    let proxy_task = tokio::spawn(async move {
        while let Ok((mut client, _)) = proxy_listener.accept().await {
            let proxy_conns_bg = Arc::clone(&proxy_conns_bg);
            let observed_bg = Arc::clone(&observed_bg);
            tokio::spawn(async move {
                proxy_conns_bg.fetch_add(1, Ordering::SeqCst);
                let mut hdr = [0u8; 2];
                if client.read_exact(&mut hdr).await.is_err() || hdr[0] != 0x05 {
                    return;
                }
                let mut methods = vec![0u8; hdr[1] as usize];
                if client.read_exact(&mut methods).await.is_err() {
                    return;
                }
                // Require RFC 1929 Username/Password (IsolateSOCKSAuth).
                if !methods.contains(&0x02) {
                    let _ = client.write_all(&[0x05, 0xff]).await;
                    return;
                }
                if client.write_all(&[0x05, 0x02]).await.is_err() {
                    return;
                }
                let mut auth_hdr = [0u8; 2];
                if client.read_exact(&mut auth_hdr).await.is_err() || auth_hdr[0] != 0x01 {
                    return;
                }
                let mut user = vec![0u8; auth_hdr[1] as usize];
                if client.read_exact(&mut user).await.is_err() {
                    return;
                }
                let mut plen = [0u8; 1];
                if client.read_exact(&mut plen).await.is_err() {
                    return;
                }
                let mut pass = vec![0u8; plen[0] as usize];
                if client.read_exact(&mut pass).await.is_err() {
                    return;
                }
                if client.write_all(&[0x01, 0x00]).await.is_err() {
                    return;
                }

                // Read CONNECT request (ATYP = 0x03 domain for `.onion`).
                let mut req = [0u8; 4];
                if client.read_exact(&mut req).await.is_err()
                    || req[0] != 0x05
                    || req[1] != 0x01
                    || req[3] != 0x03
                {
                    let _ = client
                        .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return;
                }
                let mut dlen = [0u8; 1];
                if client.read_exact(&mut dlen).await.is_err() {
                    return;
                }
                let mut domain = vec![0u8; dlen[0] as usize];
                if client.read_exact(&mut domain).await.is_err() {
                    return;
                }
                let mut port_bytes = [0u8; 2];
                if client.read_exact(&mut port_bytes).await.is_err() {
                    return;
                }
                let port = u16::from_be_bytes(port_bytes);
                let host = String::from_utf8_lossy(&domain).to_string();
                observed_bg.lock().unwrap().push((
                    host.clone(),
                    port,
                    String::from_utf8_lossy(&user).to_string(),
                    String::from_utf8_lossy(&pass).to_string(),
                ));

                if !host.ends_with(".onion") {
                    let _ = client
                        .write_all(&[0x05, 0x02, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return;
                }
                let Ok(mut upstream) =
                    tokio::net::TcpStream::connect(("127.0.0.1", server_port)).await
                else {
                    let _ = client
                        .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return;
                };
                if client
                    .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });

    // 3. Spin up a production fail-closed Tor SOCKS5 Discovery client
    //    (zero private-target test exemptions!).
    let tor_reachability = ReachabilityConfig {
        outbound_only: true,
        tor_socks5: Some(TorSocks5Config::new(proxy_addr)),
        ..ReachabilityConfig::default()
    };
    let client = Discovery::new_with_reachability(DiscoveryConfig::default(), tor_reachability)
        .expect("tor socks5 discovery");

    let snap = client.reachability_snapshot().await.unwrap();
    assert!(snap.tor_socks5_active);
    assert!(snap.outbound_only);

    // Fail-closed assertions: no listen, no external addr, no LAN/loopback, no QUIC.
    assert!(client.listen("/ip4/127.0.0.1/tcp/0").await.is_err());
    assert!(client
        .add_external_address("/ip4/198.51.100.1/tcp/4001".parse().unwrap())
        .await
        .is_err());
    assert!(client
        .dial_peer(&format!(
            "/ip4/127.0.0.1/tcp/{server_port}/p2p/{server_peer}"
        ))
        .await
        .is_err());
    assert!(client
        .dial_peer("/ip4/192.168.1.50/tcp/4001")
        .await
        .is_err());
    assert!(client
        .dial_peer("/ip4/1.1.1.1/udp/4001/quic-v1")
        .await
        .is_err());
    assert_eq!(
        proxy_connections.load(Ordering::SeqCst),
        0,
        "blocked targets must fail before opening a SOCKS5 connection"
    );

    // 4. Dial the server via a real v3 `/onion3/<56-char>:<port>/p2p/<peer>`
    //    multiaddr and run a full Noise+Yamux Phase protocol RPC round-trip!
    let onion_id = "vww6ybal4bd7szmgncyruucpgfkqahzddi37ktceo3ah7ngmcopnpyyd";
    let onion_addr = format!("/onion3/{onion_id}:{server_port}/p2p/{server_peer}");
    client.dial_peer(&onion_addr).await.unwrap();
    wait_for_peer_path(&client, server_peer, &[ReachabilityPath::Direct]).await;

    let reply = client
        .request_capacity_offer(server_peer, b"tor-onion-hello".to_vec())
        .await
        .unwrap();
    assert_eq!(
        reply,
        CapacityOfferReply::Offer(b"tor-onion-hello".to_vec())
    );
    assert_eq!(seen_requests.lock().unwrap().len(), 1);
    assert!(proxy_connections.load(Ordering::SeqCst) >= 1);

    let targets = observed_targets.lock().unwrap().clone();
    assert!(
        targets.iter().any(|(host, port, user, pass)| {
            host == &format!("{onion_id}.onion")
                && *port == server_port
                && user.starts_with("phase-")
                && !pass.is_empty()
        }),
        "expected SOCKS5 proxy to observe .onion domain + IsolateSOCKSAuth, got {targets:?}"
    );

    proxy_task.abort();
}

#[tokio::test]
async fn remote_put_record_cannot_overwrite_locally_published_record() {
    let lan_only = ReachabilityConfig {
        relay_client: false,
        dcutr: false,
        autonat_client: false,
        rendezvous_client: false,
        ..ReachabilityConfig::default()
    };

    let publisher =
        Discovery::new_with_reachability(DiscoveryConfig::default(), lan_only.clone()).unwrap();

    publisher.listen("/ip4/127.0.0.1/tcp/0").await.unwrap();

    let mut publisher_addrs = Vec::new();
    for _ in 0..40 {
        publisher_addrs = publisher.listen_addrs().await.unwrap();
        if !publisher_addrs.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let publisher_peer = *publisher.local_peer_id();
    let publisher_addr = publisher_addrs[0]
        .clone()
        .with(Protocol::P2p(publisher_peer));

    let own_key = b"/phase/stable/x86_64/manifest".to_vec();
    let own_value =
        b"{\"manifest_url\":\"http://127.0.0.1:18080/stable/x86_64/boot.json\"}".to_vec();
    publisher
        .publish_kad_record(own_key.clone(), own_value.clone())
        .await
        .unwrap();

    let remote = Discovery::new_with_reachability(
        DiscoveryConfig {
            bootstrap_peers: vec![publisher_addr.to_string()],
            ..DiscoveryConfig::default()
        },
        lan_only,
    )
    .unwrap();
    remote.listen("/ip4/127.0.0.1/tcp/0").await.unwrap();
    wait_for_peer_path(&remote, publisher_peer, &[ReachabilityPath::Direct]).await;

    // Send real wire Kademlia PUT_VALUE RPCs directly to `publisher`:
    // 1. A competing write for `own_key` with a short finite TTL must be
    //    ignored so it can neither replace `own_value` nor attach an expiry.
    // 2. A non-conflicting write for `other_key` must still be stored.
    let stale_value = b"{\"manifest_url\":\"http://127.0.0.1:9999/stale.json\"}".to_vec();
    let other_key = b"/phase/testing/x86_64/manifest".to_vec();
    let other_value =
        b"{\"manifest_url\":\"http://127.0.0.1:18081/testing/x86_64/boot.json\"}".to_vec();
    inspect_kademlia(&remote, {
        let own_key = own_key.clone();
        let other_key = other_key.clone();
        let other_value = other_value.clone();
        move |driver| {
            let kad = &mut driver.swarm.behaviour_mut().kademlia;
            let mut competing =
                libp2p::kad::Record::new(libp2p::kad::RecordKey::new(&own_key), stale_value);
            competing.expires = Some(std::time::Instant::now() + Duration::from_secs(60));
            kad.put_record_to(
                competing,
                std::iter::once(publisher_peer),
                libp2p::kad::Quorum::One,
            );
            let unrelated =
                libp2p::kad::Record::new(libp2p::kad::RecordKey::new(&other_key), other_value);
            kad.put_record_to(
                unrelated,
                std::iter::once(publisher_peer),
                libp2p::kad::Quorum::One,
            );
        }
    })
    .await;

    // Wait until the unrelated key arrives on `publisher`, proving inbound
    // Kademlia PutRecord requests from `remote` have been processed.
    let mut replicated = false;
    for _ in 0..40 {
        let seen = inspect_kademlia(&publisher, {
            let other_key = other_key.clone();
            let other_value = other_value.clone();
            move |driver| {
                let key = libp2p::kad::RecordKey::new(&other_key);
                driver
                    .swarm
                    .behaviour_mut()
                    .kademlia
                    .store_mut()
                    .get(&key)
                    .is_some_and(|rec| rec.value == other_value)
            }
        })
        .await;
        if seen {
            replicated = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        replicated,
        "non-conflicting remote PutRecord should still be stored on peer"
    );

    let (stored_value, stored_publisher, stored_expires) = inspect_kademlia(&publisher, {
        let own_key = own_key.clone();
        move |driver| {
            let key = libp2p::kad::RecordKey::new(&own_key);
            let rec = driver
                .swarm
                .behaviour_mut()
                .kademlia
                .store_mut()
                .get(&key)
                .expect("locally published record must remain in store")
                .into_owned();
            (rec.value, rec.publisher, rec.expires)
        }
    })
    .await;
    assert_eq!(stored_value, own_value);
    assert_eq!(stored_publisher, Some(publisher_peer));
    assert!(
        stored_expires.is_none(),
        "remote PutRecord must not attach an expiry to a locally published record"
    );

    remote.shutdown().await;
    publisher.shutdown().await;
}
