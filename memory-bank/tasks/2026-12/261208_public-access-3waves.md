# 261208_public-access-3waves

## Objective

Implement, cross-model audit, harden, and locally verify all three waves of the [LUCID Public Access & Open Compute Network Plan](../../plans/public-access-and-open-network-plan.md), plus live RTT/speed peer elevation and PII-free pooled GPU capacity telemetry:
1. **Wave 1:** Curated one-click SHA-256-verified Starter Text & Vision GGUF downloads and Day-0 welcome/onboarding polish.
2. **Wave 2 (B1–B3):** Independent default-OFF Public Pool consumption & donation tiers, strict `Local > TrustedCircle > PublicPool` preemption, text-only isolation, namespace-isolated rendezvous quotas, persisted `Quarantined` reputation, CID-keyed canary qualification, Desktop `X-Lucid-No-Public-Fallback` isolation, and honest Route/Verification provenance badges.
3. **Wave 3:** Stateless zero-login Public Web Chat Gateway (`--web-gateway-listen`) with strict hash-locked CSP and DoS bounds.
4. **Speed/Ping Elevation & Pooled GPU Leader Graphic:** Passive `libp2p::ping` RTT + path + client-observed throughput elevation within healthy reputation score bands, and a live LimeWire-style `#pool-pulse` pooled GPU capacity banner.

## Outcome

- **Merged to `main`:** Fast-forward merge `f5dff61..fd34cd1` (31 files changed, `+14,781 / -528`), temporary wave worktrees and feature branches removed cleanly.
- **Automated QA (962 tests passing, 0 failures):**
  - `phase-net`: **72 / 72**
  - `lucidd --lib`: **699 / 699** (4 ignored)
  - `lucidd --bin lucidd`: **29 / 29**
  - `lucidd --test web_gateway`: **17 / 17**
  - `lucid-desktop` (`src-tauri`): **94 / 94**
  - Desktop Frontend: `svelte-check` **0 errors / 0 warnings**, `npm test` **51 / 51**, `vite build` **OK**
- **Cross-Model Security Audits:** Two adversarial review passes by Codex (GPT-6.2-Sol) and Claude Code (Opus 5.5) coordinated via Glass tabs and Agent Room (`wave_id: public-access-3wave-2026-12-08`, gate `46cb5e4a`), resulting in hardening commits `ae74fd1` and `fd34cd1`.
- **Local Deploy & Live Smoke Verification:**
  - `LUCID.app` signed with Developer ID (`--options runtime --timestamp`), verified via `codesign --verify --deep --strict`, deployed to `~/Applications/LUCID.app`, and launched.
  - Stateless web gateway verified live (`GET /` 200 with strict SHA-256 CSP + `#pool-pulse`, `GET /api/gateway/health`, `GET /api/gateway/models`, and fail-closed CLI refusal when `--ephemeral-identity` is omitted).
  - Public site (`https://phasebased.net/`) refreshed and deployed at `1ad5ddd`.
  - Multi-region **Relay B** (`phase-relay-fra1`, Frankfurt EU, `s-1vcpu-1gb`, `User=lucid`, `ufw` locked to `22/tcp` + `4001/tcp+udp`, `24.9 MiB` RAM) provisioned, added to `bootstrap.phasebased.net` (`2` `TXT` records verified across Porkbun NS, `1.1.1.1`, `8.8.8.8`), and verified live for direct reservation (**260 ms**) and dead-primary → Frankfurt automatic failover (**253 ms**).
- **Review:** Explicitly approved by user before merge and memory bank updates.

## Files Modified / Created

- **Wave 1 (Starter Models & Day-0 UX):**
  - `crates/lucidd/src/starter_models.rs` (new) — curated starter catalog, SHA-256 + GGUF verification, advisory `.tmp` locks held through rename, `verify_only` setup, `curated_model_size_bytes_by_cid`.
  - `crates/lucidd/src/main.rs` — serialized startup starter hydration with post-import pinned CID verification; Tor & ephemeral identity sidecar isolation.
  - `apps/lucid-desktop/src/App.svelte`, `apps/lucid-desktop/src/lib/OnboardingSheet.svelte`, `apps/lucid-desktop/src/lib/api.ts`, `apps/lucid-desktop/src-tauri/src/lib.rs` — recommended starter downloads, Public Community Pool settings toggles, live pooled GPU telemetry readout.
- **Wave 2 (Public Pool Tiers, Quarantine, Canary, Provenance & Speed Elevation):**
  - `crates/phase-net/src/discovery/mod.rs`, `crates/phase-net/src/lib.rs` — IPv6 `/64` + per-namespace rendezvous admission quotas (`phase-lucid-public-v1`), passive `PeerTransportMetrics` (`path`, EWMA `rtt_ms`).
  - `crates/lucidd/src/node_config.rs` — independent default-OFF `public_consume_enabled` & `public_donate_enabled`.
  - `crates/lucidd/src/router/queue.rs`, `crates/lucidd/src/image_engine.rs`, `crates/lucidd/src/image_engine/cluster.rs`, `crates/lucidd/src/worker_llama/mod.rs`, `crates/lucidd/src/shard_worker.rs` — 3-tier priority & `acquire_preempting_public` preemption guard.
  - `crates/lucidd/src/reputation.rs`, `crates/lucidd/src/public_guard.rs` (new) — persisted `Quarantined` state, probation/backoff, CID-keyed `CanaryQualifier`, fail-closed `RouteClass`/`VerificationState`.
  - `crates/lucidd/src/registry/mod.rs` — isolated public catalog discovery, per-publisher byte budgets, Sybil-capped `PublicPoolCatalogStats` (`estimate_public_model_gpu_bytes`).
  - `crates/lucidd/src/router/mod.rs`, `crates/lucidd/src/router/tests.rs` — `RouteVia::PublicPool`, live-stream canary revocation, post-canary reputation re-check, `public_replay_cache`, batch & live public pause/donation stop checks, pure total-order `CandidateRankKey`, client-observed `token_chunks` EWMA, `public_pool_network_stats`, spot-check permit drop race fix.
  - `crates/lucidd/src/ollama/mod.rs`, `crates/lucidd/src/ollama/openai.rs`, `crates/lucidd/src/ollama/tests.rs` — `X-Lucid-Public-Only`, `X-Lucid-No-Public-Fallback`, `/api/lucid/public-pool-stats`, public-only `/v1/models`.
  - `apps/lucid-desktop/src-tauri/src/chat.rs`, `apps/lucid-desktop/src/lib/ChatPanel.svelte`, `apps/lucid-desktop/src/lib/chatClient.ts`, `apps/lucid-desktop/tests/chatProvenance.test.ts` (new) — private-chat `X-Lucid-No-Public-Fallback` guard, minimal public-safe system prompt, tool lockdown, compaction evidence preservation, Route/Verification badges.
- **Wave 3 (Stateless Web Chat Gateway):**
  - `crates/lucidd/src/web_gateway.rs` (new), `crates/lucidd/assets/web_gateway.html` (new), `crates/lucidd/tests/web_gateway.rs` (new), `crates/lucidd/Cargo.toml` — stateless web chat gateway, `serve_web_gateway` with global (256) & per-IP (8) connection caps, 10s header/body timeouts, idle LRU rate-limit eviction, 5s `/health` + `/models` cache, 3-provider speed privacy floor, persistent `#pool-pulse` banner.

## Patterns & Rules Added

- Added [Cross-Model Audit & Hardening Protocol](../../projectRules.md#cross-model-audit--hardening-protocol) to `memory-bank/projectRules.md` (3-way sharded Codex / Claude Code / Gemini 4 Neon audit slices + mandatory Red-to-Green regression test in every hardening commit + Agent Room Gate mapping).
- Recorded ADR [2026-12-08: Three-Tier Public Pool Isolation, Total-Order Speed Elevation, Pooled GPU Telemetry & Stateless Web Gateway](../../decisions.md#2026-12-08-three-tier-public-pool-isolation-total-order-speed-elevation-pooled-gpu-telemetry--stateless-web-gateway) in `memory-bank/decisions.md`.

## Explicit Scope Boundary (Phase B4)

- Stateless web gateways enforce fresh in-memory `--ephemeral-identity` with private `0700` temp sidecars today.
- Giving Desktop nodes that simultaneously maintain a persistent Trusted Circle identity a second, per-session ephemeral libp2p transport swarm remains scoped to **Phase B4** before promoting Public Pool on by default (both toggles stay OFF by default in `v0.2.0`).
