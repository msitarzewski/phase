# LUCID Public Access & Open Compute Network Plan (3-Wave Roadmap)

**Created:** 2026-12-08
**Baseline:** `main` at `8748f16` (post-`v0.2.0-rc46` hardening, dual-validated by Codex GPT-6.2-Astra & Claude Opus 5.5)
**Product Vision:** *"A data center of one. Get LUCID."* — Download the app (or open the website), click through a brief onboarding with safe private defaults, and immediately start chatting (locally, with your own Trusted Circle devices, or via the opt-in open community pool) while contributing idle GPU capacity if you can.
**Governing ADRs:** [decisions.md](../decisions.md#2026-12-06-multi-workload-engine-integration-opt-in-provision-and-staged-public-distribution), [antigravity-synthesis.md](../releases/lucid-v0.2/reviews/privacy-inference-rfc/antigravity-synthesis.md)

---

## Current Reality Snapshot (2026-12-08, `8748f16`)

### Completed in Phase A (`c998833`, `8757081`, `1c817ca`, `8748f16`)
- **Client-frozen `v0.2.0` gates landed & dual-validated (`PASS`):**
  - Stable-only release lookup (`/releases/latest`) + hyphenated prerelease rejection in CLI updater (`crates/lucidd/src/updater.rs`), Desktop updater (`apps/lucid-desktop/src-tauri/src/lib.rs`), and `scripts/install-lucid.sh`.
  - macOS Team ID (`7JQGQ7CRH8`) pinned with strict leading `=identifier ...` `codesign -R` verification + Mach-O host verification + pre-canonicalize sidecar symlink rejection.
  - Opt-in rendezvous self-registration (default off), fail-closed unknown route labels (`ChatPanel.svelte` + `chat.rs`), live `bootstrap.phasebased.net` DNS TXT refresh + `node.toml` `bootstrap_peers` fallback.
  - Durable Trusted Circle revocation (fail-closed HTTP 500 on persist error), directional enrollment visibility, atomic serialized `node.toml`/`policy.toml` mutations (`NodeConfigStore::lock_mutations()`), live `auto_providing_config` inbound relay gate, permanent `lock_dht_publish_disabled()` in `ConsumeOnly`/Tor Join-Only, and `/api/lucid/pull` anchored to Trusted Circle + self.
  - Removed `ggml-rpc-server -c` and FNV hardlinks, migrated to isolated `slice-cache-v2` with RAII temp cleanup + startup sweep, disabled core dumps (`RLIMIT_CORE = 0`), scoped LUMEN scratch directories, bundled `LICENSE-AGPL-3.0` + `LICENSE-APACHE-2.0`, and hardened release/security workflows (draft-until-signed release flow).
- **Curated One-Click LUMEN Image Models (`8748f16`):**
  - Ungated, SHA-256-verified HuggingFace catalog (`FLUX.3 Klein`, `Qwen Image 2.1 Turbo`, `Stable Diffusion 1.5`) in `crates/lucidd/src/image_engine.rs` with HTTPS origin/redirect pinning, live progress, cancellation, GGUF/SafeTensors header verification, and automatic disk cleanup on remove.
  - Unified `Models` modal (`Text | Images`) with single-row header, green `Verified` runtime state, and unlocked `Allow Chat to Generate Images` switch.
- **Verified Live Across 3 Real GPU Machines & All 9 Workload Types:**
  - Verified on Mac M5 Max (Metal) + Mac M1 Max (Metal) + Ubuntu Desktop (NVIDIA RTX 5060 Ti CUDA): peer-relayed text (`X-Lucid-Receipt-Verified: true`), 12B & 35B MoE cross-OS sharded text (`433` `slice-cache-v2` dedup hits saving `16.0 GiB` over the wire), local-only fail-closed guard (`HTTP 503`), all 3 LUMEN image models (`sd15`, `flux3-klein`, `qwen-image-2.1-turbo`), `flux3-klein` reference image editing (`img2img`), and multimodal Vision reading a freshly generated PNG.

### Remaining Gaps Before Full Public Access Vision
1. **Day-0 Clean-Machine Text Gap:** `Models → Images` has one-click verified downloads, but `Models → Text` still requires existing Ollama/LM Studio/local GGUFs or a Trusted Circle peer pull.
2. **Multi-Site Relay Redundancy:** Relay B in a second geographic region still needs deployment and DNS TXT publication on `bootstrap.phasebased.net` + failover drill before tagging final `v0.2.0`.
3. **Open Public Compute Pool (Wave 2 / `v0.3.0`):** Stranger-to-stranger inference (`public_consume_enabled` / `public_donate_enabled`) is intentionally disabled until tiered preemption, public isolation, quarantine reputation, ephemeral identities, and hostile-peer qualification land.
4. **Instant Web Chat Entry Point (Wave 3):** No zero-install browser chat gateway (`getlucid.com`) exists yet to let billboard visitors try community inference immediately in a browser before downloading the desktop app.

---

## Wave 1 — Complete Day-0 Local Experience (*"A data center of one"* — Target: `v0.2.0`)

Closes the remaining friction for a clean-machine user downloading LUCID with zero pre-installed models, while preserving all power-user controls.

### 1.1 Curated One-Click Starter Text & Vision Model Downloads
- **Backend (`crates/lucidd/src/ollama/mod.rs` + shared verified HF downloader pattern from `crates/lucidd/src/image_engine.rs:425-525`):**
  - Pin 3–4 ungated, SHA-256-verified HuggingFace GGUF starter packs spanning hardware tiers (including companion `mmproj*.gguf` files for vision-capable models):
    - **Compact / Laptop (8–16 GB):** ~4–5 GB fast starter model.
    - **Balanced Text + Vision (16–32 GB):** ~8–10 GB model with vision projector (e.g., `Gemma 4 12B QAT` or equivalent verified ungated GGUF).
    - **Power / Cluster MoE (32–64+ GB or 2+ devices):** ~20–22 GB MoE model (e.g., `Qwen 3.6 35B-A3B`).
  - Stream downloads directly into the user's configured `artifact_dir` (`model_storage_dir`, `apps/lucid-desktop/src-tauri/src/lib.rs:238-245`) under a managed `starter-models/` directory with:
    - HTTPS-only HuggingFace origin & redirect pinning (`huggingface.co`, `*.huggingface.co`, `*.hf.co`) and Tor fail-closed gating.
    - Atomic `.tmp` staging with RAII cleanup + startup orphan sweep, exact byte-size + SHA-256 + GGUF header validation, live progress polling, and cancellation.
    - Instant hot-import into `ModelRegistry` on completion (zero restart; immediately selectable in Chat).
    - Managed disk cleanup on remove (never deleting user-owned folders outside `starter-models/`).
- **Desktop IPC & UI (`apps/lucid-desktop/src-tauri/src/lib.rs`, `apps/lucid-desktop/src/App.svelte`, `apps/lucid-desktop/src/lib/OnboardingSheet.svelte`):**
  - Tag each starter model automatically against the live hardware probe (`Fits on this device` vs `Needs cluster`).
  - Surface a **"Recommended for this device"** one-click starter download card on the empty Welcome screen (`App.svelte:2216-2310`) and at the top of `Models → Text`.
  - Fix stale onboarding copy at `OnboardingSheet.svelte:282` (`"import a SafeTensors image model"` → `"download an image model"`).
  - Keep experienced-user escape hatches intact without cluttering defaults: `Dedicated` memory override, `Cluster` spread/quorum/relay-guard, `+ Add model folder` (Ollama/LM Studio/GGUF), `Import local files…` for custom image weights, local OpenAI API (`127.0.0.1:11435/v1`), `lucidd opencode`, Tor SOCKS5 mode, and custom MCP servers in Tools Hub.

### 1.2 Multi-Site Relay Redundancy, Pre-Tag Audit Follow-Ups, & Final `v0.2.0` Release Qualification
- **Pre-`v0.2.0`-tag audit follow-ups (captured from Claude Opus 5.5 + `@verify-final` review on `8757081`):**
  - Handle duplicate-CID aliases in `crates/lucidd/src/registry/mod.rs:2112-2114` so an unapproved alias sharing the exact bytes of an approved model cannot displace the approved name from the catalog/sync.
  - Preserve headless `--worker` / `--mode worker` unrestricted advertisement behavior across control-API `provide`/`settings` calls (`crates/lucidd/src/registry/mod.rs:1933`).
  - Align `:latest` alias normalization between serving and DHT advertisement (currently fails closed if `gemma3` is approved without `:latest`).
  - Minor cleanups: revert live cluster setters on failed `policy.toml` write, guard startup temp sweep when two daemons share a cache directory, pin sidecar identifier `lucidd` in macOS `SIDECAR_TEAM_REQ`, add a UI hint when Sharing is ON with 0 approved models, and move the sharing gate ahead of model lookup.
- Deploy **Relay B** in a second geographic failure domain using hardened `scripts/setup-cloud-relay.sh`.
- Publish both Relay A and Relay B `/ip4` TXT records on `bootstrap.phasebased.net`.
- Execute live kill-one-relay failover + offline-startup reconnect drill, plus clean-machine & upgrade-from-`rc46` verification across macOS, Linux x86_64/ARM64, and Windows (with honest platform support matrix).
- Cut draft-until-signed notarized release and publish **`v0.2.0`** atomically.

---

## Wave 2 — Open Public Compute Network (*"Chat with other people's inference, and contribute if you can"* — Target: `v0.3.0`)

Enables opt-in public community inference while keeping local and Trusted Circle workloads strictly isolated and prioritized. All Phase B gates follow the audited architecture.

### 2.1 B1 — Tiered Provider Engine, Priority Queue & Rendezvous Quotas
- **ADR First:** Codify peer tiers (`Local`, `TrustedCircle`, `PublicPool`), exact workload scopes, and verification label semantics in `memory-bank/decisions.md`.
- **Separate Default-Off Opt-In Flags (`crates/lucidd/src/node_config.rs`):**
  - `public_consume_enabled: bool` (default `false`) — allow routing chat prompts to verified public community providers when no local/circle model is used.
  - `public_donate_enabled: bool` (default `false`) — advertise selected whole-model text capacity to the public pool when idle.
  - Completely independent of `providing_enabled` and `cluster_enabled` (never conflated; never reuse `allow_unauthenticated_jobs`).
- **Strict Priority & Preemption (`crates/lucidd/src/router/queue.rs`):**
  - Enforce **`Local > Trusted Circle > Public Pool`** admission and preemption so local user prompts and Trusted Circle jobs always take immediate priority over public strangers.
- **Whole-Model Text-Only Public Execution Contract (`crates/lucidd/src/router/mod.rs`, `crates/lucidd/src/worker_llama/mod.rs`, `crates/lucidd/src/shard_worker.rs`):**
  - Classify every inbound request (`Local` / `TrustedCircle` / `PublicPool`) before queueing.
  - Reject tools, tool-call history, images/vision inputs, embeddings, WASM, sharding (`shard-rpc` / `shard-stage` strictly Trusted-Circle-only), and blob/content serving for public peers.
  - Enforce whole-model local placement for public jobs; strip raw backend error text from remote responses.
- **Bounded Public Rendezvous (`crates/lucidd/src/main.rs`, `crates/phase-net/src/discovery/mod.rs`):**
  - Enable `libp2p-rendezvous` quotas (`with_max_registration_per_peer`, `with_max_registration_total`), per-namespace & per-IP budgets, and pre-handler ingress admission caps before activating public discovery under dedicated namespace `phase-lucid-public-v1`.
  - Eliminate PeerId-sorted catalog truncation in `crates/lucidd/src/registry/mod.rs` (randomize/shuffle discovery windows).

### 2.2 B2 — Persisted Quarantine Reputation, Canary Probes & Honest Provenance
- **Real Quarantine State (`crates/lucidd/src/reputation.rs`):**
  - Add persisted `Quarantined` class with cooldown/recovery policy; fix `Observed` vs `ColdStart` ranking order and stop zero-cost `"busy"` refusal spam or double penalties.
- **Canary Qualification & Backend-Aware Evidence (`crates/lucidd/src/router/mod.rs`):**
  - Run separate budgeted canary qualification probes against new public peers before routing real user chats.
  - Emit backward-compatible `EvidenceV1` chunks and account for Metal vs CUDA numerical variance rather than naive exact text-digest equality.
- **Separate Route vs Verification Labels (`crates/lucidd/src/ollama/mod.rs`, `apps/lucid-desktop/src-tauri/src/chat.rs`, `apps/lucid-desktop/src/lib/ChatPanel.svelte`):**
  - Report **who ran it** (`Local`, `Trusted Circle`, `Trusted Circle (Sharded)`, `Public Pool`) separately from **what was verified** (`Receipt Verified`, `Canary Qualified`, `Spot-Checked`, `Unknown`).

### 2.3 B3 — Consumer-Safe Public Pool UX & Client Isolation
- **Ephemeral Per-Session Client Identity:** Public pool consumer requests use an ephemeral session keypair instead of persistent `identity.key` so volunteer providers cannot correlate sessions across days (also ensure Tor mode never reuses clearnet `identity.key`).
- **No Failover Prompt Spraying:** Never silently replay the same user prompt across multiple untrusted public strangers on timeout/error; fail cleanly and let the user retry explicitly.
- **Zero Public Tool Execution:** Hard-disable built-in tools, MCP servers, and auto-approved tools on every public-pool turn.
- **Clear Onboarding & Settings UX:**
  - Starts in **Safe Private Mode** by default.
  - Thin-laptop / no-GPU users can opt into **Use Public Community Pool** right from onboarding or Settings with plain **"Public Pool · Pseudonymous — the volunteer provider can read your prompt and chat history"** disclosure.
  - GPU owners can independently opt into **Contribute Idle GPU to Public Pool** (auto-paused on battery, thermals, or whenever local/circle jobs arrive).

### 2.4 B4 — Hostile Testnet & Security Audit → `v0.3.0`
- Run adversarial testnet drills (Sybil registration floods, slowloris streams, garbage/lying outputs, prompt-timing probes, relay exhaustion) and independent multi-model security audit before promoting Public Pool out of experimental beta.
- **B5 (Separate Privacy Track):** VOPRF unlinkability / blind-token privacy mode remains on its own ADR track and does not block the explicitly pseudonymous Public Pool launch.

---

## Wave 3 — Instant Web Chat Gateway (*`getlucid.com` Zero-Install Browser Entry*)

Delivers the instant browser trial experience so anyone seeing the billboard can chat with live LUCID community inference in seconds before installing the desktop app.

- **Stateless Web Gateway Mode (`lucidd` public consumer gateway behind HTTPS + Caddy/reverse proxy):**
  - Serves a fast, minimalist web chat UI (`chat.getlucid.com` / `getlucid.com`) backed exclusively by **Wave 2 Public Pool** providers over SSE streaming.
  - **Strict Safety & Abuse Controls:** Per-IP / token-bucket rate limits, strict prompt & output token caps, text-only (zero tools/uploads), ephemeral session identity, zero prompt/chat persistence on the gateway, and plain disclosure that prompts route to volunteer community nodes.
  - **Live Transparency & Conversion:** Shows live **Public Pool · Receipt Verified** badge, active model, and latency on every reply, paired with a prominent **"Download LUCID — Run Privately on Your Own Hardware & Circle"** CTA.

---

## Execution Order & Acceptance Gates

```mermaid
flowchart LR
    W1A["Wave 1.1: Curated Starter\nText & Vision Downloads"] --> W1B["Wave 1.2: Relay B +\nFailover Drill -> v0.2.0"]
    W1B --> W2A["Wave 2.1 (B1): Tiers,\nPriority Queue, Quotas"]
    W2A --> W2B["Wave 2.2 (B2): Quarantine,\nCanaries, Honest Labels"]
    W2B --> W2C["Wave 2.3 (B3): Ephemeral ID,\nPublic UX, No Tool Loops"]
    W2C --> W2D["Wave 2.4 (B4): Hostile Testnet\n& Audit -> v0.3.0"]
    W2D --> W3["Wave 3: Instant Web Chat\nGateway (getlucid.com)"]
```
