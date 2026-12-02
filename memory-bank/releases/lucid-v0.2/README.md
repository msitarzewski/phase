# LUCID v0.2 — Substrate, Reach, Trust, and Scale

**Status:** IMPLEMENTATION ACTIVE — 2026-08-09 checkpoint approved; 2026-08-10 external test topology approved; 2026-08-24 trust/scale sequencing approved; release acceptance incomplete
**Release:** LUCID v0.2
**Tracker role:** This README is the authoritative progress tracker for the build.
**Last tracker update:** 2026-12-01 (`v0.2.0-rc19`, `snow 0.10.3` security clean)

LUCID v0.2 turns the v0.1 demonstration into a real public-network path: a fresh node can discover the network, resolve a human model name to verified content, pull that content, reach a serving peer through hostile NAT, receive tokens while they are generated, and verify the signed result. Trust, sharding, and Apple-native backends build on that vertical slice without obscuring it.

The release extends the workload-neutral Phase substrate. It must not move model-, token-, or Ollama-specific behavior into `phase-*` crates. That boundary is established at `memory-bank/MISSION.md:106-116`, `memory-bank/systemPatterns.md:28-52`, and `memory-bank/decisions.md:854-875`.

---

## Progress Tracker

### Status legend

| Marker | State | Meaning |
|---|---|---|
| ⬜ | Not started | No implementation has been approved or begun |
| 🟦 | In progress | Approved work is active; evidence is linked below |
| 🟨 | Blocked | A named dependency, decision, or environment gate prevents progress |
| 🟪 | Review | Implementation and QA are complete; awaiting human approval |
| ✅ | Complete | Acceptance criteria passed and completion was approved |
| ⏭️ | Deferred | Explicitly removed from this release by an approved decision |

### Build status

| Order | Milestone | Track | Status | Depends on | Completion evidence |
|---:|---|---|---|---|---|
| 1 | [Content Plane](./content-plane.md) | Intended stream | 🟦 In progress | LUCID v0.1.1, Phase artifact server | Content-derived CIDs, signed alias/provider records, resumable blob streams, verified atomic catalog/install paths, and adversarial tests implemented; real multi-GB/two-node acceptance remains. See [checkpoint task](../../tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md). |
| 2 | [Live Relay Plane](./live-relay-plane.md) | Intended stream | 🟦 In progress | Existing batch relay and receipt verification | v2 live substreams, ordered frames, cancellation, shared admission/replay gates, receipt binding, and Linux stream-timing regression coverage implemented; physical two-peer timing/load acceptance remains. See [checkpoint task](../../tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md). |
| 3 | [Reachability Plane](./reachability-plane.md) | Intended stream | 🟦 In progress | Existing bootstrap and `phase-net` swarm | Circuit relay server/client, AutoNAT, rendezvous client/optional-server surfaces, DCUtR integration, path observation, limits, and exact relay-loopback coverage implemented. Public rendezvous stays fail-closed pending hard registration quotas; real consumer-NAT/DCUtR matrix remains. See [checkpoint task](../../tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md). |
| 4 | [Network Operations](./network-operations.md) | Intended stream | 🟦 In progress | Reachability design | Bounded infrastructure roles, service/config surface, validation automation, protected Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) qualification, and the first independent DigitalOcean deployment topology are approved; provisioning, geographic fleet, clean-host operator drill, monitoring, and failure drills remain. See [checkpoint task](../../tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md). |
| 5 | [Intended-Stream Vertical Slice](./intended-stream-vertical-slice.md) | Integration gate | 🟨 Blocked | Content, live relay, reachability, operations | Component and loopback flows pass, but the required physical two-network/NAT run, real model pull/resume, and relay-only remote inference recording have not run. |
| 6 | [Reputation and Redundant Verification](./reputation-and-redundant-verification.md) | Trust | 🟦 In progress | Verified receipts and stable peer identity | Private append-only evidence, validation/compaction, cold-start/decay, operator precedence, truthful taxonomy, bounded deterministic redundancy, and adversarial unit tests implemented. The workload-specific correctness-evidence/independent-validator seam, multi-peer load, and failure-injection acceptance remain. See [checkpoint task](../../tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md). |
| 7 | [ShardWorker](./shardworker.md) | Scale / research-gated | 🟨 Blocked | Reputation, whole-model independent-job baseline, and partial-compute verification decision | `lucidd bench` baseline harness (`crates/lucidd/src/bench.rs`), Tier-1 Trusted-Circle planner + chained stage-receipt verifier (`crates/lucidd/src/shard_plan.rs`, `UntrustedSpotChecked` fail-closed), and draft 7-question ADR ([shardworker-adr.md](./shardworker-adr.md)) exist. Physical whole-model baseline, approved ADR, and live transport/acceptance remain unresolved; no untrusted sharding claim is made. |
| 8 | [MLX Backend](./mlx-backend.md) | Backend / parallel | 🟦 In progress | Content-plane format metadata; Apple Silicon rig | Pinned-bundle subprocess worker, streaming parser, cancellation/invalidation, receipt integration, resource bounds, mutation checks, and non-Apple fail-closed behavior implemented; real Apple Silicon model acceptance remains. See [checkpoint task](../../tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md). |
| 9 | [Core AI Feasibility Gate](./core-ai-feasibility-gate.md) | Backend research / non-blocking | ⬜ Not started | MLX findings; public KV-cache evidence | — |
| 10 | [Release Qualification](./release-qualification.md) | Release gate | 🟦 In progress | All required milestones | macOS ARM64 workspace QA and release bundle pass; native Ubuntu x86_64 release/tests/Clippy and isolated HTTP smoke pass for source `1356ef65…d847`. Linux ARM64, full interoperability/NAT, real MLX, rollback, and clean-host matrices remain. See [checkpoint task](../../tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md). |

**Overall:** 0 of 10 milestones complete; 7 in progress; 2 blocked; 1 not started.
**Intended-stream gate:** 0 of 5 complete; four component milestones are in progress and the physical vertical slice is blocked on real-network execution.
**Trust-and-scale gate:** Reputation is in progress with a correctness-evidence seam still open; ShardWorker is blocked on the whole-model baseline and its verification research/ADR gate.
**Backend gate:** MLX implementation is in progress pending real Apple Silicon acceptance; Core AI remains a non-blocking, not-started research gate.
**Release qualification:** In progress; macOS ARM64 and Linux x86_64 evidence exist, but the complete release matrix is not satisfied.

### Trust and scale sequencing — 2026-08-24

- Signed receipts and replayed commitments establish peer-attributed transcript integrity; they do not by themselves prove correct model execution.
- The next trust upgrade is a versioned, bounded LUCID evidence envelope generated by the serving backend and assessed by an independently selected validator. The evidence binds exact job, model CID, backend/precision, output, software, method, and peer identities; unsupported or probabilistic methods receive explicit trust labels.
- Before cross-peer tensor sharding, LUCID will benchmark multiple heterogeneous peers executing complete exact-CID jobs independently. This reuses the current router, worker, capability, receipt, and content paths while avoiding an unverified intermediate-tensor boundary.
- ShardWorker remains research-blocked unless that control baseline leaves a concrete workload requirement unmet and the partial-compute gate is approved. Open authorization is governed by correctness evidence plus load, amplification, Sybil, abuse, and public-network qualification—not by sharding availability.

### Self-configuring consumer app, security refresh, `lucidd bench`, & Tier-1 `ShardWorker` foundation — 2026-11-25

- Upgraded `libp2p 0.57.1`, `wasmtime 36.0.23`, `hickory 0.26.3`, `url 2.5.9`, and `rustix 1.1.6` (`v0.2.0-rc2`), clearing 17 RustSec advisories (0 vulnerabilities across root and Tauri `Cargo.lock`).
- Shipped self-configuring `lucidd` (`node_config.rs`, SHA-256-pinned `runtime_manager.rs`, CLI subcommands) + sandboxed cross-platform Tauri v2 + Svelte 5 desktop app (`apps/lucid-desktop/`, macOS `.dmg` + Ubuntu x86_64/ARM64 `.deb` on `v0.2.0-rc3`; [261123 task record](../../tasks/2026-11/261123_apple-simple-lucid-desktop.md)) and `scripts/setup-cloud-relay.sh` (unprivileged `lucid` service user).
- Landed `b5bcee9` ([261125 task record](../../tasks/2026-11/261125_shardworker-foundation-and-bench.md)): Ollama blob (`sha256-*`), LM Studio, and multi-folder GGUF hot-import + 1-click P2P pull UI; real-process `/api/lucid/*` boundary tests (`http_api.rs`); fixed intermittent `fake_llama_server` `AddrInUse` teardown flake (5/5 repeats pass); `lucidd bench` whole-model baseline harness; Tier-1 Trusted-Circle `ShardWorker` planner + chained stage-receipt verifier (`shard_plan.rs`, `UntrustedSpotChecked` fail-closed) + draft 7-question ADR ([shardworker-adr.md](./shardworker-adr.md)). All 6 GitHub Actions CI jobs pass (`run 45735251912`).
- Tracker honesty unchanged until physical multi-network, MLX, baseline, and ADR gates pass: **0 complete, 7 in progress, 2 blocked, 1 not started**.

### 81 GB 3-GPU Cross-OS/Cross-Vendor DeepSeek-V4-Flash Sharding, Pool-Aware Desktop, Tor SOCKS5, & `v0.2.0-rc18` — 2026-11-28 → 2026-12-01

- **Native `--tor-socks5` & v3 `.onion` routing (`261130`)**: Landed fail-closed zero-`unsafe` `Socks5TorTransport` (`crates/phase-net/src/discovery/tor_socks5.rs`), Desktop Private Join-Only Tor mode, and `setup-cloud-relay.sh --enable-onion` ([261130 task record](../../tasks/2026-11/261130_tor-socks5-onion-tails.md)).
- **NVIDIA RTX 5060 Ti CUDA 12.8 & 3-GPU Heterogeneous Qualification (`Runs #14–#16`, [fleet-progress-report.md](./fleet-progress-report.md))**:
  - **Run #14A/B**: RTX 5060 Ti 16 GB CUDA 12.8 (`50.9 tok/s` `c=2`, `4/4` remote peer-verified Ed25519 receipts to 2012 Ivy Bridge laptop, `126/126` cumulative remote verified receipts).
  - **Run #15A/B**: First 3-GPU cross-OS/cross-vendor sliced `gemma-4-12B` across Mac M5 Max Metal + Mac M1 Max Metal + Ubuntu Desktop RTX 5060 Ti CUDA (`37.5 tok/s` `c=4`) over zero-SSH auto-managed `/phase/shard-rpc/1.0.0`.
  - **Run #16 (`7b0f59a`, `52ab8a3`, `v0.2.0-rc18`)**: **First live 81 GB `deepseek-v4-flash:0731` chat across 3 heterogeneous GPUs** (Mac M5 Max Metal `34/43L` + Ubuntu Desktop RTX 5060 Ti CUDA `3/43L` + Mac M1 Max Metal `6/43L`, `27/27` slices, `121.5 GiB` pool) — hitting **`94.5 MiB/s`** wired CUDA streaming (`TCP_NODELAY` + `256 KiB` splice buffers), **`2.33 s` warm TTFT / `8.2 tok/s`** decode (`67 tokens` in `10.55 s`), live Open WebUI streaming, two live-verified **`600s` automatic idle unloads**, and live-verified **macOS AC-power sleep protection (`AcSleepGuard`)** ([261201 task record](../../tasks/2026-12/261201_three-gpu-deepseek-pool-sharding-and-hig.md)).
- **Desktop Pool-Aware UX & Apple HIG (`8427628` → `52ab8a3`)**: Live GPU Pool Bar, `Fits in pool` filter, `Local First | Spread Across GPUs`, cellular/relayed helper pause guard, two-tier memory budget ceiling (`Auto` conservative vs explicit up to 75% Metal / 90% CUDA), buffered `256 KiB` GGUF scanner, clear helper/local GPU OOM + load-timeout Chat errors, Light/Dark/System theming, zero emojis, rounded transparent popover, transparent Activity Monitor titlebar, sticky modals + `Esc`, inline Join errors, and flush Chat sheet.
- **Honest open gates before `v0.2.0` final**: Public rendezvous admission quotas, independent correctness-evidence validator seam, Linux ARM64 VM qualification, multi-site relay redundancy, and zero-push helper disk cache pre-seeding via `SignedFragmentManifest`.

### Physical 5-node fleet qualification, WAN MLX, & real sliced 2-Mac inference (`v0.2.0-rc4` → `v0.2.0-rc8+`) — 2026-11-26 → 2026-11-27

- Deployed **`v0.2.0-rc8`** (`3eec1de`, Release Bundles green in `25m56s`) across all 5 physical fleet nodes (**Cloud Relay** `16.0 MiB` RSS unprivileged `User=lucid`, **Ubuntu Desktop**, **Ubuntu Laptop** 2012 Ivy Bridge `0 SIGILL` via baseline `x86-64` build, **Mac M1 Max**, **Mac M5 Max**) + Porkbun DNS TXT (`bootstrap.phasebased.net`).
- Verified **`122/122` (`100%`) remote peer-verified Ed25519 receipts** across **Runs #1–#5B, #7A–#8, #10A–#12D** (plus `6` local commitments in Run #6, `12` coordinator-sharded in Run #13A/B, and `2` chained stage receipts in Run #9's loopback protocol stub; [fleet-progress-report.md](./fleet-progress-report.md)):
  - **10.18 GB P2P pull + interrupt (`172 MiB`) & exact-offset resume** (Ubuntu Desktop → Mac M1 Max) + uninvited DCUtR peer default-deny rejection.
  - **Apple Silicon MLX local + WAN + Cellular/ProtonVPN**: `66.7 tok/s` (`72 ms` TTFT) local, `67.1 tok/s` (`85 ms` TTFT — **123× TTFT speedup** via `model_peers_cache` + `500 ms` catalog bound), **`71.3 tok/s` (`124 ms` TTFT)** from Cellular Hotspot + ProtonVPN Mac M5 Max → Cloud Relay → Ubuntu Desktop, and **`98.0 tok/s` combined** simultaneous 2-Mac burst (`69.2` MLX + `28.8` M1 Max Metal @ `606 ms` TTFT, `26.5×` Run #1).
  - **Tier-1 Trusted-Circle `ShardWorker` (`Run #9` + `Runs #11–#12`)**: cross-machine `/phase/shard-stage/1.0.0` chained Ed25519 receipts via `POST /api/lucid/cluster/execute` (`51.5 ms`, fail-closed Tier-2 `403`, default-deny `cluster_enabled=false`, live zero-restart opt-in), **PLUS first real sliced 2-Mac LLM inference** (`6.98 GB` `gemma-4-12B-it-QAT-Q4_0` sliced across **`135.6 GiB` pooled Metal 4** via strict loopback `--llama-rpc-servers` + `ggml-rpc-server -c`): **`5.7 tok/s` Cellular+VPN → `16.4 tok/s` 10G+VPN → `21.3 tok/s` (`25.0 tok/s` decode, `431 ms` TTFT, `5.4s` warm SSD load) on Direct LAN**.
- Fixed critical WAN production bugs discovered on live hardware: `consumer.rs` `QUERY_DEADLINE` `5s→15s` (fixes NATted/`--outbound-only` enrollment stalling in `pending`), `registry/mod.rs` catalog expiration on `StartProviding` timeout + concurrent `buffered(8)` publisher discovery (`a1849f0`), `SIGTERM`/`SIGINT` graceful child reaping, `mlx-lm 0.32.x` `delta.reasoning`, hardware `ring::digest::SHA256` (`7.8×` faster), and `release.yml` 60m macOS timeout + Tauri rust-cache.
- Created the parallel [multi-agent sprint handoff plan](./multi-agent-sprint-plan.md) for the remaining v0.2 gates: native libp2p `/phase/shard-rpc/1.0.0` tunnel, public rendezvous admission quotas, independent correctness-evidence validator, Desktop Cluster execution UX, RTX 5060 Ti CUDA run (post-reboot), and Linux ARM64 VM qualification.
- Tracker milestones remain **0 complete, 7 in progress, 2 blocked, 1 not started** until remaining acceptance gates close.

### Efficiency, native consumer app, and physical fleet test plan — 2026-11-22

- Workspace, build/CI, and runtime efficiency pass completed on `feat/lucid-consumer-experience` ([task record](../../tasks/2026-11/261122_workspace-and-runtime-efficiency.md)): unified `[workspace.dependencies]` (eliminated duplicate `tower 0.4`, `tower-http 0.5`, and `native-tls`), extracted shared `crates/lucidd/src/backend_io.rs`, added lock-free `DashMap` warm-hit fast path in `LlamaCppWorker::ensure_loaded`, shared `wasmtime::Engine`/module cache + `StoreLimits` in `plasm`, zero-clone `CompiledPolicy` in `PolicyEngine`, async `/api/tags` metadata, concurrent/backoff polling in `apps/lucid-macos`, and decomposed 7 oversized modules into `<mod>/mod.rs` + `<mod>/tests.rs`.
- Fresh macOS ARM64 local QA (Rust 1.100, Swift 6.4.2): **492 Rust tests passed / 0 failed / 2 ignored**, **11 Swift tests passed / 0 failed** (`-warnings-as-errors`), `cargo fmt`, strict `cargo clippy --workspace --all-targets -- -D warnings`, `cargo audit` (0 vulnerabilities, 4 allowed transitive unmaintained warnings), and `cargo deny` (`advisories/bans/licenses/sources ok`) all passed.
- Assigned the physical soup-to-nuts qualification fleet in [intended-stream-vertical-slice.md](./intended-stream-vertical-slice.md#soup-to-nuts-physical-fleet-test-plan--2026-11-22) with automated installable releases (`.github/workflows/release.yml`, `scripts/install-lucid.sh`, `scripts/fleet-install.sh`, gitignored `.phase-fleet.local.env`): **Cloud Relay** (DigitalOcean — sole static public IPv4 infrastructure relay on TCP `4001`), **Ubuntu Desktop (5060ti 16GB, 32GB RAM)** (behind NAT — CUDA Contributor #1 + Content Provider #1), **Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM)** (behind NAT — Linux x86_64 QA + Content Provider #2), **Mac M1 Max (32GB RAM)** (behind NAT — Apple Metal & MLX Contributor #2), and **Mac M5 Max (128GB RAM)** (cellular hotspot daily driver — clean consumer running `LUCID.app` + CLI + macOS QA lead + ARM64 VM host).
- No milestone is promoted until physical multi-network, MLX, and Linux qualification runs produce attributable evidence: **0 complete, 7 in progress, 2 blocked, 1 not started**.

### Competitive and acceptance reassessment — 2026-11-07

- The [primary-source ecosystem review](../../research/2026-06-21-ai-sovereignty-and-local-inference-ecosystem.md#competitive-reassessment--2026-11-07) identifies direct inference-network peers, particularly OpenHydra and KwaaiNet. Phase's intended combination remains a delivery/qualification obligation, not evidence that the category is empty.
- The [trust method comparison](./reputation-and-redundant-verification.md#method-comparison--2026-11-07) defines how to compare TOPLOC, replay audits, log-probability challenges and TEE assumptions. It does not select or implement an independent validator.
- The [physical operator runbook](./intended-stream-vertical-slice.md#operator-runbook--2026-11-07) records fresh Cloud Relay, historical Apple Silicon host, and Ubuntu Desktop (5060ti 16GB, 32GB RAM) preflight, exact actor commands, authorization, pull/stream/cancel checks, topology evidence and cleanup. The former M1 contributor assignment is not assumed available.
- The [whole-model control experiment](./shardworker.md#whole-model-independent-job-baseline) requires observed work distribution, equal-load comparison, latency/throughput/fairness and failure-isolation measurements before tensor work.
- Fresh Rust 1.99 QA exposed test port-allocation and HTTP-error/macro lint compatibility issues. Internal error boxing, generated-code lint annotations and disjoint whole-range test allocation produced a full 460-pass/2-ignore workspace run with formatting/strict Clippy clean (`target/phase-validation/20261107T184728Z-43089/`). A local real llama-server/Gemma smoke passed separately.
- Repeated backend runs still intermittently fail during fixture startup with `Address already in use`: five of six diagnostic repeats passed, one failed. Persistent fixture diagnostics and failed attempts remain in ignored evidence; the retry/time-budget extension is required before continuing investigation or public-host setup. No failure is waived. Neither local smoke nor a single green workspace run satisfies the physical-network, independent-validator or release gates.
- No milestone is promoted: **0 complete, 7 in progress, 2 blocked, 1 not started**. Public authorization, public rendezvous, ShardWorker and LUMEN scope are unchanged.

### Approved implementation checkpoint — 2026-08-09

- Approved source fingerprint: `1356ef6520ce7ad7dab6369ed40e50cd7507bfff570df87f1881db41fbb7d847`.
- Local macOS ARM64: 460 tests passed, 2 hardware-only tests ignored; strict Clippy, formatting, and diff checks passed.
- Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) native Ubuntu x86_64: optimized all-target build passed; 450 tests passed, 2 hardware-only tests ignored; strict Clippy passed.
- Isolated Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) HTTP smoke on `127.0.0.1:11435`: version, tags, non-stream generation, token streaming, embeddings, truthful routing/receipt headers, teardown, and production-relay isolation passed.
- Security: zero known vulnerabilities; four allowed unmaintained transitive warnings; `cargo deny` bans/licenses/sources passed; no high/critical review finding; secret and incomplete-marker scans passed.
- Evidence is stored under `target/phase-validation/linux-x86_64-ubuntu/1356ef6520ce7ad7dab6369ed40e50cd7507bfff570df87f1881db41fbb7d847/20260809T183940Z-634076/` and summarized in the approved [task record](../../tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md).
- This checkpoint approves the implementation and documentation update. It is not a release approval and does not waive unchecked milestone acceptance criteria.

### Approved physical test topology — 2026-08-10

```text
External-network requester
        │ Phase/libp2p TCP 4001
        ▼
DigitalOcean foundation relay/bootstrap
        │ circuit relay; DCUtR where possible
        ▼
Mac M1 Max (32GB RAM) M1/16-GB Apple Silicon contributor behind consumer NAT
```

- The DigitalOcean node runs the bounded infrastructure `lucidd` locally behind a Reserved IPv4. The recommended starting envelope is 1 vCPU, 2 GB RAM, and 50 GB disk; it is a transport node, not an inference host.
- Native Phase traffic terminates on public TCP `4001`. TCP `80/443` terminates in Caddy and may reverse-proxy existing web origins to Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) over Tailscale; it does not forward the Phase relay to the Sonic DHCP address.
- Tailscale remains the administrative/recovery plane. The acceptance data path must use Phase discovery/relay so Tailscale cannot accidentally satisfy the reachability criterion.
- Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) is being snapshotted before an Ubuntu 26.04 LTS upgrade and must pass a post-upgrade service/network audit before reuse.
- This topology removes the missing-public-actor blocker once provisioned. The vertical slice remains blocked until real pull/resume, relay-only inference, first-token timing, cancellation, receipts, DCUtR/fallback, and resource evidence pass.
- Public rendezvous is not part of the first deployment: `lucidd` deliberately configures `rendezvous_server: None` pending hard global/per-peer/per-namespace quotas (`crates/lucidd/src/main.rs:756-765`). Configured relay/bootstrap and DHT paths remain testable.

### What can be worked in parallel

- Content Plane and Live Relay Plane may proceed in parallel after their wire-format decisions are recorded.
- Reachability Plane can proceed in parallel with both, because it extends `phase-net` behavior rather than the LUCID content schema.
- Network Operations starts once relay policy and advertised-address behavior are stable enough to deploy safely.
- MLX may proceed in parallel, but it must consume the Content Plane’s chosen model-format metadata instead of inventing a second registry.
- Reputation begins with evidence collection and storage design, but enforcement waits for stable live-relay receipt outcomes.
- Whole-model independent-job scheduling and correctness-evidence validation may be researched through existing LUCID extension points; ShardWorker cannot cross its design gate until that control baseline is measured and partial-compute verification has an approved ADR.
- Core AI is research-only until its feasibility gate is passed; it cannot delay the intended stream.

---

## The Intended Stream

The earliest integrated checkpoint is deliberately user-visible:

```text
Fresh node
  → discovers foundation bootstrap records
  → reaches the Phase network from behind NAT
  → resolves "model-name" to a signed, verified content CID
  → pulls/resumes the exact model artifact
  → verifies bytes before registration or execution
  → routes an Ollama-compatible request to a capable peer
  → receives the first remote token before generation completes
  → verifies sequence, commitment, signed receipt, manifest, and serving PeerId
  → reports an attributable success or an actionable failure
```

This path is the release’s center of gravity. A collection of individually completed components does not count if this flow is not demonstrated across real machines and a real NAT boundary.

### Non-negotiable observable outcomes

1. `/api/pull` downloads bytes rather than registering a file that was already present.
2. A CID identifies content, not a human model alias.
3. A node that has never loaded a model can resolve its name through the network.
4. A model whose bytes do not match its advertised CID is rejected before use.
5. Peer-routed output reaches the client incrementally; it is not buffered until completion.
6. Client cancellation propagates to the serving worker and frees resources.
7. A NATed node can be reached through circuit relay and can upgrade to a direct path when DCUtR succeeds.
8. Every accepted remote result remains bound to the dispatched manifest and serving PeerId.
9. A fresh install has a documented, tested bootstrap path that does not require copying a peer multiaddr by hand.
10. Failures distinguish discovery, transfer, verification, policy, capacity, execution, and receipt-validation errors.

---

## Release Boundaries

### Required for the LUCID v0.2 release gate

- Content Plane
- Live Relay Plane
- Reachability Plane
- Network Operations
- Intended-Stream Vertical Slice
- Reputation and Redundant Verification
- ShardWorker’s approved v0.2 outcome as defined in its milestone: verified experimental implementation, or explicit approved deferral if the research gate cannot be satisfied without false trust claims
- MLX Backend
- Release Qualification

### Non-blocking research gate

- Core AI Feasibility Gate. Passing it authorizes a later implementation plan; it does not silently add `CoreAIWorker` to this release.

### Explicitly outside this release

- Cryptographic prompt privacy, still targeted separately from the v0.2 substrate work (`README.md:48-49`).
- A payment rail, marketplace, token, or KYC system (`memory-bank/MISSION.md:43-50`).
- Foundation Models as an Apple backend (`memory-bank/decisions.md:938-950`).
- LUMEN or diffusion functionality inside `lucidd`; LUMEN has its own release package at `../lumen/`.
- TEE- or ZK-dependent trust claims without a separately approved decision and measured implementation.

---

## Architecture and Reuse Contract

| Concern | Existing extension point | v0.2 rule |
|---|---|---|
| Content storage and range serving | `crates/phase-artifact-server/src/artifacts.rs:97-109`, `crates/phase-artifact-server/src/server.rs:188-220`, `crates/phase-artifact-server/src/server.rs:356-477` | Extend the generic blob store and range-serving path; do not create a LUCID-only file server |
| Blob discovery | `crates/phase-artifact-server/src/dht.rs:93-101` and `crates/phase-net/src/discovery/mod.rs` | Reuse generic DHT transport; keep model alias semantics in LUCID |
| Model registry | `crates/lucidd/src/registry/mod.rs` | Replace the name-derived placeholder with content-derived identifiers and signed alias records |
| Pull API | `crates/lucidd/src/ollama/mod.rs` | Refactor the stub handler into the real pull coordinator; preserve Ollama-compatible progress behavior |
| Worker stream | `crates/phase-protocol/src/worker.rs:315-378` | Carry existing `JobEvent` frames over the network; do not invent a token-only substrate protocol |
| Stream commitment | `crates/phase-protocol/src/commitment.rs:29-86` | Replay exactly the output chunks delivered to the client |
| Correctness evidence | `crates/phase-protocol/src/worker.rs:315-378`, `crates/lucidd/src/router/mod.rs` | Transport only bounded opaque evidence in Phase; generate, validate, and label inference-specific evidence in LUCID with an independent validator |
| Whole-model scheduling | `crates/lucidd/src/router/mod.rs`, `crates/lucidd/src/registry/mod.rs` | Schedule independent complete jobs through existing eligibility/capability paths before introducing cross-peer tensor plans |
| Current batch relay | `crates/phase-net/src/protocol.rs:16-67`, `crates/phase-net/src/discovery/mod.rs` | Introduce a versioned streaming path; retain an explicit compatibility policy for v0.1 peers |
| NAT and discovery | `crates/phase-net/src/discovery/mod.rs` | Extend `CombinedBehaviour` and the existing driver command/event loop |
| Policy | `crates/lucidd/src/policy.rs` and `crates/lucidd/src/router/mod.rs` | Attribute remote work, cap resources, and remain default-deny until the recorded trigger is satisfied |
| Apple backend | `crates/lucidd/src/worker_llama/mod.rs`, `crates/lucidd/src/worker_mlx/mod.rs`, `crates/lucidd/src/backend_io.rs` | Mirror the existing `Worker` lifecycle and receipt semantics; backend differences stay inside LUCID |

No milestone may create a duplicate identity store, DHT client, artifact server, commitment mechanism, receipt type, or policy engine.

---

## Decision Gates

The following decisions must be written to `memory-bank/decisions.md` and approved before their corresponding code is considered stable:

- Content CID shape: whole-file hash versus chunk/Merkle root, including canonical encoding and algorithm agility.
- Signed name→CID record schema, normalization, conflict handling, TTL, and rollback behavior.
- Model bundle/format representation for GGUF, MLX, and future Apple-native formats.
- Streaming relay protocol identifier, framing, terminal receipt delivery, cancellation, and v0.1 compatibility.
- Foundation relay service policy: resource caps, reservation policy, abuse response, retention, and operator disclosure.
- Reputation evidence model, storage scope, decay, Sybil assumptions, and routing influence.
- Correctness-evidence envelope, method negotiation, exact bindings, independent-validator selection, compute/privacy limits, verdict taxonomy, and client-visible trust labels.
- Whole-model independent-job control baseline and the exact unmet workload requirement required to justify tensor sharding.
- Partial-compute verification strategy and tolerance model before untrusted sharding.
- MLX process boundary and supported deployment contract.
- Core AI go/no-go evidence on public stateful decode/KV-cache support.

---

## Definition of Done

The release is complete only when all of the following are true:

- Every required milestone is ✅ and links reproducible evidence.
- The intended stream succeeds on at least two physical nodes on different networks, including one node behind consumer NAT.
- The same scenario succeeds through a relay-only path; a separate run demonstrates DCUtR direct-path upgrade where the environment supports it.
- Pull interruption and resumption are tested on a multi-gigabyte model without corrupting the final store.
- Tampered chunks, wrong manifests, alias substitution, replayed/expired advertisements, out-of-order stream frames, missing receipts, and wrong-peer receipts are rejected.
- Cancellation, slow-client backpressure, serving-peer loss, relay loss, and local capacity exhaustion have deterministic outcomes and no leaked worker process or reservation.
- Reputation affects routing only through the approved policy, and its raw evidence remains inspectable.
- Receipt integrity and computation-correctness evidence are separately labeled; any correctness claim is bound, independently validated, bounded, and no stronger than its approved method.
- The whole-model independent-job baseline is reproducible before any ShardWorker go decision.
- ShardWorker makes no claim stronger than the accepted partial-verification design permits.
- MLX passes real Apple Silicon inference and the same commitment/receipt checks as llama.cpp.
- `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, format checks, dependency audit, and release builds pass.
- Operator and consumer runbooks are executable from a clean machine.
- Public README claims match the demonstrated behavior exactly.

---

## Tracker Update Protocol

This file is updated during the build, not reconstructed afterward.

When a milestone begins:

1. Change its marker to 🟦.
2. Add the approved branch/PR and task record under Completion evidence.
3. Record any decision gate still open in the milestone file.

When blocked:

1. Change its marker to 🟨.
2. Name the exact blocker and owner in the milestone file.
3. Do not substitute a weaker implementation and call it complete.

When ready for review:

1. Change its marker to 🟪.
2. Link test output, demo evidence, security review, and the proposed diff.
3. Wait for explicit approval before marking complete.

When approved:

1. Change its marker to ✅.
2. Add the merge commit/tag, task documentation, test totals, and artifact locations.
3. Recalculate the progress totals above.

The tracker must never mark a milestone complete based only on code existence.

---

## Files

- [index.yaml](./index.yaml) — machine-readable release scope, sequencing, and gates
- [content-plane.md](./content-plane.md)
- [live-relay-plane.md](./live-relay-plane.md)
- [reachability-plane.md](./reachability-plane.md)
- [network-operations.md](./network-operations.md)
- [intended-stream-vertical-slice.md](./intended-stream-vertical-slice.md)
- [reputation-and-redundant-verification.md](./reputation-and-redundant-verification.md)
- [shardworker.md](./shardworker.md)
- [shardworker-adr.md](./shardworker-adr.md)
- [layer-fragment-sharding-rfc.md](./layer-fragment-sharding-rfc.md) — draft RFC: content-addressed GGUF layer fragments for WAN slice quorums (F1 manifest planner prototype)
- [mlx-backend.md](./mlx-backend.md)
- [core-ai-feasibility-gate.md](./core-ai-feasibility-gate.md)
- [release-qualification.md](./release-qualification.md)
- [fleet-progress-report.md](./fleet-progress-report.md) — standardized physical fleet qualification & `lucidd bench` trend log
- [LUMEN release tracker](../lumen/README.md) — separate diffusion flagship; not part of LUCID
