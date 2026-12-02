# December 2026 — Task Summary

## Tasks Completed

### 2026-12-01: First Live 81 GB 3-GPU Cross-OS/Cross-Vendor `deepseek-v4-flash` Sharding, Pool-Aware Desktop UI, Idle Unload, & Transport Tuning (`7b0f59a`)
- **Milestone (Run #16):** Ran **`deepseek-v4-flash:0731` (81 GB, 43 layers)** live across **3 heterogeneous GPUs** over Noise-encrypted `/phase/shard-rpc/1.0.0` (**Mac M5 Max Metal 34L + Ubuntu Desktop NVIDIA RTX 5060 Ti CUDA 3L + Mac M1 Max Metal 6L**, `27/27` slices, `121.5 GiB` pool): wired CUDA streaming reached **`94.5 MiB/s` (~755 Mbps)**, warm 3-GPU inference hit **`2.33 s` TTFT / `8.2 tok/s`** (`67 tokens` in `10.55 s`), and the new 10-min idle unload timer reaped `llama-server` cleanly twice live at `600s`.
- Shipped pool-aware Models UI (`GPU Pool Bar`, `Fits in pool`, `Local First | Spread Across GPUs`, cellular/relayed helper pause guard, single-source-of-truth quorum fit), explicit memory budget ceiling up to `max_memory_budget_bytes` (75% Metal / 90% CUDA), `LlamaCppWorker::watch_idle_models()` (10m default), buffered `256 KiB` GGUF header parser fix (eliminated 1,600% CPU `/api/lucid/models` timeout), `TCP_NODELAY` + `256 KiB` shard-RPC splice buffers, clear helper/local GPU OOM diagnostics in Chat, and Apple HIG polish (zero emojis, sticky modals + `Esc`, inline Join errors, flush Chat sheet, Light/Dark/System themes, transparent Activity Monitor titlebar).
- Verification: `phase-net`, `lucidd`, and `lucid-desktop` `clippy --all-targets -- -D warnings` clean; `lucidd` 140/140 targeted tests + `lucid-desktop` 34/34 tests + `svelte-check` 0/0 clean; live 3-GPU end-to-end verified.
- See: [261201_three-gpu-deepseek-pool-sharding-and-hig.md](./261201_three-gpu-deepseek-pool-sharding-and-hig.md).
