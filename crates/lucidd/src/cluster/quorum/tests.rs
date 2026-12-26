// SPDX-License-Identifier: AGPL-3.0-or-later

use super::test_support::*;
use super::*;

const CID: &str = "5151515151515151515151515151515151515151515151515151515151515151";

/// llama.cpp b12651 `llama_model::load_tensors` device assignment under full
/// offload (`src/llama-model.cpp`): cumulative split points normalised by
/// their sum, `act_gpu_layers = n_layer + 1`, and `upper_bound` over
/// `il / act_gpu_layers` in f32. Index `n_layer` is the output layer.
fn llama_cpp_devices(weights: &[u32], n_layer: u32) -> Vec<usize> {
    let mut splits: Vec<f32> = Vec::with_capacity(weights.len());
    let mut sum = 0.0_f32;
    for weight in weights {
        sum += *weight as f32;
        splits.push(sum);
    }
    for split in &mut splits {
        *split /= sum;
    }
    let act = (n_layer + 1) as f32;
    (0..=n_layer)
        .map(|il| {
            let value = il as f32 / act;
            splits
                .iter()
                .position(|split| *split > value)
                .unwrap_or(weights.len() - 1)
        })
        .collect()
}

fn plan_with(layers: u32, helper_layers: &[u32], local_layers: u32) -> ActiveSlicePlan {
    let mut weights = helper_layers.to_vec();
    weights.push(local_layers);
    assert_eq!(weights.iter().sum::<u32>(), layers);
    let mut start = 0;
    let assignments = weights
        .iter()
        .enumerate()
        .map(|(index, count)| {
            let device = crate::shard_plan::DeviceSliceAssignment {
                peer_id: (index < helper_layers.len()).then(|| PeerId::random().to_string()),
                slices: 1,
                layer_start: start,
                layer_end: start + count,
                layer_count: *count,
                estimated_bytes: 0,
                backend: "cuda".into(),
            };
            start += count;
            device
        })
        .collect::<Vec<_>>();
    let helpers = assignments
        .iter()
        .filter_map(|device| device.peer_id.as_ref()?.parse().ok())
        .collect();
    ActiveSlicePlan {
        model_cid: CID.to_string(),
        plan: SliceQuorumPlan {
            model_cid: CID.to_string(),
            ctx_size: CTX,
            kv_cache_q8: false,
            required_slices: weights.len() as u32,
            online_slices: weights.len() as u32,
            slice_bytes: 1,
            coordinator_overhead_bytes: 0,
            local_slices: 1,
            state: QuorumState::Ready,
            assignments,
            tensor_split_weights: weights,
            plan_fingerprint: [1; 32],
        },
        helpers,
    }
}

fn layer_counts(devices: &[usize], layers: u32, device_count: usize) -> Vec<u32> {
    let mut counts = vec![0_u32; device_count];
    for device in &devices[..layers as usize] {
        counts[*device] += 1;
    }
    counts
}

#[test]
fn the_launch_split_puts_exactly_the_planned_layers_on_each_device() {
    let mut naive_was_wrong = false;
    for (layers, helper_layers, local_layers) in [
        (40, vec![12, 12], 16),
        (94, vec![9, 10, 9, 10, 9, 10, 9, 10, 9], 9),
        (64, vec![1], 63),
        (80, vec![79], 1),
        (61, vec![20, 20], 21),
    ] {
        let plan = plan_with(layers, &helper_layers, local_layers);
        let split: Vec<u32> = plan
            .launch_tensor_split()
            .unwrap()
            .split(',')
            .map(|weight| weight.parse().unwrap())
            .collect();
        let devices = llama_cpp_devices(&split, layers);
        let mut expected = helper_layers.clone();
        expected.push(local_layers);
        assert_eq!(
            layer_counts(&devices, layers, split.len()),
            expected,
            "{layers} layers, split {split:?}"
        );
        assert_eq!(
            devices[layers as usize],
            split.len() - 1,
            "the output head stays on the coordinator"
        );
        // Plain layer counts (without the output slot) misplace layers.
        let naive = llama_cpp_devices(&plan.plan.tensor_split_weights, layers);
        naive_was_wrong |= layer_counts(&naive, layers, split.len()) != expected;
    }
    assert!(naive_was_wrong, "the output slot correction must matter");
    assert_eq!(plan_with(40, &[], 40).launch_tensor_split(), None);
}

#[tokio::test(start_paused = true)]
async fn helpers_count_only_after_two_offers_and_the_model_waits_until_then() {
    let cluster = cluster(CID, 3, &[4, 4]);
    assert!(cluster.layout.required_slices > 3 + 4);
    assert!(cluster.layout.required_slices <= 3 + 8);

    // Before any evaluation the model is not ready (and not hidden).
    assert!(matches!(
        cluster.handle.spawn_plan(CID),
        SpawnPlan::NotReady(_)
    ));
    assert!(!cluster.handle.hides(CID));

    cluster.poll().await;
    let view = &cluster.handle.snapshot()[0];
    assert_eq!(view.state, PublicQuorumState::Waiting);
    assert_eq!(view.online_slices, 3, "only the coordinator counts so far");
    assert!(view
        .helpers
        .iter()
        .all(|helper| helper.status == HelperStatus::Stale));
    assert!(cluster.handle.hides(CID));
    let SpawnPlan::NotReady(reason) = cluster.handle.spawn_plan(CID) else {
        panic!("not ready yet");
    };
    assert_eq!(
        reason,
        format!(
            "{QUORUM_REFUSAL_PREFIX}: 3/{} slices online",
            cluster.layout.required_slices
        )
    );

    cluster.poll().await;
    let view = &cluster.handle.snapshot()[0];
    assert_eq!(view.state, PublicQuorumState::Ready, "{view:?}");
    assert_eq!(view.online_slices, view.required_slices);
    assert!(view
        .helpers
        .iter()
        .all(|helper| helper.status == HelperStatus::Online));
    let SpawnPlan::Ready(plan) = cluster.handle.spawn_plan(CID) else {
        panic!("ready");
    };
    assert_eq!(plan.helpers.len(), 2);
    assert!(!cluster.handle.hides(CID));
    assert!(matches!(
        cluster.handle.route_quorum(CID),
        RouteQuorum::Ready {
            uses_helpers: true,
            ..
        }
    ));
    // The model is advertised only once it is ready.
    assert_eq!(
        *cluster.models.advertised.lock().unwrap(),
        [(CID.to_string(), false), (CID.to_string(), true)]
    );
}

#[tokio::test(start_paused = true)]
async fn a_model_that_fits_locally_is_ready_without_helpers() {
    let cluster = cluster(CID, 64, &[]);
    cluster.poll().await;
    let SpawnPlan::Ready(plan) = cluster.handle.spawn_plan(CID) else {
        panic!("a self-sufficient model is ready");
    };
    assert!(!plan.uses_helpers());
    assert_eq!(plan.launch_tensor_split(), None);
    assert_eq!(
        cluster.handle.route_quorum(CID),
        RouteQuorum::Ready {
            uses_helpers: false,
            max_helper_rtt_ms: None,
        }
    );
}

#[tokio::test(start_paused = true)]
async fn missed_polls_drop_a_helper_only_after_three_and_refusals_drop_it_at_once() {
    let cluster = cluster(CID, 3, &[4, 4]);
    cluster.poll().await;
    cluster.poll().await;
    assert!(matches!(
        cluster.handle.spawn_plan(CID),
        SpawnPlan::Ready(_)
    ));

    let flaky = cluster.helpers[0];
    cluster.transport.set(flaky, Behavior::Fail);
    for _ in 0..2 {
        cluster.poll().await;
        assert!(
            matches!(cluster.handle.spawn_plan(CID), SpawnPlan::Ready(_)),
            "one or two missed polls do not drop a counted helper"
        );
    }
    cluster.poll().await;
    assert!(matches!(
        cluster.handle.spawn_plan(CID),
        SpawnPlan::NotReady(_)
    ));
    assert_eq!(
        cluster.handle.snapshot()[0].state,
        PublicQuorumState::Waiting
    );

    // Back: two good offers again before it counts.
    cluster.transport.set(
        flaky,
        Behavior::Offer {
            slices: 4,
            serving: true,
        },
    );
    cluster.poll().await;
    assert!(matches!(
        cluster.handle.spawn_plan(CID),
        SpawnPlan::NotReady(_)
    ));
    cluster.poll().await;
    assert!(matches!(
        cluster.handle.spawn_plan(CID),
        SpawnPlan::Ready(_)
    ));

    // A refusal (paused, cluster off) drops it immediately.
    cluster.transport.set(flaky, Behavior::Refuse);
    cluster.poll().await;
    assert!(matches!(
        cluster.handle.spawn_plan(CID),
        SpawnPlan::NotReady(_)
    ));
    assert_eq!(
        cluster.handle.snapshot()[0].helpers[0].status,
        HelperStatus::Refused
    );
}

#[tokio::test(start_paused = true)]
async fn a_helper_in_use_elsewhere_is_named_and_returns_when_it_is_free() {
    let cluster = cluster(CID, 3, &[4, 4]);
    let busy = cluster.helpers[0];
    let offering = Behavior::Offer {
        slices: 4,
        serving: true,
    };
    let status = || cluster.handle.snapshot()[0].helpers[0].status;
    cluster.poll().await;
    cluster.poll().await;
    let SpawnPlan::Ready(plan) = cluster.handle.spawn_plan(CID) else {
        panic!("ready");
    };

    // Its next answer takes it out of the plan before anything is loaded.
    cluster.transport.set(busy, Behavior::InUse);
    cluster.poll().await;
    let view = &cluster.handle.snapshot()[0];
    assert_eq!(view.helpers[0].status, HelperStatus::InUse);
    let reason = view.reason.clone().unwrap();
    assert!(
        reason.ends_with(&format!(
            "in use by another computer: {}",
            view.helpers[0].label
        )),
        "{reason}"
    );
    // The refusal may reach a remote requester, so it names no device.
    let SpawnPlan::NotReady(refusal) = cluster.handle.spawn_plan(CID) else {
        panic!("not ready without the busy helper");
    };
    assert!(refusal.ends_with("; a helper is in use by another computer"));
    assert!(!refusal.contains(&view.helpers[0].label));

    // Free again: it counts after the usual two offers.
    cluster.transport.set(busy, offering);
    cluster.poll().await;
    cluster.poll().await;
    assert_eq!(status(), HelperStatus::Online);
    assert!(matches!(
        cluster.handle.spawn_plan(CID),
        SpawnPlan::Ready(_)
    ));

    // Found busy only while attaching: it stops counting at once, but is not
    // benched like a helper that failed.
    cluster
        .handle
        .report_load_failed(CID, plan.fingerprint(), &[], &[busy]);
    assert_eq!(status(), HelperStatus::InUse);
    cluster.poll().await;
    cluster.poll().await;
    assert_eq!(status(), HelperStatus::Online);
    assert!(matches!(
        cluster.handle.spawn_plan(CID),
        SpawnPlan::Ready(_)
    ));
}

#[tokio::test(start_paused = true)]
async fn a_busy_helper_that_goes_away_is_no_longer_shown_as_in_use() {
    let cluster = cluster(CID, 3, &[4, 4]);
    let busy = cluster.helpers[0];
    let metadata = || cluster.handle.peer_metadata()[&busy.to_string()].clone();
    cluster.transport.set(
        busy,
        Behavior::NamedOffer {
            slices: 4,
            device_name: "Studio",
            hardware_summary: "RTX 5060 Ti",
        },
    );
    cluster.poll().await;
    cluster.transport.set(busy, Behavior::InUse);
    cluster.poll().await;
    assert_eq!(
        metadata().refusal_reason.as_deref(),
        Some(crate::shard_worker::SHARD_RPC_IN_USE)
    );

    cluster.transport.set(busy, Behavior::Fail);
    cluster.poll().await;
    assert_eq!(
        cluster.handle.snapshot()[0].helpers[0].status,
        HelperStatus::Stale
    );
    let gone = metadata();
    assert_eq!((gone.status.as_str(), gone.refusal_reason), ("stale", None));
    assert_eq!(gone.device_name.as_deref(), Some("Studio"));
    assert_eq!(gone.hardware_summary.as_deref(), Some("RTX 5060 Ti"));

    // Other refusals still say what to fix on that device.
    cluster.transport.set(busy, Behavior::Refuse);
    cluster.poll().await;
    cluster.transport.set(busy, Behavior::Fail);
    cluster.poll().await;
    assert_eq!(metadata().status, "refused");
}

#[tokio::test(start_paused = true)]
async fn old_or_mismatched_helpers_are_marked_update_required() {
    let cluster = cluster(CID, 3, &[4, 4]);
    cluster
        .transport
        .set(cluster.helpers[0], Behavior::Unsupported);
    cluster
        .transport
        .set(cluster.helpers[1], Behavior::OtherRuntime { slices: 4 });
    cluster.poll().await;
    cluster.poll().await;
    let view = &cluster.handle.snapshot()[0];
    assert!(view
        .helpers
        .iter()
        .all(|helper| helper.status == HelperStatus::UpdateRequired));
    assert_eq!(view.state, PublicQuorumState::Waiting);
}

#[tokio::test(start_paused = true)]
async fn a_helper_that_is_not_serving_does_not_count() {
    let cluster = cluster(CID, 3, &[4, 4]);
    cluster.transport.set(
        cluster.helpers[0],
        Behavior::Offer {
            slices: 4,
            serving: false,
        },
    );
    cluster.poll().await;
    cluster.poll().await;
    assert!(matches!(
        cluster.handle.spawn_plan(CID),
        SpawnPlan::NotReady(_)
    ));
    assert_eq!(
        cluster.handle.snapshot()[0].helpers[0].status,
        HelperStatus::Stale
    );
}

#[tokio::test(start_paused = true)]
async fn a_lost_tunnel_drops_the_helper_at_once_and_a_failed_load_excludes_it() {
    let cluster = cluster(CID, 3, &[4, 4, 4]);
    cluster.poll().await;
    cluster.poll().await;
    let SpawnPlan::Ready(first) = cluster.handle.spawn_plan(CID) else {
        panic!("ready");
    };
    let mut updates = cluster.handle.subscribe();
    updates.borrow_and_update();

    // A live tunnel loss replans without waiting for a poll, onto the
    // remaining helpers, and notifies the worker.
    let lost = first.helpers[0];
    cluster.handle.report_helpers_lost(&[lost]);
    assert!(updates.has_changed().unwrap());
    let SpawnPlan::Ready(second) = cluster.handle.spawn_plan(CID) else {
        panic!("still ready on the other helpers");
    };
    assert!(!second.helpers.contains(&lost));
    assert_ne!(second.fingerprint(), first.fingerprint());

    // A helper that failed to attach is excluded for 10 minutes, even
    // though it keeps offering capacity.
    let failed = second.helpers[0];
    cluster
        .handle
        .report_load_failed(CID, second.fingerprint(), &[failed], &[]);
    for _ in 0..3 {
        cluster.poll().await;
    }
    let failed_index = cluster.helpers.iter().position(|h| *h == failed).unwrap();
    assert_eq!(
        cluster.handle.snapshot()[0].helpers[failed_index].status,
        HelperStatus::Stale
    );
    if let SpawnPlan::Ready(plan) = cluster.handle.spawn_plan(CID) {
        assert!(!plan.helpers.contains(&failed));
    }
    tokio::time::advance(LOAD_FAILURE_EXCLUSION + Duration::from_secs(1)).await;
    cluster.poll().await;
    cluster.poll().await;
    assert_eq!(
        cluster.handle.snapshot()[0].helpers[failed_index].status,
        HelperStatus::Online
    );
}

#[tokio::test(start_paused = true)]
async fn a_ready_model_is_not_repacked_mid_session_but_is_when_idle_or_on_rebalance() {
    // A big helper joins later: with it, fewer helpers would suffice.
    let cluster = cluster(CID, 3, &[3, 3, 16]);
    let big = cluster.helpers[2];
    cluster.transport.set(big, Behavior::Fail);
    cluster.poll().await;
    cluster.poll().await;
    let SpawnPlan::Ready(first) = cluster.handle.spawn_plan(CID) else {
        panic!("ready on two helpers");
    };
    assert_eq!(first.helpers.len(), 2);

    cluster.transport.set(
        big,
        Behavior::Offer {
            slices: 16,
            serving: true,
        },
    );
    cluster.handle.report_used(CID);
    cluster.poll().await;
    cluster.poll().await;
    let SpawnPlan::Ready(kept) = cluster.handle.spawn_plan(CID) else {
        panic!("ready");
    };
    assert_eq!(
        kept.fingerprint(),
        first.fingerprint(),
        "a joining helper does not repack a model in use"
    );

    // Idle for 10 minutes: repacked onto the single big helper.
    tokio::time::advance(IDLE_REPACK_AFTER + Duration::from_secs(1)).await;
    cluster.poll().await;
    let SpawnPlan::Ready(repacked) = cluster.handle.spawn_plan(CID) else {
        panic!("ready");
    };
    assert_eq!(repacked.helpers, [big]);

    // Back on the two small helpers after the big one leaves.
    cluster.transport.set(big, Behavior::Fail);
    for _ in 0..3 {
        cluster.poll().await;
    }
    let SpawnPlan::Ready(back) = cluster.handle.spawn_plan(CID) else {
        panic!("ready on the two small helpers again");
    };
    assert_eq!(back.helpers.len(), 2);

    // It returns while the model is in use: an operator rebalance repacks.
    cluster.transport.set(
        big,
        Behavior::Offer {
            slices: 16,
            serving: true,
        },
    );
    cluster.handle.report_used(CID);
    cluster.poll().await;
    cluster.poll().await;
    let SpawnPlan::Ready(still) = cluster.handle.spawn_plan(CID) else {
        panic!("ready");
    };
    assert_eq!(still.fingerprint(), back.fingerprint());
    cluster.engine.poll_everyone(true).await;
    let SpawnPlan::Ready(rebalanced) = cluster.handle.spawn_plan(CID) else {
        panic!("ready");
    };
    assert_eq!(rebalanced.helpers, [big]);
}

#[tokio::test(start_paused = true)]
async fn slice_overrides_and_unreadable_models_are_reflected() {
    let cluster = cluster(CID, 3, &[4, 4]);
    cluster
        .node_config
        .update(|config| {
            config.cluster_slice_overrides.insert(CID.to_string(), 4);
            Ok(())
        })
        .unwrap();
    cluster.poll().await;
    assert_eq!(cluster.handle.snapshot()[0].required_slices, 4);

    cluster.models.models.lock().unwrap()[0].spec = Err("layout unreadable".to_string());
    cluster.poll().await;
    let view = &cluster.handle.snapshot()[0];
    assert_eq!(view.state, PublicQuorumState::Blocked);
    assert_eq!(view.reason.as_deref(), Some("layout unreadable"));
}

#[tokio::test(start_paused = true)]
async fn loading_is_reported_and_the_public_view_carries_no_peer_ids() {
    let cluster = cluster(CID, 3, &[4, 4]);
    cluster.poll().await;
    cluster.poll().await;
    let SpawnPlan::Ready(plan) = cluster.handle.spawn_plan(CID) else {
        panic!("ready");
    };
    cluster.handle.report_loading(CID, plan.fingerprint());
    assert_eq!(
        cluster.handle.snapshot()[0].state,
        PublicQuorumState::Loading
    );
    cluster.handle.report_loaded(CID, plan.fingerprint());
    assert_eq!(cluster.handle.snapshot()[0].state, PublicQuorumState::Ready);

    let json = serde_json::to_value(cluster.handle.snapshot()).unwrap();
    let entry = &json[0];
    for key in [
        "model",
        "model_cid",
        "ctx_size",
        "required_slices",
        "online_slices",
        "state",
        "reason",
        "slice_bytes",
        "local_slices",
        "helpers",
    ] {
        assert!(entry.get(key).is_some(), "missing {key}");
    }
    assert_eq!(entry["state"], "ready");
    assert_eq!(entry["helpers"][0]["label"], "Helper 1");
    assert_eq!(entry["helpers"][0]["status"], "online");
    assert_eq!(entry["helpers"][0]["backend"], "cuda");
    let text = json.to_string();
    for helper in &cluster.helpers {
        assert!(!text.contains(&helper.to_string()), "PeerId leaked: {text}");
    }

    let telemetry = cluster.handle.telemetry(&[]).unwrap();
    assert_eq!(telemetry.state, PublicQuorumState::Ready);
    assert_eq!(telemetry.required, telemetry.online);
    assert_eq!(
        telemetry.local_slices
            + telemetry
                .helper_slices
                .iter()
                .map(|(_, slices)| slices)
                .sum::<u32>(),
        telemetry.required
    );
    let total_layers = telemetry.total_layers.expect("total_layers present");
    let local_layers = telemetry.local_layers.expect("local_layers present");
    let helper_layers: u32 = cluster
        .helpers
        .iter()
        .filter_map(|peer| telemetry.layers_for(peer))
        .sum();
    assert_eq!(local_layers + helper_layers, total_layers);
    assert!(cluster
        .helpers
        .iter()
        .all(|peer| telemetry.backend_for(peer).is_some()));
}

#[tokio::test(start_paused = true)]
async fn rebalance_returns_once_its_own_repack_has_run() {
    let Cluster { handle, engine, .. } = cluster(CID, 3, &[4, 4]);
    let _engine = engine.spawn();
    // Unrelated updates do not end the wait early.
    let waiting = {
        let handle = handle.clone();
        tokio::spawn(async move { handle.rebalance(Duration::from_secs(60)).await })
    };
    handle.report_loaded(CID, [0; 32]);
    tokio::time::timeout(Duration::from_secs(30), waiting)
        .await
        .expect("the rebalance completes")
        .unwrap();
    let state = handle.lock();
    assert_eq!(state.rebalance_completed, state.rebalance_requested);
    assert_eq!(state.rebalance_completed, 1);
}

fn ready_plan_of(cluster: &Cluster) -> ActiveSlicePlan {
    match cluster.handle.spawn_plan(CID) {
        SpawnPlan::Ready(plan) => plan,
        other => panic!("expected a ready plan, got {other:?}"),
    }
}

fn slices_held(plan: &ActiveSlicePlan, peer: &PeerId) -> u32 {
    let peer = peer.to_string();
    plan.plan
        .assignments
        .iter()
        .find(|device| device.peer_id.as_deref() == Some(peer.as_str()))
        .map_or(0, |device| device.slices)
}

#[tokio::test(start_paused = true)]
async fn an_expired_offer_never_sustains_a_ready_plan() {
    let cluster = cluster(CID, 3, &[4, 4]);
    cluster.poll().await;
    cluster.poll().await;
    ready_plan_of(&cluster);

    // The helpers go quiet. Long before three missed polls, their offers
    // expire: the plan stops being handed out at once, before any replan.
    for helper in &cluster.helpers {
        cluster.transport.set(*helper, Behavior::Fail);
    }
    cluster.skew_wall_clock(Duration::from_millis(
        crate::cluster::offer::CAPACITY_OFFER_TTL_MS + 1_000,
    ));
    let SpawnPlan::NotReady(reason) = cluster.handle.spawn_plan(CID) else {
        panic!("an expired offer cannot back a ready plan");
    };
    assert!(reason.starts_with(QUORUM_REFUSAL_PREFIX), "{reason}");
    assert!(cluster.handle.snapshot()[0]
        .helpers
        .iter()
        .all(|helper| helper.status == HelperStatus::Stale));

    // One missed poll later the model is waiting (not still "ready").
    cluster.poll().await;
    assert_eq!(
        cluster.handle.snapshot()[0].state,
        PublicQuorumState::Waiting
    );
    assert!(cluster.handle.hides(CID));
}

#[tokio::test(start_paused = true)]
async fn a_helper_whose_budget_shrinks_below_its_share_is_replanned() {
    let cluster = cluster(CID, 3, &[4, 4]);
    cluster.poll().await;
    cluster.poll().await;
    let first = ready_plan_of(&cluster);
    let (busy, other) = if slices_held(&first, &cluster.helpers[0]) == 4 {
        (cluster.helpers[0], cluster.helpers[1])
    } else {
        (cluster.helpers[1], cluster.helpers[0])
    };
    assert_eq!(slices_held(&first, &busy), 4);
    cluster.handle.report_used(CID);

    // Still counted, still offering, but no longer enough for its 4 slices:
    // replanned at once (not left to run out of memory).
    cluster.transport.set(
        busy,
        Behavior::Offer {
            slices: 2,
            serving: true,
        },
    );
    cluster.poll().await;
    let second = ready_plan_of(&cluster);
    assert_ne!(second.fingerprint(), first.fingerprint());
    assert_eq!(slices_held(&second, &busy), 2);
    assert_eq!(slices_held(&second, &other), 4);

    // Shrinking further leaves too few slices: the model waits.
    cluster.transport.set(
        busy,
        Behavior::Offer {
            slices: 1,
            serving: true,
        },
    );
    cluster.poll().await;
    assert!(matches!(
        cluster.handle.spawn_plan(CID),
        SpawnPlan::NotReady(_)
    ));
    assert_eq!(
        cluster.handle.snapshot()[0].state,
        PublicQuorumState::Waiting
    );
}

#[tokio::test(start_paused = true)]
async fn a_gpu_order_applies_live_and_moves_an_idle_model_back_to_a_returning_favourite() {
    let cluster = cluster(CID, 6, &[4, 4]);
    let [plain, favourite] = [cluster.helpers[0], cluster.helpers[1]];
    cluster.poll().await;
    cluster.poll().await;

    let order = vec![
        favourite.to_string(),
        THIS_DEVICE.to_string(),
        plain.to_string(),
    ];
    cluster.handle.set_gpu_order(order);
    let ordered = ready_plan_of(&cluster);
    assert_eq!(ordered.helpers, [favourite], "no restart, no poll needed");
    assert_eq!(slices_held(&ordered, &favourite), 4);

    // The favourite leaves: the other helper takes over.
    cluster.transport.set(favourite, Behavior::Fail);
    for _ in 0..3 {
        cluster.poll().await;
    }
    let fallback = ready_plan_of(&cluster);
    assert_eq!(fallback.helpers, [plain]);

    // It returns while the model is in use, and is used again once idle.
    cluster.transport.set(
        favourite,
        Behavior::Offer {
            slices: 4,
            serving: true,
        },
    );
    cluster.handle.report_used(CID);
    cluster.poll().await;
    cluster.poll().await;
    assert_eq!(
        ready_plan_of(&cluster).fingerprint(),
        fallback.fingerprint()
    );
    tokio::time::advance(IDLE_REPACK_AFTER + Duration::from_secs(1)).await;
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).helpers, [favourite]);
}

#[tokio::test(start_paused = true)]
async fn a_new_gpu_order_waits_for_a_running_answer_but_a_lost_helper_does_not() {
    let cluster = cluster(CID, 6, &[4, 4]);
    let [first, second] = [cluster.helpers[0], cluster.helpers[1]];
    let ahead = |peer: PeerId| vec![peer.to_string(), THIS_DEVICE.to_string()];
    cluster.handle.set_gpu_order(ahead(first));
    cluster.poll().await;
    cluster.poll().await;
    let answering = ready_plan_of(&cluster);
    assert_eq!(answering.helpers, [first]);

    // Loading, then answering: the plan in use stays, whatever the order.
    cluster.handle.report_loading(CID, answering.fingerprint());
    cluster.handle.set_gpu_order(ahead(second));
    assert_eq!(
        ready_plan_of(&cluster).fingerprint(),
        answering.fingerprint()
    );
    let generation = cluster.handle.begin_generation(CID);
    cluster.handle.report_loaded(CID, answering.fingerprint());
    cluster.poll().await;
    assert_eq!(
        ready_plan_of(&cluster).fingerprint(),
        answering.fingerprint()
    );

    // The next evaluation after the answer applies it, without an idle wait.
    drop(generation);
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).helpers, [second]);

    // Losing the helper replaces the plan even while it answers.
    let _generation = cluster.handle.begin_generation(CID);
    cluster.handle.report_helpers_lost(&[second]);
    assert_eq!(ready_plan_of(&cluster).helpers, [first]);
}

#[tokio::test(start_paused = true)]
async fn a_saved_gpu_order_applies_to_an_unused_model_as_soon_as_the_helper_counts() {
    // The whole model fits here, so the first poll plans it without helpers.
    let cluster = cluster(CID, 16, &[4]);
    let helper = cluster.helpers[0];
    cluster
        .handle
        .set_gpu_order(vec![helper.to_string(), THIS_DEVICE.to_string()]);
    cluster.poll().await;
    assert!(!ready_plan_of(&cluster).uses_helpers());
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).helpers, [helper]);
}

#[tokio::test(start_paused = true)]
async fn a_long_load_is_not_replanned_for_a_preferred_gpu() {
    let cluster = cluster(CID, 6, &[4, 4]);
    let [first, second] = [cluster.helpers[0], cluster.helpers[1]];
    let long_wait = IDLE_REPACK_AFTER + Duration::from_secs(1);
    let offer = Behavior::Offer {
        slices: 4,
        serving: true,
    };
    cluster
        .handle
        .set_gpu_order(vec![second.to_string(), THIS_DEVICE.to_string()]);
    cluster.transport.set(second, Behavior::Refuse);
    cluster.poll().await;
    cluster.poll().await;
    let loading = ready_plan_of(&cluster);
    assert_eq!(loading.helpers, [first]);

    // No generation is waiting for this load (keep-warm, or started by hand).
    cluster.handle.report_loading(CID, loading.fingerprint());
    cluster.transport.set(second, offer);
    cluster.poll().await;
    cluster.poll().await;
    tokio::time::advance(long_wait).await;
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).fingerprint(), loading.fingerprint());

    // Just loaded is not idle, however long the load took.
    cluster.handle.report_loaded(CID, loading.fingerprint());
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).fingerprint(), loading.fingerprint());
    tokio::time::advance(long_wait).await;
    cluster.poll().await;
    let moved = ready_plan_of(&cluster);
    assert_eq!(moved.helpers, [second]);

    // Losing the helper replaces the plan even while it loads.
    cluster.handle.report_loading(CID, moved.fingerprint());
    cluster.handle.report_helpers_lost(&[second]);
    let fallback = ready_plan_of(&cluster);
    assert_eq!(fallback.helpers, [first]);

    // So does a rebalance the operator asks for.
    cluster.handle.report_loading(CID, fallback.fingerprint());
    cluster.poll().await;
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).helpers, [first]);
    cluster.engine.poll_everyone(true).await;
    assert_eq!(ready_plan_of(&cluster).helpers, [second]);
}

#[tokio::test(start_paused = true)]
async fn a_first_load_is_not_replanned_when_a_preferred_helper_appears() {
    let cluster = cluster(CID, 16, &[4]);
    let helper = cluster.helpers[0];
    cluster
        .handle
        .set_gpu_order(vec![helper.to_string(), THIS_DEVICE.to_string()]);
    cluster.poll().await;
    let local = ready_plan_of(&cluster);
    assert!(!local.uses_helpers());

    // Loading starts before the helper counts.
    cluster.handle.report_loading(CID, local.fingerprint());
    cluster.poll().await;
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).fingerprint(), local.fingerprint());
    cluster.handle.report_loaded(CID, local.fingerprint());
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).fingerprint(), local.fingerprint());
    tokio::time::advance(IDLE_REPACK_AFTER + Duration::from_secs(1)).await;
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).helpers, [helper]);
}

#[tokio::test(start_paused = true)]
async fn an_idle_spread_model_moves_back_to_a_preferred_gpu() {
    let cluster = cluster(CID, 16, &[8, 8]);
    let [plain, favourite] = [cluster.helpers[0], cluster.helpers[1]];
    // Two slices: this device and one helper, so both plans use one helper.
    cluster
        .node_config
        .update(|cfg| {
            cfg.cluster_slice_overrides.insert(CID.to_string(), 2);
            Ok(())
        })
        .unwrap();
    cluster.handle.set_spread_mode(ClusterSpreadMode::Spread);
    cluster
        .handle
        .set_gpu_order(vec![favourite.to_string(), plain.to_string()]);
    cluster.transport.set(favourite, Behavior::Refuse);
    cluster.poll().await;
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).helpers, [plain]);

    cluster.handle.report_used(CID);
    cluster.transport.set(
        favourite,
        Behavior::Offer {
            slices: 8,
            serving: true,
        },
    );
    cluster.poll().await;
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).helpers, [plain], "still in use");
    tokio::time::advance(IDLE_REPACK_AFTER + Duration::from_secs(1)).await;
    cluster.poll().await;
    let settled = ready_plan_of(&cluster);
    assert_eq!(settled.helpers, [favourite]);

    // And stays there.
    tokio::time::advance(IDLE_REPACK_AFTER + Duration::from_secs(1)).await;
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).fingerprint(), settled.fingerprint());
}

#[tokio::test(start_paused = true)]
async fn a_long_generation_is_never_repacked_as_idle() {
    let cluster = cluster(CID, 3, &[3, 3, 16]);
    let big = cluster.helpers[2];
    cluster.transport.set(big, Behavior::Fail);
    cluster.poll().await;
    cluster.poll().await;
    let first = ready_plan_of(&cluster);
    assert_eq!(first.helpers.len(), 2);

    // A generation starts and streams for longer than the idle window
    // while a helper that would allow a smaller plan joins.
    let generation = cluster.handle.begin_generation(CID);
    assert_eq!(cluster.handle.generations_in_flight(CID), 1);
    cluster.transport.set(
        big,
        Behavior::Offer {
            slices: 16,
            serving: true,
        },
    );
    cluster.poll().await;
    cluster.poll().await;
    tokio::time::advance(IDLE_REPACK_AFTER * 2).await;
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).fingerprint(), first.fingerprint());

    // Once it ends, the idle window starts over from its end.
    drop(generation);
    assert_eq!(cluster.handle.generations_in_flight(CID), 0);
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).fingerprint(), first.fingerprint());
    tokio::time::advance(IDLE_REPACK_AFTER + Duration::from_secs(1)).await;
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).helpers, [big]);
}

#[tokio::test(start_paused = true)]
async fn a_failed_load_with_nobody_to_blame_backs_the_plan_off_briefly() {
    let cluster = cluster(CID, 3, &[4, 4]);
    cluster.poll().await;
    cluster.poll().await;
    let plan = ready_plan_of(&cluster);

    cluster
        .handle
        .report_load_failed(CID, plan.fingerprint(), &[], &[]);
    let SpawnPlan::NotReady(reason) = cluster.handle.spawn_plan(CID) else {
        panic!("the plan backs off");
    };
    assert!(reason.contains("retrying shortly"), "{reason}");
    // No helper is sidelined for it.
    assert!(cluster.handle.snapshot()[0]
        .helpers
        .iter()
        .all(|helper| helper.status == HelperStatus::Online));

    tokio::time::advance(LOAD_RETRY_BACKOFF + Duration::from_secs(1)).await;
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).fingerprint(), plan.fingerprint());
}

#[tokio::test(start_paused = true)]
async fn only_single_gpu_participants_take_part_in_a_sliced_plan() {
    // A multi-GPU helper and a CPU-only helper are not sliced onto, even
    // with plenty of memory: their RPC servers would not line up with one
    // tensor-split weight each.
    let cluster = cluster(CID, 3, &[8, 8, 4]);
    cluster.transport.set(
        cluster.helpers[0],
        Behavior::Hardware {
            slices: 8,
            backend: "cuda",
            devices: 2,
        },
    );
    cluster.transport.set(
        cluster.helpers[1],
        Behavior::Hardware {
            slices: 8,
            backend: "cpu",
            devices: 1,
        },
    );
    cluster.poll().await;
    cluster.poll().await;
    let view = &cluster.handle.snapshot()[0];
    assert_eq!(view.helpers[0].status, HelperStatus::Refused);
    assert_eq!(view.helpers[1].status, HelperStatus::Refused);
    assert_eq!(view.helpers[2].status, HelperStatus::Online);
    assert_eq!(view.state, PublicQuorumState::Waiting);
    assert_eq!(view.online_slices, 3 + 4);

    // A coordinator without exactly one GPU never slices (blocked, with
    // the reason), but still serves what fits on it alone.
    for (backend, devices) in [("cuda", 2), ("cpu", 0)] {
        let coordinator = cluster_on(CID, 3, &[8], backend, devices);
        coordinator.poll().await;
        coordinator.poll().await;
        let view = &coordinator.handle.snapshot()[0];
        assert_eq!(view.state, PublicQuorumState::Blocked, "{backend}");
        assert!(
            view.reason.as_deref().unwrap().contains("exactly one GPU"),
            "{view:?}"
        );
        let alone = cluster_on(CID, 64, &[8], backend, devices);
        alone.poll().await;
        let SpawnPlan::Ready(plan) = alone.handle.spawn_plan(CID) else {
            panic!("{backend}: a model that fits locally is served");
        };
        assert!(!plan.uses_helpers());
    }
}

#[tokio::test(start_paused = true)]
async fn rate_limited_answers_change_nothing_and_rebalance_skips_recent_helpers() {
    let cluster = cluster(CID, 3, &[4, 4]);
    cluster.poll().await;
    cluster.poll().await;
    let plan = ready_plan_of(&cluster);

    // "Too soon" is not a refusal: the helper keeps counting.
    cluster
        .transport
        .set(cluster.helpers[0], Behavior::RateLimited);
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).fingerprint(), plan.fingerprint());
    assert_eq!(
        cluster.handle.snapshot()[0].helpers[0].status,
        HelperStatus::Online
    );

    // A rebalance right after a poll does not re-ask those helpers.
    let asked = cluster.transport.requests.lock().unwrap().len();
    cluster.engine.poll_once(true, true).await;
    assert_eq!(cluster.transport.requests.lock().unwrap().len(), asked);
    tokio::time::advance(phase_net::CAPACITY_OFFER_MIN_INTERVAL).await;
    cluster.engine.poll_once(true, true).await;
    assert_eq!(
        cluster.transport.requests.lock().unwrap().len(),
        asked + cluster.helpers.len()
    );
}

#[tokio::test(start_paused = true)]
async fn views_and_telemetry_take_every_count_from_one_plan() {
    let cluster = cluster(CID, 3, &[4, 4]);
    cluster.poll().await;
    // Waiting: the counts are the candidate's.
    let view = &cluster.handle.snapshot()[0];
    assert_eq!(
        view.local_slices + view.helpers.iter().map(|h| h.slices).sum::<u32>(),
        view.online_slices
    );

    cluster.poll().await;
    let plan = ready_plan_of(&cluster);
    cluster.handle.report_used(CID);
    // This device grows; the model in use keeps its plan, and the counts
    // shown stay that plan's (never this device's new capacity mixed with
    // the old plan's helper shares).
    cluster.set_local_slices(6);
    cluster.poll().await;
    assert_eq!(ready_plan_of(&cluster).fingerprint(), plan.fingerprint());
    let view = &cluster.handle.snapshot()[0];
    assert_eq!(view.local_slices, plan.plan.local_slices);
    assert_eq!(
        view.local_slices + view.helpers.iter().map(|h| h.slices).sum::<u32>(),
        view.required_slices
    );
    let telemetry = cluster.handle.telemetry(&[]).unwrap();
    assert_eq!(telemetry.local_slices, plan.plan.local_slices);
    assert_eq!(
        telemetry.local_slices
            + telemetry
                .helper_slices
                .iter()
                .map(|(_, slices)| slices)
                .sum::<u32>(),
        telemetry.required
    );
    let total_layers = telemetry.total_layers.expect("total_layers present");
    let local_layers = telemetry.local_layers.expect("local_layers present");
    let helper_layers: u32 = cluster
        .helpers
        .iter()
        .filter_map(|peer| telemetry.layers_for(peer))
        .sum();
    assert_eq!(local_layers + helper_layers, total_layers);
    assert!(cluster
        .helpers
        .iter()
        .all(|peer| telemetry.backend_for(peer).is_some()));
}

#[tokio::test(start_paused = true)]
async fn operator_memory_budget_caps_coordinator_and_spills_slices_to_helpers() {
    // Coordinator has plenty of physical memory (10 slices), helper has 8 slices.
    let cluster = cluster(CID, 10, &[8]);
    cluster.poll().await;
    cluster.poll().await;

    // With no operator cap, the 9-slice fixture model fits 100% locally.
    let uncapped = ready_plan_of(&cluster);
    assert_eq!(uncapped.plan.local_slices, uncapped.plan.required_slices);
    assert!(uncapped.helpers.is_empty());

    // Setting the operator's Memory slider to 3 slices (+ coordinator reserves)
    // caps the coordinator to 3 local slices and automatically spills the
    // remaining slices to Helper 1.
    let three_slices_bytes =
        cluster.layout.coordinator_overhead_bytes + cluster.layout.slice_bytes * 3;
    cluster
        .node_config
        .update(|cfg| {
            cfg.cluster_helper_budget_bytes = Some(three_slices_bytes);
            Ok(())
        })
        .unwrap();
    cluster.poll().await;

    let capped = ready_plan_of(&cluster);
    assert_eq!(capped.plan.local_slices, 3);
    assert_eq!(capped.helpers.len(), 1);
    assert_eq!(
        capped.plan.local_slices
            + capped
                .plan
                .assignments
                .iter()
                .filter(|d| d.peer_id.is_some())
                .map(|d| d.slices)
                .sum::<u32>(),
        capped.plan.required_slices
    );
}

#[tokio::test(start_paused = true)]
async fn live_spread_mode_switch_replans_immediately_without_restart() {
    // Both coordinator and helper can hold the full 9-slice fixture model.
    let cluster = cluster(CID, 10, &[10]);
    cluster.poll().await;
    // After 1st poll: helper is warming, not yet counted in total_pool_bytes.
    let warming = cluster.handle.pool_summary();
    assert_eq!(warming.spread_mode, ClusterSpreadMode::LocalFirst);
    assert_eq!(warming.online_helpers.len(), 1);
    assert_eq!(warming.online_helpers[0].state, PoolHelperState::Warming);
    assert_eq!(warming.total_pool_bytes, warming.local_usable_bytes);

    cluster.poll().await;
    let counted = cluster.handle.pool_summary();
    assert_eq!(counted.online_helpers[0].state, PoolHelperState::Counted);
    assert!(counted.total_pool_bytes > counted.local_usable_bytes);

    // LocalFirst keeps all slices on local.
    let local_plan = ready_plan_of(&cluster);
    assert!(!local_plan.uses_helpers());
    assert_eq!(
        local_plan.plan.local_slices,
        local_plan.plan.required_slices
    );

    // Flipping to Spread live immediately replans across Local + Helper without polling again.
    cluster.handle.set_spread_mode(ClusterSpreadMode::Spread);
    let spread_plan = ready_plan_of(&cluster);
    assert!(spread_plan.uses_helpers());
    assert_eq!(spread_plan.helpers.len(), 1);
    assert!(spread_plan.plan.local_slices >= 1);
    assert!(spread_plan.plan.local_slices < spread_plan.plan.required_slices);
    assert_eq!(
        cluster.handle.pool_summary().spread_mode,
        ClusterSpreadMode::Spread
    );

    // Flipping back to LocalFirst restores local-only immediately.
    cluster
        .handle
        .set_spread_mode(ClusterSpreadMode::LocalFirst);
    let back_local = ready_plan_of(&cluster);
    assert!(!back_local.uses_helpers());
    assert_eq!(
        back_local.plan.local_slices,
        back_local.plan.required_slices
    );
}

#[tokio::test(start_paused = true)]
async fn pause_on_relayed_excludes_relayed_helpers_and_falls_back_cleanly() {
    // Coordinator has 10 slices (fits model locally), helper has 8 slices.
    let cluster = cluster(CID, 10, &[8]);
    let helper = cluster.helpers[0];
    cluster.poll().await;
    cluster.poll().await;

    // Enable Spread mode so the helper is actively participating over "direct".
    cluster.handle.set_spread_mode(ClusterSpreadMode::Spread);
    assert!(ready_plan_of(&cluster).uses_helpers());

    // Roam onto cellular: transport path becomes "relayed".
    cluster.transport.set_path(helper, "relayed");
    cluster.poll().await;
    // Guard is still off (default), so the helper still participates.
    assert!(ready_plan_of(&cluster).uses_helpers());
    assert_eq!(
        cluster.handle.pool_summary().online_helpers[0].state,
        PoolHelperState::Counted
    );

    // Enable pause_on_relayed live: helper is immediately paused_relayed,
    // total_pool_bytes drops to local_usable_bytes, and model falls back to local-only!
    cluster.handle.set_pause_on_relayed(true);
    let summary = cluster.handle.pool_summary();
    assert!(summary.pause_on_relayed);
    assert_eq!(summary.online_helpers[0].path, "relayed");
    assert_eq!(
        summary.online_helpers[0].state,
        PoolHelperState::PausedRelayed
    );
    assert_eq!(summary.total_pool_bytes, summary.local_usable_bytes);
    let fallback = ready_plan_of(&cluster);
    assert!(
        !fallback.uses_helpers(),
        "must fall back to local-only when relayed helper is paused"
    );

    // If local memory is too small to fit the model alone, the model waits
    // rather than using the relayed helper.
    cluster.set_local_slices(3);
    cluster.poll().await;
    assert!(matches!(
        cluster.handle.spawn_plan(CID),
        SpawnPlan::NotReady(_)
    ));

    // Returning to direct Wi-Fi restores the helper immediately on next poll.
    cluster.transport.set_path(helper, "direct");
    cluster.poll().await;
    let restored = cluster.handle.pool_summary();
    assert_eq!(restored.online_helpers[0].path, "direct");
    assert_eq!(restored.online_helpers[0].state, PoolHelperState::Counted);
    assert!(restored.total_pool_bytes > restored.local_usable_bytes);
    assert!(ready_plan_of(&cluster).uses_helpers());
}

#[tokio::test(start_paused = true)]
async fn spread_mode_skips_wan_helpers_when_model_fits_locally_but_uses_them_when_needed() {
    let cluster = cluster(CID, 10, &[8]);
    cluster.poll().await;
    cluster.poll().await;
    cluster.handle.set_spread_mode(ClusterSpreadMode::Spread);

    // On LAN (rtt <= 15ms), Spread uses the helper even though the model fits locally.
    assert!(ready_plan_of(&cluster).uses_helpers());

    // Simulate a coffee-shop WAN link (45ms RTT) on the helper and replan.
    {
        let now = Instant::now();
        let now_ms = cluster.handle.now_ms();
        let mut state = cluster.handle.lock();
        state.helpers[0].rtt_ms = Some(45);
        reevaluate(
            &cluster.handle.shared.settings,
            &mut state,
            now,
            now_ms,
            true,
        );
    }
    assert!(
        !ready_plan_of(&cluster).uses_helpers(),
        "locally-fitting model must stay local instead of spilling across a 45ms WAN link"
    );

    // When local memory is too small to fit the model alone, the WAN helper IS used
    // and `route_quorum` exposes its 45ms RTT so the router can delegate to a home peer.
    cluster.set_local_slices(3);
    {
        let now = Instant::now();
        let now_ms = cluster.handle.now_ms();
        let mut state = cluster.handle.lock();
        state.local = (cluster.engine.local)();
        state.helpers[0].rtt_ms = Some(45);
        reevaluate(
            &cluster.handle.shared.settings,
            &mut state,
            now,
            now_ms,
            true,
        );
    }
    assert!(ready_plan_of(&cluster).uses_helpers());
    assert_eq!(
        cluster.handle.route_quorum(CID),
        RouteQuorum::Ready {
            uses_helpers: true,
            max_helper_rtt_ms: Some(45),
        }
    );

    // Returning home to LAN snaps windowed min-RTT immediately on the very next poll,
    // and a single transient Wi-Fi wake spike (1500ms) does not kick it back to WAN.
    cluster.poll().await;
    assert!(
        cluster.handle.pool_summary().online_helpers[0]
            .rtt_ms
            .is_some_and(|ms| ms <= WAN_RTT_THRESHOLD_MS),
        "returning to home LAN must snap RTT below WAN threshold immediately"
    );
    {
        let mut state = cluster.handle.lock();
        state.helpers[0].record_rtt(1500);
    }
    assert!(
        cluster.handle.pool_summary().online_helpers[0]
            .rtt_ms
            .is_some_and(|ms| ms <= WAN_RTT_THRESHOLD_MS),
        "single transient wake spike must not classify a home LAN helper as WAN"
    );
}

#[tokio::test(start_paused = true)]
async fn spread_mode_repacks_unused_model_immediately_when_lan_helper_warms_up() {
    // Coordinator starts in Spread mode before helper finishes warming up (2 polls).
    let cluster = cluster(CID, 10, &[8]);
    cluster.handle.set_spread_mode(ClusterSpreadMode::Spread);
    cluster.poll().await;
    // After 1st poll: helper is warming (not counted), so model starts Local-only.
    assert!(!ready_plan_of(&cluster).uses_helpers());

    // After 2nd poll: helper becomes counted on LAN. Because the model has not
    // been used yet since boot, Spread repacks onto Local + Helper immediately
    // without waiting 10 minutes for IDLE_REPACK_AFTER.
    cluster.poll().await;
    assert!(
        ready_plan_of(&cluster).uses_helpers(),
        "unused model in Spread mode must repack onto newly-online LAN helper immediately"
    );
}

#[test]
fn launch_split_supports_zero_local_layers_keeping_only_output_head_on_coordinator() {
    for (layers, helper_layers) in [
        (40, vec![20, 10, 10]),
        (40, vec![40]),
        (61, vec![21, 20, 20]),
        (80, vec![30, 25, 25]),
    ] {
        let plan = plan_with(layers, &helper_layers, 0);
        let split: Vec<u32> = plan
            .launch_tensor_split()
            .unwrap()
            .split(',')
            .map(|weight| weight.parse().unwrap())
            .collect();
        let devices = llama_cpp_devices(&split, layers);
        let mut expected = helper_layers.clone();
        expected.push(0);
        assert_eq!(
            layer_counts(&devices, layers, split.len()),
            expected,
            "{layers} layers, helpers-only split {split:?}"
        );
        assert_eq!(
            devices[layers as usize],
            split.len() - 1,
            "the output head stays on the coordinator"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn exclude_local_runs_all_slices_strictly_on_helpers_and_reports_zero_local_pool() {
    let cluster = cluster(CID, 12, &[6, 6]);
    cluster.handle.set_spread_mode(ClusterSpreadMode::Spread);
    cluster.poll().await;
    cluster.poll().await;

    let with_local = ready_plan_of(&cluster);
    assert!(with_local.plan.local_slices > 0);
    assert!(!cluster.handle.pool_summary().local_excluded);
    assert!(cluster.handle.pool_summary().local_usable_bytes > 0);

    // Excluding this coordinator moves 100% of transformer slices onto the two helpers.
    cluster.handle.set_exclude_local(true);
    let helpers_only = ready_plan_of(&cluster);
    assert_eq!(helpers_only.plan.local_slices, 0);
    assert_eq!(helpers_only.helpers.len(), 2);
    assert_eq!(*helpers_only.plan.tensor_split_weights.last().unwrap(), 0);
    let split = helpers_only.launch_tensor_split().unwrap();
    assert!(
        split.ends_with(",1"),
        "coordinator keeps output slot only: {split}"
    );

    let pool = cluster.handle.pool_summary();
    assert!(pool.local_excluded);
    assert_eq!(pool.local_usable_bytes, 0);
    assert_eq!(
        pool.total_pool_bytes,
        pool.online_helpers
            .iter()
            .map(|h| h.usable_bytes)
            .sum::<u64>()
    );
}

#[tokio::test(start_paused = true)]
async fn v2_peer_device_names_and_v1_fallback_work_together_with_local_label_overrides() {
    let cluster = cluster(CID, 4, &[4, 4]);
    let peer_v2 = cluster.helpers[0];
    let peer_v1 = cluster.helpers[1];
    cluster.transport.set(
        peer_v2,
        Behavior::NamedOffer {
            slices: 4,
            device_name: "Michael's iMac",
            hardware_summary: "Apple M1 · 16 GB",
        },
    );
    cluster
        .transport
        .set(peer_v1, Behavior::V1Only { slices: 4 });

    // Poll 1: peer_v2 answers v2 with metadata; peer_v1 refuses v2 and triggers v1 fallback.
    cluster.poll().await;
    // Poll 2: peer_v2 becomes counted; peer_v1 answers v1 (1st ok).
    cluster.poll().await;
    // Poll 3: peer_v1 becomes counted too!
    cluster.poll().await;

    let pool = cluster.handle.pool_summary();
    assert_eq!(pool.online_helpers[0].label, "Michael's iMac");
    assert_eq!(
        pool.online_helpers[0].hardware_summary.as_deref(),
        Some("Apple M1 · 16 GB")
    );
    assert_eq!(pool.online_helpers[0].state, PoolHelperState::Counted);
    assert_eq!(pool.online_helpers[1].label, "Helper 2");
    assert_eq!(pool.online_helpers[1].state, PoolHelperState::Counted);

    let meta = cluster.handle.peer_metadata();
    assert_eq!(
        meta.get(&peer_v2.to_string())
            .and_then(|m| m.device_name.as_deref()),
        Some("Michael's iMac")
    );

    // Local operator override (`peer_labels`) takes precedence over peer-reported name.
    cluster
        .node_config
        .update(|cfg| {
            cfg.peer_labels
                .insert(peer_v2.to_string(), "Studio iMac".to_string());
            Ok(())
        })
        .unwrap();
    cluster.poll().await;
    assert_eq!(
        cluster.handle.pool_summary().online_helpers[0].label,
        "Studio iMac"
    );
}

#[tokio::test(start_paused = true)]
async fn telemetry_prioritizes_active_or_loading_model_over_first_idle_model() {
    let small_cid = "1111111111111111111111111111111111111111111111111111111111111111";
    let large_cid = "2222222222222222222222222222222222222222222222222222222222222222";
    // Local GPU fits the 9-slice small model alone, while a 2x-heavier second
    // model exceeds local capacity and spills onto both helpers.
    let cluster = cluster(small_cid, 10, &[8, 8]);
    let mut large = sliced_model(large_cid, "nemochonk-nano");
    if let Ok(spec) = large.spec.as_mut() {
        spec.model.per_layer_bytes *= 2;
        for w in &mut spec.layer_weight_bytes {
            *w *= 2;
        }
    }
    cluster.models.models.lock().unwrap().push(large);

    cluster.poll().await;
    cluster.poll().await;

    // Without preference or a loading model, telemetry falls back to the first model (small, local-only).
    let default_tel = cluster.handle.telemetry(&[]).expect("default telemetry");
    assert!(default_tel
        .helper_slices
        .iter()
        .all(|(_, slices)| *slices == 0));

    // Passing the active request model name (case-insensitively) selects the sharded model.
    let preferred_tel = cluster
        .handle
        .telemetry(&["NemoChonk-Nano".to_string()])
        .expect("preferred telemetry");
    assert!(preferred_tel.required > default_tel.required);
    assert!(preferred_tel
        .helper_slices
        .iter()
        .any(|(_, slices)| *slices > 0));

    // Even with an empty preferred list, an actively Loading model takes precedence over an idle first model.
    let SpawnPlan::Ready(plan) = cluster.handle.spawn_plan(large_cid) else {
        panic!("expected large model ready plan");
    };
    cluster.handle.report_loading(large_cid, plan.fingerprint());
    let loading_tel = cluster.handle.telemetry(&[]).expect("loading telemetry");
    assert_eq!(loading_tel.state, PublicQuorumState::Loading);
    assert_eq!(loading_tel.required, preferred_tel.required);
    assert!(loading_tel
        .helper_slices
        .iter()
        .any(|(_, slices)| *slices > 0));
}
