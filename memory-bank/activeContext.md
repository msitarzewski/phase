# Active Context: Current Sprint

**Last Updated**: 2026-12-26
**Sprint**: **After `v0.3.10`: clear the security and maintenance queue, then decide how outside apps may use the Public Pool**
**Status**: **`LUCID v0.3.10` (`ad59430`) is live on GitHub Releases, both web chat gateways and the four home machines. PRs `#30`–`#42` are merged, CI is green on `main` (`4639964`), and only PR `#21` is open.**

---

## Current Focus

### `LUCID v0.3.10`, Local-Network Model Loading & Web Chat Fixes (`da21d89` → `4639964`, 2026-12-25 → 2026-12-26)

- **Task Record:** [261226_v0310-release-and-web-chat.md](tasks/2026-12/261226_v0310-release-and-web-chat.md)
- **Shared models:** helpers load slices over the local network (`#30`), say when they are in use (`#31`), and fill in the order the user sets (`#35`, `cluster_gpu_order`). Split models draft repeated text with `ngram-simple` (`#34`).
- **Chat:** follow-ups search for the right subject (`#37`), every chat knows what LUCID is and where it runs (`#39`), and Desktop loads MCP tools on demand (`#38`).
- **Release:** Linux bundles start on Debian 12 and Ubuntu 22.04 (`#36`, `#40`).
- **Next Active Tracks:**
  1. Managed Node.js `24.24.0` security update (issue `#22`).
  2. Triage of Scott Converse's private report.
  3. PR `#21`, redone on the current installer with credit to Lamar Greene.
  4. Web chat search for long names; gateway log settings and wording in the setup guide.
  5. Undecided: Public Pool access for outside apps (Open WebUI works for plain chat; coding agents are refused because they send tools).
- **Parked:** pictures in web chat.

### Community PRs Merged, Tri-Model Hardening & Zero-Touch Phase Boot Ops (`16bb7d9` → `8cf9eeb`, 2026-12-23 → 2026-12-24)

- **Task Record:** [261224_prs-merged-and-hardening.md](tasks/2026-12/261224_prs-merged-and-hardening.md)
- **Zero-Touch Phase Boot Ops (`16bb7d9`, `e533620`):** Synced `scripts/setup-cloud-relay.sh` (`phase-boot-mirror` static user + `0600` `/etc/phase-boot/private/time.pem`), added `boot/scripts/sign-release.py check-mirrors`, wired daily public-key-only `check-phase-boot-mirrors` into `.github/workflows/runtime-maintenance.yml` (run `51384279166` green), moved private keys to macOS Keychain + encrypted iCloud Drive backup (plaintext PEMs scrubbed), installed daily `launchd` auto-maintainer (`net.phasebased.phase-boot-ops`), Hermes watchdog on `pipx`, and quarterly Calendar failsafe.
- **PRs `#24`, `#25`, `#26`, `#28`, `#29` Merged & Hardened (`67911b4` → `8cf9eeb`):** Re-audited across AGY, Codex GPT-6.3-Astra, and Claude Opus 5.6; directed Scott's 5 private security findings from withdrawn `#27` to GitHub Private Vulnerability Reporting; squash-merged all 5 PRs; shipped `8cf9eeb` (off-driver `mpsc::channel(64)` in `PeerRepublisher`, `dht_publish_gate` + `request_public_catalog_refresh()` in `set_local_fit_limit`, queued-inbound fit re-check, same-ms `SignedCatalog` `>=`, `"busy"` word boundary, strictly bounded `run_bounded_command` pipe drain, bounded fallback RPC kill wait — **6/6 CI green** on `51524467888`).
- **Website & README Refresh:** Updated `README.md`, `site/pages/index.html`, `site/pages/research.html`, `site/help/install.md`, and `scripts/build_site.py` (`llms.txt`/`llms-full.txt`) to `v0.3.9`, `llama.cpp b13526`, Intel Mac, full MCP `2026-07-28`, and live Phase Boot US/EU mirrors.
- **Tracks left open then:** Cross-Gateway Load Heartbeats; Phase Boot Secure Boot UKI signing enrollment & bare-metal ARM64.

### `LUCID v0.3.9` Stable Release & Live Phase Boot Mirrors (`3ee48af` → `3054b66`, 2026-12-22)

- **Task Record:** [261222_v039-release-and-live-phase-boot-mirrors.md](tasks/2026-12/261222_v039-release-and-live-phase-boot-mirrors.md)
- **Release & CI:** `CI` (`51265398876`), `Website` (`51259291181`), and `Release Bundles` (`51265401491`, `11/11` jobs) all green; **6/6 Apple notarizations** + **4/4 `Notarized Developer ID` staples** (`aarch64` + `x86_64`) published atomically with Azure-signed Windows and Linux `x86_64`/`ARM64` bundles + unified `SHA256SUMS.txt`. Includes `wasmtime 36.0.25` / `pin-project-lite 0.2.19` security bump (`6ec2027`), Linux HF snapshot/MTP/quorum fixes (`b85a031`), and Windows POSIX USB mount-point validation fix (`3054b66`).
- **Live Phase Boot Infrastructure:** Offline root Ed25519 key (`sha256:4a8681f0…`), 90-day delegated `stable` release key (`sha256:e2b98968…`, valid through `2027-03-23`), and dedicated `/v1/time` key (`sha256:bc320626…`) provisioned; `PHASE_BOOT_RELEASE_ED25519_PUBKEY` (`72cf5c9cfb07a831…`) wired into GitHub Actions and verified embedded in `v0.3.9` `LUCID.app`; `https://boot.phasebased.net` and `https://eu.boot.phasebased.net` live on isolated `plasmd-boot-mirror.service` + Caddy HTTPS serving generation 1 `v0.3.9` `x86_64` artifacts (`sha256: f513e8d7…`), verified live with `phase-fetch --sync-time`, `phase-verify --delegation`, `sign-release.py verify`, and byte-for-byte mirror parity.
- **Web Gateways & Local Install:** Upgraded US East (`chat.phasebased.net`) and EU Frankfurt (`eu.chat.phasebased.net`) web gateways to SHA-256-verified `lucidd 0.3.9` (`identity.key` verified unchanged on both relays); installed notarized `v0.3.9` locally (`~/Applications/LUCID.app` + `~/.local/bin/lucidd`).
- **Follow-Up Items:** Sync `scripts/setup-cloud-relay.sh`'s `--enable-boot-mirror` unit with the static `phase-boot-mirror` user + `0600` `/etc/phase-boot/private/time.pem` layout; back up `~/.config/phase-boot-keys/root.pem` to offline encrypted cold storage; rotate the 90-day delegated release key before `2027-03-23`.

### Opt-In `"Discover for me"` Local Engine & Model Discovery (`34ce844`, 2026-12-21)

- **Task Record:** [261221_discover-for-me-engines-models.md](tasks/2026-12/261221_discover-for-me-engines-models.md)
- **Summary:** Added `auto_discover_local_models: bool` (default `false`) in `node.toml`, `/api/lucid/status`, `/api/lucid/settings` (with immediate `cached_probe` invalidation), Tauri `SettingsPatch`, and LUCID Desktop (**Discover for me** button in Models → Text + **Engines** summary strip + toggle in Settings → General). Strictly read-only, never auto-executes unpinned binaries or auto-provides models; verified `837/837` `lucidd`, `221/221` Tauri, `262/262` Desktop frontend, `svelte-check` 0/0, `clippy -D warnings`, and `cargo fmt --check`.

### `wave-v039-mistral5-keepwarm-pairing` (`9815cd7` → `ae9d472`, 2026-12-19)

- **Task Record:** [261219_v039-mistral5-keepwarm-pairing-wave.md](tasks/2026-12/261219_v039-mistral5-keepwarm-pairing-wave.md)
- **Lane 1 (Codex — `8d2ff1c`):** Verified all 6 upstream `llama.cpp` `b13526` archives + `ggml-rpc-server` SHA-256s (and Linux CUDA `libggml-rpc.so` hashes), preserved `b12977` legacy compatibility with strict generation-isolated RPC fingerprints, added `"nemochonk"` / `"Mistral 5 Nano"` to Web Gateway (0 `innerHTML`), and added Tor-locked Desktop `"Update Runtime (b12977 → b13526)"` UI.
- **Lane 2 (Claude — `9082e3e`):** Implemented `pinned_cluster_models` (`node.toml`, cap 8), idle-unload & model-switch exemption for pinned provided models, single-flight `watch_pinned_cluster_models` reconciler with atomic non-preempting `SlotQueue::try_acquire_background_idle` yielding to foreground demand, zero displacement under `load_gate`, `60s` crash-loop backoff retention, immediate Public Pool catalog refresh on warm, `POST /api/lucid/cluster/pin`, Tauri `set_cluster_model_pin`, and Desktop **Keep Warm** switch + `Pinned` badge.
- **Lane 3 (AGY — `d7d6b1d`):** Added `PAIR_GRANT_CLOCK_SKEW_SECS = 300` across `validate_pair_grant`, `validate_descriptor`, `validate_reciprocal`, and `validate_ledger` (`grants` + `received`), added `NearbyPeers.local_label` to Desktop & Boot TUI Nearby screens, wired `ReachabilityConfig.mdns_enabled` into `plasmd serve --no-mdns`, and hardened `phase-console-tui.sh` local-mode consent + brightened EFI header subtitle.
- **Tri-Model Audit & QA (`ae9d472`):** Cross-reviewed across Codex, Claude, and AGY; all findings fixed and verified (`830/830` `lucidd`, `43/43` `web_gateway`, `86/86` `phase-net`, `11/11` `discover_dht_loopback`, `221/221` Tauri, `259/259` Desktop frontend, `10/10` `tui-smoke.sh`, `22/22` `smoke-verify.sh`, `clippy -D warnings` + `cargo fmt --check` clean, 0-byte lockfile diffs).

### Phase Boot 2027 Wave & Bare-Metal Lenovo Wi-Fi Qualification (`180b62e` → `993e3d2`, 2026-12-14)

- **Task Record:** [261214_phase-boot-2027-wave.md](tasks/2026-12/261214_phase-boot-2027-wave.md)
- **Physical Bare-Metal Lenovo Wi-Fi Proof & Polish (`180b62e`):** Live-verified UEFI → Realtek `rtw89_8852be` Wi-Fi TUI → DHCP → automatic DHT → Ed25519 + SHA-256 → RAM `kexec` → Debian 13 → `lucidd 0.3.8 ● ONLINE` → Phase Node Console TUI on physical Lenovo hardware with 0 internal disk writes; shipped interactive UTC clock recovery, per-attempt `mktemp -d`, `0700` Wi-Fi credential scrub, live `/sys/block/*/stat` write counters, decoupled `SIGN_EPOCH`, and actionable macOS Full Disk Access guidance.
- **4-Lane Parallel Wave (`993e3d2`, `wave-phase-boot-2027`, Dual Cross-Model Codex ↔ Claude Audit, 0 CRITICAL, all 7 HIGH + 5 MEDIUM fixed in `870aa57`, 0 new crates):**
  - **Lane A (Trust & DHT):** Signed expiring `phase-dht-manifest-v1` DHT records (`sha256(pub)` publisher key IDs) + cold-start Kademlia re-publication, nonce-bound Ed25519 `GET /v1/time` (raw seed + RFC 8410 PKCS#8 PEM/DER, `0600`), `phase-discover` signed DHT + `--https-fallback`, `phase-verify` `phase-delegation-v1` + `--min-generation`, and `phase-fetch` 2-of-2 distinct-signer `--sync-time` + multi-mirror failover.
  - **Lane B (Internet USB & Mirrors):** Offline root + delegated Ed25519 signer (`boot/scripts/sign-release.py`), Internet-default USB seed builder (`usb-internet`) + optional Private Offline mode, PID 1 early RTC floor + Internet-only 2-of-2 signed UTC sync before HTTPS fetch + verified `/run/phase-boot-proof.json` handoff, and opt-in `--enable-boot-mirror` in `scripts/setup-cloud-relay.sh`.
  - **Lane C (Portable LUCID TUI):** Live [phase-console-tui.sh](../../boot/rootfs/usr/lib/phase/phase-console-tui.sh) reading verified `/run/phase-boot-proof.json` + `/sys/block/*/stat`, `[C]` streaming chat (Public Pool + Trusted Circle), `[J]` Join Trusted Circle (spoken code + Nearby 6-digit SAS, RAM-only Connected drop-in), opt-in `[A]` Trusted Circle WASM toggle (default OFF, AC/battery check, Public Pool forbidden), and hardened `[S]` shell gate (`unlock-shell` unless `phase.dev=1`), plus `phase.mode=private` Wi-Fi isolation.
  - **Lane D (Desktop Verified USB, UKI & Docs):** Desktop one-click HTTPS `"Download Latest Verified Boot Image"` (`usb_boot.rs`, `CreateBootUsbModal.svelte`) enforcing SHA-256 + root → `phase-delegation-v1` (`usb-image`, `stable`, `x86_64`) Ed25519 verification + macOS TCC preflight (fail-closed when `PHASE_BOOT_RELEASE_ED25519_PUBKEY` unset), reproducible Secure Boot UKI builder (`boot/scripts/build-uki.sh` + `make -C boot uki`), and refreshed `boot/docs/ARCHITECTURE.md`, `boot/docs/THREAT-MODEL.md`, and `memory-bank/releases/boot/M7_docs_secureboot.md`.
- **Next Operator Milestone:** Provision production offline root + delegated keys (`boot/scripts/sign-release.py init-root` / `delegate`), roll out `--enable-boot-mirror` to US East + EU Frankfurt relays (preserving both existing `identity.key`s), and supply `PHASE_BOOT_RELEASE_ED25519_PUBKEY` at the next Desktop release build.

### Phase Boot Step 3 — Live Dual-Arch EDK2 UEFI, Automatic DHT Discovery, `kexec` → Debian 13 & `lucidd` (`b88818c` → `f135408`, 2026-12-13)

- **Task Record:** [261213_phase-boot-step3-kexec-uefi-dht.md](tasks/2026-12/261213_phase-boot-step3-kexec-uefi-dht.md)
- **Live Dual-Arch `x86_64` & `ARM64` Proof:** Built in 2 parallel Glass-tab lanes (`wave-phase-boot-step3`) and dual cross-model audited (Codex ↔ Claude; 0 Critical, all 3 High + key Medium/Low findings remediated in `f135408`, `Cargo.lock` untouched, Contract A 100% preserved). Verified `Demo 1` (direct target), `Demo 2` (signed local provider → `kexec`), `Demo 3` (automatic Kademlia DHT discovery → `kexec`), `Demo 3 EDK2 UEFI` (real UEFI firmware → `systemd-boot` → seed → DHT discovery → Ed25519 + RTC check → SHA-256 fetch → `kexec` → new kernel `boot_id` → `41.73 MiB`/`37.32 MiB` read-only Debian 13 SquashFS + RAM overlay → `systemd` → unprivileged `lucidd 0.3.8` → local WASM `17 + 25 = 42, Receipt verified: true` + live LUCID Public Pool chat `answer=42, gateway_reported=receipt_verified` → **0 writes to the UEFI boot disk**), and `check-rtc` pre-2025 rejection (**279+ Rust tests**, **22/22** `boot/tests/smoke-verify.sh`, `clippy -D warnings`, `cargo fmt --check` green).
- **Bare-Metal GPT UEFI USB Builder, Cross-Platform Direct USB Burner & Web Chat Citation Fix (`ea9d1f9`):** Added `--usb` generic Debian 13 `amd64` kernel profile (`6.12.121+deb13-amd64`, `CONFIG_FB_EFI=y`, 32 resolved physical Ethernet/USB-HID/VirtIO modules), dynamic `LAB_HOST` manifest signing, rootless 129 MiB GPT + FAT32 `ef00` ESP image target (`make -C boot usb-lab`, live-verified under EDK2 UEFI → DHT → `kexec` → Debian 13 → `lucidd` with 0 writes), and safety-hardened macOS/Linux direct USB burner (`boot/scripts/write-usb.sh` / `make -C boot burn-usb` refusing internal/virtual/partition/non-GPT/`>2 TiB` disks with typed confirmation + post-write SHA-256 readback verification). Also fixed nested-bracket Web Chat citation links (`[[3]](https://...)`) in `web_gateway.html` (`markdownLink` + `plainLinkTarget`, strict O(N), **42/42** `web_gateway` tests).
- **Bare-Metal Lenovo USB Qualification — Wi-Fi TUI, RAM `kexec` Handoff, Thunderbolt/10GbE & Live Node Console TUI (`a8d399d` → `2e103e2`):** Fixed macOS bash 3.2 `write-usb.sh` escaping + sector-aligned readback (`a8d399d`), flipped bare-metal USB cmdline to `console=ttyS0,115200 console=tty0` (`f03658d`, live-verified on physical Lenovo UEFI hardware booting `Phase Boot v0.1.0-M3` to the LCD), expanded bare-metal kernel drivers to **94** resolved modules including Thunderbolt/USB4, 10GbE, and Realtek/Intel/MediaTek/Atheros Wi-Fi + pinned SHA-256 `non-free-firmware` blobs (`373c085`, `2e103e2`), added interactive RAM-only Seed Wi-Fi setup TUI (`boot/initramfs/scripts/net-wifi.sh`) with private `0600` concatenated-cpio RAM handoff across `kexec` (`boot/initramfs/init`, scrubbed post-association), and added the live Debian 13 Phase Node Console TUI on `tty1` (`boot/rootfs/usr/lib/phase/phase-console-tui.sh` + `phase-tui.service`, gated off under `phase.demo=1`, with `[W]` local WASM receipt verify, `[C]` live LUCID gateway test, `[N]` Wi-Fi switcher, `[L]` `lucidd` logs, `[S]` shell, `[R]`/`[P]`; **22/22** `smoke-verify.sh`, `44.49 MiB` SquashFS, `129 MiB` GPT UEFI `.img`).
- **Full Tavily Platform Integration — Web Chat `/extract` + `Verify` Advanced Search & Desktop One-Click MCP Preset (`342b074`):** Upgraded Web Chat Tavily BYOK (`web_gateway.rs`) with `ByokSearchConfig.deep` (`search_depth: "advanced"` + `max_results: 6` on `Verify`/fact-check turns) and SSRF-safe `POST https://api.tavily.com/extract` fallback for explicit HTTPS URLs that fail direct HTML fetch (public-IP resolution check on every target URL + DNS-pinned `api.tavily.com:443`, URL validation, bounded excerpts, zero BYOK key storage/leakage); added one-click **`+ Tavily MCP`** preset (`preset-tavily-mcp` → `https://mcp.tavily.com/mcp/`, Streamable HTTP with OAuth 2.1 / API key support exposing Search, Extract, Crawl, Map, Research) in Desktop `ToolsHubModal.svelte` (**19/19** unit + **42/42** integration `web_gateway` tests, **249/249** Desktop tests, `svelte-check` 0/0, `clippy -D warnings`, `Cargo.lock` untouched). Deployed live to US East (`chat.phasebased.net`) and EU Frankfurt (`eu.chat.phasebased.net`, both `identity.key`s preserved, `receipt_verified`).
- **Desktop Native `File → Create Boot Image…` Phase Boot USB Creator (`d2cac9c`):** Added native OS menu bar (`File → Create Boot Image…` `CmdOrCtrl+Shift+B`, `Settings…`, `Activity Monitor`, `Edit` shortcuts; global on macOS, main-window-only on Windows/Linux) + in-app menu entry, safe zero-dep Rust backend (`apps/lucid-desktop/src-tauri/src/usb_boot.rs`: Protective MBR + GPT CRC32 + EFI System Partition GUID validation, streaming `ring` SHA-256, pure-Rust macOS plist / Linux `lsblk` / Windows `Get-Disk` external-physical USB filtering, single-flight lock, typed short-ID confirmation, one-shot native OS elevation with in-helper TOCTOU size/type re-check and byte-exact SHA-256 readback + safe eject), and `CreateBootUsbModal.svelte` (**211/211** `src-tauri` tests, **251/251** Desktop frontend tests, `svelte-check` 0/0, `clippy -D warnings`, `Cargo.lock` untouched).
- **Circle Routing `:latest` Cache Fast-Path & Activity Monitor Polish (`efef2ce`):** Fixed `ModelRegistry::resolve_model_cid` (`crates/lucidd/src/registry/mod.rs`) to check both cached exact and cached `:latest` aliases before issuing a live DHT lookup (eliminating the ~4.5s `resolving` stall on repeat turns to `:latest`-tagged Trusted Circle models); renamed Trusted Circle delegation badges/cards from `Remote Peer` → `Circle Peer`, stopped animating `shard-rpc`/Local GPU edges during `resolving`, displayed `Routing` on unresolved rows, and surfaced clear `Circle Peer · Streaming/Verified/Error` hub labels in `MonitorWindow.svelte` & `monitorChart.ts` (**73/73** `registry` tests, **251/251** Desktop tests, `svelte-check` 0/0, `clippy -D warnings`).

### `v0.3.8` Stable Release: Full MCP `2026-07-28` Client Parity, Unified Tool Trust & Hot-Import Context Fix (`d827df8` → `cdb35b9`, 2026-12-13)

- **Hot-Import & Starter GGUF Context-Length Fix (`5fd4c2a`):** Exposed `ContentPlane::local_context_length()` (`content/mod.rs`) and wired it into `handle_control_provide` (`ollama/mod.rs`) and `starter_models.rs` so newly provided/downloaded models inherit the daemon's configured `--llama-ctx-size` immediately in `/v1/models` and `lucidd opencode` without a restart (**23/23** `content::tests`).
- **Signed Dual-Arch `v0.3.8` (`cdb35b9`):** `Release Bundles` (`49102417962`), `CI`, and `Website` all green; 6/6 Apple notarizations + 4/4 `Notarized Developer ID` staples across `aarch64` & `x86_64`, 12/12 assets + unified `SHA256SUMS.txt` published live (`https://github.com/msitarzewski/phase/releases/tag/v0.3.8`). Also verified live OpenCode `v2.5.1` (`lucidd opencode`), Open WebUI `v0.14.0` (`localhost:3031`), and live `qwen4-35b-a3b-uncensored-q4_k_m` (`receipt_verified`) in the Public Pool.

- **Unified Local + Trusted Circle Tool Approval Trust (`d827df8`):** Unified `"local" | "trusted-circle" | "trusted-circle-sharded"` in `decide_tool_policy` (`tools_hub.rs`) and `ChatPanel.svelte` so `Allow`, `Allow Chat`, `Always`, saved `always_allowed_tools`, and `auto_approve_safe_tools` work consistently across local and Trusted Circle chats (keeping browser navigation/script tools session-only and Public Pool 100% tool-free); added direct `Always allow without asking` toggles on **Web Search (DuckDuckGo)** and **Web Fetch** in `ToolsHubModal.svelte`.
- **Full MCP `2026-07-28` Client Parity (`4beda3f`, `1cdfc9d`, `be8146b`, `743e38a` — 3 parallel Glass-tab lanes + Agent Room `wave-mcp-2026-full-parity` + dual cross-model Codex↔Claude adversarial audit, 0 new crates):**
  - **Phase 1 — Remote MCP OAuth 2.1 (`mcp_oauth.rs`, `site/static/oauth/lucid-client.json`, `ToolsHubModal.svelte`):** RFC 9728 Protected Resource Metadata + RFC 8414/OIDC discovery, CIMD (`/oauth/lucid-client.json`) + RFC 7591 DCR fallback + optional user Client ID, PKCE `S256` + 256-bit `state`, RFC 9207 `iss` mix-up validation, RFC 8707 `resource` audience binding, native confirmation dialog showing authorization origin & scopes + issuer pinning, ephemeral `127.0.0.1` loopback callback, automatic `refresh_token` rotation, `0600` Rust-only token storage with origin-bound revocation & corrupt-store recovery, and Tor lockdown.
  - **Phase 2 — MCP Resources & Prompts (`mcp_extensions.rs`, `mcpContext.ts`, `ChatPanel.svelte`):** Paginated `resources/list`, `resources/templates/list`, `resources/read`, `prompts/list`, and `prompts/get` over `2026-07-28` `mcp_jsonrpc_exchange` (`Mcp-Method` + `Mcp-Name` mirroring, zero-tool server support, binary-blob refusal, Unicode smuggling/bidi stripping, terminal 401 propagation), composer MCP resource attachment chips (with RFC 6570 templates), and `/` prompt picker alongside Skills — strictly locked out of Public Pool chats, capability spillover, and Tor mode.
  - **Phase 3 — Interactive MRTR (`mcp_mrtr.rs`, `mcpElicitation.ts`, `ChatPanel.svelte`):** Advertises `elicitation` (form mode) and `roots` in `mcp_meta_envelope`; Rust-owned single-use `PendingMrtrStore` (5-min TTL, max 3 round-trips, bound to server/tool/arguments/approval/login generation, no 401 replay of interactive submissions), safe JSON Schema validator, `roots/list` limited strictly to OS-picker-approved `allowed_folders`, and inline **MCP Input Card** (`Submit` / `Decline` / `Cancel`) with sticky Stop/Continue privacy protection (**206/206** Rust tests, **249/249** Desktop frontend tests, `clippy -D warnings`, `rustfmt`, `svelte-check` 0/0, `vite build`, `scripts/build_site.py` green).

### `v0.3.7` Activity Monitor Charting, Cross-Model Fact-Check Verification, Mobile Web Chat & Sharded Provenance (`d890fb8` → `b66155d`, 2026-12-12 → 2026-12-13)

- **Activity Monitor Round-Trip Time Chart, Caller Attribution & Ambient Serving Pill (`b3203cf`):** Raised `MAX_RECENT_TELEMETRY_REQUESTS` (`crates/lucidd/src/ollama/mod.rs`) from `16` → `512`; added pure charting helper [`monitorChart.ts`](../../apps/lucid-desktop/src/lib/monitorChart.ts) + unit tests (`211/211` Desktop frontend, `svelte-check` 0/0); upgraded `MonitorWindow.svelte` with `Live`/`15m`/`1h`/`24h` windows, `Activity`/`tok/s`/`TTFT`/`Total` inline SVG chart, p50/p95 TTFT & avg tok/s strip, color-coded `Public Pool`/`Circle`/`Local`/`Warm` caller chips (replacing `"Routing"`), `Public Pool Client` Topology label, and hover detail; added 3s ambient telemetry poll + clickable `.footer-serving-chip` in `App.svelte` showing when the node or circle is actively serving traffic.
- **Verification Query Resolver, Evidence-Relevance Gate & Independent Cross-Model `Verify` Audit (`7431aee`, `1a06bcf`, `ff910e4`):** Added two-query verification resolver (`resolve_web_grounding_plan`: original user question + extracted named entities/years/quotes from prior assistant turn), `EvidenceRelevance` (`matched`/`weak`/`off_topic`) with bounded off-topic fallback retry, Brave `extra_snippets=true` + 900-char Brave/Tavily passages, anti-double-down `VERIFICATION_FOLLOWUP_PROMPT`, server-controlled `verify_claims: true` + `exclude_model` (`build_independent_audit_messages` breaking self-anchoring via `<candidate_answer>` + zero assistant turns + `AutoBalancer::select_and_acquire_with_exclusion`, `VERIFY_AUDIT_MAX_TOKENS = 1536`, concise max-5-bullet prompt without leaked internal tags), typographic HTML entity decoding (`&rsquo;`, `&mdash;`, `&ldquo;`, etc.), separated provenance dimensions (`Execution receipt`, `Web retrieval`, `Evidence match`, `Audit mode`) in drawer + Markdown export, and one-click **Verify** button next to `Listen` (fixed `AUTO_MODEL` sentinel → `"auto"` in `1a06bcf`; **18/18** unit + **41/41** integration `web_gateway` tests).
- **Mobile Web Chat Redesign, 5-Tab Settings Modal & Opt-In Gradium Phonon 31M Voice (`d890fb8`, `add7ede`, `0b9ee05`, `92ba484`):** Added animated Enhanced button + copilot tool summary chip + panel close buttons, viewport-edge transcript scrollbar, dedicated 5-tab Settings modal + opt-in on-device Gradium Phonon 31M TTS inside CSP-isolated `/enhanced-copilot`, mobile hamburger header (`<= 859px`) + slide-out sidebar, and simplified two-row composer with `#composer-opts-pop` popover (verified via headless Chrome CDP at `390×844` with zero horizontal overflow and zero overlap).
- **Desktop Sharded Coordinator Local Verification & Tool Provenance (`d49f2ee`):** Fixed `public_guard.rs` & `ollama/mod.rs` so locally coordinated `trusted-circle-sharded` runs emit `X-Lucid-Verification: local` (fail-closed to `unknown` on `Pending`/`Failed`); updated `chatClient.ts`, `ChatPanel.svelte`, and `chat_store.rs` to show `Local Coordinator` + honest scope note and persist/display `Tools: 0 called (N offered)` provenance summaries (**154/154** `src-tauri` tests, `clippy -D warnings` clean).
- **Signed Dual-Arch `v0.3.7` (`b66155d`) & Live US/EU Rollout:** `Release Bundles` (`49082547298`) and `Website` green; dual-arch macOS Apple Silicon + Intel bundles signed, Apple-notarized (6/6 submissions accepted), stapled (4/4 `Notarized Developer ID`), and published with unified `SHA256SUMS.txt` across 12/12 assets (`https://github.com/msitarzewski/phase/releases/tag/v0.3.7`); deployed SHA-256-verified `lucidd 0.3.7` (`f4173f57e0e4…`) to US East & EU Frankfurt (`identity.key` intact, strict CSP verified, live `verify_claims` smoke check `receipt_verified` + `matched` + zero leaked tags/entities).

### `v0.3.6` Four-Lane Parallel Wave & Live Release (`519852e` → `fd35745`, 2026-12-12)

- **Lane 1 — Opt-in Enhanced Web Chat (Local WebGPU Co-Pilot) & iOS Keyboard Polish (`web_gateway.rs`, `web_gateway.html`, `web_gateway_enhanced.html`, `tests/web_gateway.rs`):** Standard `/` keeps zero-WASM, first-party-only CSP (`+frame-src 'self'`); opting in mounts CSP-isolated `/enhanced-copilot` (`wasm-unsafe-eval`, pinned `web-llm@0.2.79` + HuggingFace/`*.hf.co`, `frame-ancestors 'self'`, `no-store`, `no-referrer`, strict `origin` + `event.source` `postMessage`, zero `innerHTML`). Delivers 3-tier local inference (Chrome Built-in AI → WebGPU `Qwen3 0.6B`/`Qwen2.5 0.5B`/`SmolLM2 360M` with `q4f32` fallback → deterministic rules), pre-send PII/secret redaction, multi-turn search triage + bounded `search_query` (`<= 240` chars), 100% local compaction, and `Try $agent` suggestions. Added `--vvh` `visualViewport` height locking + single-row scrolling composer bar + compact single-line `$agent` popover on `body.kbd-open` for iOS / iPhone Duo keyboards.
- **Lane 2 — APFS `clonefile` & Linux `--reflink=always` Zero-Copy Imports (`artifacts.rs`, `registry/mod.rs`):** `ArtifactStore::install_blob_from_path` (wired into `materialize_gguf`) uses `/bin/cp -c` on same-volume macOS APFS and `cp --reflink=always` on Linux with `#![deny(unsafe_code)]`, 0 new crates, symlink resolution, TOCTOU-safe SHA-256 verification on the cloned staging file, and seamless streaming fallback for cross-volume / non-APFS / Finder-locked (`chflags uchg`) files (**60/60** unit + 1 doctest).
- **Lane 3 — Intel Mac (`x86_64-apple-darwin`) Consumer-First Build, Dual-Arch Signing & Onboarding (`release.yml`, `sign-macos-release.sh`, `install-lucid.sh`, `lib.rs`, `OnboardingSheet.svelte`, `releases.html`):** Cross-compiled `x86_64` CLI + Desktop `.app.zip` / `_x64.dmg` on `macos-latest` (`contents: read`, `persist-credentials: false`), dual-arch Apple notarization + stapling (6 notarizations, 4 staples) with canonical DMG naming and post-upload digest checks, Rosetta-aware `/usr/sbin/sysctl` installer with pre-install staged arch/signature/smoke checks and backup/rollback swap, full 32-byte `mach_header_64` + bounded fat-slice validation in Desktop self-updater (**154/154** `src-tauri`, **204/204** Desktop frontend).
- **Lane 4 — Phase Boot Step 2 Hardening & Verification (`boot/**`, `phase_verify.rs`, `phase_fetch.rs`, `memory-bank/releases/boot/step2-qualification.md`):** Fixed all Step 1 critical audit defects (strict `phase.nowrite=true` / `private` no-write guarantee, removed `1.1.1.1` ping leaks, fail-closed signature + SHA-256 checks before `kexec`, `SOURCE_DATE_EPOCH` determinism), hardened `phase-verify` (`verify_strict`, `!is_weak`, `expires_at`, full outer-vs-signed binding, verified key `sha256:` fingerprint, `/etc/phase/not-before` + `--not-before` clock-floor replay defense) and `phase-fetch` (canonical `sha256:` normalization, safe bounds, HTTPS-default + explicit `--local-provider`, no redirects/proxies), preserved Contract A (`2/2`), verified **25/25** bin tests, **19/19** `boot/tests/smoke-verify.sh`, 6/6 Linux reproducible builds, and 4/4 real QEMU x86_64/arm64 direct+UEFI boots with byte-identical writable disks (live signed network kexec and physical hardware honestly marked open).
- **Cross-Model Adversarial Gate & Live Rollout:** Audited via dual cross-model Glass tabs (Codex ↔ Claude) + Agent Room (`wave-v036-webgpu-apfs-intel-boot2`); all High/Medium findings fixed and re-verified (`cargo fmt`/`clippy -D warnings` 0 warnings, `web_gateway` 39/39 + 13/13 lib, `Release Bundles` `49013467186`, `CI` `49013466347`, `Website` `49013466446` all green); deployed & live-verified on US East and EU Frankfurt.

### `v0.3.5` Smart Search Triage, Mobile `$agent` Polish & Desktop Storage Hygiene (`68b60a9` → `8785497`, 2026-12-12)

- **Smart Web Gateway Search Triage & Hybrid URL + Search (`crates/lucidd/src/web_gateway.rs`, `tests/web_gateway.rs`):** Added `resolve_web_grounding_prompt` (skips web lookups and preserves rate-limit tokens on pure in-thread rewrite/transform follow-ups; carries forward the prior substantive user turn on `"search again / try again"` retries; always grounds explicit URLs) and `should_also_search_with_urls` (runs hybrid web search alongside direct URL fetch when a prompt combines an explicit `https://` URL with a multi-keyword research question, while keeping simple URL summaries fetch-only).
- **Mobile / iPhone Duo Keyboard-Safe `$agent` Popover (`crates/lucidd/assets/web_gateway.html`):** Added `visualViewport`-aware `fitAgentPopoverHeight()` + CSS `dvh` height caps and `body.kbd-open` static footer hiding + `env(safe-area-inset-bottom)` padding so the specialist list stays inside compact/fold viewports above the iOS keyboard and never collides behind Safari's floating URL pill.
- **Desktop `Stop Providing` Fix, Safe Verified-Cache Purge & Token Hygiene (`artifacts.rs`, `ollama/mod.rs`, `lib.rs`, `api.ts`, `App.svelte`):** Fixed case-insensitive removal of MixedCase LM Studio models in `handle_control_provide`, added symlink-safe `ArtifactStore::remove_blob` + `purge_cached_model_artifacts` + Desktop **Remove from Cache** button (frees `artifacts/` without touching original LM Studio/Ollama files), and added 24h stale `control-*.token` pruning on Desktop launch (**35/35** `web_gateway`, **150/150** `src-tauri`, **204/204** Desktop frontend, `svelte-check` 0/0, strict `clippy -D warnings` clean).
- **Signed & Apple-Notarized `LUCID v0.3.5` (`8785497`) & Live US/EU Rollout:** `Release Bundles` (`48990337594`), `CI` (`48990337309`), and `Website` (`48990337421`) all green; macOS artifacts notarized + stapled (`10/10` assets + unified `SHA256SUMS.txt`); rolled out SHA-256-verified `lucidd 0.3.5` to US East & EU Frankfurt with both relays' `identity.key` preserved unchanged.

### `v0.3.4` Agency Agents `$typeahead` & Web Chat Auto-Compaction (`66d9903` → `0bd8372`, 2026-12-12)

- **Deterministic Snapshot & Squish Pipeline (`scripts/sync-agency-agents.py`):** Pinned `msitarzewski/agency-agents@dca2ec4dfad6` (MIT), distilling 283 agents across 18 divisions from `4.14 MB` raw markdown to `429 KB` (`~131 KB` gzipped, avg `1,080` chars / max `1,190` chars per prompt, 10 featured picks, strict boundary/prompt-injection lint, zero emojis) into byte-identical `crates/lucidd/assets/agency_agents.json` and `apps/lucid-desktop/src/lib/generated/agencyAgents.json` (verified offline via `--check`).
- **Web Gateway & Web Chat (`web_gateway.rs`, `web_gateway.html`):** Added `GET /api/gateway/agents` (metadata-only index, `~36 KB` gzipped, zero prompts sent to browsers), fail-closed `"agent": "<slug>"` server-side persona injection (`400` on unknown slugs), raised limits to `36` messages / `32,768` chars (`128 KiB` body), added server-controlled `"compact": true` turns (`COMPACT_SYSTEM_PROMPT`, `768` max tokens, strips client `system` roles), pure-DOM (`0 innerHTML`) `$` typeahead popover + persistent swappable chip (persisted in IndexedDB), and browser auto-compaction at ~80% with collapsible divider and automatic sliding-window fallback.
- **LUCID Desktop (`agencyAgents.ts`, `ChatPanel.svelte`, `agencyAgents.test.ts`):** Matching `$` typeahead popover, persistent composer chip, `$` tray picker, direct leading `$slug` send, working across Local, Trusted Circle, and Public Pool chats (**204/204** Desktop tests, `svelte-check` 0/0, `web_gateway` **34/34**).
- **Signed & Apple-Notarized `LUCID v0.3.4` (`0bd8372`) & Live US/EU Rollout:** `Release Bundles` (`48942791862`), `CI` (`48942791924`), and `Website` (`48942791882`) all green; macOS artifacts notarized + stapled (`10/10` assets + unified `SHA256SUMS.txt`); rolled out SHA-256-verified `lucidd 0.3.4` to US East & EU Frankfurt with both relays' `identity.key` preserved unchanged.

### `v0.3.3` Stable Release, Phase 2 Pairing & Dual-Model Trust Hardening (`439b1ae` → `fbd64ce`, 2026-12-11 → 2026-12-12)

- **Brain-Dead Joining & Sharing Phase 2 (`439b1ae`):**
  - **Nearby on Wi-Fi (mDNS) + 6-Digit SAS:** Bounded `/phase/pair/1.0.0` Noise stream (`16 KiB` cap, `65s` timeout, `8` global / `2` per-peer cap, drop-before-read when unarmed), 3-round commit-then-reveal nonce exchange preventing responder nonce grinding, strict `nearby_mdns_peers()` membership admission (fail-closed in Tor/`outbound_only`), opt-in 120s discoverability window, cryptographic PeerId fingerprint label (`LUCID · A1B2-C3D4`), and local responder `session_id` reuse over `EnrollmentStore` + `APPROVAL_DOMAIN`.
  - **Short Spoken Remote Codes (`742-coral-pine`):** Curated 1,024-word list, zero-secret signed DHT pointer, length-prefixed CPace over Ristretto255 (`curve25519-dalek`) with constant-time MAC confirmation, atomic 3-attempt burn, CLI (`lucidd invite --code`, `lucidd join <code>`), and Desktop Share/Join/SAS modal UX (**0 new crates in `Cargo.lock`**). QR code explicitly parked until a mobile client exists.
  - Extended `scripts/lucid-eval.py` with live multi-daemon `phase2-spoken-pake-burn-and-mutual` and `phase2-nearby-sas-mdns-mutual` checks.
- **Dual-Model Pre-`v0.3.3` Audit & Trust Hardening Wave (`2abe8a8`):**
  - Audited by **GPT-6.3-Astra (High)** + **Claude Opus 5.5 (4 subagents)** (0 CRITICAL findings); shipped all Tier 1–3 fixes across 25 files (0 new crates, `cargo audit` 0 vulnerabilities):
    - `phase-net` cancellation-safe live-relay frame reads; `lucidd` pairing `attempt_gen` retry guard + commit-before-ACK resilience; queue deadline-first select; canary RAII `ProbeGuard`; loopback unauthenticated `GET /api/lucid/challenge?nonce=…` HMAC-SHA256 readiness proof; strict `--mode consume-only` enforcement on `--web-gateway-listen`.
    - Web Gateway multilingual UTF-8 slice panic fix + unary-minus calculator fix (`-5 + 3 = -2`), `Content-Type: application/json` (`415`) + cross-site `Origin`/`Sec-Fetch-Site` (`403`) CSRF enforcement, `COOP`/`CORP`/`Permissions-Policy` headers, linear-time Markdown link/table parsers + external hostname display, and honest `site/pages/join.html` preview copy.
    - Desktop constant-time `/api/lucid/challenge` verification before bearer/prompt sends + 16 MiB body cap, honest Linux checksum copy + optional Ed25519 `SHA256SUMS.txt.sig` verifier + macOS/Windows strict downgrade guard, Rust-side single-use `ToolCallAuthority` binding `(request_id, call_id, tool_name, canonical_args_sha256)`, origin-bound `REDACTED_SECRET_SENTINEL`, dangerous loader env-var blocklist, mutex-serialized tool state, public-HTTP(S) browser MCP guard + no-`Always`, HTTPS-only remote HTTP MCP, `O_NOFOLLOW` `read_local_file`, Rust-side attachment Public Pool refusal, canonical JSON approval card with visible `\uXXXX` bidi escaping, pinned `chrome-devtools-mcp@1.16.0`, `sessionApprovedTools` cleared on `openThread`, and responder `sasAcceptMutual = false`.
- **Signed & Apple-Notarized `LUCID v0.3.3` & Live US/EU Gateway Rollout (`fbd64ce`):**
  - `Release Bundles` (`48928968786`), `CI` (`48928968440`), and `Website` (`48928968466`) all green; macOS artifacts Developer ID signed, Apple-notarized, and stapled via `scripts/sign-macos-release.sh`, unified `SHA256SUMS.txt` regenerated across all 9 bundles (10/10 assets published live).
  - Upgraded both US East (`https://chat.phasebased.net/`) and EU Frankfurt (`https://eu.chat.phasebased.net/`) `lucidd-web-gateway.service` binaries to SHA-256-verified `lucidd 0.3.3` with both cloud relays' `identity.key` verified byte-for-byte unchanged; verified live `COOP`/`CORP`/`Permissions-Policy`, `415`/`403` CSRF, linear parsers, multilingual UTF-8 + `-5 + 3 = -2` helper, and `bench-gateway.py --model auto` `100%` `receipt_verified` across both regions.
- **Next Active Roadmap Tracks:**
  1. **Pinned Keep-Warm (`pinned_cluster_models`) for Dedicated Mini-Farms & Always-Warm Public Pool Serving:**
     - Keep warm-only (`is_warm_cluster_instance`) as the safe default for daily drivers so strangers can never cold-load or evict active work.
     - Add explicit operator-configured `pinned_cluster_models` (CLI/config + Desktop pin toggle in Models / Cluster): auto-hydrates pinned sharded models across the Trusted Circle on boot / quorum-ready, exempts them from `idle_unload_timeout` (with automatic re-warm on helper rejoin), and keeps them continuously advertised to the Public Pool (when `public_donate_cluster_models` + helper consent are enabled) with zero cold-start TTFT and zero thrashing attack surface.
     - *Optional follow-on:* Dedicated Farm On-Demand (`allow_public_cluster_cold_load`, default-OFF) with minimum residency cooldown (e.g. 15–30 min) and single-flight admission so unattended multi-GPU mini-farms can serve multiple large models safely.
  2. **Phase Boot Step 4/5:** Physical USB hardware qualification (generic Debian kernels with USB drivers), production root-key provisioning, and signed DHT records / record filtering in `phase-net`.
  3. **Cross-Gateway Load & Hardening:** Optional cross-gateway 2-bit load heartbeat (`idle / busy / full` in public offers) for multi-gateway proactive coordination.
  4. **Cross-Platform & Verification Tracks:** Native Windows/Linux LUMEN ACL qualification; independent correctness-evidence validator seam; Linux ARM64 VM qualification; `help/install.html` Intel Mac section; optional Tor v3 `.onion` + `Onion-Location` gateway mirror (on hold per user); QR pairing code parked until mobile exists.

### `v0.3.2` Release, Phase 1 Brain-Dead Joining & Sharing, 4-Tier E2E Eval & Post-`v0.3.2` Polish (`299c2bd` → `69f2b6c`, 2026-12-11)

- **Brain-Dead Joining & Sharing Phase 1 (`299c2bd`):** Zero-knowledge `https://phasebased.net/join#<token>` universal links (`site/pages/join.html`, `#fragment`-only, `no-referrer`, zero `innerHTML`), backward-compatible signed `mutual: bool` 1-step Circle pairing with explicit joiner consent (`POST /api/lucid/invite/inspect`, `accept_mutual`), live inviter join confirmation (`recent_joins` + `invitation_id` strict matching in `a850637`), live 3-step joiner stepper, and unified 1-switch Sharing card (Private / Trusted Circle / Public Pool default-OFF).
- **Repeatable 4-Tier Real-Inference E2E Eval Suite (`41eba1f`):** Added executable `scripts/lucid-eval.py` covering `local` (14 checks), `cluster` (real 7.0 GB Gemma 4 30/70 Noise `/phase/shard-rpc/1.0.0` sharded inference), `windows` (Parallels Windows 11 cross-OS invite + Metal inference), and `web` (live US East & EU Frankfurt gateways) — **20/20 checks PASS**. Also persisted `chat_image_tool_enabled` (default `true`), fixed `Trusted Circle · Sharded · Local` provenance label, forwarded Gemma 4 `role: "tool"` `name`, and stripped/routed allowlisted ReAct tool echoes.
- **Signed & Apple-Notarized `LUCID v0.3.2` (`5709ffe`):** Release Bundles CI passed all platforms (Linux x86_64/ARM64, Apple Silicon macOS notarized + stapled, Microsoft Azure Artifact Signed Windows x86_64 CLI + Desktop), published 10/10 assets + unified `SHA256SUMS.txt`.
- **Post-`v0.3.2` Polish (`a850637` → `69f2b6c`):**
  - Strict `invitation_id` matching for open Share modal confirmations (`consumer.rs`, `api.ts`, `App.svelte`, `inviteFlow.test.ts`).
  - Persisted Desktop sidebar visibility, main window position (multi-monitor safe, Windows `-32000` filtered), and Activity Monitor visibility & geometry across `Cmd+Q` (`lib.rs`, `App.svelte`, `ChatPanel.svelte`).
  - Activity Monitor single-line header (`Topology`, `Cancel`, compact expand icon) & fixed local GPU SVG slice label (`MonitorWindow.svelte`).
  - Documented warm-only pooled cluster Public Pool sharing behavior (`is_warm_cluster_instance` in `worker_llama/mod.rs:1100-1121`) in Desktop `#cluster-donate-help`, `site/help/trusted-circle-sharding.md`, and `site/help/models-and-sharing.md`.

### `v0.3.1` Day-0 Onboarding, Web Gateway Hardening & Server-Side `Auto` Load Balancing (`417a171` → `c7e70e8`, 2026-12-10)

- **Task Record:** [261210_v031-onboarding-web-hardening-and-auto-lb.md](tasks/2026-12/261210_v031-onboarding-web-hardening-and-auto-lb.md)
- **`LUCID v0.3.1` Signed & Apple-Notarized (`417a171`):** Fixed clean-room stranger Public Pool catalog shadowing/DHT leaks (`handle_lucid_models`, `handle_tags`), redesigned Day-0 onboarding (`OnboardingSheet.svelte` + live fast-poll card + actionable refusals), fixed all 10 adversarial review findings, passed clean-room stranger E2E gate, and published signed/stapled `v0.3.1` (`SHA256SUMS.txt` across 9 assets).
- **12-Locale Web Gateways, Deterministic Helpers, Grounding & Firm-Ack BYOK (`5bf1c4d` → `331f382`):** Added Hindi & Marathi (12 locales), Lab-grouped humanized model menu, live queue/prep status, `.md` export, `2048`-token reply cap, always-on UTC clock + verified math/unit/calendar SSE chips + zero-leak browser `Local clock` chip, post-cutoff `<live_web_results>` grounding fix, and opt-in `localStorage` BYOK key persistence (unchecked by default) with personal-device reminder and required firm-ack checkbox.
- **Wave `public-pool-hardening-v0.3.2` (`c7e70e8`, Agent Room + 4 Glass Tabs, adversarially reviewed):**
  - Published `docs/RECEIPT-SPEC.md` (with real Rust+Python verified signed test vector), clickable 12-locale Receipt Provenance drawer (`web_gateway.html`, `0 innerHTML`, `129 keys × 12 locales`), and Desktop `ChatPanel.svelte` honest scope + sanitized Copy provenance JSON (GPU count only).
  - Implemented gateway-side `"model": "auto"` `AutoBalancer` (open-weight capability banding, leak-proof RAII `ModelLease`, decaying passive backpressure, idle `preferred_model` KV-cache stickiness, zero-spray anti-retry invariant, enriched terminal SSE stage timings `queue_wait_ms` / `ttft_ms` / `generation_ms` / `model`), 30-client churn stress test (`30/30` integration + `12/12` unit), and `scripts/bench-gateway.py` (`635` dry-run checks).
  - Published `docs/community-infrastructure.md`, added symlink-safe opt-in `--enable-web-gateway` to `scripts/setup-cloud-relay.sh`, synced `SECURITY.md`, `README.md`, `scripts/build_site.py`, and `site/help/`, and published `phasebased.net`.
- **Next Active Roadmap Tracks:**
  1. Cut signed/notarized `v0.3.2` Desktop release when ready (picking up the `ChatPanel.svelte` provenance drawer + any next Desktop polish).
  2. Optional cross-gateway 2-bit load heartbeat (`idle / busy / full` in public offers) for multi-gateway proactive coordination.
  3. Native Windows/Linux LUMEN ACL qualification; Phase Boot Step 2 Linux VM image rebuild; independent correctness-evidence validator seam; Linux ARM64 VM qualification; optional Tor v3 `.onion` + `Onion-Location` gateway mirror (on hold per user).

### `v0.3.0` Capability Mesh, Virtual Cluster Public Provider, Racksworth Bridge & Live Hosted Web Chat (`e0f3398` → `c346672`, 2026-12-09)

- **Canonical RFC:** [memory-bank/plans/v030-capability-mesh-and-racksworth-bridge.md](plans/v030-capability-mesh-and-racksworth-bridge.md)
- **Capability Mesh & Racksworth `"Share with LUCID"` Bridge (`80acc7f`):**
  - Built in 3 parallel frontier tracks (Codex, Claude Code, Gemini), cross-model adversarially audited across all tracks, and hardened (**1,066 automated tests passing, 0 failures**: `phase-protocol` + `lucidd` 833/833, Desktop Rust 114/114, Desktop frontend 94/94, `svelte-check` 0 errors, Racksworth bridge 25/25 on bundled CPython 3.12 `-I -B`, `swiftc -typecheck` 0 errors).
  - Live cross-Mac P2P proof verified: Local Mac's `LUCID.app` connected to live Racksworth bridge daemon (`engine/lucid_bridge.py --scope trusted_circle`) advertising 7 real installed capabilities (`audio.transcribe`, `audio.speak`, `image.generate` ×2, `document.ocr`, `mesh3d.generate`, `video.generate`), discovered over Noise P2P by the Apple Silicon iMac, and invoked `audio.speak` live (**221,228 bytes valid RIFF WAV**, exact SHA-256 match, `route=trusted-circle`, `verification=receipt-verified`, **2,824 ms**).
- **Virtual Cluster Public Provider (`public_donate_cluster_models`, `80acc7f`):**
  - Enforces dual consent (`public_cluster_work` signed bit on every helper's `CapacityOffer`) plus warm-instance admission (`is_warm_cluster_instance`) so strangers cannot trigger cold-load evictions.
  - Verified live end-to-end across Michael's 3-GPU Trusted Circle (`M5 Max` Metal + `M1 Max` Metal + `Ubuntu RTX 5060 Ti` CUDA): `qwen3.6-35b-a3b-q4_k_m` appeared in the Public Pool catalog and completed a live public HTTPS turn on `https://chat.phasebased.net` in **365 ms** with `receipt_verified`.
- **Live Hosted Stateless Web Chat Gateway (`https://chat.phasebased.net/`, `5feff9a` → `c346672`):**
  - Deployed as hardened `lucidd-web-gateway.service` on Cloud Relay A (`User=lucid`, `ProtectSystem=strict`, `ProtectHome=read-only`, `PrivateTmp=yes`, Caddy HTTPS with `flush_interval -1`, Relay A `identity.key` preserved unchanged).
  - **Live SSE Catalog Pub-Sub (`5feff9a`):** `GET /api/gateway/events` (bounded 128 subscribers, 5s diff push, 25s keepalive, 90s clean reconnect, 15s visible-tab fallback).
  - **Official Phase/LUCID Brand UX (`d4bd5f0`, `24b0fb9`):** Sparkle Crimson (`#e00000` / `#ff1a10`) on dark-first cool graphite/slate (`#111215` / `#191b1f`) with light/dark theme toggle, official retina 6-node peer-ring + crimson sparkle PNG icons (`/assets/icon-dark.png`, `/assets/icon-light.png`, `/favicon.png`), red `Get LUCID` CTA, `Cluster Verified` & `Ed25519 Receipt Verified` shield emblems, composer-integrated model menu, icon-only square-pen New Chat, opt-in browser **IndexedDB** local chat history (default OFF, instant wipe when toggled off), bottom-pinned `100dvh` composer with smart auto-scroll, and zero-`innerHTML` pure-DOM Markdown + collapsible `<think>` renderer (strict SHA-256 CSP).
  - **SSRF-Hardened Gateway `web_search` + `web_fetch` & Tab-Only BYOK Keys (`dbfd5bc`, `17c5412`, `8e22a69`, `c13c177`):** Opt-in 🌐 Web toggle keeping Public Pool providers 100% text-only; `https://` port 443 only, DNS-pinned `resolve_to_addrs`, manual hop-by-hop redirect re-validation (max 3), full private/metadata/IPv6 blocklist, `<untrusted_web_context>` prompt-injection fence anchored to the latest user turn + UTC date, independent per-IP web rate limits (burst 3, 5/min) & concurrency cap (4), explicit URL fetch-only priority, live TechCrunch/BBC/HN news fallback, ephemeral tab-only (`sessionStorage`) **Brave Search** & **Tavily** BYOK keys sent strictly on hop 0 to hardcoded API hosts (never stored, logged, redirected, or sent to peers), and crimson Error Card with safe specific diagnostics + one-click `Retry`.
  - **Critical Production Bug Fixes Caught Live (`7d73705`, `c346672`):** Fixed mid-stream `### ` heading infinite loop in `renderMarkdownBlocks` with a mathematically-terminating progress invariant, and fixed the 1-bit `CanaryProbe::seed` overflow bug (`public_guard.rs:585` vs `worker_llama::MAX_SEED = i32::MAX`) that had caused 50% of cold-start canary probes to fail in 0 ms — verified **100% attempt-#1 cold-start canary pass** on all live models (`deepseek-v4.1` 2.16s, `qwen3.8-iq3xxs` 4.01s, both `receipt_verified`).
- **Phase B4 — Ephemeral Public-Pool Transport Swarm (`d5faf86` → `b0bf225` → `b0f1d0c`, 3-model audited):** Dedicated outbound-only in-memory `libp2p` swarm (`NodeIdentity::generate()`) for persistent Desktop/daemon nodes handling all Public Pool discovery, canary probes, chat, and public capability invocations — zero persistent `PeerId` leakage, zero disk writes/listeners/DHT publication, self-PeerId exclusion, 30-min idle rotation (not reset by background catalog/preflight), start-before-stop `POST /api/lucid/public-identity/rotate` (5s rate limit), generation-fenced registry updates, non-blocking maintenance ticks, seeded post-rotation provider addresses, no persistent DHT `get_record` before public fallback, Tor/disabled atomic config rollback, and `public_ephemeral_active` boolean status (**916 passed, 0 failed**).
- **Unified Multimodal Chat Attachments (WAV/PDF) & Live Mesh Capabilities UX (`fd9dd09` → `48c20f3`, 3-model audited):** Magic-byte-validated (`RIFF....WAVE`, `%PDF-`) `.wav` & `.pdf` attachments in `ChatPanel.svelte` (25 MiB per-file / 64 MiB thread budget, post-compaction byte release, thread-switch & generation-guarded ingestion, strict Public Pool privacy lock on attachment-bearing threads, 4 MiB bounded `chat_store.rs` reads), compact live `Mesh · N capabilities` pill & popover (allowlisted remote provenance, paused on Public Pool, hidden in Tor mode), and `Ephemeral transport active · PeerId isolated` Settings pill (**129 frontend + 116 Desktop Rust tests passing, 0 failures**).
- **Dual-Region EU Web Chat Gateway Mirror (`https://eu.chat.phasebased.net/`):** Deployed hardened `lucidd-web-gateway.service` (`PrivateTmp=true`, `ProtectSystem=strict`, `ProtectHome=read-only`, `MemoryMax=512M`) + Caddy v2.11.9 HTTP/2+HTTP/3 auto-TLS on Cloud Relay B (`fra1`, Relay B `identity.key` preserved unchanged), with Porkbun DNS A record and US East / EU Frankfurt gateway footer switcher.
- **Next Active Roadmap Tracks:**
  1. **Post-`v0.3.0` Cross-Platform & Verification Tracks:** Native Windows/Linux LUMEN ACL qualification; Phase Boot Step 2 Linux VM image rebuild; independent correctness-evidence validator seam; Linux ARM64 VM qualification; optional privacy-preserving opt-in provider contribution ledger (strictly OFF by default, deferred until design feels right).

### 3-Wave Public Access & Open Compute Network Implementation Merged (`fd34cd1`, 2026-12-08)

- **Canonical Plan & Task Record:** [memory-bank/plans/public-access-and-open-network-plan.md](plans/public-access-and-open-network-plan.md) | [261208_public-access-3waves.md](tasks/2026-12/261208_public-access-3waves.md)
- **Wave 1 (Complete on `main`):** Curated one-click SHA-256-verified Starter Text & Vision GGUF downloads (`crates/lucidd/src/starter_models.rs`), live progress/cancel, advisory `.tmp` locks held through rename, serialized startup hydration + post-import pinned CID verification, empty-welcome recommendation card, `Models → Text` starter downloads, and fixed `OnboardingSheet.svelte:282` copy.
- **Wave 2 B1–B3 (Complete on `main`, default-OFF):** Independent `public_consume_enabled` & `public_donate_enabled` flags, strict `Local > TrustedCircle > PublicPool` slot preemption (`acquire_preempting_public`), whole-model text-only isolation, separate `public_replay_cache`, namespace-isolated rendezvous quotas (`phase-lucid-public-v1`), persisted `Quarantined` reputation + backoff, immutable `RouteVia::PublicPool` binding, CID-keyed canary qualification with live-stream integrity revocation, Desktop `X-Lucid-No-Public-Fallback` private-chat guard, stripped public-safe system prompts, tool lockdown, and honest Route/Verification badges.
- **Wave 3 (Complete on `main`):** Stateless Web Chat Gateway (`--web-gateway-listen`, requiring `--mode consume-only --ephemeral-identity` with `0700` temp sidecars), strict SHA-256 hash-locked CSP, global (256) & per-IP (8) connection caps, 10s header/body timeouts, idle LRU rate-limit eviction, 5s `/health` & `/models` cache, and clean fail-closed upstream sanitization.
- **Speed/Ping Elevation & Pooled GPU Leader Graphic (Complete on `main`):** Passive `libp2p::ping` RTT + path (`Direct > DCUtR > Relayed`) and client-observed `token_chunks` throughput EWMA folded into a pure total-order `CandidateRankKey` (reputation score band always outranks load/speed), plus PII-free `public_pool_network_stats` (conservative Sybil-capped pooled GPU memory derived from verified starter CIDs / parameter scale, max 128 GiB/peer, 3-provider privacy floor for aggregate RTT/tok/s) rendered in the persistent `#pool-pulse` banner and Desktop Settings → General.
- **Multi-Region Dual-Relay Live (`fra1` + `nyc3`, 2026-12-09):** Provisioned hardened **Relay B** (`phase-relay-fra1`, Frankfurt EU, `s-1vcpu-1gb`, Ubuntu 24.04, `User=lucid`, `ufw` locked to `22/tcp` + `4001/tcp+udp`, `24.9 MiB` RAM), added its pinned `TXT` record to `bootstrap.phasebased.net` via Porkbun v3 API (verified `2` `TXT` records across Porkbun NS, `1.1.1.1`, and `8.8.8.8`), and passed live transatlantic Circuit Relay v2 reservation (**260 ms**) + dead-primary → Frankfurt automatic failover (**253 ms**). Public site (`https://phasebased.net/`) refreshed and deployed at `1ad5ddd`.
- **`v0.2.0` Stable Release, 7-Host Rollout & Security Governance (2026-12-09):**
  1. **Signed & Notarized `v0.2.0` Published (`6fc0ffd`):** Release Bundles CI (`48244884418`) passed 10/10 jobs; macOS artifacts signed, Apple-notarized, and stapled via `scripts/sign-macos-release.sh` (using validated Keychain profile `lucid-notary` + non-secret `~/.config/lucid/signing.env`); unified `SHA256SUMS.txt` regenerated across all 9 archives/installers; published live at `https://github.com/msitarzewski/phase/releases/tag/v0.2.0`.
  2. **7 / 7 Online Fleet Rollout Verified:** Upgraded and SHA-256-verified exact `v0.2.0` binaries across 3 Apple Silicon Macs (Gatekeeper `Notarized Developer ID`), Ubuntu Desktop (RTX 5060 Ti), Ubuntu MacBook Pro, Cloud Relay A (`nyc3`), and Cloud Relay B (`fra1`) with both relay `identity.key` hashes preserved unchanged and live AutoNAT/direct peer connections confirmed.
  3. **Security Transparency & Intake:** Enabled GitHub Private Vulnerability Reporting on `msitarzewski/phase`, added root `SECURITY.md` (threat model, honest multi-model adversarial review record, no-bounty open-source policy, 72h triage/escalation path, verify-it-yourself commands), `.github/ISSUE_TEMPLATE/{config.yml,bug_report.yml,feature_request.yml}`, and flipped `phasebased.net` + `README.md` to `v0.2.0` stable with copy-paste Public Community Pool & Web Chat Gateway + Caddy HTTPS guides.
- **Next Active Roadmap Tracks:**
  1. **Phase B4 (Before Public Pool Default-ON Promotion):** Dedicated second per-session ephemeral libp2p transport swarm on Desktop nodes that simultaneously host a persistent Trusted Circle identity, plus hostile-testnet soak/canary/load qualification.
  2. **Post-`v0.2.0` Cross-Platform Tracks:** Native Windows/Linux LUMEN ACL qualification, Phase Boot Step 2 Linux VM image rebuild, independent correctness-evidence validator seam, and Linux ARM64 VM qualification.

### `v0.2.0` Phase A Hardening, Live 3-Machine Qualification, Curated LUMEN Downloads & 9-Job E2E (`c998833` → `8748f16`, 2026-12-07 → 2026-12-08)

- **Dual-Validated Security & Release Hardening (`c998833`, `8757081`):** Unanimous `PASS` from Codex GPT-6.2-Astra and Claude Opus 5.5 across updater Team ID pinning (`=identifier ... 7JQGQ7CRH8`), Mach-O host check, `/releases/latest` stable channel filtering, live `auto_providing_config` inbound relay gating, `lock_dht_publish_disabled()`, `/api/lucid/pull` Trusted Circle anchoring, fail-closed peer revocation, `NodeConfigStore::lock_mutations()` atomic config/policy updates, `ggml-rpc-server -c` removal + isolated `slice-cache-v2` with RAII temp cleanup, `RLIMIT_CORE = 0`, bundled AGPL-3.0 + Apache-2.0 licenses, and draft-until-signed release CI.
- **Curated One-Click LUMEN Image Models & Unified `Models` Modal (`1c817ca`, `8748f16`):** Pinned ungated HuggingFace catalog (`flux3-klein`, `qwen-image-2.1-turbo`, `sd15`) with exact sizes & SHA-256 digests, HTTPS origin/redirect pinning, live progress + cancel, GGUF v2/v3 + SafeTensors validation, and managed file cleanup on remove; unified `Models` modal (`Text | Images`), Settings scroll-to-top + auto-save sliders, `Verified` runtime badge, unlocked chat image toggle, and working menubar popover `Settings…`.
- **Live Physical Evidence:** Verified `8757081` across all 3 real GPU hosts (Mac M5 Max, Mac M1 Max, Ubuntu Desktop RTX 5060 Ti — `433` `slice-cache-v2` dedup hits saving `16.0 GiB`) and verified all 9 workload types live on `8748f16` (peer relay, 12B & 35B sharded text, local-only fail-closed 503, all 3 LUMEN models txt2img, `flux3-klein` img2img reference edit, and multimodal Vision). See [task record](tasks/2026-12/261208_v020-hardening-lumen-curated-downloads-and-e2e.md).

### Four-lane integration: Chat Context Management, LUMEN Managed `sd-cli`, PLASM Trusted Circle & Phase Boot Step 1 (`79af763`, 2026-12-06)

- Merged all 4 independently security-audited branches (**4/4 `PASS — MERGE`**) into `main` at `79af763`: Desktop Chat context management + `1K–16K` local reply limits (`8192` strict remote peer cap), compile-time SHA-256-pinned LUMEN `sd-cli` distribution (3 distributions / 70 member digests, Windows & Tor fail-closed), default-deny PLASM Trusted Circle remote WASM sharing (**verified 7/7 live across two physical Macs** via `scripts/plasm-circle-two-host.sh`), and Phase Boot Step 1 renewal + daemon consolidation inventories.
- Combined QA: **1,137 Rust tests passed (0 failed, 9 pre-existing ignored)**, **38/38** frontend tests, `svelte-check` 0 errors/warnings, `check-managed-runtimes.py --verify-local` PASS. Website live at `https://phasebased.net/` (`phasebased.com` 301 redirect). See [task record](tasks/2026-12/261206_four-lane-context-lumen-plasm-boot.md).

### Phase Boot renewal and compute consolidation (2026-12-06)

**Safe. Open. Global compute.** Preserve Phase Boot as a dedicated portable privacy-focused product in the monorepo, with its own roadmap and release/hardware/security qualification. Its original November 2025 boot/provider functionality and PHP/boot compatibility remain protected. The existing managed `lucidd` engine is the primary operational path; preserve workload libraries and migrate redundant standalone compute-serving entry points only after parity. Keep the LUCID public distribution track moving independently. See [accepted decision](decisions.md#2026-12-06-safe-open-global-compute-and-phase-boot-renewal) and [Boot roadmap](releases/boot/README.md#december-2026-renewal-roadmap). No Boot renewal implementation or release is claimed yet.


### LUMEN + PLASM development integration (2026-12-06)

`main` at `7e3547a` now includes first-party LUMEN image generation and separate local-only PLASM numerical compute. Physical two-Mac LUMEN generation (1024×1024, 31+1 blocks, 255.445 s), opt-in/refusal/revocation/re-enable recovery, and local WASM receipt parity passed. Integration QA passed 1,064 Rust tests (eight pre-existing ignored), with clean formatting, Clippy, Svelte checks and build. Development integration is approved; public release, signed runtime distribution, cross-platform and privacy-mode qualification, and Trusted Circle PLASM participation remain open. Providing capacity is always opt-in; consuming capacity does not imply volunteering the device. See [decision](decisions.md#2026-12-06-multi-workload-engine-integration-opt-in-provision-and-staged-public-distribution) and [task evidence](tasks/2026-12/README.md#2026-12-06-lumen-and-plasm-development-integration-and-physical-qualification).


### 81 GB 3-GPU DeepSeek-V4-Flash Milestone, Pool-Aware Desktop, & Idle Unload (2026-12-01, `7b0f59a`)

- **Run #16 Milestone ([task record](tasks/2026-12/261201_three-gpu-deepseek-pool-sharding-and-hig.md), [fleet report](releases/lucid-v0.2/fleet-progress-report.md#run-16--2026-12-01-7b0f59a-first-live-81-gb-deepseek-v4-flash0731-across-3-heterogeneous-gpus))**: Sharded one **`80.76 GiB` `deepseek-v4-flash:0731`** model that exceeds any single node's safe budget across **3 GPUs spanning macOS + Linux and Apple Metal + NVIDIA CUDA 12.8** (`121.5 GiB` pool, `27/27` slices via automatic Discrete Slice Quorum) with zero SSH tunnels and zero manual split flags — achieving **`94.5 MiB/s`** wired CUDA weight transfer, **`2.33 s` warm TTFT / `8.2 tok/s`**, and two live-verified **`600s` automatic idle unloads**.
- **Pool-Aware Experience & Apple HIG**: Live GPU Pool Bar, `Fits in pool` filter, `Local First | Spread Across GPUs`, `Pause GPU slicing on cellular/relayed` roaming guard, single-source-of-truth quorum fit across Models/Cluster/Chat, Light/Dark/System theming, zero emojis (outline SVGs), rounded transparent menubar popover, native `TitleBarStyle::Transparent` Activity Monitor with centered `Flow | Metrics`, sticky modal headers (`X`) / footers / `Esc`, inline Join errors, and flush edge-to-edge Chat sheet.
- **Root-Cause Fixes Landed**: Two-tier memory budget ceiling (`effective_helper_budget_with_ceiling`), `watch_idle_models()` 10-min auto-unload, buffered `256 KiB` GGUF header parser (`~565 ms` `/api/lucid/models`, `0.0%` idle CPU), `TCP_NODELAY` + `256 KiB` shard-RPC splice buffers, `900s` sharded load timeout (`20m` Chat timeout), and specific helper/local GPU OOM + load-timeout Chat diagnostics.

The immediate focus continues executing the [physical fleet soup-to-nuts test plan](releases/lucid-v0.2/intended-stream-vertical-slice.md#soup-to-nuts-physical-fleet-test-plan--2026-11-22) across the active fleet using installable GitHub Release bundles (`.github/workflows/release.yml`, `scripts/install-lucid.sh`, `scripts/fleet-install.sh`) and gitignored local config (`.phase-fleet.local.env`) to convert implemented v0.2 code into release acceptance evidence without weakening the tracker. The authoritative state and evidence links are in `releases/lucid-v0.2/README.md`; LUMEN now has a merged first-party engine integration; its separately qualified product/API release remains tracked under `releases/lumen/`.

### Workspace/runtime efficiency & physical fleet readiness (2026-11-22)

- Completed the workspace, build/CI, and runtime efficiency pass ([261122 task record](tasks/2026-11/261122_workspace-and-runtime-efficiency.md)): reclaimed ~140 GB net of stale build/cross-target/boot/validation blob bloat, removed committed v0.1.0 binaries under `dist/`, unified `[workspace.dependencies]` (eliminating duplicate `tower 0.4`, `tower-http 0.5`, and `native-tls`), extracted `crates/lucidd/src/backend_io.rs`, added lock-free `DashMap` warm-hit fast path in `LlamaCppWorker::ensure_loaded`, shared `wasmtime::Engine`/module cache + `StoreLimits` in `plasm`, zero-clone `CompiledPolicy` + reusable `sysinfo::Components` in `PolicyEngine`, `O(n)` log sanitization + async `tokio::fs::metadata` in `ollama`, `hex::encode` in `ModelCid::to_hex`, zero-clone canonical JSON sorting, concurrent `async let` + event-driven shutdown + background polling backoff in `apps/lucid-macos`, and split 7 oversized Rust modules into `<mod>/mod.rs` + `<mod>/tests.rs`.
- Added installable release packaging & fleet automation: `.github/workflows/release.yml` (Linux x86_64/ARM64 tarballs + macOS Apple Silicon CLI tarball + `LUCID.app` zip + `SHA256SUMS.txt`), `scripts/install-lucid.sh`, `scripts/fleet-install.sh`, and `.phase-fleet.env.example` (gitignored `.phase-fleet.local.env`). Scrubbed all private hostnames, SSH aliases, usernames, and real IPs from repository documentation.
- **Active physical test fleet (Cloud Relay is the sole host with a direct static external IPv4; all others sit behind NAT; existing web ingress is `Cloud Relay (Caddy) → Tailscale → Ubuntu Desktop (Caddy)` and must remain untouched):**
  - **Cloud Relay** (DigitalOcean Ubuntu x86_64) — sole direct static public IPv4 host: infrastructure relay/bootstrap (`--mode infrastructure`, direct public TCP `4001`, separate from Caddy `80/443`).
  - **Ubuntu Desktop (5060ti 16GB, 32GB RAM)** — Ubuntu 26.04 LTS x86_64 (behind home NAT; runs Caddy for existing web origins behind Cloud Relay via Tailscale): CUDA Contributor #1 + Content Provider #1 (`--worker llama-cpp --serve-model-content`, loopback-only HTTP `:11435` never exposed via Caddy), invitation issuer.
  - **Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM)** — Ubuntu 26.04 LTS x86_64 (behind home NAT): Linux x86_64 qualification host (`scripts/phase-validate.sh linux`) + Content Provider #2 (`--serve-model-content`).
  - **Mac M1 Max (32GB RAM)** — macOS 27.x (Apple Silicon, behind home NAT): Apple Silicon Contributor #2 (`llama-cpp` Metal + real `--worker mlx`).
  - **Mac M5 Max (128GB RAM)** — macOS 27.3 b2 (Apple Silicon, daily driver on cellular hotspot): clean consumer running installed `LUCID.app` (`--mode consume-only --outbound-only`) + CLI pull/resume/DCUtR tests, plus macOS QA lead and Ubuntu ARM64 VM host for `PHASE_LINUX_AARCH64_EVIDENCE`.

### CI security and test reliability refresh (2026-11-09)

The owner approved updating dependencies and repairing CI after the new branch runs failed. The repair at `313565e` updates compatible dependency families, scopes audit check-write permission to the advisory job, fixes the relay timeout test's valid peer-failure outcome, and isolates macOS fixture processes after captured socket-inheritance failures. Final local qualification passes 460 tests / 2 ignored, formatting, strict Clippy, actionlint, dependency audit and cargo-deny; there are zero reported vulnerabilities or yanked packages under the existing policy, with four transitive unmaintained warnings retained. The relay test passed 40 repeats and the backend suite passed 16 repeats. See [the dated qualification record](progress.md#ci-security-and-test-reliability-refresh-2026-11-09) for source/evidence details. This supersedes the November 7 local test-investigation blocker; public-network and release-acceptance gates remain open.

### Competitive and operational reassessment — 2026-11-07

- The [current competitive review](research/2026-06-21-ai-sovereignty-and-local-inference-ecosystem.md#competitive-reassessment--2026-11-07) identifies OpenHydra as a direct inference-network peer and KwaaiNet as a close nonprofit/technical peer. Petals, exo, AI Horde, Hyperspace, Cocoon and the Public AI utility cover other parts of the intended end state. The category is not empty; differentiation must rest on demonstrated protocol, governance and evidence guarantees.
- Both READMEs now distinguish shipped v0.1/v0.1.1, implemented-but-unreleased v0.2, and open acceptance gates. Mission copy no longer treats signatures as proof of model execution or onion routing as serving-operator confidentiality. Historical June provider/political/model-ranking claims remain clearly marked as unvalidated history, not current positioning evidence.
- The existing [trust milestone](releases/lucid-v0.2/reputation-and-redundant-verification.md#method-comparison--2026-11-07) now compares TOPLOC, redundant replay, log-probability challenges and TEE assumptions, with an experiment/go-no-go record. No new validator or correctness guarantee is claimed.
- Read-only host preflight found Cloud Relay reachable but without a Phase service/toolchain or TCP 4001 ingress; historical historical Apple Silicon host timed out; Ubuntu Desktop (5060ti 16GB, 32GB RAM) is now a reachable NVIDIA/Linux contributor candidate without Phase/llama-server tooling. Reconfirm the physical/NAT topology rather than assuming the August M1 assignment still holds. The [operator runbook](releases/lucid-v0.2/intended-stream-vertical-slice.md#operator-runbook--2026-11-07) records prerequisites and concrete actor commands.
- Fresh QA is separate from August's passing checkpoint. Initial failures are retained at `target/phase-validation/20261107T182908Z-24926/`. Internal HTTP error boxing and narrow annotations for async_trait-generated attributes resolve Rust 1.99 strict-Clippy diagnostics; the existing test allocator now probes whole disjoint ranges below standard ephemeral ports. A full workspace run passed 460 tests / 2 ignored, formatting and strict Clippy at `target/phase-validation/20261107T184728Z-43089/`.
- Repeated backend suites still expose an intermittent subprocess startup bind failure (diagnostics report `Address already in use`), including after several successful runs. Fixture stderr can now be retained with `PHASE_TEST_DIAGNOSTICS_DIR`; the six-run diagnostic campaign passed five times and failed once. This remains an open QA issue; the required retry/time-budget extension was requested before further investigation or public-host setup. One full green run is not a waiver for the repeated failure.
- The real installed llama-server 0.8.0/build 11960 and 6,975,879,008-byte Gemma GGUF passed the existing explicit hardware smoke separately. This is local backend evidence only; no public-network, multi-GB pull/resume, MLX or independent-validator gate is promoted.

```
crates/
├── phase-identity/         # Ed25519 persistent identity (substrate)
├── phase-net/              # libp2p / Kademlia / mDNS / Noise+QUIC (substrate)
├── phase-manifest/         # SignedManifest<T> (substrate)
├── phase-receipt/          # SignedReceipt<T> (substrate)
├── phase-protocol/         # Worker trait + JobSpec / JobStream (substrate)
├── phase-artifact-server/  # Content-addressed HTTP server (substrate)
├── plasm/                  # WasmtimeWorker — reference WASM Phase node
└── lucidd/                 # LUCID daemon — inference Phase node (in progress)
```

### Verification and scale sequencing — 2026-08-24

- Existing receipt verification binds signer, dispatched job, serving PeerId, chunk sequence/count, and delivered output commitment. That is attributable transcript integrity, not proof that the peer executed the claimed model/backend correctly (`crates/lucidd/src/router.rs:1550-1678`).
- The next trust upgrade is a bounded, versioned, workload-specific evidence seam: serving backends generate exact-bound opaque evidence; independently selected LUCID validators interpret it and sign explicit empirical/probabilistic trust labels. The generic Phase stream may carry and commit the bytes without learning inference semantics.
- Before `ShardWorker`, benchmark heterogeneous peers executing complete exact-CID jobs independently. Reuse router eligibility, `ModelCapabilities`, verified content pull, worker lifecycle, commitments, and receipts; measure aggregate throughput, latency, content fan-out, validator overhead, fairness, and failure recovery.
- ShardWorker advances only if that baseline leaves a concrete workload requirement unmet and the partial-compute verification ADR passes. Open authorization is no longer tied to sharding; its gate is correctness evidence plus public-load, amplification, Sybil, abuse, and network qualification.

---

## LUCID v0.2 approved implementation checkpoint (2026-08-09)

- **Content Plane**: content-derived GGUF CIDs, canonical MLX bundle roots, signed alias/provider records, durable rollback protection, bounded resumable transfer, verification-before-commit, catalog restore, and real `/api/pull` coordination are implemented. Real multi-gigabyte physical transfer/resume remains.
- **Live Relay Plane**: v2 ordered substreams, cancellation, terminal receipts, shared v1/v2 admission/replay gates, backpressure, and strict frame/lifecycle validation are implemented. Linux qualification found and fixed the negotiation-vs-idle timing bug.
- **Reachability**: explicit peer/infrastructure roles, relay server/client, AutoNAT, rendezvous client/optional-server surfaces, DCUtR, path observation, and exact relay-loopback tests are implemented. The production daemon deliberately keeps the public rendezvous server disabled until global/per-peer/per-namespace quotas exist (`crates/lucidd/src/main.rs:756-765`). Real consumer NAT/DCUtR remains.
- **Trust**: privacy-minimal local evidence, decay/confidence/cold-start assessment, operator precedence, truthful outcome taxonomy, and bounded deterministic redundancy are implemented. Receipts prove transcript integrity; the correctness-evidence/independent-validator seam remains unimplemented, and no global-truth or partial-compute claim is made.
- **MLX**: a pinned-bundle loopback subprocess adapter reuses the shared Worker/router/API/receipt path and fails closed on unsupported platforms or mutable runtime/content. Real Apple Silicon model acceptance remains.
- **Qualification**: macOS ARM64 460 passed / 2 ignored; Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) Linux x86_64 450 passed / 2 ignored plus all-target release and strict Clippy; live isolated HTTP generate/stream/embed passed; zero vulnerabilities. Evidence: `target/phase-validation/linux-x86_64-ubuntu/1356ef6520ce7ad7dab6369ed40e50cd7507bfff570df87f1881db41fbb7d847/20260809T183940Z-634076/`.
- **Production safety**: Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) qualification used separate fingerprinted source/evidence and transient units. The standing relay stayed on PID `106521`, zero restarts, and its existing ports/config/Caddy were untouched.
- **Next executable gate**: finish the Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) backup/Ubuntu 26.04 LTS upgrade and post-upgrade audit, provision the independent public foundation node, enroll Mac M1 Max (32GB RAM) as the Apple Silicon contributor candidate, then run the physical consumer/contributor/relay intended stream. Independently rerun Linux ARM64 qualification and real MLX acceptance. Trust/scale research starts with the correctness-evidence contract and whole-model independent-job baseline; ShardWorker cannot begin until that baseline and its verification research/ADR are approved.

See `tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md`.

## Approved external test topology (2026-08-10)

- **Public foundation node**: provision a small DigitalOcean Ubuntu x86_64 host with a Reserved IPv4 and run `lucidd --mode infrastructure` locally. The recommended starting envelope is 1 vCPU, 2 GB RAM, and 50 GB disk; the Phase service remains capped at 1 GB and 200% CPU by `crates/lucidd/systemd/lucidd-relay.service:35-40`.
- **Traffic separation**: expose native Phase/libp2p TCP `4001` directly to the foundation `lucidd`. Terminate web TCP `80/443` in Caddy on the public host and proxy web origins to Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) over Tailscale, not to the DHCP-assigned Sonic public address. The LUCID HTTP API remains loopback-only; Ollama is never public.
- **Contributor**: historically assigned to a 16 GB Apple Silicon M1 iMac behind home NAT (superseded in Nov 2026 by the 32 GB Mac M1 Max contributor). Its Tailscale address is private operational data and is used for administration, not as proof of Phase relay reachability.
- **Requester**: the current Apple Silicon development machine on a physically different network is the consumer. Proton VPN/Tailscale may remain available for administration, but acceptance traffic must traverse the Phase public relay path rather than a Tailscale data path.
- **Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM)**: remains the existing foundation/HTTP origin during transition. A backup snapshot is in progress before its Ubuntu 26.04 LTS upgrade; it must pass SSH, Tailscale, Caddy, Docker/Ollama, `lucidd`, firewall, and TCP `4001` post-upgrade checks before re-entering the test matrix.
- **Acceptance truth**: the DigitalOcean plan supplies the missing independent public actor and stable ingress, but it does not complete the milestone until real pull/resume, relay-only inference, first-token timing, cancellation, receipt verification, DCUtR/fallback, and resource evidence are recorded.

---

## Phase Core COMPLETE (May 2026)

- [x] **M1**: Workspace scaffold — root Cargo.toml, eight crate skeletons, SPDX headers, empty `cargo build --workspace` green.
- [x] **M2**: Extract `phase-net` — libp2p upgraded to the current workspace 0.56 line, Kademlia + mDNS + Noise+QUIC, generic peer capabilities decoupled from WASM-specific fields.
- [x] **M3**: Extract `phase-identity` — persistent Ed25519 keypair on disk via `dirs` crate, fixes the ephemeral-key bug carried over from the November MVP.
- [x] **M4**: `phase-protocol` — `JobSpec` enum with `Wasm` and `Inference` variants, streaming `Worker` trait with `JobHandle` + `JobStream`, `DynWorker` object-safe shim.
- [x] **M5**: Extract `phase-manifest` + `phase-receipt` — generic `SignedManifest<T>` / `SignedReceipt<T>` envelopes, Ed25519 signing reused from `phase-identity`, commitment-accumulator chunk hashing for streamed results.
- [x] **M6**: Extract `phase-artifact-server` — blob-id keyed layout, range request preserved, signed manifest integration.
- [x] **M7**: Reposition Plasm — `daemon/` deleted via `git mv`, `WasmtimeWorker` impls `phase_protocol::Worker`, PHP SDK migrated to dual-format signing (legacy + `phase-receipt:v1:`), hello.wasm output byte-identical.
- [x] **M8**: Verification, docs, daemon removal — `cargo build --workspace` clean, 152 tests pass, zero clippy warnings across phase-* and plasm, `cargo publish --dry-run -p phase-identity` packages cleanly, README rewritten for post-M7 layout, Memory Bank updated.

---

## Security Hardening SHIPPED TO PRODUCTION (PR #9 merged 2026-05-29/31)

**Merged to `main` (commit `73fa907`, PR #9) and deployed live.** Three-environment validation before merge: Mac native arm64, Docker cross (amd64 + arm64), and a vanilla Ubuntu 26.04 ARM64 box (Ubuntu ARM64 VM) — build + 246 tests + clippy `-D warnings` green on all three. `cargo audit` 0 vulnerabilities; `cargo deny check` ok.

**Live deploy:** Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) foundation relay swapped from the pre-hardening binary to the hardened build via `lucidd-relay.service`. Critical success: **peer id `12D3KooWJ6vTjo6yFgEc9YbFWp8hd3JYfpaE2CxhYKvWcPozaNJB` preserved across the swap** (SEC-08 persistent identity), so `bootstrap.phasebased.net` TXT still resolves. Listening v4+v6 on 4001, healthy. The entire audit surface (signer authz, DoS caps, receipt verify+bind, patched wasmtime/hickory, postcard) is now the production substrate.

**Operational note:** the relay is now on postcard/schema-v2 model advertisements (SEC-12). It's the only foundation node, so no live mismatch — but any other node joining now needs the hardened binary (v1 bincode ↔ v2 postcard advertisements don't interop, by clean-break design).

### Standing infrastructure note
- Private SSH targets, static relay IPs, and host-specific paths are kept exclusively in gitignored `.phase-fleet.local.env` (template: `.phase-fleet.env.example`) and never committed to the repository.
- Hardware roles used for qualification: **Cloud Relay** (DigitalOcean Ubuntu x86_64, sole static public IPv4), **Ubuntu Desktop (5060ti 16GB, 32GB RAM)**, **Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM)**, **Mac M1 Max (32GB RAM)**, **Mac M5 Max (128GB RAM)**, and an **Ubuntu ARM64 VM**.

### Original hardening detail (for reference)

A 5-agent security audit (`SECURITY-AUDIT-2026-05-28.md`) found sound crypto primitives but an unenforced trust model, 20 dependency advisories (incl. wasmtime sandbox escapes), and a PHP SDK verification bypass. The 14-task remediation plan (`memory-bank/plans/security-hardening/`) was executed in 5 agent-team waves, all on branch `security-hardening`:

- **C1** (keystone): signer authorization — allowlist + PeerID-bind gate on the lucidd relay handler and plasm WASM worker; `verify()` now actually called before dispatch; manifest resource caps clamped server-side. Default-deny with `allow_unauthenticated_jobs=false` escape hatch (hybrid policy — Michael's call delegated, recommended option taken).
- **C2**: wasmtime 27→36 (clears 16 advisories incl. aarch64/Winch sandbox escapes), hickory 0.24→0.26. `cargo audit` 20→0 vulnerabilities. hello.wasm byte-identical.
- **C3**: PHP SDK — removed dual-format downgrade + `local_execution` magic-string bypass, pinned expected-key now mandatory.
- **H1/H2**: model-path traversal confined; peer-served receipts verified + bound (job_id/worker-key/commitment) with `X-Lucid-Receipt-Verified` header.
- **M1/M2/M3/M4/M6**: inbound DoS caps (size + semaphore + off-driver exec), worker model-LRU + port tracking, atomic 0600 key write, DNS-bootstrap caps + /p2p/ pin + fail-closed, URI log sanitization.
- **Hygiene**: deny(unsafe_code) on all crates, NodeIdentity Debug redaction, streamed artifact ranges, lock-poison recovery, bincode→postcard (unmaintained).
- **Process**: first CI workflow + `cargo audit`/`cargo deny` gate (`.github/workflows/security.yml`, `deny.toml`, `.cargo/audit.toml`).

Three dependency advisories documented-and-accepted (upstream-pinned hickory via libp2p-mdns; BSD-only nix). v0.1 content-CID hardening (SEC-13/L6) deferred to v0.2.

**Final gate:** 246 tests pass, clippy `-D warnings` clean, `cargo audit` 0 vulns, `cargo deny check` ok. **MERGED (PR #9, `73fa907`) and deployed live — see the "SHIPPED TO PRODUCTION" header above.**

## v0.1.1 gap-closure SHIPPED (PR #10, merged `14ae8d6`, 2026-06-09)

`/api/embed` + legacy `/api/embeddings`, multi-peer relay failover (`RouteDecision.fallback_peers`), self-traffic policy path (`should_serve_self` — bypasses donation-protection gates, honors only `manual_pause`), `/api/pull` stub (registers an already-present local GGUF; network pull + content CIDs are v0.2), and the corrected `find_peers_by_model_id` docstring. Embeddings ride the existing `OutputChunk` commitment/receipt machinery (no new `JobResult`); SEC-05 verify+bind covers embedding relays unchanged. 263 tests / clippy `-D warnings` / `cargo audit` 0 vulns; validated live on Ubuntu ARM64 VM. See `tasks/2026-06/260609_lucid-v0.1.1-gaps.md` + `decisions.md` 2026-06-09.

**Post-merge (2026-06-09):** Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) relay redeployed to v0.1.1 (x86_64 cross-build, peer-id `12D3KooWJ6vTjo6yFgEc…` preserved, old binary backed up `~/bin/lucidd.pre-v0.1.1`). Two-node authz demo run on Ubuntu ARM64 VM (default-deny reject → escape-hatch accept w/ `receipt-verified: true`). Demo surfaced + fixed two latent bugs on branch **`lucid-sec05-receipt-binding`** (workers now sign receipts with the node identity → SEC-05 peer-receipt binding actually works; echo model advertised under `from_model_id` → cross-peer discoverable). Deferred: policy notify-watcher dir-scope reload loop (see `decisions.md` 2026-06-09).

## Historical candidate threads (2026-06-09; superseded by Current Focus)

v0.1.1 is shipped; no forced next step. Candidate threads, roughly by leverage:

- **Remaining LUCID gaps:** real network `/api/pull` (content-hashed CIDs), token streaming over the relay, a content-hashed cross-peer name→CID index (today the deterministic `from_model_id` placeholder stands in). All v0.2-flavored. Ubuntu ARM64 VM is the clean test target; Mac M5 Max for GPU/real-embedding-model validation.
- **Reach / "anyone, anywhere":** make `--bootstrap-dns` the default for fresh installs; stand up 2-3 more geographically-distributed foundation relays (Hetzner CAX11s ~$4/mo); the consumer install page at `phasebased.com` (mom-language one-liner).
- **v0.2 frontier:** strengthen LUCID trust with an exact-bound correctness-evidence/independent-validator seam, then measure whole-model independent-job parallelism across heterogeneous peers. `ShardWorker` remains gated on both that control baseline and the **partial-compute verification open problem** (`decisions.md#2026-05-29-verifying-sharded--partial-computation-is-an-unsolved-open-problem-recorded-risk`). Open authorization has a separate correctness/load/abuse/public-network trigger and is not a ShardWorker deliverable.
- **LUMEN:** stand up the diffusion-node skeleton against the substrate — proves the second flagship compiles, validates the workload-agnostic bet. Post-v0.1.
- **MLX worker (LUCID M3, deferred):** Apple Silicon native inference (GPU/Metal, via turnkey `mlx-lm`) — the M5 Max can validate it. Faster path to an Apple backend.
- **`CoreAIWorker` (Apple Neural Engine backend, candidate):** license-clean path to run *our own* converted open-weights models on the ANE — the efficiency play for always-on contributor Macs (pairs with M7 battery/thermal auto-pause). After MLX; more harness work (you supply tokenizer/KV-cache/sampling); **gated on verifying the public Core AI API exposes KV-cache / stateful decode.** Full analysis: `research/2026-06-09-apple-coreai-foundation-models.md`. NOTE: Apple **Foundation Models** is a hard no for a LUCID backend (ToS + unenforceable-AUP-for-a-relay) — see `decisions.md` 2026-06-09.
- **Offered-but-not-run demo:** the authz-gate-in-action three-curl demo (default-deny rejects an unauthorized routed job → escape-hatch accepts it with `X-Lucid-Receipt-Verified: true`). Needs a small two-node setup on Ubuntu ARM64 VM + a workaround for the echo-worker CID-mismatch quirk.

---

## LUCID Software COMPLETE (May 2026)

- [x] **LUCID M1**: `crates/lucidd/` scaffold with AGPL-3.0 license. Echo worker spike validated the streaming Worker trait against real Ollama clients (`ollama` CLI v0.24 streamed `dlrow olleh` against EchoWorker via `/api/chat`).
- [x] **LUCID M2**: `LlamaCppWorker` — `llama-server` subprocess management, supervisor task with 3-crash/60s circuit-break, hang detection (30s no-progress timeout), per-request idle timeout, fake-llama-server stub binary for tests so CI doesn't need a real GGUF model. CLI flag `--worker echo|llama-cpp`.
- [ ] **LUCID M3**: `MlxWorker` — deferred to v0.1.1. Apple Silicon native via mlx-lm subprocess. *Requires Apple Silicon test rig for full validation.*
- [x] **LUCID M4** (demo-sufficient): Ollama API surface on `:11434` covers `/api/chat`, `/api/generate`, `/api/tags`, `/api/show`, `/api/version`. NDJSON streaming format, `x_phase_commitment` carried in terminal frame. **`/api/embeddings` and `/api/pull` deferred to v0.1.1** — not on the demo critical path.
- [x] **LUCID M5**: Local-or-DHT router — per-request decision (local-only flag → policy → local-loaded → DHT lookup → refused), `X-Lucid-Local-Only` request header parsed, `X-Lucid-Routed-Via` response header set, 503 + reason on refused. Peer relay via libp2p `/phase/job-relay/1.0.0` (CBOR codec, 5min timeout). **Peer-relay is batch (not token-streaming) in v0.1; streaming-via-peer is v0.2.**
- [x] **LUCID M6**: Model registry on DHT — signed `ModelAdvertisement` (bincode + Ed25519), key `b"phase/model/" || model_cid`, 5-minute TTL refresh task, persistent identity carry-through so advertisements survive daemon restart with the same peer_id.
- [x] **LUCID M7**: Policy + auto-pause — declarative `lucid-policy.toml` (default at `~/.config/lucidd/policy.toml`), `PauseReason::{Manual, OnBattery, ThermalLimit, OutsideTimeWindow, ConcurrencyLimit, ModelNotInAllowlist, SystemPaused}`. Battery via the `battery` crate (macOS IOKit / Linux sysfs), thermals via `sysinfo`. Config reload via `notify` filesystem watch + SIGHUP. 24 policy tests cover every decision branch.
- [ ] **LUCID M8**: Two-node end-to-end demo — *Hardware-blocked.* Software is ready. Requires Machine A (Linux + 24GB+ NVIDIA GPU + real llama-server binary + a GGUF model) and Machine B (any Linux), Tailscale-bridged or real WAN.

## Historical v0.1 limitations (superseded by the v0.2 tracker)

- Peer-relay is batch-shaped; token streaming across the relay is v0.2
- No multi-peer retry on first-peer failure
- `find_peers_by_model_id` resolves names via the local loaded set only — cross-peer name→CID registry is v0.2
- Peer-served full `SignedReceipt<JobResult>` doesn't propagate back through the relay (only the output commitment rides in the events)
- `/api/embeddings` and `/api/pull` not implemented
- `PolicyEngine::should_serve` refuses self-traffic when on battery by default — needs a "self-traffic always allowed" config option for laptop UX

## Stack snapshot (post-LUCID M5)

```
crates/
├── phase-identity/         # Ed25519 persistent identity         Apache-2.0
├── phase-net/              # libp2p / Kademlia / mDNS / Noise     Apache-2.0
├── phase-manifest/         # SignedManifest<T>                    Apache-2.0
├── phase-receipt/          # SignedReceipt<T> + commitment chain  Apache-2.0
├── phase-protocol/         # Worker trait + JobSpec + JobStream   Apache-2.0
├── phase-artifact-server/  # Content-addressed HTTP server        Apache-2.0
├── plasm/                  # WasmtimeWorker reference node        Apache-2.0
└── lucidd/                 # LUCID inference daemon               AGPL-3.0-or-later
```

Workspace: 210 tests passing, ~20K LOC of Rust, `cargo clippy --workspace --all-targets -- -D warnings` clean.

---

## LUCID M8 — DONE 2026-05-28

The two-node demo ran end-to-end on real hardware. Mac M5 Max (128GB) hosting Qwen3-Next 35B-A3B on Metal via `llama-server`; Parallels Ubuntu ARM64 VM at `<vm-local-ip>` with `lucidd --no-local-worker`. `curl http://localhost:11434/api/chat` from inside the VM routed via libp2p + Kademlia DHT, served on the Mac, streamed back NDJSON with `x-lucid-routed-via: peer:ctCUGwkd` and `x_phase_commitment: <sha256>` in the terminal frame. Asciinema captured at `dist/demos/lucid-2node-demo.cast`.

## v0.2 substrate prep — first foundation relay live (2026-05-28 late)

The two-node demo proved the protocol works on a LAN. The follow-on session that same evening took the substrate from "works on a LAN" to "works across the public internet" and stood up the first 24/7 foundation-operated relay node.

### Code changes (all in this commit)

- **`--bootstrap-peer <multiaddr>`** (repeatable) — `phase-net`'s `DiscoveryConfig::bootstrap_peers` field existed since November but was just logged. Now properly parses the multiaddr, extracts the `/p2p/<peer-id>` component, adds the address to Kademlia's routing table, and queues a swarm dial. Connection in tens of ms once the SYN/ACK completes.
- **`--libp2p-port <N>`** — was hardcoded `/ip4/0.0.0.0/tcp/0` (ephemeral random). Now configurable so home routers can forward a known port and DNS records can encode it.
- **IPv6 listen** — lucidd now binds `/ip4/0.0.0.0/tcp/<port>` AND `/ip6/::/tcp/<port>`. Public IPv6 nodes (e.g. Sonic fiber) can be reached without any router port-forwarding.
- **Persistent identity by default** — main.rs was calling `NodeIdentity::generate()` every startup (fresh ephemeral key every restart). Now uses `NodeIdentity::load_or_create(path)` with a platform-aware default (`~/.config/phase/identity.key` on Linux). Same peer-id across restarts.
- **`--identity-path <path>`** — override for the above. Required when running two lucidd instances on the same host.
- **`--mode {worker,relay}`** — clearer alias semantics over the older `--no-local-worker` flag.

### First foundation relay

```
host:           Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) (Ubuntu 24.04 x86_64, Intel i7-3720QM, 15GB RAM, 10Gb sync fiber)
peer_id:        12D3KooWJ6vTjo6yFgEc9YbFWp8hd3JYfpaE2CxhYKvWcPozaNJB
public mAddr:   /ip4/203.0.113.10/tcp/4001/p2p/12D3KooWJ6vTjo6yFgEc9YbFWp8hd3JYfpaE2CxhYKvWcPozaNJB
service:        lucidd-relay.service (user-level systemd)
                ├── enabled (boot-start)
                ├── linger=yes (survives logout)
                └── auto-restart on failure
identity file:  ~/.config/phase/identity.key  (32 bytes, mode 600)
DNS:            added 2026-05-28 (subdomain pointing at 203.0.113.10)
```

### What still needs to happen for the "coffee-shop scenario"

The relay is **directly dialable** today, which is enough for any peer to use it as a bootstrap-peer. The full coffee-shop scenario (user behind NAT/VPN reachable through the relay) still needs the libp2p circuit-relay server protocol and DCUtR for hole-punching. That's v0.2 substantive engineering — ~100-200 lines in phase-net plus a real protocol decision about what relay traffic the foundation is willing to carry.

### Next-session checklist for substrate v0.2

- [ ] Wire libp2p `relay::server::Behaviour` into phase-net's `CombinedBehaviour`
- [ ] Wire libp2p `dcutr::Behaviour` for hole-punching
- [ ] Wire libp2p `rendezvous::server::Behaviour` for the model-rendezvous design from MISSION discussion
- [x] **DNS-based bootstrap shipped** — lucidd has `--bootstrap-dns <domain>` (repeatable) that resolves TXT records and dials each as a multiaddr. Validated with `bootstrap.phasebased.net TXT "/ip4/203.0.113.10/tcp/4001/p2p/12D3KooWJ6vTjo6yFgEc..."`. A fresh Mac peer with `--bootstrap-dns bootstrap.phasebased.net` (no explicit `--bootstrap-peer`) dialed Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) in ~70 ms. `hickory-resolver` 0.24 with `system-config` for `/etc/resolv.conf`, Cloudflare/Google fallback for sandboxed envs.
- [ ] Stand up 2-3 more relays in geographically distinct regions (Hetzner CAX11s, $3.79/mo each)
- [ ] Document the relay-operator setup (this systemd unit + DNS-record format)
- [ ] Sonic IPv6 firewall investigation (Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) listens on IPv6 but Mac→IPv6 currently fails — separate debugging)
- [ ] Decide whether `bootstrap.phasebased.net` should be the *default* `--bootstrap-dns` value for new installs (currently no default — flag must be explicit). Trade-off: defaulting on means "lucidd just works" out of the box but creates soft foundation-DNS dependency.

### Three bugs the demo found that the test suite missed

These were genuine v0.1 gaps that landed during the demo session, not test-only hacks:

1. **`registry.rs` — name→CID lookup couldn't cross peers.** `find_peers_by_model_id("qwen3")` only checked the local loaded set; if a node had no local copy of the model, it couldn't translate the name into a DHT key. Fixed with `ModelCid::from_model_id`, a deterministic SHA-256 with `b"phase/model-id-v1:"` domain separation. Two peers compute the same CID for the same name without coordinating. v0.2 will replace this placeholder with real content-hashed CIDs from `/api/pull` verification.

2. **`phase-net/discovery.rs` — Kademlia was Client-mode by default.** libp2p-kad 0.48 ships new nodes as `Mode::Client`, meaning they can issue queries but refuse to serve them. `GetRecord` requests came back as "protocol not supported". Fixed with `kad_behaviour.set_mode(Some(KademliaMode::Server))`. **Every v0.1 deployment hit this — the only reason internal tests passed is they all used the mock `DhtTransport` and never exercised real libp2p Kademlia between peers.**

3. **`lucidd/router.rs` — bincode 1.x can't roundtrip `Option<DateTime<Utc>>` with `skip_serializing_if`.** The peer-relay request was `bincode(SignedManifest<JobSpec>)`; bincode bailed on the optional `expires_at` field. Switched to `serde_json` for both request and response payloads (CBOR-wrapped on the wire). Costs us ~1KB more per relay; gains us a transport that handles every serde type cleanly.

### Honest postmortem

The first "M8 complete" claim earlier in the day was premature — the user got lucidd starting cleanly on both sides and I jumped to "done." The actual end-to-end curl was never run that round. The follow-up session caught all three real bugs above. Lesson worth remembering: **"daemon starts cleanly" is not the same as "demo works."** Demo verification means running the actual user-facing command and seeing a real response. The protocol stack has multiple silent-failure modes (peer discovered but Kademlia in client mode; CID lookup mismatch; serialization incompatibility) that only show under real cross-peer load.
- **LUCID M3 (MlxWorker)** — deferred to v0.1.1. Apple Silicon test rig needed for MLX path.
- **Phase Boot hardware boot loop** — pre-existing November 2025 work; carry-forward from `tasks/2025-11/`. Real-hardware kexec on 2009 MacBook x86_64 was demonstrated; broader hardware matrix remains aspirational.

---

## Blockers & Risks

### Current Blockers
- Physical acceptance: run `scripts/setup-cloud-relay.sh` on Cloud Relay and update `bootstrap.phasebased.net` TXT record, then verify the actual consumer-NAT topology and record the complete intended stream across the active fleet.
- Correctness validation, physical whole-model `lucidd bench` baseline + ShardWorker ADR approval, real MLX, Linux ARM64 and remaining operational qualification remain open as described by the authoritative release tracker.
- *(Resolved 2026-11-25 at `b5bcee9`)*: Intermittent `fake_llama_server` `Address already in use` bind flake resolved via bounded bind retry; verified 5/5 consecutive `llama_worker` repeats pass.

### Risks
- **First-token latency over WAN**: DHT-routed inference may have unacceptable TTFT. Mitigation: stream tokens, local-only fast path.
- **Prompt visibility**: Serving operators can read remote prompts. Mitigation: honest disclosure and local-only operation; stronger confidentiality requires a separate construction and qualification, not transport encryption alone.
- **Ollama API drift**: Upstream API moves faster than LUCID can track. Mitigation: pin to a specific API version, document drift.

---

## Recent Achievements

### 2026-05-27: Phase Core M8 — verification and docs

- Clippy clean across all seven phase-* crates and plasm. Ten warnings carried over in `crates/plasm/src/bin/` from the legacy daemon (unused imports, `is_multiple_of` idiom, collapsible-match in the discovery event loop) all resolved.
- README rewritten to reflect the post-M7 layout: eight crates, dep graph, quick-start with `plasmd` and `hello.wasm`.
- `cargo publish --dry-run -p phase-identity` succeeds. Other phase-* crates have path deps pinned with `version = "0.1.0"` ready for sequential crates.io publication.
- Memory Bank updated: activeContext, progress, decisions, May 2026 task summary.

### 2026-05-26: Phase Core M7 — Plasm repositioned, daemon/ removed

- Top-level `daemon/` directory deleted via `git mv` (history preserved).
- All daemon source moved to `crates/plasm/src/`; new `WasmtimeWorker` in `crates/plasm/src/worker.rs` impls `phase_protocol::Worker`.
- PHP SDK dual-format migration: new canonical `phase-receipt:v1:` + canonical JSON of `{completed_at, job_id, result, schema_version}`, with legacy SHA-256 over `version|module_hash|exit_code|wall_time_ms|timestamp` still accepted.
- Hello.wasm output `dlroW ,olleH` verified byte-identical.

### 2026-05 earlier: M1–M6 substrate extraction

- M1 workspace scaffold (eight crate skeletons).
- M2 phase-net with libp2p 0.57 upgrade.
- M3 phase-identity with on-disk persistent Ed25519.
- M4 phase-protocol Worker trait + JobSpec, validated against fake streaming worker and real Ollama client before extraction.
- M5 phase-manifest and phase-receipt as generic `SignedManifest<T>` / `SignedReceipt<T>`.
- M6 phase-artifact-server extraction.

See [memory-bank/releases/phase-core/](releases/phase-core/) for the full release plan and [memory-bank/tasks/2026-05/](tasks/2026-05/) for per-milestone notes.

---

## Completed Releases

### Phase Open MVP COMPLETE (Nov 2025)
Local WASM execution, peer discovery via Kademlia DHT, remote execution with signed receipts, Debian packaging. 80 tests, 5,743 lines Rust. See [progress.md](progress.md#release-milestones).

### Phase Boot IMPLEMENTED (Nov 2025)
Bootable USB/VM netboot system. M1–M7 complete: boot stub, discovery, verification, kexec, packaging, plasm integration, documentation. Self-hosting loop proven on Fedora kernel in QEMU ARM64 + x86_64 and on 2009 MacBook hardware. See [progress.md](progress.md).

### Netboot Provider COMPLETE (Nov 2025)
HTTP boot artifact server with DHT/mDNS advertisement. M1–M6 complete, 2,510 lines Rust. Now lives in `crates/plasm/src/provider/`.

### Phase Core COMPLETE (May 2026)
Substrate extraction. Seven publishable Phase library crates (Apache-2.0) + Plasm reference WASM node. Documented in [memory-bank/releases/phase-core/](releases/phase-core/).

---

## Next Actions (Priority Order)

1. Implement Tier-1 Trusted-Circle `ShardWorker` execution transport: workload-neutral `/phase/shard-stage/1.0.0` substream in `phase-net`, GGUF header layer-count reader, `ShardWorker` coordinator + stage executor with composite receipt verification & cancellation, `/api/lucid/cluster` + `lucidd cluster` CLI + Desktop Cluster Mode UI, and multi-peer libp2p integration tests.
2. Cut `v0.2.0-rc4` via `.github/workflows/release.yml` once the `ShardWorker` transport & cluster UI pass CI so every machine installs verified `.dmg`/`.deb`/CLI release archives.
3. Run `scripts/setup-cloud-relay.sh` on **Cloud Relay**, update the `bootstrap.phasebased.net` TXT record, and execute **Stages 1–3** of the [physical fleet soup-to-nuts plan](releases/lucid-v0.2/intended-stream-vertical-slice.md#soup-to-nuts-physical-fleet-test-plan--2026-11-22) across **Ubuntu Desktop (5060ti 16GB, 32GB RAM)**, **Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM)**, **Mac M1 Max (32GB RAM)**, and **Mac M5 Max (128GB RAM)** (cellular hotspot).
4. Run `lucidd bench` whole-model baseline on **Ubuntu Desktop (CUDA)** + **Mac M1 Max (Metal)**, review/approve [shardworker-adr.md](releases/lucid-v0.2/shardworker-adr.md), and execute real Apple Silicon MLX acceptance (`--worker mlx`).
5. Complete failure/cancellation/policy/security drills, archive sanitized evidence under `target/phase-validation/`, and open a PR from `feat/lucid-consumer-experience` → `main`.

---

## Team Context

**Role**: Solo developer (Rust + TypeScript/Svelte + Swift + PHP).
**Availability**: Part-time.
**Timeline**: No hard deadlines; quality over speed.

**This document is updated at milestone boundaries. Last review: 2026-11-25.**
