# 261224_prs-merged-and-hardening

## Objective
Run a second-round tri-model adversarial cross-review (AGY/Gemini, Codex GPT-6.3-Astra, and Claude Opus 5.6 via Glass tabs) on Scott Converse's rebuilt PRs (`#24`, `#25`, `#26`, `#28`, `#29`), point Scott to GitHub Private Vulnerability Reporting on withdrawn PR `#27`, merge all 5 PRs cleanly onto `main`, land a targeted follow-up hardening commit addressing every worthwhile residual finding, and refresh `README.md`, `phasebased.net` (`site/` + `llms.txt` / `llms-full.txt`), and Memory Bank.

## Outcome
- **PR `#27` Responsible Disclosure:** Scott cleanly withdrew `#27` and held back 5 security-related code-reading findings; replied on `#27` pointing him to GitHub Private Vulnerability Reporting (`https://github.com/msitarzewski/phase/security/advisories/new`, per `SECURITY.md`).
- **All 5 Rebuilt PRs Approved & Squash-Merged (`67911b4` → `83f3a4b`):**
  - **PR `#29` (`67911b4`):** Removed Part B (`is_transient_relay_open_error`), preserved `OFFLINE_PEER` diagnostics, ranked `busy > peer refusal > transport` while keeping first-attempt local refusals intact, and sanitized/bounded failover log summaries.
  - **PR `#24` (`e78baa7`):** Native Windows `ggml-rpc-server.exe` supervision inside a kill-on-close Win32 Job Object reusing `windows-sys 0.61.2` (zero extra lockfile versions), shared `windows_child_env()`, bounded kill+wait on assignment failure, and unconditional job drop on reap.
  - **PR `#25` (`9d40190`):** Re-scoped strictly to `runtime_manager.rs` — `HKLM\HARDWARE\DEVICEMAP\VIDEO` GUID adapter joining, virtual-adapter filtering, bounded `nvidia-smi`/`reg.exe` probes, and robust `nvidia-smi` GPU row parsing.
  - **PR `#26` (`5c8c214`):** Clean standalone Apple Silicon (`metal`) total-memory fit screen keeping models in `registry.loaded`, preserving local/sharded/manual-split routing, and testing all 12 starter hardware profiles.
  - **PR `#28` (`83f3a4b`):** Connection-triggered DHT re-announcement after Identify with Tor/`ConsumeOnly`/`Infrastructure` lock-off, coalescing trailing worker, per-record gate re-check, and `Weak` cycle fix (cleanly merged across the 1-line conflict with `#26` in `registry/mod.rs`).
- **Tri-Model Hardening Follow-Up (`8cf9eeb`):**
  - `crates/lucidd/src/registry/mod.rs`: Moved `PeerRepublisher::callback` authorization off the swarm driver thread via bounded `tokio::sync::mpsc::channel(64)` with clean worker termination on drop and no-op throttle preservation; serialized `set_local_fit_limit` trailing catalog refresh under `dht_publish_gate` (`dht_publish_permitted()`) and signaled `request_public_catalog_refresh()`; fixed same-millisecond `SignedCatalog` tie-breaking (`>=`) in both `query_network_catalog` and `query_public_catalog`.
  - `crates/lucidd/src/router/mod.rs`: Added `local_unfit_reason` re-check inside `async fn recheck_queued_inbound` (heartbeat + pre-dispatch); enforced token boundaries on `"peer refused: busy"`.
  - `crates/lucidd/src/runtime_manager.rs`: Capped probe stdout at `4 MiB` and strictly bounded post-kill reap and pipe drainage in `run_bounded_command` (with Unix leaked-stdout descendant regression test).
  - `crates/lucidd/src/shard_worker.rs`: Bounded fallback `server.child.kill().await` in `reap_managed_rpc_server` and handled `Ok(Err(wait_error))` in `assign_spawned_rpc_child_to_job`.
- **QA & CI:** **887/887** `lucidd --lib`, **90/90** `phase-net --lib`, `cargo fmt --check`, `clippy -D warnings`, and **6/6 GitHub Actions CI jobs green** (`51524467888`).
- **Docs & Website Refresh:** Updated `README.md`, `site/pages/index.html`, `site/pages/research.html`, `site/help/install.md`, and `scripts/build_site.py` (`llms.txt` / `llms-full.txt`) to `v0.3.9`, `llama.cpp b13526`, Intel Mac Consumer-First, full MCP `2026-07-28`, and live Phase Boot US/EU mirrors (`https://boot.phasebased.net` & `https://eu.boot.phasebased.net`). Closed Glass coordination tabs cleanly.
