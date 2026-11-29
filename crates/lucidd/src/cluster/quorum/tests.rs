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
    assert_eq!(
        cluster.handle.route_quorum(CID),
        RouteQuorum::Ready { uses_helpers: true }
    );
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
            uses_helpers: false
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
        .report_load_failed(CID, second.fingerprint(), &[failed]);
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
    cluster.engine.poll_once(true, true).await;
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
