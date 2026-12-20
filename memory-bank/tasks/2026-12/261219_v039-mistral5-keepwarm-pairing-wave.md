# 261219_v039-mistral5-keepwarm-pairing-wave

## Objective

Ship the three-lane **`wave-v039-mistral5-keepwarm-pairing`** wave (`ae9d472` on `main`, built in parallel across **Codex**, **Claude**, and **AGY** via Glass tabs + Agent Room, cross-model adversarially audited across all three models, **0 new crates / 0-byte `Cargo.lock` diff**):

1. **Lane 1 (Codex) — Non-Breaking `llama.cpp` `b13526` Upgrade for Mistral 5 Nano (`nemochonk`) & Desktop Runtime Update UI**
2. **Lane 2 (Claude) — Pinned Keep-Warm (`pinned_cluster_models`) for Sharded Trusted Circle & Always-Warm Public Pool Serving**
3. **Lane 3 (AGY) — Pairing Clock-Skew Tolerance, Nearby Self-Label, `plasmd serve --no-mdns` Libp2p Gate, & Phase Boot Portable TUI Polish**

## Outcome

- ✅ **Integrated commit:** `ae9d472` (fast-forwarded to `main` from `9815cd7`)
- ✅ **0 new crates:** `Cargo.lock` and `apps/lucid-desktop/src-tauri/Cargo.lock` 0-byte diff
- ✅ **Formatting & Lints:** `cargo fmt --check` (both manifests), `cargo clippy --locked --all-targets -- -D warnings` (`lucidd`, `phase-net`, `plasm`, `phase-artifact-server`, Desktop `src-tauri`) clean
- ✅ **Tests:** `lucidd --lib` **830/830** (5 ignored), `lucidd --test web_gateway` **43/43**, `phase-net --lib` **86/86**, `plasm --test discover_dht_loopback` **11/11**, Desktop Tauri **221/221**, Desktop frontend `npm test` **259/259**, `svelte-check` **0 errors / 0 warnings**, Boot `tui-smoke.sh` **10/10**, Boot `smoke-verify.sh` **22/22**, `web_gateway.html` `parseModelInfo` Mistral 5 Nano **4/4** (`0 innerHTML`)
- ✅ **Review:** Tri-model adversarial audit (Codex ↔ Claude ↔ AGY); all CRITICAL/HIGH/MEDIUM findings remediated before merge and approved by user

## Key Changes

### Lane 1 — Non-Breaking `llama.cpp` `b13526` Upgrade & Mistral 5 Nano (`8d2ff1c` + `ae9d472`)
- `crates/lucidd/src/runtime_manager.rs`, `crates/lucidd/src/shard_worker.rs`, `crates/lucidd/src/main.rs`, `crates/lucidd/src/ollama/mod.rs`:
  - Independently downloaded and verified all 6 upstream `ggml-org/llama.cpp` `b13526` release archives (byte sizes + SHA-256) and extracted all 6 real `ggml-rpc-server` / `ggml-rpc-server.exe` SHA-256 digests (independently re-verified by Claude against upstream archives and `ggml-rpc.cpp` v11→v12 wire diff).
  - Kept `b12977` as `LEGACY_PINNED_LLAMA_CPP_TAG` so existing installs stay `status: "ready"` and existing `b12977` sharded clusters never break; scoped RPC offers by `(tag, sha)` (`rpc_runtime_tag_digest_for_tag`) so `b12977` and `b13526` clusters never mix across RPC v11/v12; added Linux CUDA `libggml-rpc.so` SHA-256 verification because the thin CUDA `ggml-rpc-server` wrapper binary is byte-identical across both tags.
  - Added `installed_tag`, `latest_tag`, and `update_available` to `RuntimeBinaryStatus`.
- `crates/lucidd/src/web_gateway.rs`, `crates/lucidd/assets/web_gateway.html`, `crates/lucidd/tests/web_gateway.rs`:
  - Added `"nemochonk"` to `AUTO_STRONG_FAMILIES`, grouped under `Mistral`, and formatted `NemoChonk-Nano-95B-A7B-Preview` cleanly as `"Mistral 5 Nano Preview"` (preventing duplicate `"Nano"`, zero `innerHTML`).
- `apps/lucid-desktop/src/App.svelte`, `apps/lucid-desktop/src/lib/api.ts`, `apps/lucid-desktop/tests/runtimeUpdate.test.ts`:
  - Added one-click `"Update Runtime (b12977 → b13526)"` banner in Models + details panel, disabled under Tor mode (`--tor-socks5`), with helper-cluster compatibility guidance.

### Lane 2 — Pinned Keep-Warm (`pinned_cluster_models`) (`9082e3e` + `ae9d472`)
- `crates/lucidd/src/node_config.rs`: Added `#[serde(default)] pub pinned_cluster_models: Vec<String>` (cap 8, trimmed, case-insensitive/`:latest`-normalized dedup), `is_cluster_model_pinned`, `cluster_keep_warm_active`, `is_model_approved_for_keep_warm`, `unpin_cluster_model_equivalents`, and `NodeConfigStore::subscribe_changes()`.
- `crates/lucidd/src/worker_llama/keep_warm.rs`, `crates/lucidd/src/worker_llama/mod.rs`, `crates/lucidd/src/router/queue.rs`, `crates/lucidd/src/registry/mod.rs`, `crates/lucidd/src/main.rs`:
  - Preserved warm-only admission as the unchanged safe default for unpinned sharded models; exempted pinned models from `idle_unload_timeout` and implicit switch unloads while `providing_enabled && cluster_enabled` (and model is approved for providing, never under Tor).
  - Added single-flight `watch_pinned_cluster_models` reconciler with exponential backoff (`15s → 30s → 60s → 300s`), crash-loop backoff retention (`KEEP_WARM_STABLE_WINDOW = 60s`), atomic non-preempting `SlotQueue::try_acquire_background_idle` yielding immediately to foreground Local/Circle demand, `load_gate`-revalidated non-displacement (`activate_model_keep_warm`), per-load cancellation watch, and immediate Public Pool catalog republish on warm.
- `crates/lucidd/src/ollama/mod.rs`, `crates/lucidd/src/ollama/tests.rs`, `apps/lucid-desktop/src-tauri/src/lib.rs`, `apps/lucid-desktop/src/App.svelte`, `apps/lucid-desktop/src/lib/api.ts`, `apps/lucid-desktop/tests/keepWarm.test.ts`:
  - Added loopback-authenticated `POST /api/lucid/cluster/pin` (serialized under `lock_mutations()`, Tor-locked for new pins while allowing unpinning, equivalent alias↔CID unpinning, and auto-unpin on Stop Providing), `pinned_cluster_models` in `/api/lucid/status`, `pinned` in `/api/lucid/models`, Tauri `set_cluster_model_pin`, and Desktop **Keep Warm** switch + `Pinned` badge.

### Lane 3 — Pairing Clock-Skew Fix, Nearby Self-Label, `plasmd --no-mdns`, & Boot TUI Polish (`d7d6b1d` + `ae9d472`)
- `crates/lucidd/src/consumer.rs`: Added `PAIR_GRANT_CLOCK_SKEW_SECS = 300` consistently across `validate_pair_grant`, `validate_descriptor`, `validate_reciprocal`, and `validate_ledger` (`grants` and `received`), keeping `expires_at <= now` fail-closed.
- `crates/lucidd/src/pairing.rs`, `apps/lucid-desktop/src/lib/api.ts`, `apps/lucid-desktop/src/App.svelte`: Added `local_label` (`LUCID · XXXX-XXXX`) to `NearbyPeers` and displayed `"This device: <local_label>"` in Desktop Join/Share Nearby modals and Boot TUI Nearby screen; cleared stale `nearby` state on modal close.
- `crates/phase-net/src/discovery/mod.rs`, `crates/phase-net/src/discovery/tests.rs`, `crates/plasm/src/main.rs`, `crates/plasm/tests/discover_dht_loopback.rs`: Added `ReachabilityConfig.mdns_enabled` (default `true`, always disabled under Tor/`outbound_only`) and wired `plasmd serve --no-mdns` to suppress libp2p mDNS so boot providers never masquerade as Nearby LUCID devices.
- `boot/rootfs/usr/lib/phase/phase-console-tui.sh`, `boot/tests/tui-smoke.sh`: Added explicit `[1] Full Circle (Spoken codes + Nearby)` vs `[2] LAN-focused (Nearby only)` consent choice on `phase.mode=local` boots (with input drain and strict explicit keypress, keeping `phase.mode=private` fail-closed even under duplicate kernel args), displayed `This device: <local_label>`, and brightened the dim header subtitle (`$C_WHITE`).

## Cross-Model Adversarial Review Findings Remediated (`ae9d472`)
- **Codex (on Lanes 2 & 3):** Replaced non-atomic queue check with `SlotQueue::try_acquire_background_idle` + foreground yield cancellation; enforced per-model provide approval + auto-unpin on Stop Providing; revalidated non-displacement under `load_gate`; retained crash-loop backoff for 60s; capped resolved keep-warm CIDs at 8; hardened Boot TUI local-mode consent (drained stray input, no blank-key opt-in, `connected_dropin_text local` defaults to `lan`, duplicate `phase.mode=private` fail-closed, real multi-line `$C_WHITE` header check in `tui-smoke.sh`).
- **Claude (on Lanes 1 & 3):** Caught `ollama::tests::pairing_http_shapes_and_discoverability_round_trip` key-count assertion for `local_label`; caught `"Mistral 5 Nano Nano Preview"` duplicate token; caught `validate_ledger` (`ledger.grants`) and invite-link `validate_descriptor`/`validate_reciprocal` clock-skew symmetry; added `PINNED_GGML_RPC_SERVER_SHA256S`/`LEGACY_GGML_RPC_SERVER_SHA256S` coverage assertions.
- **AGY (on Lanes 1 & 2):** Caught alias↔CID unpinning mismatch in `handle_control_cluster_pin`; tightened `locate_rpc_server_beside` CUDA `pinned`-set check; surfaced the Runtime Update banner directly in Desktop Text Models.
