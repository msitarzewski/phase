# 261201_three-gpu-deepseek-pool-sharding-and-hig

**Date**: 2026-12-01  
**Branch**: `main`  
**Commits**: `8427628`, `5c6d6ed`, `26fd926`, `9122f74`, `7b0f59a`, `65c2c49`, `52ab8a3`, `348f1d4`, `b155a0a`  
**Release Tag**: `v0.2.0-rc19` (replaces `v0.2.0-rc18` after upgrading `snow 0.10.0 -> 0.10.3` to clear `RUSTSEC-2026-0626` and raising default output tokens to `4096`)

## Objective

Bring an **81 GB (`deepseek-v4-flash:0731`) model** to live end-to-end inference across a **3-GPU cross-OS, cross-vendor Trusted-Circle pool** (Apple Silicon Metal + Linux NVIDIA RTX 5060 Ti CUDA + Apple M1 Max Metal) over Noise-encrypted `/phase/shard-rpc/1.0.0`, while upgrading LUCID Desktop to a pool-aware, Apple HIG-compliant experience with truthful quorum state, automatic idle GPU memory reclamation, and fast LAN shard-RPC streaming.

## Milestone Outcome (Run #16 — Live Physical Fleet Verification)

- **First 81 GB 3-GPU cross-OS, cross-vendor live sharded chat (`deepseek-v4-flash:0731`, `43 layers`, `27 / 27` slices ready):**
  - **Coordinator (Mac M5 Max, 128 GB Metal, 90 GiB explicit allocation):** `21 slices` (`34 / 43` layers)
  - **Helper 1 (Ubuntu Desktop, NVIDIA RTX 5060 Ti 16 GB CUDA 12.8):** `2 slices` (`3 / 43` layers, `11.7 GiB` offered)
  - **Helper 2 (Mac M1 Max, 32 GB Metal):** `4 slices` (`6 / 43` layers, `19.8 GiB` offered)
  - **Total Live Pool:** `121.5 GiB` across 3 GPUs (`direct` LAN)
  - **Wired CUDA Shard-RPC Streaming:** **`84–94.5 MiB/s` (~755 Mbps)** (`5.67 GiB` streamed in ~65s over Noise-encrypted `/phase/shard-rpc/1.0.0`)
  - **Cold Load First Reply:** `HTTP 200` (`routed_via=trusted-circle-sharded`, `trust=trusted-circle-sharded`), verified real output (`"Hello! How are you today?"`)
  - **Warm 3-GPU Benchmark:** **`2.33 s` TTFT**, **`8.2 tok/s`** decode (`67 tokens` in `10.55 s` total)
  - **Automatic Idle Unload (Verified Live Twice):** Reaped idle `llama-server` cleanly at `idle_secs=600` (`23:29:53Z` and `00:23:23Z`), freeing local Metal RAM and remote helper RPC buffers automatically.
  - **LUCID Chat, Activity Monitor, & Open WebUI Verified Live:** `deepseek-v4-flash:0731` ran live across 3 GPUs (`27/27` slices, `8.2–8.6 tok/s` verified) in LUCID Desktop Chat + Activity Monitor (`site/static/deepseek-3gpu-live.jpg`) and streamed directly into Open WebUI via loopback Ollama `/api/chat`.
  - **macOS AC-Power Sleep Guard (`52ab8a3`, Verified Live):** `AcSleepGuard` (`crates/lucidd/src/policy.rs`) holds `/usr/bin/caffeinate -s -w <pid>` strictly while `(cluster_enabled || providing_enabled) && !manual_pause && on_battery != Some(true)` (display still sleeps; releases immediately on battery/pause; auto-exits even on `SIGKILL`). `30/30` `policy::tests` green.
  - **Default Output Token Limit Fix (`b155a0a`):** Raised `DEFAULT_MAX_TOKENS` / `DEFAULT_N_PREDICT` from `512` -> `4096` across `ollama/mod.rs`, `worker_llama/mod.rs`, and `worker_mlx/mod.rs` (still bounded by `MAX_N_PREDICT = 8192` and `policy.toml` `max_tokens_ceiling`) so clients omitting `num_predict`/`max_tokens` (like Open WebUI) don't truncate mid-sentence at 512 tokens. `196/196` targeted tests green.
- **Automated Verification:**
  - `cargo clippy -p phase-net -p lucidd --all-targets -- -D warnings`: 0 warnings
  - `cargo clippy --manifest-path apps/lucid-desktop/src-tauri/Cargo.toml --all-targets -- -D warnings`: 0 warnings
  - `cargo test -p lucidd --lib -- cluster:: shard_plan:: node_config:: worker_llama::tests::idle_model_watcher ollama::tests --test-threads=4`: **140 passed / 0 failed** (1 ignored real-GGUF fixture)
  - `cargo test --manifest-path apps/lucid-desktop/src-tauri/Cargo.toml -- --test-threads=4`: **34 passed / 0 failed**
  - `apps/lucid-desktop`: `svelte-check` **0 errors / 0 warnings**, `vite build` clean, `LUCID.app` bundled and live-verified.

## What Changed

### 1. Pool-Aware Models, Single-Source-of-Truth Fit, & Roaming Guard (`7b0f59a`)
- `crates/lucidd/src/node_config.rs`: Added `ClusterSpreadMode` (`LocalFirst` | `Spread`) and `cluster_pause_on_relayed: bool`.
- `crates/lucidd/src/shard_plan.rs`: Extended `plan_slice_quorum` for proportional multi-GPU `Spread` mode with clean local-only fallback when alone.
- `crates/lucidd/src/cluster/quorum.rs`: Added live `set_spread_mode` / `set_pause_on_relayed` updates, `PoolSummary` / `PoolHelperState` (`Counted`, `Warming`, `Stale`, `PausedRelayed`), and relayed-path exclusion when roaming onto cellular.
- `crates/lucidd/src/ollama/mod.rs`: Added top-level `pool` summary and per-model `fits_local`, `fits_pool`, `fits_hardware`, `pool_mode`, `required_slices`, `online_slices`, `shortfall_bytes` to `GET /api/lucid/models`; enforced quorum state as the single source of truth for `fits_pool` (eliminating disagreement between Models, Cluster, and Chat); added `+25% + 2 GiB` runtime/KV headroom for un-imported discovered GGUFs.

### 2. Explicit Memory Budget Ceiling (`7b0f59a`)
- `crates/lucidd/src/cluster/offer.rs`, `crates/lucidd/src/main.rs`, `crates/lucidd/src/cluster/quorum.rs`, `crates/lucidd/src/ollama/mod.rs`:
  - Added `max_budget_bytes` to `HelperCapacity` and `effective_helper_budget_with_ceiling()`.
  - `Auto` (`None`) stays at the conservative `recommended_max_model_bytes - 1 GiB` (65% Metal / 80% CUDA).
  - Explicit operator budgets (`Some(bytes)`) from the Allocation / Helper Budget slider now reach up to `max_memory_budget_bytes` (75% Metal = 96 GiB on 128 GB Mac / 24 GiB on 32 GB M1 Max; 90% CUDA) instead of being silently clamped down to 65%/80%.

### 3. Automatic 10-Minute Idle Model Unload (`7b0f59a`)
- `crates/lucidd/src/worker_llama/mod.rs`, `crates/lucidd/src/main.rs`, `crates/lucidd/src/worker_llama/tests.rs`:
  - Added `LlamaCppConfig::idle_unload_timeout` (default `Some(Duration::from_secs(600))`) and `LlamaCppWorker::watch_idle_models()`.
  - Uses atomic `remove_if` checking `Arc::strong_count(model) == 1` and `last_used >= timeout` so in-flight generations are never interrupted; refreshes `last_used` on warm hits and completions; reaps the child immediately so remote `--rpc` proxies close and release helper VRAM/Metal buffers.

### 4. Buffered GGUF Header Parser Fix (`7b0f59a`)
- `crates/lucidd/src/shard_plan.rs:1262-1318`:
  - Root-caused a 1,600% CPU spike and `/api/lucid/models` timeout: `open_gguf_file` wrapped an unbuffered `File` and `skip()` called `SeekFrom::Start` on every element of 256K-token `tokenizer.ggml.tokens`/`merges` arrays (~900,000 `read`/`lseek` syscalls per GGUF).
  - Wrapped `open_gguf_file` in a `256 KiB` `BufReader` and kept small skips (`<= 16 KiB`) inside the RAM buffer; `/api/lucid/models` dropped from 5s+ timeout to `~565 ms` and idle `lucidd` CPU dropped to `0.0%`.

### 5. Shard-RPC Transport Tuning & Clear GPU OOM Diagnostics (`7b0f59a`)
- `crates/phase-net/src/discovery/mod.rs:140,1483-1487`: Enabled `libp2p::tcp::Config::default().nodelay(true)` and increased `SHARD_RPC_SPLICE_BUFFER_BYTES` from `64 KiB` -> `256 KiB` (measured `94.5 MiB/s` to wired CUDA helper).
- `crates/lucidd/src/main.rs:1923-1928`, `apps/lucid-desktop/src-tauri/src/chat.rs:25`: Raised sharded `model_load_timeout` to `900s` and Desktop `CHAT_REQUEST_TIMEOUT` to `20m` to accommodate uncached 80+ GB cold transfers.
- `crates/lucidd/src/worker_llama/mod.rs:2587-2604`, `crates/lucidd/src/ollama/mod.rs:1272-1294`, `apps/lucid-desktop/src-tauri/src/chat.rs:340-357`: Prioritized `failed to allocate` / `unable to allocate` / `out of memory` lines in `llama-server` stderr tail extraction and surfaced clear helper/local GPU OOM and load-timeout messages in Chat (verified live when a pre-existing `llama-server.service` held 11.4 GiB on the CUDA helper).

### 6. Desktop Apple HIG, Theming, Launcher & Zero-Emoji Polish (`8427628`, `5c6d6ed`, `26fd926`, `9122f74`, `7b0f59a`)
- Full Light / Dark / System theming, zero emojis across Desktop/daemon/`site/` (replaced with Heroicons-style outline SVGs), rounded transparent menubar popover, native `TitleBarStyle::Transparent` Activity Monitor with centered `Flow | Metrics` segmented control, sticky modal headers (`X`) / footers / `Esc` across all modals, inline Join modal errors, and flush edge-to-edge Chat modal sheet.
- Enriched `GET /v1/models` metadata (`context_length`, `max_output_tokens`, `tools`), multi-model `lucidd opencode` / `lucidd pi` launchers, and `gguf_llama_cpp_incompatibility` guard cleanly skipping Ollama's native `qwen3vl` blobs missing `qwen3vl.rope.dimension_sections`.

## Operational Findings & Next Priorities

1. **One-way enrollment vs cluster display asymmetry**: `connected_peers[].authorized` checks `authorized_circle_peers()` (both issued and received grants), while `/phase/capacity-offer/1.0.0` and `/phase/shard-rpc/1.0.0` strictly check `active_issued_grants()` (`EnrollmentStore::is_authorized`). Mutual enrollment (minting a reverse invite from Helper 2 -> Coordinator) immediately brought Helper 2 online. Next UX step: surface a clear `"Needs reverse invite"` hint in Cluster/Peers when a peer is connected via received-only grant.
2. **Zero-push helper weight loading**: `ggml-rpc-server -c` caches tensors on helper SSDs after the first push, but cold-pushing 10+ GiB over Wi-Fi/TCP is still slow (~6–8 MiB/s when the receiver is on Wi-Fi or pre-`TCP_NODELAY` `lucidd`). Next engineering step: pre-seed `ggml-rpc-server`'s hash cache directly on helpers from local/P2P GGUFs using `SignedFragmentManifest` (`shard_plan.rs:1985`).
3. **Local dev signing**: Ad-hoc signed dev builds (`codesign --sign -`) can trigger macOS Sequoia/Tahoe's Local Network privacy name misattribution; sign local dev bundles with the Developer ID identity or rely on signed release artifacts.
