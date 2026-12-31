// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::echo::EchoWorker;
use crate::policy::{PolicyConfig, PolicyState};
use crate::registry::{DhtTransport, ModelCapabilities, ModelCid, ModelRegistry};
use crate::reputation::OperatorOverride;
use anyhow::Result;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex as StdMutex;

/// In-memory DHT mock identical in spirit to the one in `registry.rs`.
/// Used here to exercise `Router::route` without spinning up libp2p.
#[derive(Default)]
struct MockDht {
    store: StdMutex<HashMap<Vec<u8>, Vec<Vec<u8>>>>,
    catalog_providers: Vec<PeerId>,
    record_reads: StdMutex<Vec<Vec<u8>>>,
}
#[async_trait]
impl DhtTransport for MockDht {
    async fn put_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<()> {
        self.store
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .push(value);
        Ok(())
    }
    async fn get_record(&self, key: Vec<u8>) -> Result<Vec<Vec<u8>>> {
        self.record_reads.lock().unwrap().push(key.clone());
        Ok(self
            .store
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .unwrap_or_default())
    }
    async fn start_providing_key(&self, _key: Vec<u8>) -> Result<()> {
        if self.catalog_providers.is_empty() {
            return Err(crate::registry::ProviderDiscoveryUnsupported.into());
        }
        Ok(())
    }
    async fn get_provider_peers(&self, _key: Vec<u8>) -> Result<Vec<PeerId>> {
        Ok(self.catalog_providers.clone())
    }
}

#[tokio::test]
async fn public_cid_and_alias_selection_never_query_persistent_model_keys() {
    use crate::node_config::{NodeConfig, NodeConfigStore};

    let identity = NodeIdentity::generate();
    let transport = Arc::new(MockDht::default());
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport.clone()));
    let public_identity = NodeIdentity::generate();
    let public_peer = peer_id_of(&public_identity);
    let public = ModelRegistry::new(public_identity, transport.clone());
    public.set_dht_publish_enabled(false);
    let public_only = sample_caps("public-only", 41);
    let shared = sample_caps("shared", 42);
    let missing_cid = ModelCid([43; 32]);
    // A model advertised under a 64-hex *alias* cannot satisfy a request
    // for somebody else's immutable content CID.
    let hex_alias = sample_caps(&missing_cid.to_hex(), 44);
    for caps in [&public_only, &shared, &hex_alias] {
        public.advertise_loaded(caps.clone()).await.unwrap();
    }
    assert!(public
        .publish_public_catalog(&NodeConfig {
            public_donate_enabled: true,
            approved_provide_models: vec![
                public_only.model_id.clone(),
                shared.model_id.clone(),
                hex_alias.model_id.clone(),
            ],
            ..Default::default()
        })
        .await
        .unwrap());
    registry
        .refresh_public_pool_peers(
            PeerId::random(),
            vec![phase_net::discovery::RendezvousPeer {
                namespace: phase_net::discovery::PUBLIC_POOL_NAMESPACE.into(),
                peer_id: public_peer,
                addresses: vec!["/ip4/127.0.0.1/tcp/12345".parse().unwrap()],
                ttl_seconds: 120,
            }],
        )
        .await;

    let trusted_identity = NodeIdentity::generate();
    let trusted_peer = peer_id_of(&trusted_identity);
    let trusted_ad =
        crate::registry::SignedModelAdvertisement::sign(shared.clone(), &trusted_identity).unwrap();
    transport
        .put_record(shared.model_cid.dht_key(), trusted_ad.encode().unwrap())
        .await
        .unwrap();
    // Load an already verified trusted peer into the private cache before
    // public routing becomes active; no new query should be necessary.
    assert_eq!(
        registry
            .find_peers_for_model(&shared.model_cid)
            .await
            .unwrap()[0]
            .0,
        trusted_peer
    );
    let temp = tempfile::tempdir().unwrap();
    let evidence = Arc::new(
        EvidenceRuntime::open(temp.path().join("evidence.log"), peer_id_of(&identity)).unwrap(),
    );
    evidence
        .set_operator_override(
            trusted_peer,
            OperatorOverride {
                pinned: true,
                blocked: false,
            },
        )
        .unwrap();
    let primary = discovery_for(&identity);
    let controller = Arc::new(EphemeralPublicTransport::dedicated(
        *primary.local_peer_id(),
    ));
    controller.reconcile(true).await.unwrap();
    let config = NodeConfigStore::in_memory(NodeConfig {
        public_consume_enabled: true,
        ..Default::default()
    });
    let router = Router::new(
        None,
        registry.clone(),
        Arc::new(PolicyEngine::new_for_tests(
            PolicyConfig::default(),
            PolicyState::default(),
        )),
        identity,
        primary,
    )
    .with_evidence_runtime(evidence)
    .with_public_config(config)
    .with_public_transport(controller.clone());

    transport.record_reads.lock().unwrap().clear();
    for requested in [public_only.model_cid.to_hex(), "public-only:latest".into()] {
        let (decision, cid) = router.route_with_cid(&requested, false).await;
        assert!(matches!(decision.via, RouteVia::PublicPool { peer_id } if peer_id == public_peer));
        assert_eq!(cid, Some(public_only.model_cid));
        assert!(
            transport.record_reads.lock().unwrap().is_empty(),
            "public selection must not query persistent records for {requested}"
        );
        let ready = router
            .ready_chat_model(&requested, false, false)
            .await
            .unwrap();
        assert!(
            matches!(ready.decision.via, RouteVia::PublicPool { peer_id } if peer_id == public_peer)
        );
        assert_eq!(ready.caps.model_cid, public_only.model_cid);
        assert!(transport.record_reads.lock().unwrap().is_empty());
    }
    for requested in [shared.model_cid.to_hex(), "shared".into()] {
        let (decision, cid) = router.route_with_cid(&requested, false).await;
        assert!(matches!(decision.via, RouteVia::Peer { peer_id } if peer_id == trusted_peer));
        assert_eq!(cid, Some(shared.model_cid));
        assert!(transport.record_reads.lock().unwrap().is_empty());
        let ready = router
            .ready_chat_model(&requested, false, false)
            .await
            .unwrap();
        assert!(
            matches!(ready.decision.via, RouteVia::Peer { peer_id } if peer_id == trusted_peer)
        );
        assert_eq!(ready.caps.model_cid, shared.model_cid);
        assert!(transport.record_reads.lock().unwrap().is_empty());
    }
    let (decision, cid) = router.route_with_cid(&missing_cid.to_hex(), false).await;
    assert!(matches!(decision.via, RouteVia::Refused { .. }));
    assert!(cid.is_none());
    assert!(transport.record_reads.lock().unwrap().is_empty());
    let (_, cid) = router.route_public_only(&missing_cid.to_hex()).await;
    assert!(cid.is_none());
    controller.shutdown().await;
}

/// With the Public Pool on, a request that did not choose the pool still finds a
/// circle computer this one has not listed yet, when the pool offers the same model.
#[tokio::test]
async fn a_circle_model_the_pool_also_offers_is_found_without_a_cached_list() {
    use crate::node_config::{NodeConfig, NodeConfigStore};

    let circle_identity = NodeIdentity::generate();
    let circle_peer = peer_id_of(&circle_identity);
    let transport = Arc::new(MockDht {
        catalog_providers: vec![circle_peer],
        ..MockDht::default()
    });
    let shared = sample_caps("shared", 42);
    let circle = ModelRegistry::new(circle_identity, transport.clone());
    circle.advertise_loaded(shared.clone()).await.unwrap();

    let public_identity = NodeIdentity::generate();
    let public_peer = peer_id_of(&public_identity);
    let public = ModelRegistry::new(public_identity, transport.clone());
    public.set_dht_publish_enabled(false);
    public.advertise_loaded(shared.clone()).await.unwrap();
    assert!(public
        .publish_public_catalog(&NodeConfig {
            public_donate_enabled: true,
            approved_provide_models: vec![shared.model_id.clone()],
            ..Default::default()
        })
        .await
        .unwrap());

    for requested in [
        "shared",
        "shared:latest",
        &shared.model_cid.to_hex(),
        "auto",
    ] {
        for preflight in [false, true] {
            if requested == "auto" && !preflight {
                continue; // Virtual names are only resolved by the preflight.
            }
            let identity = NodeIdentity::generate();
            let registry = Arc::new(ModelRegistry::new(identity.clone(), transport.clone()));
            registry
                .refresh_public_pool_peers(
                    PeerId::random(),
                    vec![phase_net::discovery::RendezvousPeer {
                        namespace: phase_net::discovery::PUBLIC_POOL_NAMESPACE.into(),
                        peer_id: public_peer,
                        addresses: vec!["/ip4/127.0.0.1/tcp/12345".parse().unwrap()],
                        ttl_seconds: 120,
                    }],
                )
                .await;
            assert!(!registry.public_pool_offers().await.is_empty());
            let temp = tempfile::tempdir().unwrap();
            let evidence = Arc::new(
                EvidenceRuntime::open(temp.path().join("evidence.log"), peer_id_of(&identity))
                    .unwrap(),
            );
            evidence
                .set_operator_override(
                    circle_peer,
                    OperatorOverride {
                        pinned: true,
                        blocked: false,
                    },
                )
                .unwrap();
            let primary = discovery_for(&identity);
            let controller = Arc::new(EphemeralPublicTransport::dedicated(
                *primary.local_peer_id(),
            ));
            controller.reconcile(true).await.unwrap();
            let router = Router::new(
                None,
                registry,
                Arc::new(PolicyEngine::new_for_tests(
                    PolicyConfig::default(),
                    PolicyState::default(),
                )),
                identity,
                primary,
            )
            .with_evidence_runtime(evidence)
            .with_public_config(NodeConfigStore::in_memory(NodeConfig {
                public_consume_enabled: true,
                ..Default::default()
            }))
            .with_public_transport(controller.clone());

            transport.record_reads.lock().unwrap().clear();
            let (via, cid) = if preflight {
                let ready = router.ready_chat_model(requested, false, false).await;
                let ready = ready.unwrap_or_else(|| panic!("{requested}: nothing is ready"));
                (ready.decision.via, Some(ready.caps.model_cid))
            } else {
                let (decision, cid) = router.route_with_cid(requested, false).await;
                (decision.via, cid)
            };
            assert!(
                matches!(via, RouteVia::Peer { peer_id } if peer_id == circle_peer),
                "{requested}, preflight {preflight}: {via:?}"
            );
            assert_eq!(cid, Some(shared.model_cid));
            // Only the circle computer's general list was read, never this model's key.
            assert_eq!(
                *transport.record_reads.lock().unwrap(),
                [crate::registry::catalog_publisher_key(&circle_peer)],
                "{requested}, preflight {preflight}"
            );
            controller.shutdown().await;
        }
    }
}

#[tokio::test]
async fn requests_of_one_public_turn_stay_with_one_provider() {
    use crate::node_config::{NodeConfig, NodeConfigStore};

    let identity = NodeIdentity::generate();
    let transport = Arc::new(MockDht::default());
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport.clone()));
    let mut rendezvous = Vec::new();
    for port in [12345, 12346] {
        let provider_identity = NodeIdentity::generate();
        let peer_id = peer_id_of(&provider_identity);
        let provider = ModelRegistry::new(provider_identity, transport.clone());
        provider.set_dht_publish_enabled(false);
        let caps = sample_caps("shared", 42);
        provider.advertise_loaded(caps.clone()).await.unwrap();
        assert!(provider
            .publish_public_catalog(&NodeConfig {
                public_donate_enabled: true,
                approved_provide_models: vec![caps.model_id],
                ..Default::default()
            })
            .await
            .unwrap());
        rendezvous.push(phase_net::discovery::RendezvousPeer {
            namespace: phase_net::discovery::PUBLIC_POOL_NAMESPACE.into(),
            peer_id,
            addresses: vec![format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap()],
            ttl_seconds: 120,
        });
    }
    registry
        .refresh_public_pool_peers(PeerId::random(), rendezvous.clone())
        .await;
    let primary = discovery_for(&identity);
    let controller = Arc::new(EphemeralPublicTransport::dedicated(
        *primary.local_peer_id(),
    ));
    controller.reconcile(true).await.unwrap();
    let temp = tempfile::tempdir().unwrap();
    let evidence = Arc::new(
        EvidenceRuntime::open(temp.path().join("evidence.log"), peer_id_of(&identity)).unwrap(),
    );
    let router = Router::new(
        None,
        registry,
        Arc::new(PolicyEngine::new_for_tests(
            PolicyConfig::default(),
            PolicyState::default(),
        )),
        identity,
        primary,
    )
    .with_evidence_runtime(evidence)
    .with_public_config(NodeConfigStore::in_memory(NodeConfig {
        public_consume_enabled: true,
        ..Default::default()
    }))
    .with_public_transport(controller.clone());
    let route = |turn: Option<&'static str>, continues: bool| {
        let router = &router;
        async move {
            let decision = router.route_public_turn("shared", turn, continues).await.0;
            match decision.via {
                RouteVia::PublicPool { peer_id } => Some(peer_id),
                RouteVia::Refused { .. } => None,
                via => panic!("not a public route: {via:?}"),
            }
        }
    };

    let pick = |turn: Option<&'static str>| route(turn, false);

    let first = pick(Some("turn-1")).await.unwrap();
    // The first provider gets busy, so other requests now prefer the second.
    router.in_flight_by_peer.lock().unwrap().insert(first, 3);
    let other = pick(None).await.unwrap();
    assert_ne!(other, first);
    assert_eq!(pick(Some("turn-1")).await, Some(first));
    assert_eq!(pick(Some("turn-2")).await, Some(other));

    // Two first requests at once: the later one gets the earlier one's provider.
    assert_eq!(router.bind_public_turn("turn-1", other), Some(first));
    assert_eq!(router.public_turn_provider("turn-1"), Some(first));

    // A turn whose provider is gone is refused, never sent to the other one.
    let gone = PeerId::random();
    assert_eq!(router.bind_public_turn("turn-3", gone), Some(gone));
    assert_eq!(pick(Some("turn-3")).await, None);
    assert_eq!(pick(None).await, Some(other));

    // So is the next request of a turn that nothing here remembers.
    assert_eq!(route(Some("turn-1"), true).await, Some(first));
    assert_eq!(route(Some("turn-4"), true).await, None);
    assert_eq!(router.public_turn_provider("turn-4"), None);

    // Memory stays bounded, but never by forgetting a live turn: when it is
    // full a new turn is refused, and those under way keep their provider.
    for i in 0..MAX_TRACKED_PUBLIC_TURNS {
        router.bind_public_turn(&format!("filler-{i}"), other);
    }
    assert_eq!(
        router.public_turns.lock().unwrap().len(),
        MAX_TRACKED_PUBLIC_TURNS
    );
    assert_eq!(pick(Some("turn-5")).await, None);
    assert_eq!(route(Some("turn-1"), true).await, Some(first));
    assert_eq!(pick(None).await, Some(other));

    // Expired turns make room.
    if let Some(expired) =
        std::time::Instant::now().checked_sub(PUBLIC_TURN_TTL + Duration::from_secs(1))
    {
        let filler = router
            .public_turns
            .lock()
            .unwrap()
            .get_mut("filler-0")
            .map(|entry| {
                entry.1 = expired;
            });
        assert!(filler.is_some());
        assert_eq!(pick(Some("turn-5")).await, Some(other));
    }
    controller.shutdown().await;
}

fn sample_caps(model_id: &str, cid_byte: u8) -> ModelCapabilities {
    ModelCapabilities::now(
        model_id,
        ModelCid([cid_byte; 32]),
        "Q4_K_M",
        32_768,
        4,
        "llama.cpp",
    )
}

fn loaded_test_model_cid() -> String {
    ModelCid([1; 32]).to_hex()
}

/// Build a router with a local registry that knows about one model
/// (`qwen3-mini`) and an EchoWorker as the local backend. The
/// `phase_net` handle is unused on routing decisions when the model
/// is local — we can build a real `Discovery` for it but the unit
/// tests stay fast by side-stepping libp2p entirely. For these
/// tests we need *some* `Arc<Discovery>`; we use `Discovery::new`
/// with the default config but never actually drive any commands
/// across it (mDNS may fail in CI; routing decisions don't touch
/// the swarm).
async fn make_router_with_local_model() -> (Router, Arc<ModelRegistry>) {
    let identity = NodeIdentity::generate();
    let transport: Arc<dyn DhtTransport> = Arc::new(MockDht::default());
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport));
    registry
        .advertise_loaded(sample_caps("qwen3-mini", 1))
        .await
        .expect("advertise");

    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    let worker: Arc<dyn DynWorker> = Arc::new(EchoWorker::new());

    let phase_net = build_test_discovery();
    let router = Router::new(Some(worker), registry.clone(), policy, identity, phase_net);
    (router, registry)
}

/// Construct a Discovery handle that tests can hold without driving
/// any commands through it. mDNS may be denied in restricted CI
/// environments — fall back to a sentinel that we never actually
/// touch (routing decisions don't call into phase-net unless we
/// hit the peer-relay path).
fn build_test_discovery() -> Arc<Discovery> {
    match Discovery::new(phase_net::DiscoveryConfig::default()) {
        Ok(d) => Arc::new(d),
        Err(_) => {
            // Tests that only exercise `route()` don't touch the
            // swarm. Make a second attempt with no-op behaviour
            // disabled. If even this fails, the host environment
            // is unsuitable for tests that need a Discovery handle;
            // the tests assert on routing logic so we panic late.
            panic!("Discovery::new failed twice; libp2p stack unavailable in this env");
        }
    }
}

#[tokio::test]
async fn route_local_when_model_loaded_locally() {
    let (router, _registry) = make_router_with_local_model().await;
    let decision = router.route("qwen3-mini", false).await;
    assert!(
        matches!(decision.via, RouteVia::Local),
        "expected Local, got {:?}",
        decision.via
    );
    assert_eq!(decision.header_value().as_deref(), Some("local"));
}

#[tokio::test]
async fn latest_and_bare_aliases_select_the_exact_local_cid_before_discovery() {
    let identity = NodeIdentity::generate();
    let transport = Arc::new(MockDht::default());
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport.clone()));
    let remote = ModelRegistry::new(NodeIdentity::generate(), transport);
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    let router = Router::new(
        Some(Arc::new(EchoWorker::new())),
        registry.clone(),
        policy,
        identity,
        build_test_discovery(),
    )
    .with_remote_access(None, true);
    let tagged = sample_caps("local-tag:latest", 2);
    let bare = sample_caps("local-tag", 3);
    remote.advertise_loaded(bare.clone()).await.unwrap();
    registry.advertise_loaded(tagged.clone()).await.unwrap();
    registry
        .advertise_loaded(sample_caps("qwen3-mini", 1))
        .await
        .unwrap();

    for local_only in [true, false] {
        for (requested, cid) in [
            ("local-tag", tagged.model_cid),
            ("LOCAL-TAG:latest", tagged.model_cid),
            ("qwen3-mini:latest", ModelCid([1; 32])),
        ] {
            let (decision, selected) = router.route_with_cid(requested, local_only).await;
            assert!(matches!(decision.via, RouteVia::Local));
            assert_eq!(selected, Some(cid));
        }
    }

    registry.advertise_loaded(bare.clone()).await.unwrap();
    for (requested, cid) in [
        ("local-tag", bare.model_cid),
        ("local-tag:latest", tagged.model_cid),
    ] {
        let (decision, selected) = router.route_with_cid(requested, false).await;
        assert!(matches!(decision.via, RouteVia::Local));
        assert_eq!(selected, Some(cid));
    }
}

#[tokio::test(start_paused = true)]
async fn enrollment_allows_its_issuer_to_serve_the_consumers_requests() {
    let temp = tempfile::tempdir().unwrap();
    let consumer_identity = NodeIdentity::generate();
    let issuer_identity = NodeIdentity::generate();
    let issuer_peer = peer_id_of(&issuer_identity);
    let transport = Arc::new(MockDht {
        catalog_providers: vec![issuer_peer],
        ..MockDht::default()
    });
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    let consumer = ConsumerControl::open(
        consumer_identity.clone(),
        transport.clone(),
        policy.clone(),
        temp.path().join("consumer.json"),
        temp.path().join("consumer.token"),
    )
    .unwrap();
    let issuer = ConsumerControl::open(
        issuer_identity.clone(),
        transport.clone(),
        Arc::new(PolicyEngine::new_for_tests(
            PolicyConfig::default(),
            PolicyState::default(),
        )),
        temp.path().join("issuer.json"),
        temp.path().join("issuer.token"),
    )
    .unwrap();
    let issuer_registry = ModelRegistry::new(issuer_identity, transport.clone());
    let caps = sample_caps("auto", 4);
    issuer_registry
        .advertise_loaded(caps.clone())
        .await
        .unwrap();
    let registry = Arc::new(ModelRegistry::new(consumer_identity.clone(), transport));
    let mut router = Router::new(
        None,
        registry.clone(),
        policy,
        consumer_identity,
        build_test_discovery(),
    )
    .with_remote_access(Some(consumer.clone()), false);
    let cid = caps.model_cid.to_hex();
    assert!(matches!(
        router.route(&cid, false).await.via,
        RouteVia::Refused { .. }
    ));

    assert!(router
        .ready_chat_model("auto", false, false)
        .await
        .is_none());
    let invitation = issuer.create_invitation(900).await.unwrap();
    let server = issuer.spawn_server();
    let status = consumer.enroll(&invitation.invitation).await.unwrap();
    assert_eq!(status.state, "pending");
    tokio::time::timeout(Duration::from_secs(30), async {
        while consumer.enrollment_status().state != "authorized" {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .expect("issuer approves enrollment");
    server.abort();

    let decision = router.route(&cid, false).await;
    assert!(matches!(decision.via, RouteVia::Peer { peer_id } if peer_id == issuer_peer));
    assert!(decision.fallback_peers.is_empty());
    for alias in ["auto", "lucid"] {
        let ready = router.ready_chat_model(alias, false, false).await.unwrap();
        assert_eq!(ready.caps.model_id, "auto");
        assert!(matches!(ready.decision.via, RouteVia::Peer { peer_id } if peer_id == issuer_peer));
        assert!(router.ready_chat_model(alias, true, false).await.is_none());
    }

    registry
        .advertise_loaded(sample_caps("on-device", 7))
        .await
        .unwrap();
    router.local_worker = Some(Arc::new(EchoWorker::new()));
    for alias in ["auto", "lucid"] {
        let ready = router.ready_chat_model(alias, false, false).await.unwrap();
        assert_eq!(ready.caps.model_id, "on-device");
        assert!(matches!(ready.decision.via, RouteVia::Local));
    }
}

#[tokio::test]
async fn route_refused_when_local_only_and_model_not_local() {
    let (router, _registry) = make_router_with_local_model().await;
    let decision = router.route("qwen3-big", true).await;
    match &decision.via {
        RouteVia::Refused { reason } => {
            assert!(reason.contains("local-only"), "reason: {reason}");
        }
        other => panic!("expected Refused, got {:?}", other),
    }
    assert!(decision.header_value().is_none());
}

#[tokio::test]
async fn route_refused_when_policy_pauses() {
    let identity = NodeIdentity::generate();
    let transport: Arc<dyn DhtTransport> = Arc::new(MockDht::default());
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport));
    // Add the model locally so the only reason to refuse is policy.
    registry
        .advertise_loaded(sample_caps("qwen3-mini", 1))
        .await
        .unwrap();

    let config = PolicyConfig {
        manual_pause: true,
        ..PolicyConfig::default()
    };
    let policy = Arc::new(PolicyEngine::new_for_tests(config, PolicyState::default()));
    let worker: Arc<dyn DynWorker> = Arc::new(EchoWorker::new());
    let router = Router::new(
        Some(worker),
        registry,
        policy,
        identity,
        build_test_discovery(),
    );

    let decision = router.route("qwen3-mini", false).await;
    match &decision.via {
        RouteVia::Refused { reason } => {
            assert!(reason.contains("manual"), "reason: {reason}");
        }
        other => panic!("expected Refused, got {:?}", other),
    }
}

#[tokio::test]
async fn manual_pause_still_allows_client_mode_remote_peer_chat() {
    let identity = NodeIdentity::generate();
    let transport = Arc::new(MockDht::default());
    let foreign = NodeIdentity::generate();
    let foreign_caps = sample_caps("gemma-4-12b-it-qat-q4_0", 1);
    let cid = foreign_caps.model_cid;
    let ad = crate::registry::SignedModelAdvertisement::sign(foreign_caps, &foreign).unwrap();
    transport
        .store
        .lock()
        .unwrap()
        .entry(cid.dht_key())
        .or_default()
        .push(ad.encode().unwrap());

    let client_registry = Arc::new(ModelRegistry::new(identity.clone(), transport));
    let mut caps_for_name = sample_caps("gemma-4-12b-it-qat-q4_0", 1);
    caps_for_name.model_cid = cid;
    client_registry
        .advertise_loaded(caps_for_name)
        .await
        .unwrap();

    let config = PolicyConfig {
        manual_pause: true,
        ..PolicyConfig::default()
    };
    let policy = Arc::new(PolicyEngine::new_for_tests(config, PolicyState::default()));
    let router = Router::new(
        None,
        client_registry,
        policy,
        identity,
        build_test_discovery(),
    )
    .with_remote_access(None, true);

    let decision = router.route("gemma-4-12b-it-qat-q4_0", false).await;
    assert!(
        matches!(decision.via, RouteVia::Peer { .. }),
        "manual_pause must not block Client Mode remote peer chat; got {:?}",
        decision.via
    );
}

#[tokio::test]
async fn open_network_opt_in_allows_dht_advertisers_that_are_refused_by_default() {
    // Build a registry whose DHT mock contains a third-party
    // advertisement for "qwen3-big" but does NOT have the model
    // locally loaded. The router should pick the peer.
    let identity = NodeIdentity::generate();
    let transport = Arc::new(MockDht::default());

    // Pre-publish a foreign advertisement: a second identity signs
    // an advertisement for "qwen3-big" and we drop it into the mock
    // DHT under the right key.
    let foreign = NodeIdentity::generate();
    let foreign_caps = sample_caps("qwen3-big", 9);
    let cid = foreign_caps.model_cid;
    let ad = crate::registry::SignedModelAdvertisement::sign(foreign_caps, &foreign).unwrap();
    let bytes = ad.encode().unwrap();
    transport
        .store
        .lock()
        .unwrap()
        .entry(cid.dht_key())
        .or_default()
        .push(bytes);

    // But the LOCAL registry needs to know about *some* model with
    // id "qwen3-big" so the name→CID mapping resolves. The current
    // `find_peers_by_model_id` only resolves names through the local
    // loaded set (documented limitation in registry.rs). For this
    // test we load "qwen3-big" locally under the same CID so the
    // name resolves, and we explicitly DON'T configure a local
    // worker — that's what consume-only mode looks like.
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport.clone() as _));
    let mut caps_for_local = sample_caps("qwen3-big", 9);
    caps_for_local.model_cid = cid;
    registry.advertise_loaded(caps_for_local).await.unwrap();

    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    // No local worker — consume-only daemon. This forces the router
    // through the peer branch even though the registry knows about
    // the model.
    let router = Router::new(None, registry, policy, identity, build_test_discovery());
    let refused = router.route("qwen3-big", false).await;
    assert!(matches!(
        refused.via,
        RouteVia::Refused { reason } if reason.contains("no authorized peers")
    ));
    assert!(refused.fallback_peers.is_empty());

    let expected = peer_id_of(&foreign);
    let stale_decision = RouteDecision {
        local_only: false,
        via: RouteVia::Peer { peer_id: expected },
        model_id: "qwen3-big".to_string(),
        fallback_peers: Vec::new(),
        explanation: String::new(),
    };
    let job = inference_manifest(&foreign, &cid.to_hex(), Some(4));
    assert!(matches!(
        router.execute(&stale_decision, job).await,
        Err(RouterError::Refused { .. })
    ));

    let router = router.with_remote_access(None, true);
    let decision = router.route("qwen3-big", false).await;
    match &decision.via {
        RouteVia::Peer { peer_id } => {
            assert_eq!(*peer_id, expected);
            // Header value should be "peer:<short>".
            let hv = decision.header_value().unwrap();
            assert!(hv.starts_with("peer:"), "header: {hv}");
        }
        other => panic!("expected Peer, got {:?}", other),
    }
}

#[tokio::test]
async fn route_carries_fallback_peers() {
    // Multiple peers advertise the SAME model id (different signer
    // identities → different PeerIds). The router must pick the first as
    // primary and carry the rest as ranked fallbacks for relay failover.
    let identity = NodeIdentity::generate();
    let transport = Arc::new(MockDht::default());

    // Two foreign nodes both advertise "qwen3-big" under the same CID.
    let foreign_a = NodeIdentity::generate();
    let foreign_b = NodeIdentity::generate();
    let unapproved = NodeIdentity::generate();
    let caps = sample_caps("qwen3-big", 9);
    let cid = caps.model_cid;
    for foreign in [&foreign_a, &foreign_b, &unapproved] {
        let ad =
            crate::registry::SignedModelAdvertisement::sign(sample_caps("qwen3-big", 9), foreign)
                .unwrap();
        let bytes = ad.encode().unwrap();
        transport
            .store
            .lock()
            .unwrap()
            .entry(cid.dht_key())
            .or_default()
            .push(bytes);
    }

    // The local registry needs the name→CID mapping (resolved through the
    // loaded set, a documented registry.rs limitation), so load the model
    // locally under the same CID. No local worker → consume-only mode
    // forces the peer branch.
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport.clone() as _));
    let mut caps_for_local = sample_caps("qwen3-big", 9);
    caps_for_local.model_cid = cid;
    registry.advertise_loaded(caps_for_local).await.unwrap();

    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    let temp = tempfile::tempdir().unwrap();
    let evidence = Arc::new(
        EvidenceRuntime::open(temp.path().join("evidence.log"), peer_id_of(&identity)).unwrap(),
    );
    let approved = [peer_id_of(&foreign_a), peer_id_of(&foreign_b)];
    for peer in approved {
        evidence
            .set_operator_override(
                peer,
                OperatorOverride {
                    pinned: true,
                    blocked: false,
                },
            )
            .unwrap();
    }
    let router = Router::new(None, registry, policy, identity, build_test_discovery())
        .with_evidence_runtime(evidence.clone());

    let decision = router.route("qwen3-big", false).await;
    match &decision.via {
        RouteVia::Peer { peer_id } => {
            assert!(approved.contains(peer_id));
            assert_eq!(
                decision.fallback_peers,
                approved
                    .into_iter()
                    .filter(|id| id != peer_id)
                    .collect::<Vec<_>>()
            );
        }
        other => panic!("expected Peer, got {:?}", other),
    }
    evidence
        .set_operator_override(
            approved[0],
            OperatorOverride {
                pinned: true,
                blocked: true,
            },
        )
        .unwrap();
    let decision = router.route("qwen3-big", false).await;
    assert!(matches!(decision.via, RouteVia::Peer { peer_id } if peer_id == approved[1]));
    assert!(decision.fallback_peers.is_empty());
}

#[tokio::test]
async fn evidence_order_filters_blocks_and_preserves_one_cold_start_slot() {
    let identity = NodeIdentity::generate();
    let observer = peer_id_of(&identity);
    let transport: Arc<dyn DhtTransport> = Arc::new(MockDht::default());
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport));
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    let temp = tempfile::tempdir().unwrap();
    let runtime =
        Arc::new(EvidenceRuntime::open(temp.path().join("route-evidence.log"), observer).unwrap());
    let strong = PeerId::random();
    let weak = PeerId::random();
    let cold = PeerId::random();
    let blocked = PeerId::random();
    runtime
        .set_operator_override(
            blocked,
            OperatorOverride {
                pinned: false,
                blocked: true,
            },
        )
        .unwrap();
    let now = unix_time_ms();
    for index in 0..8_u8 {
        for (peer, outcome, discriminator) in [
            (strong, EvidenceOutcome::VerifiedSuccessfulCompletion, index),
            (
                weak,
                EvidenceOutcome::VerifiedWorkerError,
                index.saturating_add(32),
            ),
        ] {
            runtime
                .record(
                    EvidenceContext {
                        observer_peer_id: observer,
                        remote_peer_id: peer,
                        job_spec_hash: [discriminator.saturating_add(1); 32],
                        job_class: phase_protocol::JobSpecKind::Inference,
                        model_cid: ModelCid([9; 32]),
                        protocol_version: EVIDENCE_PROTOCOL_BATCH.to_string(),
                        software_version: "router-test/1".to_string(),
                        observed_at_unix_ms: now.saturating_sub(u64::from(index)),
                    },
                    outcome,
                    Some([discriminator.saturating_add(1); 32]),
                )
                .await
                .unwrap();
        }
    }
    let router = Router::new(None, registry, policy, identity, build_test_discovery())
        .with_evidence_runtime(runtime);
    let candidates = vec![
        (blocked, sample_caps("qwen3-big", 9)),
        (weak, sample_caps("qwen3-big", 9)),
        (cold, sample_caps("qwen3-big", 9)),
        (strong, sample_caps("qwen3-big", 9)),
    ];

    let (ranked, explanation) = router.rank_remote_candidates(candidates).await;
    let peers = ranked.iter().map(|(peer, _)| *peer).collect::<Vec<_>>();
    assert_eq!(peers, vec![strong, cold, weak]);
    assert!(!peers.contains(&blocked));
    assert!(explanation.contains("filtered 1 operator-blocked"));
    assert!(explanation.contains("cold-start fallback"));
}

#[tokio::test]
async fn route_refused_when_no_peers_and_not_local() {
    let identity = NodeIdentity::generate();
    let transport: Arc<dyn DhtTransport> = Arc::new(MockDht::default());
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport));
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    let router = Router::new(None, registry, policy, identity, build_test_discovery());
    let decision = router.route("unknown-model", false).await;
    match &decision.via {
        RouteVia::Refused { reason } => {
            assert!(reason.contains("no peers"), "reason: {reason}");
        }
        other => panic!("expected Refused, got {:?}", other),
    }
}

#[tokio::test]
async fn execute_local_streams_events_through_router() {
    // Integration-style: route + execute against the EchoWorker and
    // make sure we see Output frames and a Final.
    use phase_manifest::ManifestBuilder;
    use phase_protocol::{ChatMessage, ChatRole, InferenceJobSpec, JobSpec, SamplingParams};

    let (router, _reg) = make_router_with_local_model().await;
    let decision = router.route("qwen3-mini", false).await;
    assert!(matches!(decision.via, RouteVia::Local));

    let client = NodeIdentity::generate();
    let spec = JobSpec::Inference(InferenceJobSpec {
        model_cid: "qwen3-mini".to_string(),
        messages: vec![ChatMessage {
            role: ChatRole::User,
            content: "abc".to_string(),
            images: vec![],
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }],
        prompt: None,
        resume_from: None,
        sampling: SamplingParams::default(),
        max_tokens: Some(512),
        stream: true,
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
    });
    let manifest = ManifestBuilder::new(spec).sign_with(&client).unwrap();
    let (_handle, mut stream, verification) = router.execute(&decision, manifest).await.unwrap();
    assert_eq!(verification, ReceiptVerification::Local);
    let mut saw_output = false;
    let mut saw_final = false;
    while let Some(ev) = futures::StreamExt::next(&mut stream).await {
        match ev {
            JobEvent::Output(_) => saw_output = true,
            JobEvent::Final { .. } => saw_final = true,
            _ => {}
        }
    }
    assert!(saw_output, "expected at least one Output event");
    assert!(saw_final, "expected a terminal Final event");
}

// --- SEC-01: inbound relay handler authorization ----------------------

/// A spy worker that records how many times `execute` was invoked. Used
/// to prove the authz gate rejects *before* any worker dispatch.
#[derive(Clone)]
struct SpyWorker {
    calls: Arc<std::sync::atomic::AtomicUsize>,
    inner: EchoWorker,
}
impl SpyWorker {
    fn new() -> Self {
        Self {
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            inner: EchoWorker::new(),
        }
    }
    fn call_count(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}
impl phase_protocol::Worker for SpyWorker {
    fn supported_kinds(&self) -> &[phase_protocol::JobSpecKind] {
        // Mirror EchoWorker — the inner backend serves both kinds, and the
        // relay tests now feed it embedding jobs too.
        &[
            phase_protocol::JobSpecKind::Inference,
            phase_protocol::JobSpecKind::Embedding,
        ]
    }
    async fn execute(
        &self,
        job: SignedManifest<JobSpec>,
    ) -> Result<(JobHandle, JobStream), WorkerError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.execute(job).await
    }
}

fn inference_manifest(
    client: &NodeIdentity,
    model_id: &str,
    max_tokens: Option<u32>,
) -> SignedManifest<JobSpec> {
    use phase_manifest::ManifestBuilder;
    use phase_protocol::{ChatMessage, ChatRole, InferenceJobSpec, SamplingParams};
    let spec = JobSpec::Inference(InferenceJobSpec {
        model_cid: model_id.to_string(),
        messages: vec![ChatMessage {
            role: ChatRole::User,
            content: "hi".to_string(),
            images: vec![],
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }],
        prompt: None,
        resume_from: None,
        sampling: SamplingParams::default(),
        max_tokens: max_tokens.or(Some(512)),
        stream: true,
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
    });
    ManifestBuilder::new(spec)
        .expires_at(chrono::Utc::now() + chrono::Duration::minutes(5))
        .sign_with(client)
        .unwrap()
}

fn deterministic_inference_manifest(
    client: &NodeIdentity,
    model_id: &str,
) -> SignedManifest<JobSpec> {
    use phase_manifest::ManifestBuilder;
    use phase_protocol::{ChatMessage, ChatRole, InferenceJobSpec, SamplingParams};
    let mut sampling = SamplingParams::default();
    sampling.params.insert("seed".to_string(), "7".to_string());
    sampling
        .params
        .insert("temperature".to_string(), "0".to_string());
    ManifestBuilder::new(JobSpec::Inference(InferenceJobSpec {
        model_cid: model_id.to_string(),
        messages: vec![ChatMessage {
            role: ChatRole::User,
            content: "deterministic".to_string(),
            images: vec![],
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }],
        prompt: None,
        resume_from: None,
        sampling,
        max_tokens: Some(16),
        stream: true,
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
    }))
    .expires_at(chrono::Utc::now() + chrono::Duration::minutes(5))
    .sign_with(client)
    .unwrap()
}

#[tokio::test]
async fn automatic_redundancy_is_disabled_by_default_and_strictly_bounded_when_enabled() {
    let identity = NodeIdentity::generate();
    let observer = peer_id_of(&identity);
    let registry = Arc::new(ModelRegistry::new(
        identity.clone(),
        Arc::new(MockDht::default()) as Arc<dyn DhtTransport>,
    ));
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    let temp = tempfile::tempdir().unwrap();
    let runtime = Arc::new(
        EvidenceRuntime::open(temp.path().join("redundant-evidence.log"), observer).unwrap(),
    );
    let router = Router::new(None, registry, policy, identity, build_test_discovery())
        .with_evidence_runtime(runtime.clone())
        .with_remote_access(None, true);
    let client = NodeIdentity::generate();
    let deterministic = deterministic_inference_manifest(&client, &loaded_test_model_cid());
    let primary = PeerId::random();
    let duplicate = PeerId::random();

    assert!(router
        .try_begin_redundant_probe(&deterministic, primary, duplicate)
        .is_none());
    assert_eq!(router.redundant_gate.available_permits(), 1);

    let enabled = router
        .clone()
        .with_redundant_verification(RedundantVerificationConfig {
            enabled: true,
            sample_cap_permille: 1_000,
        });
    let nondeterministic = inference_manifest(&client, &loaded_test_model_cid(), Some(16));
    assert!(enabled
        .try_begin_redundant_probe(&nondeterministic, primary, duplicate)
        .is_none());
    assert_eq!(enabled.redundant_gate.available_permits(), 1);

    let embedding = embedding_manifest(&client, &loaded_test_model_cid());
    assert!(enabled
        .try_begin_redundant_probe(&embedding, primary, duplicate)
        .is_none());
    let embedding_error = validate_redundant_job_eligibility(&embedding.payload)
        .expect_err("embedding byte equality is not numeric equivalence");
    assert!(embedding_error
        .to_string()
        .contains("numeric-tolerance and backend-equivalence"));

    assert!(enabled
        .try_begin_redundant_probe(&deterministic, primary, duplicate)
        .is_none());
    for peer in [primary, duplicate] {
        runtime
            .set_operator_override(
                peer,
                OperatorOverride {
                    pinned: true,
                    blocked: false,
                },
            )
            .unwrap();
    }
    assert!(enabled
        .try_begin_redundant_probe(&nondeterministic, primary, duplicate)
        .is_none());
    let permit = enabled
        .try_begin_redundant_probe(&deterministic, primary, duplicate)
        .expect("eligible job gets the sole non-queueing permit");
    assert_eq!(enabled.redundant_gate.available_permits(), 0);
    assert!(enabled
        .try_begin_redundant_probe(&deterministic, primary, duplicate)
        .is_none());
    drop(permit);
    assert_eq!(enabled.redundant_gate.available_permits(), 1);
    assert!(enabled
        .try_begin_redundant_probe(&deterministic, primary, primary)
        .is_none());
}

#[test]
fn redundant_sampling_is_keyed_and_bounded() {
    let identity = NodeIdentity::generate();
    assert!(!redundant_sample_selected(&identity, [0; 32], 0));
    assert!(redundant_sample_selected(&identity, [0; 32], 1_000));
    let selected = (0..=u16::MAX)
        .filter(|prefix| {
            let mut hash = [0; 32];
            hash[..2].copy_from_slice(&prefix.to_be_bytes());
            redundant_sample_selected(&identity, hash, 25)
        })
        .count();
    assert!(
        (1_000..=2_500).contains(&selected),
        "25permille keyed sample should remain near its operator cap; got {selected}"
    );
}

#[test]
fn redundant_disagreement_requires_equivalent_signed_backend_capabilities() {
    let primary = sample_caps("qwen3-mini", 1);
    let mut different_backend = primary.clone();
    different_backend.backend = "mlx".to_string();
    assert!(!capabilities_are_redundancy_equivalent(
        &primary,
        &different_backend
    ));

    let mut different_quantization = primary.clone();
    different_quantization.quantization = "Q8_0".to_string();
    assert!(!capabilities_are_redundancy_equivalent(
        &primary,
        &different_quantization
    ));

    let equivalent = primary.clone();
    assert!(capabilities_are_redundancy_equivalent(
        &primary,
        &equivalent
    ));

    let mut different_context = primary.clone();
    different_context.context_length *= 2;
    assert!(!capabilities_are_redundancy_equivalent(
        &primary,
        &different_context
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn independent_spot_check_compares_two_verified_text_streams() {
    #[derive(Clone)]
    struct ReplayWorker {
        identity: NodeIdentity,
        primary: bool,
        mode: Arc<AtomicUsize>,
    }

    impl phase_protocol::Worker for ReplayWorker {
        fn supported_kinds(&self) -> &[phase_protocol::JobSpecKind] {
            &[phase_protocol::JobSpecKind::Inference]
        }

        async fn execute(
            &self,
            job: SignedManifest<JobSpec>,
        ) -> Result<(JobHandle, JobStream), WorkerError> {
            let job_hash = job.manifest_hash().unwrap();
            let mode = self.mode.load(Ordering::Relaxed);
            let text: &[&str] = match (self.primary, mode) {
                (true, _) => &["deterministic ", "answer"],
                (false, 1) => &["different answer"],
                (false, _) => &["deterministic answer"],
            };
            let mut commitment = CommitmentAccumulator::new();
            let mut events = Vec::new();
            for (seq, text) in text.iter().enumerate() {
                let chunk = phase_protocol::OutputChunk {
                    kind: "token".into(),
                    data: bytes::Bytes::from_static(text.as_bytes()),
                    seq: seq as u64,
                };
                commitment.update(&chunk);
                events.push(JobEvent::Output(chunk));
            }
            let (output_commitment, output_chunk_count) = commitment.finalize();
            let result = JobResult {
                job_spec_hash: job_hash,
                output_commitment,
                output_chunk_count,
                completion: Completion::Stop,
                resumption: None,
                metrics: JobMetrics::default(),
            };
            let signer = if !self.primary && mode == 2 {
                NodeIdentity::generate()
            } else {
                self.identity.clone()
            };
            let receipt = phase_receipt::ReceiptBuilder::new(result.clone(), job_hash)
                .sign_with(&signer)
                .unwrap();
            events.push(JobEvent::Final {
                result,
                error: None,
            });
            let (handle, mut producer) = JobHandle::new(JobId(job_hash));
            producer.deliver_receipt(receipt);
            Ok((handle, Box::pin(futures::stream::iter(events))))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let evidence_path = dir.path().join("spot-check.log");
    let client = NodeIdentity::generate();
    let client_net = discovery_for(&client);
    let observer = *client_net.local_peer_id();
    let runtime = Arc::new(EvidenceRuntime::open(&evidence_path, observer).unwrap());
    let transport = Arc::new(MockDht::default());
    let cid = loaded_test_model_cid();
    let serving_policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig {
            authorized_submitters: vec![hex::encode(client.peer_id_bytes())],
            ..PolicyConfig::default()
        },
        PolicyState::default(),
    ));
    let mode = Arc::new(AtomicUsize::new(0));
    let mut providers = Vec::new();
    for primary in [true, false] {
        let identity = NodeIdentity::generate();
        let net = discovery_for(&identity);
        let registry = Arc::new(ModelRegistry::new(identity.clone(), transport.clone()));
        registry
            .advertise_loaded(sample_caps("qwen3-mini", 1))
            .await
            .unwrap();
        net.set_job_relay_stream_handler(Some(make_inbound_relay_stream_handler(
            Arc::new(ReplayWorker {
                identity,
                primary,
                mode: mode.clone(),
            }),
            registry,
            serving_policy.clone(),
        )))
        .unwrap();
        dial_loopback_fixture(&client_net, &net).await;
        runtime
            .set_operator_override(
                *net.local_peer_id(),
                OperatorOverride {
                    pinned: true,
                    blocked: false,
                },
            )
            .unwrap();
        providers.push(net);
    }
    let primary = *providers[0].local_peer_id();
    let validator = *providers[1].local_peer_id();
    let router = Router::new(
        None,
        Arc::new(ModelRegistry::new(client.clone(), transport)),
        Arc::new(PolicyEngine::new_for_tests(
            PolicyConfig::default(),
            PolicyState::default(),
        )),
        client.clone(),
        client_net,
    )
    .with_evidence_runtime(runtime)
    .with_redundant_verification(RedundantVerificationConfig {
        enabled: true,
        sample_cap_permille: 1_000,
    });
    let decision = RouteDecision {
        local_only: false,
        via: RouteVia::Peer { peer_id: primary },
        model_id: cid.clone(),
        fallback_peers: vec![validator],
        explanation: "test providers".into(),
    };
    for case in 0..=2 {
        mode.store(case, Ordering::Relaxed);
        let job = deterministic_inference_manifest(&client, &cid);
        let ((handle, mut stream, verification), check) = router
            .execute_with_spot_check(&decision, job)
            .await
            .unwrap();
        assert_eq!(verification, ReceiptVerification::Pending);
        while futures::StreamExt::next(&mut stream).await.is_some() {}
        let receipt = handle.finish().await.unwrap();
        let verdict = timeout(Duration::from_secs(5), check.unwrap())
            .await
            .unwrap()
            .unwrap();
        match case {
            0 => assert_eq!(
                verdict,
                RedundantCheckResult::Agreement {
                    commitment: receipt.result.output_commitment
                }
            ),
            1 => assert!(matches!(verdict, RedundantCheckResult::Disagreement { .. })),
            _ => assert_eq!(verdict, RedundantCheckResult::Incomparable),
        }
    }
    drop(router);
    let store = crate::reputation::EvidenceStore::open(&evidence_path, observer).unwrap();
    let spot_checks: Vec<_> = store
        .records()
        .iter()
        .filter(|record| record.protocol_version() == SPOT_CHECK_METHOD)
        .collect();
    assert_eq!(spot_checks.len(), 2);
    let EvidenceOutcome::VerifiedSpotCheckAgreement(agreement) = spot_checks[0].outcome() else {
        panic!("expected paired agreement evidence");
    };
    assert_eq!(agreement.validator_peer, validator);
    assert_ne!(
        spot_checks[0].output_commitment(),
        Some(agreement.validator_commitment)
    );
    assert_eq!(
        agreement.primary_text_digest,
        agreement.validator_text_digest
    );
    assert!(matches!(
        spot_checks[1].outcome(),
        EvidenceOutcome::VerifiedSpotCheckDisagreement(_)
    ));
}

#[test]
fn remote_failure_classification_preserves_evidence_taxonomy() {
    let cases = [
        (
            "remote does not support live relay",
            EvidenceOutcome::PreOutputDiscoveryFailure,
        ),
        ("peer refused: busy", EvidenceOutcome::CapacityRefusal),
        (
            "peer refused: operator policy",
            EvidenceOutcome::PolicyRefusal,
        ),
        (
            "live relay decision timed out",
            EvidenceOutcome::DeadlineTimeout,
        ),
        (
            "peer returned no terminal receipt",
            EvidenceOutcome::MissingReceipt,
        ),
        (
            "receipt signature verification failed",
            EvidenceOutcome::InvalidReceiptSignature,
        ),
        (
            "receipt worker key does not match PeerId",
            EvidenceOutcome::SignerPeerIdMismatch,
        ),
        (
            "receipt job_id does not match",
            EvidenceOutcome::JobMismatch,
        ),
        (
            "receipt job_spec_hash does not match manifest",
            EvidenceOutcome::ManifestMismatch,
        ),
        (
            "delivered output chunk count does not match",
            EvidenceOutcome::ChunkCountMismatch,
        ),
        (
            "delivered output does not match terminal commitment",
            EvidenceOutcome::OutputCommitmentMismatch,
        ),
        (
            "duplicate terminal event",
            EvidenceOutcome::SequenceMismatch,
        ),
        ("decode peer events", EvidenceOutcome::SequenceMismatch),
        (
            "missing terminal event",
            EvidenceOutcome::MissingTerminalEvent,
        ),
    ];
    for (reason, expected) in cases {
        assert_eq!(
            classify_relay_failure(&RouterError::Relay(reason.to_string()), false),
            expected,
            "classification for {reason:?}"
        );
    }
    assert_eq!(
        classify_relay_failure(&RouterError::Relay("connection reset".to_string()), false),
        EvidenceOutcome::PreOutputTransportFailure
    );
    assert_eq!(
        classify_relay_failure(&RouterError::Relay("connection reset".to_string()), true),
        EvidenceOutcome::MidStreamTransportLoss
    );
}

/// Embedding analogue of `inference_manifest`: a signed `JobSpec::Embedding`
/// for `model_id` with a couple of short inputs.
fn embedding_manifest(client: &NodeIdentity, model_id: &str) -> SignedManifest<JobSpec> {
    use phase_manifest::ManifestBuilder;
    use phase_protocol::EmbeddingJobSpec;
    let spec = JobSpec::Embedding(EmbeddingJobSpec {
        model_cid: model_id.to_string(),
        input: vec!["hello".to_string(), "world".to_string()],
    });
    ManifestBuilder::new(spec)
        .expires_at(chrono::Utc::now() + chrono::Duration::minutes(5))
        .sign_with(client)
        .unwrap()
}

async fn registry_with_model(model_id: &str) -> Arc<ModelRegistry> {
    let identity = NodeIdentity::generate();
    let transport: Arc<dyn DhtTransport> = Arc::new(MockDht::default());
    let registry = Arc::new(ModelRegistry::new(identity, transport));
    registry
        .advertise_loaded(sample_caps(model_id, 1))
        .await
        .unwrap();
    registry
}

#[tokio::test]
async fn sec01_relay_rejects_unauthorized_signer_without_dispatch() {
    let spy = SpyWorker::new();
    let worker: Arc<dyn DynWorker> = Arc::new(spy.clone());
    let registry = registry_with_model("qwen3-mini").await;
    // Default config: empty allowlist, allow_unauthenticated = false.
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    let handler = make_inbound_relay_handler(worker, registry, policy);

    let attacker = NodeIdentity::generate();
    let manifest = inference_manifest(&attacker, &loaded_test_model_cid(), None);
    let bytes = serde_json::to_vec(&manifest).unwrap();

    let resp = handler(peer_id_of(&attacker), bytes).await;
    match resp {
        JobRelayResponse::Err { reason } => {
            assert!(reason.contains("not authorized"), "reason: {reason}");
        }
        other => panic!("expected Err, got {other:?}"),
    }
    assert_eq!(spy.call_count(), 0, "worker must NOT be dispatched");
}

#[tokio::test]
async fn sec01_relay_accepts_allowlisted_signer() {
    let spy = SpyWorker::new();
    let worker: Arc<dyn DynWorker> = Arc::new(spy.clone());
    let registry = registry_with_model("qwen3-mini").await;

    let client = NodeIdentity::generate();
    let manifest = inference_manifest(&client, &loaded_test_model_cid(), None);
    // signer_pubkey is the canonical lowercase-hex the manifest carries.
    let config = PolicyConfig {
        authorized_submitters: vec![manifest.signer_pubkey.clone()],
        ..PolicyConfig::default()
    };
    let policy = Arc::new(PolicyEngine::new_for_tests(config, PolicyState::default()));
    let handler = make_inbound_relay_handler(worker, registry, policy);

    let bytes = serde_json::to_vec(&manifest).unwrap();

    let resp = handler(peer_id_of(&client), bytes).await;
    assert!(matches!(resp, JobRelayResponse::Ok { .. }), "got {resp:?}");
    assert_eq!(spy.call_count(), 1, "allowlisted job should dispatch once");
}

#[tokio::test]
async fn relay_holds_remote_jobs_to_8192_tokens_even_if_the_operator_ceiling_is_higher() {
    let spy = SpyWorker::new();
    let worker: Arc<dyn DynWorker> = Arc::new(spy.clone());
    let registry = registry_with_model("qwen3-mini").await;
    let client = NodeIdentity::generate();
    let over = inference_manifest(&client, &loaded_test_model_cid(), Some(16_384));
    let config = PolicyConfig {
        authorized_submitters: vec![over.signer_pubkey.clone()],
        max_tokens_ceiling: 65_536,
        ..PolicyConfig::default()
    };
    let policy = Arc::new(PolicyEngine::new_for_tests(config, PolicyState::default()));
    let handler = make_inbound_relay_handler(worker, registry, policy);

    let resp = handler(peer_id_of(&client), serde_json::to_vec(&over).unwrap()).await;
    match resp {
        JobRelayResponse::Err { reason } => assert!(
            reason.contains(&format!("1..={}", crate::policy::MAX_REMOTE_MAX_TOKENS)),
            "got {reason:?}"
        ),
        other => panic!("expected max_tokens refusal, got {other:?}"),
    }
    assert_eq!(
        spy.call_count(),
        0,
        "an oversized remote job must not dispatch"
    );

    let at_bound = inference_manifest(
        &client,
        &loaded_test_model_cid(),
        Some(crate::policy::MAX_REMOTE_MAX_TOKENS),
    );
    let resp = handler(peer_id_of(&client), serde_json::to_vec(&at_bound).unwrap()).await;
    assert!(matches!(resp, JobRelayResponse::Ok { .. }), "got {resp:?}");
    assert_eq!(spy.call_count(), 1);
}

#[tokio::test]
async fn sec01_relay_open_mode_accepts_any_verified_signer() {
    // allow_unauthenticated_jobs = true restores pre-SEC-01 open behavior
    // (local dev / demos). Any verified manifest dispatches.
    let spy = SpyWorker::new();
    let worker: Arc<dyn DynWorker> = Arc::new(spy.clone());
    let registry = registry_with_model("qwen3-mini").await;
    let config = PolicyConfig {
        allow_unauthenticated_jobs: true,
        ..PolicyConfig::default()
    };
    let policy = Arc::new(PolicyEngine::new_for_tests(config, PolicyState::default()));
    let handler = make_inbound_relay_handler(worker, registry, policy);

    let anyone = NodeIdentity::generate();
    let manifest = inference_manifest(&anyone, &loaded_test_model_cid(), None);
    let bytes = serde_json::to_vec(&manifest).unwrap();

    let resp = handler(PeerId::random(), bytes).await;
    assert!(matches!(resp, JobRelayResponse::Ok { .. }), "got {resp:?}");
    assert_eq!(spy.call_count(), 1);
}

#[tokio::test]
async fn relay_accepts_embedding_job() {
    // Embedding jobs relay just like inference: open mode, model loaded,
    // the inbound handler dispatches and returns Ok. Guards canonical CID
    // matching + prompt-cap arms that learned about JobSpec::Embedding.
    let spy = SpyWorker::new();
    let worker: Arc<dyn DynWorker> = Arc::new(spy.clone());
    let registry = registry_with_model("qwen3-mini").await;
    let config = PolicyConfig {
        allow_unauthenticated_jobs: true,
        ..PolicyConfig::default()
    };
    let policy = Arc::new(PolicyEngine::new_for_tests(config, PolicyState::default()));
    let handler = make_inbound_relay_handler(worker, registry, policy);

    let client = NodeIdentity::generate();
    let manifest = embedding_manifest(&client, &loaded_test_model_cid());
    let bytes = serde_json::to_vec(&manifest).unwrap();

    let resp = handler(PeerId::random(), bytes).await;
    assert!(
        matches!(resp, JobRelayResponse::Ok { .. }),
        "embedding job should relay, got {resp:?}"
    );
    assert_eq!(spy.call_count(), 1, "embedding job should dispatch once");
}

#[tokio::test]
async fn relay_cid_gate_rejects_alias_and_name_derived_fallback() {
    let spy = SpyWorker::new();
    let worker: Arc<dyn DynWorker> = Arc::new(spy.clone());
    let registry = registry_with_model("qwen3-mini").await;
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig {
            allow_unauthenticated_jobs: true,
            ..PolicyConfig::default()
        },
        PolicyState::default(),
    ));
    let handler = make_inbound_relay_handler(worker, registry, policy);
    let client = NodeIdentity::generate();

    let cases = [
        ("qwen3-mini".to_string(), "invalid remote model_cid"),
        (
            ModelCid::development_name_hash("qwen3-mini").to_hex(),
            "not loaded on this peer",
        ),
    ];
    for (model_cid, expected_reason) in cases {
        let manifest = inference_manifest(&client, &model_cid, None);
        let response = handler(PeerId::random(), serde_json::to_vec(&manifest).unwrap()).await;
        match response {
            JobRelayResponse::Err { reason } => assert!(
                reason.contains(expected_reason),
                "expected {expected_reason:?}, got {reason:?}"
            ),
            other => panic!("expected CID-gate refusal, got {other:?}"),
        }
    }
    assert_eq!(spy.call_count(), 0, "CID failures must not dispatch");
}

#[tokio::test]
async fn sec01_relay_rejects_max_tokens_above_ceiling() {
    // A signed manifest cannot be safely mutated after verification. A
    // value above the operator ceiling is rejected before dispatch.
    let ceiling = 256u32;
    let captured: Arc<StdMutex<Option<u32>>> = Arc::new(StdMutex::new(None));

    #[derive(Clone)]
    struct CaptureWorker {
        captured: Arc<StdMutex<Option<u32>>>,
        inner: EchoWorker,
    }
    impl phase_protocol::Worker for CaptureWorker {
        fn supported_kinds(&self) -> &[phase_protocol::JobSpecKind] {
            &[phase_protocol::JobSpecKind::Inference]
        }
        async fn execute(
            &self,
            job: SignedManifest<JobSpec>,
        ) -> Result<(JobHandle, JobStream), WorkerError> {
            if let JobSpec::Inference(spec) = &job.payload {
                *self.captured.lock().unwrap() = Some(spec.max_tokens.unwrap_or(0));
            }
            self.inner.execute(job).await
        }
    }

    let worker: Arc<dyn DynWorker> = Arc::new(CaptureWorker {
        captured: captured.clone(),
        inner: EchoWorker::new(),
    });
    let registry = registry_with_model("qwen3-mini").await;
    let client = NodeIdentity::generate();
    let manifest = inference_manifest(&client, &loaded_test_model_cid(), Some(u32::MAX));
    let config = PolicyConfig {
        authorized_submitters: vec![manifest.signer_pubkey.clone()],
        max_tokens_ceiling: ceiling,
        ..PolicyConfig::default()
    };
    let policy = Arc::new(PolicyEngine::new_for_tests(config, PolicyState::default()));
    let handler = make_inbound_relay_handler(worker, registry, policy);

    let bytes = serde_json::to_vec(&manifest).unwrap();
    let resp = handler(peer_id_of(&client), bytes).await;
    match resp {
        JobRelayResponse::Err { reason } => assert!(reason.contains("max_tokens")),
        other => panic!("expected max_tokens refusal, got {other:?}"),
    }
    assert_eq!(*captured.lock().unwrap(), None, "worker must not dispatch");
}

#[test]
fn header_value_local_and_peer_shapes() {
    let d = RouteDecision {
        local_only: false,
        via: RouteVia::Local,
        model_id: "x".into(),
        fallback_peers: Vec::new(),
        explanation: "test fixture".into(),
    };
    assert_eq!(d.header_value().as_deref(), Some("local"));

    let sharded = RouteDecision {
        local_only: false,
        via: RouteVia::TrustedCircleSharded,
        model_id: "x".into(),
        fallback_peers: Vec::new(),
        explanation: "test fixture".into(),
    };
    assert_eq!(
        sharded.header_value().as_deref(),
        Some("trusted-circle-sharded")
    );

    // Peer header should be `peer:<8 chars>`.
    let identity = NodeIdentity::generate();
    let pubkey = identity.verifying_key().to_bytes();
    use phase_net::libp2p_identity::{ed25519, PublicKey};
    let ed = ed25519::PublicKey::try_from_bytes(&pubkey).unwrap();
    let pk: PublicKey = ed.into();
    let peer = PeerId::from(pk);
    let d = RouteDecision {
        local_only: false,
        via: RouteVia::Peer { peer_id: peer },
        model_id: "x".into(),
        fallback_peers: Vec::new(),
        explanation: "test fixture".into(),
    };
    let hv = d.header_value().unwrap();
    assert!(hv.starts_with("peer:"), "got {hv}");
    // 5 for "peer:" + 8 short id = 13.
    assert_eq!(hv.len(), 13, "got {hv}");
}

#[tokio::test]
async fn rpc_offload_worker_refuses_local_only_and_reports_trusted_circle_sharded() {
    let identity = NodeIdentity::generate();
    let transport = Arc::new(MockDht::default());
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport));
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    registry
        .advertise_loaded(sample_caps("gemma-4-12b", 9))
        .await
        .unwrap();

    let router = Router::new(
        Some(Arc::new(EchoWorker::new())),
        registry,
        policy,
        identity,
        build_test_discovery(),
    )
    .with_local_rpc_offload(true);

    // X-Lucid-Local-Only must fail closed when the worker offloads layers over RPC.
    let local_only = router.route("gemma-4-12b", true).await;
    match &local_only.via {
        RouteVia::Refused { reason } => {
            assert!(
                reason.contains("trusted-circle RPC"),
                "expected RPC refusal reason, got: {reason}"
            );
        }
        other => panic!("expected Refused for local_only RPC worker, got {other:?}"),
    }
    assert!(local_only.header_value().is_none());

    // Normal request reports trusted-circle-sharded rather than local.
    let normal = router.route("gemma-4-12b", false).await;
    assert!(
        matches!(normal.via, RouteVia::TrustedCircleSharded),
        "expected TrustedCircleSharded, got {:?}",
        normal.via
    );
    assert_eq!(
        normal.header_value().as_deref(),
        Some("trusted-circle-sharded")
    );
}

#[tokio::test]
async fn slice_quorum_routes_each_local_model_by_its_own_plan() {
    use crate::cluster::quorum::test_support::cluster;
    use crate::cluster::quorum::QUORUM_REFUSAL_PREFIX;

    let caps = sample_caps("big-model", 0x51);
    let cid = caps.model_cid.to_hex();
    let router_for = |quorum: crate::cluster::quorum::QuorumHandle| {
        let caps = caps.clone();
        async move {
            let identity = NodeIdentity::generate();
            let registry = Arc::new(ModelRegistry::new(
                identity.clone(),
                Arc::new(MockDht::default()),
            ));
            registry.advertise_loaded(caps).await.unwrap();
            Router::new(
                Some(Arc::new(EchoWorker::new())),
                registry,
                Arc::new(PolicyEngine::new_for_tests(
                    PolicyConfig::default(),
                    PolicyState::default(),
                )),
                identity,
                build_test_discovery(),
            )
            // The worker has helpers configured; each plan decides.
            .with_local_rpc_offload(true)
            .with_cluster_quorum(quorum)
        }
    };

    // Not all slices online: refused (local-only too), with the reason the
    // HTTP layer turns into 503 + Retry-After.
    let sharded = cluster(&cid, 3, &[4, 4]);
    let router = router_for(sharded.handle.clone()).await;
    sharded.poll().await;
    for local_only in [false, true] {
        let decision = router.route("big-model", local_only).await;
        let RouteVia::Refused { reason } = &decision.via else {
            panic!("expected a quorum refusal, got {:?}", decision.via);
        };
        assert!(reason.starts_with(QUORUM_REFUSAL_PREFIX), "{reason}");
        if !local_only {
            assert!(reason.ends_with("slices online"), "{reason}");
        }
    }

    // Quorum met with helpers: trusted-circle-sharded; local-only refused.
    sharded.poll().await;
    let decision = router.route("big-model", false).await;
    assert!(
        matches!(decision.via, RouteVia::TrustedCircleSharded),
        "{:?}",
        decision.via
    );
    let local_only = router.route("big-model", true).await;
    assert!(
        matches!(&local_only.via, RouteVia::Refused { reason } if reason.contains("trusted-circle RPC")),
        "{:?}",
        local_only.via
    );

    // A model that fits on this device alone is plain local and satisfies
    // local-only, even though the worker has helpers configured.
    let alone = cluster(&cid, 64, &[]);
    let router = router_for(alone.handle.clone()).await;
    alone.poll().await;
    for local_only in [false, true] {
        let decision = router.route("big-model", local_only).await;
        assert!(
            matches!(decision.via, RouteVia::Local),
            "{local_only}: {:?}",
            decision.via
        );
    }
}

// --- SEC-05: receipt verify + bind -----------------------------------

/// Derive the libp2p PeerId an identity's Ed25519 key maps to — the same
/// transform `worker_pubkey_to_peer_id` performs, used by tests to compute
/// the "dispatched-to" PeerId for the bind check.
fn peer_id_of(identity: &NodeIdentity) -> PeerId {
    use phase_net::libp2p_identity::{ed25519, PublicKey};
    let ed = ed25519::PublicKey::try_from_bytes(&identity.verifying_key().to_bytes()).unwrap();
    let pk: PublicKey = ed.into();
    PeerId::from(pk)
}

/// Run the inbound relay handler against an EchoWorker with a *known*
/// worker identity (so tests can compute its PeerId) in open mode, and
/// return the `(events, receipt)` byte vecs plus the dispatched
/// manifest_hash — exactly what `execute_via_peer` would receive.
async fn relay_round_trip(
    worker_identity: &NodeIdentity,
    client: &NodeIdentity,
    model_id: &str,
) -> (Vec<u8>, Vec<u8>, [u8; 32]) {
    let worker: Arc<dyn DynWorker> = Arc::new(crate::echo::EchoWorker {
        token_delay: std::time::Duration::from_millis(0),
        identity: worker_identity.clone(),
    });
    let registry = registry_with_model(model_id).await;
    let config = PolicyConfig {
        allow_unauthenticated_jobs: true,
        ..PolicyConfig::default()
    };
    let policy = Arc::new(PolicyEngine::new_for_tests(config, PolicyState::default()));
    let handler = make_inbound_relay_handler(worker, registry, policy);

    let manifest = inference_manifest(client, &loaded_test_model_cid(), Some(8));
    let manifest_hash = manifest.manifest_hash().unwrap();
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let resp = handler(PeerId::random(), bytes).await;
    match resp {
        JobRelayResponse::Ok { events, receipt } => (events, receipt, manifest_hash),
        other => panic!("expected Ok, got {other:?}"),
    }
}

fn assert_batch_rejected(
    receipt: &[u8],
    events: &[JobEvent],
    manifest_hash: [u8; 32],
    worker_peer: PeerId,
    case: &str,
) {
    assert!(
        require_verified_peer_batch_receipt(receipt, events, manifest_hash, worker_peer).is_err(),
        "legacy execute boundary accepted {case}"
    );
}

#[tokio::test]
async fn sec05_verified_receipt_binds_to_job_and_peer() {
    let worker_id = NodeIdentity::generate();
    let client = NodeIdentity::generate();
    let (events_b, receipt_b, manifest_hash) =
        relay_round_trip(&worker_id, &client, "qwen3-mini").await;
    let events: Vec<JobEvent> = serde_json::from_slice(&events_b).unwrap();

    let dispatched_peer = peer_id_of(&worker_id);
    let v = verify_peer_receipt(&receipt_b, &events, manifest_hash, dispatched_peer);
    assert_eq!(
        v,
        ReceiptVerification::Verified,
        "honest round-trip must verify"
    );
}

#[tokio::test]
async fn sec05_wrong_job_id_is_detected() {
    let worker_id = NodeIdentity::generate();
    let client = NodeIdentity::generate();
    let (events_b, receipt_b, _manifest_hash) =
        relay_round_trip(&worker_id, &client, "qwen3-mini").await;
    let events: Vec<JobEvent> = serde_json::from_slice(&events_b).unwrap();

    // Bind against a DIFFERENT job id than the one the receipt was signed
    // over → must fail.
    let wrong_hash = [0x42u8; 32];
    let v = verify_peer_receipt(&receipt_b, &events, wrong_hash, peer_id_of(&worker_id));
    assert_eq!(
        v,
        ReceiptVerification::Failed,
        "job_id mismatch must be detected"
    );
}

#[tokio::test]
async fn sec05_wrong_worker_key_is_detected() {
    let worker_id = NodeIdentity::generate();
    let client = NodeIdentity::generate();
    let (events_b, receipt_b, manifest_hash) =
        relay_round_trip(&worker_id, &client, "qwen3-mini").await;
    let events: Vec<JobEvent> = serde_json::from_slice(&events_b).unwrap();

    // The receipt is a valid signature by `worker_id`, but we claim we
    // dispatched to a DIFFERENT peer → worker-pubkey→PeerId bind fails.
    let impostor_peer = peer_id_of(&NodeIdentity::generate());
    let v = verify_peer_receipt(&receipt_b, &events, manifest_hash, impostor_peer);
    assert_eq!(
        v,
        ReceiptVerification::Failed,
        "receipt from a key not matching the dispatched PeerId must be detected"
    );
}

#[tokio::test]
async fn sec05_commitment_mismatch_is_detected() {
    let worker_id = NodeIdentity::generate();
    let client = NodeIdentity::generate();
    let (events_b, receipt_b, manifest_hash) =
        relay_round_trip(&worker_id, &client, "qwen3-mini").await;
    let mut events: Vec<JobEvent> = serde_json::from_slice(&events_b).unwrap();

    // Tamper with an Output chunk's bytes WITHOUT touching the signed
    // receipt → replayed commitment no longer matches the signature.
    let mut tampered = false;
    for ev in events.iter_mut() {
        if let JobEvent::Output(chunk) = ev {
            chunk.data = bytes::Bytes::from_static(b"tampered-output");
            tampered = true;
            break;
        }
    }
    assert!(
        tampered,
        "round-trip should have produced at least one Output chunk"
    );

    let v = verify_peer_receipt(&receipt_b, &events, manifest_hash, peer_id_of(&worker_id));
    assert_eq!(
        v,
        ReceiptVerification::Failed,
        "tampered output vs signed commitment must be detected"
    );
}

#[tokio::test]
async fn sec05_signed_receipt_result_must_exactly_match_final() {
    let worker_id = NodeIdentity::generate();
    let client = NodeIdentity::generate();
    let (events_b, receipt_b, manifest_hash) =
        relay_round_trip(&worker_id, &client, "qwen3-mini").await;
    let mut events: Vec<JobEvent> = serde_json::from_slice(&events_b).unwrap();
    let final_result = events.iter_mut().find_map(|event| match event {
        JobEvent::Final { result, .. } => Some(result),
        _ => None,
    });
    final_result.expect("honest Final").completion = Completion::Length;

    assert_batch_rejected(
        &receipt_b,
        &events,
        manifest_hash,
        peer_id_of(&worker_id),
        "signed receipt / Final result mismatch",
    );
}

#[tokio::test]
async fn sec05_signed_receipt_with_wrong_job_spec_hash_is_rejected() {
    let worker_id = NodeIdentity::generate();
    let client = NodeIdentity::generate();
    let (events_b, receipt_b, manifest_hash) =
        relay_round_trip(&worker_id, &client, "qwen3-mini").await;
    let events: Vec<JobEvent> = serde_json::from_slice(&events_b).unwrap();
    let honest_receipt: SignedReceipt<JobResult> =
        serde_json::from_slice(&receipt_b).expect("honest receipt");
    let mut wrong_result = honest_receipt.result;
    wrong_result.job_spec_hash = [0x5au8; 32];
    let wrong_receipt = phase_receipt::ReceiptBuilder::new(wrong_result, manifest_hash)
        .sign_with(&worker_id)
        .expect("sign adversarial receipt");
    let wrong_receipt_bytes = serde_json::to_vec(&wrong_receipt).unwrap();

    assert_batch_rejected(
        &wrong_receipt_bytes,
        &events,
        manifest_hash,
        peer_id_of(&worker_id),
        "signed receipt with wrong job_spec_hash",
    );
}

#[tokio::test]
async fn sec05_duplicate_and_missing_final_are_rejected() {
    let worker_id = NodeIdentity::generate();
    let client = NodeIdentity::generate();
    let (events_b, receipt_b, manifest_hash) =
        relay_round_trip(&worker_id, &client, "qwen3-mini").await;
    let events: Vec<JobEvent> = serde_json::from_slice(&events_b).unwrap();
    let final_event = events
        .iter()
        .find(|event| matches!(event, JobEvent::Final { .. }))
        .expect("honest Final")
        .clone();
    let mut duplicate_final = events.clone();
    duplicate_final.push(final_event);
    assert_batch_rejected(
        &receipt_b,
        &duplicate_final,
        manifest_hash,
        peer_id_of(&worker_id),
        "duplicate Final",
    );

    let mut missing_final = events;
    missing_final.retain(|event| !matches!(event, JobEvent::Final { .. }));
    assert_batch_rejected(
        &receipt_b,
        &missing_final,
        manifest_hash,
        peer_id_of(&worker_id),
        "missing Final",
    );
}

#[tokio::test]
async fn sec05_post_final_output_is_rejected() {
    let worker_id = NodeIdentity::generate();
    let client = NodeIdentity::generate();
    let (events_b, receipt_b, manifest_hash) =
        relay_round_trip(&worker_id, &client, "qwen3-mini").await;
    let mut events: Vec<JobEvent> = serde_json::from_slice(&events_b).unwrap();
    let output = events
        .iter()
        .find(|event| matches!(event, JobEvent::Output(_)))
        .expect("honest Output")
        .clone();
    assert!(
        matches!(events.last(), Some(JobEvent::Final { .. })),
        "fixture must end in Final"
    );
    events.push(output);

    assert_batch_rejected(
        &receipt_b,
        &events,
        manifest_hash,
        peer_id_of(&worker_id),
        "post-Final Output",
    );
}

#[tokio::test]
async fn sec05_gapped_reversed_and_duplicate_output_sequences_are_rejected() {
    let worker_id = NodeIdentity::generate();
    let client = NodeIdentity::generate();
    let (events_b, receipt_b, manifest_hash) =
        relay_round_trip(&worker_id, &client, "qwen3-mini").await;
    let events: Vec<JobEvent> = serde_json::from_slice(&events_b).unwrap();
    let output_indices: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| matches!(event, JobEvent::Output(_)).then_some(index))
        .collect();
    assert!(
        output_indices.len() >= 2,
        "fixture needs at least two outputs"
    );
    let worker_peer = peer_id_of(&worker_id);

    let mut gapped = events.clone();
    if let JobEvent::Output(chunk) = &mut gapped[output_indices[0]] {
        chunk.seq = 1;
    }
    assert_batch_rejected(
        &receipt_b,
        &gapped,
        manifest_hash,
        worker_peer,
        "gapped output sequence",
    );

    let mut reversed = events.clone();
    reversed.swap(output_indices[0], output_indices[1]);
    assert_batch_rejected(
        &receipt_b,
        &reversed,
        manifest_hash,
        worker_peer,
        "reversed output sequence",
    );

    let mut duplicate = events;
    let duplicate_output = duplicate[output_indices[0]].clone();
    duplicate.insert(output_indices[0] + 1, duplicate_output);
    assert_batch_rejected(
        &receipt_b,
        &duplicate,
        manifest_hash,
        worker_peer,
        "duplicate output sequence",
    );
}

#[tokio::test]
async fn sec05_missing_receipt_is_unverifiable() {
    // Classification preserves the distinction for observability; the
    // execute boundary below still rejects the batch.
    let v = verify_peer_receipt(&[], &[], [0u8; 32], PeerId::random());
    assert_eq!(v, ReceiptVerification::Unverifiable);
}

#[tokio::test]
async fn sec05_missing_receipt_is_a_hard_failure_at_legacy_execute_boundary() {
    let worker_id = NodeIdentity::generate();
    let client = NodeIdentity::generate();
    let (events_b, _receipt_b, manifest_hash) =
        relay_round_trip(&worker_id, &client, "qwen3-mini").await;
    let events: Vec<JobEvent> = serde_json::from_slice(&events_b).unwrap();

    assert_batch_rejected(
        &[],
        &events,
        manifest_hash,
        peer_id_of(&worker_id),
        "missing receipt",
    );
}

// --- SEC-06: DoS caps + PeerID-bind authz ----------------------------

#[tokio::test]
async fn sec06_peer_id_bind_does_not_replace_operator_authorization() {
    // Peer binding proves attribution, not operator authorization. An
    // empty default allowlist must reject even a self-bound signer.
    let client = NodeIdentity::generate();
    let worker: Arc<dyn DynWorker> = Arc::new(crate::echo::EchoWorker {
        token_delay: std::time::Duration::from_millis(0),
        identity: NodeIdentity::generate(),
    });
    let registry = registry_with_model("qwen3-mini").await;
    // Default config: empty allowlist, allow_unauthenticated = false.
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    let handler = make_inbound_relay_handler(worker, registry, policy);

    let manifest = inference_manifest(&client, &loaded_test_model_cid(), None);
    let bytes = serde_json::to_vec(&manifest).unwrap();
    // Deliver from the client's own PeerId; default-deny still wins.
    let delivering = peer_id_of(&client);
    let resp = handler(delivering, bytes).await;
    match resp {
        JobRelayResponse::Err { reason } => assert!(reason.contains("not authorized")),
        other => panic!("expected default-deny refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn sec06_peer_id_bind_rejects_mismatched_peer() {
    // Same manifest, but delivered from a DIFFERENT PeerId and not on the
    // allowlist → rejected (no bind, no allowlist).
    let client = NodeIdentity::generate();
    let worker: Arc<dyn DynWorker> = Arc::new(EchoWorker::new());
    let registry = registry_with_model("qwen3-mini").await;
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    let handler = make_inbound_relay_handler(worker, registry, policy);

    let manifest = inference_manifest(&client, &loaded_test_model_cid(), None);
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let resp = handler(PeerId::random(), bytes).await;
    match resp {
        JobRelayResponse::Err { reason } => assert!(reason.contains("not authorized")),
        other => panic!("expected Err, got {other:?}"),
    }
}

#[tokio::test]
async fn sec06_oversized_prompt_rejected_before_dispatch() {
    let spy = SpyWorker::new();
    let worker: Arc<dyn DynWorker> = Arc::new(spy.clone());
    let registry = registry_with_model("qwen3-mini").await;
    let config = PolicyConfig {
        allow_unauthenticated_jobs: true,
        ..PolicyConfig::default()
    };
    let policy = Arc::new(PolicyEngine::new_for_tests(config, PolicyState::default()));
    let handler = make_inbound_relay_handler(worker, registry, policy);

    // Build a manifest whose prompt exceeds the server-side cap.
    use phase_manifest::ManifestBuilder;
    use phase_protocol::{InferenceJobSpec, SamplingParams};
    let huge = "x".repeat(MAX_PROMPT_CHARS + 1);
    let client = NodeIdentity::generate();
    let spec = JobSpec::Inference(InferenceJobSpec {
        model_cid: loaded_test_model_cid(),
        messages: vec![],
        prompt: Some(huge),
        resume_from: None,
        sampling: SamplingParams::default(),
        max_tokens: Some(512),
        stream: true,
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
    });
    let manifest = ManifestBuilder::new(spec)
        .expires_at(chrono::Utc::now() + chrono::Duration::minutes(5))
        .sign_with(&client)
        .unwrap();
    let bytes = serde_json::to_vec(&manifest).unwrap();

    let resp = handler(PeerId::random(), bytes).await;
    match resp {
        JobRelayResponse::Err { reason } => assert!(reason.contains("prompt too large")),
        other => panic!("expected Err, got {other:?}"),
    }
    assert_eq!(
        spy.call_count(),
        0,
        "oversized prompt must not reach the worker"
    );
}

#[tokio::test]
async fn inbound_embedding_shape_bounds_reject_before_dispatch() {
    use phase_manifest::ManifestBuilder;
    use phase_protocol::EmbeddingJobSpec;

    let spy = SpyWorker::new();
    let worker: Arc<dyn DynWorker> = Arc::new(spy.clone());
    let registry = registry_with_model("qwen3-mini").await;
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig {
            allow_unauthenticated_jobs: true,
            ..PolicyConfig::default()
        },
        PolicyState::default(),
    ));
    let handler = make_inbound_relay_handler(worker, registry, policy);
    let client = NodeIdentity::generate();

    for input in [
        Vec::new(),
        vec![String::new()],
        vec!["x".repeat(MAX_EMBEDDING_ENTRY_CHARS + 1)],
        vec!["x".to_string(); MAX_EMBEDDING_INPUTS + 1],
        vec!["x".repeat(MAX_EMBEDDING_ENTRY_CHARS); 5],
    ] {
        let manifest = ManifestBuilder::new(JobSpec::Embedding(EmbeddingJobSpec {
            model_cid: loaded_test_model_cid(),
            input,
        }))
        .expires_at(chrono::Utc::now() + chrono::Duration::minutes(5))
        .sign_with(&client)
        .expect("sign embedding");
        let response = handler(
            PeerId::random(),
            serde_json::to_vec(&manifest).expect("encode embedding"),
        )
        .await;
        assert!(matches!(response, JobRelayResponse::Err { .. }));
    }
    assert_eq!(spy.call_count(), 0);
}

#[test]
fn dynamic_remote_concurrency_gate_honors_current_limit() {
    // The shared slot queue reads the remote ceiling on every admission, so
    // a policy reload takes effect without restarting.
    let limit = Arc::new(AtomicUsize::new(2));
    let gate = SlotQueue::new(
        SlotQueueConfig {
            max_active_slots: 8,
            ..SlotQueueConfig::default()
        },
        {
            let limit = Arc::clone(&limit);
            move || limit.load(Ordering::SeqCst)
        },
    );
    let peer = || QueueCaller::Peer(PeerId::random());
    let first = gate.try_acquire(peer()).expect("first permit");
    let second = gate.try_acquire(peer()).expect("second permit");
    assert!(gate.try_acquire(peer()).is_none());

    // A policy reload lowering the limit to 1. Existing work is not killed,
    // but admission is immediately closed until active work drains below
    // the new ceiling.
    limit.store(1, Ordering::SeqCst);
    assert!(gate.try_acquire(peer()).is_none());
    drop(second);
    assert!(gate.try_acquire(peer()).is_none());
    drop(first);
    assert!(gate.try_acquire(peer()).is_some());
    // Local callers are bounded by the slot count, not the remote ceiling.
    let _local = gate.try_acquire(QueueCaller::Local).expect("local slot");
}

#[tokio::test]
async fn sec06_concurrency_cap_rejects_n_plus_one() {
    // A worker that blocks until released, so we can hold N permits and
    // prove the (N+1)th relay is refused busy.
    #[derive(Clone)]
    struct BlockingWorker {
        gate: Arc<tokio::sync::Semaphore>,
        inner: EchoWorker,
    }
    impl phase_protocol::Worker for BlockingWorker {
        fn supported_kinds(&self) -> &[phase_protocol::JobSpecKind] {
            &[phase_protocol::JobSpecKind::Inference]
        }
        async fn execute(
            &self,
            job: SignedManifest<JobSpec>,
        ) -> Result<(JobHandle, JobStream), WorkerError> {
            // Block here until the test releases a gate permit, holding the
            // relay's concurrency permit for the duration.
            let _g = self.gate.acquire().await.unwrap();
            self.inner.execute(job).await
        }
    }

    let gate = Arc::new(tokio::sync::Semaphore::new(0)); // start blocked
    let worker: Arc<dyn DynWorker> = Arc::new(BlockingWorker {
        gate: gate.clone(),
        inner: EchoWorker::new(),
    });
    let registry = registry_with_model("qwen3-mini").await;
    let config = PolicyConfig {
        allow_unauthenticated_jobs: true,
        max_concurrent_remote_jobs: 1,
        ..PolicyConfig::default()
    };
    let policy = Arc::new(PolicyEngine::new_for_tests(config, PolicyState::default()));
    let handler = make_inbound_relay_handler(worker, registry, policy);

    let client = NodeIdentity::generate();
    let m1 = serde_json::to_vec(&inference_manifest(
        &client,
        &loaded_test_model_cid(),
        Some(4),
    ))
    .unwrap();
    let m2 = serde_json::to_vec(&inference_manifest(
        &client,
        &loaded_test_model_cid(),
        Some(4),
    ))
    .unwrap();

    let h1 = handler.clone();
    // First job: spawn it; it will grab the single permit and block in the
    // worker awaiting the gate.
    let job1 = tokio::spawn(async move { h1(PeerId::random(), m1).await });
    // Give job1 time to acquire the permit and enter the worker.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Second job while the first holds the only permit → busy refusal.
    let resp2 = handler(PeerId::random(), m2).await;
    match resp2 {
        JobRelayResponse::Err { reason } => {
            assert!(reason.contains("busy"), "expected busy, got {reason}")
        }
        other => panic!("expected busy Err, got {other:?}"),
    }

    // Release the gate so job1 can finish (and the test doesn't leak).
    gate.add_permits(1);
    let resp1 = job1.await.unwrap();
    assert!(
        matches!(resp1, JobRelayResponse::Ok { .. }),
        "job1 should complete"
    );
}

#[tokio::test(start_paused = true)]
async fn v1_and_v2_share_one_remote_concurrency_gate() {
    #[derive(Clone)]
    struct BlockingWorker {
        gate: Arc<tokio::sync::Semaphore>,
        inner: EchoWorker,
    }
    impl phase_protocol::Worker for BlockingWorker {
        fn supported_kinds(&self) -> &[phase_protocol::JobSpecKind] {
            &[phase_protocol::JobSpecKind::Inference]
        }

        async fn execute(
            &self,
            job: SignedManifest<JobSpec>,
        ) -> Result<(JobHandle, JobStream), WorkerError> {
            let _permit = self.gate.acquire().await.expect("test gate open");
            self.inner.execute(job).await
        }
    }

    let worker_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let worker: Arc<dyn DynWorker> = Arc::new(BlockingWorker {
        gate: worker_gate.clone(),
        inner: EchoWorker::new(),
    });
    let registry = registry_with_model("qwen3-mini").await;
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig {
            allow_unauthenticated_jobs: true,
            max_concurrent_remote_jobs: 1,
            ..PolicyConfig::default()
        },
        PolicyState::default(),
    ));
    let handlers = make_inbound_relay_handlers(worker, registry, policy);
    let client = NodeIdentity::generate();
    let v2_manifest = inference_manifest(&client, &loaded_test_model_cid(), Some(4));
    let v2_job_id = v2_manifest.manifest_hash().expect("manifest hash");
    let v2_payload = serde_json::to_vec(&v2_manifest).expect("encode manifest");
    let v1_payload = serde_json::to_vec(&inference_manifest(
        &client,
        &loaded_test_model_cid(),
        Some(4),
    ))
    .expect("encode manifest");
    let (_controls_tx, controls_rx) = tokio::sync::mpsc::channel(1);
    let (frames_tx, mut frames_rx) = tokio::sync::mpsc::channel(8);
    let stream_handler = handlers.stream.clone();

    let v2_task = tokio::spawn(async move {
        stream_handler(
            PeerId::random(),
            JobRelayStreamOpen {
                schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                job_id: v2_job_id,
                payload: v2_payload,
                deadline_unix_ms: unix_time_ms() + 60_000,
                idle_timeout_ms: 30_000,
            },
            controls_rx,
            frames_tx,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let response = (handlers.batch)(PeerId::random(), v1_payload).await;
    assert!(matches!(
        response,
        JobRelayResponse::Err { ref reason } if reason.contains("busy")
    ));

    let accepted = tokio::time::timeout(Duration::from_secs(16), frames_rx.recv())
        .await
        .expect("v2 unblocks")
        .expect("v2 sends decision");
    assert!(matches!(accepted.kind, JobRelayStreamFrameKind::Accepted));
    assert_eq!(accepted.sequence, 0);
    for sequence in 1..=2 {
        let frame = tokio::time::timeout(Duration::from_secs(16), frames_rx.recv())
            .await
            .expect("keepalive arrives before the idle deadline")
            .expect("v2 emits a loading update");
        assert_eq!(frame.sequence, sequence);
        let JobRelayStreamFrameKind::Event {
            payload,
            terminal: false,
        } = frame.kind
        else {
            panic!("expected nonterminal progress, got {:?}", frame.kind);
        };
        assert!(matches!(
            serde_json::from_slice::<JobEvent>(&payload).unwrap(),
            JobEvent::Progress(progress) if progress.kind == "model_load"
        ));
    }
    worker_gate.add_permits(1);
    let mut receipt_seen = false;
    while let Some(frame) = frames_rx.recv().await {
        receipt_seen |= matches!(frame.kind, JobRelayStreamFrameKind::Receipt { .. });
    }
    assert!(receipt_seen, "cold load should finish with a receipt");
    v2_task.await.expect("v2 handler exits and releases permit");
}

#[tokio::test]
async fn v1_and_v2_share_one_remote_manifest_replay_cache() {
    let worker: Arc<dyn DynWorker> = Arc::new(EchoWorker::new());
    let registry = registry_with_model("qwen3-mini").await;
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig {
            allow_unauthenticated_jobs: true,
            ..PolicyConfig::default()
        },
        PolicyState::default(),
    ));
    let handlers = make_inbound_relay_handlers(worker, registry, policy);
    let client = NodeIdentity::generate();
    let manifest = inference_manifest(&client, &loaded_test_model_cid(), Some(4));
    let job_id = manifest.manifest_hash().expect("manifest hash");
    let payload = serde_json::to_vec(&manifest).expect("encode manifest");

    let first = (handlers.batch)(PeerId::random(), payload.clone()).await;
    assert!(matches!(first, JobRelayResponse::Ok { .. }));

    let (_controls_tx, controls_rx) = tokio::sync::mpsc::channel(1);
    let (frames_tx, mut frames_rx) = tokio::sync::mpsc::channel(2);
    (handlers.stream)(
        PeerId::random(),
        JobRelayStreamOpen {
            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
            job_id,
            payload,
            deadline_unix_ms: unix_time_ms() + 5_000,
            idle_timeout_ms: 1_000,
        },
        controls_rx,
        frames_tx,
    )
    .await;

    let rejection = frames_rx.recv().await.expect("replay rejection");
    assert!(matches!(
        rejection.kind,
        JobRelayStreamFrameKind::Rejected { ref reason }
            if reason.contains("replay")
    ));
    assert!(frames_rx.recv().await.is_none());
}

#[tokio::test]
async fn inbound_v1_and_v2_enforce_absolute_whole_job_deadlines() {
    #[derive(Clone)]
    struct NeverEndingWorker;

    impl phase_protocol::Worker for NeverEndingWorker {
        fn supported_kinds(&self) -> &[phase_protocol::JobSpecKind] {
            &[phase_protocol::JobSpecKind::Inference]
        }

        async fn execute(
            &self,
            job: SignedManifest<JobSpec>,
        ) -> Result<(JobHandle, JobStream), WorkerError> {
            let hash = job
                .manifest_hash()
                .map_err(|error| WorkerError::BadManifest(error.to_string()))?;
            let (handle, _producer) = JobHandle::new(JobId(hash));
            Ok((handle, Box::pin(futures::stream::pending())))
        }
    }

    let worker: Arc<dyn DynWorker> = Arc::new(NeverEndingWorker);
    let registry = registry_with_model("qwen3-mini").await;
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig {
            allow_unauthenticated_jobs: true,
            max_concurrent_remote_jobs: 2,
            ..PolicyConfig::default()
        },
        PolicyState::default(),
    ));
    let context = InboundRelayContext::new(worker, registry, policy);

    let v1 = make_inbound_relay_handler_with_context_and_timeout(
        context.clone(),
        Duration::from_millis(25),
    );
    let first_client = NodeIdentity::generate();
    let first = inference_manifest(&first_client, &loaded_test_model_cid(), Some(4));
    let started = TokioInstant::now();
    let response = v1(
        PeerId::random(),
        serde_json::to_vec(&first).expect("encode v1 manifest"),
    )
    .await;
    assert!(matches!(
        response,
        JobRelayResponse::Err { ref reason } if reason.contains("drain deadline")
    ));
    assert!(started.elapsed() < Duration::from_secs(1));

    let v2 = make_inbound_relay_stream_handler_with_context(context);
    let second_client = NodeIdentity::generate();
    let second = inference_manifest(&second_client, &loaded_test_model_cid(), Some(4));
    let job_id = second.manifest_hash().expect("v2 manifest hash");
    let (_controls_tx, controls_rx) = tokio::sync::mpsc::channel(1);
    let (frames_tx, mut frames_rx) = tokio::sync::mpsc::channel(4);
    v2(
        PeerId::random(),
        JobRelayStreamOpen {
            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
            job_id,
            payload: serde_json::to_vec(&second).expect("encode v2 manifest"),
            deadline_unix_ms: unix_time_ms() + 30,
            idle_timeout_ms: 250,
        },
        controls_rx,
        frames_tx,
    )
    .await;
    let accepted = frames_rx.recv().await.expect("v2 accepted frame");
    assert!(matches!(accepted.kind, JobRelayStreamFrameKind::Accepted));
    let failed = frames_rx.recv().await.expect("v2 deadline frame");
    assert!(matches!(
        failed.kind,
        JobRelayStreamFrameKind::Failed { ref reason } if reason.contains("deadline")
    ));
    assert!(frames_rx.recv().await.is_none());
}

fn discovery_for(identity: &NodeIdentity) -> Arc<Discovery> {
    Arc::new(
        Discovery::new(phase_net::DiscoveryConfig {
            identity: Some(identity.clone()),
            ..phase_net::DiscoveryConfig::default()
        })
        .unwrap(),
    )
}

async fn dial_loopback_fixture(client: &Discovery, worker: &Discovery) {
    worker.listen("/ip4/127.0.0.1/tcp/0").await.unwrap();
    let address = timeout(Duration::from_secs(3), async {
        loop {
            if let Some(address) = worker.listen_addrs().await.unwrap().into_iter().next() {
                break address;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("worker listen address");
    client
        .dial_peer(&format!("{address}/p2p/{}", worker.local_peer_id()))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_two_peer_router_streams_before_completion_and_verifies_receipt() {
    #[derive(Clone)]
    struct GateAfterFirstOutputWorker {
        inner: EchoWorker,
        release: Arc<tokio::sync::Semaphore>,
        waiting_after_first: Arc<std::sync::atomic::AtomicBool>,
    }

    impl phase_protocol::Worker for GateAfterFirstOutputWorker {
        fn supported_kinds(&self) -> &[phase_protocol::JobSpecKind] {
            phase_protocol::Worker::supported_kinds(&self.inner)
        }

        async fn execute(
            &self,
            job: SignedManifest<JobSpec>,
        ) -> Result<(JobHandle, JobStream), WorkerError> {
            let (handle, mut inner_stream) = self.inner.execute(job).await?;
            let release = self.release.clone();
            let waiting_after_first = self.waiting_after_first.clone();
            let gated_stream: JobStream = Box::pin(stream! {
                let mut gated = false;
                while let Some(event) = futures::StreamExt::next(&mut inner_stream).await {
                    let gate_after_event = !gated && matches!(event, JobEvent::Output(_));
                    yield event;
                    if gate_after_event {
                        gated = true;
                        waiting_after_first.store(true, std::sync::atomic::Ordering::Release);
                        let _permit = release.acquire().await.expect("test gate remains open");
                    }
                }
            });
            Ok((handle, gated_stream))
        }
    }

    let client_identity = NodeIdentity::generate();
    let worker_identity = NodeIdentity::generate();
    let client_net = discovery_for(&client_identity);
    let worker_net = discovery_for(&worker_identity);
    let worker_peer = *worker_net.local_peer_id();
    dial_loopback_fixture(&client_net, &worker_net).await;

    let worker_registry = registry_with_model("qwen3-mini").await;
    let client_pubkey = {
        let manifest = inference_manifest(&client_identity, &loaded_test_model_cid(), Some(512));
        manifest.signer_pubkey
    };
    let worker_policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig {
            authorized_submitters: vec![client_pubkey],
            ..PolicyConfig::default()
        },
        PolicyState::default(),
    ));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let waiting_after_first = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker: Arc<dyn DynWorker> = Arc::new(GateAfterFirstOutputWorker {
        inner: EchoWorker {
            token_delay: Duration::ZERO,
            identity: worker_identity.clone(),
        },
        release: release.clone(),
        waiting_after_first: waiting_after_first.clone(),
    });
    worker_net
        .set_job_relay_stream_handler(Some(make_inbound_relay_stream_handler(
            worker,
            worker_registry,
            worker_policy,
        )))
        .unwrap();

    let client_registry = Arc::new(ModelRegistry::new(
        client_identity.clone(),
        Arc::new(MockDht::default()) as Arc<dyn DhtTransport>,
    ));
    let client_policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    let router = Router::new(
        None,
        client_registry,
        client_policy,
        client_identity.clone(),
        client_net,
    )
    .with_remote_access(None, true);
    let manifest = {
        use phase_manifest::ManifestBuilder;
        use phase_protocol::{ChatMessage, ChatRole, InferenceJobSpec, SamplingParams};
        ManifestBuilder::new(JobSpec::Inference(InferenceJobSpec {
            model_cid: loaded_test_model_cid(),
            messages: vec![ChatMessage {
                role: ChatRole::User,
                content: "stream".to_string(),
                images: vec![],
                tool_calls: Vec::new(),
                tool_call_id: None,
                name: None,
            }],
            prompt: None,
            resume_from: None,
            sampling: SamplingParams::default(),
            max_tokens: Some(512),
            stream: true,
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
        }))
        .expires_at(chrono::Utc::now() + chrono::Duration::minutes(5))
        .sign_with(&client_identity)
        .unwrap()
    };

    let (handle, mut stream, verification) = router
        .execute_via_peer(worker_peer, manifest)
        .await
        .unwrap();
    assert_eq!(verification, ReceiptVerification::Pending);
    let first = futures::StreamExt::next(&mut stream)
        .await
        .expect("first live event");
    assert!(matches!(first, JobEvent::Output(_)));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !waiting_after_first.load(std::sync::atomic::Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("serving worker reaches deterministic post-output gate");
    // The serving worker cannot produce a second event or its terminal
    // receipt until this permit is released. Observing the first output
    // while the gate is still closed proves it crossed the real libp2p
    // stream before job completion, without depending on wall-clock
    // delays or how Linux scheduled the transport tasks.
    assert_eq!(release.available_permits(), 0);
    release.add_permits(1);

    let mut output_count = 1_u64;
    let mut saw_final = false;
    while let Some(event) = futures::StreamExt::next(&mut stream).await {
        match event {
            JobEvent::Output(_) => output_count += 1,
            JobEvent::Final { result, error } => {
                assert_eq!(result.completion, Completion::Stop);
                assert!(error.is_none());
                saw_final = true;
            }
            _ => {}
        }
    }
    assert_eq!(output_count, 6);
    assert!(saw_final);
    let receipt = handle.finish().await.expect("verified live receipt");
    receipt.verify().unwrap();
    assert_eq!(receipt.worker_pubkey, worker_net.public_key_hex());
}

#[test]
fn sec06_hex_decode_32_roundtrip_and_rejects_bad_input() {
    let id = NodeIdentity::generate();
    let hex = {
        let b = id.verifying_key().to_bytes();
        let mut s = String::new();
        for byte in b {
            s.push_str(&format!("{byte:02x}"));
        }
        s
    };
    assert_eq!(hex_decode_32(&hex), Some(id.verifying_key().to_bytes()));
    assert_eq!(hex_decode_32("zz"), None); // wrong length
    assert_eq!(hex_decode_32(&"g".repeat(64)), None); // non-hex nibble
}

// ---------------------------------------------------------------------------
// Tool calling
// ---------------------------------------------------------------------------

fn tool_inference_spec(model_cid: &str) -> phase_protocol::InferenceJobSpec {
    use phase_protocol::{
        ChatMessage, ChatRole, InferenceJobSpec, SamplingParams, ToolDefinition,
        ToolFunctionDefinition,
    };
    InferenceJobSpec {
        model_cid: model_cid.to_string(),
        messages: vec![ChatMessage {
            role: ChatRole::User,
            content: "weather in Austin?".to_string(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }],
        prompt: None,
        resume_from: None,
        sampling: SamplingParams::default(),
        max_tokens: Some(64),
        stream: true,
        tools: ["get_weather", "get_time"]
            .into_iter()
            .map(|name| ToolDefinition {
                r#type: "function".to_string(),
                function: ToolFunctionDefinition {
                    name: name.to_string(),
                    description: Some(format!("{name} tool")),
                    parameters_json: Some(r#"{"type":"object"}"#.to_string()),
                },
            })
            .collect(),
        tool_choice: None,
        parallel_tool_calls: None,
    }
}

fn signed_tool_manifest(
    client: &NodeIdentity,
    spec: phase_protocol::InferenceJobSpec,
) -> SignedManifest<JobSpec> {
    phase_manifest::ManifestBuilder::new(JobSpec::Inference(spec))
        .expires_at(chrono::Utc::now() + chrono::Duration::minutes(5))
        .sign_with(client)
        .unwrap()
}

async fn registry_with_backend(model_id: &str, backend: &str) -> Arc<ModelRegistry> {
    let registry = Arc::new(ModelRegistry::new(
        NodeIdentity::generate(),
        Arc::new(MockDht::default()) as Arc<dyn DhtTransport>,
    ));
    let mut caps = sample_caps(model_id, 1);
    caps.backend = backend.to_string();
    registry.advertise_loaded(caps).await.unwrap();
    registry
}

#[tokio::test]
async fn tool_routing_selects_only_llama_cpp_local_backends() {
    let policy = || {
        Arc::new(PolicyEngine::new_for_tests(
            PolicyConfig::default(),
            PolicyState::default(),
        ))
    };
    let llama = Router::new(
        Some(Arc::new(EchoWorker::new())),
        registry_with_backend("qwen3-mini", "llama.cpp").await,
        policy(),
        NodeIdentity::generate(),
        build_test_discovery(),
    );
    for local_only in [false, true] {
        let (decision, cid) = llama
            .route_with_requirements("qwen3-mini", local_only, true)
            .await;
        assert!(matches!(decision.via, RouteVia::Local), "{decision:?}");
        assert_eq!(cid, Some(ModelCid([1; 32])));
    }

    let mlx = Router::new(
        Some(Arc::new(EchoWorker::new())),
        registry_with_backend("qwen3-mini", "mlx").await,
        policy(),
        NodeIdentity::generate(),
        build_test_discovery(),
    );
    // Text-only requests are unaffected by the capability filter.
    let (decision, _) = mlx
        .route_with_requirements("qwen3-mini", false, false)
        .await;
    assert!(matches!(decision.via, RouteVia::Local));
    for local_only in [false, true] {
        let (decision, cid) = mlx
            .route_with_requirements("qwen3-mini", local_only, true)
            .await;
        match &decision.via {
            RouteVia::Refused { reason } => {
                assert!(tools::is_tool_backend_refusal(reason), "{reason}");
            }
            other => panic!("expected tool-backend refusal, got {other:?}"),
        }
        assert!(cid.is_none());
    }
}

#[tokio::test]
async fn tool_routing_filters_remote_candidates_by_backend() {
    let transport = Arc::new(MockDht::default());
    let caps = sample_caps("qwen3-big", 9);
    let cid = caps.model_cid;
    let llama_peer = NodeIdentity::generate();
    let mlx_peer = NodeIdentity::generate();
    for (peer, backend) in [(&mlx_peer, "mlx"), (&llama_peer, "llama.cpp")] {
        let mut advertised = sample_caps("qwen3-big", 9);
        advertised.backend = backend.to_string();
        let bytes = crate::registry::SignedModelAdvertisement::sign(advertised, peer)
            .unwrap()
            .encode()
            .unwrap();
        transport
            .store
            .lock()
            .unwrap()
            .entry(cid.dht_key())
            .or_default()
            .push(bytes);
    }
    // The consume-only registry learns name -> CID from its loaded set, which
    // also publishes its own (MLX) advertisement into the shared DHT.
    let identity = NodeIdentity::generate();
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport.clone() as _));
    let mut local_caps = caps;
    local_caps.backend = "mlx".to_string();
    registry.advertise_loaded(local_caps).await.unwrap();
    let router = Router::new(
        None,
        registry,
        Arc::new(PolicyEngine::new_for_tests(
            PolicyConfig::default(),
            PolicyState::default(),
        )),
        identity,
        build_test_discovery(),
    )
    .with_remote_access(None, true);

    let (text, _) = router
        .route_with_requirements("qwen3-big", false, false)
        .await;
    assert!(matches!(text.via, RouteVia::Peer { .. }), "{:?}", text.via);
    assert_eq!(
        1 + text.fallback_peers.len(),
        3,
        "text routing keeps every advertised backend"
    );

    let (tools_route, selected) = router
        .route_with_requirements("qwen3-big", false, true)
        .await;
    assert!(
        matches!(tools_route.via, RouteVia::Peer { peer_id } if peer_id == peer_id_of(&llama_peer)),
        "{:?}",
        tools_route.via
    );
    assert!(tools_route.fallback_peers.is_empty());
    assert_eq!(selected, Some(cid));
}

#[test]
fn tool_call_completions_count_as_verified_successful_work() {
    assert_eq!(
        completion_outcome(&Completion::ToolCalls),
        EvidenceOutcome::VerifiedSuccessfulCompletion
    );
    assert_eq!(
        completion_outcome(&Completion::Stop),
        EvidenceOutcome::VerifiedSuccessfulCompletion
    );
}

#[test]
fn spot_checks_never_sample_tool_calling_requests() {
    let client = NodeIdentity::generate();
    let eligible = deterministic_inference_manifest(&client, &loaded_test_model_cid());
    assert!(validate_redundant_job_eligibility(&eligible.payload).is_ok());

    let JobSpec::Inference(mut spec) = eligible.payload else {
        unreachable!("deterministic manifest is inference");
    };
    spec.tools = tool_inference_spec(&loaded_test_model_cid()).tools;
    let error = validate_redundant_job_eligibility(&JobSpec::Inference(spec))
        .expect_err("tool requests are excluded from spot checks");
    assert!(error.to_string().contains("tool-calling"), "{error}");
}

#[tokio::test]
async fn inbound_relay_enforces_tool_bounds_and_backend_before_dispatch() {
    let client = NodeIdentity::generate();
    let config = PolicyConfig {
        allow_unauthenticated_jobs: true,
        ..PolicyConfig::default()
    };
    let relay = |spy: SpyWorker, registry: Arc<ModelRegistry>| {
        make_inbound_relay_handler(
            Arc::new(spy) as Arc<dyn DynWorker>,
            registry,
            Arc::new(PolicyEngine::new_for_tests(
                config.clone(),
                PolicyState::default(),
            )),
        )
    };

    let mut too_many = tool_inference_spec(&loaded_test_model_cid());
    too_many.tools = (0..=tools::MAX_TOOLS_PER_REQUEST)
        .map(|i| {
            let mut tool = too_many.tools[0].clone();
            tool.function.name = format!("t{i}");
            tool
        })
        .collect();
    let mut bad_args = tool_inference_spec(&loaded_test_model_cid());
    bad_args.messages.push(phase_protocol::ChatMessage {
        role: phase_protocol::ChatRole::Assistant,
        content: String::new(),
        images: Vec::new(),
        tool_calls: vec![tools::test_support::call("c1", "get_weather", "[1]")],
        tool_call_id: None,
        name: None,
    });
    let mut oversized = tool_inference_spec(&loaded_test_model_cid());
    oversized.messages[0].content = "x".repeat(tools::MAX_COMBINED_INPUT_BYTES);

    for (spec, expected) in [
        (too_many, "tool count"),
        (bad_args, "JSON object"),
        (oversized, "tool request input exceeds"),
    ] {
        let spy = SpyWorker::new();
        let handler = relay(spy.clone(), registry_with_model("qwen3-mini").await);
        let bytes = serde_json::to_vec(&signed_tool_manifest(&client, spec)).unwrap();
        match handler(PeerId::random(), bytes).await {
            JobRelayResponse::Err { reason } => assert!(reason.contains(expected), "{reason}"),
            other => panic!("expected rejection containing {expected:?}, got {other:?}"),
        }
        assert_eq!(spy.call_count(), 0, "{expected}: must not reach the worker");
    }

    // A valid tool request for a model this peer serves on MLX is refused
    // at admission instead of being dispatched to a backend that cannot
    // honour it.
    let spy = SpyWorker::new();
    let handler = relay(
        spy.clone(),
        registry_with_backend("qwen3-mini", "mlx").await,
    );
    let bytes = serde_json::to_vec(&signed_tool_manifest(
        &client,
        tool_inference_spec(&loaded_test_model_cid()),
    ))
    .unwrap();
    match handler(PeerId::random(), bytes).await {
        JobRelayResponse::Err { reason } => assert!(reason.contains("tool calling"), "{reason}"),
        other => panic!("expected backend refusal, got {other:?}"),
    }
    assert_eq!(spy.call_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_remote_tool_call_streams_and_receipt_replays_tool_chunks() {
    let client_identity = NodeIdentity::generate();
    let worker_identity = NodeIdentity::generate();
    let client_net = discovery_for(&client_identity);
    let worker_net = discovery_for(&worker_identity);
    let worker_peer = *worker_net.local_peer_id();
    dial_loopback_fixture(&client_net, &worker_net).await;

    let manifest = signed_tool_manifest(
        &client_identity,
        tool_inference_spec(&loaded_test_model_cid()),
    );
    let worker_policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig {
            authorized_submitters: vec![manifest.signer_pubkey.clone()],
            ..PolicyConfig::default()
        },
        PolicyState::default(),
    ));
    let script = tools::test_support::ScriptedToolWorker::weather(worker_identity.clone());
    worker_net
        .set_job_relay_stream_handler(Some(make_inbound_relay_stream_handler(
            Arc::new(script.clone()) as Arc<dyn DynWorker>,
            registry_with_model("qwen3-mini").await,
            worker_policy,
        )))
        .unwrap();

    let router = Router::new(
        None,
        Arc::new(ModelRegistry::new(
            client_identity.clone(),
            Arc::new(MockDht::default()) as Arc<dyn DhtTransport>,
        )),
        Arc::new(PolicyEngine::new_for_tests(
            PolicyConfig::default(),
            PolicyState::default(),
        )),
        client_identity.clone(),
        client_net,
    )
    .with_remote_access(None, true);
    let (handle, mut stream, verification) = router
        .execute_via_peer(worker_peer, manifest)
        .await
        .unwrap();
    assert_eq!(verification, ReceiptVerification::Pending);

    let mut replay = CommitmentAccumulator::new();
    let mut kinds = Vec::new();
    let mut emitted_calls = Vec::new();
    let mut final_completion = None;
    while let Some(event) = futures::StreamExt::next(&mut stream).await {
        match event {
            JobEvent::Output(chunk) => {
                replay.update(&chunk);
                if chunk.kind == phase_protocol::OUTPUT_CHUNK_KIND_TOOL_CALL {
                    emitted_calls.push(
                        serde_json::from_slice::<phase_protocol::ToolCall>(&chunk.data).unwrap(),
                    );
                }
                kinds.push(chunk.kind);
            }
            JobEvent::Final { result, error } => {
                assert!(error.is_none());
                final_completion = Some(result.completion);
            }
            _ => {}
        }
    }
    assert_eq!(kinds, ["token", "token", "tool_call", "tool_call"]);
    assert_eq!(emitted_calls, script.calls);
    assert_eq!(final_completion, Some(Completion::ToolCalls));

    let receipt = handle.finish().await.expect("verified remote tool receipt");
    receipt.verify().unwrap();
    assert_eq!(receipt.worker_pubkey, worker_net.public_key_hex());
    assert_eq!(receipt.result.completion, Completion::ToolCalls);
    assert_eq!(
        (
            receipt.result.output_commitment,
            receipt.result.output_chunk_count
        ),
        replay.finalize(),
        "requester replay of the relayed tool-call chunks reproduces the signed commitment"
    );
}

/// Run one tool manifest against a scripted remote worker over a real
/// two-peer libp2p v2 relay; return the requester's events and receipt.
async fn v2_tool_relay(
    script_for: impl FnOnce(NodeIdentity) -> tools::test_support::ScriptedToolWorker,
) -> (Vec<JobEvent>, Result<SignedReceipt<JobResult>, WorkerError>) {
    let client_identity = NodeIdentity::generate();
    let worker_identity = NodeIdentity::generate();
    let client_net = discovery_for(&client_identity);
    let worker_net = discovery_for(&worker_identity);
    let worker_peer = *worker_net.local_peer_id();
    dial_loopback_fixture(&client_net, &worker_net).await;

    let manifest = signed_tool_manifest(
        &client_identity,
        tool_inference_spec(&loaded_test_model_cid()),
    );
    let worker_policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig {
            authorized_submitters: vec![manifest.signer_pubkey.clone()],
            ..PolicyConfig::default()
        },
        PolicyState::default(),
    ));
    worker_net
        .set_job_relay_stream_handler(Some(make_inbound_relay_stream_handler(
            Arc::new(script_for(worker_identity)) as Arc<dyn DynWorker>,
            registry_with_model("qwen3-mini").await,
            worker_policy,
        )))
        .unwrap();
    let router = Router::new(
        None,
        Arc::new(ModelRegistry::new(
            client_identity.clone(),
            Arc::new(MockDht::default()) as Arc<dyn DhtTransport>,
        )),
        Arc::new(PolicyEngine::new_for_tests(
            PolicyConfig::default(),
            PolicyState::default(),
        )),
        client_identity,
        client_net,
    )
    .with_remote_access(None, true);
    let (handle, stream, _) = router
        .execute_via_peer(worker_peer, manifest)
        .await
        .unwrap();
    let events = futures::StreamExt::collect::<Vec<_>>(stream).await;
    (events, handle.finish().await)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_requester_rejects_signed_tool_calls_that_violate_the_request() {
    // The peer's receipt is genuine and binds the stream, but it calls a
    // function the request never declared: no verified success is recorded,
    // no receipt is surfaced, and the terminal is an error.
    let (events, receipt) = v2_tool_relay(|identity| {
        let mut script = tools::test_support::ScriptedToolWorker::weather(identity);
        script.calls = vec![tools::test_support::call(
            "call_x",
            "delete_everything",
            "{}",
        )];
        script
    })
    .await;
    let Some(JobEvent::Final { result, error }) = events.last() else {
        panic!("missing terminal event");
    };
    assert_eq!(result.completion, Completion::Error);
    assert!(
        error
            .as_deref()
            .is_some_and(|e| e.contains("violates the request")),
        "{error:?}"
    );
    assert!(
        receipt.is_err(),
        "a contract-violating receipt is never delivered"
    );

    // A `tool_calls` terminal with no calls is rejected the same way.
    let (events, receipt) = v2_tool_relay(|identity| {
        let mut script = tools::test_support::ScriptedToolWorker::weather(identity);
        script.calls.clear();
        script
    })
    .await;
    assert!(matches!(
        events.last(),
        Some(JobEvent::Final { result, .. }) if result.completion == Completion::Error
    ));
    assert!(receipt.is_err());
}

#[test]
fn batch_tool_outcome_applies_the_request_contract() {
    let spec = tool_inference_spec(&loaded_test_model_cid());
    let chunk = |seq: u64, call: &phase_protocol::ToolCall| {
        JobEvent::Output(phase_protocol::OutputChunk {
            kind: phase_protocol::OUTPUT_CHUNK_KIND_TOOL_CALL.to_string(),
            data: serde_json::to_vec(call).unwrap().into(),
            seq,
        })
    };
    let good = tools::test_support::call("c1", "get_weather", "{}");
    let rogue = tools::test_support::call("c2", "delete_everything", "{}");
    assert!(batch_tool_outcome(&spec, &[chunk(0, &good)], &Completion::ToolCalls).is_ok());
    assert!(batch_tool_outcome(&spec, &[chunk(0, &rogue)], &Completion::ToolCalls).is_err());
    assert!(batch_tool_outcome(&spec, &[chunk(0, &good)], &Completion::Stop).is_err());
    assert!(batch_tool_outcome(&spec, &[], &Completion::ToolCalls).is_err());
    assert!(batch_tool_outcome(&spec, &[], &Completion::Stop).is_ok());
}

// --- Shared slot queue: local dispatch and inbound relays ----------------

use super::queue::test_support::HeldWorker;

fn one_slot_queue(config: SlotQueueConfig) -> Arc<SlotQueue> {
    SlotQueue::new(config, || 4)
}

async fn queued_router(worker: Arc<dyn DynWorker>, queue: Arc<SlotQueue>) -> Router {
    let identity = NodeIdentity::generate();
    let transport: Arc<dyn DhtTransport> = Arc::new(MockDht::default());
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport));
    registry
        .advertise_loaded(sample_caps("qwen3-mini", 1))
        .await
        .expect("advertise");
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    Router::new(
        Some(worker),
        registry,
        policy,
        identity,
        build_test_discovery(),
    )
    .with_slot_queue(queue)
}

async fn next_job_event(stream: &mut JobStream) -> JobEvent {
    timeout(Duration::from_secs(5), futures::StreamExt::next(stream))
        .await
        .expect("job event in time")
        .expect("job stream still open")
}

fn queue_position_of(event: &JobEvent) -> Option<(u32, u32)> {
    match event {
        JobEvent::Progress(progress) => {
            queue::parse_queued_progress(progress).map(|status| (status.position, status.depth))
        }
        _ => None,
    }
}

/// Drain a stream, returning the terminal event.
async fn drain_to_final(stream: &mut JobStream) -> (JobResult, Option<String>) {
    let mut terminal = None;
    while let Some(event) = timeout(Duration::from_secs(10), futures::StreamExt::next(stream))
        .await
        .expect("stream progresses")
    {
        if let JobEvent::Final { result, error } = event {
            terminal = Some((result, error));
        }
    }
    terminal.expect("terminal event")
}

#[tokio::test]
async fn local_dispatch_waits_in_fifo_order_and_reports_its_position() {
    let worker = HeldWorker::new();
    let queue = one_slot_queue(SlotQueueConfig::default());
    let router = queued_router(Arc::new(worker.clone()), Arc::clone(&queue)).await;
    let decision = router.route("qwen3-mini", false).await;
    assert!(matches!(decision.via, RouteVia::Local));
    let client = NodeIdentity::generate();
    let manifest = || inference_manifest(&client, &loaded_test_model_cid(), Some(4));

    let (_first_handle, mut first, _) = router.execute(&decision, manifest()).await.unwrap();
    assert_eq!(worker.calls(), 1);
    let second_manifest = manifest();
    let second_hash = second_manifest.manifest_hash().unwrap();
    // Queued: the router returns at once instead of waiting for the slot.
    let (second_handle, mut second, verification) = timeout(
        Duration::from_secs(1),
        router.execute(&decision, second_manifest),
    )
    .await
    .expect("a queued job returns immediately")
    .unwrap();
    assert_eq!(verification, ReceiptVerification::Local);
    assert_eq!(second_handle.job_id().0, second_hash);
    assert_eq!(
        queue_position_of(&next_job_event(&mut second).await),
        Some((1, 1))
    );
    let (_third_handle, mut third, _) = router.execute(&decision, manifest()).await.unwrap();
    assert_eq!(
        queue_position_of(&next_job_event(&mut third).await),
        Some((2, 2))
    );
    // The second job learns the queue grew behind it.
    assert_eq!(
        queue_position_of(&next_job_event(&mut second).await),
        Some((1, 2))
    );
    assert_eq!(worker.calls(), 1, "queued jobs must not reach the worker");
    assert_eq!(queue.stats().queued, 2);

    // Finishing the running job hands the slot to the oldest waiter.
    worker.release_one();
    let (result, _) = drain_to_final(&mut first).await;
    assert_eq!(result.completion, Completion::Stop);
    assert!(matches!(
        next_job_event(&mut second).await,
        JobEvent::Progress(progress) if progress.kind == queue::DISPATCHED_PROGRESS_KIND
    ));
    assert_eq!(
        queue_position_of(&next_job_event(&mut third).await),
        Some((1, 1))
    );

    worker.release_one();
    let (result, error) = drain_to_final(&mut second).await;
    assert_eq!(worker.calls(), 2);
    assert_eq!(result.completion, Completion::Stop, "{error:?}");
    // The worker's own signed receipt is relayed through the queued handle.
    let receipt = second_handle.finish().await.expect("relayed receipt");
    receipt.verify().expect("worker signature");
    assert_eq!(receipt.result.job_spec_hash, second_hash);

    worker.release_one();
    let (result, _) = drain_to_final(&mut third).await;
    assert_eq!(result.completion, Completion::Stop);
    assert_eq!(queue.stats().active_slots, 0);
    assert_eq!(queue.stats().queued, 0);
}

#[tokio::test]
async fn a_full_local_queue_is_a_capacity_error() {
    let worker = HeldWorker::new();
    let queue = one_slot_queue(SlotQueueConfig {
        max_queue_depth: 1,
        ..SlotQueueConfig::default()
    });
    let router = queued_router(Arc::new(worker.clone()), Arc::clone(&queue)).await;
    let decision = router.route("qwen3-mini", false).await;
    let client = NodeIdentity::generate();
    let manifest = || inference_manifest(&client, &loaded_test_model_cid(), Some(4));

    let _running = router.execute(&decision, manifest()).await.unwrap();
    let _waiting = router.execute(&decision, manifest()).await.unwrap();
    assert!(matches!(
        router.execute(&decision, manifest()).await,
        Err(RouterError::Worker(WorkerError::Capacity))
    ));
    assert_eq!(worker.calls(), 1);
}

#[tokio::test]
async fn cancelling_or_dropping_a_queued_local_job_gives_up_its_place() {
    let worker = HeldWorker::new();
    let queue = one_slot_queue(SlotQueueConfig::default());
    let router = queued_router(Arc::new(worker.clone()), Arc::clone(&queue)).await;
    let decision = router.route("qwen3-mini", false).await;
    let client = NodeIdentity::generate();
    let manifest = || inference_manifest(&client, &loaded_test_model_cid(), Some(4));

    let (_h1, mut first, _) = router.execute(&decision, manifest()).await.unwrap();
    let (h2, mut second, _) = router.execute(&decision, manifest()).await.unwrap();
    assert_eq!(
        queue_position_of(&next_job_event(&mut second).await),
        Some((1, 1))
    );
    let (_h3, mut third, _) = router.execute(&decision, manifest()).await.unwrap();
    assert_eq!(
        queue_position_of(&next_job_event(&mut third).await),
        Some((2, 2))
    );
    let (_h4, mut fourth, _) = router.execute(&decision, manifest()).await.unwrap();
    assert_eq!(
        queue_position_of(&next_job_event(&mut fourth).await),
        Some((3, 3))
    );

    // An explicit cancel ends the queued job cleanly.
    h2.cancel();
    let (result, error) = drain_to_final(&mut second).await;
    assert_eq!(result.completion, Completion::Cancelled);
    assert_eq!(result.output_chunk_count, 0);
    assert!(error.is_none());
    // A client that disconnects just drops the stream.
    drop(third);
    let mut seen = Vec::new();
    while seen.last() != Some(&(1, 1)) {
        seen.push(queue_position_of(&next_job_event(&mut fourth).await).expect("position"));
    }
    assert_eq!(queue.stats().queued, 1);

    worker.release_one();
    drain_to_final(&mut first).await;
    worker.release_one();
    let (result, _) = drain_to_final(&mut fourth).await;
    assert_eq!(result.completion, Completion::Stop);
    assert_eq!(worker.calls(), 2, "abandoned waiters never dispatch");
    assert_eq!(queue.stats().active_slots, 0);
    assert_eq!(queue.stats().queued, 0);
}

#[tokio::test(start_paused = true)]
async fn expired_queued_local_job_never_dispatches_on_or_after_slot_handoff() {
    let worker = Arc::new(HeldWorker::new());
    let client = NodeIdentity::generate();
    let wait = Duration::from_secs(2);
    let queue = one_slot_queue(SlotQueueConfig {
        max_queue_wait: wait,
        ..SlotQueueConfig::default()
    });
    for grant_early in [false, true] {
        let held = queue.try_acquire(QueueCaller::Local).unwrap();
        let Ok(Admission::Queued(ticket)) = queue.admit(QueueCaller::Local) else {
            panic!("expected a queued job");
        };
        let job = inference_manifest(&client, &loaded_test_model_cid(), Some(4));
        let (_handle, mut stream, _) =
            queued_local_execution(worker.clone(), job, ticket, false).unwrap();
        assert_eq!(
            queue_position_of(&next_job_event(&mut stream).await),
            Some((1, 1))
        );

        if grant_early {
            // The slot is ready but the reader pauses at the progress yield.
            drop(held);
            assert!(matches!(
                next_job_event(&mut stream).await,
                JobEvent::Progress(progress) if progress.kind == queue::DISPATCHED_PROGRESS_KIND
            ));
            tokio::time::advance(wait).await;
        } else {
            // Both the grant and deadline are ready at the next poll.
            tokio::time::advance(wait).await;
            drop(held);
        }
        assert!(matches!(
            next_job_event(&mut stream).await,
            JobEvent::Final { result, error }
                if result.completion == Completion::Error && error.as_deref() == Some(QUEUE_WAIT_TIMEOUT_REASON)
        ));
        assert_eq!(worker.calls(), 0);
        assert_eq!(queue.stats().active_slots, 0);
        assert_eq!(queue.stats().queued, 0);
    }
}

#[tokio::test(start_paused = true)]
async fn a_queued_local_job_gives_up_after_the_queue_wait_limit() {
    let worker = HeldWorker::new();
    let queue = one_slot_queue(SlotQueueConfig {
        max_queue_wait: Duration::from_secs(25),
        ..SlotQueueConfig::default()
    });
    let router = queued_router(Arc::new(worker.clone()), Arc::clone(&queue)).await;
    let decision = router.route("qwen3-mini", false).await;
    let client = NodeIdentity::generate();
    let manifest = || inference_manifest(&client, &loaded_test_model_cid(), Some(4));

    let _running = router.execute(&decision, manifest()).await.unwrap();
    let (_handle, mut waiting, _) = router.execute(&decision, manifest()).await.unwrap();
    let started = TokioInstant::now();
    let mut heartbeats = 0;
    let terminal = loop {
        match futures::StreamExt::next(&mut waiting).await.expect("event") {
            JobEvent::Progress(progress) if progress.kind == "queued" => heartbeats += 1,
            JobEvent::Final { result, error } => break (result, error),
            other => panic!("unexpected {other:?}"),
        }
    };
    assert_eq!(terminal.0.completion, Completion::Error);
    assert_eq!(terminal.1.as_deref(), Some(QUEUE_WAIT_TIMEOUT_REASON));
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(25) && waited < Duration::from_secs(26),
        "{waited:?}"
    );
    // The initial report plus a heartbeat every 10 s while waiting.
    assert_eq!(heartbeats, 3);
    assert!(futures::StreamExt::next(&mut waiting).await.is_none());
    assert_eq!(queue.stats().queued, 0);
    assert_eq!(worker.calls(), 1);
}

#[tokio::test]
async fn an_oversized_job_for_a_peer_is_refused_before_any_relay() {
    use phase_manifest::ManifestBuilder;
    use phase_protocol::{InferenceJobSpec, SamplingParams};

    let (router, _registry) = make_router_with_local_model().await;
    let decision = RouteDecision {
        local_only: false,
        via: RouteVia::Peer {
            peer_id: PeerId::random(),
        },
        model_id: "remote-model".to_string(),
        fallback_peers: vec![PeerId::random()],
        explanation: String::new(),
    };
    // Local HTTP now accepts long contexts; peers keep the relay bound.
    let spec = JobSpec::Inference(InferenceJobSpec {
        model_cid: loaded_test_model_cid(),
        messages: Vec::new(),
        prompt: Some("x".repeat(JOB_RELAY_STREAM_MAX_OPEN_BYTES)),
        resume_from: None,
        sampling: SamplingParams::default(),
        max_tokens: Some(16),
        stream: true,
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
    });
    let manifest = ManifestBuilder::new(spec)
        .expires_at(chrono::Utc::now() + chrono::Duration::minutes(5))
        .sign_with(&NodeIdentity::generate())
        .unwrap();
    let started = std::time::Instant::now();
    match router.execute(&decision, manifest).await {
        Err(RouterError::RequestTooLarge { bytes, limit }) => {
            assert_eq!(limit, JOB_RELAY_STREAM_MAX_OPEN_BYTES);
            assert!(bytes > limit);
        }
        Err(other) => panic!("expected RequestTooLarge, got {other}"),
        Ok(_) => panic!("expected RequestTooLarge, got a stream"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "no peer may be dialed for a request no peer accepts"
    );
}

fn queue_test_policy() -> Arc<PolicyEngine> {
    Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig {
            allow_unauthenticated_jobs: true,
            max_concurrent_remote_jobs: 4,
            ..PolicyConfig::default()
        },
        PolicyState::default(),
    ))
}

struct LiveRelayRun {
    frames: tokio::sync::mpsc::Receiver<JobRelayStreamFrame>,
    _controls: tokio::sync::mpsc::Sender<phase_net::JobRelayStreamControl>,
    task: tokio::task::JoinHandle<()>,
}

fn start_live_relay(
    handler: &JobRelayStreamHandler,
    peer: PeerId,
    manifest: &SignedManifest<JobSpec>,
    idle_timeout_ms: u64,
) -> LiveRelayRun {
    let (controls_tx, controls_rx) = tokio::sync::mpsc::channel(4);
    let (frames_tx, frames_rx) = tokio::sync::mpsc::channel(64);
    let open = JobRelayStreamOpen {
        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
        job_id: manifest.manifest_hash().unwrap(),
        payload: serde_json::to_vec(manifest).unwrap(),
        deadline_unix_ms: unix_time_ms() + 280_000,
        idle_timeout_ms,
    };
    let handler = Arc::clone(handler);
    let task = tokio::spawn(async move {
        handler(peer, open, controls_rx, frames_tx).await;
    });
    LiveRelayRun {
        frames: frames_rx,
        _controls: controls_tx,
        task,
    }
}

async fn next_frame(run: &mut LiveRelayRun) -> JobRelayStreamFrame {
    timeout(Duration::from_secs(120), run.frames.recv())
        .await
        .expect("relay frame in time")
        .expect("relay stream open")
}

fn frame_progress(frame: &JobRelayStreamFrame) -> Option<ProgressUpdate> {
    match &frame.kind {
        JobRelayStreamFrameKind::Event {
            payload,
            terminal: false,
        } => match serde_json::from_slice::<JobEvent>(payload).ok()? {
            JobEvent::Progress(progress) => Some(progress),
            _ => None,
        },
        _ => None,
    }
}

#[tokio::test(start_paused = true)]
async fn queued_v2_relay_is_accepted_heartbeats_past_the_idle_timeout_and_then_runs() {
    let worker = HeldWorker::new();
    let queue = one_slot_queue(SlotQueueConfig::default());
    let handlers = make_inbound_relay_handlers_with_queue(
        Arc::new(worker.clone()),
        registry_with_model("qwen3-mini").await,
        queue_test_policy(),
        Arc::clone(&queue),
    );
    let client = NodeIdentity::generate();
    let manifest = || inference_manifest(&client, &loaded_test_model_cid(), Some(4));

    let mut running = start_live_relay(&handlers.stream, PeerId::random(), &manifest(), 30_000);
    assert!(matches!(
        next_frame(&mut running).await.kind,
        JobRelayStreamFrameKind::Accepted
    ));
    let mut queued = start_live_relay(&handlers.stream, PeerId::random(), &manifest(), 30_000);
    let accepted = next_frame(&mut queued).await;
    assert_eq!(accepted.sequence, 0);
    assert!(matches!(accepted.kind, JobRelayStreamFrameKind::Accepted));
    let position = next_frame(&mut queued).await;
    assert_eq!(position.sequence, 1);
    let progress = frame_progress(&position).expect("queued progress");
    assert_eq!(
        queue::parse_queued_progress(&progress),
        Some(queue::QueueStatus {
            position: 1,
            depth: 1,
        })
    );

    // Wait well past the 30 s idle timeout: heartbeats every 15 s keep the
    // queued stream alive, and the silent running job sends prefill
    // keepalives while it has produced no token.
    let mut last = TokioInstant::now();
    for sequence in 2..=5 {
        let heartbeat = next_frame(&mut queued).await;
        assert_eq!(heartbeat.sequence, sequence);
        assert_eq!(
            frame_progress(&heartbeat).map(|progress| progress.kind),
            Some("queued".to_string())
        );
        let gap = last.elapsed();
        assert!(gap <= Duration::from_secs(15), "heartbeat gap {gap:?}");
        last = TokioInstant::now();
    }
    let keepalive = next_frame(&mut running).await;
    assert_eq!(
        frame_progress(&keepalive).map(|progress| progress.kind),
        Some("prefill".to_string())
    );
    assert_eq!(
        worker.calls(),
        1,
        "a queued remote job never reaches the worker"
    );

    // Free the slot: the queued job is told and then runs to a receipt.
    worker.release_one();
    let mut receipt_seen = false;
    while let Some(frame) = running.frames.recv().await {
        receipt_seen |= matches!(frame.kind, JobRelayStreamFrameKind::Receipt { .. });
    }
    assert!(receipt_seen);
    running.task.await.unwrap();
    let dispatched = loop {
        let frame = next_frame(&mut queued).await;
        let progress = frame_progress(&frame).expect("progress before output");
        if progress.kind != "queued" {
            break progress;
        }
    };
    assert_eq!(dispatched.kind, queue::DISPATCHED_PROGRESS_KIND);
    worker.release_one();
    let mut receipt_seen = false;
    while let Some(frame) = queued.frames.recv().await {
        assert!(!matches!(
            frame.kind,
            JobRelayStreamFrameKind::Failed { .. }
        ));
        receipt_seen |= matches!(frame.kind, JobRelayStreamFrameKind::Receipt { .. });
    }
    assert!(receipt_seen, "the dequeued job completes with a receipt");
    queued.task.await.unwrap();
    assert_eq!(worker.calls(), 2);
    assert_eq!(queue.stats().active_slots, 0);
}

#[tokio::test]
async fn busy_v2_refusals_do_not_consume_the_replay_entry() {
    let worker = HeldWorker::new();
    let queue = one_slot_queue(SlotQueueConfig {
        max_queue_depth: 0,
        ..SlotQueueConfig::default()
    });
    let handlers = make_inbound_relay_handlers_with_queue(
        Arc::new(worker.clone()),
        registry_with_model("qwen3-mini").await,
        queue_test_policy(),
        Arc::clone(&queue),
    );
    let client = NodeIdentity::generate();
    let mut running = start_live_relay(
        &handlers.stream,
        PeerId::random(),
        &inference_manifest(&client, &loaded_test_model_cid(), Some(4)),
        30_000,
    );
    assert!(matches!(
        next_frame(&mut running).await.kind,
        JobRelayStreamFrameKind::Accepted
    ));

    let retried = inference_manifest(&client, &loaded_test_model_cid(), Some(4));
    let mut refused = start_live_relay(&handlers.stream, PeerId::random(), &retried, 30_000);
    let rejection = next_frame(&mut refused).await;
    assert_eq!(rejection.sequence, 0);
    assert!(matches!(
        rejection.kind,
        JobRelayStreamFrameKind::Rejected { ref reason } if reason == queue::QUEUE_FULL_REASON
    ));
    refused.task.await.unwrap();

    worker.release_one();
    while running.frames.recv().await.is_some() {}
    running.task.await.unwrap();

    // The exact same signed manifest is accepted once a slot is free.
    worker.release_one();
    let mut retry = start_live_relay(&handlers.stream, PeerId::random(), &retried, 30_000);
    let mut receipt_seen = false;
    while let Some(frame) = retry.frames.recv().await {
        assert!(!matches!(
            frame.kind,
            JobRelayStreamFrameKind::Rejected { .. }
        ));
        receipt_seen |= matches!(frame.kind, JobRelayStreamFrameKind::Receipt { .. });
    }
    assert!(receipt_seen);
}

#[tokio::test]
async fn one_peer_cannot_take_more_than_its_share_of_the_v2_queue() {
    let worker = HeldWorker::new();
    let queue = one_slot_queue(SlotQueueConfig::default());
    let handlers = make_inbound_relay_handlers_with_queue(
        Arc::new(worker.clone()),
        registry_with_model("qwen3-mini").await,
        queue_test_policy(),
        Arc::clone(&queue),
    );
    let client = NodeIdentity::generate();
    let manifest = || inference_manifest(&client, &loaded_test_model_cid(), Some(4));
    let mut running = start_live_relay(&handlers.stream, PeerId::random(), &manifest(), 30_000);
    assert!(matches!(
        next_frame(&mut running).await.kind,
        JobRelayStreamFrameKind::Accepted
    ));

    let noisy = PeerId::random();
    let mut held = Vec::new();
    for _ in 0..queue::DEFAULT_MAX_QUEUED_PER_PEER {
        let mut run = start_live_relay(&handlers.stream, noisy, &manifest(), 30_000);
        assert!(matches!(
            next_frame(&mut run).await.kind,
            JobRelayStreamFrameKind::Accepted
        ));
        held.push(run);
    }
    let mut over = start_live_relay(&handlers.stream, noisy, &manifest(), 30_000);
    assert!(matches!(
        next_frame(&mut over).await.kind,
        JobRelayStreamFrameKind::Rejected { ref reason } if reason.starts_with("busy")
    ));
    let mut other = start_live_relay(&handlers.stream, PeerId::random(), &manifest(), 30_000);
    assert!(matches!(
        next_frame(&mut other).await.kind,
        JobRelayStreamFrameKind::Accepted
    ));
    assert_eq!(queue.stats().queued, 3);
    for run in held.into_iter().chain([running, other]) {
        run.task.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn a_queued_v2_relay_fails_busy_when_its_wait_runs_out() {
    let worker = HeldWorker::new();
    let queue = one_slot_queue(SlotQueueConfig {
        max_queue_wait: Duration::from_secs(20),
        ..SlotQueueConfig::default()
    });
    let handlers = make_inbound_relay_handlers_with_queue(
        Arc::new(worker.clone()),
        registry_with_model("qwen3-mini").await,
        queue_test_policy(),
        Arc::clone(&queue),
    );
    let client = NodeIdentity::generate();
    let manifest = || inference_manifest(&client, &loaded_test_model_cid(), Some(4));
    let running = start_live_relay(&handlers.stream, PeerId::random(), &manifest(), 30_000);
    tokio::task::yield_now().await;
    let mut queued = start_live_relay(&handlers.stream, PeerId::random(), &manifest(), 30_000);
    let terminal = loop {
        let frame = next_frame(&mut queued).await;
        if !matches!(
            frame.kind,
            JobRelayStreamFrameKind::Accepted | JobRelayStreamFrameKind::Event { .. }
        ) {
            break frame;
        }
    };
    assert!(matches!(
        terminal.kind,
        JobRelayStreamFrameKind::Failed { ref reason } if reason == QUEUE_WAIT_TIMEOUT_REASON
    ));
    queued.task.await.unwrap();
    assert_eq!(queue.stats().queued, 0);
    assert_eq!(worker.calls(), 1);
    running.task.abort();
}

#[tokio::test]
async fn local_and_remote_work_share_one_slot_and_one_line() {
    use crate::node_config::{NodeConfig, NodeConfigStore};

    let worker = HeldWorker::new();
    let queue = one_slot_queue(SlotQueueConfig::default());
    let router = queued_router(Arc::new(worker.clone()), Arc::clone(&queue)).await;
    let trusted_client = NodeIdentity::generate();
    let public_client = NodeIdentity::generate();
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig {
            authorized_submitters: vec![hex::encode(trusted_client.peer_id_bytes())],
            ..PolicyConfig::default()
        },
        PolicyState::default(),
    ));
    let mut context = InboundRelayContext::with_queue(
        Arc::new(worker.clone()),
        registry_with_model("qwen3-mini").await,
        policy,
        Arc::clone(&queue),
    );
    context.public_config = Some(NodeConfigStore::in_memory(NodeConfig {
        public_donate_enabled: true,
        approved_provide_models: vec!["qwen3-mini".into()],
        ..NodeConfig::default()
    }));
    let handlers = inbound_relay_handlers(context);
    let decision = router.route("qwen3-mini", false).await;
    let client = NodeIdentity::generate();
    let manifest = || inference_manifest(&client, &loaded_test_model_cid(), Some(4));
    let trusted_job = inference_manifest(&trusted_client, &loaded_test_model_cid(), Some(4));
    let public_job = inference_manifest(&public_client, &loaded_test_model_cid(), Some(4));

    // A local chat holds the only slot. Legacy batch requests still refuse
    // immediately when there is no public lease to preempt.
    let (_handle, mut local, _) = router.execute(&decision, manifest()).await.unwrap();
    let batch = (handlers.batch)(
        peer_id_of(&trusted_client),
        serde_json::to_vec(&trusted_job).unwrap(),
    )
    .await;
    assert!(matches!(batch, JobRelayResponse::Err { ref reason } if reason.contains("busy")));

    // Arrive in reverse priority order: public first, then Trusted Circle,
    // then another local chat. Admission must not follow cross-tier FIFO.
    let mut public = start_live_relay(
        &handlers.stream,
        peer_id_of(&public_client),
        &public_job,
        30_000,
    );
    assert!(matches!(
        next_frame(&mut public).await.kind,
        JobRelayStreamFrameKind::Accepted
    ));
    assert_eq!(
        frame_progress(&next_frame(&mut public).await)
            .and_then(|progress| queue::parse_queued_progress(&progress)),
        Some(queue::QueueStatus {
            position: 1,
            depth: 1
        })
    );
    let mut trusted = start_live_relay(
        &handlers.stream,
        peer_id_of(&trusted_client),
        &trusted_job,
        30_000,
    );
    assert!(matches!(
        next_frame(&mut trusted).await.kind,
        JobRelayStreamFrameKind::Accepted
    ));
    assert_eq!(
        frame_progress(&next_frame(&mut trusted).await)
            .and_then(|progress| queue::parse_queued_progress(&progress)),
        Some(queue::QueueStatus {
            position: 1,
            depth: 2
        })
    );
    let (_late_handle, mut late_local, _) = router.execute(&decision, manifest()).await.unwrap();
    assert_eq!(
        queue_position_of(&next_job_event(&mut late_local).await),
        Some((1, 3))
    );
    assert_eq!(worker.calls(), 1, "the backend is never double-booked");

    // Release the held local job: the late local request runs next.
    worker.release_one();
    let (result, _) = drain_to_final(&mut local).await;
    assert_eq!(result.completion, Completion::Stop);
    assert!(matches!(
        next_job_event(&mut late_local).await,
        JobEvent::Progress(progress) if progress.kind == queue::DISPATCHED_PROGRESS_KIND
    ));
    assert_eq!(queue.stats().queued, 2);
    worker.release_one();
    let (result, _) = drain_to_final(&mut late_local).await;
    assert_eq!(result.completion, Completion::Stop);

    // The trusted relay must dispatch before the earlier public relay.
    loop {
        let frame = next_frame(&mut trusted).await;
        let progress = frame_progress(&frame).expect("trusted queue or dispatch progress");
        if progress.kind == queue::DISPATCHED_PROGRESS_KIND {
            break;
        }
    }
    assert_eq!(queue.stats().queued, 1);
    worker.release_one();
    let mut receipt_seen = false;
    while let Some(frame) = trusted.frames.recv().await {
        receipt_seen |= matches!(frame.kind, JobRelayStreamFrameKind::Receipt { .. });
    }
    assert!(receipt_seen);
    trusted.task.await.unwrap();

    loop {
        let frame = next_frame(&mut public).await;
        let progress = frame_progress(&frame).expect("public queue or dispatch progress");
        if progress.kind == queue::DISPATCHED_PROGRESS_KIND {
            break;
        }
    }
    assert_eq!(queue.stats().queued, 0);
    worker.release_one();
    let mut receipt_seen = false;
    while let Some(frame) = public.frames.recv().await {
        receipt_seen |= matches!(frame.kind, JobRelayStreamFrameKind::Receipt { .. });
    }
    assert!(receipt_seen);
    public.task.await.unwrap();
    assert_eq!(worker.calls(), 4);
    assert_eq!(queue.stats().active_slots, 0);
}

#[test]
fn a_peer_queue_timeout_is_recorded_as_load_not_a_transport_fault() {
    assert_eq!(
        live_failure_outcome(QUEUE_WAIT_TIMEOUT_REASON, 0),
        EvidenceOutcome::CapacityRefusal
    );
    assert_eq!(
        live_failure_outcome("remote job deadline reached", 0),
        EvidenceOutcome::PreOutputTransportFailure
    );
    // Policy decided after the wait (revocation, pause) is a refusal.
    assert_eq!(
        live_failure_outcome(
            &format!("{POLICY_REFUSAL_PREFIX}operator paused (manual)"),
            0
        ),
        EvidenceOutcome::PolicyRefusal
    );
    for reason in [
        QUEUED_MANIFEST_EXPIRED_REASON,
        QUEUED_DEADLINE_REASON,
        queue::REMOTE_CLOSED_REASON,
    ] {
        assert_eq!(
            live_failure_outcome(reason, 0),
            EvidenceOutcome::CapacityRefusal,
            "{reason}"
        );
    }
    // Once output flowed, a "busy" claim cannot excuse losing the stream.
    assert_eq!(
        live_failure_outcome(QUEUE_WAIT_TIMEOUT_REASON, 3),
        EvidenceOutcome::MidStreamTransportLoss
    );
    // The v2 queue-full refusal is classified as capacity too.
    assert_eq!(
        classify_relay_failure(
            &RouterError::Relay(format!("peer refused: {}", queue::QUEUE_FULL_REASON)),
            false
        ),
        EvidenceOutcome::CapacityRefusal
    );
}

// --- peer failover error ranking ---------------------------------------

/// The first peer's transport error must not hide later busy refusals:
/// when any attempt said busy, the caller sees a busy error (HTTP 503).
#[test]
fn failover_with_any_busy_attempt_surfaces_busy() {
    // Real wire text: a serving peer sends `QueueRejection::QueueFull` as the
    // `Rejected` reason (`queue::QUEUE_FULL_REASON`), and the requester
    // prefixes `peer refused: `.
    let busy = format!("peer refused: {}", queue::QUEUE_FULL_REASON);
    let err = select_failover_error(vec![
        RouterError::Relay("open live relay: connection reset by peer".into()),
        RouterError::Relay(busy.clone()),
        RouterError::Relay(busy.clone()),
    ]);
    assert!(is_busy_dispatch_error(&err), "expected busy, got {err}");
    assert!(
        matches!(&err, RouterError::Relay(reason) if reason.contains("peer refused: busy")),
        "the busy attempt itself must be surfaced: {err}"
    );

    // Order does not matter: a busy refusal first still wins.
    let err = select_failover_error(vec![
        RouterError::Relay(busy),
        RouterError::Relay("open live relay: connection reset by peer".into()),
    ]);
    assert!(is_busy_dispatch_error(&err), "expected busy, got {err}");
}

/// A dial failure or offline peer is a transport error, never "busy": the
/// original attempt error is surfaced so clients can tell a dead peer from
/// queue saturation.
#[test]
fn failover_offline_peer_is_not_relabelled_busy() {
    let offline = "open live relay: dial failed: connection refused";
    let err = select_failover_error(vec![RouterError::Relay(offline.into())]);
    assert!(
        !is_busy_dispatch_error(&err),
        "an offline peer must not become busy: {err}"
    );
    assert!(
        matches!(&err, RouterError::Relay(reason) if reason == offline),
        "the offline error must be surfaced unchanged: {err}"
    );

    // Every attempt failing in the pre-first-frame window stays a transport
    // failure too; the first attempt's error is kept.
    let first = "open live relay: write live relay open envelope: broken pipe";
    let err = select_failover_error(vec![
        RouterError::Relay(first.into()),
        RouterError::Relay("live relay decision: read live relay frame length".into()),
    ]);
    assert!(
        !is_busy_dispatch_error(&err),
        "pre-frame transport failures must not become busy: {err}"
    );
    assert!(
        matches!(&err, RouterError::Relay(reason) if reason == first),
        "the first transport error must be surfaced unchanged: {err}"
    );
}

/// A remote peer controls the `Rejected` reason text. A reason that merely
/// contains relay-open wording must not be relabelled busy. (A peer that
/// sends the real busy reason is busy, by design.)
#[test]
fn failover_relay_open_wording_in_a_refusal_is_not_busy() {
    for spoof in [
        "peer refused: open live relay please retry",
        "peer refused: read live relay frame length is 4",
        "peer refused: write live relay open envelope later",
    ] {
        let err = select_failover_error(vec![RouterError::Relay(spoof.into())]);
        assert!(
            !is_busy_dispatch_error(&err),
            "relay-open wording in a refusal must not become busy: {err}"
        );
        assert!(
            matches!(&err, RouterError::Relay(reason) if reason == spoof),
            "the peer's refusal must be kept as sent: {err}"
        );
    }

    // A peer-chosen text is still a refusal from a peer that answered, so it
    // may outrank an offline peer's transport error — but never as busy.
    let spoof = "peer refused: open live relay please retry";
    let err = select_failover_error(vec![
        RouterError::Relay("open live relay: connection reset by peer".into()),
        RouterError::Relay(spoof.into()),
    ]);
    assert!(
        matches!(&err, RouterError::Relay(reason) if reason == spoof),
        "spoofed refusal may only rank as a refusal: {err}"
    );
    assert!(
        !is_busy_dispatch_error(&err),
        "relay-open wording in a refusal must not become busy: {err}"
    );

    // A non-word-boundary prefix like `busywork` must not masquerade as busy
    // or override a first-attempt local refusal.
    let busywork = RouterError::Relay("peer refused: busywork".into());
    assert!(
        !is_busy_dispatch_error(&busywork),
        "busywork must not match busy: {busywork}"
    );
    let err = select_failover_error(vec![
        RouterError::Refused {
            reason: "local policy".into(),
        },
        busywork,
    ]);
    assert!(
        matches!(&err, RouterError::Refused { reason } if reason == "local policy"),
        "busywork must not beat an initial local refusal: {err}"
    );
    assert!(is_busy_dispatch_error(&RouterError::Relay(
        "peer refused: busy".into()
    )));
    assert!(is_busy_dispatch_error(&RouterError::Relay(
        "peer refused: busy: all model slots are full".into()
    )));
}

/// Any explicit refusal from a peer that answered outranks an earlier (or
/// later) offline peer's transport error. These are the real first-admission
/// refusals the serving side sends in a `Rejected` frame; some carry a
/// `policy: ` prefix.
#[test]
fn failover_peer_refusal_outranks_transport() {
    // `Rejected { reason }` carries the raw `prepare_inbound_relay` error:
    // `pause_reason_string`, `providing_allowed`, `authorize_inbound_submitter`.
    assert_eq!(
        pause_reason_string(&PauseReason::ModelNotInAllowlist {
            model_id: "qwen3-mini".into(),
        }),
        "model 'qwen3-mini' not in operator allowlist"
    );
    let transport = "open live relay: connection reset by peer";
    let allowlist = "peer refused: model 'qwen3-mini' not in operator allowlist";
    let compute_sharing = "peer refused: compute sharing is disabled on this node";
    let auth = "peer refused: submitter not authorized or signer does not match delivering PeerId";
    let queued_policy = "peer refused: policy: remote max_tokens ceiling changed";

    for refusal in [allowlist, compute_sharing, auth, queued_policy] {
        for errors in [[transport, refusal], [refusal, transport]] {
            let err = select_failover_error(
                errors
                    .iter()
                    .map(|reason| RouterError::Relay((*reason).into()))
                    .collect(),
            );
            assert!(
                matches!(&err, RouterError::Relay(reason) if reason == refusal),
                "expected {refusal}, got {err}"
            );
            assert!(!is_busy_dispatch_error(&err), "must not become busy: {err}");
        }
    }

    // A local refusal on a later attempt (such as a trust-tier change) is
    // not a peer refusal; it stays tied with the transport error, so the
    // first attempt is kept.
    let err = select_failover_error(vec![
        RouterError::Relay(transport.into()),
        RouterError::Refused {
            reason: "peer trust tier changed before dispatch".into(),
        },
    ]);
    assert!(
        matches!(&err, RouterError::Relay(reason) if reason == transport),
        "local refusal must not outrank the first transport error: {err}"
    );
}

/// When this node refused to dispatch to the first peer, a later peer's
/// refusal does not replace that local refusal. Busy still wins.
#[test]
fn failover_first_attempt_local_refusal_is_not_replaced_by_a_peer_refusal() {
    let local_reason = "peer trust tier changed before dispatch";
    let local = || RouterError::Refused {
        reason: local_reason.into(),
    };
    let peer_refusal = "peer refused: compute sharing is disabled on this node";

    let err = select_failover_error(vec![local(), RouterError::Relay(peer_refusal.into())]);
    assert!(
        matches!(&err, RouterError::Refused { reason } if reason == local_reason),
        "the local refusal of the first attempt must be kept: {err}"
    );

    let busy = format!("peer refused: {}", queue::QUEUE_FULL_REASON);
    let err = select_failover_error(vec![local(), RouterError::Relay(busy)]);
    assert!(is_busy_dispatch_error(&err), "busy still wins: {err}");
}

/// Busy outranks any other peer refusal in either order.
#[test]
fn failover_busy_outranks_peer_refusal() {
    let busy = format!("peer refused: {}", queue::QUEUE_FULL_REASON);
    let auth = "peer refused: submitter not authorized or signer does not match delivering PeerId";
    let allowlist = "peer refused: model 'qwen3-mini' not in operator allowlist";
    let compute_sharing = "peer refused: compute sharing is disabled on this node";

    for refusal in [auth, allowlist, compute_sharing] {
        for errors in [[refusal, busy.as_str()], [busy.as_str(), refusal]] {
            let err = select_failover_error(
                errors
                    .iter()
                    .map(|reason| RouterError::Relay((*reason).into()))
                    .collect(),
            );
            assert!(
                matches!(&err, RouterError::Relay(reason) if reason == &busy),
                "expected {busy}, got {err}"
            );
            assert!(is_busy_dispatch_error(&err), "expected busy, got {err}");
        }
    }
}

/// The aggregated failover log line never carries raw remote text: refusal
/// categories become fixed labels, and remaining errors are sanitized
/// (no control characters) and bounded in length.
#[test]
fn failover_log_summary_sanitizes_and_bounds_remote_text() {
    let busy = RouterError::Relay(format!(
        "peer refused: {} {}",
        queue::QUEUE_FULL_REASON,
        "x".repeat(500)
    ));
    assert_eq!(failover_log_summary(&busy), "busy");

    // Every peer refusal becomes one fixed label, whatever the peer chose to
    // put in the reason.
    for refusal in [
        "peer refused: submitter not authorized or signer does not match delivering PeerId",
        "peer refused: model 'qwen3-mini' not in operator allowlist",
        "peer refused: compute sharing is disabled on this node",
        "peer refused: policy: secret operator detail",
        "peer refused: spoof\n\u{1b}[31mraw",
    ] {
        assert_eq!(
            failover_log_summary(&RouterError::Relay(refusal.into())),
            "peer refused",
            "{refusal:?}"
        );
    }

    // A local refusal keeps its own (safe) reason instead of a peer label.
    let local = RouterError::Refused {
        reason: "peer trust tier changed before dispatch".into(),
    };
    assert_eq!(
        failover_log_summary(&local),
        "router refused: peer trust tier changed before dispatch"
    );

    // Control characters inside the retained window must be stripped
    // themselves, not truncated away.
    for (raw, expected) in [
        (
            "open live relay: bad\nline",
            "peer relay error: open live relay: bad line",
        ),
        (
            "open live relay: bad\u{7}bell",
            "peer relay error: open live relay: bad bell",
        ),
        (
            "open live relay: bad\u{1b}[31mred",
            "peer relay error: open live relay: bad [31mred",
        ),
    ] {
        let summary = failover_log_summary(&RouterError::Relay(raw.into()));
        assert_eq!(summary, expected);
        assert!(
            !summary.chars().any(char::is_control),
            "control characters must be removed: {summary:?}"
        );
    }

    let long = RouterError::Relay(format!(
        "open live relay: bad\n\u{7}\u{1b}[31m{}\ntail",
        "a".repeat(500)
    ));
    let summary = failover_log_summary(&long);
    assert!(
        summary.chars().count() <= FAILOVER_LOG_REASON_MAX_CHARS + 1,
        "summary must be bounded: {summary}"
    );
    assert!(
        summary.ends_with('…'),
        "long text must be truncated: {summary}"
    );
    assert!(
        !summary.chars().any(char::is_control),
        "control characters must be removed: {summary:?}"
    );
    assert!(
        !summary.contains("tail"),
        "text past the cap must be dropped: {summary}"
    );

    // Multi-byte characters at or past the cap must not panic and must stay
    // inside the character bound.
    let accents = RouterError::Relay(format!("open live relay: {}", "é".repeat(200)));
    let summary = failover_log_summary(&accents);
    assert!(
        summary.chars().count() <= FAILOVER_LOG_REASON_MAX_CHARS + 1,
        "summary must be bounded: {summary:?}"
    );
    assert!(
        summary.ends_with('…'),
        "long text must be truncated: {summary:?}"
    );
    assert!(
        !summary.chars().any(char::is_control),
        "control characters must be removed: {summary:?}"
    );

    // "peer relay error: " is 18 chars, so 101 'a's put the emoji at char 120,
    // right on the cut.
    let emoji = RouterError::Relay(format!("{}😀tail", "a".repeat(101)));
    let summary = failover_log_summary(&emoji);
    assert_eq!(summary.chars().count(), FAILOVER_LOG_REASON_MAX_CHARS + 1);
    assert!(
        summary.ends_with("😀…"),
        "an emoji at the cut must be kept whole: {summary:?}"
    );
}

// --- Admission is re-checked after a queue wait --------------------------

/// Drain a relay run to its last frame, which must be a pre-dispatch
/// `Failed` whose reason satisfies `expected`.
async fn expect_failed_before_dispatch(run: &mut LiveRelayRun, expected: impl Fn(&str) -> bool) {
    let mut last = None;
    while let Some(frame) = timeout(Duration::from_secs(60), run.frames.recv())
        .await
        .expect("relay frames in time")
    {
        if let Some(progress) = frame_progress(&frame) {
            assert_ne!(
                progress.kind,
                queue::DISPATCHED_PROGRESS_KIND,
                "the job must not be dispatched"
            );
        }
        last = Some(frame);
    }
    match last.map(|frame| frame.kind) {
        Some(JobRelayStreamFrameKind::Failed { reason }) => {
            assert!(expected(&reason), "unexpected failure reason: {reason}")
        }
        other => panic!("expected a Failed frame, got {other:?}"),
    }
}

/// One held job on the only slot plus one queued v2 job from `client`.
async fn queued_behind_a_running_job(
    worker: &HeldWorker,
    policy: Arc<PolicyEngine>,
    client: &NodeIdentity,
    queued_manifest: &SignedManifest<JobSpec>,
) -> (
    InboundRelayHandlers,
    Arc<SlotQueue>,
    LiveRelayRun,
    LiveRelayRun,
) {
    let queue = SlotQueue::with_policy(SlotQueueConfig::default(), policy.clone());
    let handlers = make_inbound_relay_handlers_with_queue(
        Arc::new(worker.clone()),
        registry_with_model("qwen3-mini").await,
        policy,
        Arc::clone(&queue),
    );
    let running_manifest = inference_manifest(client, &loaded_test_model_cid(), Some(4));
    let mut running = start_live_relay(
        &handlers.stream,
        peer_id_of(client),
        &running_manifest,
        30_000,
    );
    assert!(matches!(
        next_frame(&mut running).await.kind,
        JobRelayStreamFrameKind::Accepted
    ));
    let mut queued = start_live_relay(
        &handlers.stream,
        peer_id_of(client),
        queued_manifest,
        30_000,
    );
    assert!(matches!(
        next_frame(&mut queued).await.kind,
        JobRelayStreamFrameKind::Accepted
    ));
    assert!(frame_progress(&next_frame(&mut queued).await)
        .and_then(|progress| queue::parse_queued_progress(&progress))
        .is_some());
    assert_eq!(queue.stats().queued, 1);
    (handlers, queue, running, queued)
}

fn manifest_expiring_in(
    client: &NodeIdentity,
    expires_in: chrono::Duration,
) -> SignedManifest<JobSpec> {
    use phase_manifest::ManifestBuilder;
    let JobSpec::Inference(spec) =
        inference_manifest(client, &loaded_test_model_cid(), Some(4)).payload
    else {
        unreachable!("inference fixture");
    };
    ManifestBuilder::new(JobSpec::Inference(spec))
        .expires_at(chrono::Utc::now() + expires_in)
        .sign_with(client)
        .unwrap()
}

#[tokio::test]
async fn a_submitter_revoked_while_queued_is_refused_before_dispatch() {
    let worker = HeldWorker::new();
    let client = NodeIdentity::generate();
    let manifest = inference_manifest(&client, &loaded_test_model_cid(), Some(4));
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig {
            authorized_submitters: vec![manifest.signer_pubkey.clone()],
            ..PolicyConfig::default()
        },
        PolicyState::default(),
    ));
    let (_handlers, queue, running, mut queued) =
        queued_behind_a_running_job(&worker, policy.clone(), &client, &manifest).await;

    policy
        .update_config(|config| config.authorized_submitters.clear())
        .unwrap();
    // The running job keeps going; the slot it frees goes to the revoked
    // waiter, which must stop before the worker sees it.
    worker.release_one();
    expect_failed_before_dispatch(&mut queued, |reason| {
        reason.starts_with(POLICY_REFUSAL_PREFIX) && reason.contains("not authorized")
    })
    .await;
    running.task.await.unwrap();
    assert_eq!(
        worker.calls(),
        1,
        "the revoked job never reached the worker"
    );
    assert_eq!(queue.stats().active_slots, 0);
    assert_eq!(queue.stats().queued, 0);
}

#[tokio::test]
async fn pausing_while_queued_prevents_dispatch() {
    let worker = HeldWorker::new();
    let client = NodeIdentity::generate();
    let manifest = inference_manifest(&client, &loaded_test_model_cid(), Some(4));
    let policy = queue_test_policy();
    let (_handlers, queue, running, mut queued) =
        queued_behind_a_running_job(&worker, policy.clone(), &client, &manifest).await;

    policy.set_manual_pause(true).await;
    worker.release_one();
    expect_failed_before_dispatch(&mut queued, |reason| {
        reason == format!("{POLICY_REFUSAL_PREFIX}operator paused (manual)")
    })
    .await;
    running.task.await.unwrap();
    assert_eq!(worker.calls(), 1);
    assert_eq!(queue.stats().active_slots, 0);
}

#[tokio::test]
async fn a_manifest_that_expires_while_queued_is_aborted_cleanly() {
    let worker = HeldWorker::new();
    let client = NodeIdentity::generate();
    let manifest = manifest_expiring_in(&client, chrono::Duration::milliseconds(1_500));
    let (_handlers, queue, running, mut queued) =
        queued_behind_a_running_job(&worker, queue_test_policy(), &client, &manifest).await;

    // The wait ends at the manifest's expiry, long before the 120 s queue
    // limit, and the job leaves the line without ever dispatching.
    let started = std::time::Instant::now();
    expect_failed_before_dispatch(&mut queued, |reason| {
        reason == QUEUED_MANIFEST_EXPIRED_REASON
    })
    .await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(queue.stats().queued, 0);
    assert_eq!(worker.calls(), 1);
    worker.release_one();
    running.task.await.unwrap();
    assert_eq!(queue.stats().active_slots, 0);
}

#[tokio::test(start_paused = true)]
async fn a_zero_remote_ceiling_stops_waiting_peers_without_blocking_local_work() {
    let worker = HeldWorker::new();
    let client = NodeIdentity::generate();
    let policy = queue_test_policy();
    let queue = SlotQueue::with_policy(SlotQueueConfig::default(), policy.clone());
    let router = queued_router(Arc::new(worker.clone()), Arc::clone(&queue)).await;
    let handlers = make_inbound_relay_handlers_with_queue(
        Arc::new(worker.clone()),
        registry_with_model("qwen3-mini").await,
        policy.clone(),
        Arc::clone(&queue),
    );
    let decision = router.route("qwen3-mini", false).await;
    let manifest = || inference_manifest(&client, &loaded_test_model_cid(), Some(4));

    // A local chat holds the slot; a peer's job waits behind it.
    let (_local_handle, mut local, _) = router.execute(&decision, manifest()).await.unwrap();
    let mut waiting = start_live_relay(&handlers.stream, peer_id_of(&client), &manifest(), 30_000);
    assert!(matches!(
        next_frame(&mut waiting).await.kind,
        JobRelayStreamFrameKind::Accepted
    ));

    // The operator closes remote serving.
    policy
        .update_config(|config| config.max_concurrent_remote_jobs = 0)
        .unwrap();
    // New peer work is refused outright, before it can queue...
    let mut refused = start_live_relay(&handlers.stream, peer_id_of(&client), &manifest(), 30_000);
    assert!(matches!(
        next_frame(&mut refused).await.kind,
        JobRelayStreamFrameKind::Rejected { .. }
    ));
    // ...the waiting peer leaves at its next heartbeat without dispatching...
    expect_failed_before_dispatch(&mut waiting, |reason| {
        reason == format!("{POLICY_REFUSAL_PREFIX}concurrency limit reached")
    })
    .await;
    // ...and local work keeps the node: the next local request runs as soon
    // as the current one finishes, never behind a stuck peer.
    worker.release_one();
    let (result, _) = drain_to_final(&mut local).await;
    assert_eq!(result.completion, Completion::Stop);
    worker.release_one();
    let (_handle, mut next_local, _) = router.execute(&decision, manifest()).await.unwrap();
    let (result, _) = drain_to_final(&mut next_local).await;
    assert_eq!(result.completion, Completion::Stop);
    assert_eq!(worker.calls(), 2, "no peer job reached the worker");
    assert_eq!(queue.stats().queued, 0);
}

/// Records the `X-Lucid-Local-Only` posture each dispatch carried (read when
/// called, before polling) and answers the way the llama worker would.
struct PostureProbe {
    seen: StdMutex<Vec<bool>>,
}

impl phase_protocol::Worker for PostureProbe {
    fn supported_kinds(&self) -> &[phase_protocol::JobSpecKind] {
        &[phase_protocol::JobSpecKind::Inference]
    }

    fn capacity_hint(&self) -> usize {
        4
    }

    fn execute(
        &self,
        _job: SignedManifest<JobSpec>,
    ) -> impl std::future::Future<Output = Result<(JobHandle, JobStream), WorkerError>> + Send {
        let local_only = local_only_dispatch();
        self.seen.lock().unwrap().push(local_only);
        async move {
            Err(WorkerError::Other(if local_only {
                local_only_offload_refusal("big-model")
            } else {
                "backend crashed".to_string()
            }))
        }
    }
}

#[tokio::test]
async fn local_only_rides_every_local_dispatch_and_worker_refusals_stay_refusals() {
    let identity = NodeIdentity::generate();
    let probe = Arc::new(PostureProbe {
        seen: StdMutex::new(Vec::new()),
    });
    let decision = |local_only| RouteDecision {
        via: RouteVia::Local,
        model_id: "big-model".to_string(),
        local_only,
        fallback_peers: Vec::new(),
        explanation: "test".to_string(),
    };

    // Unqueued dispatch.
    let router = Router::new(
        Some(probe.clone() as Arc<dyn DynWorker>),
        registry_with_model("big-model").await,
        Arc::new(PolicyEngine::new_for_tests(
            PolicyConfig::default(),
            PolicyState::default(),
        )),
        identity.clone(),
        build_test_discovery(),
    );
    let manifest = || inference_manifest(&identity, &loaded_test_model_cid(), Some(8));
    match router.execute(&decision(true), manifest()).await {
        Err(RouterError::Refused { reason }) => {
            assert!(reason.starts_with(LOCAL_ONLY_REFUSAL_PREFIX), "{reason}")
        }
        other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
    }
    assert!(matches!(
        router.execute(&decision(false), manifest()).await,
        Err(RouterError::Worker(WorkerError::Other(_)))
    ));
    assert_eq!(*probe.seen.lock().unwrap(), [true, false]);

    // Queued dispatch: the posture survives the wait for a slot.
    probe.seen.lock().unwrap().clear();
    let queue = SlotQueue::new(
        SlotQueueConfig {
            max_active_slots: 1,
            ..SlotQueueConfig::default()
        },
        || 4,
    );
    let Ok(Admission::Ready(held)) = queue.admit(QueueCaller::Local) else {
        panic!("first slot");
    };
    let Ok(Admission::Queued(ticket)) = queue.admit(QueueCaller::Local) else {
        panic!("queued");
    };
    let (_handle, mut stream, _) =
        queued_local_execution(probe.clone(), manifest(), ticket, true).unwrap();
    let collect = tokio::spawn(async move {
        let mut terminal = None;
        while let Some(event) = futures::StreamExt::next(&mut stream).await {
            if let JobEvent::Final { error, .. } = event {
                terminal = error;
            }
        }
        terminal
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(probe.seen.lock().unwrap().is_empty(), "still waiting");
    drop(held);
    let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), collect)
        .await
        .unwrap()
        .unwrap()
        .unwrap_or_default();
    assert_eq!(*probe.seen.lock().unwrap(), [true]);
    assert!(terminal.contains(LOCAL_ONLY_REFUSAL_PREFIX), "{terminal}");

    // A local-only decision that names a peer is never dispatched.
    let to_peer = RouteDecision {
        via: RouteVia::Peer {
            peer_id: PeerId::random(),
        },
        ..decision(true)
    };
    assert!(matches!(
        router.execute(&to_peer, manifest()).await,
        Err(RouterError::Refused { .. })
    ));
}

#[tokio::test]
async fn virtual_chat_prefers_warm_generation_then_tools_context_and_alias() {
    let (mut router, registry) = make_router_with_local_model().await;
    for (name, byte, context, backend) in [
        ("z-large", 2, 65_536, "llama.cpp"),
        ("a-large", 3, 65_536, "llama.cpp"),
        ("no-tools", 4, 131_072, "mlx"),
        (
            "vectors",
            5,
            131_072,
            crate::registry::LLAMA_CPP_EMBEDDING_BACKEND,
        ),
    ] {
        registry
            .advertise_loaded(ModelCapabilities::now(
                name,
                ModelCid([byte; 32]),
                "Q4_K_M",
                context,
                1,
                backend,
            ))
            .await
            .unwrap();
    }
    let resident = |kind| {
        ResidentModels::new(move || {
            vec![crate::worker_llama::ResidentModelInfo {
                model_id: loaded_test_model_cid(),
                backend: "llama.cpp",
                kind,
                trusted_circle_sharded: false,
                loaded_since: std::time::SystemTime::now(),
            }]
        })
    };
    router.resident_models = resident(ResidentModelKind::Embedding);
    let ready = router
        .ready_chat_model("LUCID:latest", true, false)
        .await
        .unwrap();
    assert_eq!(ready.caps.model_id, "a-large");
    router.resident_models = resident(ResidentModelKind::Generation);
    let ready = router.ready_chat_model("auto", true, true).await.unwrap();
    assert_eq!(ready.caps.model_id, "qwen3-mini");
    assert!(ready.decision.local_only);

    registry
        .advertise_loaded(sample_caps("auto", 6))
        .await
        .unwrap();
    let ready = router.ready_chat_model("auto", true, true).await.unwrap();
    assert_eq!(ready.caps.model_id, "auto", "a real registered alias wins");
}

#[tokio::test]
async fn virtual_chat_skips_waiting_quorum_and_local_only_skips_ready_rpc_plan() {
    let (router, _) = make_router_with_local_model().await;
    let cluster =
        crate::cluster::quorum::test_support::cluster(&loaded_test_model_cid(), 3, &[4, 4]);
    let router = router.with_cluster_quorum(cluster.handle.clone());
    cluster.poll().await;
    assert!(router
        .ready_chat_model("auto", false, false)
        .await
        .is_none());
    cluster.poll().await;
    let ready = router
        .ready_chat_model("lucid", false, false)
        .await
        .unwrap();
    assert!(matches!(ready.decision.via, RouteVia::TrustedCircleSharded));
    assert!(router.ready_chat_model("auto", true, false).await.is_none());
}

#[tokio::test]
async fn inbound_circle_relay_records_metadata_only_telemetry() {
    let worker = HeldWorker::new();
    let client = NodeIdentity::generate();
    let client_peer = peer_id_of(&client);
    let policy = queue_test_policy();
    let queue = SlotQueue::with_policy(SlotQueueConfig::default(), policy.clone());
    let telemetry = Arc::new(crate::ollama::TelemetryTracker::default());
    let handlers = make_inbound_relay_handlers_with_queue_and_telemetry(
        Arc::new(worker.clone()),
        registry_with_model("qwen3-mini").await,
        policy,
        queue,
        Arc::clone(&telemetry),
        true,
    );
    let manifest = inference_manifest(&client, &loaded_test_model_cid(), Some(4));

    let mut running = start_live_relay(&handlers.stream, client_peer, &manifest, 30_000);
    assert!(matches!(
        next_frame(&mut running).await.kind,
        JobRelayStreamFrameKind::Accepted
    ));

    let (active, recent) = telemetry.snapshot();
    assert_eq!(active.len(), 1, "active circle request should be tracked");
    assert!(recent.is_empty());
    assert_eq!(active[0].endpoint, "circle");
    assert_eq!(active[0].model, "qwen3-mini");
    assert_eq!(active[0].route.as_deref(), Some("trusted-circle-sharded"));

    worker.release_one();
    loop {
        let frame = next_frame(&mut running).await;
        if matches!(frame.kind, JobRelayStreamFrameKind::Receipt { .. }) {
            break;
        }
    }
    running.task.await.unwrap();

    let (active, recent) = telemetry.snapshot();
    assert!(active.is_empty());
    assert_eq!(recent.len(), 1);
    let done = &recent[0];
    assert_eq!(done.endpoint, "circle");
    assert_eq!(done.model, "qwen3-mini");
    assert_eq!(done.route.as_deref(), Some("trusted-circle-sharded"));
    assert_eq!(done.trust_label.as_deref(), Some("trusted-circle-sharded"));
    assert_eq!(done.phase, "done");
    assert!(done.tokens >= 1);
    assert!(done.total_ms.is_some());

    let serialized = serde_json::to_string(done).unwrap();
    assert!(
        !serialized.contains(&client_peer.to_string()),
        "PeerId must never appear in telemetry"
    );
    assert!(
        !serialized.contains("hello"),
        "prompt text must never appear in telemetry"
    );
}

#[tokio::test(start_paused = true)]
async fn wan_sharded_model_delegates_to_enrolled_home_peer_unless_local_only_or_untrusted() {
    let temp = tempfile::tempdir().unwrap();
    let local_identity = NodeIdentity::generate();
    let home_identity = NodeIdentity::generate();
    let stranger_identity = NodeIdentity::generate();
    let home_peer = peer_id_of(&home_identity);
    let transport = Arc::new(MockDht {
        catalog_providers: vec![home_peer],
        ..MockDht::default()
    });

    let local_registry = Arc::new(ModelRegistry::new(
        local_identity.clone(),
        transport.clone(),
    ));
    let home_registry = ModelRegistry::new(home_identity.clone(), transport.clone());
    let stranger_registry = ModelRegistry::new(stranger_identity, transport.clone());

    let caps = sample_caps("qwen4-35b", 7);
    let cid_hex = caps.model_cid.to_hex();
    local_registry.advertise_loaded(caps.clone()).await.unwrap();
    stranger_registry
        .advertise_loaded(caps.clone())
        .await
        .unwrap();
    home_registry.advertise_loaded(caps.clone()).await.unwrap();

    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    let consumer = ConsumerControl::open(
        local_identity.clone(),
        transport.clone(),
        policy.clone(),
        temp.path().join("consumer.json"),
        temp.path().join("consumer.token"),
    )
    .unwrap();
    let issuer = ConsumerControl::open(
        home_identity,
        transport,
        Arc::new(PolicyEngine::new_for_tests(
            PolicyConfig::default(),
            PolicyState::default(),
        )),
        temp.path().join("issuer.json"),
        temp.path().join("issuer.token"),
    )
    .unwrap();

    let cluster = crate::cluster::quorum::test_support::cluster(&cid_hex, 3, &[8]);
    cluster.poll().await;
    cluster.poll().await;
    // Simulate a 45ms WAN link to the helper.
    cluster.set_helper_rtt_ms(0, Some(45));

    let router = Router::new(
        Some(Arc::new(EchoWorker::new())),
        local_registry,
        policy,
        local_identity,
        build_test_discovery(),
    )
    // Even if open peers were enabled globally, WAN delegation MUST NOT delegate
    // to an unenrolled stranger — only to enrolled trusted-circle peers.
    .with_remote_access(Some(consumer.clone()), true)
    .with_cluster_quorum(cluster.handle.clone());

    // 1. Only a stranger advertises the model -> stays on TrustedCircleSharded.
    let decision = router.route("qwen4-35b", false).await;
    assert!(
        matches!(decision.via, RouteVia::TrustedCircleSharded),
        "must not delegate to unenrolled stranger; got {:?}",
        decision.via
    );

    // 2. Enroll the home peer into the trusted circle.
    let invitation = issuer.create_invitation(900).await.unwrap();
    let server = issuer.spawn_server();
    consumer.enroll(&invitation.invitation).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while consumer.enrollment_status().state != "authorized" {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("home issuer approves enrollment");
    server.abort();

    // 3. Over WAN (45ms helper RTT), routes via enrolled home peer instead of WAN sharding!
    let delegated = router.route("qwen4-35b", false).await;
    assert!(
        matches!(delegated.via, RouteVia::Peer { peer_id } if peer_id == home_peer),
        "expected delegation to home peer {home_peer}, got {:?}",
        delegated.via
    );

    // 4. `local_only = true` still refuses (never delegates or shards).
    assert!(matches!(
        router.route("qwen4-35b", true).await.via,
        RouteVia::Refused { .. }
    ));

    // 5. Back on home LAN (1ms helper RTT), keeps local TrustedCircleSharded.
    cluster.set_helper_rtt_ms(0, Some(1));
    let lan = router.route("qwen4-35b", false).await;
    assert!(
        matches!(lan.via, RouteVia::TrustedCircleSharded),
        "on LAN (1ms), should run local sharded instead of delegating; got {:?}",
        lan.via
    );
}

/// Exercise the actual Noise-authenticated public chat wire, including
/// canary admission, with the persistent primary still connected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn public_chat_and_canary_use_ephemeral_signer_and_never_fallback() {
    use crate::node_config::{NodeConfig, NodeConfigStore};
    use crate::public_guard::{CanaryConfig, CanaryQualifier};
    use phase_manifest::ManifestBuilder;

    timeout(Duration::from_secs(15), async {
        let client_identity = NodeIdentity::generate();
        let worker_identity = NodeIdentity::generate();
        let client_net = discovery_for(&client_identity);
        let worker_net = discovery_for(&worker_identity);
        let worker_peer = *worker_net.local_peer_id();
        dial_loopback_fixture(&client_net, &worker_net).await;
        let controller = Arc::new(EphemeralPublicTransport::dedicated(*client_net.local_peer_id()));
        controller.reconcile(true).await.unwrap();
        let ephemeral = controller.discovery().await.unwrap();
        let ephemeral_peer = *ephemeral.local_peer_id();
        assert_ne!(ephemeral_peer, *client_net.local_peer_id());
        let address = worker_net.listen_addrs().await.unwrap().into_iter().next().unwrap();
        ephemeral.dial_peer(&format!("{address}/p2p/{worker_peer}")).await.unwrap();
        // dial_peer queues a handshake. Wait for the authenticated connection
        // so the canary assertion is not measuring loopback dial scheduling.
        timeout(Duration::from_secs(5), async {
            loop {
                if ephemeral.reachability_snapshot().await.unwrap().connections.iter().any(|connection| connection.peer_id == worker_peer) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("ephemeral loopback provider connection");

        let dht = Arc::new(MockDht::default());
        let worker_registry = Arc::new(ModelRegistry::new(worker_identity.clone(), dht.clone()));
        worker_registry.set_dht_publish_enabled(false);
        worker_registry.advertise_loaded(sample_caps("public-model", 1)).await.unwrap();
        let donation = NodeConfigStore::in_memory(NodeConfig {
            public_donate_enabled: true,
            approved_provide_models: vec!["public-model".into()],
            ..Default::default()
        });
        assert!(worker_registry.publish_public_catalog(&donation.snapshot()).await.unwrap());
        let registry = Arc::new(ModelRegistry::new(client_identity.clone(), dht));
        registry.refresh_public_pool_peers(PeerId::random(), vec![
            phase_net::discovery::RendezvousPeer {
                namespace: phase_net::discovery::PUBLIC_POOL_NAMESPACE.into(),
                peer_id: worker_peer,
                addresses: vec![address],
                ttl_seconds: 120,
            },
        ]).await;
        let config = NodeConfigStore::in_memory(NodeConfig {
            public_consume_enabled: true,
            ..Default::default()
        });
        let policy = Arc::new(PolicyEngine::new_for_tests(PolicyConfig::default(), PolicyState::default()));
        let router = Router::new(None, registry, policy.clone(), client_identity.clone(), client_net)
            .with_public_config(config.clone())
            .with_public_transport(controller.clone());
        let mut inbound = InboundRelayContext::new(
            Arc::new(EchoWorker { identity: worker_identity.clone(), token_delay: Duration::ZERO }),
            worker_registry,
            policy,
        );
        inbound.public_config = Some(donation);
        let handler = make_inbound_relay_stream_handler_with_context(inbound);
        let (wire_tx, mut wire_rx) = tokio::sync::mpsc::unbounded_channel();
        worker_net.set_job_relay_stream_handler(Some(Arc::new(move |peer, open, controls, frames| {
            let manifest: SignedManifest<JobSpec> = serde_json::from_slice(&open.payload).unwrap();
            wire_tx.send((peer, manifest)).unwrap();
            handler(peer, open, controls, frames)
        }))).unwrap();

        let (decision, _) = router.route_public_only("public-model").await;
        assert!(matches!(decision.via, RouteVia::PublicPool { peer_id } if peer_id == worker_peer));
        let job = inference_manifest(&client_identity, &loaded_test_model_cid(), Some(8));
        let public_job = router.sign_for_route(
            &decision,
            ManifestBuilder::new(job.payload.clone())
                .expires_at(chrono::Utc::now() + chrono::Duration::minutes(5)),
            &client_identity,
        ).await.unwrap();
        assert!(signer_matches_peer(&public_job.signer_pubkey, ephemeral_peer));

        // A real canary reaches the worker from the ephemeral identity.
        // EchoWorker reverses the challenge rather than answering, so
        // qualification fails and the actual user prompt is withheld.
        let qualified_router = router.clone().with_canary_qualifier(Arc::new(
            CanaryQualifier::new(CanaryConfig { probe_timeout: Duration::from_secs(5), ..Default::default() }).unwrap()
        ));
        let canary_result = qualified_router.execute(&decision, public_job).await;
        assert!(canary_result.is_err());
        let (peer, canary) = wire_rx.try_recv().expect("canary must have reached the authenticated provider before refusal");
        assert_eq!(peer, ephemeral_peer);
        assert!(canary.verify_for_remote_execution().is_ok());
        assert!(signer_matches_peer(&canary.signer_pubkey, ephemeral_peer));
        assert_ne!(
            serde_json::to_vec(&canary.payload).unwrap(),
            serde_json::to_vec(&job.payload).unwrap(),
        );
        assert!(wire_rx.try_recv().is_err());

        // Library callers may submit an already-signed local manifest.
        // Its exact job hash and expiry survive the dispatch-bound re-sign.
        let job_hash = job.manifest_hash().unwrap();
        let (handle, mut events, _) = router.execute(&decision, job.clone()).await.unwrap();
        let mut text = Vec::new();
        while let Some(event) = futures::StreamExt::next(&mut events).await {
            if let JobEvent::Output(chunk) = event {
                text.extend_from_slice(&chunk.data);
            }
        }
        assert_eq!(text, b"ih");
        assert!(handle.finish().await.is_ok());
        let (peer, sent_job) = wire_rx.recv().await.unwrap();
        assert_eq!(peer, ephemeral_peer);
        assert!(sent_job.verify_for_remote_execution().is_ok());
        assert!(signer_matches_peer(&sent_job.signer_pubkey, ephemeral_peer));
        assert!(!signer_matches_peer(&sent_job.signer_pubkey, peer_id_of(&client_identity)));
        assert_eq!(sent_job.manifest_hash().unwrap(), job_hash);
        assert_eq!(sent_job.expires_at, job.expires_at);

        // Even with public consent and a routable cached provider, no
        // public request may go out if transport is absent or stopped.
        let mut missing = router.clone();
        missing.public_transport = None;
        assert!(matches!(missing.execute(&decision, job.clone()).await,
            Err(RouterError::Refused { reason }) if reason.contains("ephemeral transport is unavailable")));
        controller.reconcile(false).await.unwrap();
        assert!(matches!(router.execute(&decision, job).await,
            Err(RouterError::Refused { reason }) if reason.contains("ephemeral transport is unavailable")));
        assert!(wire_rx.try_recv().is_err());
    }).await.expect("public chat isolation integration deadline");
}

/// Real loopback Noise transport + bridge callback, with the namespace's
/// signature-verified (empty) text catalog proving that bridge-only providers
/// never become public inference candidates.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capability_public_bridge_only_catalog_and_receipt_round_trip() {
    use crate::capability_bridge::{BridgeRegistration, BridgeRegistry};
    use crate::node_config::{NodeConfig, NodeConfigStore};
    use phase_protocol::{CapabilityDescriptor, CapabilityRequest, ShareScope};
    use tower::ServiceExt as _;
    timeout(Duration::from_secs(45), async {
    let worker_identity = NodeIdentity::generate();
    let client_identity = NodeIdentity::generate();
    let worker_net = discovery_for(&worker_identity);
    let client_net = discovery_for(&client_identity);
    let worker_peer = *worker_net.local_peer_id();
    dial_loopback_fixture(&client_net, &worker_net).await;
    let public_transport = Arc::new(EphemeralPublicTransport::dedicated(*client_net.local_peer_id()));
    public_transport.reconcile(true).await.unwrap();
    let ephemeral_net = public_transport.discovery().await.unwrap();
    let ephemeral_peer = *ephemeral_net.local_peer_id();
    assert_ne!(ephemeral_peer, *client_net.local_peer_id());
    // The worker is already listening and the primary is connected. If
    // public routing silently fell back to it, the observed signer/peer
    // assertions below would catch the leak even if the RPC succeeded.
    let addr = worker_net.listen_addrs().await.unwrap().into_iter().next().unwrap();
    ephemeral_net.dial_peer(&format!("{addr}/p2p/{worker_peer}")).await.unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_callback = calls.clone();
    let callback = axum::Router::new().route(
        "/v1/bridge/invoke",
        axum::routing::post(move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<serde_json::Value>| {
            let calls = calls_for_callback.clone();
            async move {
            calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(headers["authorization"], "Bearer worker-secret");
            assert_eq!(body["model_id"], "translator");
            assert_eq!(body["params"]["text"], "Hello");
            axum::Json(serde_json::json!({"ok":true,"output_mime":"text/plain","output_text":"Bonjour","latency_ms":1}))
        }}),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let callback_url = format!("http://{}", listener.local_addr().unwrap());
    let callback_task = tokio::spawn(async move {
        axum::serve(listener, callback).await.unwrap();
    });

    let bridge = Arc::new(BridgeRegistry::new().unwrap());
    let descriptor = CapabilityDescriptor {
        capability_id: "text.translate".into(),
        model_id: "translator".into(),
        display_name: "Translation".into(),
        input_mimes: vec![],
        output_mime: "text/plain".into(),
        max_input_bytes: phase_protocol::MAX_CAPABILITY_INPUT_BYTES,
        max_output_bytes: phase_protocol::MAX_CAPABILITY_OUTPUT_BYTES,
        estimated_memory_mib: 512,
        public_share_eligible: true,
        share_scope: ShareScope::PublicPool,
    };
    let mut private_descriptor = descriptor.clone();
    private_descriptor.model_id = "private-translator".into();
    private_descriptor.share_scope = ShareScope::LocalOnly;
    bridge
        .register(BridgeRegistration {
            provider_id: "worker".into(),
            provider_name: "Private installation name".into(),
            callback_url,
            callback_token: "worker-secret".into(),
            capabilities: vec![private_descriptor, descriptor.clone()],
        })
        .unwrap();

    let transport = Arc::new(MockDht::default());
    let worker_registry = ModelRegistry::new(worker_identity.clone(), transport.clone());
    let worker_config = NodeConfigStore::in_memory(NodeConfig {
        public_donate_enabled: true,
        public_donate_bridged_capabilities: false,
        ..Default::default()
    });
    assert!(!worker_registry
        .publish_public_catalog(&worker_config.snapshot())
        .await
        .unwrap());
    let worker_policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    let queue = SlotQueue::with_policy(SlotQueueConfig::default(), worker_policy.clone());
    let handler = make_capability_relay_handler(
        None,
        bridge.clone(),
        None,
        queue,
        worker_identity.clone(),
        worker_policy.clone(),
        worker_config.clone(),
    );
    let public_senders = Arc::new(StdMutex::new(Vec::new()));
    let observed = public_senders.clone();
    worker_net
        .set_job_relay_stream_handler(Some(Arc::new(move |peer, open, controls, frames| {
            let job: SignedManifest<JobSpec> = serde_json::from_slice(&open.payload).unwrap();
            let is_public = matches!(&job.payload,
                JobSpec::Capability(phase_protocol::CapabilityJobSpec::Catalog {
                    requested_scope: ShareScope::PublicPool, ..
                } | phase_protocol::CapabilityJobSpec::Invoke {
                    requested_scope: ShareScope::PublicPool, ..
                })
            );
            if is_public {
                observed.lock().unwrap().push((peer, job));
            }
            handler(peer, open, controls, frames)
        })))
        .unwrap();

    let client_registry = Arc::new(ModelRegistry::new(
        client_identity.clone(),
        transport.clone(),
    ));
    client_registry
        .refresh_public_pool_peers(
            PeerId::random(),
            vec![phase_net::discovery::RendezvousPeer {
                namespace: phase_net::discovery::PUBLIC_POOL_NAMESPACE.into(),
                peer_id: worker_peer,
                addresses: vec!["/ip4/127.0.0.1/tcp/4001".parse().unwrap()],
                ttl_seconds: 120,
            }],
        )
        .await;
    assert!(!client_registry.is_public_pool_peer(&worker_peer));
    let client_policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig::default(),
        PolicyState::default(),
    ));
    let client_config = NodeConfigStore::in_memory(NodeConfig {
        public_consume_enabled: true,
        ..Default::default()
    });
    let temp = tempfile::tempdir().unwrap();
    let token_path = temp.path().join("control.token");
    let consumer = crate::consumer::ConsumerControl::open(
        client_identity.clone(),
        transport.clone(),
        client_policy.clone(),
        temp.path().join("grants.json"),
        token_path.clone(),
    )
    .unwrap();
    let token = std::fs::read_to_string(&token_path).unwrap();
    let worker_control = crate::consumer::ConsumerControl::open_with_bridge_token(
        worker_identity.clone(),
        transport,
        worker_policy.clone(),
        temp.path().join("worker-grants.json"),
        temp.path().join("worker-control.token"),
        temp.path().join("worker-bridge.token"),
    )
    .unwrap();
    let router = Arc::new(
        Router::new(
            None,
            client_registry.clone(),
            client_policy.clone(),
            client_identity.clone(),
            client_net.clone(),
        )
        .with_remote_access(Some(consumer.clone()), false)
        .with_public_config(client_config.clone())
        .with_public_transport(public_transport.clone()),
    );
    let app = crate::ollama::router(
        crate::ollama::AppState {
            router: router.clone(),
            client_identity: client_identity.clone(),
            registry: client_registry,
            model_dir: None,
            artifact_store: None,
            verified_model_dir: None,
            content_plane: None,
            consumer: consumer.clone(),
            discovery: client_net,
            policy: client_policy.clone(),
            node_config: client_config.clone(),
            cached_probe: Default::default(),
            runtime_lock: Default::default(),
            started_at: TokioInstant::now(),
            shard_stage_bridge_port: None,
            tor_socks5_proxy: None,
        },
        true,
    );
    let idle_deadline = public_transport.idle_deadline().await.unwrap();
    // Worker-controlled share_scope alone cannot opt it into Public Pool.
    assert!(router.remote_capabilities().await.is_empty());
    worker_config.update(|config| { config.public_donate_bridged_capabilities = true; Ok(()) }).unwrap();
    let offers = router.remote_capabilities().await;
    assert_eq!(offers.len(), 1);
    assert_eq!(offers[0].tier, PeerTier::PublicPool);
    let remote_descriptor = &offers[0].descriptor;
    assert_eq!(remote_descriptor.capability_id, descriptor.capability_id);
    assert_eq!(remote_descriptor.model_id, descriptor.model_id);
    assert_eq!(remote_descriptor.max_input_bytes, 180 * 1024);
    assert_eq!(remote_descriptor.max_output_bytes, 4 * 1024 * 1024);
    assert_eq!(offers[0].provider_name, "Public capability provider");
    let catalog = axum::http::Request::builder()
        .uri("/api/lucid/capabilities")
        .header("Host", "127.0.0.1:11434")
        .header("Authorization", format!("Bearer {}", token.trim()))
        .body(axum::body::Body::empty())
        .unwrap();
    let response = app.clone().oneshot(catalog).await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap(),
    ).unwrap();
    assert_eq!(body["capabilities"][0]["source"], "peer");
    assert_eq!(body["capabilities"][0]["route"], "public-pool");
    assert_eq!(body["capabilities"][0]["max_input_bytes"], 180 * 1024);
    assert_eq!(
        public_transport.idle_deadline().await.unwrap(),
        idle_deadline,
        "successful background and HTTP catalog refreshes must not postpone idle rotation"
    );

    let request = CapabilityRequest {
        capability_id: "text.translate".into(),
        model_id: Some("translator".into()),
        params: serde_json::json!({"text":"Hello","src":"en","dst":"fr"}),
        input_mime: None,
        input_base64: None,
        allow_public_pool: Some(true),
    };
    let mut private_request = request.clone();
    private_request.allow_public_pool = None;
    router
        .preflight_remote_capability(&offers[0], &private_request)
        .await
        .unwrap();
    assert_eq!(
        public_transport.idle_deadline().await.unwrap(),
        idle_deadline,
        "preflight must not postpone idle rotation"
    );
    let mut invalid = private_request.clone();
    invalid.params = serde_json::json!({"text": "Hello", "unsupported": true});
    assert_eq!(
        router.preflight_remote_capability(&offers[0], &invalid).await,
        Err(CapabilityPreflightError::InvalidInput)
    );
    assert_eq!(public_transport.idle_deadline().await.unwrap(), idle_deadline);
    let invalid_request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/lucid/capabilities/invoke")
        .header("Host", "127.0.0.1:11434")
        .header("Authorization", format!("Bearer {}", token.trim()))
        .header("Content-Type", "application/json")
        .body(axum::body::Body::from(serde_json::to_vec(&invalid).unwrap()))
        .unwrap();
    let response = app.clone().oneshot(invalid_request).await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    for (header, allow) in [
        (None, None),
        (Some(("X-Lucid-No-Public-Fallback", "true")), None),
        (Some(("X-Lucid-Allow-Public-Capability", "true")), Some(false)),
    ] {
        private_request.allow_public_pool = allow;
        let mut guarded = axum::http::Request::builder()
            .method("POST")
            .uri("/api/lucid/capabilities/invoke")
            .header("Host", "127.0.0.1:11434")
            .header("Authorization", format!("Bearer {}", token.trim()))
            .header("Content-Type", "application/json");
        if let Some((name, value)) = header {
            guarded = guarded.header(name, value);
        }
        let guarded = guarded.body(axum::body::Body::from(
            serde_json::to_vec(&private_request).unwrap(),
        )).unwrap();
        let response = app.clone().oneshot(guarded).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::PRECONDITION_REQUIRED);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap(),
        ).unwrap();
        assert_eq!(body["error"], "public_pool_approval_required");
        assert_eq!(body["public_fallback_available"], true);
        assert_eq!(body["capability_id"], "text.translate");
        assert_eq!(body["provider_count"], 1);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
    assert_eq!(
        public_transport.idle_deadline().await.unwrap(),
        idle_deadline,
        "unapproved public capability requests must not renew idle time"
    );
    let approved = axum::http::Request::builder()
        .method("POST")
        .uri("/api/lucid/capabilities/invoke")
        .header("Host", "127.0.0.1:11434")
        .header("Authorization", format!("Bearer {}", token.trim()))
        .header("Content-Type", "application/json")
        .header("X-Lucid-No-Public-Fallback", "true")
        .body(axum::body::Body::from(serde_json::to_vec(&request).unwrap()))
        .unwrap();
    let response = app.oneshot(approved).await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert_eq!(response.headers()["x-lucid-route"], "public-pool");
    assert_eq!(response.headers()["x-lucid-verification"], "receipt-verified");
    let body: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(body["output_text"], "Bonjour");
    assert_eq!(body["provider_name"], "Public capability provider");
    assert_eq!(body["artifact_sha256"], hex::encode(Sha256::digest(b"Bonjour")));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        public_transport.idle_deadline().await.unwrap() > idle_deadline,
        "a real invocation must renew the idle deadline"
    );
    {
        let public_senders = public_senders.lock().unwrap();
        assert!(public_senders.iter().any(|(_, job)| matches!(&job.payload,
            JobSpec::Capability(phase_protocol::CapabilityJobSpec::Invoke { .. }))));
        for (peer, job) in public_senders.iter() {
            assert_eq!(*peer, ephemeral_peer);
            assert!(job.verify_for_remote_execution().is_ok());
            assert!(signer_matches_peer(&job.signer_pubkey, ephemeral_peer));
            assert!(!signer_matches_peer(&job.signer_pubkey, peer_id_of(&client_identity)));
        }
    }

    worker_config.update(|config| { config.public_donate_bridged_capabilities = false; Ok(()) }).unwrap();
    assert!(router
        .invoke_remote_capability(&offers[0], request.clone())
        .await
        .is_err());
    assert!(router.remote_capabilities().await.is_empty());
    worker_config.set_public_donate_enabled(false).unwrap();
    // A previously discovered offer can reach preflight after the transport
    // is stopped. It must be classified as unavailable, not bad input.
    ephemeral_net.shutdown().await;
    assert!(client_config.snapshot().public_consume_enabled);
    assert_eq!(
        router.preflight_remote_capability(&offers[0], &request).await,
        Err(CapabilityPreflightError::TransportUnavailable)
    );
    client_config.set_public_consume_enabled(false).unwrap();
    public_transport.reconcile(false).await.unwrap();
    assert!(router.remote_capabilities().await.is_empty());
    client_policy
        .update_config(|policy| {
            policy
                .authorized_submitters
                .push(hex::encode(worker_identity.verifying_key().to_bytes()))
        })
        .unwrap();
    worker_policy
        .update_config(|policy| {
            policy
                .authorized_submitters
                .push(hex::encode(client_identity.verifying_key().to_bytes()))
        })
        .unwrap();
    worker_config.update(|config| { config.providing_enabled = true; Ok(()) }).unwrap();
    // Both peers' explicit inbound ACLs are not an outbound grant.
    assert!(router.remote_capabilities().await.is_empty());

    let invitation = worker_control.create_invitation(900).await.unwrap();
    consumer.enroll(&invitation.invitation).await.unwrap();
    let server = worker_control.spawn_server();
    timeout(Duration::from_secs(10), async {
        while consumer.enrollment_status().state != "authorized" {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }).await.unwrap();
    server.abort();

    worker_config.update(|config| { config.providing_enabled = false; Ok(()) }).unwrap();
    assert!(router.remote_capabilities().await.is_empty());
    worker_config.update(|config| { config.providing_enabled = true; Ok(()) }).unwrap();
    let trusted = router.remote_capabilities().await;
    assert_eq!(trusted.len(), 1);
    assert_eq!(trusted[0].tier, PeerTier::TrustedCircle);
    assert_eq!(trusted[0].provider_name, "Private installation name");
    assert_eq!(
        router
            .invoke_remote_capability(&trusted[0], request)
            .await
            .unwrap()
            .output_text
            .as_deref(),
        Some("Bonjour")
    );
    bridge.unregister("worker").unwrap();
    assert!(router.remote_capabilities().await.is_empty());
    callback_task.abort();
    }).await.expect("capability integration deadline");
}

// --- Models larger than this computer's memory -------------------------

const FIT_GIB: u64 = 1 << 30;

/// The fit limit is about what this node offers to the network. The owner's
/// own requests route exactly as before.
#[tokio::test]
async fn a_local_request_still_routes_local_for_a_model_over_the_fit_limit() {
    let (router, registry) = make_router_with_local_model().await;
    let cid = ModelCid([1; 32]);
    registry
        .register_installed_content_for_tests("qwen3-mini", cid, 40 * FIT_GIB)
        .await
        .unwrap();
    registry.set_local_fit_limit(16 * FIT_GIB).await;
    assert!(registry.local_unfit_reason(&cid).await.is_some());

    for requested in ["qwen3-mini".to_string(), cid.to_hex()] {
        for local_only in [false, true] {
            let (decision, routed_cid) = router.route_with_cid(&requested, local_only).await;
            assert!(
                matches!(decision.via, RouteVia::Local),
                "{:?}",
                decision.via
            );
            assert_eq!(routed_cid, Some(cid));
        }
        assert!(router
            .ready_chat_model(&requested, false, false)
            .await
            .is_some());
    }
}

#[tokio::test]
async fn relay_refuses_a_model_over_the_fit_limit_without_dispatch_or_detail() {
    let spy = SpyWorker::new();
    let worker: Arc<dyn DynWorker> = Arc::new(spy.clone());
    let registry = registry_with_model("qwen3-mini").await;
    let cid = ModelCid([1; 32]);
    registry
        .register_installed_content_for_tests("qwen3-mini", cid, 40 * FIT_GIB)
        .await
        .unwrap();
    let policy = Arc::new(PolicyEngine::new_for_tests(
        PolicyConfig {
            allow_unauthenticated_jobs: true,
            ..PolicyConfig::default()
        },
        PolicyState::default(),
    ));
    let handler = make_inbound_relay_handler(worker, registry.clone(), policy);
    let client = NodeIdentity::generate();
    let manifest = inference_manifest(&client, &cid.to_hex(), None);
    let body = serde_json::to_vec(&manifest).unwrap();

    registry.set_local_fit_limit(16 * FIT_GIB).await;
    match handler(PeerId::random(), body).await {
        JobRelayResponse::Err { reason } => {
            assert_eq!(reason, "this peer does not offer this model");
        }
        other => panic!("expected a fit refusal, got {other:?}"),
    }
    assert_eq!(
        spy.call_count(),
        0,
        "a model that is not offered must not dispatch"
    );

    // Control: with no limit the same peer accepts the same model.
    registry.set_local_fit_limit(0).await;
    let manifest = inference_manifest(&NodeIdentity::generate(), &cid.to_hex(), None);
    let response = handler(PeerId::random(), serde_json::to_vec(&manifest).unwrap()).await;
    assert!(
        !matches!(&response, JobRelayResponse::Err { reason } if reason == LOCAL_UNFIT_RELAY_REFUSAL),
        "{response:?}"
    );
    assert_eq!(
        spy.call_count(),
        1,
        "control: the job is dispatched with no limit"
    );
}
