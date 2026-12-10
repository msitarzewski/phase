# 261210_v031-onboarding-web-hardening-and-auto-lb

## Objective
Ship signed & Apple-notarized **`LUCID v0.3.1`** fixing clean-room stranger Day-0 Public Pool onboarding, expand the dual-region Public Web Chat Gateways (`https://chat.phasebased.net/` US East & `https://eu.chat.phasebased.net/` EU Frankfurt) to 12 locales with verified deterministic helpers and opt-in BYOK persistence, and complete the 4-workstream **`public-pool-hardening-v0.3.2`** wave (`c7e70e8`) covering receipt provenance transparency, server-side `Auto` cross-model load balancing, concurrency/churn benchmarking, and community relay/gateway self-hosting.

## Outcome
- **`LUCID v0.3.1` Signed, Apple-Notarized & Published (`417a171`):**
  - Fixed `handle_lucid_models` and `handle_tags` (`crates/lucidd/src/ollama/mod.rs`) with strict `Local > Trusted Circle > Discovered > Public Pool` ordering so unconfirmed/private DHT entries never leak or shadow live Public Pool offers.
  - Redesigned Day-0 onboarding (`OnboardingSheet.svelte`, `App.svelte`, `chat.rs`, `lib.rs`) with 3 clean starting cards, actionable Public Pool refusals, inline error banner, and live `Connecting to the Public Community Pool…` fast-poll card.
  - All 10 adversarial review findings fixed; passed clean-room stranger E2E gate (`524 ms` / `2,529 ms`, `receipt-verified`); Release Bundles CI `10/10` passed; macOS signed, Apple-notarized & stapled; unified `SHA256SUMS.txt` published across 9 assets.
- **12-Locale Web Gateway UX, Verified Helpers, Post-Cutoff Grounding & Firm-Ack BYOK (`5bf1c4d` → `331f382`):**
  - Added Hindi (`hi`) & Marathi (`mr`) (12 locales total), humanized Lab-grouped model menu with default `Auto`, live queue/prep status (`: lucid-status queued/loading`), one-click Markdown `.md` export, and `2048`-token reply ceiling.
  - Added always-on privacy-safe UTC date/time grounding, deterministic zero-trust helpers (percentages, bounded arithmetic, unit conversions, ISO calendar math) emitted as emerald `Verified` SSE chips, and browser-only `Local clock` chip (`Intl.DateTimeFormat`, zero timezone sent over network).
  - Fixed post-cutoff 2026 grounding disbelief (`<live_web_results retrieved_utc="...">` + explicit post-cutoff authority while preserving prompt-injection fence redaction) and added opt-in `localStorage` BYOK search key persistence (unchecked by default) with a personal-device warning and required firm-ack checkbox.
- **Wave `public-pool-hardening-v0.3.2` (`c7e70e8`, Agent Room + 4 Glass Tabs):**
  - **WS1 — Receipt Semantics & Clickable Provenance:** Published `docs/RECEIPT-SPEC.md` (with real `phase-receipt` signed test vector independently verified in Rust & Python), clickable 12-locale `.prov-drawer` in `web_gateway.html` (`0 innerHTML`, `12 locales × 129 keys`), and honest scope note + sanitized **Copy provenance JSON** (GPU count only, zero device names/prompts/tokens) in Desktop `ChatPanel.svelte`.
  - **WS2 — Server-Side `"model": "auto"` Load Balancer & Stage Telemetry:** Implemented `AutoBalancer`, leak-proof RAII `ModelLease`, linearly decaying passive backpressure (`queued` 15 s / `429`–`503` 30 s), idle `preferred_model` KV-cache stickiness, strict zero multi-stranger prompt spraying, and enriched terminal SSE fields (`model`, `queue_wait_ms`, `ttft_ms`, `generation_ms`, `latency_ms`).
  - **WS3 — Concurrency, Churn & p50/p95/p99 Harness:** Added 30-client multi-provider churn stress test (8-mutant mutation tested, 8× flake tested) and zero-dependency `scripts/bench-gateway.py` (`635` offline dry-run checks).
  - **WS4 — Community Relay & Web Gateway Self-Hosting:** Published `docs/community-infrastructure.md`, added opt-in symlink-safe `--enable-web-gateway` to `scripts/setup-cloud-relay.sh`, synced `SECURITY.md`, `README.md`, `scripts/build_site.py`, `site/help/http-api.md`, and `site/help/cloud-relay-and-privacy.md`.
- **Verification & Live Rollout:**
  - Local gates: `12/12` `web_gateway::tests`, `30/30` `tests/web_gateway.rs`, `129/129` Desktop frontend tests, `svelte-check` (`0 errors`), Vite build clean, `cargo clippy -p lucidd --all-targets -- -D warnings`, `cargo fmt --check`, `bash -n`, and `python3 scripts/build_site.py` clean.
  - Adversarial review (`wgha4`) caught 0 CRITICAL / 0 HIGH, 1 MEDIUM (symlink-following root-upgrade fix via `runuser` + `-L` checks + `set -C` in `setup-cloud-relay.sh`) + 3 LOW/hardening items — all fixed and re-verified before commit.
  - Deployed `c7e70e8` to both US East (`https://chat.phasebased.net/`) and EU Frankfurt (`https://eu.chat.phasebased.net/`) (`177,913 B`, `enc=none`, SHA-256 CSP valid, both relay `identity.key` hashes preserved).
  - Live `scripts/bench-gateway.py --url https://chat.phasebased.net --model auto --concurrency 2 --requests 4`: `4/4 (100% receipt_verified)`, real cross-model fan-out across both live models (`qwen3.8-iq3xxs:latest` 3 · `deepseek-v4.1-flash-1017-distill-qwen-9b-q8_0` 1), `p50 queue_wait_ms = 0`, `p50 ttft_ms = 2,938 ms`, `p50 generation_ms = 144 ms`, `wall = 8.2 s`.

## Files Modified
- `crates/lucidd/src/ollama/mod.rs`, `crates/lucidd/src/ollama/tests.rs` — strict Public Pool catalog ordering & regression tests (`v0.3.1`).
- `apps/lucid-desktop/src-tauri/src/{chat.rs,lib.rs}`, `apps/lucid-desktop/src/{App.svelte,lib/OnboardingSheet.svelte,lib/ChatPanel.svelte}` — Day-0 onboarding overhaul, Public Pool refusals, and honest provenance scope + Copy provenance JSON.
- `crates/lucidd/src/web_gateway.rs`, `crates/lucidd/assets/web_gateway.html`, `crates/lucidd/tests/web_gateway.rs` — 12 locales, deterministic helpers, post-cutoff grounding, firm-ack localStorage BYOK, clickable provenance drawer, server-side `AutoBalancer` + RAII `ModelLease` + stage timings + 30-client churn tests.
- `docs/RECEIPT-SPEC.md`, `docs/community-infrastructure.md`, `scripts/bench-gateway.py`, `scripts/setup-cloud-relay.sh`, `SECURITY.md`, `README.md`, `scripts/build_site.py`, `site/help/{http-api.md,cloud-relay-and-privacy.md}` — specs, benchmark CLI, community infra guide/installer, and website docs.

## Patterns Applied
- Cross-Model Adversarial Audit Protocol (`projectRules.md`) via Agent Room wave `public-pool-hardening-v0.3.2` and isolated non-overlapping Glass tabs.
- Public Pool anti-spray invariant: never retry an already-dispatched prompt on a second stranger; record passive backpressure for subsequent turns only.
- Symlink-safe unprivileged setup: root creates only top-level root-parented state directory; subpaths and config files are created as unprivileged service user with `-L` checks and `set -C`.

## Architectural Decisions
- **Server-side `"model": "auto"` cross-model spillover with soft KV-cache stickiness:** Complements `Router::rank_remote_candidates` (same-model multi-peer LB) so idle capable volunteer models automatically absorb concurrent `Auto` load instead of queueing behind Model #1, while idle Turn-2+ chats reuse `preferred_model` for KV-cache prefix speed.
- **Explicit receipt scope over binary trust:** Documented and surfaced exact boundaries (`SignedReceipt` + canary qualification vs. TEE attestation / remote non-logging) directly in the clickable UI and `docs/RECEIPT-SPEC.md`.
